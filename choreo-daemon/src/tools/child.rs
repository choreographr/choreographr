//! The one way a tool spawns a subprocess, and the only place a tool's process
//! tree is killed.
//!
//! Everything here is about the *process*: the pre-exec hardening (`setup_child`:
//! env sanitization, process-group isolation, and `PR_SET_PDEATHSIG` on Linux),
//! the platform kill switches (a pidfd-pinned `killpg` on Unix, a Job Object on
//! Windows), the bounded pipe drains, and the stdout/stderr line merger. [`shell_util`](super::shell_util) keeps the shell
//! tool's own side — which binary to run, how a shell record is framed, and the
//! byte-cap reservation that keeps the streamed view and the recorded body
//! identical — and the shell spawn helpers there are thin wrappers over
//! [`run_child`].
//!
//! # The stop tri-state
//!
//! A run ends one of three ways, reported as `Option<Stop>`: `None` when the
//! child exited on its own (a real result, to be rendered as one),
//! `Some(Stop::TimedOut)` when the budget expired, and `Some(Stop::Cancelled)`
//! when the call's cancel signal fired. The three stay distinct because callers
//! render them differently, and because only a stop that actually landed is
//! reported at all: a child that finished in the same instant as its deadline
//! keeps its real result (see `watch`).
//!
//! # One wait, three arms
//!
//! [`run_child`] watches one child with a single `select_biased!` over three
//! arms — completion, then the cancel signal, then an exact timer for the
//! remaining budget. The completion arm is first because an already-reaped
//! child's real result must win: a deadline or a cancel landing at that instant
//! cannot turn a finished command into a stopped one. A **disconnected** cancel
//! channel is not a cancel (only a received `()` is), and a dead completion
//! channel is reported as a failed wait rather than waited on forever.
//!
//! # A cancelled call starts nothing
//!
//! The wait arms stop a child that is already running; they cannot stop a child
//! that does not exist yet. That gap matters because one call runs several
//! children in sequence (`run_riscv` formats, probes, then builds) and the call's
//! signal is a one-message queue: the child waiting when the cancel fires consumes
//! the message, so the next child would start with an empty queue and run to its
//! full budget on a call the dispatcher had already reported as cancelled.
//!
//! [`run_child`] therefore reads the signal's latch before it spawns anything and
//! refuses outright when the call is already cancelled (see
//! [`CancelSignal::is_cancelled`]). The two halves are complementary and leave no
//! window between them: [`CancelHandle::send`](super::cancel::CancelHandle::send)
//! latches *before* it sends, so a cancel that has happened is always visible to
//! the pre-spawn latch read, and a cancel that has not happened yet is delivered
//! to the wait through the channel.
//!
//! # The safety precondition: this module owns the spawn
//!
//! Killing a process group is only correct for a child that *is* that group's
//! leader, and that is a property of the spawn, not of the kill. [`run_child`]
//! therefore always applies `setup_child` itself and never accepts a `Command`
//! that was pre-configured around it: a child left in the daemon's own group
//! would make `killpg(child)` reach the daemon.
//!
//! # Kill policy
//!
//! [`KillPolicy`] splits the signal by *trigger*, not by tool. A cancel is a
//! request to stop now, so the tree gets `SIGTERM` and a short grace to flush;
//! a deadline that has already expired means the command ignored its budget, so
//! there is nothing left to be polite about and the tree gets `SIGKILL` at once.
//! A graceful escalation re-checks that the leader is still alive before the
//! `SIGKILL` (see `signal_child_tree`), so a leader that exited during the
//! grace cannot have its group id recycled under the signal.
//!
//! # Orphan safety
//!
//! Linux arms `PR_SET_PDEATHSIG(SIGTERM)` in the pre-exec hook, so a daemon that
//! dies — even by `SIGKILL` — takes its running tool children with it. The
//! signal fires when the **thread that created the child** exits, which is safe
//! here precisely because [`run_child`] blocks on that thread until the child is
//! reaped. Non-Linux Unix has no equivalent (`procctl` exists on FreeBSD, but
//! there is no portable one), so a daemon killed outright there still orphans a
//! running tree; the process-group kill covers the ordinary stop paths. Windows
//! is covered by the Job Object's `KILL_ON_JOB_CLOSE`.

use super::cancel::CancelSignal;
use super::shell_util::{RecordFraming, sanitize_env};
use super::{
    MAX_TOOL_OUTPUT_BYTES, STREAMING_CHANNEL_CAPACITY, ToolExecError, sanitize_transcript,
};
use choreo_sanitize::ByteBudget;
use crossbeam_channel::{Receiver, Sender};
use std::io::Read;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Output};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};
// Unix-only process-control primitives: `std::os::fd` and
// `std::os::unix::process` do not exist on Windows (the Windows analogues are
// `std::os::windows::io::AsRawHandle` plus the Job Object FFI, see `ChildJob`).
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::sync::Arc;
// `trace` is used only by the Linux-only `open_pidfd`; gating the import keeps
// the non-Linux build warning-free.
#[cfg(target_os = "linux")]
use tracing::trace;

/// Bounded wait used by the Unix pipe-drain helpers: `poll(2)` in 100ms slices
/// so a stop signal (sent once the direct child is reaped) is observed quickly.
/// See [`poll_readable`] for why the drain must be bounded.
#[cfg(unix)]
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a drain is given to deliver its completion message after the direct
/// child is reaped before the caller gives up on it. A healthy drain delivers in
/// microseconds-to-milliseconds (EOF follows the child's exit); the bound exists
/// only for the wedged case — a surviving grandchild that inherited a pipe
/// write-end. Deliberately generous (1s, not the 100ms poll slice) so a drain
/// that is merely slow to be scheduled — or still consuming a large buffered
/// output — is never mistaken for wedged.
///
/// What happens past the bound is platform-specific (see [`collect_capped_drain`]
/// / [`collect_line_drains`]): on Unix the handle is dropped to detach the
/// thread; on Windows the Job Object is terminated to force EOF (killing the
/// survivor — the only way to close the write-end a blocking read waits on),
/// then [`DRAIN_DETACH_GRACE`] is given for delivery.
const DRAIN_COMPLETION_GRACE: Duration = Duration::from_secs(1);

/// Bound for joining a thread after it has been given every chance to finish: a
/// Windows drain AFTER the Job Object was terminated to force EOF (terminating
/// the job closes every descendant's pipe write-end, so a blocked read unblocks
/// in microseconds; the grace covers the essentially-unreachable case where
/// termination fails), or the stream merger after both drains have disconnected
/// its merge channel (a stalled subscriber can keep it blocked in a send). Past
/// the bound the handle is dropped to detach the thread rather than hang the
/// tool.
const DRAIN_DETACH_GRACE: Duration = Duration::from_secs(5);

/// Maximum bytes buffered for an unterminated line before it is flushed forward
/// as a partial chunk. A pathological child that writes megabytes without ever
/// emitting a newline would otherwise grow `pending` without bound (two pipes ×
/// unbounded per-line buffers). Real-world lines are far smaller; the partial
/// chunks are concatenated back together downstream, so the byte stream is
/// unchanged — only the chunking differs.
const MAX_PENDING_LINE_BYTES: usize = 16 * 1024;

/// Why a child stopped.
///
/// Reported as `Option<Stop>` by [`run_child`]: `None` is a child that exited on
/// its own and must be rendered as a real result. `Finished` is the third value
/// a caller that carries a `Stop` by value needs for that case; it is never
/// produced by a stop trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The child exited before any stop trigger — the `None` case of
    /// [`run_child`]'s return value, as a value.
    Finished,
    /// The call's budget expired.
    TimedOut,
    /// The call's cancel signal fired.
    Cancelled,
}

/// One kill style. The tree is always signalled as a process group; only the
/// signal differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kill {
    /// `SIGKILL` the group (a Job Object termination on Windows).
    Hard,
    /// `SIGTERM` the group, then `SIGKILL` after `grace` if the leader is still
    /// alive. Windows has no group signal to send, so the grace is time for the
    /// child to finish on its own before the Job Object is terminated.
    Graceful {
        /// How long the tree has to exit after `SIGTERM` before the hard kill.
        grace: Duration,
    },
}

/// Both stop triggers, because they mean different things — see [`Kill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillPolicy {
    /// What a cancel signals.
    pub on_cancel: Kill,
    /// What an expired deadline signals.
    pub on_deadline: Kill,
}

impl KillPolicy {
    /// The policy every real tool uses: graceful on cancel, hard on deadline.
    #[must_use]
    pub const fn cancellable(grace: Duration) -> Self {
        Self {
            on_cancel: Kill::Graceful { grace },
            on_deadline: Kill::Hard,
        }
    }

    /// Hard kill on both triggers: probes and other throwaway processes, which
    /// have nothing to flush and no reason to be given a grace.
    #[must_use]
    pub const fn hard() -> Self {
        Self {
            on_cancel: Kill::Hard,
            on_deadline: Kill::Hard,
        }
    }

    /// The style this stop reason calls for.
    ///
    /// [`Stop::Finished`] never stops a child; it answers with the deadline
    /// style so the function stays total for a caller that holds a `Stop` by
    /// value.
    #[must_use]
    pub const fn for_reason(&self, stop: Stop) -> Kill {
        match stop {
            Stop::Cancelled => self.on_cancel,
            Stop::TimedOut | Stop::Finished => self.on_deadline,
        }
    }
}

/// How a run's output is delivered: captured whole, or streamed line by line.
pub enum OutputMode {
    /// Capture stdout and stderr and return them in the [`Output`].
    Buffered,
    /// Forward interleaved stdout+stderr lines to the client as they arrive;
    /// the returned `Output.stdout` is exactly that interleaved body and
    /// `Output.stderr` is empty.
    Streamed(Sender<Vec<u8>>),
}

/// Everything one child run needs.
pub struct SpawnSpec<'a> {
    /// The command to spawn. [`run_child`] applies the child hardening to it, so
    /// it may not arrive pre-hardened (see the module docs).
    pub cmd: &'a mut Command,
    /// How long the child may run before the deadline arm fires — the same
    /// number the dispatcher resolved for this call, so "the turn gave up" and
    /// "the process was killed" cannot drift apart.
    pub budget: Duration,
    /// The call's cancel signal; `None` for direct and test calls, which nothing
    /// can cancel.
    pub cancel: Option<&'a CancelSignal>,
    /// How to stop it, per trigger — see [`KillPolicy`].
    pub kill: KillPolicy,
    /// Capture or stream the output.
    pub output: OutputMode,
    /// Streamed runs only: the record framing the caller will add around the
    /// body, reserved *inside* the stream budget so the recorded body equals the
    /// streamed bytes. A buffered run ignores it.
    pub framing: RecordFraming,
}

