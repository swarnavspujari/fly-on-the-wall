//! Live partial transcript (beta): while a recording runs, periodically
//! transcribe the NEW audio appended to the per-channel WAVs and stream the
//! text to the UI as `live:segment` events. Channel-level attribution only
//! ("you" = mic, "them" = system loopback) — full diarization still happens
//! in the real pipeline after Stop, which replaces these partials entirely.
//!
//! Always uses the small (Light-tier) model regardless of the ASR tier: live
//! chunks must transcribe faster than they accumulate on laptop CPUs.
//!
//! Captions make way: they pause while the computer is busy or the capture
//! loses audio (`caption_guard`). The user can turn them
//! off and on at any time, also while recording ([`ENABLED_KEY`]). What was said
//! meanwhile gets no captions (`live:gap`); it is in the full transcript.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fly_asr::TranscriptionEngine;
use tauri::{Emitter, Manager};

use crate::caption_guard::{CaptionGuard, CpuSignal, Reading};
use crate::models;
use crate::state::AppState;

/// Live captions on or off: "true" / "false", on when absent. Settings ›
/// Recording writes it through `set_app_setting`; the running loop reads it at
/// every look, so it applies at once.
pub const ENABLED_KEY: &str = "live.enabled";

/// How often the loop looks for new audio…
const TICK: Duration = Duration::from_secs(5);
/// …and, while a chunk is being transcribed, at the machine and the setting.
const LOOK: Duration = Duration::from_secs(1);
/// Don't bother transcribing less than this much new audio…
const MIN_CHUNK_SECS: u64 = 8;
/// …and never take more than this in one bite.
const MAX_CHUNK_SECS: u64 = 30;
pub(crate) const LIVE_MODEL: &str = "ggml-small-q5_1";
/// Consecutive failed chunks before the live pane is told "unavailable".
const FAILURES_BEFORE_UNAVAILABLE: u32 = 3;

#[derive(Clone, serde::Serialize)]
struct LiveSegment {
    meeting_id: String,
    channel: &'static str, // "you" | "them"
    text: String,
    start_ms: u64,
}

#[derive(Clone, serde::Serialize)]
pub struct LiveStatus {
    meeting_id: String,
    state: State,
    detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Listening.
    Ready,
    /// The engine can't run; `detail` says why.
    Unavailable,
    /// Stopped for now: the computer is busy.
    Paused,
    /// Turned off by the user.
    Off,
}

/// A stretch of the recording that got no captions (`live:gap`), sent when
/// they come back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LiveGap {
    meeting_id: String,
    start_ms: u64,
    end_ms: u64,
}

/// Emit a `live:status` event AND remember it in AppState: the pane mounts
/// on its own schedule (it appears when the recording-status poll notices
/// the capture), so a status emitted before its listener exists would be
/// lost — `live_status` (the command below) lets it catch up.
fn set_status(app: &tauri::AppHandle, status: LiveStatus) {
    *app.state::<AppState>().live_status.lock().unwrap() = Some(status.clone());
    let _ = app.emit("live:status", status);
}

/// Latest live-caption status for a meeting (None: nothing reported yet —
/// the pane keeps its optimistic "Listening…" line).
#[tauri::command]
pub fn live_status(state: tauri::State<'_, AppState>, meeting_id: String) -> Option<LiveStatus> {
    state
        .live_status
        .lock()
        .unwrap()
        .clone()
        .filter(|s| s.meeting_id == meeting_id)
}

struct ChannelCursor {
    path: PathBuf,
    channel: &'static str,
    consumed_samples: u64,
    prompt_tail: String,
}

/// What one channel's pass of a [`LiveCaptioner::tick`] produced.
pub enum ChunkOutcome {
    /// A chunk transcribed (text may be empty: silence).
    Text {
        channel: &'static str,
        text: String,
        /// Chunk start / end on the channel's recording timeline.
        start_ms: u64,
        end_ms: u64,
    },
    /// The engine failed on this chunk (the cursor still moved past it).
    Failed(String),
}

/// The engine-agnostic core of the live loop: per-channel cursors over the
/// WAVs being recorded, chunking, and transcription. The app loop below
/// turns its outcomes into `live:*` events; the contention bench
/// (`src-tauri/tests/contention_bench.rs`) drives the same code to measure
/// caption lag under load.
pub struct LiveCaptioner {
    cursors: [ChannelCursor; 2],
    tmp_dir: PathBuf,
    /// Spoken language of the next chunk (`None`: detect it).
    pub language: Option<String>,
}

