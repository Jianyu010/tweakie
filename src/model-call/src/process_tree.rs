//! Killing a CLI's whole process tree (#476).
//!
//! `kill_on_drop` kills only the child Tweakie spawned. The Claude Code CLI is often a launcher
//! (`claude.cmd` on Windows, a script on macOS) whose real work runs in a grandchild, and a
//! cancelled ask must not leave that work running (#210). The platform half puts the child in a
//! container that kills the whole tree in one operation: a Job Object on Windows, a process
//! group on Unix.
//!
//! The guard is deliberately non-fatal: when the platform refuses to create or assign the
//! container, the ask still runs and `kill_on_drop` remains the fallback.

use std::io;

/// One operation that kills every process the child started.
pub(crate) trait KillTree {
    fn kill(&mut self);

    /// The child exited on its own; a later drop must not kill anything. A platform that kills
    /// on handle close clears that setting here.
    fn disarm(&mut self) {}
}

/// Kills its tree on drop unless disarmed. Holds no lock and never waits, because `Drop` runs
/// inside a cancelled future.
pub(crate) struct ProcessTree<K: KillTree = platform::Tree> {
    inner: K,
    armed: bool,
}

impl<K: KillTree> ProcessTree<K> {
    fn armed(inner: K) -> Self {
        Self { inner, armed: true }
    }

    /// The child exited on its own. A later PID/PGID reuse must never be signalled.
    pub(crate) fn disarm(&mut self) {
        if self.armed {
            self.inner.disarm();
        }
        self.armed = false;
    }
}

impl<K: KillTree> Drop for ProcessTree<K> {
    fn drop(&mut self) {
        if self.armed {
            self.inner.kill();
        }
    }
}

impl ProcessTree<platform::Tree> {
    /// Creates the container before the child exists, so only the assignment happens after
    /// spawn. `Err` means the platform refused; the caller keeps `kill_on_drop` and logs it.
    pub(crate) fn prepare() -> io::Result<Self> {
        Ok(Self::armed(platform::Tree::prepare()?))
    }

    /// Puts the spawned child in the prepared container. `Err` means the platform refused; the
    /// caller keeps `kill_on_drop` and logs the reason.
    pub(crate) fn attach(&mut self, child: &tokio::process::Child) -> io::Result<()> {
        self.inner.attach(child)
    }
}

#[cfg(unix)]
mod platform {
    use std::io;

    /// The child was spawned with `process_group(0)`, so its pid is its process-group id.
    /// Zero means no child has attached yet; killing it would signal Tweakie's own group.
    pub(crate) struct Tree {
        pgid: i32,
    }

    impl Tree {
        pub(crate) fn prepare() -> io::Result<Self> {
            Ok(Self { pgid: 0 })
        }

        pub(crate) fn attach(&mut self, child: &tokio::process::Child) -> io::Result<()> {
            let pid = child
                .id()
                .ok_or_else(|| io::Error::other("the child already exited"))?;
            let pgid = i32::try_from(pid).map_err(|_| io::Error::other("pid out of range"))?;
            // The guard is only sound when the spawn actually made the child a group leader;
            // otherwise `kill(-pid)` would fail silently and leave its tree running.
            let actual = unsafe { libc::getpgid(pgid) };
            if actual != pgid {
                return Err(io::Error::other(
                    "the child is not its own process-group leader",
                ));
            }
            self.pgid = pgid;
            Ok(())
        }
    }

    impl super::KillTree for Tree {
        fn kill(&mut self) {
            if self.pgid <= 0 {
                return;
            }
            // A negative pid is the whole group. ESRCH (already gone) is not an error.
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::io;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };

    /// A Job Object holding the child and every process it starts.
    pub(crate) struct Tree {
        job: Job,
    }

    /// A kernel handle is valid from every thread; only the raw pointer type is not `Send`.
    struct Job(HANDLE);

    unsafe impl Send for Job {}

    impl Tree {
        /// Creates the job and its limit before the child exists. Only the assignment below
        /// happens after spawn, so the launcher has one syscall's head start at most; Windows
        /// has no tokio-exposed way to start a process suspended and assign it first.
        pub(crate) fn prepare() -> io::Result<Self> {
            unsafe {
                let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).map_err(error)?;
                if let Err(error) = set_limits(job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) {
                    let _ = CloseHandle(job);
                    return Err(error);
                }
                Ok(Self { job: Job(job) })
            }
        }

