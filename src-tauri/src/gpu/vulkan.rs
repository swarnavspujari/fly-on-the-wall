//! The Windows side: listing GPUs, the speed test, and the plan for one run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fly_asr::vulkan::{ListedDevice, VulkanDevice, VISIBLE_DEVICES_VAR};
use fly_asr::{TranscribeOptions, TranscriptionEngine};

use super::rules::{self, Adapter};
use super::{Choice, GpuDevice, GpuTier, SpeedTest};
use crate::models;
use crate::scheduler::recording_active;
use crate::state::AppState;

/// Speech the speed test's sample aims for. Long enough that decode time
/// dominates the GPU's one-time startup (shader/model upload), short
/// enough to stay a "one-time ~a minute or two" cost on slow CPUs.
const BENCH_SPEECH_TARGET_MS: u64 = 60_000;
/// Below this much detected speech the sample proves nothing — skip
/// the test (stay on CPU, no result) and try on a later meeting.
const BENCH_MIN_SPEECH_MS: u64 = 10_000;

/// Listing takes about a second. A driver that hangs is given up on.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// One listing at a time, whoever asks.
static LISTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static LAST_FAILED: AtomicBool = AtomicBool::new(false);

pub(super) fn last_listing_failed() -> bool {
    LAST_FAILED.load(Ordering::Relaxed)
}

/// List the GPUs in the background and tell the window (`asr:hardware`). For
/// Settings only, so it gives way: every transcription looks again anyway.
pub fn refresh_in_background(app: &tauri::AppHandle) {
    use tauri::{Emitter, Manager};
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        if LISTING.try_lock().is_err() || recording_active(&state) {
            return;
        }
        if refresh_devices(&state).await.is_ok() || last_listing_failed() {
            let _ = app.emit("asr:hardware", ());
        }
    });
}

/// List the GPUs and remember them. Never during a recording, and one that
/// starts meanwhile ends it.
pub async fn refresh_devices(state: &AppState) -> Result<Vec<GpuDevice>, String> {
    let _one = LISTING.lock().await;
    if recording_active(state) {
        return Err("recording".into());
    }
    let exe = models::artifact(super::VULKAN_TOOL_ID)
        .and_then(|a| models::installed_path(&state.data_dir, a));
    let listed = match &exe {
        // Not downloaded yet (it comes with the first transcription): the
        // names Windows knows will do for the menu.
        None => Ok(None),
        Some(exe) => list(exe, LIST_TIMEOUT, &|| recording_active(state))
            .await
            .map(Some),
    };
    // cut short by a recording is not a failure: there will be another look
    LAST_FAILED.store(
        listed.is_err() && !recording_active(state),
        Ordering::Relaxed,
    );
    let listed =
        listed.inspect_err(|e| tracing::warn!(error = %e, "could not list the graphics cards"))?;
    let adapters = tauri::async_runtime::spawn_blocking(adapters)
        .await
        .unwrap_or_default();
    let devices = rules::device_list(listed.as_deref(), &adapters);
    tracing::info!(?devices, "graphics cards");
    let storage = state.storage.lock().unwrap();
    super::write_json(&storage, super::DEVICES_KEY, &devices);
    if listed.is_some() {
        rules::adopt_old_result(&storage, &devices);
    }
    Ok(devices)
}