/// Spawn one child, watch it, and stop its whole tree when the call is cancelled
/// or the budget expires.
///
/// Returns the captured output and why it stopped (`None` = exited on its own).
///
/// # Errors
///
/// Returns `Err` when the call is **already cancelled** — the latch is read before
/// anything is spawned, so a child that must not run never exists — and when the
/// child cannot be spawned, the platform kill switch cannot be installed, a
/// streamed run's pipes were not piped, or waiting for the child fails.
///
/// The cancellation refusal deliberately returns no [`Output`]. A caller that
/// renders a [`Stop`] never reads the status, and a call cancelled this early is
/// reported as cancelled by the dispatcher itself (`tool '<name>' cancelled`), so
/// a synthesized exit status would be a value nothing consumes — and a fabricated
/// success code would be the one shape a caller could mistake for a real result.
/// A cancel that arrives *after* the spawn keeps the other shape: the wait arms,
/// the tree is killed, and `Stop::Cancelled` comes back with the captured output.
pub fn run_child(spec: SpawnSpec<'_>) -> Result<(Output, Option<Stop>), ToolExecError> {
    let SpawnSpec {
        cmd,
        budget,
        cancel,
        kill,
        output,
        framing,
    } = spec;
    // First, before anything is spawned: a call that has already been cancelled
    // must not start a child at all (see "A cancelled call starts nothing"). The
    // latch — not the queue — is what answers this, because an earlier child of
    // the same call has consumed the single wakeup while the call stayed
    // cancelled.
    if cancel.is_some_and(CancelSignal::is_cancelled) {
        debug!("refusing to spawn a child for an already-cancelled tool call");
        return Err(ToolExecError(
            "the call was cancelled before this step started".to_string(),
        ));
    }
    // This module owns the spawn so the group kill is always safe: the child
    // becomes its own group's leader here, and only a leader's `killpg` targets
    // the tree rather than whatever group the child happened to inherit.
    setup_child(cmd);
    // The deadline counts from the spawn, not from the wait: the budget is the
    // child's running time, and the drain setup in between must not extend it.
    let started = Instant::now();
    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let isolation = Isolation::unix(&mut child);
    #[cfg(windows)]
    let isolation = Isolation::windows(&mut child)?;

    // The pipes are taken before the reaper owns the child: `wait` needs `&mut
    // Child`, and the drains must be running before the wait begins.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut reaper = Reaper::spawn(child);

    // Every drain (and, for a streamed run, the merger) starts here, before the
    // wait: a child that fills a pipe buffer would otherwise block forever while
    // this thread waits for it to exit.
    let sink = match output {
        OutputMode::Buffered => Sink::Buffered(BufferedDrains::new(stdout, stderr)),
        OutputMode::Streamed(tx) => match (stdout, stderr) {
            (Some(stdout), Some(stderr)) => {
                Sink::Streamed(StreamedDrains::new(stdout, stderr, tx, framing))
            }
            (stdout, _stderr) => {
                // A streamed run whose pipe is not piped can never be drained,
                // and the child is already spawned: kill the tree and reap it
                // rather than leave a process running behind an error return.
                let missing = if stdout.is_none() { "stdout" } else { "stderr" };
                warn!(
                    pid = isolation.pid(),
                    missing, "streamed child was not piped; killing it"
                );
                let _ = stop_tree(&isolation, Kill::Hard, &mut reaper);
                let _ = reaper.wait();
                return Err(std::io::Error::other(format!("{missing} not piped")).into());
            }
        },
    };

    let watched = watch(&isolation, &mut reaper, cancel, budget, kill, started);
    sink.finish(&isolation, watched)
}

/// One child's finished state.
struct Watched {
    /// Why it stopped: `None` when it exited on its own.
    stop: Option<Stop>,
    /// The status `wait` reported — `Err` when the wait itself failed.
    status: std::io::Result<ExitStatus>,
}

/// Watch one child until it finishes, its deadline expires, or its call is
/// cancelled, then stop it per `kill` if it did not finish on its own.
fn watch(
    isolation: &Isolation,
    reaper: &mut Reaper,
    cancel: Option<&CancelSignal>,
    budget: Duration,
    kill: KillPolicy,
    started: Instant,
) -> Watched {
    let stop = match await_wake(reaper.done(), cancel, budget, started) {
        // An already-reaped child's real result always wins.
        Wake::Done(Ok(status)) => {
            return Watched {
                stop: None,
                status: Ok(status),
            };
        }
        Wake::Done(Err(err)) => {
            // `wait` itself failed, so the child's state is unknown: kill the
            // tree rather than leave a process running behind an error return,
            // and report the original failure as the result.
            let _ = stop_tree(isolation, Kill::Hard, reaper);
            return Watched {
                stop: None,
                status: Err(err),
            };
        }
        Wake::Cancelled => Stop::Cancelled,
        Wake::Deadline => Stop::TimedOut,
    };

    let signalled = stop_tree(isolation, kill.for_reason(stop), reaper);
    if signalled {
        match stop {
            Stop::TimedOut => {
                // A budget of more than 5.8e8 years is not worth truncating
                // gracefully.
                let timeout_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
                warn!(
                    pid = isolation.pid(),
                    timeout_ms, "tool timed out; killed child process tree"
                );
            }
            Stop::Cancelled => warn!(
                pid = isolation.pid(),
                "tool cancelled; killed child process tree"
            ),
            Stop::Finished => {}
        }
    }
    let status = reaper.wait();
    Watched {
        // A stop whose signal did not land means the child had already finished,
        // so the real result stands and nothing is reported as stopped. This is
        // a narrow race: the trigger fired in the same instant the child exited.
        stop: signalled.then_some(stop),
        status,
    }
}

/// What ended a child wait.
enum Wake {
    /// The reaper reported: `Ok` is the child's status, `Err` a failed `wait`.
    Done(std::io::Result<ExitStatus>),
    /// The call's cancel signal fired (a received `()`, never a disconnect).
    Cancelled,
    /// The remaining budget ran out.
    Deadline,
}

/// Wait for the reaper, the call's cancel signal, or the remaining budget —
/// whichever is ready first, biased in that order.
///
/// This is the whole stop decision, and it is a pure function of channel state:
/// nothing here spawns, kills, or reads a clock except the timer arm. The
/// deadline is measured from `started` (the spawn) rather than from this call,
/// so the rounds it may take to discard a disconnected cancel arm cannot extend
/// the budget.
fn await_wake(
    done: &Receiver<std::io::Result<ExitStatus>>,
    cancel: Option<&CancelSignal>,
    budget: Duration,
    started: Instant,
) -> Wake {
    let mut cancel = cancel.map(CancelSignal::receiver);
    loop {
        let remaining = budget.saturating_sub(started.elapsed());
        match wait_round(done, cancel, remaining) {
            Some(wake) => return wake,
            // A DISCONNECTED cancel channel is NOT a cancel: only a received
            // `()` stops the wait. The requester being gone means the call may
            // still deliver a real result, and reporting it as cancelled would
            // discard work that actually completed. Re-arming the arm would also
            // spin the select, since a disconnected receiver is ready forever
            // (the same trap `StreamByteCap::forward` documents for the abort
            // channel), so it is dropped for the rest of the wait.
            None => cancel = None,
        }
    }
}

/// One round of [`await_wake`]: whichever arm is ready first, biased
/// done → cancel → deadline. `None` means the cancel channel disconnected.
fn wait_round(
    done: &Receiver<std::io::Result<ExitStatus>>,
    cancel: Option<&Receiver<()>>,
    remaining: Duration,
) -> Option<Wake> {
    if let Some(cancel) = cancel {
        crossbeam_channel::select_biased! {
            recv(done) -> msg => Some(wake_from_done(msg)),
            recv(cancel) -> msg => match msg {
                Ok(()) => Some(Wake::Cancelled),
                Err(_) => None,
            },
            recv(crossbeam_channel::after(remaining)) -> _ => Some(Wake::Deadline),
        }
    } else {
        crossbeam_channel::select_biased! {
            recv(done) -> msg => Some(wake_from_done(msg)),
            recv(crossbeam_channel::after(remaining)) -> _ => Some(Wake::Deadline),
        }
    }
}

/// The reaper's message, with a dead reaper reported as a failed wait: a thread
/// that exited without reporting cannot be waited on, and surfacing an error the
/// caller can report beats blocking forever.
fn wake_from_done(msg: Result<std::io::Result<ExitStatus>, crossbeam_channel::RecvError>) -> Wake {
    Wake::Done(msg.unwrap_or_else(|_| {
        Err(std::io::Error::other(
            "child reaper exited without reporting the wait result",
        ))
    }))
}

/// The child's reaping thread: `wait` must not run on the thread that also
/// watches for a cancel or a deadline, so it runs on its own thread and reports
/// back over a channel — the same message-passing shape as every other handoff
/// in this module.
struct Reaper {
    done: Receiver<std::io::Result<ExitStatus>>,
    /// A result already taken while waiting out a graceful kill's grace period,
    /// remembered so the later [`Reaper::wait`] does not block on a message that
    /// was already consumed.
    taken: Option<std::io::Result<ExitStatus>>,
}

impl Reaper {
    /// Start reaping `child` on its own thread.
    fn spawn(mut child: Child) -> Self {
        let (tx, done) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            // The send is the last thing the thread does, so the receiver sees a
            // disconnect only if the wait never reported at all.
            let _ = tx.send(child.wait());
        });
        Self { done, taken: None }
    }

    /// The completion channel, for the wait's arms.
    fn done(&self) -> &Receiver<std::io::Result<ExitStatus>> {
        &self.done
    }

    /// Take the wait result, blocking until the reaper reports it.
    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        if let Some(status) = self.taken.take() {
            return status;
        }
        self.done.recv().unwrap_or_else(|_| {
            Err(std::io::Error::other(
                "child reaper exited without reporting the wait result",
            ))
        })
    }

    /// Wait at most `limit` for the reaper, keeping the result if it lands.
    /// Returns whether the child is now reaped.
    fn wait_within(&mut self, limit: Duration) -> bool {
        if self.taken.is_some() {
            return true;
        }
        match self.done.recv_timeout(limit) {
            Ok(status) => {
                self.taken = Some(status);
                true
            }
            // Timeout (still running) or a dead reaper: either way the caller
            // has no result and must escalate, not wait again.
            Err(_) => false,
        }
    }
}

