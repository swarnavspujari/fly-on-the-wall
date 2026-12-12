//! Scheduler behavior without sidecars: recording defers the queue, and a
//! job that keeps failing is retried a bounded number of times, then parked
//! as failed (never silently dropped). The full defer→record→transcribe
//! guarantee runs in scheduling_e2e.rs (needs artifacts).

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use fly_app_lib::recording::ActiveRecording;
use fly_app_lib::scheduler::{self, Tick};
use fly_app_lib::state::AppState;

struct FakeSession;

impl fly_audio::CaptureSession for FakeSession {
    fn pause(&mut self) -> fly_audio::Result<()> {
        Ok(())
    }
    fn resume(&mut self) -> fly_audio::Result<()> {
        Ok(())
    }
    fn stop(self: Box<Self>) -> fly_audio::Result<fly_audio::CaptureOutput> {
        Ok(fly_audio::CaptureOutput {
            mic_path: None,
            system_path: None,
            mixed_path: None,
            playback_path: None,
            duration_ms: 0,
            health: Default::default(),
        })
    }
    fn state(&self) -> fly_audio::CaptureState {
        fly_audio::CaptureState::Recording
    }
    fn elapsed_ms(&self) -> u64 {
        0
    }
}

fn test_state() -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::init_with(
        dir.path().to_path_buf(),
        Arc::new(fly_secrets::MemorySecretStore::default()),
    )
    .unwrap();
    (dir, state)
}

/// A meeting whose transcription will fail fast (no recording attached).
fn meeting_without_recording(state: &AppState) -> String {
    let storage = state.storage.lock().unwrap();
    let note = storage.create_note("t", None).unwrap();
    storage.create_meeting("t", &note.id, &[]).unwrap().id
}

fn fake_recording(meeting_id: &str) -> ActiveRecording {
    ActiveRecording {
        session: Box::new(FakeSession),
        meeting_id: meeting_id.into(),
        note_id: "n".into(),
        live_stop: None,
    }
}

fn on_stage() -> impl Fn(fly_app_lib::pipeline::PipelineProgress) + Send + Sync {
    |_| {}
}

fn on_model() -> impl Fn(fly_app_lib::models::ModelProgress) + Send + Sync {
    |_| {}
}

