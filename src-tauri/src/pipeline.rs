//! The transcription pipeline: recording → 16 kHz prep → ASR per channel →
//! local diarization → word↔speaker alignment → merged, persisted transcript.
//!
//! Channel strategy (spec §6.4): the mic channel is a known speaker ("You"),
//! so only the system channel is diarized. When only a single mixed track
//! exists (file import), the whole track is diarized instead.
//! Diarization ALWAYS runs locally, even when ASR is Groq (spec §6.3).
//!
//! `run_with` is tauri-free (events go through sinks) so the golden E2E test
//! can drive the real pipeline without a webview runtime.

use std::path::{Path, PathBuf};

use fly_asr::{language, RawTranscript, TranscribeOptions, TranscriptionEngine};
use fly_core::align::{
    align_words_to_speakers, merge_channel_segments, segments_from_single_speaker, AlignOptions,
};
use fly_core::repeat::collapse_loops;
use fly_core::{Speaker, Transcript};
use fly_diarize::{DiarizationEngine, DiarizeOptions};
use serde::Serialize;

use crate::scheduler::recording_active;
use crate::state::AppState;
use crate::{gpu, hw, models};

pub const MIC_SPEAKER_KEY: &str = "mic";

/// Speaker-count hint for diarization, derived from the meeting's attendee
/// list ONLY when the user confirmed it in the attendee editor. Calendar
/// rosters are unreliable count proxies (MS Graph omits the organizer,
/// rosters carry rooms/declines — forcing a wrong count MERGES real voices,
/// see the E2 findings), so an unconfirmed list never drives the engine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpeakerHint {
    /// User said it's just them: no diarization needed, everything is "You".
    JustYou,
    /// Total speaker count INCLUDING the user.
    Total(usize),
    /// No trustworthy count — engine default (threshold clustering).
    Unknown,
}

pub fn speaker_hint(meeting: &fly_core::Meeting) -> SpeakerHint {
    if !meeting.attendees_confirmed {
        return SpeakerHint::Unknown;
    }
    match meeting.attendees.len() {
        0 => SpeakerHint::JustYou,
        n => SpeakerHint::Total(n + 1),
    }
}

impl SpeakerHint {
    fn just_you(self) -> bool {
        matches!(self, SpeakerHint::JustYou)
    }
    /// Cluster count for the system-only channel: the mic channel is already
    /// pre-labeled "You", so the far end is attendees-minus-one — the same
    /// arithmetic the E2 1:1 experiment validated (2 attendees → 1 cluster).
    fn system_clusters(self) -> Option<usize> {
        match self {
            SpeakerHint::Total(n) => Some(n.saturating_sub(1).max(1)),
            _ => None,
        }
    }
    /// Cluster count for a single mixed track (the user is in the mix).
    fn mixed_clusters(self) -> Option<usize> {
        match self {
            SpeakerHint::Total(n) => Some(n),
            _ => None,
        }
    }
}

fn diarize_opts(num_speakers: Option<usize>) -> DiarizeOptions {
    DiarizeOptions {
        num_speakers,
        ..DiarizeOptions::default()
    }
}

/// VBx refinement for the diarization engine — on everywhere ort can link
/// its onnxruntime. Intel macOS is the exception (ort publishes no
/// x86_64-apple-darwin prebuilt): that build ships the plain agglomerative
/// path at its measured operating point (DiarizeOptions default 0.95,
/// docs/BENCHMARKS.md Phase 2a).
fn diarize_refine() -> Option<fly_diarize::vbx::VbxParams> {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        None
    }
    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    {
        Some(fly_diarize::vbx::VbxParams::default())
    }
}

/// Marker for the one failure retrying can never fix: the recording files are
/// gone from disk. The scheduler matches on this prefix to skip its retries.
pub const ERR_NO_RECORDING_FILES: &str = "recording files not found on disk";

/// The whole error of a run that stopped at a safe point because a recording
/// started. Not a failure and not a cancel: the scheduler puts the job back
/// at the front of the queue, and the next run carries on from the checkpoints.
pub const PAUSED_MARKER: &str = "paused for a recording";

/// How soon work that is already running notices a recording (like the
/// embedding backlog's in-flight check).
pub(crate) const STEP_ASIDE_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Run `work` as background work: while a recording is active, the sidecars
/// it starts drop to idle priority (`fly_sidecar::output`).
pub(crate) async fn beside_recording<F: std::future::Future>(
    state: &AppState,
    work: F,
) -> F::Output {
    let flag = fly_sidecar::StepAside::default();
    flag.set(recording_active(state));
    let follow_the_recorder = async {
        loop {
            tokio::time::sleep(STEP_ASIDE_POLL).await;
            flag.set(recording_active(state));
        }
    };
    tokio::select! {
        out = fly_sidecar::with_step_aside(flag.clone(), work) => out,
        never = follow_the_recorder => never,
    }
}

#[derive(Clone, Serialize)]
pub struct PipelineProgress {
    pub meeting_id: String,
    pub stage: String,
    pub detail: Option<String>,
    pub done: bool,
    pub error: Option<String>,
}

pub type StageSink<'a> = &'a (dyn Fn(PipelineProgress) + Send + Sync);

fn emit_stage(
    state: &AppState,
    sink: StageSink<'_>,
    meeting_id: &str,
    stage: &str,
    detail: Option<String>,
) {
    state
        .pipeline_stage
        .lock()
        .unwrap()
        .insert(meeting_id.to_string(), stage.to_string());
    sink(PipelineProgress {
        meeting_id: meeting_id.into(),
        stage: stage.into(),
        detail,
        done: false,
        error: None,
    });
}

/// Sidecar thread budget. Transcription is background work: recording and
/// whatever the user is actively doing must stay responsive while it runs,
/// so it never gets more than half the logical CPUs, capped at 8 (whisper.cpp
/// scales poorly beyond that anyway). Pipelines are additionally serialized
/// behind the queue worker (scheduler.rs), so this is the whole ASR budget.
pub fn sidecar_threads() -> usize {
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (n / 2).clamp(2, 8)
}

/// Whether this meeting may be transcribed by the cloud (Groq): only when
/// the user turned cloud ASR on AND the meeting isn't marked "Keep local".
pub fn cloud_asr_allowed(use_groq: bool, tier: &str, keep_local: bool) -> bool {
    (use_groq || tier == "cloud") && !keep_local
}

pub async fn run_with(
    state: &AppState,
    on_stage: StageSink<'_>,
    on_model: models::ProgressSink<'_>,
    meeting_id: &str,
) -> Result<Transcript, String> {
    beside_recording(
        state,
        run_inner(state, on_stage, on_model, meeting_id, None, None),
    )
    .await
}

/// Accuracy-harness seam (not reachable from the app): the full pipeline
/// with `asr` as the ONLY transcription engine — no whisper/cloud chain and
/// no fallback, so a failure fails the run. Bench-only engines are then
/// scored through exactly the prep, loop guard, diarization and alignment
/// the app uses; only the ASR step differs. `diarizer` replaces the sherpa
/// engine when given (the harness wraps the same engine in a per-audio
/// cache, so engines compared on one recording share identical turns).
#[doc(hidden)]
pub async fn run_with_asr_engine(
    state: &AppState,
    on_stage: StageSink<'_>,
    on_model: models::ProgressSink<'_>,
    meeting_id: &str,
    asr: Box<dyn TranscriptionEngine>,
    diarizer: Option<Box<dyn DiarizationEngine>>,
) -> Result<Transcript, String> {
    beside_recording(
        state,
        run_inner(state, on_stage, on_model, meeting_id, Some(asr), diarizer),
    )
    .await
}

/// Heavy local work is about to start: not while a recording is running.
fn pause_point(state: &AppState) -> Result<(), String> {
    if recording_active(state) {
        return Err(PAUSED_MARKER.into());
    }
    Ok(())
}

/// The transcription and the diarization of one track (or channel pair), one
/// after the other or `side_by_side`. The result is the same either way: they
/// share nothing but the audio.
///
/// `on_diarizing` is told when only diarization is left, so the progress shown
/// is the transcription's while there is any.
///
/// Side by side, whichever fails first ends the run and stops the other; what
/// each had finished is in its checkpoint. A pause for a recording is the
/// exception: the diarization sidecar is let finish (at idle priority), since
/// its work can't be kept in part. `on_paused` is told, and if the recording
/// ends before the sidecar does, `listen` is started again (it resumes from
/// its checkpoints) rather than left waiting.
#[allow(clippy::too_many_arguments)]
async fn transcribe_and_diarize<T, Hearing>(
    listen: impl Fn() -> Hearing,
    tell_apart: impl std::future::Future<Output = Result<Vec<fly_core::SpeakerTurn>, String>>,
    side_by_side: bool,
    cancelled: fly_asr::CancelFn<'_>,
    recording: fly_asr::CancelFn<'_>,
    on_diarizing: &(dyn Fn() + Send + Sync),
    on_paused: &(dyn Fn() + Send + Sync),
) -> Result<(T, Vec<fly_core::SpeakerTurn>), String>
where
    Hearing: std::future::Future<Output = Result<T, String>>,
{
    let stop = || fly_asr::AsrError::Cancelled.to_string();
    let recording_over = || !recording();
    // a cancel ends diarization at once (dropping it stops the sidecar)
    let tell_apart = async {
        tokio::select! {
            turns = tell_apart => turns,
            () = until(cancelled) => Err(stop()),
        }
    };
    tokio::pin!(tell_apart);
    let mut turns = None;
    let heard = loop {
        let mut hearing = std::pin::pin!(listen());
        let heard = loop {
            tokio::select! {
                biased;
                heard = &mut hearing => break heard,
                done = &mut tell_apart, if side_by_side && turns.is_none() => match done {
                    // a pause: the transcription comes to its own, or (in the
                    // cloud) goes on to the end
                    Err(e) if e != PAUSED_MARKER => return Err(e),
                    done => turns = Some(done),
                },
            }
        };
        match heard {
            Err(e) if e == PAUSED_MARKER && side_by_side && turns.is_none() => {
                on_paused();
                tokio::select! {
                    biased;
                    done = &mut tell_apart => {
                        done?;
                        return Err(e);
                    }
                    () = until(&recording_over) => {}
                }
            }
            heard => break heard?,
        }
    };
    // ASR checks between batches; catch a cancel that landed after the last
    // one before spending minutes on diarization.
    if cancelled() {
        return Err(stop());
    }
    let turns = match turns {
        Some(turns) => turns?,
        None => {
            on_diarizing();
            tell_apart.await?
        }
    };
    Ok((heard, turns))
}

/// Completes once `condition` holds.
pub(crate) async fn until(condition: fly_asr::CancelFn<'_>) {
    while !condition() {
        tokio::time::sleep(STEP_ASIDE_POLL).await;
    }
}

/// `transcribe`, and afterwards remember how its GPUs did. Also when it is given
/// up halfway because the diarization beside it failed or the run was
/// cancelled: a GPU that failed or hung until then must not start the retry
/// with a clean slate.
async fn and_judge_gpus<T>(
    state: &AppState,
    asr: &GuardedAsr,
    transcribe: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    struct GivenUp<'a>(&'a AppState, &'a GuardedAsr);
    impl Drop for GivenUp<'_> {
        fn drop(&mut self) {
            self.1
                .record_gpu_outcome(&self.0.storage.lock().unwrap(), false);
        }
    }
    let given_up = GivenUp(state, asr);
    let heard = transcribe.await;
    std::mem::forget(given_up);
    pin_failed_gpu(state, asr, heard.as_ref().err());
    heard
}

/// Remember how the GPUs did (`gpu::record_runtime_failure`): one that keeps
/// failing is paused, one that worked starts with a clean slate. Not when the
/// transcription itself failed (`error`): then the GPU may not be what's wrong.
fn pin_failed_gpu(state: &AppState, asr: &GuardedAsr, error: Option<&String>) {
    if error.is_some_and(|e| e != PAUSED_MARKER) {
        return;
    }
    asr.record_gpu_outcome(&state.storage.lock().unwrap(), error.is_none());
}

fn diarize_error(e: fly_diarize::DiarizeError) -> String {
    match e {
        fly_diarize::DiarizeError::Paused => PAUSED_MARKER.into(),
        e => e.to_string(),
    }
}