/// The platform handles that make one spawned child's whole tree killable
/// without ever signalling a recycled pid.
struct Isolation {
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
    fn unix(child: &mut Child) -> Self {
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
    fn windows(child: &mut Child) -> std::io::Result<Self> {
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
    fn pid(&self) -> u32 {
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
}

/// Stop the child's tree with `kill`, reporting whether a signal actually
/// landed. `false` means the leader was already gone, so nothing was signalled
/// (and nothing may be reported as killed).
#[cfg(unix)]
fn stop_tree(isolation: &Isolation, kill: Kill, reaper: &mut Reaper) -> bool {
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
fn stop_tree(isolation: &Isolation, kill: Kill, reaper: &mut Reaper) -> bool {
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

/// A drain thread and the one-shot channel it delivers its result on.
///
/// The completion message is the message-passing analogue of a join: the caller
/// waits with `recv_timeout` instead of polling `is_finished`.
type Drain<T> = (std::thread::JoinHandle<()>, mpsc::Receiver<T>);

/// A running child's output path: every drain (and, for a streamed run, the
/// merger) is already running by the time this exists, so the child can never
/// block on a full pipe while [`watch`] waits for it to exit.
enum Sink {
    Buffered(BufferedDrains),
    Streamed(StreamedDrains),
}

impl Sink {
    /// Stop the drains, collect what they captured, and pair it with the run's
    /// status and stop reason.
    fn finish(
        self,
        isolation: &Isolation,
        watched: Watched,
    ) -> Result<(Output, Option<Stop>), ToolExecError> {
        let (stdout, stderr) = match self {
            Sink::Buffered(drains) => drains.finish(isolation),
            // Only a stop that actually landed unwedges the merger early: it can
            // then be blocked on a stalled subscriber while the merge channel is
            // still open, and the stop is what says nobody is waiting for the
            // rest of the stream.
            Sink::Streamed(drains) => drains.finish(isolation, watched.stop.is_some()),
        };
        let status = watched.status?;
        Ok((
            Output {
                stdout,
                stderr,
                status,
            },
            watched.stop,
        ))
    }
}

/// The two bounded pipe drains of a buffered run.
struct BufferedDrains {
    stdout: Option<Drain<Vec<u8>>>,
    stderr: Option<Drain<Vec<u8>>>,
    out_stop: mpsc::Sender<()>,
    err_stop: mpsc::Sender<()>,
}

impl BufferedDrains {
    fn new(stdout: Option<ChildStdout>, stderr: Option<ChildStderr>) -> Self {
        let (out_stop, out_stop_rx) = mpsc::channel::<()>();
        let (err_stop, err_stop_rx) = mpsc::channel::<()>();
        Self {
            stdout: stdout.map(|s| spawn_capped_drain(s, out_stop_rx)),
            stderr: stderr.map(|s| spawn_capped_drain(s, err_stop_rx)),
            out_stop,
            err_stop,
        }
    }

    /// Stop both drains and collect what they captured. A pipe that was not
    /// piped (`None`) yields an empty buffer, matching `wait_with_output`.
    ///
    /// `isolation` is the Windows teardown handle — a wedged drain is unblocked by
    /// terminating the Job Object there; on Unix a wedged drain cannot be forced
    /// to EOF at all, so the grace alone bounds it.
    #[cfg_attr(unix, expect(unused_variables))]
    fn finish(self, isolation: &Isolation) -> (Vec<u8>, Vec<u8>) {
        // The direct child is reaped. Stop the drainers: anything still holding
        // a pipe write end is a surviving grandchild or backgrounded process,
        // and waiting for its output could exceed the budget we were enforcing.
        // (On Windows these sends are no-ops — the drains ignore the stop
        // channel; the Job Object bounds them, see `collect_capped_drain`.)
        let _ = self.out_stop.send(());
        let _ = self.err_stop.send(());
        #[cfg(unix)]
        {
            (
                collect_capped_drain(self.stdout, DRAIN_COMPLETION_GRACE).unwrap_or_default(),
                collect_capped_drain(self.stderr, DRAIN_COMPLETION_GRACE).unwrap_or_default(),
            )
        }
        #[cfg(windows)]
        {
            let job = isolation.job.as_ref();
            (
                collect_capped_drain(self.stdout, job).unwrap_or_default(),
                collect_capped_drain(self.stderr, job).unwrap_or_default(),
            )
        }
    }
}

/// The line drains and the interleaving merger of a streamed run.
struct StreamedDrains {
    stdout: Drain<()>,
    stderr: Drain<()>,
    out_stop: mpsc::Sender<()>,
    err_stop: mpsc::Sender<()>,
    /// Unwedges the merger when a stop lands (see [`StreamByteCap::forward`]).
    abort: Sender<()>,
    merger: std::thread::JoinHandle<()>,
    merger_body: mpsc::Receiver<Vec<u8>>,
}

impl StreamedDrains {
    /// Start both line drains and the merger. The caller must have piped both
    /// stdout and stderr.
    fn new(
        stdout: ChildStdout,
        stderr: ChildStderr,
        output_tx: Sender<Vec<u8>>,
        framing: RecordFraming,
    ) -> Self {
        let (out_stop, out_stop_rx) = mpsc::channel::<()>();
        let (err_stop, err_stop_rx) = mpsc::channel::<()>();

        // ── Merge channel ────────────────────────────────────────────────
        //
        // Both drain threads forward complete lines here in arrival order; a
        // single consumer (the merger thread below) forwards them to the client
        // and accumulates the body. Merging through a channel — rather than
        // having the two drains write to a shared buffer — keeps the interleave
        // deterministic (FIFO channel order) without sharing mutable state
        // between threads. Bounded so a stalled client backpressures the child
        // (the merger blocks on `output_tx`, the channel fills, the drains
        // block, the child blocks on its pipe) instead of buffering unboundedly.
        let (merge_tx, merge_rx) =
            crossbeam_channel::bounded::<Vec<u8>>(STREAMING_CHANNEL_CAPACITY);
        let stdout_drain = spawn_line_drain(stdout, out_stop_rx, merge_tx.clone());
        let stderr_drain = spawn_line_drain(stderr, err_stop_rx, merge_tx.clone());
        // The main thread drops its sender so the merge channel disconnects the
        // moment BOTH drain threads finish — that disconnect is what terminates
        // the merger below. Without this drop, the merger would wait forever.
        drop(merge_tx);

        // Abort signal: sent when a stop actually lands. The merger selects on
        // it while blocked on a full output channel, so a stalled subscriber can
        // never wedge the tool past a cancel or a deadline — the abort drops the
        // merge receiver, the drains' sends fail, and every thread joins
        // promptly.
        let (abort, abort_rx) = crossbeam_channel::bounded::<()>(1);

        // The merger consumes merged lines in arrival order, forwards each
        // through the shared byte cap (the live view), and accumulates the same
        // capped bytes into the body returned to the caller. One budget for both
        // streams keeps the streamed total and the recorded body capped at
        // MAX_TOOL_OUTPUT_BYTES with a single `...[truncated]` marker — the same
        // "first N bytes + one marker" contract the client's live accumulation
        // uses, so the recorded result reads exactly like the stream.
        //
        // The budget is reduced by `framing` (the record framing the caller adds
        // — header, footer, marker) so the caller's final cap is a no-op: the
        // recorded body then contains exactly the streamed bytes, truncation
        // marker included, and the exit-code footer always survives.
        //
        // The merger delivers its accumulated body over a completion channel so
        // the caller can wait for it with a bounded receive (channel-based, no
        // polling) — see `collect_merger_body`.
        let (merger_body_tx, merger_body) = mpsc::channel::<Vec<u8>>();
        let stream_budget = MAX_TOOL_OUTPUT_BYTES.saturating_sub(framing.bytes());
        let merger = std::thread::spawn(move || {
            let mut stream_cap = StreamByteCap::new(stream_budget, output_tx, abort_rx);
            let mut full: Vec<u8> = Vec::new();
            while let Ok(line) = merge_rx.recv() {
                // Escape Cf chars (the spoofing class) BEFORE the bytes enter the
                // stream budget, so the budget accounts for the escaped form the
                // client and the record both see. Sanitizing here — instead of
                // only at format time — makes the recorded body byte-identical to
                // the live view even for Cf-heavy output, which would otherwise
                // expand past the cap at format time and get re-cut (dropping
                // streamed tail bytes and appending a second marker).
                // `from_utf8_lossy_owned` is lossless here: the drains only emit
                // char-aligned chunks (see `flush_partial_line`), so no real char
                // is ever split across chunks. Taking the line by value lets the
                // fast path reuse its buffer instead of copying it.
                let lossy = String::from_utf8_lossy_owned(line);
                let escaped = sanitize_transcript(&lossy);
                if !stream_cap.push(escaped.as_bytes(), &mut full) {
                    // Abort (a stop landed) or client gone: stop accumulating.
                    // The record is discarded on the stop path anyway.
                    break;
                }
            }
            let _ = merger_body_tx.send(full);
        });

        Self {
            stdout: stdout_drain,
            stderr: stderr_drain,
            out_stop,
            err_stop,
            abort,
            merger,
            merger_body,
        }
    }

    /// Stop both drains and the merger, then return the interleaved body as
    /// stdout (stderr is always empty for a streamed run: it is folded into the
    /// body).
    ///
    /// `isolation` is the Windows teardown handle (see
    /// [`BufferedDrains::finish`]); on Unix the stop signal bounds each drain.
    #[cfg_attr(unix, expect(unused_variables))]
    fn finish(self, isolation: &Isolation, stopped: bool) -> (Vec<u8>, Vec<u8>) {
        if stopped {
            let _ = self.abort.send(());
        }
        // The direct child is reaped; stop the drainers (see `BufferedDrains`).
        let _ = self.out_stop.send(());
        let _ = self.err_stop.send(());
        // Collect the drain threads first so the merge channel disconnects, then
        // the merger — its `recv` loop ends on that disconnect and delivers the
        // fully accumulated interleaved body.
        //
        // Unix: the stop signal ends each drain at its next poll slice.
        // Windows: a drain still silent at the deadline is wedged on a pipe a
        // surviving grandchild holds open, so the Job Object is terminated
        // (killing the survivor and closing its write-end → EOF) before waiting
        // for delivery.
        #[cfg(unix)]
        collect_line_drains(self.stdout, self.stderr, DRAIN_COMPLETION_GRACE);
        #[cfg(windows)]
        collect_line_drains(self.stdout, self.stderr, isolation.job.as_ref());
        let body = collect_merger_body(self.merger, &self.merger_body);
        (body, Vec::new())
    }
}

/// Apply the child-process hardening every spawn gets: env sanitization,
/// process-group isolation, and (on Linux) the parent-death signal.
///
/// Called by [`run_child`] and nowhere else: the group kill is only safe for a
/// child this module made a group leader, so a caller must not apply half of it
/// around a spawn of its own.
///
/// Resource limits and path confinement are deliberately not applied here: the
/// confinement boundary is meant to be an OS-level sandbox (Landlock on Linux,
/// Seatbelt on macOS), which is not in force yet (see README → Future
/// Functionality → Sandboxing), so a spawned child is currently bounded only by
/// its budget and the output cap.
fn setup_child(cmd: &mut Command) {
    sanitize_env(cmd);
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
/// safe in this crate because [`run_child`] blocks on the spawning thread until
/// the child is reaped, so the spawning thread outlives the child by
/// construction; a thread that spawned and walked away would instead kill a
/// child it no longer watches.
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
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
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
struct ChildJob(windows_sys::Win32::Foundation::HANDLE);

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
    fn terminate(&self) -> bool {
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

/// Collect a capped drain's buffer (Windows): bounded, channel-based wait. A
/// drain still silent at [`DRAIN_COMPLETION_GRACE`] is wedged on a pipe a
/// surviving grandchild holds open — the Job Object is terminated to force EOF
/// (killing the survivor: on Windows that is the only way to close the write-end
/// a blocking read is waiting on; the direct child is always already reaped at
/// this point, so only descendants are affected), then the drain is given
/// [`DRAIN_DETACH_GRACE`] to deliver. If it still does not (termination failed),
/// the handle is dropped to detach the thread rather than hang the tool. `None`
/// (never piped) returns `None`.
#[cfg(windows)]
fn collect_capped_drain(thread: Option<Drain<Vec<u8>>>, job: &ChildJob) -> Option<Vec<u8>> {
    let (handle, rx) = thread?;
    let buf = match rx.recv_timeout(DRAIN_COMPLETION_GRACE) {
        Ok(buf) => buf,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("tool drain wedged past the child's exit; terminating job to force EOF");
            job.terminate();
            match rx.recv_timeout(DRAIN_DETACH_GRACE) {
                Ok(buf) => buf,
                Err(_) => {
                    warn!("tool drain still blocked after job termination; detaching it");
                    drop(handle); // detach: the thread stays blocked in its read
                    return None;
                }
            }
        }
        // Disconnected: the drain panicked before delivering.
        Err(_) => Vec::new(),
    };
    // The message arrived, so the drain has finished: reap the thread.
    let _ = handle.join();
    Some(buf)
}

/// Collect a capped drain's buffer (Unix): the stop signal ends the drain at its
/// next poll slice, so the completion message arrives promptly; the bounded
/// `recv_timeout` waits for it and the handle is reaped. A drain still silent at
/// `grace` is wedged on a pipe a surviving grandchild keeps producing — the stop
/// signal is only checked when `poll` returns with no data, so a producer never
/// lets the drain see it. There is no way to force EOF on Unix short of killing
/// the survivor (which we have no handle to), so the handle is dropped to detach
/// the thread — it exits on its own once the survivor does — rather than hang the
/// tool.
#[cfg(unix)]
fn collect_capped_drain(thread: Option<Drain<Vec<u8>>>, grace: Duration) -> Option<Vec<u8>> {
    let (handle, rx) = thread?;
    let buf = match rx.recv_timeout(grace) {
        Ok(buf) => buf,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("tool drain did not deliver within {grace:?}; detaching it");
            drop(handle); // detach: the thread keeps draining until the survivor exits
            return None;
        }
        // Disconnected: the drain panicked before delivering.
        Err(_) => Vec::new(),
    };
    let _ = handle.join();
    Some(buf)
}

/// Wait for both streaming line drains (Windows): bounded, channel-based wait; a
/// drain still silent at the deadline is wedged on a survivor's pipe — the Job
/// Object is terminated to force EOF, then a grace period is given before the
/// handle is dropped to detach it (see [`collect_capped_drain`]).
#[cfg(windows)]
fn collect_line_drains(stdout: Drain<()>, stderr: Drain<()>, job: &ChildJob) {
    for (handle, rx, name) in [
        (stdout.0, stdout.1, "stdout"),
        (stderr.0, stderr.1, "stderr"),
    ] {
        match rx.recv_timeout(DRAIN_COMPLETION_GRACE) {
            Ok(()) => {
                let _ = handle.join();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                warn!(
                    "tool {name} line drain wedged past the child's exit; terminating job to force EOF"
                );
                job.terminate();
                match rx.recv_timeout(DRAIN_DETACH_GRACE) {
                    Ok(()) => {
                        let _ = handle.join();
                    }
                    Err(_) => {
                        warn!(
                            "tool {name} line drain still blocked after job termination; detaching it"
                        );
                        drop(handle);
                    }
                }
            }
            // Disconnected: the drain panicked before delivering.
            Err(_) => {
                let _ = handle.join();
            }
        }
    }
}

/// Wait for both streaming line drains (Unix): the stop signal ends each drain at
/// its next poll slice, so the completion messages arrive promptly; the bounded
/// `recv_timeout` waits for them and the handles are reaped. A drain still silent
/// at `grace` is wedged (see [`collect_capped_drain`]): its handle is dropped to
/// detach it rather than hang the tool.
#[cfg(unix)]
fn collect_line_drains(stdout: Drain<()>, stderr: Drain<()>, grace: Duration) {
    for (handle, rx, name) in [
        (stdout.0, stdout.1, "stdout"),
        (stderr.0, stderr.1, "stderr"),
    ] {
        match rx.recv_timeout(grace) {
            Ok(()) => {
                let _ = handle.join();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                warn!("tool {name} line drain did not deliver within {grace:?}; detaching it");
                drop(handle);
            }
            // Disconnected: the drain panicked before delivering.
            Err(_) => {
                let _ = handle.join();
            }
        }
    }
}

/// Collect the stream merger's accumulated body: a bounded, channel-based wait.
/// The merger delivers its body right before exiting, once both drains have
/// disconnected the merge channel; `recv_timeout` is the wait (no polling). The
/// grace covers a merger wedged on a stalled subscriber (a plain join could hang
/// the daemon thread forever in that case) — past it the handle is dropped to
/// detach rather than hang.
fn collect_merger_body(
    handle: std::thread::JoinHandle<()>,
    rx: &mpsc::Receiver<Vec<u8>>,
) -> Vec<u8> {
    match rx.recv_timeout(DRAIN_DETACH_GRACE) {
        Ok(body) => {
            let _ = handle.join();
            body
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("stream merger did not finish within {DRAIN_DETACH_GRACE:?}; detaching it");
            drop(handle);
            Vec::new()
        }
        // Disconnected: the merger panicked before delivering.
        Err(_) => {
            let _ = handle.join();
            Vec::new()
        }
    }
}

/// Wait up to `poll` for `fd` to become readable or hit EOF, using `poll(2)`.
/// Returns `true` when a read should be attempted (data or EOF pending); returns
/// `false` when the stop channel was signalled or `poll` failed, in which case
/// the caller should stop draining.
///
/// The bounded poll is what makes the pipe drain safe: after the direct child is
/// reaped, a surviving grandchild (e.g. a backgrounded `sleep 10 &` that
/// inherited the stdout pipe) would otherwise keep a blocking `read(2)` in the
/// drain thread open until the grandchild exits on its own — turning a 500ms tool
/// budget into a multi-second hang. Draining in poll slices lets the stop signal
/// (sent by [`Sink::finish`] once the child is reaped) cut the wait short.
#[cfg(unix)]
fn poll_readable(
    fd: rustix::fd::BorrowedFd<'_>,
    stop_rx: &mpsc::Receiver<()>,
    poll: Duration,
) -> bool {
    // Poll for readability/EOF on the pipe fd. The PollFd borrows the fd for the
    // duration of each call, so no raw-fd/unsafe handling is needed.
    let mut pfds = [rustix::event::PollFd::new(
        &fd,
        rustix::event::PollFlags::IN,
    )];
    // poll(2) takes a timespec; the drain slices come in as a Duration.
    // (`Timespec` is re-exported from rustix::event; rustix::timespec is private.)
    // u64→i64 seconds: poll slices are bounded by tool budgets (minutes), never
    // anywhere near i64::MAX.
    #[expect(clippy::cast_possible_wrap)]
    let timeout = rustix::event::Timespec {
        tv_sec: poll.as_secs() as i64,
        tv_nsec: i64::from(poll.subsec_nanos()),
    };
    loop {
        // rustix does not auto-retry EINTR, so the INTR branch loops back to
        // match libc's behaviour.
        match rustix::event::poll(&mut pfds, Some(&timeout)) {
            // Ok(0): nothing readable within the slice. If the direct child has
            // been reaped (stop signalled), stop rather than wait for a survivor.
            Ok(0) => {
                if stop_rx.try_recv().is_ok() {
                    return false;
                }
            }
            // Data available or EOF (POLLHUP|POLLIN) — attempt a read.
            Ok(_) => return true,
            // EINTR: retry the poll.
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => {
                debug!(error = %e, "poll on child pipe failed; stopping drain");
                return false;
            }
        }
    }
}

/// How much of the bytes read by [`drain_fd`] is accumulated into its returned
/// buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainAccumulate {
    /// Discard everything — the caller consumes the bytes via `on_data` (the
    /// streaming paths) and needs no second copy. Skips the cap accounting
    /// entirely.
    None,
    /// Keep the first `cap` bytes — the *first* bytes win, matching the byte-cap
    /// truncation the final tool result applies.
    Capped(usize),
}

/// Append `chunk` to `full`, honoring the accumulation cap: the *first* `cap`
/// bytes win, matching the byte-cap truncation the final tool result applies (see
/// [`DrainAccumulate::Capped`]). Shared by `drain_fd` and `drain_reader` so the
/// raw copy and the streamed copy can never disagree on the cap.
fn accumulate_chunk(budget: &mut Option<ByteBudget>, full: &mut Vec<u8>, chunk: &[u8]) {
    match budget.as_mut() {
        Some(budget) => {
            let take = budget.fit(chunk.len());
            // `fit` returns at most chunk.len(), so the range is in bounds.
            full.extend_from_slice(chunk.get(..take).unwrap_or(chunk));
        }
        None => full.extend_from_slice(chunk),
    }
}

/// Read `reader` (whose raw fd must be `fd`) to EOF, or until `stop_rx` is
/// signalled, returning everything read. `on_data` is invoked with each chunk
/// (used for line-streaming). [`DrainAccumulate::Capped`] bounds the returned
/// buffer at `n` bytes — the *first* `n` bytes are kept, matching the byte-cap
/// truncation the final tool result applies — while `on_data` still sees every
/// chunk and the drain keeps consuming, so a child that out-produces the cap can
/// never deadlock on a full pipe.
///
/// The fd is put in non-blocking mode first so the drain loop can consume every
/// byte available per `poll` verdict (full throughput for large outputs) without
/// ever blocking on an empty pipe whose write end is still open (a surviving
/// grandchild). If `fcntl` fails — which never happens on a freshly-created pipe
/// — the code falls back to reading a single chunk per poll verdict, which is
/// safe but slower.
#[cfg(unix)]
fn drain_fd<R: Read + AsFd>(
    mut reader: R,
    stop_rx: &mpsc::Receiver<()>,
    poll: Duration,
    on_data: &mut dyn FnMut(&[u8]),
    accumulate: DrainAccumulate,
) -> Vec<u8> {
    // Keep the raw fd around purely for the trace log below; all syscalls use
    // the BorrowedFd from `reader.as_fd()`, so there is no raw-fd unsafe.
    let fd = reader.as_fd().as_raw_fd();
    let nonblocking = set_nonblocking(reader.as_fd());
    if !nonblocking {
        debug!(
            fd,
            "could not set child pipe non-blocking; draining one chunk per poll"
        );
    }
    let mut full: Vec<u8> = Vec::new();
    // The accumulation cap is tracked by a shared ByteBudget (the same "first N
    // bytes" engine the streaming paths use) so the raw copy and the streamed
    // copy can never disagree on the cap. `DrainAccumulate::None` skips the
    // accounting entirely — the caller processes every chunk via `on_data`.
    let mut budget = match accumulate {
        DrainAccumulate::None => None,
        DrainAccumulate::Capped(cap) => Some(ByteBudget::new(cap)),
    };
    let mut buf = [0u8; 8192];
    loop {
        if !poll_readable(reader.as_fd(), stop_rx, poll) {
            break;
        }
        // Drain everything currently buffered (non-blocking reads loop until
        // EAGAIN). In the blocking-fd fallback, read at most once per poll
        // verdict so the read is always bounded by the poll result.
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return full, // EOF: all pipe write ends are closed
                Ok(n) => {
                    // `n <= buf.len()` by the read() contract; fallback is unreachable.
                    let filled = buf.get(..n).unwrap_or(&buf);
                    on_data(filled);
                    // The accumulation cap only bounds the *returned* copy:
                    // on_data still receives every chunk and the read loop keeps
                    // consuming, so a child that out-produces the cap never
                    // blocks on a full pipe. Without the cap, a `cat /dev/zero`
                    // class command would buffer its entire output in daemon
                    // memory even though the final tool result is truncated at
                    // MAX_TOOL_OUTPUT_BYTES anyway.
                    accumulate_chunk(&mut budget, &mut full, filled);
                    if !nonblocking {
                        break; // blocking fallback: one read per poll
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break, // drained
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if !nonblocking {
                        break; // avoid a blocking re-read on the fallback path
                    }
                }
                Err(e) => {
                    debug!(error = %e, "read from child pipe failed; stopping drain");
                    return full;
                }
            }
        }
    }
    full
}

/// Put `fd` in non-blocking mode. Returns `false` if `fcntl` fails.
#[cfg(unix)]
fn set_nonblocking(fd: rustix::fd::BorrowedFd<'_>) -> bool {
    // F_GETFL then F_SETFL with O_NONBLOCK is the standard way to make a pipe
    // read end non-blocking; only the read end's own behaviour changes (the
    // child's writes to the other end are unaffected).
    match rustix::fs::fcntl_getfl(fd) {
        Ok(flags) => rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK).is_ok(),
        Err(_) => false,
    }
}

/// Windows pipe drain: anonymous pipes have no poll(2)/non-blocking mode, so read
/// to EOF in a dedicated thread. Boundedness comes from the Job Object:
/// terminating the job closes the write-ends (descendants die), so a blocked read
/// unblocks with EOF — no stop signal or poll needed.
///
/// Mirrors `drain_fd`'s contract: `on_data` observes every chunk, the returned
/// buffer obeys [`DrainAccumulate`] (first `cap` bytes win), and the child can
/// never deadlock on a full pipe because the drain keeps consuming.
#[cfg(windows)]
fn drain_reader<R: Read + Send>(
    mut reader: R,
    on_data: &mut dyn FnMut(&[u8]),
    accumulate: DrainAccumulate,
) -> Vec<u8> {
    let mut full: Vec<u8> = Vec::new();
    // The accumulation cap is tracked by a shared ByteBudget (the same "first N
    // bytes" engine the streaming paths use) so the raw copy and the streamed
    // copy can never disagree on the cap, exactly as in `drain_fd`.
    let mut budget = match accumulate {
        DrainAccumulate::None => None,
        DrainAccumulate::Capped(cap) => Some(ByteBudget::new(cap)),
    };
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return full, // EOF: all pipe write ends are closed
            Ok(n) => {
                on_data(&buf[..n]);
                // The accumulation cap only bounds the *returned* copy: on_data
                // still receives every chunk and the read loop keeps consuming,
                // so a child that out-produces the cap never blocks on a full
                // pipe.
                accumulate_chunk(&mut budget, &mut full, &buf[..n]);
            }
            // A blocking read can only be unblocked by the Job Object being
            // terminated (the write-ends close); EINTR is retried as usual.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                debug!(error = %e, "read from child pipe failed; stopping drain");
                return full;
            }
        }
    }
}