#[test]
fn queue_defers_while_recording_then_attempts_after() {
    let (_dir, state) = test_state();
    let meeting_id = meeting_without_recording(&state);
    let stage = on_stage();
    let model = on_model();

    scheduler::enqueue(&state, &stage, &meeting_id).unwrap();
    // queued state is visible immediately
    assert_eq!(
        state
            .pipeline_stage
            .lock()
            .unwrap()
            .get(&meeting_id)
            .map(String::as_str),
        Some(scheduler::WAITING_STAGE)
    );

    // recording active → the pipeline must not start
    *state.recording.lock().unwrap() = Some(fake_recording("other-meeting"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    for _ in 0..3 {
        assert!(matches!(
            rt.block_on(scheduler::tick(&state, &stage, &model)),
            Tick::RecordingActive
        ));
    }
    // untouched: still queued, still marked waiting
    {
        let storage = state.storage.lock().unwrap();
        let job = storage.transcription_job(&meeting_id).unwrap().unwrap();
        assert_eq!(job.status, fly_storage::JOB_QUEUED);
        assert_eq!(job.attempts, 0);
    }
    assert_eq!(
        state
            .pipeline_stage
            .lock()
            .unwrap()
            .get(&meeting_id)
            .map(String::as_str),
        Some(scheduler::WAITING_STAGE)
    );

    // recording stops → the very next tick attempts the job (it fails fast
    // here because the meeting has no recording — the attempt is the point)
    *state.recording.lock().unwrap() = None;
    match rt.block_on(scheduler::tick(&state, &stage, &model)) {
        Tick::Retrying {
            meeting_id: id,
            attempts,
            error,
        } => {
            assert_eq!(id, meeting_id);
            assert_eq!(attempts, 1);
            assert!(error.contains("no recording"), "unexpected error: {error}");
        }
        _ => panic!("expected the deferred job to be attempted after recording stopped"),
    }
}

#[test]
fn failing_job_is_retried_then_parked_as_failed() {
    let (_dir, state) = test_state();
    let meeting_id = meeting_without_recording(&state);
    let stage = on_stage();
    let model = on_model();
    let rt = tokio::runtime::Runtime::new().unwrap();

    scheduler::enqueue(&state, &stage, &meeting_id).unwrap();
    for expected_attempt in 1..scheduler::MAX_ATTEMPTS {
        match rt.block_on(scheduler::tick(&state, &stage, &model)) {
            Tick::Retrying { attempts, .. } => assert_eq!(attempts, expected_attempt),
            _ => panic!("attempt {expected_attempt} should retry"),
        }
    }
    match rt.block_on(scheduler::tick(&state, &stage, &model)) {
        Tick::GaveUp {
            meeting_id: id,
            error,
        } => {
            assert_eq!(id, meeting_id);
            assert!(!error.is_empty());
        }
        _ => panic!("final attempt should give up"),
    }

    let storage = state.storage.lock().unwrap();
    let job = storage.transcription_job(&meeting_id).unwrap().unwrap();
    assert_eq!(job.status, fly_storage::JOB_FAILED);
    assert_eq!(job.attempts, scheduler::MAX_ATTEMPTS);
    assert!(job.last_error.is_some());
    // nothing schedulable left, and no ghost stage entry for the UI
    assert!(storage.next_transcription_job().unwrap().is_none());
    drop(storage);
    assert!(state
        .pipeline_stage
        .lock()
        .unwrap()
        .get(&meeting_id)
        .is_none());

    // the user asking again resets the failure
    scheduler::enqueue(&state, &stage, &meeting_id).unwrap();
    let storage = state.storage.lock().unwrap();
    let job = storage.transcription_job(&meeting_id).unwrap().unwrap();
    assert_eq!(job.status, fly_storage::JOB_QUEUED);
    assert_eq!(job.attempts, 0);
}

/// Recording files gone from disk is a permanent failure: retrying can't
/// bring them back, so the job parks as failed on the FIRST attempt instead
/// of making the user watch two more doomed retries.
#[test]
fn missing_recording_files_give_up_without_retry() {
    let (_dir, state) = test_state();
    let meeting_id = {
        let storage = state.storage.lock().unwrap();
        let note = storage.create_note("t", None).unwrap();
        let meeting = storage.create_meeting("t", &note.id, &[]).unwrap();
        storage
            .end_meeting(
                &meeting.id,
                &fly_core::RecordingRef {
                    mic_path: Some("recordings/gone/recording.mic.wav".into()),
                    system_path: None,
                    mixed_path: None,
                    playback_path: None,
                    duration_ms: 1000,
                },
            )
            .unwrap();
        meeting.id
    };
    let stage = on_stage();
    let model = on_model();
    let rt = tokio::runtime::Runtime::new().unwrap();

    scheduler::enqueue(&state, &stage, &meeting_id).unwrap();
    match rt.block_on(scheduler::tick(&state, &stage, &model)) {
        Tick::GaveUp {
            meeting_id: id,
            error,
        } => {
            assert_eq!(id, meeting_id);
            assert!(
                error.contains(fly_app_lib::pipeline::ERR_NO_RECORDING_FILES),
                "unexpected error: {error}"
            );
        }
        Tick::Retrying { error, .. } => {
            panic!("missing files must not be retried (error was: {error})")
        }
        _ => panic!("expected the job to be attempted"),
    }
    let storage = state.storage.lock().unwrap();
    let job = storage.transcription_job(&meeting_id).unwrap().unwrap();
    assert_eq!(job.status, fly_storage::JOB_FAILED);
    assert_eq!(job.attempts, 1);
}

/// A job the app died on (or never got to) must come back schedulable and
/// visible after a restart — reopen the same data dir with a fresh state,
/// as app startup does, and run the worker's recovery step.
#[test]
fn queued_and_running_jobs_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(fly_secrets::MemorySecretStore::default());
    let (queued_id, running_id) = {
        let state = AppState::init_with(dir.path().to_path_buf(), secrets.clone()).unwrap();
        let queued_id = meeting_without_recording(&state);
        let running_id = meeting_without_recording(&state);
        let storage = state.storage.lock().unwrap();
        storage.enqueue_transcription(&queued_id).unwrap();
        storage.enqueue_transcription(&running_id).unwrap();
        storage.mark_transcription_running(&running_id).unwrap();
        (queued_id, running_id)
        // state dropped = app gone mid-transcription
    };

    let state = AppState::init_with(dir.path().to_path_buf(), secrets).unwrap();
    let stage = on_stage();
    scheduler::recover(&state, &stage);

    let stages = state.pipeline_stage.lock().unwrap();
    for id in [&queued_id, &running_id] {
        let storage = state.storage.lock().unwrap();
        let job = storage.transcription_job(id).unwrap().unwrap();
        assert_eq!(job.status, fly_storage::JOB_QUEUED, "job {id}");
        assert_eq!(
            stages.get(id.as_str()).map(String::as_str),
            Some(scheduler::WAITING_STAGE),
            "job {id} should be surfaced as waiting"
        );
    }
}

// ---------------------------------------------------- pausing a run

/// A local engine on the real batch loop (VAD, batching, checkpoints) whose
/// "decoder" counts batches and can do something in the middle of one.
struct CountingAsr {
    model: std::path::PathBuf,
    decoded: Arc<AtomicUsize>,
    during: Arc<dyn Fn(usize) + Send + Sync>,
}

#[async_trait::async_trait]
impl fly_asr::TranscriptionEngine for CountingAsr {
    fn id(&self) -> &'static str {
        "fake"
    }
    fn is_local(&self) -> bool {
        true
    }
    async fn transcribe(
        &self,
        wav: &Path,
        opts: &fly_asr::TranscribeOptions,
    ) -> fly_asr::Result<fly_asr::RawTranscript> {
        self.transcribe_with_progress(wav, opts, &|_| {}, &|| false)
            .await
    }
    async fn transcribe_with_progress(
        &self,
        wav: &Path,
        opts: &fly_asr::TranscribeOptions,
        on_progress: fly_asr::TranscribeProgressFn<'_>,
        cancel: fly_asr::CancelFn<'_>,
    ) -> fly_asr::Result<fly_asr::RawTranscript> {
        fly_asr::batch::transcribe_batched(
            "fake",
            &self.model,
            wav,
            opts,
            true,
            None,
            on_progress,
            cancel,
            |chunk, rate| async move {
                let n = self.decoded.fetch_add(1, Ordering::SeqCst) + 1;
                (self.during)(n);
                let word = |i: usize| fly_core::Word {
                    text: format!("w{}", chunk.len() / rate as usize + i),
                    start_ms: i as u64 * 1000,
                    end_ms: i as u64 * 1000 + 400,
                };
                Ok(fly_asr::RawTranscript {
                    language: Some("en".into()),
                    words: (0..5).map(word).collect(),
                    segments: vec![],
                })
            },
        )
        .await
    }
}