impl LiveCaptioner {
    /// Follow `recording.mic.wav` ("you") and `recording.system.wav`
    /// ("them") in `out_dir`; chunk files go to `tmp_dir`.
    pub fn new(out_dir: &Path, tmp_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&tmp_dir);
        Self {
            cursors: [
                ChannelCursor {
                    path: out_dir.join("recording.mic.wav"),
                    channel: "you",
                    consumed_samples: 0,
                    prompt_tail: String::new(),
                },
                ChannelCursor {
                    path: out_dir.join("recording.system.wav"),
                    channel: "them",
                    consumed_samples: 0,
                    prompt_tail: String::new(),
                },
            ],
            tmp_dir,
            language: None,
        }
    }

    pub fn tmp_dir(&self) -> &Path {
        &self.tmp_dir
    }

    /// Give up on the audio not yet transcribed and carry on from what is
    /// recorded by now. Returns the stretch left out, on the recording's
    /// timeline, if there is any.
    pub fn skip_to_now(&mut self) -> Option<(u64, u64)> {
        let mut gap: Option<(u64, u64)> = None;
        for cur in self.cursors.iter_mut() {
            let Some((total, rate)) = recorded_samples(&cur.path) else {
                continue;
            };
            if total <= cur.consumed_samples {
                continue;
            }
            let ms = |samples: u64| samples * 1000 / u64::from(rate);
            let (from, to) = (ms(cur.consumed_samples), ms(total));
            gap = Some(gap.map_or((from, to), |(a, b)| (a.min(from), b.max(to))));
            cur.consumed_samples = total;
            // what was said before the gap is no lead-in to what comes after
            cur.prompt_tail.clear();
        }
        gap
    }

    /// Transcribe the new audio of each channel that has at least
    /// MIN_CHUNK_SECS of it. `stop` is checked between channels.
    pub async fn tick(
        &mut self,
        engine: &dyn TranscriptionEngine,
        stop: &AtomicBool,
    ) -> Vec<ChunkOutcome> {
        let mut out = Vec::new();
        for cur in self.cursors.iter_mut() {
            if let Some((samples, rate, start_sample)) = take_chunk(&cur.path, cur.consumed_samples)
            {
                let start_ms = start_sample * 1000 / rate as u64;
                let end_ms = (start_sample + samples.len() as u64) * 1000 / rate as u64;
                let resampled = fly_audio::mix::resample_linear(&samples, rate, 16_000);
                let chunk_path = self
                    .tmp_dir
                    .join(format!("{}-{}.wav", cur.channel, start_sample));
                if fly_audio::mix::write_wav_mono_16(&chunk_path, &resampled, 16_000).is_err() {
                    continue;
                }
                let opts = fly_asr::TranscribeOptions {
                    language: self.language.clone(),
                    prompt: (!cur.prompt_tail.is_empty()).then(|| cur.prompt_tail.clone()),
                    ..Default::default()
                };
                let outcome = match engine.transcribe(&chunk_path, &opts).await {
                    Ok(raw) => {
                        let text = raw
                            .words
                            .iter()
                            .map(|w| w.text.as_str())
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !text.trim().is_empty() {
                            cur.prompt_tail = text
                                .split_whitespace()
                                .rev()
                                .take(24)
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect::<Vec<_>>()
                                .join(" ");
                        }
                        ChunkOutcome::Text {
                            channel: cur.channel,
                            text,
                            start_ms,
                            end_ms,
                        }
                    }
                    Err(e) => ChunkOutcome::Failed(e.to_string()),
                };
                let _ = std::fs::remove_file(&chunk_path);
                cur.consumed_samples = start_sample + samples.len() as u64;
                out.push(outcome);
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }
        out
    }
}

/// The live-caption engine: the small model on a strict CPU budget — a
/// quarter of the logical CPUs, 2..=4 threads (it stays well ahead of real
/// time on that; partials are cosmetic and the capture must never starve).
///
/// It deliberately stays off the GPU offload path (gpu.rs is post-meeting
/// only): it runs DURING capture, exactly when the GPU is busy with the video
/// call / screen share, and mid-meeting contention is the one regression this
/// app can't afford. On Windows that means the CPU whisper build; on macOS
/// whisper.cpp defaults to Metal, so `-ng` keeps live decoding on CPU (this
/// also sidesteps the Metal init abort on GPUs Metal can't serve — see the
/// guarded fallback in pipeline.rs).
pub fn live_engine(exe: PathBuf, model: PathBuf) -> fly_asr::whisper_cpp::WhisperCppEngine {
    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 4).clamp(2, 4))
        .unwrap_or(2);
    fly_asr::whisper_cpp::WhisperCppEngine {
        exe,
        model,
        threads,
        force_cpu: cfg!(target_os = "macos"),
        device: None,
        // live windows are throwaway snippets — nothing to checkpoint
        resume: false,
    }
}