/// Number of trailing bytes of `pending` that belong to an incomplete UTF-8
/// sequence — plus a trailing `\r` held back for CRLF folding — that must NOT be
/// flushed forward. Splitting only at char boundaries keeps the client's
/// per-chunk lossy decode in sync with the final record (which decodes the whole
/// stream at once): a char split across two chunks would render as replacement
/// chars in the live view but as the real character in the record.
fn partial_tail_len(pending: &[u8]) -> usize {
    let mut i = pending.len();
    // A trailing CR is held back so a `\n` arriving in a later chunk can still
    // fold the CRLF (matching `BufRead::lines()`).
    // `i` starts at pending.len(), so `pending[i-1]` is the last byte.
    let cr = usize::from(i > 0 && pending.last() == Some(&b'\r'));
    i -= cr;
    // Walk back over continuation bytes (0b10xxxxxx) to the sequence lead.
    let mut continuations = 0usize;
    // `i > 0` guards the index; the get() fallback is unreachable.
    while i > 0 && (0x80..=0xBF).contains(pending.get(i - 1).unwrap_or(&0)) {
        i -= 1;
        continuations += 1;
    }
    if i > 0 {
        // `i > 0` guards the index; fallback is unreachable.
        let lead = pending.get(i - 1).copied().unwrap_or(0);
        // Continuation bytes the lead declares; 0 for ASCII and for the invalid
        // leads 0xF8..=0xFF, which cannot start a valid sequence.
        let expected = match lead {
            0xC0..=0xDF => 1,
            0xE0..=0xEF => 2,
            0xF0..=0xF7 => 3,
            _ => 0,
        };
        if expected > continuations {
            // The lead declares more continuation bytes than are present — the
            // sequence is incomplete; hold the whole partial char back.
            return continuations + 1 + cr;
        }
    }
    // No lead found (orphan continuation bytes — not part of any char) or a
    // complete sequence: only the CR is held back.
    cr
}

