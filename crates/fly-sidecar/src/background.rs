//! Background sidecars that get out of a recording's way.
//!
//! Transcription and diarization sidecars run for minutes. When a recording
//! starts in the middle of one, killing it would throw that work away, and
//! leaving it alone lets it compete with the capture. So it keeps running at
//! the lowest priority until the recording ends.
//!
//! Who counts as background is decided by the caller, not the engine: the
//! pipeline runs its work inside [`with_step_aside`], and every engine starts
//! its sidecar through [`output`]. Outside such a scope (live captions, which
//! run DURING a recording on purpose) [`output`] is a plain `Command::output`.

use std::future::Future;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a running sidecar's priority is matched to the flag.
const POLL: Duration = Duration::from_millis(500);

tokio::task_local! {
    static SCOPE: StepAside;
}

/// Raised while background work should give the machine up.
#[derive(Debug, Clone, Default)]
pub struct StepAside(Arc<Flag>);

#[derive(Debug, Default)]
struct Flag {
    up: AtomicBool,
    raised: AtomicUsize,
}

impl StepAside {
    pub fn set(&self, on: bool) {
        if !self.0.up.swap(on, Ordering::SeqCst) && on {
            self.0.raised.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn is_set(&self) -> bool {
        self.0.up.load(Ordering::SeqCst)
    }

    /// How often the flag has gone up: unchanged between two looks means the
    /// work in between had the machine to itself, if it was down at the first.
    pub fn times_raised(&self) -> usize {
        self.0.raised.load(Ordering::SeqCst)
    }
}

/// Run `work` as background work: sidecars it starts follow `flag`.
pub async fn with_step_aside<F: Future>(flag: StepAside, work: F) -> F::Output {
    SCOPE.scope(flag, work).await
}

/// The flag of the [`with_step_aside`] scope this task is in, if any. Take it
/// before moving to another thread: the scope doesn't follow `spawn_blocking`.
pub fn step_aside() -> Option<StepAside> {
    SCOPE.try_with(Clone::clone).ok()
}

/// `cmd.output()` for a sidecar. In a [`with_step_aside`] scope the process
/// drops to idle priority (on Windows also to efficiency mode) while the flag
/// is up and gets its own priority back afterwards, and it is killed if the
/// caller stops waiting for it.
pub async fn output(cmd: &mut tokio::process::Command) -> std::io::Result<Output> {
    output_within(cmd, None).await
}

/// [`output`], but a process still running after `limit` is killed
/// (`ErrorKind::TimedOut`). Only time it could really use counts: not while
/// the flag is up, nor while the computer slept.
pub async fn output_within(
    cmd: &mut tokio::process::Command,
    limit: Option<Duration>,
) -> std::io::Result<Output> {
    let flag = match step_aside() {
        Some(flag) => flag,
        None if limit.is_none() => return cmd.output().await,
        None => StepAside::default(),
    };
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let process = priority::Process::of(&child);
    process.start_low();
    let done = child.wait_with_output();
    tokio::pin!(done);
    let mut lowered = false;
    let mut used = Duration::ZERO;
    loop {
        if flag.is_set() != lowered {
            lowered = !lowered;
            process.set_lowered(lowered);
        }
        let since = Instant::now();
        tokio::select! {
            out = &mut done => return out,
            _ = tokio::time::sleep(POLL) => {}
        }
        if !lowered {
            // far longer than asked for: the computer was asleep
            used += since.elapsed().min(POLL * 4);
        }
        if limit.is_some_and(|limit| used >= limit) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("still running after {} s", used.as_secs()),
            ));
        }
    }
}

/// Hold a long-running server we started, and every process it starts, below
/// normal priority. On Windows the server's own flag isn't enough: Ollama
/// starts its model process ABOVE normal. Elsewhere children inherit it.
pub fn keep_below_normal(server: &std::process::Child) {
    if let Err(e) = priority::keep_below_normal(server) {
        tracing::warn!(error = %e, "couldn't lower a server's priority");
    }
}

/// Make the calling thread background work, like the sidecars: foreground apps
/// and the capture come first. For a thread that does nothing else, since it
/// can't be undone everywhere.
pub fn lower_this_thread() {
    priority::lower_this_thread();
}

#[cfg(windows)]
mod priority {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{
        ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
        BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    };

