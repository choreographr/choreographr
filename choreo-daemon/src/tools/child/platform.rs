//! Spawning a tool child so its whole process tree can be stopped, and
//! signalling that tree.
//!
//! Two properties have to hold together, and both are established at spawn time
//! rather than at kill time:
//!
//! - **The child leads its own process group.** [`setup_child`] puts it there
//!   before exec (`process_group(0)` on Unix), so a group signal addresses the
//!   child's descendants and never the daemon's own group. Killing a group is
//!   only correct for a child that *is* that group's leader, which is why the
//!   spawn lives here and [`run_child`](super::run_child) refuses a
//!   pre-configured `Command`.
//! - **The child's identity is pinned.** Linux opens a pidfd for the child, so a
//!   signal can prove the pid still names *this* process before it fires; the
//!   other Unix platforms re-prove group leadership (`getpgid(pid) == pid`) at
//!   each signal instead. Windows assigns the child to a Job Object, which is the
//!   tree-kill switch there — it has no process groups to put the child in.
//!
//! # Orphan safety
//!
//! Linux arms `PR_SET_PDEATHSIG(SIGTERM)` in the pre-exec hook, so a daemon that
//! dies — even by `SIGKILL` — takes its running tool children with it. The signal
//! fires when the **thread that created the child** exits, which is safe here
//! precisely because [`run_child`](super::run_child) blocks on that thread until
//! the child is reaped. Non-Linux Unix has no equivalent (`procctl` exists on
//! FreeBSD, but there is no portable one), so a daemon killed outright there
//! still orphans a running tree; the process-group kill covers the ordinary stop
//! paths. Windows is covered by the Job Object's `KILL_ON_JOB_CLOSE`.

use super::{Kill, Reaper};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::process::{Child, Command};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(unix)]
use tracing::debug;
// `warn` fires only from the pidfd branch and `trace` only from `open_pidfd`, so
// both are Linux-only; gating the imports keeps every other target's build
// warning-free.
#[cfg(target_os = "linux")]
use tracing::{trace, warn};

/// Apply the child-process hardening every spawn gets: env sanitization,
/// process-group isolation, and (on Linux) the parent-death signal.
///
/// Called by [`run_child`](super::run_child) and nowhere else: the group kill is
/// only safe for a child this module made a group leader, so a caller must not
/// apply half of it around a spawn of its own.
///
/// Resource limits and path confinement are deliberately not applied here: the
/// confinement boundary is meant to be an OS-level sandbox (Landlock on Linux,
/// Seatbelt on macOS), which is not in force yet (see README → Future
/// Functionality → Sandboxing), so a spawned child is currently bounded only by
/// its budget and the output cap.
pub(super) fn setup_child(cmd: &mut Command) {
    // The canonical list lives in `choreo-sanitize`, which the MCP stdio child
    // strips through the same function — one list, so the two spawn paths cannot
    // drift on which variables are an injection vector.
    choreo_sanitize::child_env::strip_injection_env(cmd);
    // Put the child in its own process group (pgid == child pid) so a stop can
    // kill the entire tree via killpg(2) instead of only the direct child.
    // Without this, a stop on `fish -c "sleep 10"` SIGKILLs the fish wrapper but
    // leaves the orphaned `sleep` grandchild holding the stdout/stderr pipes —
    // the tool then blocks until the grandchild exits on its own. `process_group(0)`
    // is a safe API (the child calls setpgid(0, 0) before exec), so no `unsafe`
    // / pre_exec hook is needed for it.
    //
    // Windows has no process groups to put the child in; tree isolation there is
    // a Job Object (`ChildJob`), created after spawn because
    // `std::process::Command` has no pre-exec hook on Windows.
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(target_os = "linux")]
    arm_parent_death_signal(cmd);
}