/// Flush `pending` forward as a partial chunk — called when an unterminated line
/// exceeds [`MAX_PENDING_LINE_BYTES`] so a newline-less firehose cannot balloon
/// daemon memory. Holds back a trailing `\r` (CRLF folding) and any partial UTF-8
/// char at the end ([`partial_tail_len`]), so the emitted chunk ends on a char
/// boundary and the client's per-chunk lossy decode never renders a replacement
/// char where the final record shows the real character.
fn flush_partial_line(pending: &mut Vec<u8>, on_line: &mut dyn FnMut(Vec<u8>)) {
    // The partial tail is at most 5 bytes (3 continuation + lead + CR) and the
    // flush is only called when `pending` is at least the 16 KiB threshold, so
    // the split is always ≥ 1 — the flush always makes progress and never emits
    // an empty chunk.
    let split = pending.len() - partial_tail_len(pending);
    let line: Vec<u8> = pending.drain(..split).collect();
    on_line(line);
}

/// Append `chunk` to `pending`, forwarding every complete line (terminated by
/// `\n`, with a trailing `\r` stripped so CRLF is folded into LF) to `on_line`.
/// Leftover bytes stay in `pending` for the next chunk, or a final flush by the
/// caller at EOF — matching `BufRead::lines()` semantics.
///
/// An unterminated line that grows past [`MAX_PENDING_LINE_BYTES`] is flushed as
/// a partial chunk ([`flush_partial_line`]) instead of being buffered forever,
/// bounding daemon memory on newline-less output.
fn forward_complete_lines(chunk: &[u8], pending: &mut Vec<u8>, on_line: &mut dyn FnMut(Vec<u8>)) {
    for &b in chunk {
        // Fold CRLF into LF: drop a trailing `\r` when the next byte is `\n`
        // (matching `BufRead::lines()`, which strips both `\r\n` and `\n`).
        if b == b'\n' && pending.last() == Some(&b'\r') {
            pending.pop();
        }
        pending.push(b);
        if b == b'\n' {
            let line = std::mem::take(pending);
            on_line(line);
        } else if pending.len() >= MAX_PENDING_LINE_BYTES {
            // No newline in sight and the buffer is large: emit a partial chunk
            // so a megabyte-long line cannot grow memory without bound (the
            // drains and the bounded merge channel stay tight; the merger
            // concatenates the partials back into the byte stream).
            flush_partial_line(pending, on_line);
        }
    }
}

/// Spawn a background thread that drains a capped stdout/stderr pipe into a Vec,
/// delivering the buffer over a completion channel. The `JoinHandle` is only
/// reaped once the buffer has been delivered; on the give-up path it is dropped
/// instead, detaching the (wedged) thread.
///
/// Unix: non-blocking poll slices, bounded by `stop_rx`.
/// Windows: blocking reads, bounded by the Job Object (see [`drain_reader`]).
#[cfg(unix)]
fn spawn_capped_drain<R: Read + AsFd + Send + 'static>(
    reader: R,
    stop_rx: mpsc::Receiver<()>,
) -> Drain<Vec<u8>> {
    let (done_tx, done_rx) = mpsc::channel::<Vec<u8>>();
    let handle = std::thread::spawn(move || {
        let buf = drain_fd(
            reader,
            &stop_rx,
            DRAIN_POLL_INTERVAL,
            &mut |_| {},
            DrainAccumulate::Capped(MAX_TOOL_OUTPUT_BYTES),
        );
        let _ = done_tx.send(buf);
    });
    (handle, done_rx)
}

#[cfg(windows)]
fn spawn_capped_drain<R: Read + Send + 'static>(
    reader: R,
    _stop_rx: mpsc::Receiver<()>, // Windows drains are bounded by the Job Object, not a stop signal
) -> Drain<Vec<u8>> {
    let (done_tx, done_rx) = mpsc::channel::<Vec<u8>>();
    let handle = std::thread::spawn(move || {
        let buf = drain_reader(
            reader,
            &mut |_| {},
            DrainAccumulate::Capped(MAX_TOOL_OUTPUT_BYTES),
        );
        let _ = done_tx.send(buf);
    });
    (handle, done_rx)
}

/// Forward a bounded total of bytes through a streaming channel, appending the
/// shared `...[truncated]` byte-cap marker exactly once when the cap is hit and
/// dropping everything after. The bounded streaming *channel* only bounds
/// in-flight chunks (backpressure); this caps the *total*, so a long-running
/// command cannot push an unbounded live view to the client. The final recorded
/// result is separately capped by the caller's formatting, but the streamed view
/// must not diverge from it — the stream budget reserves the record framing (see
/// [`RecordFraming`]) so that final cap is a no-op. The cap accounting itself is
/// the shared [`ByteBudget`] (the same engine `drain_fd` and the VM's guest-WRITE
/// path use), so all streaming paths agree on the "first N bytes + one marker"
/// contract.
struct StreamByteCap {
    budget: ByteBudget,
    tx: Sender<Vec<u8>>,
    /// Signalled when a stop lands — interrupts a send that is blocked on a full
    /// channel so the tool cannot be wedged past its cancel or deadline by a
    /// stalled subscriber.
    abort_rx: Receiver<()>,
}

