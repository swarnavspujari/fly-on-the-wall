//! Choosing a GPU for the Vulkan whisper-cli, and telling whether it was
//! really used.
//!
//! whisper-cli takes a device *index* (`-dev N`). Two traps make that unsafe
//! on its own: the index changes with drivers, docks and the
//! `GGML_VK_VISIBLE_DEVICES` variable, and an index that doesn't exist is not
//! an error: the run silently uses the CPU and exits 0. So a device is an
//! index plus the name it had when listed, and every run's output is checked
//! against both.

use std::time::Duration;

/// Limits the GPUs ggml shows, and renumbers them. Always removed from the
/// child's environment: the choice is made here, from the full list.
pub const VISIBLE_DEVICES_VAR: &str = "GGML_VK_VISIBLE_DEVICES";

/// Start of the error for a GPU run that didn't run on the chosen GPU.
pub const GPU_NOT_USED_MARKER: &str = "whisper did not use the chosen graphics card";

/// Start of the error when the chosen GPU couldn't be found again after
/// another one failed. Says nothing about the GPU itself.
pub const GPU_GONE_MARKER: &str = "the graphics card isn't listed any more";

/// What one GPU run may take beyond the audio: loading the model, and the
/// first time on a computer compiling the shaders (about 20 s was measured).
const RUN_STARTUP: Duration = Duration::from_secs(120);
/// ...and per second of audio. Built-in graphics need well under one.
const RUN_PER_AUDIO: u32 = 5;

/// When a GPU run over `audio` has hung rather than being slow.
pub fn run_limit(audio: Duration) -> Duration {
    RUN_STARTUP + audio * RUN_PER_AUDIO
}

/// The GPU a [`crate::whisper_cpp::WhisperCppEngine`] must decode on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VulkanDevice {
    pub index: u32,
    /// Driver name, as listed.
    pub name: String,
}

/// One line of ggml's device list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedDevice {
    pub index: u32,
    pub name: String,
    /// Shares the computer's memory (`uma: 1`): built into the processor.
    pub integrated: bool,
}

/// The devices ggml lists on stderr when the Vulkan backend loads:
///
/// ```text
/// ggml_vulkan: 1 = NVIDIA GeForce RTX 3050 Laptop GPU (NVIDIA) | uma: 0 | fp16: 1 | …
/// ```
pub fn parse_devices(stderr: &str) -> Vec<ListedDevice> {
    stderr.lines().filter_map(parse_device_line).collect()
}

fn parse_device_line(line: &str) -> Option<ListedDevice> {
    let rest = line.trim().strip_prefix("ggml_vulkan: ")?;
    let (index, rest) = rest.split_once(" = ")?;
    let mut fields = rest.split(" | ");
    let title = fields.next()?;
    let uma = fields.find_map(|f| f.trim().strip_prefix("uma: "))?;
    // "<device name> (<driver name>)"; the device name has brackets too
    let name = title
        .rsplit_once(" (")
        .map_or(title, |(name, _)| name)
        .trim();
    if name.is_empty() {
        return None;
    }
    Some(ListedDevice {
        index: index.parse().ok()?,
        name: name.to_string(),
        integrated: uma.trim() != "0",
    })
}

/// Point a run at `device` and nothing else: `args` are the arguments `cmd`
/// is going to get.
pub fn select(
    cmd: &mut tokio::process::Command,
    args: &mut Vec<std::ffi::OsString>,
    device: &VulkanDevice,
) {
    cmd.env_remove(VISIBLE_DEVICES_VAR);
    args.extend(["-dev".into(), device.index.to_string().into()]);
}

/// `Err` when a finished run didn't decode on `device`: whisper fell back to
/// the CPU, or the index now belongs to another GPU.
pub fn check_used(stderr: &str, device: &VulkanDevice) -> Result<(), String> {
    let backend = format!("using Vulkan{} backend", device.index);
    if !stderr.lines().any(|l| l.trim().ends_with(&backend)) {
        return Err(format!(
            "{GPU_NOT_USED_MARKER} ({}): it ran on the CPU",
            device.name
        ));
    }
    match parse_devices(stderr)
        .into_iter()
        .find(|d| d.index == device.index)
    {
        Some(d) if d.name == device.name => Ok(()),
        Some(d) => Err(format!(
            "{GPU_NOT_USED_MARKER} ({}): it ran on {}",
            device.name, d.name
        )),
        None => Err(format!(
            "{GPU_NOT_USED_MARKER} ({}): it wasn't listed",
            device.name
        )),
    }
}