/// Arm `PR_SET_PDEATHSIG(SIGTERM)` in the child, so a daemon that dies takes its
/// running tool children with it — the Unix counterpart of the Windows Job
/// Object's `KILL_ON_JOB_CLOSE`.
///
/// The kernel semantics that matter here: the signal is delivered when the
/// **thread that created the child** exits, not when the process does. That is
/// safe in this crate because [`run_child`](super::run_child) blocks on the
/// spawning thread until the child is reaped, so the spawning thread outlives the
/// child by construction; a thread that spawned and walked away would instead
/// kill a child it no longer watches.
///
/// The parent can already be gone by the time the child arms the signal, and a
/// signal armed after the parent died never fires. So the child re-reads
/// `getppid()` after arming and terminates itself when it no longer names the
/// process that spawned it.
#[cfg(target_os = "linux")]
fn arm_parent_death_signal(cmd: &mut Command) {
    let parent = rustix::process::getpid();
    // SAFETY: this closure runs in the child between `fork` and `exec`, so it
    // may only make async-signal-safe calls and must not allocate beyond what
    // its error path already did. `prctl(2)`, `getppid(2)`, and `kill(2)` are
    // all on that list, and rustix's wrappers are those syscalls directly; the
    // closure captures only a `Pid` (a `u32` newtype).
    unsafe {
        cmd.pre_exec(move || {
            use rustix::process::Signal;
            rustix::process::set_parent_process_death_signal(Some(Signal::TERM))
                .map_err(std::io::Error::from)?;
            if rustix::process::getppid() != Some(parent) {
                // The parent died in the fork→prctl window. Raising the very
                // signal the kernel would have delivered keeps one code path for
                // "my parent is gone"; the disposition is the default one, so
                // this ends the child.
                let _ = rustix::process::kill_process(rustix::process::getpid(), Signal::TERM);
            }
            Ok(())
        });
    }
}

/// Open a pidfd pinning `pid`, so a later stop can prove the PID still refers to
/// the child we spawned (see [`signal_child_tree`]). Linux-only (pidfd(2),
/// available since kernel 5.3); returns `None` when the syscall is unavailable
/// (older kernel, seccomp policy) or the child has already exited — callers then
/// fall back to the PID-based path.
#[cfg(unix)]
#[cfg(target_os = "linux")]
fn open_pidfd(pid: u32) -> Option<OwnedFd> {
    // rustix wraps pidfd_open(2) (flags must be empty) and returns the fd as an
    // OwnedFd, so it is closed automatically when the isolation handle is
    // dropped. `Pid::from_raw` yields None only for pid 0, which child.id()
    // never produces — kept defensive rather than unwrapping.
    // u32→i32 pid: pids live in the positive i32 range by kernel ABI.
    #[expect(clippy::cast_possible_wrap)]
    let pid = rustix::process::Pid::from_raw(pid as i32)?;
    match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
        Ok(fd) => Some(fd),
        Err(e) => {
            // Expected on kernels < 5.3 and under pidfd-blocking seccomp
            // policies, and in a narrow race where the child already exited
            // (ESRCH). Stops then degrade to the leader-checked PID path — that
            // is by design, so trace (not warn) keeps the common case quiet.
            trace!(
                pid = pid.as_raw_pid(),
                error = %e,
                "pidfd_open unavailable; stops fall back to PID-based killpg"
            );
            None
        }
    }
}

/// Non-Linux Unix platforms have no pidfd(2); stops stay PID-based there.
/// Windows is excluded entirely — it has no pidfd and no PID-based killpg either
/// (tree stops go through the Job Object, see [`ChildJob`]).
#[cfg(unix)]
#[cfg(not(target_os = "linux"))]
fn open_pidfd(_pid: u32) -> Option<OwnedFd> {
    None
}

