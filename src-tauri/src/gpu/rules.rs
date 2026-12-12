//! The rules behind the Windows GPU choice, without Windows: pure, so they can
//! be tested anywhere.

use fly_asr::vulkan::ListedDevice;

use super::*;

/// What Windows itself says about a graphics card (DXGI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub memory_mb: u64,
}

/// Dedicated memory below this is what built-in graphics reserve for
/// themselves. Only a guess for the menu, until the Vulkan build can say which
/// card is which.
const BUILT_IN_MAX_MB: u64 = 1024;

/// The list Settings shows and Automatic follows: dedicated GPUs first, most
/// memory first, otherwise as the driver lists them. `listed` is whisper's own
/// list, `None` while its Vulkan build isn't installed.
pub fn device_list(listed: Option<&[ListedDevice]>, adapters: &[Adapter]) -> Vec<GpuDevice> {
    let kind = |built_in| {
        if built_in {
            GpuKind::BuiltIn
        } else {
            GpuKind::Dedicated
        }
    };
    let found: Vec<(&str, GpuKind, Option<u32>)> = match listed {
        Some(listed) => listed
            .iter()
            .map(|d| (d.name.as_str(), kind(d.integrated), Some(d.index)))
            .collect(),
        None => adapters
            .iter()
            .map(|a| (a.name.as_str(), kind(a.memory_mb < BUILT_IN_MAX_MB), None))
            .collect(),
    };
    let mut out: Vec<GpuDevice> = Vec::new();
    for (name, kind, index) in found {
        let same = out.iter().filter(|d| d.name == name).count();
        out.push(GpuDevice {
            id: match same {
                0 => name.to_string(),
                n => format!("{name}#{}", n + 1),
            },
            name: name.to_string(),
            kind,
            memory_mb: adapters
                .iter()
                .filter(|a| a.name == name)
                .nth(same)
                .map(|a| a.memory_mb),
            index,
        });
    }
    out.sort_by_key(|d| {
        (
            d.kind != GpuKind::Dedicated,
            std::cmp::Reverse(d.memory_mb.unwrap_or(0)),
        )
    });
    out
}

/// The GPUs a run may use, best first, before any speed test.
#[derive(Debug, PartialEq, Eq)]
pub struct Candidates {
    pub devices: Vec<GpuDevice>,
    /// A named GPU is used whatever a speed test would say.
    pub skip_test: bool,
    /// The GPU that was chosen but isn't there.
    pub missing: Option<String>,
    /// The first GPU left out because it is paused.
    pub paused: Option<String>,
}

pub fn candidates(
    choice: &Choice,
    devices: &[GpuDevice],
    paused: &dyn Fn(&GpuDevice) -> bool,
) -> Candidates {
    let (devices, skip_test, missing) = match choice {
        Choice::Cpu => (Vec::new(), false, None),
        Choice::Auto => (devices.to_vec(), false, None),
        Choice::Named(id) => match devices.iter().find(|d| d.id == *id) {
            Some(d) => (vec![d.clone()], true, None),
            None => (devices.to_vec(), false, Some(id.clone())),
        },
    };
    let (out, devices): (Vec<_>, Vec<_>) = devices.into_iter().partition(paused);
    Candidates {
        devices,
        skip_test,
        missing,
        paused: out.into_iter().next().map(|d| d.name),
    }
}

/// What Automatic uses after the speed tests: the GPUs (by [`key`]) that beat
/// the CPU, fastest first. Without a time (an older version's result) last.
pub fn winners<T>(items: Vec<T>, key: impl Fn(&T) -> &str, tests: &Tests) -> Vec<T> {
    let mut timed: Vec<(f64, T)> = items
        .into_iter()
        .filter_map(|item| {
            let test = tests.get(key(&item)).filter(|t| t.gpu_wins)?;
            Some((test.gpu_secs.unwrap_or(f64::INFINITY), item))
        })
        .collect();
    timed.sort_by(|a, b| a.0.total_cmp(&b.0));
    timed.into_iter().map(|(_, item)| item).collect()
}

/// Whisper listed no GPU although Windows knows a graphics card: its Vulkan
/// part didn't load, or the driver is broken. That is no "there is no GPU".
pub fn list_is_broken(listed: &[ListedDevice], adapters: &[Adapter]) -> bool {
    listed.is_empty() && !adapters.is_empty()
}