async fn run_inner(
    state: &AppState,
    on_stage: StageSink<'_>,
    on_model: models::ProgressSink<'_>,
    meeting_id: &str,
    asr_override: Option<Box<dyn TranscriptionEngine>>,
    diarizer_override: Option<Box<dyn DiarizationEngine>>,
) -> Result<Transcript, String> {
    // one pipeline per meeting at a time
    {
        let stages = state.pipeline_stage.lock().unwrap();
        if stages.contains_key(meeting_id) {
            return Err("transcription already running for this meeting".into());
        }
    }
    emit_stage(state, on_stage, meeting_id, "starting", None);
    // A pending cancel is NOT cleared here: this may be an automatic retry
    // of a run the user just cancelled. Stale requests are dropped when the
    // user queues the meeting again (`scheduler::enqueue`).

    let (recording, hint, data_dir, keep_local, chosen_language) = {
        let storage = state.storage.lock().unwrap();
        let meeting = storage.get_meeting(meeting_id).map_err(|e| e.to_string())?;
        let hint = speaker_hint(&meeting);
        let recording = meeting
            .recording
            .ok_or("meeting has no recording to transcribe")?;
        let privacy = storage
            .get_meeting_privacy(meeting_id)
            .map_err(|e| e.to_string())?;
        if privacy.audio_deleted_at.is_some() {
            // Same permanent-failure marker as missing files: retrying can't
            // bring deleted audio back.
            return Err(format!(
                "{ERR_NO_RECORDING_FILES} — the audio was deleted by your retention setting \
                 (the transcript and notes were kept), so this meeting can't be re-transcribed."
            ));
        }
        (
            recording,
            hint,
            state.data_dir.clone(),
            privacy.effective_keep_local(),
            crate::language::chosen(&storage, meeting_id)?,
        )
    };

    let abs = |rel: &Option<String>| -> Option<PathBuf> {
        rel.as_ref()
            .map(|r| data_dir.join(r))
            .filter(|p| p.exists())
    };
    let mut mic_wav = abs(&recording.mic_path);
    let mut system_wav = abs(&recording.system_path);
    let mut mixed_wav = abs(&recording.mixed_path);
    if mic_wav.is_none() && system_wav.is_none() && mixed_wav.is_none() {
        // Self-heal: a referenced folder can end up parked under
        // recordings/_unlinked/ (the pre-1.0.2 multi-instance launch could
        // race the v2 migration's orphan sweep). If the parked folder is
        // still there under the same name, move it back and carry on.
        if restore_parked_recording(&data_dir, &recording) {
            mic_wav = abs(&recording.mic_path);
            system_wav = abs(&recording.system_path);
            mixed_wav = abs(&recording.mixed_path);
        }
    }
    if mic_wav.is_none() && system_wav.is_none() && mixed_wav.is_none() {
        let dir = fly_storage::recording_dir_rel(&recording).unwrap_or_default();
        return Err(format!(
            "{ERR_NO_RECORDING_FILES} — expected them under \"{dir}\" in the app data folder. \
             If the audio files were moved or deleted, this meeting can't be re-transcribed."
        ));
    }

    // ---- settings → engines ----
    let (
        tier,
        use_groq,
        max_quality,
        model_override,
        language_setting,
        use_gpu,
        engine_setting,
        xtalk_window_ms,
    ) = {
        let storage = state.storage.lock().unwrap();
        let get = |k: &str| storage.get_setting(k).ok().flatten();
        (
            get("asr.tier")
                .or_else(|| hw::cached(&storage).map(|h| h.recommended_tier))
                .unwrap_or_else(|| hw::detect_and_cache(&storage).recommended_tier),
            get("asr.use_groq").as_deref() == Some("true"),
            get("asr.max_quality").as_deref() == Some("true"),
            get("asr.model_id").filter(|s| !s.is_empty()),
            get("asr.language").filter(|s| !s.is_empty()),
            gpu::enabled(&storage),
            get(ENGINE_SETTING_KEY),
            get(XTALK_WINDOW_SETTING_KEY).and_then(|v| v.parse::<u64>().ok()),
        )
    };

    let threads = sidecar_threads();
    // Diarization models are ALWAYS ensured — local on every tier (§6.3).
    emit_stage(state, on_stage, meeting_id, "ensuring-models", None);
    let diarizer: Box<dyn DiarizationEngine> = match diarizer_override {
        Some(d) => d,
        None => Box::new(fly_diarize::sherpa::SherpaDiarizeEngine {
            exe: models::ensure_tool(
                on_model,
                &data_dir,
                "sherpa-bin",
                &["sherpa-onnx-offline-speaker-diarization"],
                "install sherpa-onnx or report this platform in an issue",
            )
            .await?,
            segmentation_model: models::ensure(on_model, &data_dir, "pyannote-seg").await?,
            embedding_model: models::ensure(on_model, &data_dir, "campplus-embedding").await?,
            threads,
            refine: diarize_refine(),
            // a finished sidecar pass survives a pause or a restart
            resume: true,
        }),
    };

    // Meetings are transcribed in a fixed language (the one chosen for this
    // run or meeting, else the "asr.language" setting, default English; "auto"
    // opts back into detection). Auto-detect on a language-less window
    // (silence, noise) destabilizes whisper decoding — it was part of how a
    // real meeting collapsed into a hallucination loop.
    let spoken = chosen_language.resolve(language_setting.as_deref());
    let opts = TranscribeOptions {
        language: (spoken != language::AUTO).then(|| spoken.clone()),
        prompt: None,
        // decode 30 s windows independently: one bad window must never poison
        // the rest of the recording (observed: a loop consumed 63 minutes)
        max_context: Some(0),
    };

    // Cloud ASR only with a stored key. A Groq toggle left on with no key
    // (e.g. the key never survived a settings change) must not sink the
    // pipeline — fall back to fully-local transcription, visibly.
    let cloud_allowed = cloud_asr_allowed(use_groq, &tier, keep_local);
    let groq_key = if cloud_allowed && !crate::language::cloud_can(&spoken) {
        // Groq takes one language for a whole upload, which loses the other.
        emit_stage(
            state,
            on_stage,
            meeting_id,
            "ensuring-models",
            Some("Hindi + English is transcribed on this computer".into()),
        );
        None
    } else if !cloud_allowed {
        if use_groq || tier == "cloud" {
            // "Keep local" (per meeting or folder) overrides the Groq
            // setting: audio never leaves the device for this meeting.
            tracing::info!(
                meeting_id,
                "keep-local meeting — Groq skipped, using local ASR"
            );
            emit_stage(
                state,
                on_stage,
                meeting_id,
                "ensuring-models",
                Some("Keep local is on for this note — transcribing on this device".into()),
            );
        }
        None
    } else {
        let key = state
            .secrets
            .get(fly_secrets::keys::GROQ_API_KEY)
            .ok()
            .flatten();
        if key.is_none() {
            tracing::warn!("Groq transcription enabled but no API key stored — using local ASR");
            emit_stage(
                state,
                on_stage,
                meeting_id,
                "ensuring-models",
                Some(
                    "Groq is enabled but no API key is saved — transcribing locally instead".into(),
                ),
            );
        }
        key
    };
    // Downloads may carry on beside a recording; the speed test below may not.
    pause_point(state)?;
    // Set when this run resumes one in which the cloud had already failed.
    let cloud_gave_up = state.cloud_gave_up.lock().unwrap().contains(meeting_id);
    // The GPU speed test cuts its sample from whichever recording exists
    // (same pick order as the pipeline's inputs below).
    let sample_src: PathBuf = mic_wav
        .clone()
        .or_else(|| system_wav.clone())
        .or_else(|| mixed_wav.clone())
        .expect("checked above: at least one recording file exists");

    // Cooperative cancellation: the delete/cancel commands drop this meeting
    // id into `cancel_requests` (cleared when the meeting is queued afresh);
    // engines poll it between batches — checkpoints make the abort cheap.
    let cancelled = || state.cancel_requests.lock().unwrap().contains(meeting_id);

    let asr: GuardedAsr = if let Some(engine) = asr_override {
        GuardedAsr::chain(vec![AsrTier {
            engine,
            label: None,
            gpu_model_id: None,
        }])
    } else if let Some(key) = groq_key {
        // A Groq failure that survives the engine's own per-chunk retries
        // (outage, exhausted quota budget, rejected payload) must not sink
        // the meeting — the SAME local chain the no-cloud path uses (GPU
        // included) backs it, so enabling cloud never forfeits the GPU.
        // Best-effort: if the local model can't be ensured (e.g. offline),
        // Groq still runs alone.
        let model_id = model_override
            .unwrap_or_else(|| hw::default_model_for_tier(&tier, max_quality).to_string());
        let local = async {
            let exe = models::ensure_tool(
                on_model,
                &data_dir,
                models::WHISPER_ENGINE_ID,
                models::WHISPER_CLI_NAMES,
                "install whisper.cpp so cloud transcription has a local fallback",
            )
            .await?;
            let model = models::ensure(on_model, &data_dir, &model_id).await?;
            Ok::<_, String>((exe, model))
        }
        .await;
        match local {
            Ok((cpu_exe, model_path)) => {
                let local = local_tiers(
                    state,
                    on_stage,
                    on_model,
                    meeting_id,
                    cpu_exe,
                    model_path,
                    &model_id,
                    threads,
                    &opts,
                    &sample_src,
                    use_gpu,
                    &cancelled,
                )
                .await;
                let mut tiers = vec![AsrTier {
                    engine: Box::new(fly_asr::groq::GroqEngine {
                        // finished (paced) cloud chunks survive a restart
                        resume: true,
                        // a full quota window must never idle the validated
                        // local engine below — long pacer waits decode that
                        // chunk locally, then return to the cloud
                        local_spillover: local.spillover,
                        finished_only: cloud_gave_up,
                        ..fly_asr::groq::GroqEngine::new(key)
                    }) as Box<dyn TranscriptionEngine>,
                    label: Some("groq"),
                    gpu_model_id: None,
                }];
                tiers.extend(local.tiers);
                GuardedAsr::chain(tiers).after_failures(local.gpu_failures)
            }
            Err(e) => {
                tracing::warn!(error = %e, "no local fallback for Groq available — cloud only");
                GuardedAsr::chain(vec![AsrTier {
                    engine: Box::new(fly_asr::groq::GroqEngine {
                        resume: true,
                        // (with no local engine below, the cloud is asked
                        // again whatever happened)
                        ..fly_asr::groq::GroqEngine::new(key)
                    }) as Box<dyn TranscriptionEngine>,
                    label: Some("groq"),
                    gpu_model_id: None,
                }])
            }
        }
    } else {
        let model_id = model_override
            .unwrap_or_else(|| hw::default_model_for_tier(&tier, max_quality).to_string());
        let model_id = hw::model_for_language(&model_id, opts.language.as_deref()).to_string();
        let whisper_exe = models::ensure_tool(
            on_model,
            &data_dir,
            models::WHISPER_ENGINE_ID,
            models::WHISPER_CLI_NAMES,
            "install whisper.cpp (macOS: brew install whisper-cpp; Linux: build from \
             source or use your package manager) or enable the Groq cloud fallback \
             in Settings",
        )
        .await?;
        // A wanted-but-absent model that can't be downloaded (offline, CDN
        // outage) must not sink the meeting when another model is already on
        // disk — fall back to the best installed one, visibly.
        let (model_id, model_path) = match models::ensure(on_model, &data_dir, &model_id).await {
            Ok(path) => (model_id, path),
            Err(e) => match models::best_installed_asr_model(
                &data_dir,
                &model_id,
                opts.language.as_deref(),
            ) {
                Some((fallback_id, path)) => {
                    tracing::warn!(
                        wanted = %model_id, using = fallback_id, error = %e,
                        "model unavailable — using installed model instead"
                    );
                    // Human names, and no em-dash: the frontend already
                    // joins stage and detail with one.
                    let name = |id: &str| {
                        models::artifact(id)
                            .map(|a| a.display)
                            .unwrap_or(id)
                            .to_string()
                    };
                    emit_stage(
                        state,
                        on_stage,
                        meeting_id,
                        "ensuring-models",
                        Some(format!(
                            "{} unavailable, transcribing with installed {}",
                            name(&model_id),
                            name(fallback_id)
                        )),
                    );
                    (fallback_id.to_string(), path)
                }
                None => return Err(e),
            },
        };

        let whisper = local_tiers(
            state,
            on_stage,
            on_model,
            meeting_id,
            whisper_exe.clone(),
            model_path,
            &model_id,
            threads,
            &opts,
            &sample_src,
            use_gpu,
            &cancelled,
        )
        .await;
        // Internal engine flag (dormant: off unless set). Parakeet leads,
        // the unchanged whisper chain stays below it as the fallback.
        let mut tiers = if use_parakeet(engine_setting.as_deref(), opts.language.as_deref()) {
            let gpu_leads = whisper
                .tiers
                .first()
                .is_some_and(|t| tier_kind(t) == TierKind::Gpu);
            parakeet_tiers(on_model, &data_dir, &whisper_exe, gpu_leads, threads).await
        } else {
            Vec::new()
        };
        tiers.extend(whisper.tiers);
        GuardedAsr::chain(tiers).after_failures(whisper.gpu_failures)
    };

    // ---- prepare 16 kHz mono inputs ----
    pause_point(state)?;
    emit_stage(state, on_stage, meeting_id, "preparing-audio", None);
    // Intermediates (and their ASR checkpoints) live in the machine-local
    // scratch dir keyed by meeting id, never in the meeting's folder: a
    // title/date edit can rename that folder mid-run. Scratch an older build
    // left in the folder is adopted (checkpoints) or dropped first.
    let meeting_dir = mic_wav
        .as_ref()
        .or(system_wav.as_ref())
        .or(mixed_wav.as_ref())
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .expect("checked above: at least one recording file exists");
    let work_dir =
        fly_storage::scratch::prepare_meeting_scratch(&data_dir, meeting_id, Some(&meeting_dir))
            .map_err(|e| format!("couldn't create the transcription scratch folder: {e}"))?;
    let per_channel = mic_wav.is_some() && system_wav.is_some();
    let mut intermediates: Vec<PathBuf> = Vec::new();
    let prep = |src: &Path, name: &str| -> Result<PathBuf, String> {
        let dst = work_dir.join(name);
        // WAV or (recording storage v2) FLAC: the same samples either way.
        let (samples, rate) = fly_audio::mix::read_audio_mono(src).map_err(|e| e.to_string())?;
        let resampled = fly_audio::mix::resample_linear(&samples, rate, 16_000);
        fly_audio::mix::write_wav_mono_16(&dst, &resampled, 16_000).map_err(|e| e.to_string())?;
        Ok(dst)
    };

    let align_opts = AlignOptions::default();
    let mut language = None;
    let mut channels: Vec<Vec<fly_core::TranscriptSegment>> = Vec::new();
    let mut speakers: Vec<Speaker> = Vec::new();

    // A GPU failure mid-transcription surfaces as a one-line detail and the
    // batch retries on CPU (GuardedAsr) — the meeting always gets its
    // transcript.
    let on_fallback = |detail: String| {
        if asr.cloud_gave_up() {
            let mut gave_up = state.cloud_gave_up.lock().unwrap();
            gave_up.insert(meeting_id.to_string());
        }
        emit_stage(state, on_stage, meeting_id, "transcribing", Some(detail));
    };

    // Batch progress from the engine → a live "channel (engine 42%)" stage
    // detail naming the tier that is actually decoding. Percentages are
    // speech-time fractions (silence is never decoded), the honest measure
    // of remaining work on long recordings. Parentheses, not an em-dash:
    // the frontend already joins stage and detail with one.
    let progress_detail = |label: Option<&'static str>| {
        move |kind: TierKind, p: fly_asr::TranscribeProgress| {
            if let Some(detail) = transcribe_detail(kind, label, p) {
                emit_stage(state, on_stage, meeting_id, "transcribing", Some(detail));
            }
        }
    };

    let capturing = || recording_active(state);

    // Who spoke when. "Just you": no far-end speakers exist, so the engine
    // run is skipped and everything is attributed to You.
    let tell_apart = |track: &Path, speakers: Option<usize>| {
        let (track, diarizer) = (track.to_path_buf(), &diarizer);
        async move {
            if hint.just_you() {
                return Ok(Vec::new());
            }
            pause_point(state)?;
            let turns = diarizer
                .diarize(&track, &diarize_opts(speakers))
                .await
                .map_err(diarize_error)?;
            Ok(fly_diarize::drop_dust_clusters(turns))
        }
    };
    // Diarization is CPU work that needs only the audio. With the decoder on
    // a GPU or in the cloud it runs meanwhile; a CPU decoder wants every core
    // it is given, so there it comes after. Decided by the engine the run
    // starts with: if that one fails over to the CPU part-way, the two share
    // the cores (both below normal priority) for as long as diarization lasts.
    let side_by_side = asr.tier_kind() != TierKind::Cpu;
    let diarizing = || emit_stage(state, on_stage, meeting_id, "diarizing", None);
    // An event only: the run is still going (its diarization is), so it keeps
    // its marker, and a cancel goes through it.
    let paused = || {
        on_stage(PipelineProgress {
            meeting_id: meeting_id.into(),
            stage: crate::scheduler::WAITING_STAGE.into(),
            detail: Some(crate::scheduler::WAITING_FOR_RECORDING.into()),
            done: false,
            error: None,
        })
    };

    if per_channel {
        let mic_16k = prep(mic_wav.as_ref().unwrap(), "mic.16k.wav")?;
        pause_point(state)?;
        let sys_16k = prep(system_wav.as_ref().unwrap(), "system.16k.wav")?;
        intermediates.extend([mic_16k.clone(), sys_16k.clone()]);

        let transcribe = || async {
            emit_stage(
                state,
                on_stage,
                meeting_id,
                "transcribing",
                Some("your microphone".into()),
            );
            let mic_raw = guard_loops(
                asr.transcribe(
                    &mic_16k,
                    &opts,
                    &on_fallback,
                    &progress_detail(Some("your microphone")),
                    &cancelled,
                    &capturing,
                )
                .await?,
                "mic",
            );
            emit_stage(
                state,
                on_stage,
                meeting_id,
                "transcribing",
                Some("other participants".into()),
            );
            let sys_raw = guard_loops(
                asr.transcribe(
                    &sys_16k,
                    &opts,
                    &on_fallback,
                    &progress_detail(Some("other participants")),
                    &cancelled,
                    &capturing,
                )
                .await?,
                "system",
            );
            Ok((mic_raw, sys_raw))
        };
        let listen = || and_judge_gpus(state, &asr, transcribe());
        let ((mic_raw, sys_raw), turns) = transcribe_and_diarize(
            listen,
            tell_apart(&sys_16k, hint.system_clusters()),
            side_by_side,
            &cancelled,
            &capturing,
            &diarizing,
            &paused,
        )
        .await?;
        language = language
            .or(mic_raw.language.clone())
            .or(sys_raw.language.clone());

        // Cross-talk de-dup (§6.4, E1). Without a headset the built-in mic
        // re-captures the far-end played through the speakers, so the far-end
        // is transcribed on BOTH channels — double-counted and mislabelled
        // "You" on merge. Split into a clean near ("you") stream and one
        // far-end stream, keeping each duplicated run once from the better
        // source (measured: the system loopback). Genuine talk-over — DIFFERENT
        // words on the two channels at the same instant — has no cross-channel
        // token match and survives.
        let mut xtalk = fly_core::crosstalk::CrosstalkOptions::default();
        if let Some(window_ms) = xtalk_window_ms {
            // internal tuning knob (harness / engine re-tune); unset = shipped
            xtalk.window_ms = window_ms;
        }
        let split = fly_core::crosstalk::split_crosstalk(&mic_raw.words, &sys_raw.words, &xtalk);
        let echo_dropped = mic_raw.words.len().saturating_sub(split.you_words.len());
        if echo_dropped > 0 {
            tracing::info!(
                echo_dropped,
                mic_words = mic_raw.words.len(),
                "removed far-end cross-talk from the mic channel before alignment"
            );
        }

        emit_stage(state, on_stage, meeting_id, "aligning", None);
        channels.push(segments_from_single_speaker(
            &split.you_words,
            MIC_SPEAKER_KEY,
            &align_opts,
        ));
        channels.push(if hint.just_you() {
            segments_from_single_speaker(&split.far_words, MIC_SPEAKER_KEY, &align_opts)
        } else {
            align_words_to_speakers(&split.far_words, &turns, &align_opts)
        });

        speakers.push(Speaker {
            key: MIC_SPEAKER_KEY.into(),
            label: "You".into(),
        });
        collect_speakers(&mut speakers, &channels[1]);
    } else {
        // single-track path (imports, mic-only recordings). A compressed
        // recording no longer stores its mixdown: rebuild it, bit-identical
        // to the one capture wrote, so the ASR input doesn't change.
        let regenerated = crate::audio_store::regenerate_mixdown_for_asr(
            &recording,
            mixed_wav.as_deref(),
            mic_wav.as_deref(),
            system_wav.as_deref(),
            &work_dir,
        )?;
        if let Some(r) = &regenerated {
            intermediates.push(r.clone());
        }
        let src = regenerated
            .or(mixed_wav)
            .or(mic_wav)
            .or(system_wav)
            .expect("checked above");
        let track_16k = prep(&src, "track.16k.wav")?;
        intermediates.push(track_16k.clone());

        emit_stage(state, on_stage, meeting_id, "transcribing", None);
        let transcribe = || async {
            let raw = asr
                .transcribe(
                    &track_16k,
                    &opts,
                    &on_fallback,
                    &progress_detail(None),
                    &cancelled,
                    &capturing,
                )
                .await?;
            Ok(guard_loops(raw, "mixed"))
        };
        let listen = || and_judge_gpus(state, &asr, transcribe());
        let (raw, turns) = transcribe_and_diarize(
            listen,
            tell_apart(&track_16k, hint.mixed_clusters()),
            side_by_side,
            &cancelled,
            &capturing,
            &diarizing,
            &paused,
        )
        .await?;
        language = raw.language.clone();

        emit_stage(state, on_stage, meeting_id, "aligning", None);
        if hint.just_you() {
            // single track, just the user: everything is You
            let segments = segments_from_single_speaker(&raw.words, MIC_SPEAKER_KEY, &align_opts);
            speakers.push(Speaker {
                key: MIC_SPEAKER_KEY.into(),
                label: "You".into(),
            });
            channels.push(segments);
        } else {
            let segments = align_words_to_speakers(&raw.words, &turns, &align_opts);
            collect_speakers(&mut speakers, &segments);
            channels.push(segments);
        }
    }

    let transcript = Transcript {
        meeting_id: meeting_id.to_string(),
        language,
        engine: asr.engine_id(),
        segments: merge_channel_segments(channels),
        speakers,
    };

    // Last cancel gate: a deleted note must not get a transcript saved over
    // its (about to be purged) meeting row.
    if cancelled() {
        return Err(fly_asr::AsrError::Cancelled.to_string());
    }
    emit_stage(state, on_stage, meeting_id, "saving", None);
    {
        let storage = state.storage.lock().unwrap();
        storage
            .save_transcript(&transcript)
            .map_err(|e| e.to_string())?;
        // A previous run's polished variant references segment ids that no
        // longer exist — drop it (the chained polish pass rebuilds it).
        storage
            .clear_cleaned_transcript(meeting_id)
            .map_err(|e| e.to_string())?;
        // Now, not when the run was asked for: a run that fails leaves the
        // meeting with its old transcript and that transcript's language.
        if let Some(spoken) = language::canonical(&spoken) {
            if let Err(e) = storage.set_meeting_language(meeting_id, Some(spoken)) {
                tracing::warn!(meeting_id, error = %e, "couldn't save the meeting's language");
            }
        }
    }

    // 16 kHz intermediates and their checkpoints are pure derived data —
    // drop them once the transcript is saved. (A failed run keeps both; the
    // retry resumes from the checkpoint and overwrites the intermediates.)
    for f in &intermediates {
        if let Err(e) = std::fs::remove_file(f) {
            tracing::warn!(file = %f.file_name().unwrap_or_default().to_string_lossy(), error = %e, "could not remove 16k intermediate");
        }
        let _ = std::fs::remove_file(fly_asr::checkpoint::checkpoint_path_for(f));
        let _ = std::fs::remove_file(fly_diarize::checkpoint::checkpoint_path_for(f));
    }
    let _ = std::fs::remove_dir(&work_dir); // only once empty

    // release the per-meeting guard (on failure the scheduler clears it)
    state.pipeline_stage.lock().unwrap().remove(meeting_id);
    Ok(transcript)
}

