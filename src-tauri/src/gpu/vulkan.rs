//! The Windows side: listing GPUs, the speed test, and the plan for one run.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fly_asr::vulkan::{ListedDevice, VulkanDevice, GPU_GONE_MARKER, VISIBLE_DEVICES_VAR};
use fly_asr::whisper_cpp::WhisperCppEngine;
use fly_asr::{AsrError, CancelFn, RawTranscript, TranscribeOptions, TranscriptionEngine};

use super::rules::{self, Adapter};
use super::{Choice, GpuDevice, GpuOff, GpuTier, OffCause, SpeedTest, Tests};
use crate::models;
use crate::pipeline::until;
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

/// Without these the Vulkan build can't start, or silently has no GPUs.
const NEEDED_DLLS: [&str; 4] = [
    "ggml-vulkan.dll",
    "ggml-base.dll",
    "ggml.dll",
    "whisper.dll",
];

/// Why the GPUs couldn't be listed.
#[derive(Debug, PartialEq, Eq)]
enum Unlisted {
    /// The driver hangs, so a transcription on it would too.
    TimedOut,
    /// Cut short by a recording or a cancel: no failure.
    Interrupted,
    /// No GPU, although Windows knows a graphics card.
    Empty,
    Other(String),
}

impl std::fmt::Display for Unlisted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TimedOut => "timed out",
            Self::Interrupted => "interrupted",
            Self::Empty => "none listed, but Windows knows a graphics card",
            Self::Other(e) => e,
        })
    }
}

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
    look(state, &|| false).await.map_err(|e| e.to_string())
}

/// [`refresh_devices`], also ended by `cancel`.
async fn look(state: &AppState, cancel: CancelFn<'_>) -> Result<Vec<GpuDevice>, Unlisted> {
    let _one = LISTING.lock().await;
    let stop = || cancel() || recording_active(state);
    if stop() {
        return Err(Unlisted::Interrupted);
    }
    // "CPU only" is also the way out of a driver that crashes or hangs, so
    // it must not be loaded then.
    let cpu_only = super::choice(&state.storage.lock().unwrap()) == Choice::Cpu;
    let exe = models::artifact(super::VULKAN_TOOL_ID)
        .filter(|_| !cpu_only)
        .and_then(|a| models::installed_path(&state.data_dir, a));
    let adapters = tauri::async_runtime::spawn_blocking(adapters)
        .await
        .unwrap_or_default();
    let listed = match &exe {
        // Not downloaded yet (it comes with the first transcription) or not
        // wanted: the names Windows knows will do for the menu.
        None => Ok(None),
        Some(exe) => match list(exe, LIST_TIMEOUT, &stop).await {
            Ok(listed) if rules::list_is_broken(&listed, &adapters) => Err(Unlisted::Empty),
            listed => listed.map(Some),
        },
    };
    let failed = matches!(&listed, Err(e) if *e != Unlisted::Interrupted);
    LAST_FAILED.store(failed, Ordering::Relaxed);
    let listed =
        listed.inspect_err(|e| tracing::warn!(error = %e, "could not list the graphics cards"))?;
    let devices = rules::device_list(listed.as_deref(), &adapters);
    tracing::info!(?devices, "graphics cards");
    let storage = state.storage.lock().unwrap();
    super::write_json(&storage, super::DEVICES_KEY, &devices);
    if listed.is_some() {
        rules::adopt_old_result(&storage, &devices);
    }
    Ok(devices)
}

/// A file of the Vulkan build is gone, typically into an antivirus quarantine.
fn is_damaged(exe: &Path) -> bool {
    NEEDED_DLLS
        .iter()
        .any(|dll| !exe.with_file_name(dll).exists())
}

/// Download the Vulkan build again over a damaged one. The executable is what
/// marks it as installed, so without it the download starts over, now or at
/// the next transcription.
async fn reinstall(
    state: &AppState,
    on_model: models::ProgressSink<'_>,
    exe: &Path,
) -> Result<PathBuf, String> {
    tracing::warn!("the Vulkan whisper build is incomplete, downloading it again");
    std::fs::remove_file(exe).map_err(|e| e.to_string())?;
    models::ensure(on_model, &state.data_dir, super::VULKAN_TOOL_ID).await
}