/// Signal a spawned child's whole process group, so descendants (e.g. a shell's
/// `sleep`) are reaped too.
///
/// When a pidfd pins the child's identity (Linux), `pidfd_send_signal` is used
/// first: a successful signal proves the PID has not been recycled onto an
/// unrelated process, so the subsequent `killpg(pid)` sweep targets the right
/// group. If the pinned signal fails with `ESRCH` the child finished on its own
/// and nothing is reported as signalled; any *other* failure (e.g.
/// EPERM/EINVAL/ENOSYS under seccomp) falls through to the leader-checked
/// PID-based path below rather than giving up on the stop — the pidfd still pins
/// the identity, so the fallback remains safe.
///
/// Without a pidfd (macOS, or pidfd unavailable), `killpg(pid)` is only attempted
/// when the child is confirmed to be its group's leader
/// (`getpgid(pid) == pid`). That confirmation is what makes the syscall safe:
/// when the child is *not* a leader — the caller spawned without
/// [`setup_child`], or the stop landed in the fork→setpgid window —
/// `killpg(pid)` would signal whatever process group happens to have that id
/// (normally ESRCH, but a recycled PID could collide with an orphaned group id
/// and take down an unrelated tree). Non-leaders fall straight back to a direct
/// signal to the child itself.
///
/// The check also makes the graceful escalation safe: `SIGTERM` is followed by a
/// `SIGKILL` some time later, by which point the leader may have exited and its
/// group id begun to age. Re-proving leadership (or, on Linux, the pidfd) before
/// that `SIGKILL` keeps a survivor from being reached through a reused id — such
/// a survivor is left orphaned instead, which is the safe side of that trade.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), expect(unused_variables))]
fn signal_child_tree(pid: u32, pidfd: Option<&OwnedFd>, signal: rustix::process::Signal) -> bool {
    // `child.id()` is never 0, but rustix's `Pid::from_raw` returns an `Option`
    // and production code must not unwrap — keep the conversion defensive rather
    // than assuming.
    // u32→i32 pid: pids live in the positive i32 range by kernel ABI.
    #[expect(clippy::cast_possible_wrap)]
    let Some(pid) = rustix::process::Pid::from_raw(pid as i32) else {
        debug!(raw_pid = pid, "refusing to signal pid 0");
        return false;
    };

    // Pinned-identity path — reachable only on Linux, where `open_pidfd` can
    // return `Some`.
    #[cfg(target_os = "linux")]
    if let Some(fd) = pidfd {
        // rustix::process::pidfd_send_signal fails with `Errno::SRCH` (ESRCH)
        // when the pinned process has exited — the property used to detect the
        // child finished on its own. A PID recycled onto an unrelated process
        // can never satisfy this, because the fd pins the original identity.
        match rustix::process::pidfd_send_signal(fd, signal) {
            Ok(()) => {
                // Signal the leader through the pinned fd, then sweep the rest
                // of the group by pgid (== pid, since setup_child made the child
                // a leader). The group signal is best-effort: if the leader was
                // the only member the group is already gone and it returns ESRCH
                // harmlessly.
                let _ = rustix::process::kill_process_group(pid, signal);
                return true;
            }
            Err(rustix::io::Errno::SRCH) => {
                // The pinned process exited on its own before the stop landed —
                // nothing to signal, so report "not signalled".
                debug!(
                    pid = pid.as_raw_pid(),
                    "pidfd_send_signal: child already exited on its own"
                );
                return false;
            }
            Err(e) => {
                // Non-ESRCH failure: don't give up on the stop. Fall through to
                // the leader-checked killpg below; the pidfd still pins the
                // identity, so the PID-based signal cannot be redirected at a
                // recycled process.
                warn!(
                    pid = pid.as_raw_pid(),
                    error = %e,
                    "pidfd_send_signal failed; falling back to leader-checked killpg"
                );
            }
        }
    }

    // Legacy PID-based path (non-Linux, pidfd unavailable, or the pinned signal
    // failed with a non-ESRCH error above).
    //
    // True only while the child lives as its group's leader. Once it has exited
    // (even unreaped) getpgid can still succeed — matching kill(2), which also
    // "succeeds" on zombies — so the reported flag stays accurate for the narrow
    // finish-vs-stop race exactly as before.
    let is_group_leader = rustix::process::getpgid(Some(pid)).is_ok_and(|pgid| pgid == pid);
    if is_group_leader && rustix::process::kill_process_group(pid, signal).is_ok() {
        return true;
    }
    rustix::process::kill_process(pid, signal).is_ok()
}