/// Ask the Vulkan whisper-cli itself, so names and indices are exactly what a
/// run will see. It has no list option, but it lists the devices before it
/// reads the model, so a model it can't read makes it print the list and stop.
async fn list(
    exe: &Path,
    timeout: Duration,
    give_up: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<ListedDevice>, String> {
    let unreadable = std::env::temp_dir().join(format!(
        "flyonthewall-gpu-list-{}-{}.bin",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    ));
    std::fs::write(&unreadable, [0u8; 64]).map_err(|e| e.to_string())?;
    let result = run_list(exe, &unreadable, timeout, give_up).await;
    let _ = std::fs::remove_file(&unreadable);
    result
}

async fn run_list(
    exe: &Path,
    unreadable: &Path,
    timeout: Duration,
    give_up: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<ListedDevice>, String> {
    let sp = fly_sidecar::prepare(&[unreadable])?;
    let mut cmd = tokio::process::Command::new(exe);
    if let Some(dir) = &sp.current_dir {
        cmd.current_dir(dir);
    }
    cmd.env_remove(VISIBLE_DEVICES_VAR)
        .arg("-m")
        .arg(&sp.args[0])
        .arg("-f")
        .arg(&sp.args[0])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        .creation_flags(0x0800_0000 | 0x0000_4000);
    let stop = async {
        while !give_up() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    // Whichever is first. Dropping the process future kills the process.
    let output = tokio::select! {
        out = cmd.output() => out.map_err(|e| format!("couldn't start: {e}"))?,
        () = tokio::time::sleep(timeout) => return Err("timed out".into()),
        () = stop => return Err("a recording started".into()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    // It got as far as the model, so the list is complete, even an empty one.
    if !stderr.contains("loading model from") {
        return Err(format!("no list ({})", output.status));
    }
    Ok(fly_asr::vulkan::parse_devices(&stderr))
}

/// The graphics cards Windows knows, without its software renderer.
fn adapters() -> Vec<Adapter> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    };
    let mut out = Vec::new();
    // SAFETY: plain DXGI queries; every interface is released on drop.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            out.push(Adapter {
                name: String::from_utf16_lossy(&desc.Description)
                    .trim_end_matches('\0')
                    .trim()
                    .to_string(),
                memory_mb: desc.DedicatedVideoMemory as u64 >> 20,
            });
        }
    }
    out
}

pub struct PlanRequest<'a> {
    pub cpu_exe: &'a Path,
    pub model_path: &'a Path,
    pub model_id: &'a str,
    pub threads: usize,
    pub opts: &'a TranscribeOptions,
    /// Original recording wav to cut the speed test's sample from.
    pub sample_src: &'a Path,
}

/// The GPUs this transcription should try before the CPU, best first. Empty =
/// CPU. A needed speed test runs here and narrates itself through `notify`
/// (one-line details on `pipeline:progress`).
pub async fn plan(
    state: &AppState,
    on_model: models::ProgressSink<'_>,
    notify: &(dyn Fn(String) + Send + Sync),
    req: PlanRequest<'_>,
) -> Vec<GpuTier> {
    let choice = super::choice(&state.storage.lock().unwrap());
    if choice == Choice::Cpu {
        return Vec::new();
    }
    // No PATH fallback: a PATH `whisper-cli` is the CPU one.
    let exe = match models::ensure(on_model, &state.data_dir, super::VULKAN_TOOL_ID).await {
        Ok(exe) => exe,
        Err(e) => {
            // Likely offline, so nothing is remembered: CPU now, GPU on a
            // later meeting.
            tracing::warn!(error = %e, "Vulkan whisper build unavailable — using CPU");
            return Vec::new();
        }
    };
    // Indices move, so list again for every run. If that fails, the last list
    // is worth a try: a run on the wrong device is caught.
    let devices = match refresh_devices(state).await {
        Ok(devices) => devices,
        Err(_) => super::devices(&state.storage.lock().unwrap()),
    };
    let found = {
        let storage = state.storage.lock().unwrap();
        rules::candidates(&choice, &devices, &|d| {
            rules::is_paused(&storage, &devices, &d.id, req.model_id)
        })
    };
    if let Some(missing) = &found.missing {
        tracing::warn!(gpu = %missing, "the chosen graphics card isn't available");
        notify(format!("{missing} isn't available. Using Automatic"));
    }
    let mut tiers: Vec<GpuTier> = found
        .devices
        .iter()
        .filter_map(|d| {
            Some(GpuTier {
                exe: exe.clone(),
                device: VulkanDevice {
                    index: d.index?,
                    name: d.name.clone(),
                },
                key: super::key(&d.id, req.model_id),
            })
        })
        .collect();
    if !found.skip_test {
        let tests = speed_tests(state, notify, &req, &tiers).await;
        tiers.retain(|t| tests.get(&t.key).is_some_and(|r| r.gpu_wins));
    }
    let order: Vec<&str> = tiers.iter().map(|t| t.device.name.as_str()).collect();
    tracing::info!(?choice, ?order, "graphics cards for this run");
    tiers
}