/// What a re-diarize did, for the UI's toast ("N lines re-attributed").
#[derive(Clone, Serialize)]
pub struct ReDiarizeOutcome {
    pub changed_segments: usize,
    pub transcript: Transcript,
}

/// Re-run ONLY diarize → align → save on the existing audio + existing
/// transcript. ASR output and the polished text are never touched: segments
/// keep their ids, boundaries, words, and text — only per-segment speaker
/// keys and the label map change (fly_core::rediarize), mirrored onto the
/// cleaned variant via the shared segment ids. The pre-existing assignment
/// is snapshotted first so `revert_speaker_assignment` can restore it.
/// The caller chains extraction (best-effort) after this returns.
pub async fn re_diarize_with(
    state: &AppState,
    on_stage: StageSink<'_>,
    on_model: models::ProgressSink<'_>,
    meeting_id: &str,
) -> Result<ReDiarizeOutcome, String> {
    // Shares the per-meeting guard with the full pipeline. Claimed in the
    // same lock as the check, before the recording is read, so background
    // work (compression, retention) sees the meeting as busy from here on.
    {
        let mut stages = state.pipeline_stage.lock().unwrap();
        if stages.contains_key(meeting_id) {
            return Err("a pipeline is already running for this meeting".into());
        }
        stages.insert(meeting_id.to_string(), "starting".into());
    }
    let result = beside_recording(
        state,
        re_diarize_inner(state, on_stage, on_model, meeting_id),
    )
    .await;
    state.pipeline_stage.lock().unwrap().remove(meeting_id);
    result
}

async fn re_diarize_inner(
    state: &AppState,
    on_stage: StageSink<'_>,
    on_model: models::ProgressSink<'_>,
    meeting_id: &str,
) -> Result<ReDiarizeOutcome, String> {
    let (meeting, mut raw) = {
        let storage = state.storage.lock().unwrap();
        let meeting = storage.get_meeting(meeting_id).map_err(|e| e.to_string())?;
        let raw = storage
            .get_transcript(meeting_id)
            .map_err(|e| e.to_string())?
            .ok_or("transcribe this meeting before re-analyzing speakers")?;
        (meeting, raw)
    };
    let hint = speaker_hint(&meeting);
    let snapshot = fly_storage::SpeakerSnapshot::capture(&raw);
    let data_dir = state.data_dir.clone();

    let changed: Vec<String> = if hint.just_you() {
        // No engine run: attribute every segment to You.
        emit_stage(state, on_stage, meeting_id, "aligning", None);
        let mut changed = Vec::new();
        for seg in &mut raw.segments {
            if seg.speaker_key != MIC_SPEAKER_KEY {
                changed.push(seg.id.clone());
                seg.speaker_key = MIC_SPEAKER_KEY.to_string();
            }
        }
        raw.speakers = vec![Speaker {
            key: MIC_SPEAKER_KEY.into(),
            label: "You".into(),
        }];
        changed
    } else {
        let recording = meeting
            .recording
            .clone()
            .ok_or("meeting has no recording to re-analyze")?;
        emit_stage(state, on_stage, meeting_id, "ensuring-models", None);
        let sherpa_exe = models::ensure_tool(
            on_model,
            &data_dir,
            "sherpa-bin",
            &["sherpa-onnx-offline-speaker-diarization"],
            "install sherpa-onnx or report this platform in an issue",
        )
        .await?;
        let seg_model = models::ensure(on_model, &data_dir, "pyannote-seg").await?;
        let emb_model = models::ensure(on_model, &data_dir, "campplus-embedding").await?;
        let diarizer = fly_diarize::sherpa::SherpaDiarizeEngine {
            exe: sherpa_exe,
            segmentation_model: seg_model,
            embedding_model: emb_model,
            threads: sidecar_threads(),
            refine: diarize_refine(),
            // the user is waiting for this one: it doesn't pause
            resume: false,
        };

        let abs = |rel: &Option<String>| -> Option<PathBuf> {
            rel.as_ref()
                .map(|r| data_dir.join(r))
                .filter(|p| p.exists())
        };
        let mut mic_wav = abs(&recording.mic_path);
        let mut system_wav = abs(&recording.system_path);
        let mut mixed_wav = abs(&recording.mixed_path);
        if mic_wav.is_none()
            && system_wav.is_none()
            && mixed_wav.is_none()
            && restore_parked_recording(&data_dir, &recording)
        {
            mic_wav = abs(&recording.mic_path);
            system_wav = abs(&recording.system_path);
            mixed_wav = abs(&recording.mixed_path);
        }
        // Same channel strategy as the full pipeline: with both channels the
        // mic is a known speaker and only the system channel is diarized.
        let per_channel = mic_wav.is_some() && system_wav.is_some();
        if !per_channel && mic_wav.is_none() && system_wav.is_none() && mixed_wav.is_none() {
            return Err(ERR_NO_RECORDING_FILES.to_string());
        }

        emit_stage(state, on_stage, meeting_id, "preparing-audio", None);
        // scratch keyed by meeting id, like the full pipeline's
        let work_dir =
            fly_storage::scratch::prepare_meeting_scratch(&data_dir, meeting_id, None)
                .map_err(|e| format!("couldn't create the transcription scratch folder: {e}"))?;
        // A compressed recording's dropped mixdown is rebuilt bit-identically.
        let regenerated = if per_channel {
            None
        } else {
            crate::audio_store::regenerate_mixdown_for_asr(
                &recording,
                mixed_wav.as_deref(),
                mic_wav.as_deref(),
                system_wav.as_deref(),
                &work_dir,
            )?
        };
        let (src, num_clusters) = if per_channel {
            (system_wav.clone().unwrap(), hint.system_clusters())
        } else {
            let src = regenerated
                .clone()
                .or(mixed_wav)
                .or(mic_wav)
                .or(system_wav)
                .ok_or_else(|| ERR_NO_RECORDING_FILES.to_string())?;
            (src, hint.mixed_clusters())
        };
        let track_16k = work_dir.join("rediarize.16k.wav");
        let read = fly_audio::mix::read_audio_mono(&src).map_err(|e| e.to_string());
        if let Some(r) = &regenerated {
            let _ = std::fs::remove_file(r);
        }
        let (samples, rate) = read?;
        let resampled = fly_audio::mix::resample_linear(&samples, rate, 16_000);
        fly_audio::mix::write_wav_mono_16(&track_16k, &resampled, 16_000)
            .map_err(|e| e.to_string())?;

        emit_stage(state, on_stage, meeting_id, "diarizing", None);
        let diarized = diarizer
            .diarize(&track_16k, &diarize_opts(num_clusters))
            .await
            .map_err(|e| e.to_string());
        if let Err(e) = std::fs::remove_file(&track_16k) {
            tracing::warn!(file = %track_16k.file_name().unwrap_or_default().to_string_lossy(), error = %e, "could not remove 16k intermediate");
        }
        let _ = std::fs::remove_dir(&work_dir); // only once empty
        let turns = fly_diarize::drop_dust_clusters(diarized?);

        emit_stage(state, on_stage, meeting_id, "aligning", None);
        let protected = per_channel.then_some(MIC_SPEAKER_KEY);
        fly_core::rediarize::apply_turns(&mut raw, &turns, protected).changed
    };

    emit_stage(state, on_stage, meeting_id, "saving", None);
    {
        let storage = state.storage.lock().unwrap();
        storage.save_transcript(&raw).map_err(|e| e.to_string())?;
        // Mirror the new assignment onto the polished variant: it shares the
        // raw's segment ids, so its text stays exactly as polished.
        if let Some(mut cleaned) = storage
            .get_cleaned_transcript(meeting_id)
            .map_err(|e| e.to_string())?
        {
            let keys: std::collections::HashMap<&str, &str> = raw
                .segments
                .iter()
                .map(|s| (s.id.as_str(), s.speaker_key.as_str()))
                .collect();
            for seg in &mut cleaned.segments {
                if let Some(k) = keys.get(seg.id.as_str()) {
                    seg.speaker_key = (*k).to_string();
                }
            }
            cleaned.speakers = raw.speakers.clone();
            storage
                .save_cleaned_transcript(&cleaned)
                .map_err(|e| e.to_string())?;
        }
        let mut snap = snapshot;
        snap.changed_segments = changed.len();
        storage
            .save_speaker_snapshot(meeting_id, &snap)
            .map_err(|e| e.to_string())?;
    }
    Ok(ReDiarizeOutcome {
        changed_segments: changed.len(),
        transcript: raw,
    })
}

