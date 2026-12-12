//! Which graphics card transcribes.
//!
//! **Windows.** The CPU whisper build stays the fallback; post-meeting ASR
//! moves to the pinned Vulkan build on a GPU chosen here. The setting
//! ([`DEVICE_KEY`]) is Automatic, one GPU by name, or the CPU. Automatic tries
//! dedicated GPUs, then built-in ones, then the CPU, and uses a GPU only once a
//! one-time speed test on this computer measured it faster than the CPU on
//! real speech. A named GPU is used without that test. A GPU that fails hands
//! the rest of the run to the next in line; only repeated failures pause it
//! ([`PIN_AFTER`], [`PIN_FOR`]).
//!
//! GPUs are identified by driver name, never by index: indices move with
//! drivers and docks (see `fly_asr::vulkan`).
//!
//! **macOS / Linux** need none of this: standard whisper.cpp builds default to
//! Metal (or whatever they were built with), so the setting only gates `-ng`,
//! and a Metal failure pins its model to the CPU ([`stored`]) until the
//! setting goes off and on.

use std::collections::BTreeMap;

use fly_asr::vulkan::GpuFault;
use fly_storage::Storage;
use serde::{Deserialize, Serialize};

#[cfg(any(windows, test))]
mod rules;
#[cfg(windows)]
mod vulkan;
#[cfg(windows)]
pub use vulkan::{plan, refresh_devices, refresh_in_background, GpuEngine, Plan, PlanRequest};

/// Setting: `"auto"` (default), `"cpu"`, or a [`GpuDevice::id`].
pub const DEVICE_KEY: &str = "asr.gpu_device";
/// Setting from before [`DEVICE_KEY`]; `"false"` = CPU only. Still written so
/// an older version keeps honouring a CPU choice, and it wins when the two
/// disagree (that older version changed it).
pub const USE_GPU_KEY: &str = "asr.use_gpu";
/// Setting: the last list of GPUs, JSON `Vec<GpuDevice>`.
pub const DEVICES_KEY: &str = "asr.gpu_devices";
/// Setting: speed tests, JSON map of [`key`] to [`SpeedTest`].
pub const TESTS_KEY: &str = "asr.gpu_tests";
/// Setting: failures, JSON map of [`key`] to [`Failure`].
pub const FAILURES_KEY: &str = "asr.gpu_failures";
/// Setting: JSON-serialized [`GpuBench`]. The macOS pin; on Windows only the
/// result of an older version, which didn't say which GPU it measured.
pub const BENCH_KEY: &str = "asr.gpu_bench";
/// Setting: JSON [`GpuOff`] while no GPU is left because something is wrong.
pub const OFF_KEY: &str = "asr.gpu_off";
/// Setting: when the Vulkan build was last downloaded again because a file of
/// it was missing, Unix milliseconds.
pub const REPAIRED_KEY: &str = "asr.gpu_repaired";
/// [`Failure::finished_on`] when it was no GPU.
pub const CPU: &str = "cpu";
pub const CLOUD: &str = "cloud";
/// Registry id of the pinned Vulkan whisper build (models.rs, Windows only).
pub const VULKAN_TOOL_ID: &str = "whisper-bin-vulkan";

/// Runs in a row a GPU may fail with one model before it is paused.
pub const PIN_AFTER: u32 = 2;
/// How long a paused GPU stays paused, at most.
pub const PIN_FOR: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A saved choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Auto,
    Cpu,
    Named(String),
}

impl Choice {
    pub fn parse(value: &str) -> Self {
        match value.trim() {
            "" | "auto" => Self::Auto,
            "cpu" => Self::Cpu,
            id => Self::Named(id.to_string()),
        }
    }

    pub fn as_setting(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Named(id) => id,
        }
    }
}

