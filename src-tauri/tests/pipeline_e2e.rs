//! Golden transcription/diarization test (spec §11): runs the REAL pipeline
//! (whisper.cpp + sherpa-onnx sidecars) over the committed two-voice TTS
//! fixture and asserts WER and speaker attribution stay within tolerance.
//!
//! Heavy + needs artifacts on disk, so it is `#[ignore]` for plain
//! `cargo test`. Run locally with:
//!   cargo test -p fly-app --features harnesses --test pipeline_e2e -- --ignored --nocapture
//!
//! Artifacts are hardlinked from the real FlyOnTheWall data dir (%APPDATA%/FlyOnTheWall);
//! the test skips (passes with a notice) when they are not installed.

use fly_app_lib::gpu;
use fly_app_lib::pipeline;
use fly_app_lib::state::AppState;
use fly_core::RecordingRef;

const REFERENCE: &str = "good morning everyone let us start with the quarterly budget review \
thanks david the engineering budget is on track but marketing needs another fifty thousand dollars \
understood can you send me the updated forecast by friday \
yes i will share the forecast document tomorrow morning \
perfect then we all agree to approve the additional marketing spend";

fn normalize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Word error rate via Levenshtein distance over word tokens.
fn wer(reference: &str, hypothesis: &str) -> f64 {
    let r = normalize(reference);
    let h = normalize(hypothesis);
    let mut dp: Vec<Vec<usize>> = vec![vec![0; h.len() + 1]; r.len() + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=r.len() {
        for j in 1..=h.len() {
            let cost = usize::from(r[i - 1] != h[j - 1]);
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }
    dp[r.len()][h.len()] as f64 / r.len() as f64
}

/// Recursively hardlink a directory tree (same-volume, instant, no copies).
fn link_tree(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            link_tree(&entry.path(), &target)?;
        } else {
            std::fs::hard_link(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Installed-file path of a registry artifact (relative to the data dir) —
/// the same probe path the app checks, so a version bump in models.rs can't
/// leave these tests looking in a stale location.
fn probe(id: &str) -> &'static str {
    fly_app_lib::models::artifact(id)
        .unwrap_or_else(|| panic!("no {id} artifact on this OS"))
        .probe_rel
}

#[test]
#[ignore = "needs whisper/sherpa artifacts in %APPDATA%/FlyOnTheWall; run with --ignored"]
fn golden_fixture_transcribes_and_diarizes() {
    let real_data = dirs::data_dir().unwrap().join("FlyOnTheWall");
    let needed = [
        probe("whisper-bin"),
        probe("sherpa-bin"),
        "models/diarize/sherpa-onnx-pyannote-segmentation-3-0/model.onnx",
        "models/diarize/campplus.onnx",
        "models/asr/ggml-small-q5_1.bin",
    ];
    if needed.iter().any(|p| !real_data.join(p).exists()) {
        eprintln!(
            "SKIP: artifacts not installed under {}",
            real_data.display()
        );
        return;
    }

    // FLYONTHEWALL_E2E_GPU=1 runs the golden fixture through the Vulkan GPU engine
    // instead of CPU (needs the whisper-bin-vulkan artifact installed). The
    // first GPU Automatic would try is chosen by name, which skips the
    // in-pipeline speed test so the test exercises decode, not the gate.
    let gpu = std::env::var("FLYONTHEWALL_E2E_GPU").is_ok_and(|v| !v.is_empty() && v != "0");
    if gpu
        && fly_app_lib::models::artifact("whisper-bin-vulkan")
            .is_none_or(|a| !real_data.join(a.probe_rel).exists())
    {
        eprintln!("SKIP: FLYONTHEWALL_E2E_GPU set but whisper-bin-vulkan is not installed");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    for sub in ["bin/whisper", "bin/sherpa", "models/diarize"] {
        link_tree(&real_data.join(sub), &data_dir.join(sub)).unwrap();
    }
    if gpu {
        link_tree(
            &real_data.join("bin/whisper-vulkan"),
            &data_dir.join("bin/whisper-vulkan"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(data_dir.join("models/asr")).unwrap();
    std::fs::hard_link(
        real_data.join("models/asr/ggml-small-q5_1.bin"),
        data_dir.join("models/asr/ggml-small-q5_1.bin"),
    )
    .unwrap();

    let state = AppState::init_with(
        data_dir.clone(),
        std::sync::Arc::new(fly_secrets::MemorySecretStore::default()),
    )
    .unwrap();

    let best_gpu = if gpu {
        first_gpu(&state)
    } else {
        String::new()
    };

    // fixture as a single mixed track (the import path: diarize whole track)
    let (meeting_id, fixture_ok) = {
        let storage = state.storage.lock().unwrap();
        storage.set_setting("asr.tier", "light").unwrap();
        storage
            .set_setting("asr.model_id", "ggml-small-q5_1")
            .unwrap();
        // Deterministic engine selection: this test validates one specific
        // path, never whichever verdict this machine's benchmark would give.
        if gpu {
            gpu::set_choice(&storage, &gpu::Choice::Named(best_gpu.clone())).unwrap();
        } else {
            storage.set_setting("asr.use_gpu", "false").unwrap();
        }
        let note = storage.create_note("Golden fixture", None).unwrap();
        let meeting = storage
            .create_meeting("Golden fixture", &note.id, &[])
            .unwrap();
        let rec_dir = data_dir.join("recordings").join(&meeting.id);
        std::fs::create_dir_all(&rec_dir).unwrap();
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/meeting-fixture.wav");
        std::fs::copy(&fixture, rec_dir.join("recording.mixed.wav")).unwrap();
        storage
            .end_meeting(
                &meeting.id,
                &RecordingRef {
                    mic_path: None,
                    system_path: None,
                    mixed_path: Some(format!("recordings/{}/recording.mixed.wav", meeting.id)),
                    playback_path: None,
                    duration_ms: 27_540,
                },
            )
            .unwrap();
        (meeting.id, fixture.exists())
    };
    assert!(fixture_ok, "fixture wav missing from repo");

    let on_stage = |p: pipeline::PipelineProgress| eprintln!("stage: {}", p.stage);
    let on_model = |p: fly_app_lib::models::ModelProgress| eprintln!("model: {}", p.stage);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let transcript = runtime
        .block_on(pipeline::run_with(
            &state,
            &on_stage,
            &on_model,
            &meeting_id,
        ))
        .expect("pipeline should succeed");

    // --- the requested engine actually ran (no silent CPU fallback) ---
    let expected_engine = if gpu {
        "whisper.cpp-vulkan"
    } else {
        "whisper.cpp"
    };
    assert_eq!(
        transcript.engine, expected_engine,
        "expected the {expected_engine} engine to produce this transcript"
    );

    // --- accuracy: WER within tolerance on clean TTS audio ---
    let hypothesis: String = transcript
        .segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let wer_val = wer(REFERENCE, &hypothesis);
    eprintln!("WER = {wer_val:.3}");
    eprintln!("hypothesis: {hypothesis}");
    assert!(
        wer_val < 0.25,
        "WER {wer_val:.3} exceeded tolerance; hypothesis: {hypothesis}"
    );

    // --- diarization: exactly two speakers, correctly attributed ---
    let speaker_keys: std::collections::HashSet<_> = transcript
        .segments
        .iter()
        .map(|s| s.speaker_key.clone())
        .filter(|k| k != "spk_unknown")
        .collect();
    assert_eq!(
        speaker_keys.len(),
        2,
        "expected 2 speakers, got {speaker_keys:?}"
    );

    let speaker_of = |needle: &str| -> Option<String> {
        transcript
            .segments
            .iter()
            .find(|s| s.text.to_lowercase().contains(needle))
            .map(|s| s.speaker_key.clone())
    };
    let david = speaker_of("quarterly budget").expect("David's opening line missing");
    let zira = speaker_of("engineering budget").expect("Zira's reply missing");
    assert_ne!(
        david, zira,
        "the two scripted voices must map to different speakers"
    );

    // --- persistence: markdown + json mirrors exist and are searchable ---
    {
        let storage = state.storage.lock().unwrap();
        let loaded = storage.get_transcript(&meeting_id).unwrap().unwrap();
        assert_eq!(loaded.segments.len(), transcript.segments.len());
        let hits = storage.search("forecast", 10).unwrap();
        assert!(!hits.is_empty(), "transcript should be searchable");
    }
    // mirrors live inside the meeting's folder; the 16 kHz intermediate is
    // cleaned up after success (only the real recording remains)
    let rec_dir = data_dir.join("recordings").join(&meeting_id);
    assert!(rec_dir.join("transcript.md").exists());
    assert!(rec_dir.join("transcript.json").exists());
    assert!(rec_dir.join("recording.mixed.wav").exists());
    assert!(
        !rec_dir.join("track.16k.wav").exists(),
        "16k intermediate should be removed after a successful run"
    );
}

/// Forced-fallback: the GPU verdict says "gpu" but the Vulkan exe is broken
/// (planted garbage). The pipeline must complete on the CPU engine, label the
/// transcript accordingly, and re-pin this "machine" to CPU so the failure
/// is not retried every meeting.
#[test]
#[ignore = "needs whisper/sherpa artifacts in %APPDATA%/FlyOnTheWall; run with --ignored"]
#[cfg(target_os = "windows")]
fn gpu_failure_falls_back_to_cpu() {
    let real_data = dirs::data_dir().unwrap().join("FlyOnTheWall");
    let needed = [
        probe("whisper-bin"),
        probe("sherpa-bin"),
        "models/diarize/sherpa-onnx-pyannote-segmentation-3-0/model.onnx",
        "models/diarize/campplus.onnx",
        "models/asr/ggml-small-q5_1.bin",
    ];
    if needed.iter().any(|p| !real_data.join(p).exists()) {
        eprintln!(
            "SKIP: artifacts not installed under {}",
            real_data.display()
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    for sub in ["bin/whisper", "bin/sherpa", "models/diarize"] {
        link_tree(&real_data.join(sub), &data_dir.join(sub)).unwrap();
    }
    std::fs::create_dir_all(data_dir.join("models/asr")).unwrap();
    std::fs::hard_link(
        real_data.join("models/asr/ggml-small-q5_1.bin"),
        data_dir.join("models/asr/ggml-small-q5_1.bin"),
    )
    .unwrap();
    // Plant a "Vulkan build" whose exe can't run: the registry probe exists,
    // so gpu::plan resolves it, and the launch fails at transcribe time.
    let fake_gpu_exe = data_dir.join(probe("whisper-bin-vulkan"));
    std::fs::create_dir_all(fake_gpu_exe.parent().unwrap()).unwrap();
    std::fs::write(&fake_gpu_exe, b"not an executable").unwrap();
    // complete otherwise, or it would be downloaded again
    for dll in [
        "ggml-vulkan.dll",
        "ggml-base.dll",
        "ggml.dll",
        "whisper.dll",
    ] {
        std::fs::write(fake_gpu_exe.with_file_name(dll), b"x").unwrap();
    }

    let state = AppState::init_with(
        data_dir.clone(),
        std::sync::Arc::new(fly_secrets::MemorySecretStore::default()),
    )
    .unwrap();

    let meeting_id = {
        let storage = state.storage.lock().unwrap();
        storage.set_setting("asr.tier", "light").unwrap();
        storage
            .set_setting("asr.model_id", "ggml-small-q5_1")
            .unwrap();
        // A card listed earlier: the broken build can't list any itself.
        storage
            .set_setting(
                gpu::DEVICES_KEY,
                r#"[{"id":"Some GPU","name":"Some GPU","kind":"dedicated","memory_mb":null,"index":0}]"#,
            )
            .unwrap();
        gpu::set_choice(&storage, &gpu::Choice::Named("Some GPU".into())).unwrap();
        let note = storage.create_note("Fallback test", None).unwrap();
        let meeting = storage
            .create_meeting("Fallback test", &note.id, &[])
            .unwrap();
        let rec_dir = data_dir.join("recordings").join(&meeting.id);
        std::fs::create_dir_all(&rec_dir).unwrap();
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/meeting-fixture.wav");
        std::fs::copy(&fixture, rec_dir.join("recording.mixed.wav")).unwrap();
        storage
            .end_meeting(
                &meeting.id,
                &RecordingRef {
                    mic_path: None,
                    system_path: None,
                    mixed_path: Some(format!("recordings/{}/recording.mixed.wav", meeting.id)),
                    playback_path: None,
                    duration_ms: 27_540,
                },
            )
            .unwrap();
        meeting.id
    };

    let on_stage = |p: pipeline::PipelineProgress| {
        eprintln!("stage: {} {}", p.stage, p.detail.unwrap_or_default())
    };
    let on_model = |p: fly_app_lib::models::ModelProgress| eprintln!("model: {}", p.stage);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let transcript = runtime
        .block_on(pipeline::run_with(
            &state,
            &on_stage,
            &on_model,
            &meeting_id,
        ))
        .expect("pipeline must survive a broken GPU build via CPU fallback");

    assert_eq!(
        transcript.engine, "whisper.cpp",
        "fallback transcript must be labeled with the CPU engine"
    );
    assert!(
        !transcript.segments.is_empty(),
        "fallback transcript should contain real segments"
    );

    // the failure is remembered, and a first one doesn't pause the GPU
    let storage = state.storage.lock().unwrap();
    let hardware = gpu::hardware(&storage);
    let fault = hardware.fault.expect("the failed GPU run is shown");
    assert_eq!(fault.device_name, "Some GPU");
    assert_eq!(fault.finished_on, "cpu");
    assert!(!fault.paused);
}

/// The GPU Automatic would try first on this computer.
#[cfg(windows)]
fn first_gpu(state: &AppState) -> String {
    let gpus = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(gpu::refresh_devices(state))
        .expect("the Vulkan build lists the graphics cards");
    eprintln!("graphics cards: {gpus:#?}");
    gpus.first().expect("a graphics card").id.clone()
}

#[cfg(not(windows))]
fn first_gpu(_: &AppState) -> String {
    "auto".into()
}

/// Automatic on this computer, from nothing: list the GPUs, time them against
/// the CPU, transcribe on the first one that wins. Run it with
/// GGML_VK_VISIBLE_DEVICES unset and set: the outcome must be the same.
#[cfg(windows)]
#[test]
#[ignore = "needs a GPU and whisper/whisper-vulkan/sherpa artifacts; run with --ignored"]
fn automatic_transcribes_on_the_first_gpu() {
    let real_data = dirs::data_dir().unwrap().join("FlyOnTheWall");
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_path_buf();
    for sub in [
        "bin/whisper",
        "bin/whisper-vulkan",
        "bin/sherpa",
        "models/diarize",
    ] {
        link_tree(&real_data.join(sub), &data_dir.join(sub)).unwrap();
    }
    const MODEL: &str = "ggml-small-q5_1";
    let model = format!("models/asr/{MODEL}.bin");
    std::fs::create_dir_all(data_dir.join("models/asr")).unwrap();
    std::fs::hard_link(real_data.join(&model), data_dir.join(&model)).unwrap();
    let state = AppState::init_with(
        data_dir.clone(),
        std::sync::Arc::new(fly_secrets::MemorySecretStore::default()),
    )
    .unwrap();
    let meeting_id = {
        let storage = state.storage.lock().unwrap();
        storage.set_setting("asr.model_id", MODEL).unwrap();
        // what an older version left behind: measured on whichever GPU was 0
        storage
            .set_setting(
                gpu::BENCH_KEY,
                r#"{"verdict":"cpu","reason":"benchmark","gpu_secs":24.0,"cpu_secs":1.0,"model_id":"ggml-small-q5_1"}"#,
            )
            .unwrap();
        let note = storage.create_note("Automatic", None).unwrap();
        let meeting = storage.create_meeting("Automatic", &note.id, &[]).unwrap();
        let rec_dir = data_dir.join("recordings").join(&meeting.id);
        std::fs::create_dir_all(&rec_dir).unwrap();
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/meeting-fixture.wav");
        std::fs::copy(&fixture, rec_dir.join("recording.mixed.wav")).unwrap();
        storage
            .end_meeting(
                &meeting.id,
                &RecordingRef {
                    mic_path: None,
                    system_path: None,
                    mixed_path: Some(format!("recordings/{}/recording.mixed.wav", meeting.id)),
                    playback_path: None,
                    duration_ms: 27_540,
                },
            )
            .unwrap();
        meeting.id
    };
    let transcript = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(pipeline::run_with(
            &state,
            &|p: pipeline::PipelineProgress| {
                eprintln!("stage: {} {}", p.stage, p.detail.unwrap_or_default())
            },
            &|p: fly_app_lib::models::ModelProgress| eprintln!("model: {}", p.stage),
            &meeting_id,
        ))
        .unwrap();
    let hardware = gpu::hardware(&state.storage.lock().unwrap());
    eprintln!("{hardware:#?}");
    if hardware.devices.len() < 2 {
        eprintln!("SKIP: this check needs two graphics cards");
        return;
    }
    assert_eq!(hardware.devices[0].kind, gpu::GpuKind::Dedicated);
    assert_eq!(hardware.tests.len(), hardware.devices.len());
    let first = hardware
        .tests
        .iter()
        .find(|t| t.device_id == hardware.devices[0].id)
        .unwrap();
    assert!(first.gpu_wins);
    // A GPU run only succeeds on the very device it was given
    // (fly_asr::vulkan::check_used), so this says which one it was.
    assert_eq!(transcript.engine, "whisper.cpp-vulkan");
    assert!(hardware.fault.is_none());
}

/// A scratch app with this computer's engines and one recording of the
/// fixture. The files are hard links: replace them, never write into them.
#[cfg(windows)]
struct Scratch {
    dir: tempfile::TempDir,
    state: AppState,
    meeting_id: String,
}

#[cfg(windows)]
impl Scratch {
    const MODEL: &str = "ggml-small-q5_1";

    fn new() -> Self {
        let real_data = dirs::data_dir().unwrap().join("FlyOnTheWall");
        let dir = tempfile::tempdir().unwrap();
        for sub in [
            "bin/whisper",
            "bin/whisper-vulkan",
            "bin/sherpa",
            "models/diarize",
        ] {
            link_tree(&real_data.join(sub), &dir.path().join(sub)).unwrap();
        }
        let model = format!("models/asr/{}.bin", Self::MODEL);
        std::fs::create_dir_all(dir.path().join("models/asr")).unwrap();
        std::fs::hard_link(real_data.join(&model), dir.path().join(&model)).unwrap();
        let state = AppState::init_with(
            dir.path().to_path_buf(),
            std::sync::Arc::new(fly_secrets::MemorySecretStore::default()),
        )
        .unwrap();
        let storage = state.storage.lock().unwrap();
        storage.set_setting("asr.model_id", Self::MODEL).unwrap();
        let note = storage.create_note("Scratch", None).unwrap();
        let meeting_id = storage.create_meeting("Scratch", &note.id, &[]).unwrap().id;
        let rec_dir = dir.path().join("recordings").join(&meeting_id);
        std::fs::create_dir_all(&rec_dir).unwrap();
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/meeting-fixture.wav");
        std::fs::copy(&fixture, rec_dir.join("recording.mixed.wav")).unwrap();
        let recording = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(format!("recordings/{meeting_id}/recording.mixed.wav")),
            playback_path: None,
            duration_ms: 27_540,
        };
        storage.end_meeting(&meeting_id, &recording).unwrap();
        drop(storage);
        Self {
            dir,
            state,
            meeting_id,
        }
    }

    fn vulkan_cli(&self) -> std::path::PathBuf {
        self.dir.path().join(probe("whisper-bin-vulkan"))
    }

    /// The engine that transcribed the recording, the GPU state afterwards and
    /// the details the run showed.
    fn run(&self) -> (String, gpu::Hardware, Vec<String>) {
        let started = std::time::Instant::now();
        let details = std::sync::Mutex::new(Vec::new());
        let transcript = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(pipeline::run_with(
                &self.state,
                &|p: pipeline::PipelineProgress| {
                    let detail = p.detail.unwrap_or_default();
                    eprintln!("{:?} {} {detail}", started.elapsed(), p.stage);
                    details.lock().unwrap().push(detail);
                },
                &|_| {},
                &self.meeting_id,
            ))
            .unwrap();
        assert!(!transcript.segments.is_empty());
        let hardware = gpu::hardware(&self.state.storage.lock().unwrap());
        eprintln!("{} {hardware:#?}", transcript.engine);
        (transcript.engine, hardware, details.into_inner().unwrap())
    }

    /// Put a program that hangs in place of the Vulkan whisper-cli. Asked for
    /// the list of GPUs (no `-dev`) it answers, unless `always`.
    fn plant_hanging_cli(&self, always: bool) {
        let source = self.dir.path().join("hang.rs");
        std::fs::write(
            &source,
            format!(
                r#"fn main() {{
                    if !{always} && !std::env::args().any(|a| a == "-dev") {{
                        eprintln!("ggml_vulkan: 0 = Hanging GPU (D) | uma: 0 | fp16: 1");
                        eprintln!("whisper_init_from_file: loading model from 'x'");
                        std::process::exit(3);
                    }}
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }}"#
            ),
        )
        .unwrap();
        let exe = self.vulkan_cli();
        std::fs::remove_file(&exe).unwrap(); // a link to the real one
        let built = std::process::Command::new("rustc")
            .args([source.as_os_str(), "-o".as_ref(), exe.as_os_str()])
            .status()
            .unwrap();
        assert!(built.success());
    }
}

/// Security software removed only ggml-vulkan.dll: whisper then lists no GPU
/// and exits like always. The build is downloaded again, once.
#[cfg(windows)]
#[test]
#[ignore = "needs a GPU, artifacts and the network (17 MB); run with --ignored"]
fn a_missing_vulkan_dll_is_repaired_once() {
    let app = Scratch::new();
    let dll = app.vulkan_cli().with_file_name("ggml-vulkan.dll");
    std::fs::remove_file(&dll).unwrap();
    let (engine, hardware, _) = app.run();
    assert!(dll.exists());
    assert_eq!(engine, "whisper.cpp-vulkan");
    assert!(hardware.off.is_none());

    // removed again: no second download, the CPU, and what's known stays known
    std::fs::remove_file(&dll).unwrap();
    for told in [true, false] {
        let (engine, after, _) = app.run();
        assert!(!dll.exists());
        assert_eq!(engine, "whisper.cpp");
        assert_eq!(after.off.unwrap().cause, gpu::OffCause::Damaged);
        assert_eq!(after.devices, hardware.devices);
        assert_eq!(after.tests.len(), hardware.tests.len());
        let storage = app.state.storage.lock().unwrap();
        assert_eq!(gpu::off_notice(&storage).is_some(), told);
        gpu::dismiss_off_notice(&storage).unwrap();
    }
}

/// A driver that hangs is given up on, wherever it hangs.
#[cfg(windows)]
#[test]
#[ignore = "needs whisper/sherpa artifacts and rustc, takes 10 minutes; run with --ignored"]
fn a_hung_gpu_does_not_hold_up_the_queue() {
    // while listing: no GPU run is even started
    let app = Scratch::new();
    app.plant_hanging_cli(true);
    let (engine, hardware, details) = app.run();
    assert_eq!(engine, "whisper.cpp");
    assert_eq!(hardware.off.unwrap().cause, gpu::OffCause::Listing);
    assert!(hardware.fault.is_none());
    assert!(!details.iter().any(|d| d.starts_with("GPU")));

    // while timing it, and the CPU finishes the recording
    let app = Scratch::new();
    app.plant_hanging_cli(false);
    let (engine, hardware, details) = app.run();
    assert_eq!(engine, "whisper.cpp");
    assert!(details
        .iter()
        .any(|d| d == "Hanging GPU failed the speed test"));
    let fault = hardware.fault.unwrap();
    assert_eq!(
        (fault.device_id.as_str(), fault.finished_on.as_str()),
        ("Hanging GPU", "cpu")
    );
    assert_eq!(hardware.off.unwrap().cause, gpu::OffCause::Failed);

    // while transcribing
    let choice = gpu::Choice::Named("Hanging GPU".into());
    gpu::set_choice(&app.state.storage.lock().unwrap(), &choice).unwrap();
    let (engine, hardware, details) = app.run();
    assert_eq!(engine, "whisper.cpp");
    assert!(details
        .iter()
        .any(|d| d.starts_with("GPU transcription failed")));
    assert!(
        !hardware.fault.unwrap().paused,
        "a new choice starts afresh"
    );
}