impl StreamByteCap {
    fn new(limit: usize, tx: Sender<Vec<u8>>, abort_rx: Receiver<()>) -> Self {
        Self {
            budget: ByteBudget::new(limit),
            tx,
            abort_rx,
        }
    }

    /// Forward `chunk` if the budget allows; once the cap is hit, emit the marker
    /// once and drop everything after. A chunk that would cross the cap is sent
    /// as a fitting prefix first (a partial final line is fine — the client
    /// lossy-decodes UTF-8 and the final result is truncated the same way), then
    /// the marker.
    ///
    /// Every forwarded byte — and the marker, when it fires — is appended to `out`
    /// (the recorded body) in exactly the order it is sent, so the accumulated
    /// copy stays byte-identical to the live view: the recorded result then
    /// contains precisely what the client saw streamed, truncation marker
    /// included.
    ///
    /// Returns `false` when forwarding must stop — the tool was stopped or the
    /// client dropped the receiver — in which case the caller should stop
    /// accumulating. The accumulated copy only grows with bytes that were
    /// actually delivered (forward before accumulate), so the record never
    /// contains a chunk the client did not see; order in `out` still matches send
    /// order (prefix then marker).
    fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> bool {
        let n = self.budget.fit(chunk.len());
        // `fit` returns at most chunk.len(), so the range is in bounds.
        let fitted = chunk.get(..n).unwrap_or(chunk);
        // Forward before accumulating: a chunk whose send is aborted must not
        // land in the recorded body (the live view never showed it).
        if n > 0 && !self.forward(fitted) {
            return false;
        }
        if n > 0 {
            out.extend_from_slice(fitted);
        }
        if let Some(marker) = self.budget.take_marker() {
            // Same byte-cap marker the final truncation appends, so the live view
            // reads exactly like the final (capped) result.
            if !self.forward(marker.as_bytes()) {
                return false;
            }
            out.extend_from_slice(marker.as_bytes());
        }
        true
    }

    /// Send `bytes` to the client. The fast path (`try_send`) never blocks and is
    /// never interrupted by the abort signal; when the bounded channel is full
    /// (backpressure from a stalled subscriber) the send blocks in a `select!`
    /// against the abort signal, so a stop still unwedges the tool. A dropped
    /// receiver fails the send, which stops the stream the same way an abort
    /// does.
    ///
    /// CRITICAL: a DISCONNECTED abort channel is NOT an abort. The sender is
    /// dropped when the run ends — on NORMAL completion too — so treating the
    /// recv arm's disconnect as a stop would silently truncate any tool whose
    /// streamed output filled the bounded channel: the merger would stop
    /// forwarding the instant the child finished, with no abort having occurred.
    /// Only an `Ok(())` abort stops; a disconnect falls back to a plain blocking
    /// send (the tool's lifetime is already decided, and a permanently-wedged
    /// consumer is bounded by the merger's collect grace).
    fn forward(&self, bytes: &[u8]) -> bool {
        if let Ok(()) = self.tx.try_send(bytes.to_vec()) {
            true
        } else {
            crossbeam_channel::select! {
                send(self.tx, bytes.to_vec()) -> res => res.is_ok(),
                recv(self.abort_rx) -> abort => match abort {
                    Ok(()) => false,
                    Err(_) => self.tx.send(bytes.to_vec()).is_ok(),
                },
            }
        }
    }
}

/// Spawn a background thread that drains `reader` (a piped stdout or stderr
/// handle) to EOF — or until `stop_rx` is signalled — splitting the bytes into
/// complete lines (CRLF folded) and forwarding each to `merge_tx` in arrival
/// order. Any final unterminated remainder is flushed at EOF, matching
/// `BufRead::lines()` semantics. Shared by both drains in [`StreamedDrains`] so
/// the stdout/stderr handling cannot drift.
///
/// `reader` is fully drained (never blocking the child on a full pipe), but the
/// per-stream accumulation is [`DrainAccumulate::None`]: the merger thread
/// accumulates the body, so the drain's own buffer is kept empty while `on_data`
/// still observes every chunk.
///
/// Unix: bounded by a stop signal (poll slices).
/// Windows: bounded by the Job Object (`stop_rx` is unused there).
#[cfg(unix)]
fn spawn_line_drain<R>(
    reader: R,
    stop_rx: mpsc::Receiver<()>,
    merge_tx: Sender<Vec<u8>>,
) -> Drain<()>
where
    R: Read + AsFd + Send + 'static,
{
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        drain_fd(
            reader,
            &stop_rx,
            DRAIN_POLL_INTERVAL,
            &mut |chunk: &[u8]| {
                forward_complete_lines(chunk, &mut pending, &mut |line| {
                    let _ = merge_tx.send(line);
                });
            },
            DrainAccumulate::None,
        );
        // Flush any final unterminated line (matches `BufRead::lines()` yielding
        // a last line without a trailing newline).
        if !pending.is_empty() {
            let _ = merge_tx.send(pending);
        }
        let _ = done_tx.send(());
    });
    (handle, done_rx)
}