    /// A job object with a priority class: processes in it can't have
    /// another, whatever they ask for, and their children join it.
    pub fn keep_below_normal(server: &std::process::Child) -> windows::core::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicLimitInformation,
            SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_PRIORITY_CLASS,
        };
        let limits = JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_PRIORITY_CLASS,
            PriorityClass: BELOW_NORMAL_PRIORITY_CLASS.0,
            ..Default::default()
        };
        // SAFETY: the job handle is ours and closed below (the job lives on
        // with its processes), the struct is the one the class expects, and
        // `server` owns an open process handle.
        unsafe {
            let job = CreateJobObjectW(None, None)?;
            let set = SetInformationJobObject(
                job,
                JobObjectBasicLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_BASIC_LIMIT_INFORMATION>() as u32,
            )
            .and_then(|()| AssignProcessToJobObject(job, HANDLE(server.as_raw_handle())));
            let _ = CloseHandle(job);
            set
        }
    }

    pub fn lower_this_thread() {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: a pseudo handle, always valid for the calling thread.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }

    /// The child's own handle, as a number so the waiting future stays `Send`.
    /// Only used while that future still owns the child, so it stays open.
    pub struct Process(Option<usize>);

    impl Process {
        pub fn of(child: &tokio::process::Child) -> Self {
            Self(child.raw_handle().map(|h| h as usize))
        }

        /// Nothing to do: each caller starts its sidecar below normal.
        pub fn start_low(&self) {}

        pub fn set_lowered(&self, lowered: bool) {
            let Some(handle) = self.0 else { return };
            let handle = HANDLE(handle as *mut core::ffi::c_void);
            let class = if lowered {
                IDLE_PRIORITY_CLASS
            } else {
                // what every sidecar is started with
                BELOW_NORMAL_PRIORITY_CLASS
            };
            // Efficiency mode on, or back to the system's own choice.
            let speed = if lowered {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            };
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: speed,
                StateMask: speed,
            };
            // SAFETY: the handle is open (see the type), and the struct is a
            // valid PROCESS_POWER_THROTTLING_STATE of the size passed.
            let result = unsafe {
                SetPriorityClass(handle, class).and_then(|()| {
                    SetProcessInformation(
                        handle,
                        ProcessPowerThrottling,
                        (&raw const state).cast(),
                        size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                    )
                })
            };
            match result {
                Ok(()) => tracing::info!(lowered, "sidecar priority changed for a recording"),
                // it may just have exited
                Err(e) => tracing::debug!(error = %e, "couldn't change a sidecar's priority"),
            }
        }
    }
}

#[cfg(unix)]
mod priority {
    /// What Windows' "below normal" is there: foreground apps come first,
    /// with no cost while the computer is idle.
    const NICE_LOW: libc::c_int = 10;
    const NICE_LOWEST: libc::c_int = 19;