/// User-facing family of an ASR tier, threaded through progress details so
/// the transcribing stage always says which engine is decoding ("cloud 42%",
/// "GPU 42%", "CPU 42%") — the incident UI showed nothing, and the user
/// assumed a stuck run was parallel cloud work.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TierKind {
    Cloud,
    Gpu,
    Cpu,
}

/// Classify a tier for progress labels: cloud engines by the trait, local
/// ones by the chain label (only GPU tiers carry one — "whisper.cpp-vulkan"
/// / "whisper.cpp-metal"; the trait id can't tell the builds apart).
fn tier_kind(tier: &AsrTier) -> TierKind {
    if !tier.engine.is_local() {
        TierKind::Cloud
    } else if tier
        .label
        .is_some_and(|l| l.contains("vulkan") || l.contains("metal"))
    {
        TierKind::Gpu
    } else {
        TierKind::Cpu
    }
}

/// The "transcribing" stage detail for one progress event: engine family +
/// percent, the channel label around it when one exists, and an explicit
/// quota-wait notice instead of a fake spinner while the cloud pacer sleeps.
/// `None` when there is no work to report a fraction of.
fn transcribe_detail(
    kind: TierKind,
    channel: Option<&str>,
    p: fly_asr::TranscribeProgress,
) -> Option<String> {
    if p.total_ms == 0 {
        return None;
    }
    let pct = (p.done_ms * 100 / p.total_ms).min(100);
    let engine = match kind {
        TierKind::Cloud => "cloud",
        TierKind::Gpu => "GPU",
        TierKind::Cpu => "CPU",
    };
    // partial minutes round up — never promise less waiting than reality
    let wait_m = p.quota_wait_ms.map(|w| w.div_ceil(60_000).max(1));
    Some(match (channel, wait_m) {
        (None, None) => format!("{engine} {pct}%"),
        (None, Some(m)) => format!("{engine} {pct}%, waiting for cloud quota (~{m}m)"),
        (Some(c), None) => format!("{c} ({engine} {pct}%)"),
        (Some(c), Some(m)) => {
            format!("{c} ({engine} {pct}%, waiting for cloud quota ~{m}m)")
        }
    })
}

/// Internal engine selector (v2.5 PR 2.2). Not webview-settable (outside
/// the `consent.`/`capture.`/`ui.` allowlist) and not a Settings row: the
/// harness and hardware tests set it; everyone else stays on whisper.
/// Only the fully-local path honours it: with Groq on, Groq leads and the
/// local fallback chain below it stays whisper (Groq is whisper too).
pub const ENGINE_SETTING_KEY: &str = "asr.engine";
/// Same selector from the environment, for testing a dev build on real
/// meetings without touching the database. Wins over the setting.
pub const ENGINE_ENV_VAR: &str = "FLYONTHEWALL_ASR_ENGINE";
/// Internal override of the cross-talk dedup `window_ms` (engine re-tune).
pub const XTALK_WINDOW_SETTING_KEY: &str = "asr.xtalk_window_ms";

/// Whether this run should lead with Parakeet: only when the internal flag
/// asks for it AND the meeting is transcribed as English — parakeet-cli has
/// no language flag, so other languages and auto-detect stay on whisper.
fn use_parakeet(setting: Option<&str>, language: Option<&str>) -> bool {
    let wanted = std::env::var(ENGINE_ENV_VAR)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| setting.map(str::to_string));
    wants_parakeet(wanted.as_deref(), language)
}

/// Pure half of [`use_parakeet`] (testable without touching the env).
fn wants_parakeet(flag: Option<&str>, language: Option<&str>) -> bool {
    flag.map(str::trim) == Some("parakeet") && language == Some("en")
}

/// Parakeet tiers to put ahead of the whisper chain: the Vulkan build's
/// parakeet-cli when whisper's GPU benchmark already approved Vulkan and
/// that build carries one, then the CPU zip's. Best-effort — a missing CLI
/// or an undownloadable model yields no tiers (whisper transcribes, as it
/// would without the flag). A Parakeet GPU failure never pins whisper's
/// GPU verdict (`gpu_model_id: None`).
async fn parakeet_tiers(
    on_model: models::ProgressSink<'_>,
    data_dir: &Path,
    whisper_cpu_exe: &Path,
    gpu_leads: bool,
    threads: usize,
) -> Vec<AsrTier> {
    let cpu_cli = models::parakeet_cli_beside(whisper_cpu_exe);
    let gpu_cli = if gpu_leads {
        models::artifact("whisper-bin-vulkan")
            .and_then(|a| models::installed_path(data_dir, a))
            .and_then(|exe| models::parakeet_cli_beside(&exe))
    } else {
        None
    };
    if cpu_cli.is_none() && gpu_cli.is_none() {
        tracing::warn!("parakeet requested but no parakeet-cli is installed — using whisper");
        return Vec::new();
    }
    let model =
        match models::ensure_engine_model(on_model, data_dir, models::PARAKEET_MODEL_ID).await {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!(error = %e, "parakeet model unavailable — using whisper");
                return Vec::new();
            }
        };
    let engine = |exe: PathBuf| {
        Box::new(fly_asr::parakeet::ParakeetEngine {
            exe,
            model: model.clone(),
            threads,
            force_cpu: false,
            resume: true,
        }) as Box<dyn TranscriptionEngine>
    };
    let mut tiers = Vec::new();
    if let Some(exe) = gpu_cli {
        tiers.push(AsrTier {
            engine: engine(exe),
            label: Some("parakeet-vulkan"),
            gpu_model_id: None,
        });
    }
    if let Some(exe) = cpu_cli {
        tiers.push(AsrTier {
            engine: engine(exe),
            label: None,
            gpu_model_id: None,
        });
    }
    tiers
}

/// What a run says when a GPU tier fails and the next one takes over.
fn gpu_failover_notice(error: &str, next_is_gpu: bool) -> &'static str {
    let out_of_memory = fly_asr::vulkan::classify(error) == fly_asr::vulkan::GpuFault::Oom;
    match (out_of_memory, next_is_gpu) {
        (true, true) => "Out of graphics memory. Continuing on the other graphics card",
        (true, false) => "Out of graphics memory. Continuing on the CPU, which takes longer.",
        (false, true) => "GPU transcription failed — continuing on the other graphics card",
        (false, false) => "GPU transcription failed — continuing on CPU",
    }
}

/// One engine in the pipeline's fallback chain.
struct AsrTier {
    engine: Box<dyn TranscriptionEngine>,
    /// `Transcript::engine` label while this tier is active — the trait
    /// `id()` can't tell the Vulkan build from the CPU one (same engine).
    label: Option<&'static str>,
    /// Set when this tier decodes on the GPU: what a runtime failure of THIS
    /// tier (never of a cloud tier above it) is recorded under, see
    /// `gpu::record_runtime_failure`.
    gpu_model_id: Option<String>,
}

/// The pipeline's ASR with automatic, visible fallback down a chain of
/// engines (cloud → GPU-local → CPU-local): a tier that fails to launch,
/// exits nonzero, OOMs, or exhausts its cloud retries must never sink the
/// pipeline while a tier below it can still decode. The failed batch is
/// retried on the next tier and the rest of the run stays there; a GPU
/// tier's failure is reported via `runtime_failure` so the machine gets
/// pinned back to CPU for future meetings.
struct GuardedAsr {
    tiers: Vec<AsrTier>,
    active: std::sync::Mutex<usize>,
    /// (gpu_model_id, error) of each GPU tier that failed during this run.
    gpu_failures: std::sync::Mutex<Vec<(String, String)>>,
    /// The last tier that decoded a batch itself, rather than finding every
    /// one finished by an earlier run.
    decoded: std::sync::Mutex<Option<usize>>,
    /// Failed tiers' errors across every `transcribe` call of this run
    /// (marker-neutralised, see `without_markers`) so the system-channel
    /// call still reports the cloud error from the mic-channel call.
    earlier_failures: std::sync::Mutex<Vec<String>>,
}

/// Every marker string the job scheduler matches to decide a failure is
/// permanent (or a cancel). Text from an EARLIER tier must never carry one:
/// permanence is decided by the last tier alone.
fn without_markers(text: &str) -> String {
    let markers = [
        fly_asr::REJECTED_MARKER,
        fly_asr::CANCELLED_MARKER,
        crate::models::ENGINE_MISSING_MARKER,
        crate::models::DOWNLOAD_FAILED_MARKER,
        ERR_NO_RECORDING_FILES,
        PAUSED_MARKER,
        fly_sidecar::NON_ASCII_PATH_MARKER,
    ];
    let mut out = text.to_string();
    for m in markers {
        // same words, non-breaking spaces: reads identically, never matches
        out = out.replace(m, &m.replace(' ', "\u{a0}"));
    }
    out
}

impl GuardedAsr {
    #[cfg(test)]
    fn single(engine: Box<dyn TranscriptionEngine>) -> Self {
        Self::chain(vec![AsrTier {
            engine,
            label: None,
            gpu_model_id: None,
        }])
    }

    #[cfg(test)]
    fn with_cpu_fallback(
        primary: Box<dyn TranscriptionEngine>,
        primary_label: &'static str,
        cpu: Box<dyn TranscriptionEngine>,
        gpu_model_id: Option<String>,
    ) -> Self {
        Self::chain(vec![
            AsrTier {
                engine: primary,
                label: Some(primary_label),
                gpu_model_id,
            },
            AsrTier {
                engine: cpu,
                label: None,
                gpu_model_id: None,
            },
        ])
    }

    fn chain(tiers: Vec<AsrTier>) -> Self {
        assert!(!tiers.is_empty(), "GuardedAsr needs at least one engine");
        Self {
            tiers,
            active: std::sync::Mutex::new(0),
            gpu_failures: std::sync::Mutex::new(Vec::new()),
            decoded: std::sync::Mutex::new(None),
            earlier_failures: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// GPUs that already failed while this run was planned.
    fn after_failures(self, failures: Vec<(String, String)>) -> Self {
        self.gpu_failures.lock().unwrap().extend(failures);
        self
    }

    #[cfg(test)]
    fn failed_over(&self) -> bool {
        *self.active.lock().unwrap() > 0
    }

    /// What actually transcribed this meeting, for `Transcript::engine`.
    /// Engines that report a model tag (Parakeet) record it too, as
    /// `engine:model`; whisper/groq strings are unchanged.
    fn engine_id(&self) -> String {
        let tier = &self.tiers[*self.active.lock().unwrap()];
        let base = tier.label.unwrap_or(tier.engine.id());
        match tier.engine.model_tag() {
            Some(model) => format!("{base}:{model}"),
            None => base.to_string(),
        }
    }

    /// Where the next decode runs.
    fn tier_kind(&self) -> TierKind {
        tier_kind(&self.tiers[*self.active.lock().unwrap()])
    }

    /// The run started in the cloud and a local engine took over.
    fn cloud_gave_up(&self) -> bool {
        let active = &self.tiers[*self.active.lock().unwrap()];
        !self.tiers[0].engine.is_local() && active.engine.is_local()
    }

    /// Remember how the GPU tiers did: each failure once, however often this
    /// is called in a run, and the tier that transcribed the rest of it
    /// (`finished`), if there was anything left to decode.
    fn record_gpu_outcome(&self, storage: &fly_storage::Storage, finished: bool) {
        let active = *self.active.lock().unwrap();
        let tier = &self.tiers[active];
        let finished_on = match &tier.gpu_model_id {
            Some(key) => key.rsplit_once('|').map_or(key.as_str(), |(id, _)| id),
            None if tier.engine.is_local() => gpu::CPU,
            None => gpu::CLOUD,
        };
        for (key, error) in std::mem::take(&mut *self.gpu_failures.lock().unwrap()) {
            gpu::record_runtime_failure(storage, &key, &error, finished_on);
        }
        let decoded = *self.decoded.lock().unwrap() == Some(active);
        if let (true, Some(key)) = (finished && decoded, &tier.gpu_model_id) {
            gpu::record_success(storage, key);
        }
    }

    /// (gpu_model_id, error) of the first GPU tier that failed in this run.
    #[cfg(test)]
    fn runtime_failure(&self) -> Option<(String, String)> {
        self.gpu_failures.lock().unwrap().first().cloned()
    }

    /// `recording` stops a local engine between batches like a cancel, but
    /// the error says so ([`PAUSED_MARKER`]). A cloud tier carries on: it
    /// costs this computer next to nothing.
    #[allow(clippy::too_many_arguments)]
    async fn transcribe(
        &self,
        wav: &Path,
        opts: &TranscribeOptions,
        notify: &(dyn Fn(String) + Send + Sync),
        on_progress: &(dyn Fn(TierKind, fly_asr::TranscribeProgress) + Send + Sync),
        cancel: fly_asr::CancelFn<'_>,
        recording: fly_asr::CancelFn<'_>,
    ) -> Result<RawTranscript, String> {
        let mut fell_over_this_call = false;
        loop {
            let idx = *self.active.lock().unwrap();
            let tier = &self.tiers[idx];
            let kind = tier_kind(tier);
            // After a mid-call failover the next engine emits an immediate
            // 0% event; letting it through would clobber the failover notice
            // just shown. Progress resumes with the first batch.
            let after_first_batch = move |p: fly_asr::TranscribeProgress| {
                if p.decoded_now {
                    *self.decoded.lock().unwrap() = Some(idx);
                }
                if !fell_over_this_call || p.done_ms > 0 {
                    on_progress(kind, p);
                }
            };
            let paused = std::sync::atomic::AtomicBool::new(false);
            let stop = || {
                if cancel() {
                    return true;
                }
                let pause = tier.engine.is_local() && recording();
                paused.fetch_or(pause, std::sync::atomic::Ordering::SeqCst);
                pause
            };
            let err = match tier
                .engine
                .transcribe_with_progress(wav, opts, &after_first_batch, &stop)
                .await
            {
                Ok(raw) => return Ok(raw),
                Err(e) => e,
            };
            let msg = err.to_string();
            // An abort the user asked for is not a tier failure — falling
            // over would restart the work the cancel was meant to stop.
            // Nor is making way for a recording.
            if matches!(err, fly_asr::AsrError::Cancelled) {
                let paused = paused.load(std::sync::atomic::Ordering::SeqCst);
                return Err(if paused { PAUSED_MARKER.into() } else { msg });
            }
            // A path the sidecar could not read says nothing about the GPU:
            // it must not pin this model to CPU for future meetings.
            if let Some(model_id) = &tier.gpu_model_id {
                if gpu::blames_gpu(&msg) {
                    let mut failures = self.gpu_failures.lock().unwrap();
                    failures.push((model_id.clone(), msg.clone()));
                }
            }
            if idx + 1 >= self.tiers.len() {
                // The LAST tier's error leads (and alone decides whether the
                // scheduler retries); earlier tiers' errors follow, so a
                // cloud failure is not hidden behind the local one.
                let earlier = self.earlier_failures.lock().unwrap().clone();
                if earlier.is_empty() {
                    return Err(msg);
                }
                let earlier = earlier.join(" | ");
                tracing::error!(last = %msg, earlier = %earlier, "every transcription tier failed");
                return Err(format!("{msg} (earlier tier failures: {earlier})"));
            }
            self.earlier_failures.lock().unwrap().push(format!(
                "{}: {}",
                tier.label.unwrap_or(tier.engine.id()),
                without_markers(&msg)
            ));
            let next = &self.tiers[idx + 1];
            *self.active.lock().unwrap() = idx + 1;
            let ui = if tier.engine.id() == "parakeet" && next.engine.id() != "parakeet" {
                "Parakeet transcription failed — continuing with Whisper"
            } else if tier.engine.is_local() {
                gpu_failover_notice(&msg, next.gpu_model_id.is_some())
            } else {
                "Cloud transcription failed — continuing with local transcription"
            };
            tracing::warn!(error = %msg, "{ui}");
            notify(ui.into());
            fell_over_this_call = true;
        }
    }
}

/// Which OS shape the local-engine chain takes (parameterized so every
/// platform's plan is testable from any platform — only the current target's
/// variant is constructed outside tests).
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Debug)]
enum LocalOs {
    Windows,
    MacOs,
    Other,
}