/// Why a GPU run failed, as far as its output says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuFault {
    /// The driver refused memory.
    Oom,
    /// The driver reset or the card went away.
    DeviceLost,
    /// The chosen GPU never started: whisper used something else.
    Init,
    Other,
}

const OOM_SIGNS: [&str; 4] = [
    "ErrorOutOfDeviceMemory",
    "ErrorOutOfHostMemory",
    "Device memory allocation of size",
    "failed to allocate Vulkan",
];
const LOST_SIGNS: [&str; 2] = ["ErrorDeviceLost", "DeviceLostError"];

/// Classify a failed run's error text (see [`telling_lines`]).
pub fn classify(error: &str) -> GpuFault {
    let has = |signs: &[&str]| signs.iter().any(|s| error.contains(s));
    if has(&OOM_SIGNS) {
        GpuFault::Oom
    } else if has(&LOST_SIGNS) {
        GpuFault::DeviceLost
    } else if error.contains(GPU_NOT_USED_MARKER) {
        GpuFault::Init
    } else {
        GpuFault::Other
    }
}

/// The stderr lines [`classify`] looks for. They come after pages of model
/// details, so an error that keeps only the start of stderr would lose them.
pub fn telling_lines(stderr: &str) -> String {
    let telling: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| OOM_SIGNS.iter().chain(&LOST_SIGNS).any(|s| l.contains(s)))
        .take(4)
        .collect();
    telling.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAIL: &str =
        "fp16: 1 | bf16: 0 | fp4: 0 | warp size: 32 | shared memory: 32768 | int dot: 1 | matrix cores: none";

    /// Captured from whisper-cli v1.9.5 on a laptop with two GPUs.
    fn dual() -> String {
        format!(
            "ggml_vulkan: Found 2 Vulkan devices:\n\
             ggml_vulkan: 0 = Intel(R) Iris(R) Xe Graphics (Intel Corporation) | uma: 1 | {TAIL}\n\
             ggml_vulkan: 1 = NVIDIA GeForce RTX 3050 Laptop GPU (NVIDIA) | uma: 0 | {TAIL}\n\
             load_backend: loaded Vulkan backend from C:\\app\\ggml-vulkan.dll\n"
        )
    }

    fn rtx(index: u32) -> VulkanDevice {
        VulkanDevice {
            index,
            name: "NVIDIA GeForce RTX 3050 Laptop GPU".into(),
        }
    }

    #[test]
    fn lists_a_dual_gpu_laptop() {
        assert_eq!(
            parse_devices(&dual()),
            vec![
                ListedDevice {
                    index: 0,
                    name: "Intel(R) Iris(R) Xe Graphics".into(),
                    integrated: true,
                },
                ListedDevice {
                    index: 1,
                    name: "NVIDIA GeForce RTX 3050 Laptop GPU".into(),
                    integrated: false,
                },
            ]
        );
    }

    #[test]
    fn lists_single_and_identical_gpus() {
        let one = format!(
            "ggml_vulkan: Found 1 Vulkan devices:\r\n\
             ggml_vulkan: 0 = AMD Radeon(TM) 780M Graphics (AMD proprietary driver) | uma: 1 | {TAIL}\r\n"
        );
        let found = parse_devices(&one);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "AMD Radeon(TM) 780M Graphics");

        let twins = format!(
            "ggml_vulkan: 0 = NVIDIA GeForce RTX 4090 (NVIDIA) | uma: 0 | {TAIL}\n\
             ggml_vulkan: 1 = NVIDIA GeForce RTX 4090 (NVIDIA) | uma: 0 | {TAIL}\n"
        );
        let found = parse_devices(&twins);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].name, found[1].name);
        assert_ne!(found[0].index, found[1].index);
    }

    #[test]
    fn no_devices_and_garbage_list_nothing() {
        for text in [
            "",
            "ggml_vulkan: No devices found.\nwhisper_init_with_params_no_state: devices    = 1",
            "ggml_vulkan: Found 2 Vulkan devices:",
            "ggml_vulkan: x = Some GPU (Driver) | uma: 0",
            "ggml_vulkan: 0 = Some GPU (Driver)",
            "ggml_vulkan: 0 =  (Driver) | uma: 0",
            "0 = NVIDIA GeForce RTX 3050 (NVIDIA) | uma: 0",
            "\u{fffd}\u{fffd} | uma: \u{fffd}",
        ] {
            assert!(parse_devices(text).is_empty(), "{text:?}");
        }
    }

    /// The index is passed and the variable that renumbers devices is gone,
    /// whatever the user's environment says.
    #[test]
    fn select_passes_the_index_and_drops_the_variable() {
        let mut cmd = tokio::process::Command::new("whisper-cli");
        cmd.env(VISIBLE_DEVICES_VAR, "1");
        let mut args = Vec::new();
        select(&mut cmd, &mut args, &rtx(1));
        let cmd = cmd.as_std();
        assert_eq!(args, ["-dev", "1"]);
        let var = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(VISIBLE_DEVICES_VAR));
        assert_eq!(var.map(|(_, v)| v), Some(None), "explicitly removed");
    }

    #[test]
    fn a_run_may_be_slow_but_not_endless() {
        let batch = Duration::from_secs(120);
        assert_eq!(run_limit(batch), Duration::from_secs(720));
        assert!(run_limit(Duration::ZERO) >= Duration::from_secs(60));
    }

    #[test]
    fn a_run_on_the_chosen_gpu_passes() {
        let ok = dual()
            + "whisper_backend_init_gpu: found GPU device 1: Vulkan1 (type: 1, cnt: 1)\n\
               whisper_backend_init_gpu: using Vulkan1 backend\n";
        assert_eq!(check_used(&ok, &rtx(1)), Ok(()));
    }

    /// Exit code 0 and a good transcript, but decoded on the CPU.
    #[test]
    fn a_silent_cpu_run_is_caught() {
        let cpu = dual()
            + "whisper_backend_init_gpu: device 2: CPU (type: 0)\n\
               whisper_backend_init_gpu: no GPU found\n";
        let err = check_used(&cpu, &rtx(2)).unwrap_err();
        assert!(err.contains("ran on the CPU"), "{err}");
        assert_eq!(classify(&err), GpuFault::Init);
    }

    #[test]
    fn a_run_on_another_gpu_is_caught() {
        let moved = dual() + "whisper_backend_init_gpu: using Vulkan0 backend\n";
        let err = check_used(&moved, &rtx(0)).unwrap_err();
        assert!(err.contains("Intel(R) Iris(R) Xe Graphics"), "{err}");
        // "Vulkan1" must not pass for "Vulkan10"
        assert!(check_used("using Vulkan10 backend", &rtx(1)).is_err());
    }

    /// Captured from a refused allocation, followed by a crash.
    #[test]
    fn failures_are_classified_from_anywhere_in_stderr() {
        let mut stderr = dual();
        stderr.push_str(&"whisper_model_load: n_vocab = 51865\n".repeat(100));
        stderr.push_str(
            "ggml_vulkan: Device memory allocation of size 29874240 failed.\n\
             ggml_vulkan: Requested buffer size exceeds device buffer size limit: ErrorOutOfDeviceMemory\n",
        );
        let telling = telling_lines(&stderr);
        assert!(telling.len() < 300);
        assert_eq!(classify(&telling), GpuFault::Oom);
        assert_eq!(
            classify("vk::Queue::submit: ErrorDeviceLost"),
            GpuFault::DeviceLost
        );
        assert_eq!(
            classify("whisper-cli exited with exit code: 1"),
            GpuFault::Other
        );
        assert_eq!(telling_lines(&dual()), "");
    }
}