/// Spawn the live loop for an active recording. Returns the stop flag the
/// recording holds; setting it ends the loop after the current tick.
pub fn spawn(app: tauri::AppHandle, meeting_id: String, out_dir: PathBuf) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    tauri::async_runtime::spawn(async move {
        run(app, meeting_id, out_dir, flag).await;
    });
    stop
}

/// Whether the user wants captions (see [`ENABLED_KEY`]).
fn enabled(state: &AppState) -> bool {
    let storage = state.storage.lock().unwrap();
    !matches!(storage.get_setting(ENABLED_KEY), Ok(Some(v)) if v == "false")
}

/// The recording as the loop needs it: paused by the user, and the audio it
/// has lost so far. `None` once it is over.
fn recording_now(state: &AppState, meeting_id: &str) -> Option<(bool, u64)> {
    let rec = state.recording.lock().unwrap();
    let rec = rec.as_ref().filter(|r| r.meeting_id == meeting_id)?;
    let paused = rec.session.state() == fly_audio::CaptureState::Paused;
    Some((paused, rec.session.health().audio_lost_ms()))
}

/// Looks at the machine and decides whether captions may run.
struct Watch {
    /// `None` where the OS won't say: then only lost audio pauses captions.
    cpu: Option<sysinfo::System>,
    signal: CpuSignal,
    guard: CaptionGuard,
    looked: Instant,
}

impl Watch {
    fn new() -> Self {
        let mut cpu = sysinfo::System::new().ok();
        // the first reading only sets the baseline
        if let Some(cpu) = &mut cpu {
            cpu.refresh_cpu_usage();
        }
        Self {
            cpu,
            signal: CpuSignal::default(),
            guard: CaptionGuard::default(),
            looked: Instant::now(),
        }
    }

    /// What captions should be doing now, going by the setting, the capture
    /// and the processor. `None` once the recording is over.
    fn look(&mut self, state: &AppState, meeting_id: &str) -> Option<State> {
        let (_, lost_ms) = recording_now(state, meeting_id)?;
        let over = std::mem::replace(&mut self.looked, Instant::now()).elapsed();
        let cpu_pct = self.cpu.as_mut().map(|cpu| {
            cpu.refresh_cpu_usage();
            cpu.global_cpu_usage()
        });
        let busy = self.guard.update(Reading {
            over,
            cpu_pct: self.signal.take(over, cpu_pct),
            lost_ms,
        });
        Some(match (enabled(state), busy) {
            (false, _) => State::Off,
            (true, true) => State::Paused,
            (true, false) => State::Ready,
        })
    }
}

/// The caption engine, downloaded on first use.
async fn engine(app: &tauri::AppHandle) -> Result<impl TranscriptionEngine, String> {
    let data_dir = app.state::<AppState>().data_dir.clone();
    let on_model = {
        let app = app.clone();
        move |p: models::ModelProgress| {
            let _ = app.emit("model:progress", p);
        }
    };
    // Single-attempt downloads: when the machine is offline, the loop must
    // settle on "unavailable" promptly, not after ~12 s of mirror retries —
    // post-meeting transcription (DownloadEffort::Full) rescues the models
    // later anyway.
    let exe = models::ensure_tool_with(
        &on_model,
        &data_dir,
        models::WHISPER_ENGINE_ID,
        models::WHISPER_CLI_NAMES,
        "live transcript needs whisper.cpp",
        models::DownloadEffort::SingleAttempt,
    )
    .await?;
    let model = models::ensure_with(
        &on_model,
        &data_dir,
        LIVE_MODEL,
        models::DownloadEffort::SingleAttempt,
    )
    .await?;
    Ok(live_engine(exe, model))
}