        pub(crate) fn attach(&mut self, child: &tokio::process::Child) -> io::Result<()> {
            let handle = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("the child already exited"))?;
            unsafe { AssignProcessToJobObject(self.job.0, HANDLE(handle)).map_err(as_io) }
        }
    }

    impl super::KillTree for Tree {
        fn kill(&mut self) {
            unsafe {
                let _ = TerminateJobObject(self.job.0, 1);
            }
        }

        /// Clear kill-on-close, so closing the handle at drop kills nothing: the child already
        /// exited and any descendant it left is not ours to terminate. If clearing fails, the
        /// job keeps its kill-on-close backstop and the failure is logged, not hidden.
        fn disarm(&mut self) {
            if let Err(error) = set_limits(self.job.0, Default::default()) {
                eprintln!("tweakie: could not clear kill-on-close on the claude job: {error}");
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            // `KILL_ON_JOB_CLOSE` is the backstop when the explicit terminate failed.
            unsafe {
                let _ = CloseHandle(self.job.0);
            }
        }
    }

    fn error(error: windows::core::Error) -> io::Error {
        as_io(error)
    }

    fn as_io(error: windows::core::Error) -> io::Error {
        io::Error::other(error.to_string())
    }

    fn set_limits(job: HANDLE, flags: JOB_OBJECT_LIMIT) -> io::Result<()> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = flags;
        unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .unwrap_or(u32::MAX),
            )
            .map_err(as_io)
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::io;

    /// No tree container on this platform; `kill_on_drop` stays the only cleanup.
    pub(crate) struct Tree;

    impl Tree {
        pub(crate) fn prepare() -> io::Result<Self> {
            Err(io::Error::other("no process-tree support on this platform"))
        }

        pub(crate) fn attach(&mut self, _: &tokio::process::Child) -> io::Result<()> {
            Err(io::Error::other("no process-tree support on this platform"))
        }
    }

    impl super::KillTree for Tree {
        fn kill(&mut self) {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Fake {
        kills: Arc<AtomicUsize>,
        disarms: Arc<AtomicUsize>,
    }

    impl KillTree for Fake {
        fn kill(&mut self) {
            self.kills.fetch_add(1, Ordering::SeqCst);
        }

        fn disarm(&mut self) {
            self.disarms.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn fake() -> (Fake, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let kills = Arc::new(AtomicUsize::new(0));
        let disarms = Arc::new(AtomicUsize::new(0));
        (
            Fake {
                kills: Arc::clone(&kills),
                disarms: Arc::clone(&disarms),
            },
            kills,
            disarms,
        )
    }

    #[test]
    fn a_dropped_guard_kills_its_tree() {
        let (fake, kills, _) = fake();
        {
            let _guard = ProcessTree::armed(fake);
        }
        assert_eq!(kills.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_disarmed_guard_leaves_the_tree_alone() {
        let (fake, kills, disarms) = fake();
        {
            let mut guard = ProcessTree::armed(fake);
            guard.disarm();
        }
        assert_eq!(disarms.load(Ordering::SeqCst), 1);
        assert_eq!(kills.load(Ordering::SeqCst), 0);
    }

    /// A real tree: the child starts a grandchild, the guard is dropped, and the grandchild
    /// must be gone. The child prints the grandchild's pid so the test can follow it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_guard_takes_the_grandchild_with_it() {
        use std::process::Stdio;

        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 60 & echo $!; wait")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut tree = ProcessTree::prepare().expect("prepare");
        let mut child = cmd.spawn().expect("spawn sh");
        tree.attach(&child).expect("attach");
        let stdout = child.stdout.take().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let line = lines
            .next_line()
            .await
            .expect("read the pid")
            .expect("a pid line");
        let pid: u64 = line.trim().parse().expect("pid");
        assert!(alive(pid), "the grandchild should be running");
        drop(tree);
        // Check before waiting: if the kill did nothing, `wait` would block on the 60 s
        // grandchild and the later check would pass trivially.
        let gone = wait_gone(pid);
        let _ = child.start_kill();
        let _ = child.wait().await;
        assert!(gone, "the grandchild survived the tree kill");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_dropped_guard_takes_the_grandchild_with_it() {
        use std::process::Stdio;

        use tokio::io::{AsyncBufReadExt, BufReader};

        let script = "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','60','127.0.0.1' \
                      -PassThru -WindowStyle Hidden; $p.Id; Wait-Process -Id $p.Id";
        let mut cmd = tokio::process::Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut tree = ProcessTree::prepare().expect("prepare");
        let mut child = cmd.spawn().expect("spawn powershell");
        tree.attach(&child).expect("attach");
        let stdout = child.stdout.take().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let line = lines
            .next_line()
            .await
            .expect("read the pid")
            .expect("a pid line");
        let pid: u64 = line.trim().parse().expect("pid");
        assert!(alive(pid), "the grandchild should be running");
        drop(tree);
        // Check before waiting, for the same reason as the Unix test.
        let gone = wait_gone(pid);
        let _ = child.start_kill();
        let _ = child.wait().await;
        assert!(gone, "the grandchild survived the tree kill");
    }

    #[cfg(unix)]
    fn alive(pid: u64) -> bool {
        #[cfg(target_os = "linux")]
        {
            // A killed but unreaped process is a zombie: it is dead even though kill(pid, 0)
            // still answers. Init reaps it; the test must not wait for that.
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some((_, rest)) = stat.rsplit_once(')') else {
                return false;
            };
            !rest.trim_start().starts_with('Z')
        }
        #[cfg(not(target_os = "linux"))]
        {
            i32::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) == 0 })
        }
    }

    #[cfg(windows)]
    fn alive(pid: u64) -> bool {
        use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        let Ok(pid) = u32::try_from(pid) else {
            return false;
        };
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
                return false;
            };
            if handle.is_invalid() {
                return false;
            }
            let state = WaitForSingleObject(handle, 0);
            let _ = CloseHandle(handle);
            state == WAIT_TIMEOUT
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn alive(_: u64) -> bool {
        false
    }

    fn wait_gone(pid: u64) -> bool {
        for _ in 0..40 {
            if !alive(pid) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        false
    }
}