/// A GPU a run may use: the Vulkan build, the device it must decode on, and
/// the [`key`] its failures and successes are recorded under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuTier {
    pub exe: std::path::PathBuf,
    pub device: fly_asr::vulkan::VulkanDevice,
    pub key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuKind {
    Dedicated,
    BuiltIn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDevice {
    /// The driver name; `#2`, `#3`… for further cards of the same name.
    pub id: String,
    pub name: String,
    pub kind: GpuKind,
    pub memory_mb: Option<u64>,
    /// Its index when it was listed. `None` while the Vulkan build isn't
    /// installed yet (the name comes from Windows then).
    pub index: Option<u32>,
}

/// One GPU timed against the CPU on the same speech.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedTest {
    pub gpu_wins: bool,
    pub gpu_secs: Option<f64>,
    pub cpu_secs: Option<f64>,
}

/// What a GPU's latest failures with one model add up to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: GpuFault,
    /// Runs in a row that failed (running out of memory doesn't count).
    pub in_a_row: u32,
    /// Unix milliseconds.
    pub at: i64,
    pub pinned_at: Option<i64>,
    /// The pause ends when either of these changes.
    pub app_version: String,
    pub devices: Vec<String>,
    /// What finished the recording: a GPU's id, [`CPU`] or [`CLOUD`].
    pub finished_on: String,
    pub error: String,
}

impl Failure {
    fn pinned(&self, now: i64, devices: &[String]) -> bool {
        self.pinned_at.is_some_and(|at| {
            within_pause(at, now) && self.app_version == APP_VERSION && self.devices == devices
        })
    }
}

fn within_pause(at: i64, now: i64) -> bool {
    (0..PIN_FOR.as_millis() as i64).contains(&(now - at))
}

/// Why no GPU is left although the choice isn't the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffCause {
    /// The Vulkan build couldn't be downloaded.
    Download,
    /// Part of the Vulkan build is missing, even after a repair.
    Damaged,
    /// The GPUs couldn't be listed.
    Listing,
    /// The GPU failed, or is paused for failing.
    Failed,
}

/// [`OFF_KEY`]: told to the user once per reason, see [`off_notice`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuOff {
    pub cause: OffCause,
    /// The GPU's name, when it's about one.
    pub device: Option<String>,
    /// The user dismissed the notice.
    #[serde(default)]
    pub seen: bool,
}

#[cfg(any(windows, test))]
impl GpuOff {
    fn same_as(&self, other: &Self) -> bool {
        (self.cause, &self.device) == (other.cause, &other.device)
    }
}

/// Persisted GPU-vs-CPU verdict of one model ([`BENCH_KEY`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuBench {
    /// "gpu" or "cpu" — which engine post-meeting transcription uses.
    pub verdict: String,
    /// "benchmark" | "gpu-error: …" | "runtime-failure: …"
    pub reason: String,
    pub gpu_secs: Option<f64>,
    pub cpu_secs: Option<f64>,
    /// Model the measurement ran with.
    pub model_id: String,
}

fn get(storage: &Storage, key: &str) -> Option<String> {
    storage
        .get_setting(key)
        .ok()
        .flatten()
        .filter(|v| !v.is_empty())
}

/// Whether the next local transcription should run on a graphics card, as far
/// as is known. For wording only ("this is slow").
pub fn expected(storage: &Storage) -> bool {
    if !enabled(storage) {
        return false;
    }
    if cfg!(windows) {
        let hw = hardware(storage);
        let left_out = |d: &GpuDevice| {
            let mut tests = hw.tests.iter().filter(|t| t.device_id == d.id).peekable();
            hw.paused.iter().any(|p| p.device_id == d.id)
                || (tests.peek().is_some() && tests.all(|t| !t.gpu_wins))
        };
        // not listed yet: no reason to warn
        return hw.off.is_none()
            && (hw.detection != "ready" || hw.devices.iter().any(|d| !left_out(d)));
    }
    #[cfg(target_os = "macos")]
    let usable = is_apple_silicon();
    #[cfg(not(target_os = "macos"))]
    let usable = false;
    usable && !stored(storage).is_some_and(|b| b.verdict == "cpu")
}

