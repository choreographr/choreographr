//! Spawning a tool child so its whole process tree can be stopped, and
//! signalling that tree.
//!
//! Three properties have to hold together, and all are established at spawn time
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
//! - **The child's pid outlives the stop.** On Unix the process-group id a stop
//!   signals is the leader's pid, so [`await_child_exit`] waits for the child to
//!   terminate *without* reaping it: the leader stays a waitable zombie, and the
//!   id stays allocated, until the escalation has swept the group (see
//!   [`Reaper`](super::Reaper)).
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

use super::{Kill, Reaper, Stopped};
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
// `trace` fires only from `open_pidfd`, so it is Linux-only; gating the import
// keeps every other target's build warning-free.
#[cfg(target_os = "linux")]
use tracing::trace;

/// A raw pid as rustix's `Pid`, the conversion every process-control call here
/// needs.
///
/// A pid is never 0 in practice, but `Pid::from_raw` returns an `Option` and
/// production code must not unwrap, so the conversion stays defensive rather than
/// assuming every raw value names a process.
#[cfg(unix)]
fn pid_of(raw: u32) -> Option<rustix::process::Pid> {
    // u32→i32 pid: pids live in the positive i32 range by kernel ABI.
    #[expect(clippy::cast_possible_wrap)]
    let pid = rustix::process::Pid::from_raw(raw as i32);
    pid
}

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
pub fn setup_child(cmd: &mut Command) {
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
/// `getppid()` after arming and, when it no longer names the process that spawned
/// it, ends itself with `SIGKILL` — the one signal whose disposition nothing
/// inherited can change.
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
                // The parent died in the fork→prctl window, so the signal armed
                // just above will never fire and this re-check is the only thing
                // that can end the child. It ends it with `SIGKILL` rather than
                // the `SIGTERM` the kernel would have delivered, because a
                // child's signal dispositions are inherited across `fork` and
                // only reset at `exec`: a `SIGTERM` raised here runs whatever
                // handler the daemon installed (or is ignored outright), and the
                // child then carries on to `exec` with no parent at all.
                // `SIGKILL` is the one signal with no disposition to inherit —
                // the kernel refuses to let it be caught, ignored, or blocked —
                // so this terminates the child unconditionally.
                let _ = rustix::process::kill_process(rustix::process::getpid(), Signal::KILL);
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
pub fn open_pidfd(pid: u32) -> Option<OwnedFd> {
    // rustix wraps pidfd_open(2) (flags must be empty) and returns the fd as an
    // OwnedFd, so it is closed automatically when the isolation handle is
    // dropped.
    let pid = pid_of(pid)?;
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
pub fn open_pidfd(_pid: u32) -> Option<OwnedFd> {
    None
}

/// Block until `pid` has terminated, leaving it in a **waitable** (zombie) state
/// on the platforms that can — the property the graceful escalation depends on.
///
/// `waitid(2)` with `WEXITED | WNOWAIT` separates "the child has terminated" from
/// "the child has been reaped", and reaping is what releases the pid. `WNOWAIT`
/// is load-bearing on both counts: it is what leaves the child in a waitable state
/// for the reaper's second phase, and it is what keeps the pid allocated.
/// Releasing the pid early is what breaks the stop: the pid *is* the process-group
/// id, so a reaped leader leaves the escalation either addressing a group id that
/// may already be reused (the leader-checked path) or holding a pidfd that answers
/// `ESRCH` (the pinned path) — and the grandchild that ignored the `SIGTERM`, the
/// one the escalation exists for, survives. So phase one only *observes* the exit;
/// the reap happens once the tree has been signalled (see
/// [`Reaper`](super::Reaper)).
///
/// `EINTR` is retried: rustix does not auto-retry it, and a signal arriving while
/// the daemon waits must not be mistaken for the child's exit. A child stuck in
/// uninterruptible sleep is the one case that outlasts this hold: no signal is
/// delivered until the kernel lets it run, so the wait lasts until then.
#[cfg(all(unix, not(any(target_os = "openbsd", target_os = "redox"))))]
pub(super) fn await_child_exit(pid: u32, _child: &mut Child) -> std::io::Result<()> {
    let Some(pid) = pid_of(pid) else {
        return Err(std::io::Error::other("refusing to wait on pid 0"));
    };
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => return Ok(()),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// Targets with no `waitid(2)` (OpenBSD, Redox) cannot observe the exit without
/// reaping it, so the wait *is* phase one. std caches the status on the `Child`,
/// so the phase-two `wait` returns it without another syscall; what those
/// targets lose is only the pinned group id across a graceful grace.
#[cfg(all(unix, any(target_os = "openbsd", target_os = "redox")))]
pub(super) fn await_child_exit(_pid: u32, child: &mut Child) -> std::io::Result<()> {
    child.wait().map(|_| ())
}

/// Windows has no pid to pin (a Job Object is the tree kill), so phase one is the
/// wait itself; std caches the status for the phase-two `wait`.
#[cfg(windows)]
pub(super) fn await_child_exit(_pid: u32, child: &mut Child) -> std::io::Result<()> {
    child.wait().map(|_| ())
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
/// The re-checks are what make the graceful escalation safe *and* effective. The
/// `SIGKILL` comes some time after the `SIGTERM`, by which point the leader may
/// have exited; the reaper therefore holds it in a waitable state instead of
/// reaping it (see `await_child_exit`), so its pid — hence its group id — is
/// still allocated, `getpgid` still answers with it, and the sweep reaches the
/// descendants that ignored the `SIGTERM`. Reaping the leader first would free
/// that id and the pinned signal would answer `ESRCH`, skipping the `killpg`
/// entirely.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), expect(unused_variables))]
pub fn signal_child_tree(
    pid: u32,
    pidfd: Option<&OwnedFd>,
    signal: rustix::process::Signal,
) -> bool {
    let Some(pid) = pid_of(pid) else {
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
                // Defensive: the pinned process has already been reaped, so the
                // pid names nothing we may address a tree by. Normal flow cannot
                // reach this — the reaper keeps the leader waitable until the
                // stop has been signalled — so it is reached only if a stop races
                // a reap that had already been released. Nothing to signal, so
                // report "not signalled".
                debug!(
                    pid = pid.as_raw_pid(),
                    "pidfd_send_signal: child already exited and was reaped"
                );
                return false;
            }
            Err(e) => {
                // Non-ESRCH failure: don't give up on the stop. The cases that
                // reach here are mundane, not alarming: a kernel refusing a
                // signal to a task that is already exiting answers EINVAL (a
                // normal sub-millisecond race with the child's own exit), and
                // EPERM or ENOSYS (a seccomp policy hiding the syscall) are the
                // other shapes. Whatever the errno, the fallback below is safe:
                // it is leader-checked, and the pidfd still pins the identity,
                // so the PID-based signal cannot be redirected at a recycled
                // process. Debug rather than warn, following `open_pidfd`'s
                // treatment of its own expected-unavailable path.
                debug!(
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
    // the reaper holds it waitable, so `getpgid` still succeeds and still answers
    // with its pid — which is exactly what keeps the escalation's group sweep
    // aimed at the tree rather than at a recycled id.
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

/// A **duplicated** copy of the direct child's process handle, used to probe
/// whether the child is still running. `WaitForSingleObject` with a zero timeout
/// is the standard non-blocking aliveness check.
///
/// The duplication is what makes the probe's lifetime independent of the std
/// `Child`. The reaper thread owns the `Child` and drops it — closing its handle
/// — the moment the wait returns, which can be between the stop decision and this
/// probe; `WaitForSingleObject` on a closed or recycled handle is undefined. So
/// the probe duplicates the handle at spawn time and closes *its own* copy on
/// drop, which answers "has this process exited?" for as long as the isolation
/// handle lives.
#[cfg(windows)]
struct ProcessIsAlive(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for ProcessIsAlive {}

#[cfg(windows)]
impl ProcessIsAlive {
    /// Duplicate `child`'s process handle so the probe outlives the `Child`.
    fn from_child(child: &std::process::Child) -> std::io::Result<Self> {
        use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        // Both the source and the target process are this one, so the duplicate
        // lands in this process's handle table; `DUPLICATE_SAME_ACCESS` copies the
        // access rights the std handle already has (what `WaitForSingleObject`
        // needs, and all it needs). `GetCurrentProcess` returns a pseudo-handle the
        // OS resolves, so it is never closed.
        let process = unsafe { GetCurrentProcess() };
        let mut probe = std::ptr::null_mut();
        // SAFETY: `process` is this process's own pseudo-handle, `child`'s raw
        // handle is a live process handle (std keeps it open until the `Child` is
        // dropped), `probe` is a valid out-pointer for one `HANDLE`, and the call
        // either writes a new handle there or fails and opens nothing.
        let opened = unsafe {
            DuplicateHandle(
                process,
                child.as_raw_handle(),
                process,
                &mut probe,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if opened == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(probe))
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
        // SAFETY: `self.0` is a valid open process handle — this type's own
        // duplicate, closed only by its `Drop` — and the call is non-blocking
        // (zero timeout).
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(self.0, 0)
                == windows_sys::Win32::Foundation::WAIT_TIMEOUT
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessIsAlive {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the duplicate this type opened and `ProcessIsAlive`
        // has no `Clone`, so this is its one CloseHandle.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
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
    pub(super) fn unix(child: &Child) -> Self {
        let pid = child.id();
        Self {
            pid,
            pidfd: open_pidfd(pid),
        }
    }

    /// Windows: create the Job Object and assign the child before it can run
    /// ungoverned. `Command` has no pre-exec hook on Windows, so the job is
    /// created after the spawn and there is a narrow window in which the child
    /// is ungoverned; a setup failure reaps the child before propagating.
    #[cfg(windows)]
    pub(super) fn windows(child: &mut Child) -> std::io::Result<Self> {
        match Self::govern(child) {
            Ok(isolation) => Ok(isolation),
            Err(e) => {
                // A child spawned without a kill switch is a process nothing can
                // bound: reap it before propagating the error. Any handle a
                // half-built isolation opened is closed by its own `Drop`.
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    /// Put the spawned child under the Job Object and open the aliveness probe.
    #[cfg(windows)]
    fn govern(child: &mut Child) -> std::io::Result<Self> {
        let job = Arc::new(ChildJob::assign(child)?);
        let proc = ProcessIsAlive::from_child(child)?;
        Ok(Self {
            pid: child.id(),
            job,
            proc,
        })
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
    /// (Windows). The probe owns its own duplicated handle, so asking it after the
    /// reaper has reaped the `Child` is safe.
    #[cfg(windows)]
    fn terminate(&self) -> bool {
        self.proc.is_running() && self.job.terminate()
    }

    /// The Job Object bounding this child's tree — the teardown handle the pipe
    /// drains need to force EOF on Windows (see [`drain`](super::drain)). The
    /// handle is shared, not borrowed: the drains hold their own share of it past
    /// the isolation's borrow, which is sound because every Job Object operation is
    /// thread-safe kernel-side (see [`ChildJob`]). The fields stay private, so the
    /// job is never reached into.
    #[cfg(windows)]
    pub(super) fn job(&self) -> Arc<ChildJob> {
        Arc::clone(&self.job)
    }
}

/// Stop the child's tree with `kill`, reporting what the attempt actually did
/// (see [`Stopped`]).
///
/// [`Stopped::Past`] does **not** clear the stop: it says only that no signal
/// reached the tree. The caller decided the stop before calling here, on a child
/// whose exit notice had not arrived, so the trigger beat the child's exit and
/// the stop is still reported — only the "killed the tree" log line is withheld,
/// because nothing was killed.
///
/// The grace between the `SIGTERM` and the `SIGKILL` waits for the child's exit
/// **notice**, not for its reap: the leader stays a waitable zombie, so its pid —
/// which is the process-group id the final sweep addresses — is still allocated
/// when the escalation runs. Reaping inside the grace would free that id, and on
/// Linux would also turn the pinned `pidfd_send_signal` into `ESRCH`, so the
/// `killpg` that exists to sweep a `SIGTERM`-ignoring grandchild would never run
/// at all.
#[cfg(unix)]
pub(super) fn stop_tree(isolation: &Isolation, kill: Kill, reaper: &mut Reaper) -> Stopped {
    use rustix::process::Signal;
    match kill {
        Kill::Hard => {
            if isolation.signal(Signal::KILL) {
                Stopped::Signalled
            } else {
                Stopped::Past
            }
        }
        Kill::Graceful { grace } => {
            // The first signal is gated on the leader too: a leader that has
            // already been reaped means there is no tree left that we may safely
            // address by its group id.
            if !isolation.signal(Signal::TERM) {
                return Stopped::Past;
            }
            // Give the tree its grace, ending it early once the child has
            // terminated, then sweep the group. The leader is still unreaped and
            // still its group's leader, so the pinned signal reaches it and the
            // `killpg` that follows reaches every descendant that ignored the
            // `SIGTERM`.
            let _ = reaper.wait_within(grace);
            let _ = isolation.signal(Signal::KILL);
            // Never `FinishedFirst`: the `SIGTERM` above went out before the
            // grace, so a child that exited during it was stopped by us.
            Stopped::Signalled
        }
    }
}

/// Windows twin of the Unix [`stop_tree`]. A Job Object has no group signal to
/// send, so `SIGTERM` degrades to `TerminateJobObject` after the grace: the
/// grace is time for the child to finish on its own, not a signal it can react
/// to. (`GenerateConsoleCtrlEvent` addresses a console process group, not the
/// job that already covers the tree, so it would add a code path that reaches
/// nothing.)
///
/// Because that grace is the one stop phase with nothing sent up front, a child
/// that finishes inside it is reported as [`Stopped::FinishedFirst`] rather than
/// as a kill: nothing was terminated while the child ran, so its output is a real
/// result. The Job Object is still terminated first, so descendants that inherited
/// the pipes reach EOF and the drains can complete.
#[cfg(windows)]
pub(super) fn stop_tree(isolation: &Isolation, kill: Kill, reaper: &mut Reaper) -> Stopped {
    match kill {
        Kill::Hard => {
            if isolation.terminate() {
                Stopped::Signalled
            } else {
                Stopped::Past
            }
        }
        Kill::Graceful { grace } => {
            if reaper.wait_within(grace) {
                // The child completed before anything was sent to it, so its real
                // result stands. Terminating the job is still what closes the
                // write-ends its descendants hold open.
                isolation.job.terminate();
                return Stopped::FinishedFirst;
            }
            // Terminating a job that no longer holds a process still succeeds, so
            // this needs no aliveness probe: the grace already waited out the
            // child, and the job covers whatever descendants it left.
            if isolation.job.terminate() {
                Stopped::Signalled
            } else {
                Stopped::Past
            }
        }
    }
}