/// The stored speed tests, after running the ones `tiers` still lack.
async fn speed_tests(
    state: &AppState,
    notify: &(dyn Fn(String) + Send + Sync),
    req: &PlanRequest<'_>,
    tiers: &[GpuTier],
) -> BTreeMap<String, SpeedTest> {
    let mut tests = super::tests(&state.storage.lock().unwrap());
    let untested: Vec<&GpuTier> = tiers
        .iter()
        .filter(|t| !tests.contains_key(&t.key))
        .collect();
    if untested.is_empty() || recording_active(state) {
        return tests;
    }
    let sample = match build_bench_sample(req.sample_src) {
        Ok(Some(s)) => s,
        Ok(None) => {
            tracing::info!("not enough speech for a GPU speed test — CPU this time");
            return tests;
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not build the GPU speed test's sample");
            return tests;
        }
    };
    notify(format!(
        "one-time GPU speed test on this machine ({} s of speech)…",
        sample.speech_ms / 1000
    ));

    let time_run = |exe: PathBuf, device: Option<VulkanDevice>| {
        let engine = fly_asr::whisper_cpp::WhisperCppEngine {
            exe,
            model: req.model_path.to_path_buf(),
            threads: req.threads,
            force_cpu: false,
            device,
            // a timing sample must never resume (or write) checkpoints
            resume: false,
        };
        let wav = sample.wav.clone();
        let opts = req.opts.clone();
        async move {
            let started = std::time::Instant::now();
            engine
                .transcribe(&wav, &opts)
                .await
                .map(|_| started.elapsed().as_secs_f64())
        }
    };

    let recordings = || fly_sidecar::step_aside().map(|f| f.times_raised());
    let recordings_before = recordings();
    let mut timed: Vec<(&GpuTier, f64)> = Vec::new();
    for tier in untested {
        match time_run(tier.exe.clone(), Some(tier.device.clone())).await {
            Ok(secs) => timed.push((tier, secs)),
            Err(e) => {
                // Counts like any failed run: no result, tried again next
                // time, paused if it keeps failing.
                notify(format!("{} failed the speed test", tier.device.name));
                let storage = state.storage.lock().unwrap();
                super::record_runtime_failure(&storage, &tier.key, &e.to_string(), false);
            }
        }
    }
    if timed.is_empty() {
        return tests;
    }
    let cpu_secs = match time_run(req.cpu_exe.to_path_buf(), None).await {
        Ok(secs) => secs,
        Err(e) => {
            // The validated CPU path failing here says nothing about the GPU:
            // keep no result and let the pipeline report it.
            tracing::warn!(error = %e, "CPU speed test failed — no result stored");
            return tests;
        }
    };
    for (tier, secs) in &mut timed {
        // A GPU's first run ever also compiles its shaders (tens of seconds,
        // once): ask again before calling it slower.
        if *secs >= cpu_secs {
            if let Ok(again) = time_run(tier.exe.clone(), Some(tier.device.clone())).await {
                *secs = secs.min(again);
            }
        }
    }
    // A recording ran during the test, if only for a while: the runs stepped
    // aside for it, so their times say nothing. The next transcription tests.
    if recording_active(state) || recordings() != recordings_before {
        return tests;
    }
    for (tier, gpu_secs) in &timed {
        let gpu_wins = *gpu_secs < cpu_secs;
        tracing::info!(gpu = %tier.key, gpu_secs, cpu_secs, gpu_wins, "GPU speed test");
        tests.insert(
            tier.key.clone(),
            SpeedTest {
                gpu_wins,
                gpu_secs: Some(*gpu_secs),
                cpu_secs: Some(cpu_secs),
            },
        );
    }
    super::write_json(&state.storage.lock().unwrap(), super::TESTS_KEY, &tests);
    let (gpu_secs, outcome) = match timed.iter().find(|(_, secs)| *secs < cpu_secs) {
        Some((tier, secs)) => (
            *secs,
            format!("transcribing on {} from now on", tier.device.name),
        ),
        None => (
            timed[0].1,
            "GPU is slower on this machine, staying on CPU".into(),
        ),
    };
    notify(format!(
        "GPU {gpu_secs:.0} s vs CPU {cpu_secs:.0} s — {outcome}"
    ));
    tests
}