    pub fn keep_below_normal(server: &std::process::Child) -> std::io::Result<()> {
        // SAFETY: plain syscall on our own, not yet reaped, child.
        match unsafe { libc::setpriority(libc::PRIO_PROCESS, server.id(), NICE_LOW) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    pub fn lower_this_thread() {
        // SAFETY: both act on the calling thread only.
        #[cfg(target_os = "macos")]
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
        }
        // (who = 0: Linux keeps nice values per thread)
        #[cfg(target_os = "linux")]
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, NICE_LOW);
        }
    }

    pub struct Process(Option<u32>);

    impl Process {
        pub fn of(child: &tokio::process::Child) -> Self {
            Self(child.id())
        }

        pub fn start_low(&self) {
            self.renice(NICE_LOW);
        }

        /// One way: an unprivileged process can't raise a nice value again.
        /// A sidecar lowered for a recording finishes at nice 19, which only
        /// matters while something else wants the CPU.
        pub fn set_lowered(&self, lowered: bool) {
            if lowered && self.renice(NICE_LOWEST) {
                tracing::info!("sidecar priority lowered for a recording");
            }
        }

        fn renice(&self, nice: libc::c_int) -> bool {
            let Some(pid) = self.0 else { return false };
            // SAFETY: plain syscall on our own, not yet reaped, child.
            let set = |id: u32| unsafe { libc::setpriority(libc::PRIO_PROCESS, id, nice) == 0 };
            // Linux keeps nice values per thread, and the workers are running.
            let ok = threads(pid).into_iter().fold(set(pid), |ok, t| ok & set(t));
            if !ok {
                tracing::debug!("couldn't lower a sidecar's priority");
            }
            ok
        }
    }

    fn threads(pid: u32) -> Vec<u32> {
        if !cfg!(target_os = "linux") {
            return Vec::new();
        }
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that lasts about `secs` and prints "done".
    fn slow(secs: u32) -> tokio::process::Command {
        #[cfg(windows)]
        {
            let mut c = tokio::process::Command::new("cmd");
            c.raw_arg(format!(
                "/c ping -n {} 127.0.0.1 >nul & echo done",
                secs + 1
            ));
            c
        }
        #[cfg(unix)]
        {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(format!("sleep {secs}; echo done"));
            c
        }
    }

    #[test]
    fn every_rise_of_the_flag_is_counted_once() {
        let flag = StepAside::default();
        for on in [false, true, true, false, true] {
            flag.set(on);
        }
        assert_eq!((flag.is_set(), flag.times_raised()), (true, 2));
    }

    #[tokio::test]
    async fn outside_a_scope_it_is_a_plain_run() {
        assert!(step_aside().is_none());
        let out = output(&mut slow(0)).await.unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("done"));
    }

    /// The point of stepping aside: the process is not stopped, its output is
    /// complete, and it ran to the end whatever the flag did meanwhile.
    #[tokio::test]
    async fn a_sidecar_survives_the_flag_going_up_and_down() {
        let flag = StepAside::default();
        let out = with_step_aside(flag.clone(), async {
            assert!(step_aside().is_some());
            let mut cmd = slow(2);
            tokio::join!(output(&mut cmd), async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                flag.set(true);
                tokio::time::sleep(Duration::from_millis(900)).await;
                flag.set(false);
            })
            .0
        })
        .await
        .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("done"));
    }

    #[tokio::test]
    async fn a_process_past_its_limit_is_stopped() {
        let started = Instant::now();
        let limit = Some(Duration::from_millis(600));
        let err = output_within(&mut slow(20), limit).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
        let limit = Some(Duration::from_secs(60));
        assert!(output_within(&mut slow(0), limit).await.is_ok());
    }

    /// Lowered for a recording it may take as long as it takes.
    #[tokio::test]
    async fn a_lowered_process_has_no_limit() {
        let flag = StepAside::default();
        flag.set(true);
        let mut cmd = slow(3);
        let run = output_within(&mut cmd, Some(Duration::from_millis(600)));
        assert!(with_step_aside(flag, run).await.unwrap().status.success());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_priority_class_follows_the_flag() {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::{
            GetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
        };
        let mut child = slow(5).kill_on_drop(true).spawn().unwrap();
        let class = |c: &tokio::process::Child| unsafe {
            GetPriorityClass(HANDLE(c.raw_handle().unwrap()))
        };
        let process = priority::Process::of(&child);
        process.set_lowered(true);
        assert_eq!(class(&child), IDLE_PRIORITY_CLASS.0);
        process.set_lowered(false);
        assert_eq!(class(&child), BELOW_NORMAL_PRIORITY_CLASS.0);
        child.kill().await.unwrap();
    }

    /// What Ollama does: the server asks for a higher class for the process
    /// that runs the model.
    #[cfg(windows)]
    #[test]
    fn a_server_cannot_raise_the_processes_it_starts() {
        use std::os::windows::process::CommandExt;
        let script = "ping -n 2 127.0.0.1 >nul & start /b /wait /abovenormal powershell \
                      -NoProfile -Command (Get-Process -Id $PID).PriorityClass";
        let run = |held: bool| {
            let server = std::process::Command::new("cmd")
                .raw_arg(format!("/c {script}"))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            if held {
                keep_below_normal(&server);
            }
            let out = server.wait_with_output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(run(false), "AboveNormal");
        assert_eq!(run(true), "BelowNormal");
    }

    /// Dropping the wait (a cancel, an error elsewhere) must not leave a
    /// minutes-long sidecar behind.
    #[tokio::test]
    async fn giving_up_on_a_sidecar_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("finished");
        let mut cmd;
        #[cfg(windows)]
        {
            cmd = tokio::process::Command::new("cmd");
            cmd.raw_arg("/c ping -n 3 127.0.0.1 >nul & echo x> finished");
        }
        #[cfg(unix)]
        {
            cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg("sleep 2; echo x > finished");
        }
        cmd.current_dir(dir.path());
        let run = with_step_aside(StepAside::default(), output(&mut cmd));
        let gave_up = tokio::time::timeout(Duration::from_millis(300), run).await;
        assert!(gave_up.is_err());
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert!(!marker.exists(), "the process ran on after it was dropped");
    }
}