fn set(storage: &Storage, key: &str, value: &str) -> Result<(), String> {
    storage.set_setting(key, value).map_err(|e| e.to_string())
}

fn read_json<T: serde::de::DeserializeOwned + Default>(storage: &Storage, key: &str) -> T {
    get(storage, key)
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

fn write_json(storage: &Storage, key: &str, value: &impl Serialize) {
    let result = serde_json::to_string(value)
        .map_err(|e| e.to_string())
        .and_then(|json| set(storage, key, &json));
    if let Err(e) = result {
        tracing::warn!(key, error = %e, "could not persist GPU state");
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn choice(storage: &Storage) -> Choice {
    if get(storage, USE_GPU_KEY).as_deref() == Some("false") {
        return Choice::Cpu;
    }
    match Choice::parse(&get(storage, DEVICE_KEY).unwrap_or_default()) {
        Choice::Cpu => Choice::Auto,
        chosen => chosen,
    }
}

/// Save the choice. Changing it is also a fresh start: failures are forgotten.
pub fn set_choice(storage: &Storage, new: &Choice) -> Result<(), String> {
    if *new != choice(storage) {
        for key in [FAILURES_KEY, OFF_KEY, REPAIRED_KEY] {
            set(storage, key, "")?;
        }
        if !cfg!(windows) {
            set(storage, BENCH_KEY, "")?;
        }
    }
    set(storage, DEVICE_KEY, new.as_setting())?;
    let use_gpu = if *new == Choice::Cpu { "false" } else { "true" };
    set(storage, USE_GPU_KEY, use_gpu)
}

pub fn enabled(storage: &Storage) -> bool {
    choice(storage) != Choice::Cpu
}

/// "Test again": forget speed tests and failures.
pub fn retest(storage: &Storage) -> Result<(), String> {
    for key in [TESTS_KEY, FAILURES_KEY, BENCH_KEY, OFF_KEY, REPAIRED_KEY] {
        set(storage, key, "")?;
    }
    Ok(())
}

pub fn stored(storage: &Storage) -> Option<GpuBench> {
    get(storage, BENCH_KEY).and_then(|json| serde_json::from_str(&json).ok())
}

/// The GPUs found last time, in the order Automatic tries them.
pub fn devices(storage: &Storage) -> Vec<GpuDevice> {
    read_json(storage, DEVICES_KEY)
}

/// What speed tests and failures are kept under. Contains `|`, which a bare
/// model id (the macOS pin) never does.
pub fn key(device_id: &str, model_id: &str) -> String {
    format!("{device_id}|{model_id}")
}

/// [`TESTS_KEY`].
#[cfg(any(windows, test))]
type Tests = BTreeMap<String, SpeedTest>;

#[cfg(any(windows, test))]
fn tests(storage: &Storage) -> Tests {
    read_json(storage, TESTS_KEY)
}

fn failures(storage: &Storage) -> BTreeMap<String, Failure> {
    read_json(storage, FAILURES_KEY)
}

fn ids(devices: &[GpuDevice]) -> Vec<String> {
    let mut ids: Vec<String> = devices.iter().map(|d| d.id.clone()).collect();
    ids.sort();
    ids
}

fn off_reason(storage: &Storage) -> Option<GpuOff> {
    get(storage, OFF_KEY).and_then(|json| serde_json::from_str(&json).ok())
}

/// Why transcription is on the CPU, until the user dismissed it.
pub fn off_notice(storage: &Storage) -> Option<GpuOff> {
    off_reason(storage).filter(|off| !off.seen)
}

pub fn dismiss_off_notice(storage: &Storage) -> Result<(), String> {
    if let Some(off) = off_notice(storage) {
        write_json(storage, OFF_KEY, &GpuOff { seen: true, ..off });
    }
    Ok(())
}

/// A GPU tier failed mid-run. `failed` is its [`key`] on Windows, its model id
/// on macOS, where the first failure pins the model to the CPU. `finished_on`:
/// see [`Failure::finished_on`].
pub fn record_runtime_failure(storage: &Storage, failed: &str, error: &str, finished_on: &str) {
    if failed.contains('|') {
        record_failure(storage, failed, error, finished_on, now());
        return;
    }
    write_json(
        storage,
        BENCH_KEY,
        &GpuBench {
            verdict: "cpu".into(),
            reason: format!("runtime-failure: {error}")
                .chars()
                .take(300)
                .collect(),
            gpu_secs: None,
            cpu_secs: None,
            model_id: failed.into(),
        },
    );
}

fn record_failure(storage: &Storage, failed: &str, error: &str, finished_on: &str, now: i64) {
    let kind = fly_asr::vulkan::classify(error);
    let devices = ids(&devices(storage));
    let mut all = failures(storage);
    let before = all
        .get(failed)
        // a pause that has ended starts the count again
        .filter(|f| f.pinned_at.is_none() || f.pinned(now, &devices));
    let mut in_a_row = before.map_or(0, |f| f.in_a_row);
    let mut pinned_at = before.and_then(|f| f.pinned_at);
    // Running out of memory says something about the moment, not the card.
    if kind != GpuFault::Oom {
        in_a_row += 1;
        if in_a_row >= PIN_AFTER {
            pinned_at = pinned_at.or(Some(now));
        }
    }
    tracing::warn!(gpu = failed, ?kind, in_a_row, error, "GPU run failed");
    all.insert(
        failed.to_string(),
        Failure {
            kind,
            in_a_row,
            at: now,
            pinned_at,
            app_version: APP_VERSION.into(),
            devices,
            finished_on: finished_on.into(),
            error: error.chars().take(300).collect(),
        },
    );
    write_json(storage, FAILURES_KEY, &all);
}

/// Whether a failed run says anything about its GPU: not when whisper can't
/// read a path, or when the GPU couldn't even be found after another failed.
pub fn blames_gpu(error: &str) -> bool {
    ![
        fly_sidecar::NON_ASCII_PATH_MARKER,
        fly_asr::vulkan::GPU_GONE_MARKER,
    ]
    .iter()
    .any(|marker| error.contains(marker))
}

/// A GPU tier finished a run: its earlier failures are over.
pub fn record_success(storage: &Storage, key: &str) {
    let mut all = failures(storage);
    if all.remove(key).is_some() {
        write_json(storage, FAILURES_KEY, &all);
    }
}

/// Everything the hardware row in Settings shows.
#[derive(Debug, Serialize)]
pub struct Hardware {
    /// `"auto"`, `"cpu"` or a device id. One that isn't in `devices` any more
    /// means Automatic applies.
    pub choice: String,
    /// Whether this computer's GPUs are listed and timed (Windows). Elsewhere
    /// the choice is only Automatic or CPU.
    pub lists_devices: bool,
    /// `"pending"` until there is a first list, then `"ready"`; `"failed"`
    /// when there is none to show.
    pub detection: &'static str,
    /// In the order Automatic tries them.
    pub devices: Vec<GpuDevice>,
    pub tests: Vec<TestRow>,
    /// GPUs paused for a model after repeated failures.
    pub paused: Vec<PausedRow>,
    /// The latest failure not followed by a success.
    pub fault: Option<FaultRow>,
    /// Why no GPU is left, if something is wrong.
    pub off: Option<GpuOff>,
}

#[derive(Debug, Serialize)]
pub struct TestRow {
    pub device_id: String,
    pub model_id: String,
    pub gpu_wins: bool,
    pub gpu_secs: Option<f64>,
    pub cpu_secs: Option<f64>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PausedRow {
    pub device_id: String,
    pub model_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FaultRow {
    pub device_id: String,
    pub device_name: String,
    pub model_id: String,
    pub kind: GpuFault,
    /// See [`Failure::finished_on`].
    pub finished_on: String,
    pub paused: bool,
}

pub fn hardware(storage: &Storage) -> Hardware {
    #[cfg(windows)]
    {
        listed_hardware(storage, vulkan::last_listing_failed())
    }
    #[cfg(not(windows))]
    {
        Hardware {
            choice: choice(storage).as_setting().to_string(),
            lists_devices: false,
            detection: "ready",
            devices: Vec::new(),
            tests: Vec::new(),
            paused: Vec::new(),
            // the macOS pin is the failure it records
            fault: stored(storage)
                .filter(|b| b.verdict == "cpu")
                .map(|b| FaultRow {
                    device_id: String::new(),
                    device_name: "The graphics card".into(),
                    model_id: b.model_id,
                    kind: GpuFault::Other,
                    finished_on: CPU.into(),
                    paused: true,
                }),
            off: None,
        }
    }
}

#[cfg(any(windows, test))]
fn listed_hardware(storage: &Storage, listing_failed: bool) -> Hardware {
    let split = |key: &str| {
        key.rsplit_once('|')
            .map(|(device, model)| (device.to_string(), model.to_string()))
    };
    let choice = choice(storage);
    let listed = get(storage, DEVICES_KEY).is_some();
    let devices = devices(storage);
    let ids = ids(&devices);
    let failures = failures(storage);
    let paused = |f: &Failure| f.pinned(now(), &ids);
    Hardware {
        choice: choice.as_setting().to_string(),
        lists_devices: true,
        detection: match (listed, listing_failed) {
            (true, _) => "ready",
            (false, true) => "failed",
            (false, false) => "pending",
        },
        tests: tests(storage)
            .into_iter()
            .filter_map(|(key, t)| {
                let (device_id, model_id) = split(&key)?;
                Some(TestRow {
                    device_id,
                    model_id,
                    gpu_wins: t.gpu_wins,
                    gpu_secs: t.gpu_secs,
                    cpu_secs: t.cpu_secs,
                })
            })
            .collect(),
        paused: failures
            .iter()
            .filter(|(_, f)| paused(f))
            .filter_map(|(key, _)| {
                let (device_id, model_id) = split(key)?;
                Some(PausedRow {
                    device_id,
                    model_id,
                })
            })
            .collect(),
        fault: failures
            .iter()
            .max_by_key(|(_, f)| f.at)
            .and_then(|(key, f)| {
                let (device_id, model_id) = split(key)?;
                Some(FaultRow {
                    device_name: devices
                        .iter()
                        .find(|d| d.id == device_id)
                        .map_or(&device_id, |d| &d.name)
                        .clone(),
                    device_id,
                    model_id,
                    kind: f.kind,
                    finished_on: f.finished_on.clone(),
                    paused: paused(f),
                })
            }),
        devices,
        off: off_reason(storage),
    }
}

/// Whether this Mac's hardware is Apple Silicon, asked of the kernel at
/// runtime (`hw.optional.arm64`), not the compiler: the shipped binary is
/// universal, so `cfg!(target_arch)` reports whichever slice happens to be
/// executing (an x86_64 slice under Rosetta still runs on an arm64 machine,
/// and vice versa never holds a GPU truth). Intel-era Macs don't have the
/// key at all — sysctl fails there, and any failure is treated as Intel
/// because CPU is the engine that works everywhere (the Intel smoke test
/// showed Metal on AMD GPUs silently corrupting output, not crashing).
#[cfg(target_os = "macos")]
pub fn is_apple_silicon() -> bool {
    static IS_ARM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_ARM.get_or_init(|| {
        extern "C" {
            fn sysctlbyname(
                name: *const std::os::raw::c_char,
                oldp: *mut std::os::raw::c_void,
                oldlenp: *mut usize,
                newp: *mut std::os::raw::c_void,
                newlen: usize,
            ) -> std::os::raw::c_int;
        }
        let mut val: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        let rc = unsafe {
            sysctlbyname(
                c"hw.optional.arm64".as_ptr(),
                &mut val as *mut i32 as *mut _,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        let arm = rc == 0 && val == 1;
        tracing::info!(apple_silicon = arm, "runtime CPU architecture detected");
        arm
    })
}