/// Ask the Vulkan whisper-cli itself, so names and indices are exactly what a
/// run will see. It has no list option, but it lists the devices before it
/// reads the model, so a model it can't read makes it print the list and stop.
async fn list(
    exe: &Path,
    timeout: Duration,
    give_up: CancelFn<'_>,
) -> Result<Vec<ListedDevice>, Unlisted> {
    let unreadable = std::env::temp_dir().join(format!(
        "flyonthewall-gpu-list-{}-{}.bin",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    ));
    std::fs::write(&unreadable, [0u8; 64]).map_err(|e| Unlisted::Other(e.to_string()))?;
    let result = run_list(exe, &unreadable, timeout, give_up).await;
    let _ = std::fs::remove_file(&unreadable);
    result
}

async fn run_list(
    exe: &Path,
    unreadable: &Path,
    timeout: Duration,
    give_up: CancelFn<'_>,
) -> Result<Vec<ListedDevice>, Unlisted> {
    let sp = fly_sidecar::prepare(&[unreadable]).map_err(Unlisted::Other)?;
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
    // Whichever is first. Dropping the process future kills the process.
    let output = tokio::select! {
        out = cmd.output() => out.map_err(|e| Unlisted::Other(format!("couldn't start: {e}")))?,
        () = tokio::time::sleep(timeout) => return Err(Unlisted::TimedOut),
        () = until(give_up) => return Err(Unlisted::Interrupted),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    // It got as far as the model, so the list is complete, even an empty one.
    if !stderr.contains("loading model from") {
        return Err(Unlisted::Other(format!("no list ({})", output.status)));
    }
    Ok(fly_asr::vulkan::parse_devices(&stderr))
}

/// PCI vendor of Windows' own stand-ins for a graphics card (remote sessions,
/// virtual machines, no driver).
const MICROSOFT: u32 = 0x1414;

/// The graphics cards Windows knows, without its software ones.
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
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || desc.VendorId == MICROSOFT {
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
    /// The recording's tracks to cut the speed test's sample from, in order
    /// of preference.
    pub sample_srcs: &'a [PathBuf],
    pub cancel: CancelFn<'a>,
}

/// What [`plan`] decided.
#[derive(Default)]
pub struct Plan {
    /// The GPUs to try before the CPU, best first. Empty = CPU.
    pub tiers: Vec<GpuTier>,
    /// Key and error of each GPU that failed its speed test. Recorded with the
    /// run's own failures, when it is known what finished the recording.
    pub failed: Vec<(String, String)>,
    /// For [`GpuEngine::new`].
    pub failures: Failures,
}

/// Counts the GPU failures in a run.
pub type Failures = Arc<AtomicUsize>;

/// Whisper on one GPU of a [`Plan`]. A failure may have taken a card away and
/// moved the others, so after one the GPU is looked up again by its id.
pub struct GpuEngine {
    engine: WhisperCppEngine,
    id: String,
    failures: Failures,
    /// The GPU, and how many failures there were when it was listed.
    listed: Mutex<(VulkanDevice, usize)>,
}

impl GpuEngine {
    /// `engine` must have a device; `key` is its [`GpuTier::key`].
    pub fn new(
        engine: WhisperCppEngine,
        device: VulkanDevice,
        key: &str,
        failures: Failures,
    ) -> Self {
        Self {
            engine,
            id: key.rsplit_once('|').map_or(key, |(id, _)| id).to_string(),
            failures,
            listed: Mutex::new((device, 0)),
        }
    }

    async fn device(&self, cancel: CancelFn<'_>) -> Result<VulkanDevice, AsrError> {
        let failures = self.failures.load(Ordering::SeqCst);
        let (device, at) = self.listed.lock().unwrap().clone();
        if at == failures {
            return Ok(device);
        }
        let listed = {
            let _one = LISTING.lock().await;
            list(&self.engine.exe, LIST_TIMEOUT, cancel).await
        };
        let gone = |why: &str| AsrError::Engine(format!("{GPU_GONE_MARKER}: {} ({why})", self.id));
        let devices = match listed {
            Ok(listed) => rules::device_list(Some(&listed), &[]),
            Err(Unlisted::Interrupted) => return Err(AsrError::Cancelled),
            Err(e) => return Err(gone(&e.to_string())),
        };
        let found = devices
            .into_iter()
            .find(|d| d.id == self.id)
            .and_then(|d| {
                Some(VulkanDevice {
                    index: d.index?,
                    name: d.name,
                })
            })
            .ok_or_else(|| gone("not found"))?;
        *self.listed.lock().unwrap() = (found.clone(), failures);
        Ok(found)
    }
}

#[async_trait::async_trait]
impl TranscriptionEngine for GpuEngine {
    fn id(&self) -> &'static str {
        self.engine.id()
    }

    fn is_local(&self) -> bool {
        true
    }

    async fn transcribe(
        &self,
        wav_path: &Path,
        opts: &TranscribeOptions,
    ) -> fly_asr::Result<RawTranscript> {
        self.transcribe_with_progress(wav_path, opts, &|_| {}, &|| false)
            .await
    }

    async fn transcribe_with_progress(
        &self,
        wav_path: &Path,
        opts: &TranscribeOptions,
        on_progress: fly_asr::TranscribeProgressFn<'_>,
        cancel: CancelFn<'_>,
    ) -> fly_asr::Result<RawTranscript> {
        let engine = WhisperCppEngine {
            device: Some(self.device(cancel).await?),
            ..self.engine.clone()
        };
        let result = engine
            .transcribe_with_progress(wav_path, opts, on_progress, cancel)
            .await;
        if matches!(&result, Err(e) if !matches!(e, AsrError::Cancelled)) {
            self.failures.fetch_add(1, Ordering::SeqCst);
        }
        result
    }
}