struct CountingDiarizer(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl fly_diarize::DiarizationEngine for CountingDiarizer {
    fn id(&self) -> &'static str {
        "fake"
    }
    async fn diarize(
        &self,
        _wav: &Path,
        _opts: &fly_diarize::DiarizeOptions,
    ) -> fly_diarize::Result<Vec<fly_core::SpeakerTurn>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(vec![fly_core::SpeakerTurn {
            speaker_key: "spk_0".into(),
            start_ms: 0,
            end_ms: 400_000,
        }])
    }
}

/// A meeting with a microphone and a system channel of `stretches` loud
/// stretches of 100 s each, i.e. one ASR batch each.
fn two_channel_meeting(state: &AppState, mic: usize, system: usize) -> String {
    let storage = state.storage.lock().unwrap();
    let note = storage.create_note("t", None).unwrap();
    let meeting = storage.create_meeting("t", &note.id, &[]).unwrap();
    let dir = state.data_dir.join("recordings/m");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, stretches) in [("mic", mic), ("system", system)] {
        let mut samples = Vec::new();
        for _ in 0..stretches {
            samples.extend(std::iter::repeat_n(0.0f32, 16_000 * 15));
            samples.extend((0..16_000 * 100).map(|i| 0.4 * (i as f32 * 0.3).sin()));
        }
        samples.extend(std::iter::repeat_n(0.0f32, 16_000 * 5));
        fly_audio::mix::write_wav_mono_16(
            &dir.join(format!("recording.{name}.wav")),
            &samples,
            16_000,
        )
        .unwrap();
    }
    storage
        .end_meeting(
            &meeting.id,
            &fly_core::RecordingRef {
                mic_path: Some("recordings/m/recording.mic.wav".into()),
                system_path: Some("recordings/m/recording.system.wav".into()),
                mixed_path: None,
                playback_path: None,
                duration_ms: 350_000,
            },
        )
        .unwrap();
    meeting.id
}