async fn run(app: tauri::AppHandle, meeting_id: String, out_dir: PathBuf, stop: Arc<AtomicBool>) {
    let state = app.state::<AppState>();
    let data_dir = state.data_dir.clone();
    let tell = |state: State, detail: String| {
        let meeting_id = meeting_id.clone();
        set_status(
            &app,
            LiveStatus {
                meeting_id,
                state,
                detail,
            },
        );
    };

    // Chunk files go to the machine-local scratch dir keyed by meeting id,
    // not the meeting folder (which a rename can move mid-recording).
    let tmp_dir = fly_storage::scratch::meeting_scratch_dir(&data_dir, &meeting_id)
        .join(fly_storage::scratch::LIVE_TMP_DIR);
    let mut captioner = LiveCaptioner::new(&out_dir, tmp_dir);
    let mut watch = Watch::new();
    // what captions were last told to do: nothing yet
    let mut now: Option<State> = None;
    let mut ready_engine = None;

    // Chunk failures across both channels, reset by any success. Engine
    // resolution succeeding does not mean the engine RUNS (missing dylib,
    // deleted model file mid-meeting): after a few consecutive failures the
    // pane must say "unavailable" instead of listening optimistically —
    // errors here were previously swallowed at debug level and the status
    // never downgraded. The loop keeps trying (a later chunk may recover,
    // which flips the status back to ready).
    let mut consecutive_failures: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        let Some(next) = watch.look(&state, &meeting_id) else {
            break; // recording ended
        };
        if now != Some(next) {
            tracing::info!(from = ?now, to = ?next, "live captions");
            let coming_back = now.replace(next).is_some();
            // An engine that can't be had is asked for again the next time
            // captions start: after a pause, or turned off and on.
            let mut no_engine = None;
            if next == State::Ready && ready_engine.is_none() {
                match engine(&app).await {
                    Ok(e) => ready_engine = Some(e),
                    Err(e) => no_engine = Some(e),
                }
            }
            match no_engine {
                Some(why) => tell(State::Unavailable, why),
                None => tell(next, String::new()),
            }
            if next == State::Ready && ready_engine.is_some() {
                consecutive_failures = 0;
                let missed = if coming_back {
                    captioner.skip_to_now()
                } else {
                    None
                };
                if let Some((start_ms, end_ms)) = missed {
                    let _ = app.emit(
                        "live:gap",
                        LiveGap {
                            meeting_id: meeting_id.clone(),
                            start_ms,
                            end_ms,
                        },
                    );
                }
            }
        }
        let listening = next == State::Ready && ready_engine.is_some();
        tokio::time::sleep(if listening { TICK } else { LOOK }).await;
        // Paused by the user → nothing new is being written; skip cheaply.
        let recording = recording_now(&state, &meeting_id);
        let (State::Ready, Some((false, _)), Some(engine)) = (next, recording, &ready_engine)
        else {
            continue;
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }

        // every time: the choice can change while recording
        captioner.language =
            crate::language::for_captions(&state.storage.lock().unwrap(), &meeting_id);

        // A chunk can take long when the machine is full, which is exactly
        // when captions must get out of the way: keep looking meanwhile, and
        // drop the chunk (which stops its whisper) when they must.
        let chunk = fly_sidecar::with_step_aside(
            fly_sidecar::StepAside::default(),
            captioner.tick(engine, &stop),
        );
        let must_stop = async {
            loop {
                tokio::time::sleep(LOOK).await;
                if watch.look(&state, &meeting_id) != Some(State::Ready) {
                    return;
                }
            }
        };
        let outcomes = tokio::select! {
            outcomes = chunk => outcomes,
            () = must_stop => continue,
        };
        for outcome in outcomes {
            match outcome {
                ChunkOutcome::Text {
                    channel,
                    text,
                    start_ms,
                    ..
                } => {
                    if consecutive_failures >= FAILURES_BEFORE_UNAVAILABLE {
                        tell(State::Ready, String::new());
                    }
                    consecutive_failures = 0;
                    if !text.trim().is_empty() {
                        let _ = app.emit(
                            "live:segment",
                            LiveSegment {
                                meeting_id: meeting_id.clone(),
                                channel,
                                text: text.trim().to_string(),
                                start_ms,
                            },
                        );
                    }
                }
                ChunkOutcome::Failed(e) => {
                    consecutive_failures += 1;
                    if consecutive_failures == FAILURES_BEFORE_UNAVAILABLE {
                        tracing::warn!(
                            failures = consecutive_failures,
                            "live chunk transcription keeps failing — captions \
                             unavailable: {e}"
                        );
                        tell(
                            State::Unavailable,
                            format!(
                                "Live captions are unavailable ({e}) — the full \
                                 transcript still arrives after Stop."
                            ),
                        );
                    } else {
                        tracing::debug!("live chunk transcription failed: {e}");
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(captioner.tmp_dir());
}

/// Samples recorded so far in a mono 16-bit WAV that is still being written
/// (by file length, see [`take_chunk`]), and its rate.
fn recorded_samples(path: &Path) -> Option<(u64, u32)> {
    let (_, len, rate) = open_growing_wav(path)?;
    Some(((len - 44) / 2, rate))
}

fn open_growing_wav(path: &Path) -> Option<(std::fs::File, u64, u32)> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len < 44 {
        return None;
    }
    let mut header = [0u8; 44];
    file.read_exact(&mut header).ok()?;
    let rate = u32::from_le_bytes(header[24..28].try_into().ok()?);
    (rate > 0).then_some((file, len, rate))
}

/// Read the samples appended past `consumed` from a mono 16-bit WAV that is
/// still being written (go by file length, not the header's sizes, which
/// lag the data; our own writer emits the canonical 44-byte header). Returns
/// `(samples, rate, start_sample)` only when at least MIN_CHUNK_SECS of new
/// audio exist; bounded by MAX_CHUNK_SECS. Reads only the header and the new
/// stretch — never the whole growing file (≈345 MB per channel per hour).
fn take_chunk(path: &Path, consumed: u64) -> Option<(Vec<f32>, u32, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let (mut file, len, rate) = open_growing_wav(path)?;
    let total_samples = (len - 44) / 2;
    let new = total_samples.saturating_sub(consumed);
    if new < MIN_CHUNK_SECS * rate as u64 {
        return None;
    }
    let take = new.min(MAX_CHUNK_SECS * rate as u64);
    file.seek(SeekFrom::Start(44 + consumed * 2)).ok()?;
    let mut bytes = vec![0u8; (take * 2) as usize];
    file.read_exact(&mut bytes).ok()?;
    let (pairs, _tail) = bytes.as_chunks::<2>();
    let samples: Vec<f32> = pairs
        .iter()
        .map(|p| i16::from_le_bytes(*p) as f32 / i16::MAX as f32)
        .collect();
    Some((samples, rate, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_chunk_respects_min_and_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.wav");
        // 10 s of 16 kHz audio
        let samples: Vec<f32> = (0..160_000).map(|i| ((i % 100) as f32) / 100.0).collect();
        fly_audio::mix::write_wav_mono_16(&path, &samples, 16_000).unwrap();

        let (chunk, rate, start) = take_chunk(&path, 0).expect("10s should clear the 8s minimum");
        assert_eq!(rate, 16_000);
        assert_eq!(start, 0);
        assert_eq!(chunk.len(), 160_000);

        // Everything consumed → nothing new
        assert!(take_chunk(&path, 160_000).is_none());
        // 2 s remaining < 8 s minimum
        assert!(take_chunk(&path, 128_000).is_none());
    }

    /// Captions that come back start at what is said now, and the stretch they
    /// missed is reported once, from the first channel's end to the last's.
    #[test]
    fn coming_back_skips_what_was_missed() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, secs: usize| {
            let samples = vec![0.1f32; secs * 16_000];
            fly_audio::mix::write_wav_mono_16(&dir.path().join(name), &samples, 16_000).unwrap();
        };
        write("recording.mic.wav", 10);
        write("recording.system.wav", 12);
        let mut c = LiveCaptioner::new(dir.path(), dir.path().join("tmp"));
        c.cursors[0].consumed_samples = 8 * 16_000;
        c.cursors[1].consumed_samples = 9 * 16_000;
        c.cursors[0].prompt_tail = "said before".into();
        assert_eq!(c.skip_to_now(), Some((8_000, 12_000)));
        assert!(c.cursors[0].prompt_tail.is_empty());
        assert_eq!(c.skip_to_now(), None, "nothing new since");
        write("recording.mic.wav", 20);
        let (_, _, start) = take_chunk(&c.cursors[0].path, c.cursors[0].consumed_samples).unwrap();
        assert_eq!(start, 10 * 16_000);
    }

    #[test]
    fn captions_are_on_unless_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::init_with(
            dir.path().to_path_buf(),
            Arc::new(fly_secrets::MemorySecretStore::default()),
        )
        .unwrap();
        let set = |v: &str| {
            let storage = state.storage.lock().unwrap();
            storage.set_setting(ENABLED_KEY, v).unwrap();
        };
        assert!(enabled(&state));
        set("false");
        assert!(!enabled(&state));
        set("true");
        assert!(enabled(&state));
    }

    /// The pane matches on these words (frontend LivePane.tsx).
    #[test]
    fn the_status_words_are_the_ui_contract() {
        let words = [State::Ready, State::Unavailable, State::Paused, State::Off]
            .map(|s| serde_json::to_value(s).unwrap());
        assert_eq!(words, ["ready", "unavailable", "paused", "off"]);
    }
}