/// Windows process-tree isolation: the child is assigned to a Job Object so a
/// stop (or the job handle dropping) can terminate the whole tree — the
/// equivalent of Unix process-group killpg(2). JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
/// ensures descendants cannot outlive the daemon's watch over them.
///
/// A HANDLE is an index into the kernel handle table, not a pointer into our
/// address space: the Job Object it names lives in kernel memory and every
/// operation on it (Assign/Terminate/Close) is thread-safe kernel-side. Sharing
/// the handle (via `Arc<ChildJob>`) is therefore sound; the `unsafe impl`s only
/// let the value cross thread boundaries — the handle itself is closed exactly
/// once, by `Drop` on the last owner. (Fifth sanctioned shared-state exception —
/// see AGENTS.md.)
#[cfg(windows)]
pub(super) struct ChildJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for ChildJob {}
#[cfg(windows)]
unsafe impl Sync for ChildJob {}

#[cfg(windows)]
impl ChildJob {
    /// Create a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assign
    /// `child` to it. The limit makes the job a process-tree kill switch: when
    /// the last job handle closes (or `terminate` is called), every process in
    /// the job is terminated — so a grandchild that inherited the pipes cannot
    /// outlive the daemon's watch over them.
    fn assign(child: &std::process::Child) -> std::io::Result<Self> {
        // SAFETY: four kernel32 FFI calls with well-formed arguments.
        // `CreateJobObjectW` with null attributes/name creates an anonymous
        // job (returns NULL on failure). `info` is a zeroed
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION (Default::default()) whose only
        // changed field enables KILL_ON_JOB_CLOSE; the length passed to
        // SetInformationJobObject matches the struct. `child.as_raw_handle()`
        // is the live process handle std keeps for the child, valid until
        // `child` is dropped. Every failure path closes the job handle before
        // returning, so no handle leaks.
        unsafe {
            let job = windows_sys::Win32::System::JobObjects::CreateJobObjectW(
                std::ptr::null(),
                std::ptr::null(),
            );
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let mut info: windows_sys::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                Default::default();
            info.BasicLimitInformation.LimitFlags =
                windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if windows_sys::Win32::System::JobObjects::SetInformationJobObject(
                job,
                windows_sys::Win32::System::JobObjects::JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<
                    windows_sys::Win32::System::JobObjects::JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                >() as u32,
            ) == 0
            {
                let err = std::io::Error::last_os_error();
                windows_sys::Win32::Foundation::CloseHandle(job);
                return Err(err);
            }
            if windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                job,
                child.as_raw_handle(),
            ) == 0
            {
                let err = std::io::Error::last_os_error();
                windows_sys::Win32::Foundation::CloseHandle(job);
                return Err(err);
            }
            Ok(ChildJob(job))
        }
    }

    /// Terminate every process in the job. Returns `true` on success (the API
    /// returns nonzero even when the job already has no processes).
    ///
    /// This is the unconditional force-EOF/teardown variant — it is used on
    /// paths where the direct child is already known to be reaped (wedged
    /// drains, `wait`-failure teardown). The stop path uses the aliveness-gated
    /// [`ProcessIsAlive`] wrapper instead so a child that finished on its own is
    /// not misreported as killed.
    pub(super) fn terminate(&self) -> bool {
        // SAFETY: `self.0` is a valid job handle created by `assign`; it is
        // still open (Drop has not run) because `&self` borrows it.
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) != 0 }
    }
}