struct BenchSample {
    wav: PathBuf,
    speech_ms: u64,
}

impl Drop for BenchSample {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.wav);
    }
}

/// Cut a speech-only 16 kHz sample from the recording: VAD the audio and
/// stitch detected speech up to the target. Ok(None) = too little speech.
fn build_bench_sample(src: &Path) -> Result<Option<BenchSample>, String> {
    use fly_audio::vad::{detect_speech_spans, stitch_spans, VadConfig};

    let (samples, rate) = fly_audio::mix::read_audio_mono(src).map_err(|e| e.to_string())?;
    let samples = fly_audio::mix::resample_linear(&samples, rate, 16_000);
    let spans = detect_speech_spans(&samples, 16_000, &VadConfig::default());

    let mut take = Vec::new();
    let mut speech_ms = 0u64;
    for span in spans {
        take.push(span);
        speech_ms += span.end_ms.saturating_sub(span.start_ms);
        if speech_ms >= BENCH_SPEECH_TARGET_MS {
            break;
        }
    }
    if speech_ms < BENCH_MIN_SPEECH_MS {
        return Ok(None);
    }
    let (chunk, _map) = stitch_spans(&samples, 16_000, &take).map_err(|e| e.to_string())?;
    // one benchmark at a time per app instance — pid is unique enough
    let wav =
        std::env::temp_dir().join(format!("flyonthewall-gpu-bench-{}.wav", std::process::id()));
    fly_audio::mix::write_wav_mono_16(&wav, &chunk, 16_000).map_err(|e| e.to_string())?;
    Ok(Some(BenchSample { wav, speech_ms }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for whisper-cli: a batch file doing `body`.
    fn fake_cli(dir: &Path, body: &str) -> PathBuf {
        let exe = dir.join("whisper-cli.bat");
        std::fs::write(&exe, format!("@echo off\r\n{body}\r\n")).unwrap();
        exe
    }

    #[tokio::test]
    async fn lists_what_the_build_prints_without_the_users_variable() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_cli(
            dir.path(),
            "echo ggml_vulkan: 0 = Fake GPU (seen:%GGML_VK_VISIBLE_DEVICES%) ^| uma: 0 ^| fp16: 1 1>&2\r\n\
             echo whisper_init_from_file: loading model from 'x' 1>&2\r\n\
             exit /b 3",
        );
        let found = list(&exe, LIST_TIMEOUT, &|| false).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Fake GPU");
    }

    #[tokio::test]
    async fn no_gpu_is_a_list_but_a_crash_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_cli(
            dir.path(),
            "echo whisper_init_from_file: loading model from 'x' 1>&2\r\nexit /b 3",
        );
        assert_eq!(list(&exe, LIST_TIMEOUT, &|| false).await, Ok(vec![]));
        let exe = fake_cli(dir.path(), "exit /b 1");
        assert!(list(&exe, LIST_TIMEOUT, &|| false).await.is_err());
        assert!(list(&dir.path().join("gone.exe"), LIST_TIMEOUT, &|| false)
            .await
            .is_err());
    }

    /// A hung driver or a recording ends the listing at once.
    #[tokio::test]
    async fn a_listing_never_outstays_its_welcome() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_cli(dir.path(), "ping -n 30 127.0.0.1 >nul");
        let started = std::time::Instant::now();
        let hung = list(&exe, Duration::from_millis(300), &|| false).await;
        assert_eq!(hung, Err("timed out".into()));
        let recording = list(&exe, LIST_TIMEOUT, &|| true).await;
        assert_eq!(recording, Err("a recording started".into()));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