/// Whether the damaged Vulkan build may be downloaded again now; if so, that
/// is remembered. Security software may remove the same file every time.
pub fn claim_repair(storage: &Storage, now: i64) -> bool {
    let last = get(storage, REPAIRED_KEY).and_then(|at| at.parse::<i64>().ok());
    if last.is_some_and(|at| within_pause(at, now)) {
        return false;
    }
    set(storage, REPAIRED_KEY, &now.to_string()).is_ok()
}

/// Remember why no GPU is left (`None` = that's over). The same reason again
/// is not news: it stays dismissed.
pub fn set_off(storage: &Storage, off: Option<GpuOff>) {
    let before = off_reason(storage);
    match off {
        Some(new) if before.as_ref().is_some_and(|b| b.same_as(&new)) => {}
        Some(new) => write_json(storage, OFF_KEY, &new),
        None if before.is_some() => {
            let _ = set(storage, OFF_KEY, "");
        }
        None => {}
    }
}

/// Whether `device` is paused for `model_id` right now.
pub fn is_paused(storage: &Storage, devices: &[GpuDevice], device: &str, model_id: &str) -> bool {
    failures(storage)
        .get(&key(device, model_id))
        .is_some_and(|f| f.pinned(now(), &ids(devices)))
}

/// An older version's single result doesn't say which GPU it measured. With
/// one GPU there is only one it can be, so it is kept; otherwise it is dropped
/// and Automatic measures again.
pub fn adopt_old_result(storage: &Storage, devices: &[GpuDevice]) {
    let Some(old) = stored(storage) else { return };
    if let [only] = devices {
        let key = key(&only.id, &old.model_id);
        if old.verdict == "gpu" || old.reason == "benchmark" {
            let mut all = tests(storage);
            all.entry(key).or_insert(SpeedTest {
                gpu_wins: old.verdict == "gpu",
                gpu_secs: old.gpu_secs,
                cpu_secs: old.cpu_secs,
            });
            write_json(storage, TESTS_KEY, &all);
        } else {
            // It failed and was pinned for good. Pause it instead, so it gets
            // another chance.
            for _ in 0..PIN_AFTER {
                record_failure(storage, &key, "pinned by an older version", CPU, now());
            }
        }
    }
    let _ = set(storage, BENCH_KEY, "");
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTX: &str = "NVIDIA GeForce RTX 3050 Laptop GPU";
    const IRIS: &str = "Intel(R) Iris(R) Xe Graphics";
    const MODEL: &str = "ggml-large-v3-turbo-q5_0";
    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn listed(index: u32, name: &str, integrated: bool) -> ListedDevice {
        ListedDevice {
            index,
            name: name.into(),
            integrated,
        }
    }

    fn adapter(name: &str, memory_mb: u64) -> Adapter {
        Adapter {
            name: name.into(),
            memory_mb,
        }
    }

    fn laptop() -> Vec<GpuDevice> {
        device_list(
            Some(&[listed(0, IRIS, true), listed(1, RTX, false)]),
            &[adapter(IRIS, 128), adapter(RTX, 3962)],
        )
    }

    fn names(devices: &[GpuDevice]) -> Vec<&str> {
        devices.iter().map(|d| d.id.as_str()).collect()
    }

    fn storage() -> (tempfile::TempDir, Storage) {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(dir.path()).unwrap();
        (dir, storage)
    }

    fn with_devices(devices: &[GpuDevice]) -> (tempfile::TempDir, Storage) {
        let (dir, storage) = storage();
        write_json(&storage, DEVICES_KEY, &devices);
        (dir, storage)
    }

    #[test]
    fn the_dedicated_card_comes_first_and_keeps_its_own_index() {
        let devices = laptop();
        assert_eq!(names(&devices), [RTX, IRIS]);
        assert_eq!(devices[0].index, Some(1));
        assert_eq!(devices[0].memory_mb, Some(3962));
        assert_eq!(devices[1].kind, GpuKind::BuiltIn);
    }

    #[test]
    fn more_memory_first_then_the_drivers_order() {
        let devices = device_list(
            Some(&[
                listed(0, "Small", false),
                listed(1, "Big", false),
                listed(2, "Unknown", false),
            ]),
            &[adapter("Small", 4000), adapter("Big", 16000)],
        );
        assert_eq!(names(&devices), ["Big", "Small", "Unknown"]);
    }

    #[test]
    fn identical_cards_get_their_own_ids_and_memory() {
        let devices = device_list(
            Some(&[listed(0, "RTX", false), listed(1, "RTX", false)]),
            &[adapter("RTX", 24000), adapter("RTX", 24000)],
        );
        assert_eq!(names(&devices), ["RTX", "RTX#2"]);
        assert_eq!((devices[0].index, devices[1].index), (Some(0), Some(1)));
        assert_eq!(devices[1].name, "RTX");
        assert_eq!(devices[1].memory_mb, Some(24000));
    }

    #[test]
    fn windows_names_stand_in_until_the_vulkan_build_is_there() {
        let devices = device_list(None, &[adapter(IRIS, 128), adapter(RTX, 3962)]);
        assert_eq!(names(&devices), [RTX, IRIS]);
        assert!(devices.iter().all(|d| d.index.is_none()));
        // no card at all is a list too
        assert!(device_list(Some(&[]), &[adapter(IRIS, 128)]).is_empty());
    }

    #[test]
    fn the_fastest_winner_goes_first() {
        let test = |gpu_wins, gpu_secs| SpeedTest {
            gpu_wins,
            gpu_secs,
            cpu_secs: Some(40.0),
        };
        let tests = Tests::from([
            ("slow".to_string(), test(false, Some(50.0))),
            ("old".to_string(), test(true, None)),
            ("ok".to_string(), test(true, Some(20.0))),
            ("best".to_string(), test(true, Some(8.0))),
        ]);
        let all = vec!["old", "ok", "untested", "slow", "best"];
        assert_eq!(winners(all, |k| k, &tests), ["best", "ok", "old"]);
    }

    #[test]
    fn an_empty_list_beside_a_real_card_is_a_failure() {
        let card = [adapter(RTX, 3962)];
        assert!(list_is_broken(&[], &card));
        assert!(!list_is_broken(&[], &[]), "a computer without one");
        assert!(!list_is_broken(&[listed(0, IRIS, true)], &card));
    }

    #[test]
    fn a_damaged_build_is_repaired_once_a_week_at_most() {
        let (_dir, s) = storage();
        assert!(claim_repair(&s, now()));
        assert!(!claim_repair(&s, now() + 6 * DAY));
        assert!(claim_repair(&s, now() + 8 * DAY));
        retest(&s).unwrap();
        assert!(claim_repair(&s, now()), "Test again allows another");
    }

    #[test]
    fn the_same_reason_is_told_once() {
        let off = |cause, device: &str| {
            Some(GpuOff {
                cause,
                device: Some(device.into()),
                seen: false,
            })
        };
        let (_dir, s) = storage();
        let due = || off_notice(&s).map(|o| o.cause);
        assert_eq!(due(), None);
        set_off(&s, off(OffCause::Failed, RTX));
        assert_eq!(due(), Some(OffCause::Failed));
        dismiss_off_notice(&s).unwrap();
        set_off(&s, off(OffCause::Failed, RTX));
        assert_eq!(due(), None, "the next meeting, the same reason");
        assert!(
            listed_hardware(&s, false).off.is_some(),
            "still in Settings"
        );
        set_off(&s, off(OffCause::Listing, RTX));
        assert_eq!(due(), Some(OffCause::Listing), "another reason");
        dismiss_off_notice(&s).unwrap();
        set_off(&s, None);
        set_off(&s, off(OffCause::Listing, RTX));
        assert_eq!(due(), Some(OffCause::Listing), "it worked in between");
        set_choice(&s, &Choice::Cpu).unwrap();
        assert_eq!(due(), None);
    }

    #[test]
    fn candidates_follow_the_choice() {
        let all = laptop();
        let none = |_: &GpuDevice| false;
        let auto = candidates(&Choice::Auto, &all, &none);
        assert_eq!(names(&auto.devices), [RTX, IRIS]);
        assert!(!auto.skip_test);

        let named = candidates(&Choice::Named(IRIS.into()), &all, &none);
        assert_eq!(names(&named.devices), [IRIS]);
        assert!(named.skip_test);

        assert!(candidates(&Choice::Cpu, &all, &none).devices.is_empty());

        // a GPU that's gone: Automatic, and say so
        let gone = candidates(&Choice::Named("Old GPU".into()), &all, &none);
        assert_eq!(names(&gone.devices), [RTX, IRIS]);
        assert!(!gone.skip_test);
        assert_eq!(gone.missing.as_deref(), Some("Old GPU"));

        // a paused GPU leaves the chain, the next one moves up
        let paused = candidates(&Choice::Auto, &all, &|d| d.id == RTX);
        assert_eq!(names(&paused.devices), [IRIS]);
        assert_eq!(paused.paused.as_deref(), Some(RTX));
    }

    #[test]
    fn the_old_switch_maps_to_the_new_choice() {
        let (_dir, s) = storage();
        assert_eq!(choice(&s), Choice::Auto, "never set");
        s.set_setting(USE_GPU_KEY, "true").unwrap();
        assert_eq!(choice(&s), Choice::Auto);
        s.set_setting(USE_GPU_KEY, "false").unwrap();
        assert_eq!(choice(&s), Choice::Cpu);
        assert!(!enabled(&s));
    }

    #[test]
    fn an_older_version_keeps_working_with_the_new_choice() {
        let (_dir, s) = storage();
        set_choice(&s, &Choice::Named(RTX.into())).unwrap();
        assert_eq!(s.get_setting(USE_GPU_KEY).unwrap().unwrap(), "true");
        assert_eq!(choice(&s), Choice::Named(RTX.into()));
        set_choice(&s, &Choice::Cpu).unwrap();
        assert_eq!(s.get_setting(USE_GPU_KEY).unwrap().unwrap(), "false");
        // it turned the GPU back on, knowing nothing of the new key
        s.set_setting(USE_GPU_KEY, "true").unwrap();
        assert_eq!(choice(&s), Choice::Auto);
    }

    fn old_result(s: &Storage, verdict: &str, reason: &str) {
        write_json(
            s,
            BENCH_KEY,
            &GpuBench {
                verdict: verdict.into(),
                reason: reason.into(),
                gpu_secs: Some(24.0),
                cpu_secs: Some(160.0),
                model_id: MODEL.into(),
            },
        );
    }

    /// One GPU: nothing is measured again after the upgrade.
    #[test]
    fn with_one_gpu_an_old_result_is_kept() {
        for (verdict, wins) in [("gpu", true), ("cpu", false)] {
            let one = device_list(Some(&[listed(0, RTX, false)]), &[]);
            let (_dir, s) = with_devices(&one);
            old_result(&s, verdict, "benchmark");
            adopt_old_result(&s, &one);
            let test = tests(&s).remove(&key(RTX, MODEL)).unwrap();
            assert_eq!(test.gpu_wins, wins);
            assert_eq!(test.gpu_secs, Some(24.0));
            assert!(stored(&s).is_none());
        }
    }

    /// Two GPUs: the old result measured index 0, whichever that was.
    #[test]
    fn with_two_gpus_an_old_result_is_dropped() {
        let two = laptop();
        let (_dir, s) = with_devices(&two);
        old_result(&s, "gpu", "benchmark");
        adopt_old_result(&s, &two);
        assert!(tests(&s).is_empty());
        assert!(stored(&s).is_none());
    }

    #[test]
    fn an_old_permanent_pin_becomes_a_pause() {
        let one = device_list(Some(&[listed(0, RTX, false)]), &[]);
        let (_dir, s) = with_devices(&one);
        old_result(&s, "cpu", "runtime-failure: whisper-cli exited");
        adopt_old_result(&s, &one);
        assert!(tests(&s).is_empty());
        assert!(is_paused(&s, &one, RTX, MODEL));
        assert!(!is_paused(&s, &one, RTX, "another-model"));
    }

    #[test]
    fn running_out_of_memory_never_pauses() {
        let (_dir, s) = with_devices(&laptop());
        for _ in 0..5 {
            record_runtime_failure(&s, &key(RTX, MODEL), "ErrorOutOfDeviceMemory", IRIS);
        }
        assert!(!is_paused(&s, &laptop(), RTX, MODEL));
        let shown = listed_hardware(&s, false).fault.unwrap();
        assert_eq!(shown.kind, GpuFault::Oom);
        assert_eq!(shown.device_name, RTX);
        assert_eq!(shown.finished_on, IRIS);
        assert!(!shown.paused);
    }

    #[test]
    fn two_failures_in_a_row_pause_and_a_success_clears() {
        let (_dir, s) = with_devices(&laptop());
        let k = key(RTX, MODEL);
        record_runtime_failure(&s, &k, "crashed", CPU);
        assert!(!is_paused(&s, &laptop(), RTX, MODEL));
        record_success(&s, &k);
        assert!(listed_hardware(&s, false).fault.is_none());
        record_runtime_failure(&s, &k, "crashed", CPU);
        assert!(!is_paused(&s, &laptop(), RTX, MODEL), "not in a row");
        record_runtime_failure(&s, &k, "crashed", CPU);
        assert!(is_paused(&s, &laptop(), RTX, MODEL));
        assert!(!is_paused(&s, &laptop(), IRIS, MODEL));
        let shown = listed_hardware(&s, false);
        assert_eq!(shown.paused.len(), 1);
        assert!(shown.fault.unwrap().paused);
    }

    #[test]
    fn a_pause_ends_by_itself() {
        let devices = laptop();
        let (_dir, s) = with_devices(&devices);
        let k = key(RTX, MODEL);
        let start = now() - 8 * DAY;
        record_failure(&s, &k, "crashed", CPU, start);
        record_failure(&s, &k, "crashed", CPU, start);
        let f = failures(&s).remove(&k).unwrap();
        let ids_now = ids(&devices);
        assert!(f.pinned(start + 6 * DAY, &ids_now));
        assert!(!f.pinned(start + 8 * DAY, &ids_now), "a week is over");
        assert!(
            !f.pinned(start + DAY, &ids_now[..1]),
            "the graphics cards changed"
        );
        let updated = Failure {
            app_version: "0.0.1".into(),
            ..f.clone()
        };
        assert!(
            !updated.pinned(start + DAY, &ids_now),
            "the app was updated"
        );

        // the next failure starts counting from one again
        record_failure(&s, &k, "crashed", CPU, now());
        assert!(!is_paused(&s, &devices, RTX, MODEL));
    }

    #[test]
    fn a_new_choice_or_test_again_starts_afresh() {
        let devices = laptop();
        let (_dir, s) = with_devices(&devices);
        let k = key(RTX, MODEL);
        let pause = || {
            record_runtime_failure(&s, &k, "crashed", CPU);
            record_runtime_failure(&s, &k, "crashed", CPU);
            assert!(is_paused(&s, &devices, RTX, MODEL));
        };
        pause();
        set_choice(&s, &Choice::Auto).unwrap();
        assert!(is_paused(&s, &devices, RTX, MODEL), "nothing changed");
        set_choice(&s, &Choice::Named(RTX.into())).unwrap();
        assert!(!is_paused(&s, &devices, RTX, MODEL));
        pause();
        retest(&s).unwrap();
        assert!(!is_paused(&s, &devices, RTX, MODEL));
    }

    #[test]
    fn settings_shows_a_missing_choice_and_the_first_listing() {
        let (_dir, s) = storage();
        set_choice(&s, &Choice::Named("Old GPU".into())).unwrap();
        let shown = listed_hardware(&s, false);
        assert_eq!(shown.detection, "pending");
        assert_eq!(listed_hardware(&s, true).detection, "failed");
        write_json(&s, DEVICES_KEY, &laptop());
        let shown = listed_hardware(&s, true);
        assert_eq!(shown.detection, "ready", "the last good list");
        assert!(!shown.devices.iter().any(|d| d.id == shown.choice));
        assert_eq!(shown.choice, "Old GPU");
    }

    /// A non-English error cut at 300 bytes used to panic.
    #[test]
    fn long_non_english_errors_are_safe_to_store() {
        let (_dir, s) = storage();
        let error = "é".repeat(1000);
        record_runtime_failure(&s, MODEL, &error, CPU);
        assert_eq!(stored(&s).unwrap().verdict, "cpu");
        record_runtime_failure(&s, &key(RTX, MODEL), &error, CPU);
        assert_eq!(failures(&s).len(), 1);
    }
}