/// The GPUs this transcription should try before the CPU. A needed speed test
/// runs here and narrates itself through `notify` (one-line details on
/// `pipeline:progress`). When something is wrong and no GPU is left, the reason
/// is kept for the user ([`super::off_notice`]).
pub async fn plan(
    state: &AppState,
    on_model: models::ProgressSink<'_>,
    notify: &(dyn Fn(String) + Send + Sync),
    req: PlanRequest<'_>,
) -> Plan {
    let choice = super::choice(&state.storage.lock().unwrap());
    if choice == Choice::Cpu {
        return Plan::default();
    }
    let off = |cause, device: Option<String>| {
        tracing::warn!(?cause, ?device, "no graphics card left, using the CPU");
        let off = GpuOff {
            cause,
            device,
            seen: false,
        };
        rules::set_off(&state.storage.lock().unwrap(), Some(off));
        Plan::default()
    };
    let no_download = |e: String| {
        // Likely offline, so it only counts for now: GPU on a later meeting.
        tracing::warn!(error = %e, "Vulkan whisper build unavailable — using CPU");
        off(OffCause::Download, None)
    };
    // No PATH fallback: a PATH `whisper-cli` is the CPU one.
    let mut exe = match models::ensure(on_model, &state.data_dir, super::VULKAN_TOOL_ID).await {
        Ok(exe) => exe,
        Err(e) => return no_download(e),
    };
    // Indices move, so list again for every run.
    let mut listing = look(state, req.cancel).await;
    if matches!(listing, Err(Unlisted::Empty | Unlisted::Other(_)))
        && is_damaged(&exe)
        && rules::claim_repair(&state.storage.lock().unwrap(), super::now())
    {
        exe = match reinstall(state, on_model, &exe).await {
            Ok(exe) => exe,
            Err(e) => return no_download(e),
        };
        listing = look(state, req.cancel).await;
    }
    let listing_failed = listing.is_err();
    let devices = match listing {
        Ok(devices) => devices,
        Err(Unlisted::Interrupted) => return Plan::default(),
        Err(_) if is_damaged(&exe) => return off(OffCause::Damaged, None),
        Err(Unlisted::TimedOut | Unlisted::Empty) => return off(OffCause::Listing, None),
        // The last list is worth a try: a run on the wrong device is caught.
        Err(Unlisted::Other(_)) => super::devices(&state.storage.lock().unwrap()),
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
    if listing_failed && tiers.is_empty() && found.paused.is_none() {
        return off(OffCause::Listing, None);
    }
    let mut plan = Plan::default();
    let mut unknown = false;
    let mut culprit = found.paused;
    if !found.skip_test {
        let Some(tests) = speed_tests(state, notify, &req, &tiers, &mut plan).await else {
            return Plan::default(); // interrupted
        };
        let failed = |t: &&GpuTier| plan.failed.iter().any(|(key, _)| *key == t.key);
        culprit = tiers
            .iter()
            .find(failed)
            .map(|t| t.device.name.clone())
            .or(culprit);
        unknown = tiers.iter().any(|t| !tests.contains_key(&t.key));
        tiers = rules::winners(tiers, |t| &t.key, &tests);
    }
    let order: Vec<&str> = tiers.iter().map(|t| t.device.name.as_str()).collect();
    tracing::info!(?choice, ?order, "graphics cards for this run");
    match culprit {
        Some(device) if tiers.is_empty() => {
            off(OffCause::Failed, Some(device));
        }
        // too little speech for a test: nothing new is known
        _ if tiers.is_empty() && unknown => {}
        _ => rules::set_off(&state.storage.lock().unwrap(), None),
    }
    plan.tiers = tiers;
    plan
}

/// The stored speed tests, after running the ones `tiers` still lack. GPUs
/// that fail go into `plan`. `None` = cut short by a cancel or a recording.
async fn speed_tests(
    state: &AppState,
    notify: &(dyn Fn(String) + Send + Sync),
    req: &PlanRequest<'_>,
    tiers: &[GpuTier],
    plan: &mut Plan,
) -> Option<Tests> {
    let mut tests = super::tests(&state.storage.lock().unwrap());
    let untested: Vec<&GpuTier> = tiers
        .iter()
        .filter(|t| !tests.contains_key(&t.key))
        .collect();
    if untested.is_empty() {
        return Some(tests);
    }
    let stop = || (req.cancel)() || recording_active(state);
    if stop() {
        return None;
    }
    let sample = match build_bench_sample(req.sample_srcs) {
        Ok(Some(s)) => s,
        Ok(None) => {
            tracing::info!("not enough speech for a GPU speed test — CPU this time");
            return Some(tests);
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not build the GPU speed test's sample");
            return Some(tests);
        }
    };
    notify(format!(
        "one-time GPU speed test on this machine ({} s of speech)…",
        sample.speech_ms / 1000
    ));

    let engine = |exe: &Path| WhisperCppEngine {
        exe: exe.to_path_buf(),
        model: req.model_path.to_path_buf(),
        threads: req.threads,
        force_cpu: false,
        device: None,
        // a timing sample must never resume (or write) checkpoints
        resume: false,
    };
    // Seconds taken. Giving up on a run stops its process.
    let time_run = async |engine: &dyn TranscriptionEngine| {
        let started = std::time::Instant::now();
        tokio::select! {
            result = engine.transcribe_with_progress(&sample.wav, req.opts, &|_| {}, &stop) => {
                result.map(|_| started.elapsed().as_secs_f64())
            }
            () = until(&stop) => Err(AsrError::Cancelled),
        }
    };

    let recordings = || fly_sidecar::step_aside().map(|f| f.times_raised());
    let recordings_before = recordings();
    let several = untested.len() > 1;
    let mut timed: Vec<(&GpuTier, GpuEngine, f64)> = Vec::new();
    for tier in untested {
        let (device, failures) = (tier.device.clone(), plan.failures.clone());
        let gpu = GpuEngine::new(engine(&tier.exe), device, &tier.key, failures);
        match time_run(&gpu).await {
            Ok(secs) => timed.push((tier, gpu, secs)),
            Err(AsrError::Cancelled) => return None,
            Err(e) => {
                // Counts like any failed run: no result, tried again next
                // time, paused if it keeps failing.
                let error = e.to_string();
                tracing::warn!(gpu = %tier.key, error, "GPU speed test failed");
                if super::blames_gpu(&error) {
                    notify(format!("{} failed the speed test", tier.device.name));
                    plan.failed.push((tier.key.clone(), error));
                }
            }
        }
    }
    if timed.is_empty() {
        return Some(tests);
    }
    let cpu_secs = match time_run(&engine(req.cpu_exe)).await {
        Ok(secs) => secs,
        Err(AsrError::Cancelled) => return None,
        Err(e) => {
            // The validated CPU path failing here says nothing about the GPU:
            // keep no result and let the pipeline report it.
            tracing::warn!(error = %e, "CPU speed test failed — no result stored");
            return Some(tests);
        }
    };
    for (_, gpu, secs) in &mut timed {
        // A GPU's first run ever also compiles its shaders (tens of seconds,
        // once): ask again before calling it slower than the CPU or another.
        if several || *secs >= cpu_secs {
            match time_run(gpu).await {
                Ok(again) => *secs = secs.min(again),
                Err(AsrError::Cancelled) => return None,
                Err(_) => {}
            }
        }
    }
    // A recording ran during the test, if only for a while: the runs stepped
    // aside for it, so their times say nothing. The next transcription tests.
    if recordings() != recordings_before {
        return None;
    }
    timed.sort_by(|a, b| a.2.total_cmp(&b.2));
    for (tier, _, gpu_secs) in &timed {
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
    let (fastest, _, gpu_secs) = &timed[0];
    let outcome = if *gpu_secs < cpu_secs {
        format!("transcribing on {} from now on", fastest.device.name)
    } else {
        "GPU is slower on this machine, staying on CPU".into()
    };
    notify(format!(
        "GPU {gpu_secs:.0} s vs CPU {cpu_secs:.0} s — {outcome}"
    ));
    Some(tests)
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
fn build_bench_sample(srcs: &[PathBuf]) -> Result<Option<BenchSample>, String> {
    use fly_audio::vad::stitch_spans;

    let mut best: Option<Speech> = None;
    let mut unreadable = None;
    for src in srcs {
        match speech_in(src) {
            Ok(found) => {
                if best.as_ref().is_none_or(|b| found.ms > b.ms) {
                    best = Some(found);
                }
            }
            Err(e) => unreadable = Some(e),
        }
        if best
            .as_ref()
            .is_some_and(|b| b.ms >= BENCH_SPEECH_TARGET_MS)
        {
            break;
        }
    }
    let Some(Speech { samples, spans, ms }) = best.filter(|b| b.ms >= BENCH_MIN_SPEECH_MS) else {
        return unreadable.map_or(Ok(None), Err);
    };
    let (chunk, _map) = stitch_spans(&samples, 16_000, &spans).map_err(|e| e.to_string())?;
    // one benchmark at a time per app instance — pid is unique enough
    let wav =
        std::env::temp_dir().join(format!("flyonthewall-gpu-bench-{}.wav", std::process::id()));
    fly_audio::mix::write_wav_mono_16(&wav, &chunk, 16_000).map_err(|e| e.to_string())?;
    Ok(Some(BenchSample { wav, speech_ms: ms }))
}

/// A track at 16 kHz, and its first speech up to [`BENCH_SPEECH_TARGET_MS`].
struct Speech {
    samples: Vec<f32>,
    spans: Vec<fly_audio::vad::SpeechSpan>,
    ms: u64,
}

fn speech_in(src: &Path) -> Result<Speech, String> {
    use fly_audio::vad::{detect_speech_spans, VadConfig};

    let (samples, rate) = fly_audio::mix::read_audio_mono(src).map_err(|e| e.to_string())?;
    let samples = fly_audio::mix::resample_linear(&samples, rate, 16_000);
    let mut spans = Vec::new();
    let mut ms = 0u64;
    for span in detect_speech_spans(&samples, 16_000, &VadConfig::default()) {
        ms += span.end_ms.saturating_sub(span.start_ms);
        spans.push(span);
        if ms >= BENCH_SPEECH_TARGET_MS {
            break;
        }
    }
    Ok(Speech { samples, spans, ms })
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

    /// `secs` of near silence, with one-second bursts of tone in between.
    fn track(dir: &Path, name: &str, secs: usize, talks: bool) -> PathBuf {
        let samples: Vec<f32> = (0..secs * 16_000)
            .map(|i| {
                let loud = talks && (i / 16_000) % 2 == 1;
                let level = if loud { 0.3 } else { 0.0002 };
                level * (i as f32 * 0.17).sin()
            })
            .collect();
        let path = dir.join(name);
        fly_audio::mix::write_wav_mono_16(&path, &samples, 16_000).unwrap();
        path
    }

    #[test]
    fn a_meeting_the_user_only_listened_to_still_has_a_speed_test_sample() {
        let dir = tempfile::tempdir().unwrap();
        let mic = track(dir.path(), "mic.wav", 40, false);
        let system = track(dir.path(), "system.wav", 40, true);
        let missing = dir.path().join("missing.wav");

        let sample = build_bench_sample(&[mic.clone(), system.clone()]).unwrap();
        assert!(sample.unwrap().speech_ms >= BENCH_MIN_SPEECH_MS);
        // one bad track doesn't cost the other's sample
        let sample = build_bench_sample(&[missing.clone(), system]).unwrap();
        assert!(sample.is_some());

        assert!(build_bench_sample(std::slice::from_ref(&mic))
            .unwrap()
            .is_none());
        assert!(build_bench_sample(&[missing, mic]).is_err());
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
        assert_eq!(hung, Err(Unlisted::TimedOut));
        let recording = list(&exe, LIST_TIMEOUT, &|| true).await;
        assert_eq!(recording, Err(Unlisted::Interrupted));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    const LISTS_TWO: &str = "echo ggml_vulkan: 0 = Other (D) ^| uma: 1 1>&2\r\n\
         echo ggml_vulkan: 1 = Card (D) ^| uma: 0 1>&2\r\n\
         echo whisper_init_from_file: loading model from 'x' 1>&2\r\n\
         exit /b 3";

    fn card(index: u32) -> VulkanDevice {
        VulkanDevice {
            index,
            name: "Card".into(),
        }
    }

    fn gpu_engine(exe: PathBuf, id: &str, failures: &Failures) -> GpuEngine {
        let engine = WhisperCppEngine {
            exe,
            model: "model".into(),
            threads: 1,
            force_cpu: false,
            device: None,
            resume: false,
        };
        GpuEngine::new(engine, card(0), &format!("{id}|m"), failures.clone())
    }

    #[tokio::test]
    async fn after_a_failure_a_gpu_is_found_again_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_cli(dir.path(), LISTS_TWO);
        let failures = Failures::default();
        let here = gpu_engine(exe.clone(), "Card", &failures);
        let gone = gpu_engine(exe, "Gone", &failures);
        let go_on = || false;
        assert_eq!(here.device(&go_on).await.unwrap(), card(0), "just listed");
        failures.fetch_add(1, Ordering::SeqCst);
        assert_eq!(here.device(&go_on).await.unwrap(), card(1));
        let error = gone.device(&go_on).await.unwrap_err().to_string();
        assert!(!super::super::blames_gpu(&error), "{error}");
        let stopped = gone.device(&|| true).await;
        assert!(matches!(stopped, Err(AsrError::Cancelled)));
    }

    #[test]
    fn a_missing_dll_is_damage() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("whisper-cli.exe");
        for dll in NEEDED_DLLS {
            assert!(is_damaged(&exe));
            std::fs::write(dir.path().join(dll), b"x").unwrap();
        }
        assert!(!is_damaged(&exe));
    }

    fn state(dir: &Path) -> AppState {
        let secrets = Arc::new(fly_secrets::MemorySecretStore::default());
        AppState::init_with(dir.to_path_buf(), secrets).unwrap()
    }

    /// A file Windows can't start stands in for the build: an error shows that
    /// it was tried.
    #[tokio::test]
    async fn cpu_only_never_starts_the_vulkan_build() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let probe = models::artifact(super::super::VULKAN_TOOL_ID).unwrap();
        let exe = dir.path().join(probe.probe_rel);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"not a program").unwrap();
        assert!(refresh_devices(&state).await.is_err(), "Automatic tries it");
        super::super::set_choice(&state.storage.lock().unwrap(), &Choice::Cpu).unwrap();
        let devices = refresh_devices(&state).await.unwrap();
        assert!(devices.iter().all(|d| d.index.is_none()));
    }
}