const fn current_os() -> LocalOs {
    #[cfg(target_os = "windows")]
    {
        LocalOs::Windows
    }
    #[cfg(target_os = "macos")]
    {
        LocalOs::MacOs
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        LocalOs::Other
    }
}

/// Blueprint for one local whisper tier (pure data so the plan is testable
/// without touching disk or sidecars).
#[derive(Debug, PartialEq)]
struct LocalTierSpec {
    exe: PathBuf,
    force_cpu: bool,
    /// The GPU the Vulkan build must use.
    device: Option<fly_asr::vulkan::VulkanDevice>,
    label: Option<&'static str>,
    /// What to record if this (GPU) tier fails at runtime.
    gpu_pin: Option<String>,
}

/// The local whisper tiers for this machine, in fallback order. Used by BOTH
/// the local path and the Groq fallback, so enabling cloud transcription
/// never silently forfeits a GPU the benchmark already validated (the bug
/// behind the 11-hour CPU passes on a Vulkan-capable machine).
///
/// `gpus` are the graphics cards `gpu::plan` chose, best first (Windows only;
/// empty when the CPU was chosen or is faster, or the build is missing).
fn local_tier_specs(
    os: LocalOs,
    gpus: Vec<gpu::GpuTier>,
    cpu_exe: &Path,
    model_id: &str,
    use_gpu: bool,
    pinned_cpu: bool,
) -> Vec<LocalTierSpec> {
    match os {
        LocalOs::Windows => gpus
            .into_iter()
            .map(|gpu| LocalTierSpec {
                exe: gpu.exe,
                force_cpu: false,
                device: Some(gpu.device),
                label: Some("whisper.cpp-vulkan"),
                gpu_pin: Some(gpu.key),
            })
            .chain([LocalTierSpec {
                exe: cpu_exe.to_path_buf(),
                // On a GPU-capable build honor the off switch; the Windows
                // CPU build has no GPU backend and ignores it.
                force_cpu: !use_gpu,
                device: None,
                label: None,
                gpu_pin: None,
            }])
            .collect(),
        // macOS: whisper.cpp defaults to Metal, and on GPUs that Metal can't
        // actually serve (e.g. Intel-era Macs) ggml's Metal init aborts with
        // SIGABRT — that crash must not sink the meeting. Run Metal as a
        // guarded tier with a forced-CPU tier below, honoring a prior
        // runtime-failure pin so later meetings skip the doomed attempt.
        LocalOs::MacOs => {
            if use_gpu && !pinned_cpu {
                vec![
                    LocalTierSpec {
                        exe: cpu_exe.to_path_buf(),
                        force_cpu: false,
                        device: None,
                        label: Some("whisper.cpp-metal"),
                        gpu_pin: Some(model_id.to_string()),
                    },
                    LocalTierSpec {
                        exe: cpu_exe.to_path_buf(),
                        force_cpu: true,
                        device: None,
                        label: None,
                        gpu_pin: None,
                    },
                ]
            } else {
                vec![LocalTierSpec {
                    exe: cpu_exe.to_path_buf(),
                    force_cpu: true,
                    device: None,
                    label: None,
                    gpu_pin: None,
                }]
            }
        }
        LocalOs::Other => vec![LocalTierSpec {
            exe: cpu_exe.to_path_buf(),
            force_cpu: !use_gpu,
            device: None,
            label: None,
            gpu_pin: None,
        }],
    }
}

/// What [`local_tiers`] resolved.
struct LocalTiers {
    tiers: Vec<AsrTier>,
    /// A second instance of the best engine, for the cloud tier's spillover.
    spillover: Option<Box<dyn TranscriptionEngine>>,
    /// (gpu_model_id, error) of GPUs that failed their speed test just now.
    gpu_failures: Vec<(String, String)>,
}

/// Resolve the local whisper fallback chain for this machine: on Windows the
/// benchmark-gated Vulkan build leads when approved (running the one-time
/// speed test if there is no verdict yet), macOS runs guarded Metal, and the
/// CPU build always anchors the chain. Shared by the local path and the Groq
/// fallback so both see the same hardware. Also returns a second instance of
/// the chain's best engine for the cloud tier's quota spillover (resume off:
/// those one-off chunk decodes are recorded in the cloud checkpoint, a
/// nested whisper checkpoint beside a temp wav would be junk).
#[allow(clippy::too_many_arguments)]
async fn local_tiers(
    state: &AppState,
    on_stage: StageSink<'_>,
    on_model: models::ProgressSink<'_>,
    meeting_id: &str,
    cpu_exe: PathBuf,
    model_path: PathBuf,
    model_id: &str,
    threads: usize,
    opts: &TranscribeOptions,
    sample_src: &Path,
    use_gpu: bool,
    cancel: fly_asr::CancelFn<'_>,
) -> LocalTiers {
    let pinned_cpu = {
        let storage = state.storage.lock().unwrap();
        cpu_pinned_for_model(&storage, model_id)
    };
    #[cfg(target_os = "windows")]
    let plan = if use_gpu {
        emit_stage(state, on_stage, meeting_id, "benchmarking", None);
        let notify = |detail: String| {
            emit_stage(state, on_stage, meeting_id, "benchmarking", Some(detail));
        };
        gpu::plan(
            state,
            on_model,
            &notify,
            gpu::PlanRequest {
                cpu_exe: &cpu_exe,
                model_path: &model_path,
                model_id,
                threads,
                opts,
                sample_src,
                cancel,
            },
        )
        .await
    } else {
        gpu::Plan::default()
    };
    #[cfg(target_os = "windows")]
    let (gpus, gpu_failures, failures) = (plan.tiers, plan.failed, plan.failures);
    #[cfg(not(target_os = "windows"))]
    let (gpus, gpu_failures): (Vec<gpu::GpuTier>, _) = {
        let _ = (on_stage, on_model, meeting_id, opts, sample_src, cancel);
        (Vec::new(), Vec::new())
    };

    // Intel Macs never get the Metal tier: the PR #37 smoke test showed
    // Metal on an AMD GPU silently corrupting output (exit 0, one bogus
    // segment) — a failure mode no runtime crash guard can see. Runtime
    // sysctl, not cfg!(target_arch): the shipped binary is universal
    // (see gpu::is_apple_silicon). Apple Silicon keeps guarded Metal with
    // the same runtime-failure pin semantics as the Windows Vulkan tier.
    #[cfg(target_os = "macos")]
    let use_gpu = use_gpu && gpu::is_apple_silicon();
    let specs = local_tier_specs(current_os(), gpus, &cpu_exe, model_id, use_gpu, pinned_cpu);
    let engine = |spec: &LocalTierSpec, resume: bool| -> Box<dyn TranscriptionEngine> {
        let engine = fly_asr::whisper_cpp::WhisperCppEngine {
            exe: spec.exe.clone(),
            model: model_path.clone(),
            threads,
            force_cpu: spec.force_cpu,
            device: spec.device.clone(),
            resume,
        };
        #[cfg(target_os = "windows")]
        if let (Some(device), Some(key)) = (&spec.device, &spec.gpu_pin) {
            let (device, failures) = (device.clone(), failures.clone());
            return Box::new(gpu::GpuEngine::new(engine, device, key, failures));
        }
        Box::new(engine)
    };
    let spillover = specs.first().map(|spec| engine(spec, false));
    let tiers = specs
        .into_iter()
        .map(|spec| AsrTier {
            // completed batches survive crashes, restarts, and failovers —
            // the CPU tier resumes exactly where a failed GPU tier stopped
            engine: engine(&spec, true),
            label: spec.label,
            gpu_model_id: spec.gpu_pin,
        })
        .collect();
    LocalTiers {
        tiers,
        spillover,
        gpu_failures,
    }
}

/// Whether a stored GPU verdict pins this machine (and model) to CPU — a
/// benchmark that measured CPU faster, or a recorded GPU runtime failure
/// (e.g. the macOS Metal abort). Invalidated by a model change, like the
/// verdict itself.
fn cpu_pinned_for_model(storage: &fly_storage::Storage, model_id: &str) -> bool {
    gpu::stored(storage).is_some_and(|b| b.verdict == "cpu" && b.model_id == model_id)
}

/// Recovery for a meeting folder wrongly parked under `recordings/_unlinked/`:
/// if the folder `recording_json` points at is missing but a folder with the
/// same name sits in `_unlinked/`, move it back. Returns whether a restore
/// happened (the caller then re-resolves paths). Restoring is safe: parking
/// was a plain rename, and the relative paths in `recording_json` are
/// unchanged by the round trip.
fn restore_parked_recording(data_dir: &Path, rec: &fly_core::RecordingRef) -> bool {
    let Some(rel) = fly_storage::recording_dir_rel(rec) else {
        return false;
    };
    // Only ever `recordings/<folder>`, a plain name inside the data dir.
    let Some(expected) = fly_storage::contained_recordings_dir(data_dir, &rel)
        .filter(|p| p.parent() == Some(data_dir.join("recordings").as_path()))
    else {
        return false;
    };
    let Some(name) = expected.file_name() else {
        return false;
    };
    let parked = data_dir.join("recordings").join("_unlinked").join(name);
    if expected.exists() || !parked.is_dir() {
        return false;
    }
    match std::fs::rename(&parked, &expected) {
        Ok(()) => {
            tracing::info!(
                "restored meeting folder from recordings/_unlinked (was parked by a raced migration)"
            );
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not restore parked meeting folder");
            false
        }
    }
}

/// Engine-agnostic hallucination guard: collapse consecutive-repetition loops
/// in the raw word stream (whisper and cloud engines both produce them) so a
/// stuck decoder can never flood a transcript. Collapses are logged — they
/// are evidence of an upstream decoding problem worth seeing in the logs.
fn guard_loops(raw: RawTranscript, channel: &str) -> RawTranscript {
    let (words, runs) = collapse_loops(raw.words);
    for run in &runs {
        tracing::warn!(
            channel,
            phrase_words = run.phrase.split_whitespace().count(),
            reps = run.reps,
            start_ms = run.start_ms,
            end_ms = run.end_ms,
            "collapsed ASR repetition loop"
        );
    }
    RawTranscript { words, ..raw }
}