/// Run the pipeline with the counting engines; `during(n)` runs inside the
/// n-th decode.
fn run_counted(
    state: &Arc<AppState>,
    meeting_id: &str,
    decoded: &Arc<AtomicUsize>,
    diarized: &Arc<AtomicUsize>,
    during: impl Fn(usize) + Send + Sync + 'static,
) -> Result<fly_core::Transcript, String> {
    let model = state.data_dir.join("fake-model.bin");
    std::fs::write(&model, b"x").unwrap();
    // a run that stopped leaves its stage; the scheduler clears it
    state.pipeline_stage.lock().unwrap().remove(meeting_id);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(fly_app_lib::pipeline::run_with_asr_engine(
            state,
            &on_stage(),
            &on_model(),
            meeting_id,
            Box::new(CountingAsr {
                model,
                decoded: decoded.clone(),
                during: Arc::new(during),
            }),
            Some(Box::new(CountingDiarizer(diarized.clone()))),
        ))
}

fn texts(t: &fly_core::Transcript) -> Vec<(String, u64, u64, String)> {
    t.segments
        .iter()
        .map(|s| (s.speaker_key.clone(), s.start_ms, s.end_ms, s.text.clone()))
        .collect()
}

/// The heart of "recording first": a recording that starts in the middle of a
/// transcription stops it after the batch in hand, and nothing finished is
/// done again afterwards, also when the app was restarted in between. The
/// transcript is the one an undisturbed run gives.
#[test]
fn a_recording_pauses_a_run_and_it_resumes_where_it_stopped() {
    let undisturbed = {
        let (_dir, state) = test_state();
        let state = Arc::new(state);
        let id = two_channel_meeting(&state, 1, 3);
        let (decoded, diarized) = Default::default();
        let t = run_counted(&state, &id, &decoded, &diarized, |_| {}).unwrap();
        assert_eq!(decoded.load(Ordering::SeqCst), 4, "one batch per stretch");
        texts(&t)
    };

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(fly_secrets::MemorySecretStore::default());
    let open = || Arc::new(AppState::init_with(dir.path().to_path_buf(), secrets.clone()).unwrap());
    let state = open();
    let id = two_channel_meeting(&state, 1, 3);
    let (decoded, diarized): (Arc<AtomicUsize>, Arc<AtomicUsize>) = Default::default();

    // the recording starts during the first system batch (mic done)
    let recorder = state.clone();
    let paused = run_counted(&state, &id, &decoded, &diarized, move |n| {
        if n == 2 {
            *recorder.recording.lock().unwrap() = Some(fake_recording("live"));
        }
    });
    assert_eq!(
        paused.unwrap_err(),
        fly_app_lib::pipeline::PAUSED_MARKER,
        "stopped for the recording, not failed or cancelled"
    );
    assert_eq!(
        decoded.load(Ordering::SeqCst),
        2,
        "the batch in hand was finished, the next not started"
    );
    assert!(state
        .storage
        .lock()
        .unwrap()
        .get_transcript(&id)
        .unwrap()
        .is_none());

    // the app quits during the recording and is opened again
    drop(state);
    let state = open();
    // a second recording starts during the very last batch: everything is
    // transcribed, and diarization (heavy, local) must wait too
    let recorder = state.clone();
    let paused = run_counted(&state, &id, &decoded, &diarized, move |n| {
        if n == 4 {
            *recorder.recording.lock().unwrap() = Some(fake_recording("live"));
        }
    });
    assert_eq!(paused.unwrap_err(), fly_app_lib::pipeline::PAUSED_MARKER);
    assert_eq!(decoded.load(Ordering::SeqCst), 4);
    assert_eq!(diarized.load(Ordering::SeqCst), 0);

    *state.recording.lock().unwrap() = None;
    let t = run_counted(&state, &id, &decoded, &diarized, |_| {}).unwrap();
    assert_eq!(decoded.load(Ordering::SeqCst), 4, "nothing decoded twice");
    assert_eq!(diarized.load(Ordering::SeqCst), 1);
    assert_eq!(texts(&t), undisturbed);
    let scratch = fly_storage::scratch::meeting_scratch_dir(&state.data_dir, &id);
    assert!(!scratch.exists(), "nothing left behind");
}

/// The user deletes the meeting while a recording is also starting: the
/// cancel is what ends the run, so it isn't queued to resume.
#[test]
fn a_cancel_wins_over_a_pause() {
    let (_dir, state) = test_state();
    let state = Arc::new(state);
    let id = two_channel_meeting(&state, 1, 2);
    let (decoded, diarized) = Default::default();
    let (both, meeting) = (state.clone(), id.clone());
    let stopped = run_counted(&state, &id, &decoded, &diarized, move |_| {
        *both.recording.lock().unwrap() = Some(fake_recording("live"));
        both.cancel_requests.lock().unwrap().insert(meeting.clone());
    });
    assert_eq!(stopped.unwrap_err(), fly_asr::CANCELLED_MARKER);
}