#[cfg(windows)]
impl Drop for ChildJob {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid open job handle and this is the unique
        // CloseHandle for it (ChildJob has no Clone, so the handle cannot be
        // double-closed). KILL_ON_JOB_CLOSE then reaps any process still in
        // the job — the whole tree — when the last handle closes.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// A copy of the direct child's process handle used to probe whether it is still
/// running. `WaitForSingleObject` with a zero timeout is the standard
/// non-blocking aliveness check; the handle is a copy of the std `Child`'s handle
/// and stays valid until the `Child` is dropped. Only the hard-stop probe uses it,
/// and that probe runs while the completion arm has provably not reported, so the
/// reaper thread still owns the `Child` and its handle is open.
#[cfg(windows)]
struct ProcessIsAlive(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for ProcessIsAlive {}

#[cfg(windows)]
impl ProcessIsAlive {
    fn from_child(child: &std::process::Child) -> Self {
        Self(child.as_raw_handle())
    }

    /// True while the process has not exited. `WaitForSingleObject(0)` returns
    /// WAIT_TIMEOUT (0x102) while the process runs and WAIT_OBJECT_0 once it has
    /// exited; the zero timeout never blocks.
    fn is_running(&self) -> bool {
        // `WaitForSingleObject` with a zero timeout is the standard non-blocking
        // "has this process exited?" probe. windows_sys's `Threading` module
        // DOES carry it (windows_link! wires the kernel32.dll import — there is
        // no need for a hand-rolled `#[link]` extern; a hand-declared
        // `wait_for_single_object` renamed the real export and failed MSVC
        // linking with LNK2019 `__imp_wait_for_single_object`).
        // SAFETY: `self.0` is a valid open process handle (a copy of the std
        // Child's handle) and the call is non-blocking (zero timeout).
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(self.0, 0)
                == windows_sys::Win32::Foundation::WAIT_TIMEOUT
        }
    }
}

/// The platform handles that make one spawned child's whole tree killable
/// without ever signalling a recycled pid.
pub(super) struct Isolation {
    /// The direct child's pid, which is also its process-group id: [`setup_child`]
    /// makes every child a group leader.
    pid: u32,
    /// Linux: an fd pinning the child's identity, so a kill can prove the pid
    /// still names *this* process (see [`signal_child_tree`]).
    #[cfg(unix)]
    pidfd: Option<OwnedFd>,
    /// Windows: the Job Object that is the tree-kill switch.
    #[cfg(windows)]
    job: Arc<ChildJob>,
    /// Windows: a copy of the child's process handle, so a kill can tell "still
    /// running" from "already exited" — the Unix pidfd/ESRCH check's analogue.
    #[cfg(windows)]
    proc: ProcessIsAlive,
}

impl Isolation {
    /// Unix: pin the child's identity with a pidfd when the kernel has one.
    #[cfg(unix)]
    pub(super) fn unix(child: &mut Child) -> Self {
        let pid = child.id();
        Self {
            pid,
            pidfd: open_pidfd(pid),
        }
    }