/// Register display labels for every speaker key seen in the segments.
/// Diarized speakers are numbered by FIRST APPEARANCE ("Speaker 1, 2, …"),
/// not by raw cluster id: dropping dust clusters leaves sparse ids (spk_1,
/// spk_3), and "Speaker 2 / Speaker 4" for two people reads as a bug. The
/// fallback cluster becomes "Unknown"; "mic" is pre-registered as "You".
fn collect_speakers(speakers: &mut Vec<Speaker>, segments: &[fly_core::TranscriptSegment]) {
    let mut next = 1 + speakers
        .iter()
        .filter(|s| s.label.starts_with("Speaker "))
        .count();
    for seg in segments {
        if speakers.iter().any(|s| s.key == seg.speaker_key) {
            continue;
        }
        let label = match seg.speaker_key.strip_prefix("spk_") {
            Some("unknown") => "Unknown".to_string(),
            Some(_) => {
                let l = format!("Speaker {next}");
                next += 1;
                l
            }
            None => seg.speaker_key.clone(),
        };
        speakers.push(Speaker {
            key: seg.speaker_key.clone(),
            label,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fly_core::TranscriptSegment;

    fn seg(key: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: "x".into(),
            speaker_key: key.into(),
            start_ms: 0,
            end_ms: 0,
            text: String::new(),
            words: vec![],
        }
    }

    /// "Keep local" beats the Groq toggle and the cloud tier; without it the
    /// user's ASR choice stands.
    #[test]
    fn keep_local_meetings_never_use_cloud_asr() {
        assert!(super::cloud_asr_allowed(true, "balanced", false));
        assert!(super::cloud_asr_allowed(false, "cloud", false));
        assert!(!super::cloud_asr_allowed(true, "balanced", true));
        assert!(!super::cloud_asr_allowed(false, "cloud", true));
        assert!(!super::cloud_asr_allowed(false, "balanced", false));
    }

    /// A meeting folder wrongly parked under `recordings/_unlinked/` (raced
    /// migration) is moved back so the recording paths resolve again; a
    /// second call (or a genuinely missing folder) is a no-op.
    #[test]
    fn parked_recording_folder_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let rec = fly_core::RecordingRef {
            mic_path: Some("recordings/2026-07-02 TB 1 1/recording.mic.wav".into()),
            system_path: None,
            mixed_path: None,
            playback_path: None,
            duration_ms: 1000,
        };
        let parked = dir.path().join("recordings/_unlinked/2026-07-02 TB 1 1");
        std::fs::create_dir_all(&parked).unwrap();
        std::fs::write(parked.join("recording.mic.wav"), b"RIFF").unwrap();

        assert!(restore_parked_recording(dir.path(), &rec));
        assert!(dir
            .path()
            .join("recordings/2026-07-02 TB 1 1/recording.mic.wav")
            .exists());
        assert!(!parked.exists());
        // already restored → nothing left to do
        assert!(!restore_parked_recording(dir.path(), &rec));
    }

    /// Only a plain `recordings/<folder>` is ever restored: a recording path
    /// that points anywhere else moves nothing.
    #[test]
    fn parked_restore_only_targets_a_recordings_folder() {
        let dir = tempfile::tempdir().unwrap();
        let parked = dir.path().join("recordings/_unlinked/x");
        std::fs::create_dir_all(&parked).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let abs = outside.path().join("x").join("a.wav");
        for path in [
            "recordings/../x/a.wav".to_string(),
            "x/a.wav".to_string(),
            "recordings/sub/x/a.wav".to_string(),
            abs.to_string_lossy().into_owned(),
        ] {
            let rec = fly_core::RecordingRef {
                mic_path: Some(path.clone()),
                system_path: None,
                mixed_path: None,
                playback_path: None,
                duration_ms: 1000,
            };
            assert!(!restore_parked_recording(dir.path(), &rec), "{path}");
            assert!(parked.is_dir(), "{path}");
        }
        assert!(!dir.path().join("x").exists());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn speakers_are_numbered_contiguously_by_appearance() {
        // Dust-dropping leaves sparse cluster ids (spk_1, spk_3); labelling by
        // id would show "Speaker 2 / Speaker 4". Number by first appearance.
        let mut speakers = vec![Speaker {
            key: MIC_SPEAKER_KEY.into(),
            label: "You".into(),
        }];
        let segs = [seg("spk_1"), seg("spk_1"), seg("spk_3"), seg("spk_unknown")];
        collect_speakers(&mut speakers, &segs);
        let label = |k: &str| speakers.iter().find(|s| s.key == k).unwrap().label.clone();
        assert_eq!(label(MIC_SPEAKER_KEY), "You");
        assert_eq!(label("spk_1"), "Speaker 1");
        assert_eq!(label("spk_3"), "Speaker 2");
        assert_eq!(label("spk_unknown"), "Unknown");
    }

    /// Cloud engine whose every request is rejected (413-style).
    struct RejectingCloud;
    #[async_trait::async_trait]
    impl TranscriptionEngine for RejectingCloud {
        fn id(&self) -> &'static str {
            "groq"
        }
        fn is_local(&self) -> bool {
            false
        }
        async fn transcribe(
            &self,
            _wav: &Path,
            _opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            Err(fly_asr::AsrError::Rejected(
                "groq returned 413 Payload Too Large: {}".into(),
            ))
        }
    }

    // ------------------------------------ transcription beside diarization

    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::time::Duration;
    use tokio::time::sleep;

    fn one_turn() -> Vec<fly_core::SpeakerTurn> {
        vec![fly_core::SpeakerTurn {
            speaker_key: "spk_0".into(),
            start_ms: 0,
            end_ms: 900,
        }]
    }

    /// Set when dropped: a stand-in for a sidecar that must not be left
    /// behind (or cut off).
    struct Running<'a>(&'a AtomicBool);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }

    type Outcome = Result<(&'static str, Vec<fly_core::SpeakerTurn>), String>;

    async fn both<H: std::future::Future<Output = Result<&'static str, String>>>(
        listen: impl Fn() -> H,
        tell_apart: impl std::future::Future<Output = Result<Vec<fly_core::SpeakerTurn>, String>>,
        side_by_side: bool,
        cancelled: fly_asr::CancelFn<'_>,
        recording: fly_asr::CancelFn<'_>,
    ) -> (Outcome, Vec<&'static str>) {
        let told = std::sync::Mutex::new(Vec::new());
        let on_diarizing = || told.lock().unwrap().push("diarizing");
        let on_paused = || told.lock().unwrap().push("paused");
        let run = transcribe_and_diarize(
            listen,
            tell_apart,
            side_by_side,
            cancelled,
            recording,
            &on_diarizing,
            &on_paused,
        );
        let out = tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .expect("it ends");
        (out, told.into_inner().unwrap())
    }

    /// Each side waits for the other to have started: only possible when they
    /// overlap. The same two sides one after the other give the same result.
    #[tokio::test(start_paused = true)]
    async fn side_by_side_really_overlaps_and_the_result_is_the_same() {
        let (asr_on, diar_on) = (AtomicBool::new(false), AtomicBool::new(false));
        let meet = |me: &AtomicBool, other: &AtomicBool| {
            me.store(true, SeqCst);
            other.load(SeqCst)
        };
        let listen = || async {
            while !meet(&asr_on, &diar_on) {
                sleep(Duration::from_millis(10)).await;
            }
            Ok("words")
        };
        let tell_apart = async {
            while !meet(&diar_on, &asr_on) {
                sleep(Duration::from_millis(10)).await;
            }
            sleep(Duration::from_secs(5)).await;
            Ok(one_turn())
        };
        let (overlapped, told) = both(listen, tell_apart, true, &|| false, &|| true).await;
        // the transcription ended first: only then is it "diarizing"
        assert_eq!(told, ["diarizing"]);

        let heard = AtomicBool::new(false);
        let listen = || async {
            sleep(Duration::from_secs(5)).await;
            heard.store(true, SeqCst);
            Ok("words")
        };
        let tell_apart = async {
            assert!(
                heard.load(SeqCst),
                "a CPU decoder has the machine to itself"
            );
            Ok(one_turn())
        };
        let (serial, _) = both(listen, tell_apart, false, &|| false, &|| true).await;
        assert_eq!(overlapped, serial);
    }

    /// A failure on either side, or a cancel, ends the run at once and takes
    /// the other side's process with it.
    #[tokio::test(start_paused = true)]
    async fn a_failure_or_a_cancel_stops_both_sides() {
        let minutes = || sleep(Duration::from_secs(600));
        let stopped = AtomicBool::new(false);
        let listen = || async {
            sleep(Duration::from_secs(1)).await;
            Err::<&str, _>("whisper crashed".to_string())
        };
        let tell_apart = async {
            let _running = Running(&stopped);
            minutes().await;
            Ok(one_turn())
        };
        let (out, _) = both(listen, tell_apart, true, &|| false, &|| true).await;
        assert_eq!(out, Err("whisper crashed".into()));
        assert!(stopped.load(SeqCst));

        let stopped = AtomicBool::new(false);
        let listen = || async {
            let _running = Running(&stopped);
            minutes().await;
            Ok("words")
        };
        let tell_apart = async {
            sleep(Duration::from_secs(1)).await;
            Err("sherpa crashed".to_string())
        };
        let (out, _) = both(listen, tell_apart, true, &|| false, &|| true).await;
        assert_eq!(out, Err("sherpa crashed".into()));
        assert!(stopped.load(SeqCst));

        // cancelled while only diarization is left, both ways round
        for side_by_side in [true, false] {
            let (stopped, cancel) = (AtomicBool::new(false), AtomicBool::new(false));
            let tell_apart = async {
                let _running = Running(&stopped);
                sleep(Duration::from_secs(1)).await;
                cancel.store(true, SeqCst);
                minutes().await;
                Ok(one_turn())
            };
            let cancelled = || cancel.load(SeqCst);
            let listen = || async { Ok("words") };
            let (out, _) = both(listen, tell_apart, side_by_side, &cancelled, &|| true).await;
            assert_eq!(out, Err(fly_asr::CANCELLED_MARKER.into()));
            assert!(stopped.load(SeqCst));
        }
    }

    /// A recording starts: the transcription stops after its batch, the
    /// diarization sidecar is let finish before the run ends as paused.
    #[tokio::test(start_paused = true)]
    async fn a_pause_lets_the_diarization_sidecar_finish() {
        let finished = AtomicBool::new(false);
        let listen = || async {
            sleep(Duration::from_secs(1)).await;
            Err::<&str, _>(PAUSED_MARKER.to_string())
        };
        let tell_apart = async {
            sleep(Duration::from_secs(40)).await;
            finished.store(true, SeqCst);
            // saved; its refinement waits too
            Err(PAUSED_MARKER.to_string())
        };
        let (out, told) = both(listen, tell_apart, true, &|| false, &|| true).await;
        assert_eq!(out, Err(PAUSED_MARKER.into()));
        assert!(finished.load(SeqCst));
        assert_eq!(told, ["paused"], "not diarizing: the files aren't done");

        // a cloud transcription goes on past the diarization's pause
        let heard = AtomicBool::new(false);
        let listen = || async {
            sleep(Duration::from_secs(5)).await;
            heard.store(true, SeqCst);
            Ok("words")
        };
        let tell_apart = async { Err(PAUSED_MARKER.to_string()) };
        let (out, _) = both(listen, tell_apart, true, &|| false, &|| true).await;
        assert_eq!(out, Err(PAUSED_MARKER.into()));
        assert!(heard.load(SeqCst));
    }

    /// The recording ends before the sidecar does: the transcription picks up
    /// at once, and the sidecar is neither waited for nor lost.
    #[tokio::test(start_paused = true)]
    async fn the_transcription_resumes_while_the_sidecar_still_runs() {
        let t0 = tokio::time::Instant::now();
        let recording = || (1.0..10.0).contains(&t0.elapsed().as_secs_f64());
        let started = std::sync::atomic::AtomicUsize::new(0);
        let listen = || async {
            if started.fetch_add(1, SeqCst) == 0 {
                sleep(Duration::from_secs(1)).await;
                return Err(PAUSED_MARKER.to_string());
            }
            sleep(Duration::from_secs(20)).await;
            assert!(t0.elapsed() < Duration::from_secs(32));
            Ok("words")
        };
        let tell_apart = async {
            sleep(Duration::from_secs(40)).await;
            Ok(one_turn())
        };
        let (out, told) = both(listen, tell_apart, true, &|| false, &recording).await;
        assert_eq!(out, Ok(("words", one_turn())));
        assert_eq!(started.load(SeqCst), 2);
        assert_eq!(told, ["paused", "diarizing"]);
        assert!(t0.elapsed() < Duration::from_secs(41), "side by side");
    }

    #[test]
    fn only_a_cpu_decoder_keeps_the_machine_to_itself() {
        let kind = |engine: Box<dyn TranscriptionEngine>, label| {
            GuardedAsr::chain(vec![AsrTier {
                engine,
                label,
                gpu_model_id: None,
            }])
            .tier_kind()
        };
        assert_eq!(kind(Box::new(FixedLocal), None), TierKind::Cpu);
        let vulkan = kind(Box::new(FixedLocal), Some("whisper.cpp-vulkan"));
        assert_eq!(vulkan, TierKind::Gpu);
        assert_eq!(kind(Box::new(RejectingCloud), None), TierKind::Cloud);
    }

    /// On the real batch loop and its checkpoints: decodes until `left` runs
    /// out, then fails.
    struct Batches {
        id: &'static str,
        local: bool,
        left: std::sync::Arc<std::sync::atomic::AtomicIsize>,
        decoded: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        model: PathBuf,
    }
    #[async_trait::async_trait]
    impl TranscriptionEngine for Batches {
        fn id(&self) -> &'static str {
            self.id
        }
        fn is_local(&self) -> bool {
            self.local
        }
        async fn transcribe(
            &self,
            wav: &Path,
            opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            self.transcribe_with_progress(wav, opts, &|_| {}, &|| false)
                .await
        }
        async fn transcribe_with_progress(
            &self,
            wav: &Path,
            opts: &TranscribeOptions,
            on_progress: fly_asr::TranscribeProgressFn<'_>,
            cancel: fly_asr::CancelFn<'_>,
        ) -> fly_asr::Result<RawTranscript> {
            use std::sync::atomic::Ordering::SeqCst;
            fly_asr::batch::transcribe_batched(
                self.id,
                &self.model,
                wav,
                opts,
                true,
                None,
                on_progress,
                cancel,
                |_, _| async move {
                    if self.left.fetch_sub(1, SeqCst) <= 0 {
                        return Err(fly_asr::AsrError::Network("down".into()));
                    }
                    self.decoded.fetch_add(1, SeqCst);
                    FixedLocal.transcribe(wav, opts).await
                },
            )
            .await
        }
    }

    /// Back-to-back meetings with a flaky cloud: it fails, the local engine
    /// takes over, a recording pauses the run. Resumed, the run starts at the
    /// cloud again, which works for a moment and fails again. The local
    /// batches must still be there, or no gap between meetings is ever long
    /// enough to finish.
    #[tokio::test]
    async fn local_batches_survive_a_resume_that_starts_at_the_cloud() {
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let (wav, model) = (dir.path().join("t.16k.wav"), dir.path().join("m.bin"));
        std::fs::write(&model, b"x").unwrap();
        let mut samples = Vec::new();
        for _ in 0..4 {
            samples.extend(std::iter::repeat_n(0.0f32, 16_000 * 15));
            samples.extend((0..16_000 * 100).map(|i| 0.4 * (i as f32 * 0.3).sin()));
        }
        fly_audio::mix::write_wav_mono_16(&wav, &samples, 16_000).unwrap();
        let cloud_left = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(1));
        let local_decoded = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let run = |pause_after: usize| {
            let tier = |id, local, left, decoded| AsrTier {
                engine: Box::new(Batches {
                    id,
                    local,
                    left,
                    decoded,
                    model: model.clone(),
                }) as Box<dyn TranscriptionEngine>,
                label: None,
                gpu_model_id: None,
            };
            let plenty = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(99));
            let asr = GuardedAsr::chain(vec![
                tier("groq", false, cloud_left.clone(), Default::default()),
                tier("whisper.cpp", true, plenty, local_decoded.clone()),
            ]);
            let (wav, local_decoded) = (wav.clone(), local_decoded.clone());
            async move {
                let recording = || local_decoded.load(SeqCst) >= pause_after;
                let opts = TranscribeOptions::default();
                let out = asr
                    .transcribe(&wav, &opts, &|_| {}, &|_, _| {}, &|| false, &recording)
                    .await
                    .map(|_| ());
                assert!(asr.cloud_gave_up());
                out
            }
        };
        assert_eq!(run(2).await, Err(PAUSED_MARKER.to_string()));
        assert_eq!(local_decoded.load(SeqCst), 2);
        cloud_left.store(1, SeqCst); // one more cloud batch, then down again
        assert_eq!(run(99).await, Ok(()));
        assert_eq!(local_decoded.load(SeqCst), 4, "no local batch twice");
    }

    /// A pause ends the run early, but what it learned about the GPU must
    /// hold when it resumes, or every gap between meetings starts with the
    /// same GPU failure. A run that failed altogether says nothing about it.
    #[tokio::test]
    async fn a_gpu_failure_is_remembered_across_a_pause() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::init_with(
            dir.path().to_path_buf(),
            std::sync::Arc::new(fly_secrets::MemorySecretStore::default()),
        )
        .unwrap();
        let asr = GuardedAsr::with_cpu_fallback(
            Box::new(RejectingCloud),
            "whisper.cpp-vulkan",
            Box::new(FixedLocal),
            Some("ggml-small-q5_1".into()),
        );
        let opts = TranscribeOptions::default();
        asr.transcribe(
            Path::new("x"),
            &opts,
            &|_| {},
            &|_, _| {},
            &|| false,
            &|| false,
        )
        .await
        .unwrap();
        let pinned = || cpu_pinned_for_model(&state.storage.lock().unwrap(), "ggml-small-q5_1");
        pin_failed_gpu(&state, &asr, Some(&"whisper crashed".to_string()));
        assert!(!pinned());
        pin_failed_gpu(&state, &asr, Some(&PAUSED_MARKER.to_string()));
        assert!(pinned());
    }

    /// A GPU that hung and handed over, then the diarization beside it fails:
    /// the run ends before the transcription does, and still remembers the GPU.
    #[tokio::test]
    async fn a_gpu_failure_outlives_a_failed_diarization() {
        struct Endless;
        #[async_trait::async_trait]
        impl TranscriptionEngine for Endless {
            fn id(&self) -> &'static str {
                "whisper.cpp"
            }
            fn is_local(&self) -> bool {
                true
            }
            async fn transcribe(
                &self,
                _: &Path,
                _: &TranscribeOptions,
            ) -> fly_asr::Result<RawTranscript> {
                std::future::pending().await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let secrets = std::sync::Arc::new(fly_secrets::MemorySecretStore::default());
        let state = AppState::init_with(dir.path().to_path_buf(), secrets).unwrap();
        let asr = GuardedAsr::chain(vec![
            tier(Box::new(FailingLocalGpu), None, Some("Card|m")),
            tier(Box::new(Endless), None, None),
        ]);
        let opts = TranscribeOptions::default();
        let (wav, quiet) = (Path::new("unused.wav"), |_: String| {});
        let no = || false;
        let listen = || {
            let run = asr.transcribe(wav, &opts, &quiet, &|_, _| {}, &no, &no);
            and_judge_gpus(&state, &asr, run)
        };
        let diarize = async {
            sleep(Duration::from_millis(50)).await;
            Err("diarization crashed".to_string())
        };
        let ended = transcribe_and_diarize(listen, diarize, true, &no, &no, &|| {}, &|| {});
        assert_eq!(ended.await.unwrap_err(), "diarization crashed");
        let stored = state.storage.lock().unwrap().get_setting(gpu::FAILURES_KEY);
        let failed: std::collections::BTreeMap<String, gpu::Failure> =
            serde_json::from_str(&stored.unwrap().unwrap()).unwrap();
        assert_eq!(failed["Card|m"].finished_on, gpu::CPU);
        assert_eq!(failed["Card|m"].in_a_row, 1);
    }

    /// Asks whether to stop, like every engine does before each batch, and
    /// transcribes if not.
    struct Asking {
        local: bool,
    }
    #[async_trait::async_trait]
    impl TranscriptionEngine for Asking {
        fn id(&self) -> &'static str {
            "asking"
        }
        fn is_local(&self) -> bool {
            self.local
        }
        async fn transcribe(
            &self,
            wav: &Path,
            opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            FixedLocal.transcribe(wav, opts).await
        }
        async fn transcribe_with_progress(
            &self,
            wav: &Path,
            opts: &TranscribeOptions,
            _on_progress: fly_asr::TranscribeProgressFn<'_>,
            cancel: fly_asr::CancelFn<'_>,
        ) -> fly_asr::Result<RawTranscript> {
            if cancel() {
                return Err(fly_asr::AsrError::Cancelled);
            }
            self.transcribe(wav, opts).await
        }
    }

    /// While a recording runs, a local engine stops and says why; a cloud one
    /// carries on. The user's cancel stops both and stays a cancel. Neither
    /// falls over to the next engine.
    #[tokio::test]
    async fn a_recording_pauses_local_engines_only() {
        let run = |local: bool, cancelled: bool| async move {
            let asr = GuardedAsr::with_cpu_fallback(
                Box::new(Asking { local }),
                "first",
                Box::new(FixedLocal),
                None,
            );
            let result = asr
                .transcribe(
                    Path::new("unused.wav"),
                    &TranscribeOptions::default(),
                    &|_| {},
                    &|_, _| {},
                    &|| cancelled,
                    &|| true,
                )
                .await
                .map(|_| ());
            assert!(!asr.failed_over());
            result
        };
        assert_eq!(run(true, false).await, Err(PAUSED_MARKER.to_string()));
        assert_eq!(run(false, false).await, Ok(()));
        for local in [true, false] {
            let cancelled = Err(fly_asr::CANCELLED_MARKER.to_string());
            assert_eq!(run(local, true).await, cancelled);
        }
    }

    /// Local engine returning a fixed one-word transcript.
    struct FixedLocal;
    #[async_trait::async_trait]
    impl TranscriptionEngine for FixedLocal {
        fn id(&self) -> &'static str {
            "whisper.cpp"
        }
        fn is_local(&self) -> bool {
            true
        }
        async fn transcribe(
            &self,
            _wav: &Path,
            _opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            Ok(RawTranscript {
                language: Some("en".into()),
                words: vec![fly_core::Word {
                    text: "local".into(),
                    start_ms: 0,
                    end_ms: 100,
                }],
                segments: vec![],
            })
        }
    }

    #[tokio::test]
    async fn rejected_cloud_request_falls_back_to_local_engine() {
        let asr = GuardedAsr::with_cpu_fallback(
            Box::new(RejectingCloud),
            "groq",
            Box::new(FixedLocal),
            None,
        );
        let notes = std::sync::Mutex::new(Vec::new());
        let notify = |d: String| notes.lock().unwrap().push(d);
        let raw = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &notify,
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .expect("fallback must rescue the meeting");
        assert_eq!(raw.words[0].text, "local");
        assert!(asr.failed_over());
        assert_eq!(asr.engine_id(), "whisper.cpp");
        // no GPU model involved — nothing to re-pin
        assert!(asr.runtime_failure().is_none());
        let notes = notes.lock().unwrap();
        assert!(
            notes[0].contains("Cloud transcription failed"),
            "user-visible detail should name the cloud, got: {notes:?}"
        );
    }

    /// Stand-in for ParakeetEngine: reports a model tag, optionally fails.
    struct FakeParakeet {
        fail: bool,
    }
    #[async_trait::async_trait]
    impl TranscriptionEngine for FakeParakeet {
        fn id(&self) -> &'static str {
            "parakeet"
        }
        fn is_local(&self) -> bool {
            true
        }
        fn model_tag(&self) -> Option<String> {
            Some("ggml-parakeet-tdt-0.6b-v3-q8_0".into())
        }
        async fn transcribe(
            &self,
            _wav: &Path,
            _opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            if self.fail {
                return Err(fly_asr::AsrError::Engine("parakeet-cli exited".into()));
            }
            Ok(RawTranscript {
                language: Some("en".into()),
                words: vec![fly_core::Word {
                    text: "parakeet".into(),
                    start_ms: 0,
                    end_ms: 100,
                }],
                segments: vec![],
            })
        }
    }

    /// The internal ASR keys must never become webview-settable: a page
    /// script could otherwise switch engines or retune dedup silently.
    #[test]
    fn internal_asr_keys_are_not_webview_settable() {
        assert!(!crate::commands::is_webview_setting_key(ENGINE_SETTING_KEY));
        assert!(!crate::commands::is_webview_setting_key(
            XTALK_WINDOW_SETTING_KEY
        ));
    }

    #[test]
    fn parakeet_flag_only_routes_english() {
        assert!(wants_parakeet(Some("parakeet"), Some("en")));
        assert!(wants_parakeet(Some(" parakeet "), Some("en")));
        // other languages and auto-detect stay on whisper
        assert!(!wants_parakeet(Some("parakeet"), Some("de")));
        assert!(!wants_parakeet(Some("parakeet"), None));
        // dormant by default: no flag, or any other value → whisper
        assert!(!wants_parakeet(None, Some("en")));
        assert!(!wants_parakeet(Some("whisper"), Some("en")));
    }

    /// The transcript records engine AND model for Parakeet; whisper's
    /// engine string is untouched.
    #[tokio::test]
    async fn parakeet_transcripts_record_engine_and_model() {
        let asr = GuardedAsr::chain(vec![
            tier(Box::new(FakeParakeet { fail: false }), None, None),
            tier(Box::new(FixedLocal), None, None),
        ]);
        let raw = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &|_| {},
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .unwrap();
        assert_eq!(raw.words[0].text, "parakeet");
        assert_eq!(asr.engine_id(), "parakeet:ggml-parakeet-tdt-0.6b-v3-q8_0");
    }

    /// A Parakeet failure falls back to the whisper chain below it, says so
    /// in words the user can act on, and never pins whisper's GPU verdict.
    #[tokio::test]
    async fn parakeet_failure_falls_back_to_whisper() {
        let asr = GuardedAsr::chain(vec![
            tier(
                Box::new(FakeParakeet { fail: true }),
                Some("parakeet-vulkan"),
                None,
            ),
            tier(Box::new(FixedLocal), None, None),
        ]);
        let notes = std::sync::Mutex::new(Vec::new());
        let notify = |d: String| notes.lock().unwrap().push(d);
        let raw = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &notify,
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .expect("whisper must rescue the meeting");
        assert_eq!(raw.words[0].text, "local");
        assert_eq!(asr.engine_id(), "whisper.cpp");
        assert!(asr.runtime_failure().is_none());
        assert_eq!(
            notes.lock().unwrap().as_slice(),
            ["Parakeet transcription failed — continuing with Whisper"]
        );
    }

    /// Local engine that always fails (a Vulkan build whose init aborts).
    struct FailingLocalGpu;
    #[async_trait::async_trait]
    impl TranscriptionEngine for FailingLocalGpu {
        fn id(&self) -> &'static str {
            "whisper.cpp"
        }
        fn is_local(&self) -> bool {
            true
        }
        async fn transcribe(
            &self,
            _wav: &Path,
            _opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            Err(fly_asr::AsrError::Engine(
                "whisper-cli exited with signal: vulkan init failed".into(),
            ))
        }
    }

    fn tier(
        engine: Box<dyn TranscriptionEngine>,
        label: Option<&'static str>,
        gpu_model_id: Option<&str>,
    ) -> AsrTier {
        AsrTier {
            engine,
            label,
            gpu_model_id: gpu_model_id.map(str::to_string),
        }
    }

    /// The incident fix: with Groq enabled, a cloud failure must land on the
    /// GPU-local tier (not a CPU-only engine), and a cloud failure alone
    /// must never record a GPU pin.
    #[tokio::test]
    async fn cloud_failure_lands_on_gpu_tier_without_pinning() {
        let asr = GuardedAsr::chain(vec![
            tier(Box::new(RejectingCloud), Some("groq"), None),
            tier(
                Box::new(FixedLocal),
                Some("whisper.cpp-vulkan"),
                Some("large-v3"),
            ),
            tier(Box::new(FixedLocal), None, None),
        ]);
        let notes = std::sync::Mutex::new(Vec::new());
        let notify = |d: String| notes.lock().unwrap().push(d);
        let raw = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &notify,
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .expect("the GPU tier must rescue the meeting");
        assert_eq!(raw.words[0].text, "local");
        assert!(asr.failed_over());
        assert_eq!(asr.engine_id(), "whisper.cpp-vulkan");
        assert!(
            asr.runtime_failure().is_none(),
            "a cloud failure must never pin the GPU to CPU"
        );
        let notes = notes.lock().unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("Cloud transcription failed"));
    }

    /// Chain walks all the way down: cloud fails, the GPU tier fails too,
    /// CPU decodes — and only the GPU tier's failure is recorded for the pin.
    #[tokio::test]
    async fn gpu_tier_failure_falls_to_cpu_and_records_the_pin() {
        let asr = GuardedAsr::chain(vec![
            tier(Box::new(RejectingCloud), Some("groq"), None),
            tier(
                Box::new(FailingLocalGpu),
                Some("whisper.cpp-vulkan"),
                Some("large-v3"),
            ),
            tier(Box::new(FixedLocal), None, None),
        ]);
        let notes = std::sync::Mutex::new(Vec::new());
        let notify = |d: String| notes.lock().unwrap().push(d);
        let raw = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &notify,
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .expect("the CPU tier must rescue the meeting");
        assert_eq!(raw.words[0].text, "local");
        assert_eq!(asr.engine_id(), "whisper.cpp");
        let (model, error) = asr.runtime_failure().expect("GPU failure must pin");
        assert_eq!(model, "large-v3");
        assert!(error.contains("vulkan init failed"));
        let notes = notes.lock().unwrap();
        assert!(notes[0].contains("Cloud transcription failed"));
        assert!(notes[1].contains("GPU transcription failed"));
    }

    /// The Windows plan: the chosen GPUs lead the chain in order, each held to
    /// its own device; without one the single CPU tier honors the GPU switch.
    #[test]
    fn windows_tier_specs_put_the_chosen_gpus_first() {
        let gpu = |index, name: &str| gpu::GpuTier {
            exe: PathBuf::from("vulkan/whisper-cli.exe"),
            device: fly_asr::vulkan::VulkanDevice {
                index,
                name: name.into(),
            },
            key: gpu::key(name, "large-v3"),
        };
        let cpu = Path::new("cpu/whisper-cli.exe");
        let specs = local_tier_specs(
            LocalOs::Windows,
            vec![gpu(1, "Dedicated"), gpu(0, "Built-in")],
            cpu,
            "large-v3",
            true,
            false,
        );
        let cpu_spec = |force_cpu| LocalTierSpec {
            exe: cpu.to_path_buf(),
            force_cpu,
            device: None,
            label: None,
            gpu_pin: None,
        };
        let gpu_spec = |gpu: gpu::GpuTier| LocalTierSpec {
            exe: gpu.exe,
            force_cpu: false,
            device: Some(gpu.device),
            label: Some("whisper.cpp-vulkan"),
            gpu_pin: Some(gpu.key),
        };
        assert_eq!(
            specs,
            vec![
                gpu_spec(gpu(1, "Dedicated")),
                gpu_spec(gpu(0, "Built-in")),
                cpu_spec(false)
            ]
        );

        let specs = local_tier_specs(LocalOs::Windows, Vec::new(), cpu, "large-v3", false, false);
        assert_eq!(specs, vec![cpu_spec(true)]);
    }

    /// Dedicated GPU out of memory, built-in GPU crashes, CPU finishes: both
    /// are recorded, under their own names, and nothing is lost.
    #[tokio::test]
    async fn every_gpu_in_the_chain_gets_its_turn_before_the_cpu() {
        struct OutOfMemory;
        #[async_trait::async_trait]
        impl TranscriptionEngine for OutOfMemory {
            fn id(&self) -> &'static str {
                "whisper.cpp"
            }
            fn is_local(&self) -> bool {
                true
            }
            async fn transcribe(
                &self,
                _: &Path,
                _: &TranscribeOptions,
            ) -> fly_asr::Result<RawTranscript> {
                Err(fly_asr::AsrError::Engine("ErrorOutOfDeviceMemory".into()))
            }
        }
        let vulkan = Some("whisper.cpp-vulkan");
        let run = async |second: Box<dyn TranscriptionEngine>| {
            let asr = GuardedAsr::chain(vec![
                tier(Box::new(OutOfMemory), vulkan, Some("Dedicated|m")),
                tier(second, vulkan, Some("Built-in|m")),
                tier(Box::new(FixedLocal), None, None),
            ]);
            let notes = std::sync::Mutex::new(Vec::new());
            asr.transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &|d| notes.lock().unwrap().push(d),
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let storage = fly_storage::Storage::open(dir.path()).unwrap();
            asr.record_gpu_outcome(&storage, true);
            let failed: std::collections::BTreeMap<String, gpu::Failure> =
                serde_json::from_str(&storage.get_setting(gpu::FAILURES_KEY).unwrap().unwrap())
                    .unwrap();
            (asr.engine_id(), failed, notes.into_inner().unwrap())
        };

        let (engine, failed, notes) = run(Box::new(FixedLocal)).await;
        assert_eq!(engine, "whisper.cpp-vulkan");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed["Dedicated|m"].finished_on, "Built-in");
        assert_eq!(
            notes,
            ["Out of graphics memory. Continuing on the other graphics card"]
        );

        let (engine, failed, notes) = run(Box::new(FailingLocalGpu)).await;
        assert_eq!(engine, "whisper.cpp");
        assert_eq!(failed.len(), 2);
        assert_eq!(failed["Built-in|m"].finished_on, gpu::CPU);
        assert_eq!(notes[1], "GPU transcription failed — continuing on CPU");
    }

    /// Only a batch decoded now proves that a GPU works again, not one from a
    /// checkpoint; and a GPU that failed its speed test is recorded with what
    /// really finished the recording.
    #[tokio::test]
    async fn a_resumed_run_is_no_gpu_success() {
        struct Progress(bool);
        #[async_trait::async_trait]
        impl TranscriptionEngine for Progress {
            fn id(&self) -> &'static str {
                "whisper.cpp"
            }
            fn is_local(&self) -> bool {
                true
            }
            async fn transcribe(
                &self,
                _: &Path,
                _: &TranscribeOptions,
            ) -> fly_asr::Result<RawTranscript> {
                unreachable!()
            }
            async fn transcribe_with_progress(
                &self,
                wav: &Path,
                opts: &TranscribeOptions,
                on_progress: fly_asr::TranscribeProgressFn<'_>,
                _: fly_asr::CancelFn<'_>,
            ) -> fly_asr::Result<RawTranscript> {
                on_progress(fly_asr::TranscribeProgress {
                    done_ms: 1,
                    total_ms: 1,
                    quota_wait_ms: None,
                    decoded_now: self.0,
                });
                FixedLocal.transcribe(wav, opts).await
            }
        }
        for decoded_now in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let storage = fly_storage::Storage::open(dir.path()).unwrap();
            gpu::record_runtime_failure(&storage, "Card|m", "crashed", gpu::CPU);
            let asr = GuardedAsr::chain(vec![
                tier(Box::new(Progress(decoded_now)), None, Some("Card|m")),
                tier(Box::new(FixedLocal), None, None),
            ])
            .after_failures(vec![("Slow|m".into(), "crashed".into())]);
            let wav = Path::new("unused.wav");
            let opts = TranscribeOptions::default();
            asr.transcribe(wav, &opts, &|_| {}, &|_, _| {}, &|| false, &|| false)
                .await
                .unwrap();
            asr.record_gpu_outcome(&storage, true);
            let failed: std::collections::BTreeMap<String, gpu::Failure> =
                serde_json::from_str(&storage.get_setting(gpu::FAILURES_KEY).unwrap().unwrap())
                    .unwrap();
            assert_eq!(failed.contains_key("Card|m"), !decoded_now);
            assert_eq!(failed["Slow|m"].finished_on, "Card");
        }
    }

    /// The macOS plan mirrors the old inline logic: Metal guarded by a
    /// forced-CPU tier, collapsing to CPU-only once pinned (or switched off).
    #[test]
    fn macos_tier_specs_guard_metal_and_honor_the_pin() {
        let cpu = Path::new("whisper-cli");
        let metal = local_tier_specs(LocalOs::MacOs, Vec::new(), cpu, "small-q5", true, false);
        assert_eq!(metal.len(), 2);
        assert_eq!(metal[0].label, Some("whisper.cpp-metal"));
        assert!(!metal[0].force_cpu);
        assert_eq!(metal[0].gpu_pin.as_deref(), Some("small-q5"));
        assert!(metal[1].force_cpu);

        for pinned_or_off in [
            local_tier_specs(LocalOs::MacOs, Vec::new(), cpu, "small-q5", true, true),
            local_tier_specs(LocalOs::MacOs, Vec::new(), cpu, "small-q5", false, false),
        ] {
            assert_eq!(pinned_or_off.len(), 1);
            assert!(pinned_or_off[0].force_cpu);
            assert!(pinned_or_off[0].gpu_pin.is_none());
        }
    }

    /// A stored CPU pin (benchmark verdict or recorded runtime failure) is
    /// per-model and feeds the tier plan, which then keeps a doomed GPU
    /// attempt out of every chain — including the Groq fallback.
    #[test]
    fn pinned_cpu_verdict_tracks_the_model_it_was_recorded_for() {
        let dir = tempfile::tempdir().unwrap();
        let storage = fly_storage::Storage::open(dir.path()).unwrap();

        assert!(!cpu_pinned_for_model(&storage, "small-q5"));
        gpu::record_runtime_failure(&storage, "small-q5", "ggml_metal_init: error", gpu::CPU);
        assert!(cpu_pinned_for_model(&storage, "small-q5"));
        // A different model invalidates the pin (same rule as gpu::plan).
        assert!(!cpu_pinned_for_model(&storage, "large-v3"));

        // ...and the pin collapses the macOS chain to forced CPU.
        let specs = local_tier_specs(
            LocalOs::MacOs,
            Vec::new(),
            Path::new("whisper-cli"),
            "small-q5",
            true,
            cpu_pinned_for_model(&storage, "small-q5"),
        );
        assert_eq!(specs.len(), 1);
        assert!(specs[0].force_cpu);
    }

    #[test]
    fn tier_kinds_classify_cloud_gpu_cpu() {
        assert_eq!(
            tier_kind(&tier(Box::new(RejectingCloud), Some("groq"), None)),
            TierKind::Cloud
        );
        assert_eq!(
            tier_kind(&tier(
                Box::new(FixedLocal),
                Some("whisper.cpp-vulkan"),
                Some("large-v3")
            )),
            TierKind::Gpu
        );
        assert_eq!(
            tier_kind(&tier(
                Box::new(FixedLocal),
                Some("whisper.cpp-metal"),
                Some("small-q5")
            )),
            TierKind::Gpu
        );
        assert_eq!(
            tier_kind(&tier(Box::new(FixedLocal), None, None)),
            TierKind::Cpu
        );
    }

    /// The "transcribing" details the frontend parses: engine family +
    /// percent, wrapped in the channel label when one exists.
    #[test]
    fn transcribe_details_name_the_engine_and_percent() {
        let p = |done, total| fly_asr::TranscribeProgress {
            done_ms: done,
            total_ms: total,
            quota_wait_ms: None,
            decoded_now: true,
        };
        assert_eq!(
            transcribe_detail(TierKind::Cloud, None, p(42, 100)),
            Some("cloud 42%".into())
        );
        assert_eq!(
            transcribe_detail(TierKind::Gpu, None, p(1, 3)),
            Some("GPU 33%".into())
        );
        assert_eq!(
            transcribe_detail(TierKind::Cpu, Some("your microphone"), p(50, 100)),
            Some("your microphone (CPU 50%)".into())
        );
        assert_eq!(
            transcribe_detail(TierKind::Cloud, None, p(0, 0)),
            None,
            "no speech, no fraction to report"
        );
    }

    /// While the cloud pacer waits, the detail says so with an ETA — the UI
    /// must never show a fake spinner over a deliberate quota sleep.
    #[test]
    fn quota_wait_details_replace_the_spinner() {
        let w = |wait_ms| fly_asr::TranscribeProgress {
            done_ms: 40,
            total_ms: 100,
            quota_wait_ms: Some(wait_ms),
            decoded_now: false,
        };
        assert_eq!(
            transcribe_detail(TierKind::Cloud, None, w(180_000)),
            Some("cloud 40%, waiting for cloud quota (~3m)".into())
        );
        // partial minutes round up — never promise less waiting than reality
        assert_eq!(
            transcribe_detail(TierKind::Cloud, None, w(61_000)),
            Some("cloud 40%, waiting for cloud quota (~2m)".into())
        );
        assert_eq!(
            transcribe_detail(TierKind::Cloud, None, w(5_000)),
            Some("cloud 40%, waiting for cloud quota (~1m)".into())
        );
        assert_eq!(
            transcribe_detail(TierKind::Cloud, Some("other participants"), w(120_000)),
            Some("other participants (cloud 40%, waiting for cloud quota ~2m)".into())
        );
    }

    /// Progress events carry the tier that is ACTUALLY decoding: after a
    /// cloud failover the same run's events switch to the GPU tier's kind.
    #[tokio::test]
    async fn progress_events_carry_the_active_tier_kind() {
        struct ProgressLocal;
        #[async_trait::async_trait]
        impl TranscriptionEngine for ProgressLocal {
            fn id(&self) -> &'static str {
                "whisper.cpp"
            }
            fn is_local(&self) -> bool {
                true
            }
            async fn transcribe(
                &self,
                _wav: &Path,
                _opts: &TranscribeOptions,
            ) -> fly_asr::Result<RawTranscript> {
                unreachable!("transcribe_with_progress is overridden")
            }
            async fn transcribe_with_progress(
                &self,
                _wav: &Path,
                _opts: &TranscribeOptions,
                on_progress: fly_asr::TranscribeProgressFn<'_>,
                _cancel: fly_asr::CancelFn<'_>,
            ) -> fly_asr::Result<RawTranscript> {
                on_progress(fly_asr::TranscribeProgress {
                    done_ms: 50,
                    total_ms: 100,
                    quota_wait_ms: None,
                    decoded_now: true,
                });
                Ok(RawTranscript {
                    language: None,
                    words: vec![],
                    segments: vec![],
                })
            }
        }

        let asr = GuardedAsr::chain(vec![
            tier(Box::new(RejectingCloud), Some("groq"), None),
            tier(
                Box::new(ProgressLocal),
                Some("whisper.cpp-vulkan"),
                Some("large-v3"),
            ),
        ]);
        let events = std::sync::Mutex::new(Vec::new());
        asr.transcribe(
            Path::new("unused.wav"),
            &TranscribeOptions::default(),
            &|_| {},
            &|kind, p| events.lock().unwrap().push((kind, p.done_ms)),
            &|| false,
            &|| false,
        )
        .await
        .expect("the GPU tier must rescue the meeting");
        assert_eq!(
            events.into_inner().unwrap(),
            vec![(TierKind::Gpu, 50)],
            "events after the failover must be labeled with the ACTIVE (GPU) tier"
        );
    }

    /// A user-requested abort must not fail over to the next tier — that
    /// would restart the very work the cancel was meant to stop.
    #[tokio::test]
    async fn cancelled_run_does_not_fail_over() {
        struct CancelledCloud;
        #[async_trait::async_trait]
        impl TranscriptionEngine for CancelledCloud {
            fn id(&self) -> &'static str {
                "groq"
            }
            fn is_local(&self) -> bool {
                false
            }
            async fn transcribe(
                &self,
                _wav: &Path,
                _opts: &TranscribeOptions,
            ) -> fly_asr::Result<RawTranscript> {
                Err(fly_asr::AsrError::Cancelled)
            }
        }

        let asr = GuardedAsr::with_cpu_fallback(
            Box::new(CancelledCloud),
            "groq",
            Box::new(FixedLocal),
            None,
        );
        let notes = std::sync::Mutex::new(Vec::new());
        let notify = |d: String| notes.lock().unwrap().push(d);
        let err = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &notify,
                &|_, _| {},
                &|| true,
                &|| false,
            )
            .await
            .unwrap_err();
        assert!(
            err.contains(fly_asr::CANCELLED_MARKER),
            "scheduler must see the cancel marker, got: {err}"
        );
        assert!(!asr.failed_over(), "a cancel is not a tier failure");
        assert!(
            notes.lock().unwrap().is_empty(),
            "no failover notice for a cancel"
        );
    }

    /// When cloud falls back to local and local fails too, the final error
    /// must carry every tier's message — the cloud error (a bad key, say)
    /// used to be hidden behind the local tier's.
    #[tokio::test]
    async fn final_error_includes_every_tiers_message() {
        let asr = GuardedAsr::chain(vec![
            tier(Box::new(CloudFails), None, None),
            tier(Box::new(FailingLocalGpu), None, None),
        ]);
        let err = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &|_| {},
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .unwrap_err();
        assert!(err.contains("groq upstream timeout"), "{err}");
        assert!(err.contains("vulkan init failed"), "{err}");
    }

    /// Retry decisions come from the LAST tier only: a permanent cloud error
    /// followed by a transient local failure is still retryable; a permanent
    /// last-tier error is permanent.
    #[tokio::test]
    async fn permanence_is_decided_by_the_last_tier() {
        let run = |first: Box<dyn TranscriptionEngine>, last: Box<dyn TranscriptionEngine>| async {
            GuardedAsr::chain(vec![tier(first, None, None), tier(last, None, None)])
                .transcribe(
                    Path::new("unused.wav"),
                    &TranscribeOptions::default(),
                    &|_| {},
                    &|_, _| {},
                    &|| false,
                    &|| false,
                )
                .await
                .unwrap_err()
        };
        let err = run(Box::new(RejectingCloud), Box::new(FailingLocalGpu)).await;
        assert!(err.contains("413"), "cloud error kept for humans: {err}");
        assert!(err.contains("vulkan init failed"), "{err}");
        assert!(
            !crate::scheduler::permanent_failure(&err),
            "transient last tier must stay retryable: {err}"
        );
        let err = run(Box::new(FailingLocalGpu), Box::new(RejectingCloud)).await;
        assert!(crate::scheduler::permanent_failure(&err), "{err}");
    }

    /// A path error on the GPU tier is not a GPU verdict.
    #[tokio::test]
    async fn sidecar_path_errors_never_pin_the_gpu_model() {
        struct BadPath;
        #[async_trait::async_trait]
        impl TranscriptionEngine for BadPath {
            fn id(&self) -> &'static str {
                "whisper.cpp"
            }
            fn is_local(&self) -> bool {
                true
            }
            async fn transcribe(
                &self,
                _: &Path,
                _: &TranscribeOptions,
            ) -> fly_asr::Result<RawTranscript> {
                Err(fly_asr::AsrError::Engine(format!(
                    "a {} here",
                    fly_sidecar::NON_ASCII_PATH_MARKER
                )))
            }
        }
        let asr = GuardedAsr::chain(vec![
            tier(Box::new(BadPath), None, Some("small-q5")),
            tier(Box::new(FixedLocal), None, None),
        ]);
        asr.transcribe(
            Path::new("unused.wav"),
            &TranscribeOptions::default(),
            &|_| {},
            &|_, _| {},
            &|| false,
            &|| false,
        )
        .await
        .unwrap();
        assert!(asr.runtime_failure().is_none());
    }

    /// Cloud engine failing with a retryable (non-rejected) error.
    struct CloudFails;
    #[async_trait::async_trait]
    impl TranscriptionEngine for CloudFails {
        fn id(&self) -> &'static str {
            "groq"
        }
        fn is_local(&self) -> bool {
            false
        }
        async fn transcribe(
            &self,
            _wav: &Path,
            _opts: &TranscribeOptions,
        ) -> fly_asr::Result<RawTranscript> {
            Err(fly_asr::AsrError::Engine("groq upstream timeout".into()))
        }
    }

    #[tokio::test]
    async fn rejected_cloud_without_fallback_surfaces_marker_for_scheduler() {
        let asr = GuardedAsr::single(Box::new(RejectingCloud));
        let err = asr
            .transcribe(
                Path::new("unused.wav"),
                &TranscribeOptions::default(),
                &|_| {},
                &|_, _| {},
                &|| false,
                &|| false,
            )
            .await
            .unwrap_err();
        assert!(
            err.contains(fly_asr::REJECTED_MARKER),
            "scheduler must see the non-retryable marker, got: {err}"
        );
    }
}