/// Windows twin of the Unix `spawn_line_drain` with the same body, except it uses
/// the blocking [`drain_reader`] and ignores `stop_rx`: the Job Object bounds the
/// drain (terminating it closes the write-ends), so no stop signal is needed.
#[cfg(windows)]
fn spawn_line_drain<R>(
    reader: R,
    _stop_rx: mpsc::Receiver<()>,
    merge_tx: Sender<Vec<u8>>,
) -> Drain<()>
where
    R: Read + Send + 'static,
{
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        drain_reader(
            reader,
            &mut |chunk: &[u8]| {
                forward_complete_lines(chunk, &mut pending, &mut |line| {
                    let _ = merge_tx.send(line);
                });
            },
            DrainAccumulate::None,
        );
        // Flush any final unterminated line (matches `BufRead::lines()` yielding
        // a last line without a trailing newline).
        if !pending.is_empty() {
            let _ = merge_tx.send(pending);
        }
        let _ = done_tx.send(());
    });
    (handle, done_rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::cancel::cancel_pair;
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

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

    // ── the stop decision ────────────────────────────────────────────────
    //
    // These drive `await_wake` purely through channel state — no subprocess, no
    // clock. The done arm's payload is a synthetic `wait` failure because
    // building an `ExitStatus` needs a platform extension trait, and the arm is
    // identified by its variant, so any payload proves the same thing.

    /// A `wait` failure, used as an identifiable done-arm payload.
    fn done_failed() -> std::io::Result<ExitStatus> {
        Err(std::io::Error::other("test: wait failed"))
    }

    #[test]
    fn ready_done_beats_a_ready_cancel() {
        // Both arms are ready at the same instant; the completion arm is biased
        // first, so an already-reaped child's result always wins — a deadline or
        // a cancel landing then cannot turn a finished call into a stopped one.
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let (signal, handle) = cancel_pair();
        done_tx.send(done_failed()).expect("queue the done message");
        handle.send();
        let wake = await_wake(&done_rx, Some(&signal), Duration::ZERO, Instant::now());
        assert!(
            matches!(wake, Wake::Done(_)),
            "the done arm must win over a ready cancel"
        );
    }

    #[test]
    fn cancel_sent_after_the_wait_returned_cannot_change_that_outcome() {
        // The verdict is the FIRST wake: a cancel that lands once the wait has
        // already seen the completion is simply a later message (the next wait on
        // these channels would see it; this one cannot).
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let (signal, handle) = cancel_pair();
        done_tx.send(done_failed()).expect("queue the done message");
        let first = await_wake(&done_rx, Some(&signal), Duration::ZERO, Instant::now());
        handle.send();
        assert!(
            matches!(first, Wake::Done(_)),
            "a cancel arriving after the completion is not part of this verdict"
        );
    }

    #[test]
    fn a_disconnected_cancel_channel_does_not_stop_the_wait() {
        // Only a received `()` is a cancel. A dropped handle means the requester
        // is gone and the call may still deliver a real result — so the wait
        // falls through to its timer arm rather than reporting a cancel.
        let (_done_tx, done_rx) = crossbeam_channel::bounded::<std::io::Result<ExitStatus>>(1);
        let signal = CancelSignal::never();
        let wake = await_wake(&done_rx, Some(&signal), Duration::ZERO, Instant::now());
        assert!(
            matches!(wake, Wake::Deadline),
            "a disconnected cancel must not be reported as a cancel"
        );
    }

    #[test]
    fn a_disconnected_cancel_channel_still_reports_a_completion() {
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let signal = CancelSignal::never();
        done_tx.send(done_failed()).expect("queue the done message");
        let wake = await_wake(
            &done_rx,
            Some(&signal),
            Duration::from_secs(600),
            Instant::now(),
        );
        assert!(matches!(wake, Wake::Done(_)));
    }

    #[test]
    fn the_timer_arm_fires_once_the_budget_is_spent() {
        // An exhausted budget is an `after(Duration::ZERO)` timer, so the deadline
        // arm is ready immediately — no time passes.
        let (_done_tx, done_rx) = crossbeam_channel::bounded::<std::io::Result<ExitStatus>>(1);
        let wake = await_wake(&done_rx, None, Duration::ZERO, Instant::now());
        assert!(matches!(wake, Wake::Deadline));
    }

    #[test]
    fn a_ready_cancel_beats_the_expired_timer() {
        // The cancel arm is listed before the timer, so a stop the call asked for
        // is reported as a cancel rather than as a timeout when both are ready.
        let (_done_tx, done_rx) = crossbeam_channel::bounded::<std::io::Result<ExitStatus>>(1);
        let (signal, handle) = cancel_pair();
        handle.send();
        let wake = await_wake(&done_rx, Some(&signal), Duration::ZERO, Instant::now());
        assert!(matches!(wake, Wake::Cancelled));
    }

    /// A cancel that fires once the child is already running keeps the post-spawn
    /// shape: the wait reports a cancel, the tree is killed, and `run_child`
    /// returns `Some(Stop::Cancelled)` with the captured output. The pre-spawn
    /// latch gate must not take that path over — a running child is stopped, never
    /// refused — which is why the gate is read before the spawn only and the wait
    /// stays purely channel-driven. (The end-to-end version, with a real process
    /// killed and reaped, is `tests/it/tool_subprocess_cancel.rs`'s
    /// `a_cancelled_shell_call_kills_its_process_group`.)
    #[test]
    fn a_cancel_that_fires_mid_run_is_still_reported_as_a_stop() {
        let (_done_tx, done_rx) = crossbeam_channel::bounded::<std::io::Result<ExitStatus>>(1);
        let (signal, handle) = cancel_pair();
        handle.send();
        let wake = await_wake(
            &done_rx,
            Some(&signal),
            Duration::from_secs(600),
            Instant::now(),
        );
        assert!(
            matches!(wake, Wake::Cancelled),
            "a latched signal whose wakeup is queued must still stop the running child"
        );
        // The latch and the wakeup are the same event: whichever of the two a
        // caller consults, it learns the call is cancelled.
        assert!(signal.is_cancelled());
    }

    #[test]
    fn a_dead_reaper_is_reported_as_a_failed_wait() {
        // A reaper thread that exited without reporting must not hang the wait:
        // the disconnected completion channel becomes a `wait` failure.
        let (done_tx, done_rx) = crossbeam_channel::bounded::<std::io::Result<ExitStatus>>(1);
        drop(done_tx);
        let wake = await_wake(&done_rx, None, Duration::from_secs(600), Instant::now());
        assert!(matches!(wake, Wake::Done(Err(_))));
    }

    // ── the pre-spawn cancel gate ────────────────────────────────────────
    //
    // `run_child` refuses to start a child for a call that is already cancelled.
    // The program below cannot exist, so an *attempted* spawn fails with the OS's
    // "not found" and a *refused* spawn fails with the cancel message — which is
    // what lets these tests tell the two apart without starting a process.

    /// Run [`run_child`] against a program that cannot exist, so the returned
    /// error names which path was taken: the cancel gate or the OS.
    fn run_unspawnable(
        cancel: Option<&CancelSignal>,
    ) -> Result<(Output, Option<Stop>), ToolExecError> {
        let mut cmd = std::process::Command::new("/nonexistent/choreo-test-program-3f9a2");
        run_child(SpawnSpec {
            cmd: &mut cmd,
            budget: Duration::from_secs(5),
            cancel,
            kill: KillPolicy::hard(),
            output: OutputMode::Buffered,
            framing: RecordFraming::none(),
        })
    }

    /// A call cancelled before the step starts must not spawn anything, and the
    /// error must say so.
    ///
    /// The unspawnable program is the proof of the refusal: had the gate been
    /// missed, the error would be the OS's ENOENT for that path instead of the
    /// cancellation, and the tool would have reported a broken binary for a call
    /// the user stopped.
    #[test]
    fn a_latched_cancel_refuses_to_spawn() {
        let (signal, handle) = cancel_pair();
        handle.send();

        let Err(error) = run_unspawnable(Some(&signal)) else {
            panic!("a latched cancel must refuse the spawn");
        };
        assert!(
            error.to_string().contains("cancelled"),
            "the error must name the cancel: {error}"
        );
        assert!(
            !error.to_string().contains("nonexistent"),
            "the program path must never appear in a cancellation message: {error}"
        );
        assert!(
            !error.to_string().contains("No such file"),
            "the spawn must not have been attempted: {error}"
        );
    }

    /// The gate reads the latch, not the queue — the case that swallowed a
    /// cancel: the first child of the call consumed the wakeup, so the queue is
    /// empty while the call stays cancelled. A second child must still be refused.
    #[test]
    fn a_cancel_survives_being_consumed_still_refuses_the_next_child() {
        let (signal, handle) = cancel_pair();
        handle.send();
        // The earlier child's wait takes the one wakeup.
        assert_eq!(signal.receiver().try_recv(), Ok(()));

        let Err(error) = run_unspawnable(Some(&signal)) else {
            panic!("a consumed cancel must still refuse the next child");
        };
        assert!(
            error.to_string().contains("cancelled"),
            "the latch, not the empty queue, must answer for the call: {error}"
        );
    }

    /// The gate is not a blanket refusal: with a live call the spawn is attempted
    /// and the OS error surfaces unchanged, so a broken binary still reports as a
    /// broken binary.
    #[test]
    fn a_live_call_attempts_the_spawn() {
        let (signal, _handle) = cancel_pair();

        let Err(error) = run_unspawnable(Some(&signal)) else {
            panic!("a program that cannot exist must fail to spawn");
        };
        assert!(
            !error.to_string().contains("cancelled"),
            "the spawn must have been attempted: {error}"
        );
        // The OS's own failure, not the gate's message: `std` renders a spawn
        // failure as the platform error text plus its code.
        assert!(
            error.to_string().contains("os error"),
            "a live call's failure must be the spawn's: {error}"
        );
        assert!(!signal.is_cancelled(), "a live call stays live");
    }

    /// A call with no signal at all (a direct or test call) has nothing to
    /// consult, so the spawn always proceeds — `None` is not "cancelled".
    #[test]
    fn a_call_with_no_signal_attempts_the_spawn() {
        let Err(error) = run_unspawnable(None) else {
            panic!("a program that cannot exist must fail to spawn");
        };
        assert!(
            !error.to_string().contains("cancelled"),
            "a missing signal must not read as a cancel: {error}"
        );
    }

    // ── the kill policy ──────────────────────────────────────────────────

    #[test]
    fn for_reason_picks_the_style_by_trigger() {
        let grace = Duration::from_millis(1000);
        let policy = KillPolicy::cancellable(grace);
        assert_eq!(
            policy.for_reason(Stop::Cancelled),
            Kill::Graceful { grace },
            "a cancel is a request to stop now, so the tree gets a grace to flush"
        );
        assert_eq!(
            policy.for_reason(Stop::TimedOut),
            Kill::Hard,
            "an expired deadline means the budget was already ignored"
        );

        let hard = KillPolicy::hard();
        assert_eq!(hard.for_reason(Stop::Cancelled), Kill::Hard);
        assert_eq!(hard.for_reason(Stop::TimedOut), Kill::Hard);
        // `Finished` never stops a child; the answer is total so a caller holding
        // a `Stop` by value needs no second branch.
        assert_eq!(hard.for_reason(Stop::Finished), Kill::Hard);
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

    // ── the pipe drains ──────────────────────────────────────────────────

    #[test]
    #[cfg(unix)]
    fn drain_fd_reads_to_eof_without_stop_signal() {
        // A pipe whose write end is closed immediately: drain_fd must return
        // everything without needing a stop signal. Deterministic — the data is
        // buffered and EOF is signalled by drop, so no real time passes
        // (poll_ms = 0).
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(b"line1\nline2\n").expect("write");
        drop(writer); // EOF

        let (_stop_tx, stop_rx) = mpsc::channel::<()>();
        let got = drain_fd(
            reader,
            &stop_rx,
            Duration::ZERO,
            &mut |_| {},
            DrainAccumulate::None,
        );
        assert_eq!(got, b"line1\nline2\n");
    }

    #[test]
    #[cfg(unix)]
    fn drain_fd_captures_output_larger_than_one_chunk() {
        // More than one 8 KiB drain chunk: the non-blocking inner loop must
        // consume every buffered byte before EOF without losing any. All the data
        // is written and the writer closed before the drain starts, so the test
        // is fully deterministic.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let payload = vec![b'x'; 20 * 1024];
        writer.write_all(&payload).expect("write");
        drop(writer); // EOF

        let (_stop_tx, stop_rx) = mpsc::channel::<()>();
        let got = drain_fd(
            reader,
            &stop_rx,
            Duration::ZERO,
            &mut |_| {},
            DrainAccumulate::None,
        );
        assert_eq!(got, payload);
    }

    #[test]
    #[cfg(unix)]
    fn drain_fd_stops_when_signalled_even_with_open_writer() {
        // A pipe whose write end stays open simulates a surviving grandchild
        // holding the shell's stdout pipe after the direct child is reaped.
        // Signalling the stop channel must end the drain promptly instead of
        // waiting for the writer to close, and already-buffered data is still
        // returned. poll_ms = 0 keeps the test free of real-time waits.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(b"hello").expect("write");
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        stop_tx.send(()).expect("signal stop");

        let got = drain_fd(
            reader,
            &stop_rx,
            Duration::ZERO,
            &mut |_| {},
            DrainAccumulate::None,
        );
        assert_eq!(
            got, b"hello",
            "buffered data must be drained before stopping"
        );
        drop(writer);
    }

    #[test]
    #[cfg(unix)]
    fn drain_fd_caps_accumulation_at_requested_limit() {
        // The accumulation cap must bound the returned buffer while still
        // consuming every byte (no pipe deadlock) and invoking on_data for each
        // chunk. Deterministic — all data is buffered and EOF is signalled by
        // drop before the drain starts (poll_ms = 0). The payload must stay under
        // the OS pipe buffer (16 KiB on macOS, 64 KiB on Linux) or the blocking
        // write_all would deadlock against a drain that has not started yet.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let payload = vec![b'x'; 12 * 1024];
        writer.write_all(&payload).expect("write");
        drop(writer); // EOF

        let (_stop_tx, stop_rx) = mpsc::channel::<()>();
        let mut seen = 0usize;
        let got = drain_fd(
            reader,
            &stop_rx,
            Duration::ZERO,
            &mut |chunk: &[u8]| seen += chunk.len(),
            DrainAccumulate::Capped(8 * 1024),
        );
        assert_eq!(got.len(), 8 * 1024, "accumulation must stop at the cap");
        assert_eq!(
            seen,
            payload.len(),
            "on_data must still observe every byte past the cap"
        );
    }

    #[test]
    fn forward_complete_lines_splits_lines_and_folds_crlf() {
        let mut pending: Vec<u8> = Vec::new();
        let mut lines: Vec<Vec<u8>> = Vec::new();
        forward_complete_lines(b"a\r\nb", &mut pending, &mut |l| lines.push(l));
        // "a\r\n" is a complete line (CRLF folded to LF); "b" stays pending.
        assert_eq!(lines, vec![b"a\n".to_vec()]);
        assert_eq!(pending, b"b");

        forward_complete_lines(b"\nc", &mut pending, &mut |l| lines.push(l));
        assert_eq!(lines, vec![b"a\n".to_vec(), b"b\n".to_vec()]);
        assert_eq!(pending, b"c");

        // Final flush at EOF emits the unterminated remainder.
        if !pending.is_empty() {
            lines.push(std::mem::take(&mut pending));
        }
        assert_eq!(lines, vec![b"a\n".to_vec(), b"b\n".to_vec(), b"c".to_vec()]);
    }

    #[test]
    fn forward_complete_lines_flushes_oversized_unterminated_lines() {
        // A child that never emits a newline must not balloon daemon memory: the
        // pending buffer is flushed forward in partial chunks (each at most the
        // threshold) as soon as it grows past MAX_PENDING_LINE_BYTES. The byte
        // stream is unchanged — only the chunking differs.
        let mut pending: Vec<u8> = Vec::new();
        let mut parts: Vec<Vec<u8>> = Vec::new();
        forward_complete_lines(
            &vec![b'x'; MAX_PENDING_LINE_BYTES * 3],
            &mut pending,
            &mut |l| parts.push(l),
        );
        let mut merged: Vec<u8> = parts.iter().flatten().copied().collect();
        merged.extend_from_slice(&pending);
        assert_eq!(
            merged.len(),
            MAX_PENDING_LINE_BYTES * 3,
            "no bytes lost across the partial flushes"
        );
        assert!(
            parts.iter().all(|p| p.len() <= MAX_PENDING_LINE_BYTES),
            "no partial chunk may exceed the threshold"
        );
        assert!(pending.is_empty(), "pure 'x' input leaves nothing pending");

        // A CRLF whose `\r` is flushed inside a partial chunk (the `\n` arrives
        // in a later chunk) must still fold: the flush holds the trailing `\r`
        // back so the fold can happen.
        let mut pending: Vec<u8> = vec![b'x'; MAX_PENDING_LINE_BYTES - 1];
        let mut parts = Vec::new();
        forward_complete_lines(b"\r", &mut pending, &mut |l| parts.push(l));
        assert_eq!(parts, vec![vec![b'x'; MAX_PENDING_LINE_BYTES - 1]]);
        assert_eq!(pending, b"\r", "trailing CR held back for CRLF folding");
        forward_complete_lines(b"\n", &mut pending, &mut |l| parts.push(l));
        assert_eq!(parts[1], b"\n", "the held-back CR folds with the LF");
        assert_eq!(pending, [] as [u8; 0]);
    }

    #[test]
    fn forward_complete_lines_holds_back_partial_utf8_at_flush() {
        // A multi-byte char split across the flush boundary must be held back
        // whole: the emitted chunks stay valid UTF-8, so the client's per-chunk
        // lossy decode never renders a replacement char where the final record (a
        // whole-stream decode) shows the real character. Deterministic — pure
        // byte-buffer manipulation, no I/O.
        let mut pending: Vec<u8> = vec![b'x'; MAX_PENDING_LINE_BYTES - 2];
        let mut parts: Vec<Vec<u8>> = Vec::new();
        // Two of the three bytes of € (U+20AC: E2 82 AC) cross the threshold: the
        // flush must hold the partial char back instead of splitting it.
        forward_complete_lines(b"\xe2\x82", &mut pending, &mut |l| parts.push(l));
        assert_eq!(
            parts,
            vec![vec![b'x'; MAX_PENDING_LINE_BYTES - 2]],
            "the complete prefix is flushed; nothing past it"
        );
        assert_eq!(pending, b"\xe2\x82", "partial char held back whole");

        // The final byte completes the char; the EOF flush emits it whole.
        forward_complete_lines(b"\xac", &mut pending, &mut |l| parts.push(l));
        assert!(
            !pending.is_empty(),
            "the char is still pending (no newline)"
        );
        let joined: Vec<u8> = parts.concat();
        assert_eq!(
            joined.len(),
            MAX_PENDING_LINE_BYTES - 2,
            "no bytes lost across the flush"
        );
        // The pending € completes the stream; a whole-stream decode sees the real
        // char, never a replacement.
        let stream: Vec<u8> = joined
            .into_iter()
            .chain(std::mem::take(&mut pending))
            .collect();
        assert_eq!(
            String::from_utf8_lossy(&stream),
            format!("{}€", "x".repeat(MAX_PENDING_LINE_BYTES - 2)),
            "chunks must join back into the original valid UTF-8"
        );
    }

    // ── the streaming byte cap ───────────────────────────────────────────

    #[test]
    fn stream_byte_cap_accumulates_what_it_forwards() {
        // The forwarder must append every forwarded byte — and the marker, when
        // it fires — to the accumulated body in send order, so the recorded
        // result is byte-identical to the live view.
        let (tx, rx) = crossbeam_channel::unbounded::<Vec<u8>>();
        let (_abort_tx, abort_rx) = crossbeam_channel::bounded::<()>(1);
        let mut cap = StreamByteCap::new(10, tx, abort_rx);
        let mut out = Vec::new();

        assert!(cap.push(b"abcd", &mut out));
        assert!(cap.push(b"0123456789", &mut out));
        assert!(cap.push(b"xyz", &mut out));

        let streamed: Vec<u8> = rx.try_iter().flatten().collect();
        assert_eq!(
            out, streamed,
            "recorded body must equal the forwarded stream"
        );
        assert_eq!(out, b"abcd012345\n...[truncated]");
    }

    #[test]
    fn stream_byte_cap_abort_interrupts_a_blocked_send() {
        // A full output channel (stalled subscriber) must not wedge the tool: the
        // abort signal — sent when a stop lands — wakes the blocked send, and
        // `push` reports false so the caller stops. Deterministic: the channel is
        // filled before the abort is queued, so `push` blocks in `select!` and
        // the queued abort wins (no time-based waits).
        let (tx, rx) = crossbeam_channel::bounded::<Vec<u8>>(1);
        let (abort_tx, abort_rx) = crossbeam_channel::bounded::<()>(1);
        let mut cap = StreamByteCap::new(100, tx.clone(), abort_rx);
        let mut out = Vec::new();

        // Fill the channel: the next send must block.
        tx.try_send(b"full".to_vec()).expect("fill channel");
        abort_tx.send(()).expect("queue abort");
        assert!(
            !cap.push(b"blocked", &mut out),
            "abort must interrupt a blocked send"
        );
        // The client-side chunk stays queued; the aborted chunk was neither
        // delivered nor accumulated.
        assert_eq!(rx.try_recv().expect("queued chunk"), b"full");
        assert!(rx.try_recv().is_err(), "aborted send must not deliver");
        assert!(out.is_empty(), "aborted send must not be accumulated");
    }

    #[test]
    fn stream_byte_cap_abort_disconnect_does_not_stop_streaming() {
        // The abort sender is dropped when the run ends — on NORMAL completion
        // too. A DISCONNECTED abort channel must not be treated as an abort:
        // doing so would silently truncate any tool whose streamed output fills
        // the bounded streaming channel, because the merger's blocked forward
        // would see the recv arm become immediately ready the instant the child
        // finished (a real truncation bug, exposed by large-output tools like
        // `seq 1 10000` under backpressure).
        let (tx, rx) = crossbeam_channel::bounded::<Vec<u8>>(1);
        let (abort_tx, abort_rx) = crossbeam_channel::bounded::<()>(1);
        let mut cap = StreamByteCap::new(100, tx.clone(), abort_rx);
        let mut out = Vec::new();
        drop(abort_tx); // the run ended normally — the abort channel is dead

        // Fill the channel so the next push must block in the select. The
        // consumer stays blocked (it waits for BOTH messages), so the send arm
        // completes once it drains the first — the disconnected abort arm is
        // ignored, not honored. No time-based waits: the select blocks only until
        // the ready consumer drains.
        tx.try_send(b"full".to_vec()).expect("fill channel");
        let consumer = std::thread::spawn(move || {
            let first = rx.recv().unwrap();
            let second = rx.recv().unwrap();
            (first, second)
        });
        assert!(
            cap.push(b"more", &mut out),
            "a disconnected abort channel must not stop the stream"
        );
        let (first, second) = consumer.join().expect("consumer");
        assert_eq!(first, b"full");
        assert_eq!(second, b"more");
        assert_eq!(out, b"more", "the delayed chunk must still be accumulated");
    }

    // ── the drain handoff ────────────────────────────────────────────────

    #[test]
    #[cfg(unix)]
    fn merged_streams_preserve_each_streams_line_order() {
        // Two pre-filled pipes drained concurrently into one merge channel (the
        // `StreamedDrains` pattern via the shared `spawn_line_drain` helper): the
        // merged sequence must be a valid interleaving — each stream's lines keep
        // their relative order no matter how the scheduler interleaves the two
        // drains. Deterministic: all data is buffered before the drains start and
        // EOF is signalled by dropping the writers, so the drains return
        // immediately (no real time passes).
        let (out_r, mut out_w) = std::io::pipe().expect("pipe");
        let (err_r, mut err_w) = std::io::pipe().expect("pipe");
        out_w.write_all(b"o1\no2\no3\n").expect("write stdout");
        err_w.write_all(b"e1\ne2\n").expect("write stderr");
        drop(out_w);
        drop(err_w);

        let (merge_tx, merge_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
        let (_out_stop_tx, out_stop_rx) = mpsc::channel::<()>();
        let (_err_stop_tx, err_stop_rx) = mpsc::channel::<()>();
        let t1 = spawn_line_drain(out_r, out_stop_rx, merge_tx.clone());
        let t2 = spawn_line_drain(err_r, err_stop_rx, merge_tx.clone());
        // The drains deliver a completion message over their channel before the
        // thread exits (see `spawn_line_drain`); wait for it, then reap.
        t1.1.recv().expect("stdout drain completion");
        t2.1.recv().expect("stderr drain completion");
        t1.0.join().expect("stdout drain");
        t2.0.join().expect("stderr drain");
        drop(merge_tx);

        let merged: Vec<String> = merge_rx
            .try_iter()
            .map(String::from_utf8_lossy_owned)
            .collect();
        let outs: Vec<String> = merged
            .iter()
            .filter(|l| l.starts_with('o'))
            .cloned()
            .collect();
        let errs: Vec<String> = merged
            .iter()
            .filter(|l| l.starts_with('e'))
            .cloned()
            .collect();
        assert_eq!(
            outs,
            vec!["o1\n", "o2\n", "o3\n"],
            "stdout lines keep their relative order"
        );
        assert_eq!(errs, vec!["e1\n", "e2\n"], "stderr lines keep their order");
        assert_eq!(merged.len(), 5, "every line from both streams is merged");
    }

    #[test]
    #[cfg(unix)]
    fn collect_capped_drain_detaches_when_drain_never_delivers() {
        // A drain that never delivers (a surviving grandchild keeping the pipe
        // producing past the completion grace) must not hang the caller: the wait
        // is bounded, and past it the handle is dropped (the thread detaches and
        // exits on its own once the survivor does). Deterministic — a zero grace
        // fires the timeout immediately, no time passes.
        let (done_tx, done_rx) = mpsc::channel::<Vec<u8>>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            // Hold the sender alive forever to simulate a wedged drain; the
            // completion message is never sent. Block on the release channel so
            // the test can let the (detached) thread exit cleanly.
            let _done_tx = done_tx;
            let _ = release_rx.recv();
        });
        let got = collect_capped_drain(Some((handle, done_rx)), Duration::ZERO);
        assert!(
            got.is_none(),
            "a never-delivering drain must detach, not hang"
        );
        // Release the wedged drain so the detached thread exits promptly.
        release_tx.send(()).expect("release wedged drain");
    }

    #[test]
    #[cfg(unix)]
    fn collect_line_drains_detaches_when_drain_never_delivers() {
        // Same wedged-drain contract as the buffered path: line drains that never
        // deliver must be detached, not awaited forever.
        let (done_tx1, done_rx1) = mpsc::channel::<()>();
        let (rel1_tx, rel1_rx) = mpsc::channel::<()>();
        let h1 = std::thread::spawn(move || {
            let _done_tx1 = done_tx1;
            let _ = rel1_rx.recv();
        });
        let (done_tx2, done_rx2) = mpsc::channel::<()>();
        let (rel2_tx, rel2_rx) = mpsc::channel::<()>();
        let h2 = std::thread::spawn(move || {
            let _done_tx2 = done_tx2;
            let _ = rel2_rx.recv();
        });
        collect_line_drains((h1, done_rx1), (h2, done_rx2), Duration::ZERO);
        rel1_tx.send(()).expect("release stdout drain");
        rel2_tx.send(()).expect("release stderr drain");
    }
}