    /// Windows: create the Job Object and assign the child before it can run
    /// ungoverned. `Command` has no pre-exec hook on Windows, so the job is
    /// created after the spawn and there is a narrow window in which the child
    /// is ungoverned; an assignment failure reaps the child before propagating.
    #[cfg(windows)]
    pub(super) fn windows(child: &mut Child) -> std::io::Result<Self> {
        match ChildJob::assign(child) {
            Ok(job) => Ok(Self {
                pid: child.id(),
                job: Arc::new(job),
                proc: ProcessIsAlive::from_child(child),
            }),
            Err(e) => {
                // Assignment failure leaves a live child running with no kill
                // switch; reap it before propagating the error.
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    /// The direct child's pid.
    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    /// Signal the whole tree (Unix).
    #[cfg(unix)]
    fn signal(&self, signal: rustix::process::Signal) -> bool {
        signal_child_tree(self.pid, self.pidfd.as_ref(), signal)
    }

    /// Terminate every process in the job, gated on the child still running so a
    /// kill that lands after the child exited is not misreported as one
    /// (Windows).
    #[cfg(windows)]
    fn terminate(&self) -> bool {
        self.proc.is_running() && self.job.terminate()
    }

    /// The Job Object bounding this child's tree — the teardown handle the pipe
    /// drains need to force EOF on Windows (see [`drain`](super::drain)). The
    /// fields stay private: the job is handed out by reference, never reached
    /// into.
    #[cfg(windows)]
    pub(super) fn job(&self) -> &ChildJob {
        self.job.as_ref()
    }
}

/// Stop the child's tree with `kill`, reporting whether a signal actually
/// landed. `false` means the leader was already gone, so nothing was signalled
/// (and nothing may be reported as killed).
#[cfg(unix)]
pub(super) fn stop_tree(isolation: &Isolation, kill: Kill, reaper: &mut Reaper) -> bool {
    use rustix::process::Signal;
    match kill {
        Kill::Hard => isolation.signal(Signal::KILL),
        Kill::Graceful { grace } => {
            // The first signal is gated on the leader too: a leader that has
            // already exited means there is no tree left that we may safely
            // address by its group id.
            if !isolation.signal(Signal::TERM) {
                return false;
            }
            // Give the tree its grace, ending it early when the child is reaped
            // inside it, then escalate. `signal` re-checks leadership (and, on
            // Linux, the pidfd) first, so a leader that exited during the grace
            // cannot have its group id reused under the SIGKILL.
            let _ = reaper.wait_within(grace);
            let _ = isolation.signal(Signal::KILL);
            true
        }
    }
}

/// Windows twin of the Unix [`stop_tree`]. A Job Object has no group signal to
/// send, so `SIGTERM` degrades to `TerminateJobObject` after the grace: the
/// grace is time for the child to finish on its own, not a signal it can react
/// to. (`GenerateConsoleCtrlEvent` addresses a console process group, not the
/// job that already covers the tree, so it would add a code path that reaches
/// nothing.)
#[cfg(windows)]
pub(super) fn stop_tree(isolation: &Isolation, kill: Kill, reaper: &mut Reaper) -> bool {
    match kill {
        Kill::Hard => isolation.terminate(),
        Kill::Graceful { grace } => {
            let _ = reaper.wait_within(grace);
            // Terminating a job that no longer holds a process still succeeds, so
            // this needs no aliveness probe — and skipping it matters, because the
            // probe's handle copy is only valid while the reaper still owns the
            // `Child`, which the grace may just have ended.
            isolation.job.terminate()
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    #[cfg(target_os = "linux")]
    use std::sync::mpsc;

    /// Reap a spawned test child on any exit path — including a panicking
    /// assertion. `setup_child` deliberately places children in their own process
    /// group, which also puts them *outside* the test runner's cleanup scope: a
    /// leaked busy-loop `sh` would otherwise spin at 100% CPU forever (and
    /// nextest cannot reach it because it lives in a different group).
    struct ReapOnDrop(Child);

    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // ── spawn hardening ──────────────────────────────────────────────────

    #[test]
    #[cfg(unix)]
    fn setup_child_places_child_in_its_own_process_group() {
        // `sh -c 'echo $$; …'` reports its own PID, then busy-spins forever so
        // the parent can inspect the process group before killing it.
        // Deterministic — no sleeps. Without `process_group(0)`, the child
        // inherits the parent's group (pgid == parent pid) and the assertion
        // fails; the own-group property is what lets a stop reap grandchildren
        // via killpg(2).
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo $$; while :; do :; done"])
            .stdout(Stdio::piped());
        setup_child(&mut cmd);

        let mut child = cmd.spawn().expect("spawn child");
        let stdout = child.stdout.take().expect("take stdout");
        // Ensure the busy-loop child is killed even if an assertion below
        // panics — it lives in its own group, so nothing else can clean it up.
        let _reap = ReapOnDrop(child);

        let mut reader = BufReader::new(stdout);
        let mut pid_line = String::new();
        reader.read_line(&mut pid_line).expect("read child pid");
        let child_pid = pid_line.trim().parse::<i32>().expect("parse child pid");

        let pgid = rustix::process::getpgid(Some(
            rustix::process::Pid::from_raw(child_pid).expect("parsed child pid is nonzero"),
        ))
        .expect("getpgid on live child");
        assert_eq!(
            pgid.as_raw_pid(),
            child_pid,
            "child must be leader of its own process group"
        );
    }

    /// The parent-death signal must end a child whose spawning thread exits while
    /// the daemon lives on — the Unix counterpart of the Windows Job Object's
    /// `KILL_ON_JOB_CLOSE`, and the reason a daemon crash cannot leave a build
    /// running forever.
    #[test]
    #[cfg(target_os = "linux")]
    fn pdeathsig_terminates_the_child_when_its_spawning_thread_exits() {
        use std::os::unix::process::ExitStatusExt as _;

        let (child_tx, child_rx) = mpsc::channel::<Child>();
        let spawner = std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("sh");
            // The child prints one line AFTER exec, which proves the pre-exec
            // hook ran and the signal is armed, then blocks. `exec sleep` keeps
            // the armed signal on the same process, whose default disposition
            // ends it.
            cmd.args(["-c", "echo armed; exec sleep 5"])
                .stdout(Stdio::piped());
            setup_child(&mut cmd);
            let mut child = cmd.spawn().expect("spawn child");
            let stdout = child.stdout.take().expect("take stdout");
            let mut line = String::new();
            BufReader::new(stdout)
                .read_line(&mut line)
                .expect("read the child's readiness line");
            assert_eq!(line.trim(), "armed");
            // Hand the child over and exit: the armed signal fires on THIS
            // thread's exit, which is the property under test. The wait below
            // doubles as the rendezvous (it cannot return until the signal has
            // been delivered), so no timing assumption is involved.
            child_tx.send(child).expect("hand the child to the test");
        });

        let child = child_rx.recv().expect("the spawner hands over the child");
        let mut reap = ReapOnDrop(child);
        let status = reap.0.wait().expect("wait for the child");
        spawner.join().expect("spawner thread");
        assert_eq!(
            status.signal(),
            Some(rustix::process::Signal::TERM.as_raw()),
            "the child must have been terminated by SIGTERM, not left to finish: {status:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn signal_child_tree_falls_back_to_direct_signal_when_not_group_leader() {
        // Without setup_child the child shares our process group, so it is not a
        // group leader and `signal_child_tree` must skip killpg (there is no
        // group to target by this pid — and a recycled PID could otherwise
        // collide with an orphaned group id and signal an unrelated tree) and
        // reach the child via the direct-signal fallback instead. `exec` ensures
        // the shell replaces itself with `sleep`, so no orphan grandchild can
        // outlive the direct kill. Guards the fallback branch against silently
        // becoming dead code.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        let child = cmd.spawn().expect("spawn child");
        let pid = child.id();
        let mut reap = ReapOnDrop(child);

        assert!(
            signal_child_tree(pid, None, rustix::process::Signal::KILL),
            "the direct-signal fallback must reach a non-leader child"
        );
        // The child must have been SIGKILLed, not exited cleanly.
        assert!(!reap.0.wait().expect("wait on killed child").success());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn signal_child_tree_kills_group_through_pinned_pidfd() {
        // With a pidfd pinning the child's identity, the signal must reach the
        // leader through `pidfd_send_signal` and then sweep the group. Guards the
        // Linux-only pidfd branch against silently becoming dead code.
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 30"]).stdout(Stdio::piped());
        setup_child(&mut cmd);
        let child = cmd.spawn().expect("spawn child");
        let pid = child.id();
        // Wrap the child before the pidfd-unavailable early return below so it is
        // always reaped (a `sleep 30` would otherwise linger until the test
        // process exits).
        let mut reap = ReapOnDrop(child);
        // pidfd_open can be unavailable (kernel < 5.3, seccomp policy) even
        // though the child is alive; production degrades to the PID-based path in
        // exactly that case, so the test skips rather than failing.
        let Some(pidfd) = open_pidfd(pid) else {
            eprintln!("pidfd_open unavailable; skipping pinned-pidfd test");
            return;
        };

        assert!(
            signal_child_tree(pid, Some(&pidfd), rustix::process::Signal::KILL),
            "the pinned pidfd must reach a leader child"
        );
        // The child must have been SIGKILLed, not exited cleanly.
        assert!(!reap.0.wait().expect("wait on killed child").success());
    }
}
