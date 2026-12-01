//! The one way a tool spawns a subprocess, and the only place a tool's process
//! tree is killed.
//!
//! Three concerns live here, split so each can be read on its own:
//!
//! - `platform` owns the **spawn and the signal**: the pre-exec hardening
//!   (`setup_child`: env sanitization, process-group isolation, and
//!   `PR_SET_PDEATHSIG` on Linux) plus the platform kill switches (a pidfd-pinned
//!   `killpg` on Unix, a Job Object on Windows).
//! - `drain` owns **pipes and output**: the bounded stdout/stderr drains, the
//!   interleaving line merger, and the byte caps that keep a streamed run's
//!   recorded body identical to what the client saw live.
//! - this module owns the **lifecycle decision**: [`run_child`] applies the
//!   hardening, starts the drains, waits over exit / cancel / deadline, and
//!   reports the stop.
//!
//! [`shell_util`](super::shell_util) keeps the shell tool's own side — which
//! binary to run and how a shell record is framed — and the shell spawn helpers
//! there are thin wrappers over [`run_child`].
//!
//! # The stop tri-state
//!
//! A run ends one of three ways, reported as `Option<Stop>`: `None` when the
//! child exited on its own (a real result, to be rendered as one),
//! `Some(Stop::TimedOut)` when the budget expired, and `Some(Stop::Cancelled)`
//! when the call's cancel signal fired. The three stay distinct because callers
//! render them differently, and because a stop is only reported for a child that
//! was still running when its trigger fired: one that had already terminated
//! keeps its real result (see `watch`).
//!
//! Windows' graceful stop carries that rule through its grace, because it is the
//! one stop that sends nothing up front: the grace is a wait, so a child that
//! finishes while it runs was never killed and keeps its real result (see
//! [`Stopped`]).
//!
//! # One wait, three arms
//!
//! [`run_child`] watches one child with a single `select_biased!` over three
//! arms — the exit notice, the cancel signal, then an exact timer for the
//! remaining budget. The exit arm is first because a child that has already
//! terminated must report its real result: a deadline or a cancel landing at
//! that instant cannot turn a finished command into a stopped one, and a trigger
//! that fires while the notice is already queued reaps the child instead of
//! signalling it. A **disconnected** cancel channel is not a cancel (only a
//! received `()` is), and a dead reaper is reported as a failed wait rather than
//! waited on forever.
//!
//! # One budget per call
//!
//! A tool's budget is the whole call's, not one allowance per child: `run_riscv`
//! formats, probes, then builds under a single number, and `run_series` runs one
//! sub-tool after another. A caller therefore arms each child with the step's own
//! ceiling clamped to what the call has left (`clamp_to_remaining`), so a later
//! child gets the remainder rather than a fresh copy of the budget. The deadline
//! the remainder is measured from lives on the call's context
//! (`ToolContext::deadline`).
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
//! The refusal is a variant of its own ([`SpawnError::Cancelled`]), not a message:
//! a caller that received one string for both shapes would have to ask the latch
//! afterwards whether a failed spawn was really a cancel, and that guess is wrong
//! exactly when the two coincide — a step that genuinely could not start on a call
//! that was also cancelled. With the shapes kept apart, every tool renders the
//! cancel in the one shared stop vocabulary (`super::run::spawn_error`) under the
//! name of the step that never ran, and reports a real failure as itself.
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
//!
//! # The tree stays addressable through the grace
//!
//! A group signal addresses the tree by the leader's pid, which *is* the group
//! id, so that id has to stay allocated for as long as the escalation may still
//! need it. The reaper therefore never reaps on its own: it reports that the
//! child has terminated and then waits for this side to release the reap. The
//! leader is a zombie — no longer running, but still holding its pid — through
//! the whole `SIGTERM` → grace → `SIGKILL` escalation, which is what lets the
//! final sweep reach a grandchild that ignored the `SIGTERM`. (A child stuck in
//! uninterruptible sleep is the one case that outlasts it: no signal is
//! delivered until the kernel lets the process run, so the final reap waits for
//! the kernel.)

mod drain;
mod platform;

use self::drain::{BufferedDrains, Sink, StreamedDrains};
use self::platform::{Isolation, await_child_exit, setup_child, stop_tree};
use super::ToolExecError;
use super::cancel::CancelSignal;
use crossbeam_channel::{Receiver, Sender};
use std::process::{Child, Command, ExitStatus, Output};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// Why a child stopped.
///
/// Reported as `Option<Stop>` by [`run_child`], where `None` is a child that exited
/// on its own and must be rendered as a real result — so the variants here are only
/// the two stop triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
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
    /// `SIGTERM` the group, then `SIGKILL` the group after `grace`.
    ///
    /// The grace is bounded by the leader's exit notice, not by a fixed wait: a
    /// tree that is already gone is swept at once (see `platform::stop_tree`).
    /// Windows has no group signal to send, so the grace is a wait: it is time
    /// for the child to finish on its own before the Job Object is terminated,
    /// and a child that does keeps its real result (see `Stopped`).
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
}

/// What one stop attempt actually did, so the caller can tell a signalled tree
/// from a child that had already finished before anything was sent.
pub(super) enum Stopped {
    /// A signal (or a Job Object termination) was sent to the tree.
    Signalled,
    /// Nothing reached the tree: the leader was already gone, so there was no
    /// process group left to address safely.
    Past,
    /// The child finished on its own while the grace ran, before anything was
    /// sent — its real result stands. Only Windows' graceful stop can report
    /// this, because it is the one stop that sends nothing up front.
    // Nothing constructs this on Unix, where the `SIGTERM` goes out before the
    // grace and the answer is therefore always `Signalled` or `Past`. The
    // variant stays in the shared enum so `watch` decides on one type rather
    // than on two `#[cfg]`-split copies of the same match; the dead-code warning
    // there is real and expected, not a stale suppression.
    #[cfg_attr(not(windows), expect(dead_code))]
    FinishedFirst,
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

/// Reserved bytes of record framing that a caller will add around a streamed
/// body — the `$ {cmd}\n` header, the worst-case exit-code footer, and the
/// truncation markers. [`SpawnSpec::framing`] carries it so the stream budget
/// excludes exactly the bytes the record will add, which makes the cap the
/// caller applies at format time a no-op: the recorded body then contains
/// exactly the bytes that were streamed, truncation marker included.
///
/// A newtype (rather than a raw `usize`) so a caller cannot pass an arbitrary
/// reservation: the shell group derives its value from the *same* display
/// command it will format (`RecordFraming::shell`), so the
/// reserved and the actual framing cannot drift. Direct callers that format the
/// output themselves use [`RecordFraming::none`].
#[derive(Debug, Clone, Copy)]
pub struct RecordFraming(pub(super) usize);

impl RecordFraming {
    /// No record framing: the stream caps at the full
    /// [`MAX_TOOL_OUTPUT_BYTES`](super::MAX_TOOL_OUTPUT_BYTES) budget (the caller
    /// formats the output without a reserved frame).
    #[must_use]
    pub const fn none() -> Self {
        Self(0)
    }

    /// The number of framing bytes reserved inside the stream budget.
    pub(crate) const fn bytes(self) -> usize {
        self.0
    }
}

/// Everything one child run needs.
pub struct SpawnSpec<'a> {
    /// The command to spawn. [`run_child`] applies the child hardening to it, so
    /// it may not arrive pre-hardened (see the module docs).
    pub cmd: &'a mut Command,
    /// How long this child may run before the deadline arm fires — the time this
    /// call has left, clamped by the tool's own ceiling for this step (see
    /// `clamp_to_remaining`). Deriving it from the call's deadline rather than
    /// handing over the call's whole budget is what keeps "the turn gave up" and
    /// "the process was killed" from drifting apart across a call that runs
    /// several children in sequence.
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

/// The budget in whole milliseconds, saturating rather than truncating: a budget
/// beyond `u64::MAX` milliseconds is not worth a lossy label.
///
/// The one conversion for every place a budget reaches either a log line or a
/// model-facing record, so the two can never round the same number differently.
pub(super) fn budget_millis(budget: Duration) -> u64 {
    u64::try_from(budget.as_millis()).unwrap_or(u64::MAX)
}

/// A child's budget: the step's own ceiling, clamped to what the call has left.
///
/// A tool's *ceiling* is how long one step of it may take in isolation; the call's
/// *deadline* is how long the whole call has. A child is armed with the smaller,
/// so a multi-child call (`run_riscv` formats, probes, then builds; `run_series`
/// runs one sub-tool after another) spends one budget rather than one per child,
/// and no step can outlive the call that asked for it.
///
/// `remaining` is `None` for a call with no dispatcher behind it (a direct or
/// test call), which is unbounded: the ceiling stands alone. A spent deadline is
/// `Duration::ZERO`, which arms the timer arm immediately rather than starting a
/// child the call has no time for.
pub(crate) fn clamp_to_remaining(budget: Duration, remaining: Option<Duration>) -> Duration {
    remaining.map_or(budget, |remaining| budget.min(remaining))
}

/// Why [`run_child`] produced no output.
///
/// Two user actions, kept apart by the type rather than described by a message: a
/// cancel that arrived before the spawn ran nothing at all, while a failure tried
/// to start a child (or did start one) and something went wrong. A single string
/// for both would force every caller to ask the call's latch afterwards which one
/// it got — a guess that reports a cancel for a spawn that genuinely broke on a
/// call that happened to be cancelled too.
#[derive(Debug)]
pub enum SpawnError {
    /// The call was already cancelled when the step reached the spawn, so nothing
    /// ran. Typed rather than a message so a caller cannot mistake a cancel for a
    /// broken binary, and so every tool reports it in the shared stop vocabulary.
    Cancelled,
    /// The child could not be spawned, its platform isolation could not be
    /// installed, a streamed run's pipes were not piped, or the wait failed.
    Failed(ToolExecError),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // The step-less fallback, for a caller that flattens the error instead
            // of naming its step through `tools::run::spawn_error` (a test, a log
            // line). It still says a cancel rather than naming a program that was
            // never run.
            Self::Cancelled => f.write_str("the call was cancelled before this step started"),
            Self::Failed(error) => write!(f, "{error}"),
        }
    }
}

// The wrapped failure is this type's source, so a caller that prints a
// `SpawnError` with its cause chain still reaches the OS error underneath. The
// cancel has none: nothing ran, so there is nothing deeper to report.
impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Failed(error) => Some(error),
        }
    }
}

// Every `?`-able failure in [`run_child`]'s body is one of these two, so both
// arrive as `Failed` without the body restating it at each site. The reverse
// conversion (a `SpawnError` into a `ToolExecError`) deliberately does not exist:
// that would let a call site keep the generic text instead of naming its step.
impl From<ToolExecError> for SpawnError {
    fn from(error: ToolExecError) -> Self {
        Self::Failed(error)
    }
}

impl From<std::io::Error> for SpawnError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Spawn one child, watch it, and stop its whole tree when the call is cancelled
/// or the budget expires.
///
/// Returns the captured output and why it stopped (`None` = exited on its own).
///
/// # Errors
///
/// Returns [`SpawnError::Cancelled`] when the call is **already cancelled** — the
/// latch is read before anything is spawned, so a child that must not run never
/// exists — and [`SpawnError::Failed`] when the child cannot be spawned, the
/// platform kill switch cannot be installed, a streamed run's pipes were not piped,
/// or waiting for the child fails.
///
/// The cancellation refusal deliberately returns no [`Output`]. A caller that
/// renders a [`Stop`] never reads the status, and a call cancelled this early is
/// reported as cancelled by the dispatcher itself (`tool '<name>' cancelled`), so
/// a synthesized exit status would be a value nothing consumes — and a fabricated
/// success code would be the one shape a caller could mistake for a real result.
/// A cancel that arrives *after* the spawn keeps the other shape: the wait arms,
/// the tree is killed, and `Stop::Cancelled` comes back with the captured output.
///
/// The two failure shapes are separate variants, never one message, so a caller
/// names the step that did not run and takes the cancel from the return value
/// rather than from a second look at the latch (see `super::run::spawn_error` for
/// the one mapping into the model-facing vocabulary).
pub fn run_child(spec: SpawnSpec<'_>) -> Result<(Output, Option<Stop>), SpawnError> {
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
        return Err(SpawnError::Cancelled);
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
    let isolation = Isolation::unix(&child);
    #[cfg(windows)]
    let isolation = Isolation::windows(&mut child)?;
    // The spawn log carries the pid and the budget only: never the program, the
    // argv, or anything else a tool's arguments could put a secret in.
    debug!(
        pid = isolation.pid(),
        budget_ms = budget_millis(budget),
        "tool child started"
    );

    // The pipes are taken before the reaper owns the child: `wait` needs `&mut
    // Child`, and the drains must be running before the wait begins. The reaper
    // also takes the pid, which is the process-group id it keeps allocated by
    // not reaping (see "The tree stays addressable through the grace").
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut reaper = Reaper::spawn(child, isolation.pid());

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
    // The drains' own failure becomes `Failed` like every other one: a run that
    // could not finish reporting its output never produced a result either.
    sink.finish(&isolation, watched).map_err(SpawnError::from)
}

/// One child's finished state.
pub(super) struct Watched {
    /// Why it stopped: `None` when it exited on its own.
    pub(super) stop: Option<Stop>,
    /// The status `wait` reported — `Err` when the wait itself failed.
    pub(super) status: std::io::Result<ExitStatus>,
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
    let stop = match await_wake(reaper.exited(), cancel, budget, started) {
        // The child terminated on its own: its real result always wins.
        Wake::Exited => return finished(reaper),
        Wake::ReaperDied => {
            // The wait itself never reported, so the child's state is unknown:
            // kill the tree rather than leave a process running behind an error
            // return, and report the failed wait as the result.
            let _ = stop_tree(isolation, Kill::Hard, reaper);
            return finished(reaper);
        }
        Wake::Cancelled => Stop::Cancelled,
        Wake::Deadline => Stop::TimedOut,
    };

    // A stop trigger fired — but it is only a stop if the child was still running
    // when it fired. Neither `kill(2)` nor a pinned `pidfd_send_signal` proves
    // that: both succeed on a child that has already terminated. The exit notice
    // does, and the reaper only sends it once the child really is gone, so the
    // child is reaped and its real result reported instead of a stop.
    if reaper.exited_now() {
        return finished(reaper);
    }

    let style = match stop {
        Stop::Cancelled => kill.on_cancel,
        Stop::TimedOut => kill.on_deadline,
    };
    match stop_tree(isolation, style, reaper) {
        // A signalled tree is the ordinary stop: report it.
        Stopped::Signalled => match stop {
            Stop::TimedOut => warn!(
                pid = isolation.pid(),
                timeout_ms = budget_millis(budget),
                "tool timed out; killed child process tree"
            ),
            Stop::Cancelled => warn!(
                pid = isolation.pid(),
                "tool cancelled; killed child process tree"
            ),
        },
        // The child finished on its own during the grace, before anything was
        // sent to it. Only a Windows graceful stop can answer this (see
        // [`Stopped::FinishedFirst`]), and nothing was killed, so its real
        // result stands — no stop marker, no "killed the tree" line.
        Stopped::FinishedFirst => return finished(reaper),
        // Nothing reached the tree, which is a stop that found nothing left to
        // kill rather than a stop that never happened: see the stop below. No
        // kill is logged, because no signal landed.
        Stopped::Past => {}
    }
    Watched {
        // The trigger beat the child's exit — the notice was not there when the
        // stop was decided — so this is a real stop even when the signal itself
        // then found nothing left to reach (the leader can still have exited in
        // the microseconds since the check; the tree may likewise be gone).
        stop: Some(stop),
        status: reaper.wait(),
    }
}

/// The child's real result: reap it and report it as the run's outcome, with no
/// stop marker — it ended on its own.
fn finished(reaper: &mut Reaper) -> Watched {
    Watched {
        stop: None,
        status: reaper.wait(),
    }
}

/// What ended a child wait.
enum Wake {
    /// The child terminated. It is reapable, but not yet reaped: its pid — and so
    /// its process-group id — stays allocated until [`Reaper::wait`] releases it.
    Exited,
    /// The call's cancel signal fired (a received `()`, never a disconnect).
    Cancelled,
    /// The remaining budget ran out.
    Deadline,
    /// The reaper thread exited without reporting, so the child's state is
    /// unknown.
    ReaperDied,
}

/// Wait for the child's exit, the call's cancel signal, or the remaining budget —
/// whichever is ready first, biased in that order.
///
/// This is the whole stop decision, and it is a pure function of channel state:
/// nothing here spawns, kills, or reads a clock except the timer arm. The
/// deadline is measured from `started` (the spawn) rather than from this call,
/// so the rounds it may take to discard a disconnected cancel arm cannot extend
/// the budget.
fn await_wake(
    exited: &Receiver<()>,
    cancel: Option<&CancelSignal>,
    budget: Duration,
    started: Instant,
) -> Wake {
    let mut cancel = cancel.map(CancelSignal::receiver);
    loop {
        let remaining = budget.saturating_sub(started.elapsed());
        match wait_round(exited, cancel, remaining) {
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

/// A receiver that is never ready, standing in for a call with no cancel signal:
/// one arm shape in [`wait_round`] instead of two.
///
/// [`crossbeam_channel::never`] is a channel that receives nothing **and never
/// disconnects** — it has no sender at all, so there is none to lose. An arm built
/// on it is simply never ready, which is what "nothing can cancel this call"
/// means. That is a different state from the disconnected channel a dropped
/// [`CancelHandle`](super::cancel::CancelHandle) leaves behind: that one is ready
/// forever with an error (see [`await_wake`]).
static NEVER_RECEIVED: std::sync::LazyLock<Receiver<()>> =
    std::sync::LazyLock::new(crossbeam_channel::never);

/// One round of [`await_wake`]: whichever arm is ready first, biased
/// exit → cancel → deadline. `None` means the cancel channel disconnected.
///
/// The arm order is load-bearing and is written once: a call with no cancel signal
/// selects on [`NEVER_RECEIVED`] rather than dropping the arm, so both shapes go
/// through the same bias. The exit notice comes first because a child that has
/// already terminated reports its real result, the cancel next because a stop the
/// call asked for is not a timeout, and the timer last.
fn wait_round(
    exited: &Receiver<()>,
    cancel: Option<&Receiver<()>>,
    remaining: Duration,
) -> Option<Wake> {
    let cancel = cancel.unwrap_or(&NEVER_RECEIVED);
    crossbeam_channel::select_biased! {
        recv(exited) -> msg => Some(wake_from_exit(msg)),
        // `Err` is a **disconnect with nothing queued** — the requester went away
        // without cancelling — which is not a stop: report it as `None` so
        // `await_wake` drops the arm instead of re-arming a receiver that would
        // win every round.
        recv(cancel) -> msg => match msg {
            Ok(()) => Some(Wake::Cancelled),
            Err(_) => None,
        },
        recv(crossbeam_channel::after(remaining)) -> _ => Some(Wake::Deadline),
    }
}

/// The reaper's exit notice, with a dead reaper reported as such: a thread that
/// exited without reporting cannot be waited on, and surfacing that beats
/// blocking forever. It is a failed wait, never a stop.
fn wake_from_exit(msg: Result<(), crossbeam_channel::RecvError>) -> Wake {
    match msg {
        Ok(()) => Wake::Exited,
        Err(_) => Wake::ReaperDied,
    }
}

/// The child's reaping thread, in two phases: report that the child has
/// terminated, then — once this side releases it — collect the status.
///
/// `wait` must not run on the thread that also watches for a cancel or a
/// deadline, so it runs on its own thread and reports back over channels — the
/// same message-passing shape as every other handoff in this module. The split
/// into two phases is what keeps the exit reportable *without* reaping: a reaped
/// leader frees its pid, and that pid is the process-group id a graceful
/// escalation still has to signal (see "The tree stays addressable through the
/// grace").
pub(super) struct Reaper {
    /// The exit notice: the child has terminated, and its pid stays allocated
    /// until [`Reaper::wait`] (or the `Drop`) releases the reap.
    exited: Receiver<()>,
    /// Releases the reap, so the status can be collected.
    release: Sender<()>,
    /// The wait result, delivered once after the release.
    status: Receiver<std::io::Result<ExitStatus>>,
    /// Whether this side already consumed the exit notice. A consumed channel
    /// would otherwise read as "still running" to [`Reaper::wait_within`], so a
    /// grace that was already over would wait out its whole span again.
    noticed: bool,
    /// Whether the release was sent, so the `Drop` cannot queue a second one and
    /// block on the capacity-one channel.
    released: bool,
}

impl Reaper {
    /// Start reaping `child` on its own thread.
    ///
    /// `pid` is the child's pid, which is also its process-group id: the Unix
    /// thread waits for the exit *without* reaping, so the id the escalation
    /// sweeps stays allocated. Windows passes it through to [`await_child_exit`]
    /// too, where the Job Object is the tree kill, so nothing there depends on the
    /// pid staying live.
    fn spawn(mut child: Child, pid: u32) -> Self {
        let (exited_tx, exited) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let (status_tx, status) = crossbeam_channel::bounded(1);
        // A named thread, so a daemon found blocked in a child wait is legible in
        // a thread dump rather than one anonymous `unnamed` entry among many.
        //
        // A spawn the OS refuses must not panic the daemon here: the closure is
        // dropped instead, which drops both senders, so the exit-notice channel
        // disconnects and `await_wake` reports `Wake::ReaperDied` — the run then
        // returns a failed wait rather than hanging on a child nothing is
        // watching.
        let spawned = std::thread::Builder::new()
            .name("tool-child-reaper".to_string())
            .spawn(move || {
                // Phase 1: block until the child has terminated. Where the platform
                // can, this leaves the child waitable instead of reaping it, so the
                // leader's pid — and with it the process-group id the escalation
                // signals — is still allocated.
                let exit = await_child_exit(pid, &mut child);
                if let Err(error) = exit {
                    // The wait itself failed, so the child's state is unknown: report
                    // it as a failed wait (the watcher treats that as "not a stop")
                    // and leave the exit notice unsent.
                    let _ = status_tx.send(Err(error));
                    return;
                }
                let _ = exited_tx.send(());
                // Phase 2: hold the child in its waitable state until this side is
                // done with the tree. The notice above is already delivered, so the
                // send below is the last thing this thread does — the status channel
                // disconnecting is how a missing result becomes visible.
                let _ = release_rx.recv();
                let _ = status_tx.send(child.wait());
            });
        if let Err(error) = spawned {
            warn!(
                pid,
                error = %error,
                "could not start the child reaper thread; reporting a failed wait"
            );
        }
        Self {
            exited,
            release,
            status,
            noticed: false,
            released: false,
        }
    }

    /// The exit notice, for the wait's arms.
    fn exited(&self) -> &Receiver<()> {
        &self.exited
    }

    /// Has the child already terminated? A non-blocking read of the exit notice
    /// that records the consumption, so a later grace does not wait for a message
    /// this check took. A disconnected reaper channel is not an exit: the status
    /// wait reports that as a failed wait.
    fn exited_now(&mut self) -> bool {
        if self.noticed {
            return true;
        }
        match self.exited.try_recv() {
            Ok(()) => {
                self.noticed = true;
                true
            }
            Err(_) => false,
        }
    }

    /// Reap the child and take its wait result, blocking until the reaper reports
    /// it.
    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.release_reap();
        self.status.recv().unwrap_or_else(|_| {
            Err(std::io::Error::other(
                "child reaper exited without reporting the wait result",
            ))
        })
    }

    /// Wait at most `limit` for the child to terminate, returning whether it has.
    ///
    /// This waits for the exit **notice**, not for the status: the tree is still
    /// signalable while the notice is all the caller has learned, which is the
    /// whole point of the escalation ([`stop_tree`]). An already-consumed notice
    /// answers `true` without waiting at all.
    pub(crate) fn wait_within(&mut self, limit: Duration) -> bool {
        if self.exited_now() {
            return true;
        }
        match self.exited.recv_timeout(limit) {
            Ok(()) => {
                self.noticed = true;
                true
            }
            // Timeout (still running) or a dead reaper: either way the caller has
            // no exit notice and must escalate, not wait again.
            Err(_) => false,
        }
    }

    /// Let the reaper thread collect the status, once. The release is a one-shot
    /// handshake on a capacity-one channel, so a second send would block.
    fn release_reap(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = self.release.send(());
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        // Every exit path from a run — an error return, a panic between the spawn
        // and the wait — must release the reap, or the child would be left a
        // zombie for the life of the daemon.
        self.release_reap();
    }
}

/// The test seam for the integration suite.
///
/// The spawn primitive's *process* behaviour is what the crate-level suite
/// pins: the process-group and parent-death isolation, the per-trigger kill
/// escalation, the bounded drains, and the shell wrappers that sit on top of
/// them. Those cases spawn real subprocesses, so they live under `tests/it/`
/// (`tool_subprocess_cancel.rs` and `shell_streaming_integration.rs`) rather
/// than beside the code (see AGENTS.md → Test Discipline) — and that suite is
/// the only consumer outside this crate. Nothing an embedder needs is here:
/// every tool subprocess is spawned by the tools themselves, so [`run_child`],
/// the types its spec is built from, the shell group's two spawn wrappers on
/// top of it, and `platform`'s hardening/signal helpers are all crate-private.
///
/// Both modules they come from are private, and so is this one, so the `pub`
/// items they hold are reachable from outside only through this seam —
/// re-exported as `tools::test_support`, compiled only under the crate's
/// `test-utils` feature (which its own dev-dependency enables for test builds),
/// and `#[doc(hidden)]` so it never appears in the published surface. The same
/// shape as `vm`'s `format_rust_source_for_test`.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub mod test_support {
    pub use super::platform::setup_child;
    // The signal path is Unix-only: Windows has no pidfd and no pid-based
    // `killpg`, so there is nothing here for a Windows test to call.
    #[cfg(unix)]
    pub use super::platform::{open_pidfd, signal_child_tree};
    // `Kill` rides along because it is `KillPolicy`'s field type: a seam that
    // handed out the policy without the kill style it is made of could not be
    // used to build a `SpawnSpec`. `SpawnError` completes that surface for the
    // same reason — it is the shape `run_child` fails with — so a case that needs
    // "refused" or "failed" reads it from the type rather than from the message.
    pub use super::{
        Kill, KillPolicy, OutputMode, RecordFraming, SpawnError, SpawnSpec, Stop, run_child,
    };
    // The shell group's wrappers are the layer most of the suite drives (a
    // streamed run is what lets a test fire a cancel on a *live* child), and
    // they take the same spec types, so they belong in the same seam.
    pub use crate::tools::shell_util::{run_shell_streaming, spawn_with_streaming};
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::cancel::cancel_pair;

    // ── the stop decision ────────────────────────────────────────────────
    //
    // These drive `await_wake` purely through channel state — no subprocess, no
    // clock. The exit notice is an empty message, so each arm is identified by its
    // variant alone.

    /// The wait ended on its timer arm. Every other variant is named explicitly,
    /// because the shape this guards is a disconnected cancel arm reading as a
    /// cancel — and a re-armed one spinning the select, which hangs the test
    /// rather than failing it.
    #[track_caller]
    fn assert_deadline(wake: &Wake) {
        match wake {
            Wake::Deadline => {}
            Wake::Cancelled => panic!("a cancel that never fired must not be reported"),
            Wake::Exited => panic!("no exit notice was queued"),
            Wake::ReaperDied => panic!("the exit channel is live"),
        }
    }

    #[test]
    fn a_ready_exit_beats_a_ready_cancel() {
        // Both arms are ready at the same instant; the exit arm is biased first, so
        // a child that has already terminated always reports its real result — a
        // deadline or a cancel landing then cannot turn a finished call into a
        // stopped one.
        let (exited_tx, exited_rx) = crossbeam_channel::bounded(1);
        let (signal, handle) = cancel_pair();
        exited_tx.send(()).expect("queue the exit notice");
        handle.send();
        let wake = await_wake(&exited_rx, Some(&signal), Duration::ZERO, Instant::now());
        assert!(
            matches!(wake, Wake::Exited),
            "the exit arm must win over a ready cancel"
        );
    }

    #[test]
    fn cancel_sent_after_the_wait_returned_cannot_change_that_outcome() {
        // The verdict is the FIRST wake: a cancel that lands once the wait has
        // already seen the exit is simply a later message (the next wait on these
        // channels would see it; this one cannot).
        let (exited_tx, exited_rx) = crossbeam_channel::bounded(1);
        let (signal, handle) = cancel_pair();
        exited_tx.send(()).expect("queue the exit notice");
        let first = await_wake(&exited_rx, Some(&signal), Duration::ZERO, Instant::now());
        handle.send();
        assert!(
            matches!(first, Wake::Exited),
            "a cancel arriving after the exit is not part of this verdict"
        );
    }

    /// A `never()` signal is a **connected, never-ready** receiver: nothing can
    /// ever arrive on it, and it never disconnects. The wait therefore has no
    /// cancel arm that can win and ends on its timer — the shape a direct or test
    /// call has.
    ///
    /// This is deliberately not the dropped-handle case below: `never()` exercises
    /// "no cancel fires", while only a real disconnect exercises "the requester
    /// went away".
    #[test]
    fn a_never_signal_does_not_stop_the_wait() {
        let (_exited_tx, exited_rx) = crossbeam_channel::bounded::<()>(1);
        let signal = CancelSignal::never();
        let wake = await_wake(&exited_rx, Some(&signal), Duration::ZERO, Instant::now());
        assert_deadline(&wake);
    }

    /// A `never()` signal does not mask a real result either: with no cancel arm
    /// able to win, the exit notice still reports the child's own exit.
    #[test]
    fn a_never_signal_still_reports_an_exit() {
        let (exited_tx, exited_rx) = crossbeam_channel::bounded(1);
        let signal = CancelSignal::never();
        exited_tx.send(()).expect("queue the exit notice");
        let wake = await_wake(
            &exited_rx,
            Some(&signal),
            Duration::from_secs(600),
            Instant::now(),
        );
        assert!(
            matches!(wake, Wake::Exited),
            "the exit arm must report the child's real result"
        );
    }

    /// A **dropped handle** disconnects the channel, and a disconnected receiver is
    /// ready *forever* with `Err` — unlike `never()`, which is connected and never
    /// ready. A disconnect is still not a cancel: the requester being gone means the
    /// call may yet deliver a real result, so the first round reports it as `None`,
    /// `await_wake` drops the arm, and the second round falls through to the timer.
    ///
    /// The `Duration::ZERO` budget is what makes this the recovery test rather than
    /// another "no signal fires" case: the timer is ready on the first round too, so
    /// the disconnected cancel arm has to win it (bias order), answer `None`, and
    /// leave the retry to the deadline. Re-arming it instead would spin the select
    /// at 100% CPU — which hangs this test rather than failing it — so reaching the
    /// assertion at all is part of what it proves.
    #[test]
    fn a_dropped_cancel_handle_does_not_stop_the_wait() {
        let (_exited_tx, exited_rx) = crossbeam_channel::bounded::<()>(1);
        let (signal, handle) = cancel_pair();
        drop(handle);
        let wake = await_wake(&exited_rx, Some(&signal), Duration::ZERO, Instant::now());
        assert_deadline(&wake);
        // Only a send latches, and this handle went away without sending: the
        // disconnect is not a cancel in the latch either.
        assert!(!signal.is_cancelled(), "a dropped handle cancels nothing");
    }

    /// A disconnect must not shadow a real result: with the exit notice already
    /// queued, the exit arm is biased first and reports the child's own exit even
    /// though the cancel channel is disconnected and therefore also ready.
    #[test]
    fn a_dropped_cancel_handle_still_reports_an_exit() {
        let (exited_tx, exited_rx) = crossbeam_channel::bounded(1);
        let (signal, handle) = cancel_pair();
        drop(handle);
        exited_tx.send(()).expect("queue the exit notice");
        let wake = await_wake(
            &exited_rx,
            Some(&signal),
            Duration::from_secs(600),
            Instant::now(),
        );
        assert!(
            matches!(wake, Wake::Exited),
            "the exit arm must report the child's real result"
        );
    }

    #[test]
    fn the_timer_arm_fires_once_the_budget_is_spent() {
        // An exhausted budget is an `after(Duration::ZERO)` timer, so the deadline
        // arm is ready immediately — no time passes.
        let (_exited_tx, exited_rx) = crossbeam_channel::bounded::<()>(1);
        let wake = await_wake(&exited_rx, None, Duration::ZERO, Instant::now());
        assert!(matches!(wake, Wake::Deadline));
    }

    #[test]
    fn a_ready_cancel_beats_the_expired_timer() {
        // The cancel arm is listed before the timer, so a stop the call asked for
        // is reported as a cancel rather than as a timeout when both are ready.
        let (_exited_tx, exited_rx) = crossbeam_channel::bounded::<()>(1);
        let (signal, handle) = cancel_pair();
        handle.send();
        let wake = await_wake(&exited_rx, Some(&signal), Duration::ZERO, Instant::now());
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
        let (_exited_tx, exited_rx) = crossbeam_channel::bounded::<()>(1);
        let (signal, handle) = cancel_pair();
        handle.send();
        let wake = await_wake(
            &exited_rx,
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
        // A reaper thread that exited without reporting must not hang the wait, and
        // must not read as a stop: the disconnected exit channel is its own wake.
        let (exited_tx, exited_rx) = crossbeam_channel::bounded::<()>(1);
        drop(exited_tx);
        let wake = await_wake(&exited_rx, None, Duration::from_secs(600), Instant::now());
        assert!(matches!(wake, Wake::ReaperDied));
    }

    // ── the pre-spawn cancel gate ────────────────────────────────────────
    //
    // `run_child` refuses to start a child for a call that is already cancelled.
    // The program below cannot exist, so an *attempted* spawn fails with the OS's
    // "not found" (`SpawnError::Failed`) and a *refused* spawn answers
    // `SpawnError::Cancelled` — which is what lets these tests tell the two apart
    // without starting a process.

    /// Run [`run_child`] against a program that cannot exist, so the returned
    /// error names which path was taken: the cancel gate or the OS.
    fn run_unspawnable(
        cancel: Option<&CancelSignal>,
    ) -> Result<(Output, Option<Stop>), SpawnError> {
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
    /// refusal must be its own variant.
    ///
    /// The unspawnable program is the proof of the refusal: had the gate been
    /// missed, the answer would be `Failed` carrying the OS's ENOENT for that path
    /// instead of the cancel, and the tool would have reported a broken binary for
    /// a call the user stopped.
    #[test]
    fn a_latched_cancel_refuses_to_spawn() {
        let (signal, handle) = cancel_pair();
        handle.send();

        match run_unspawnable(Some(&signal)) {
            Err(SpawnError::Cancelled) => {}
            Err(SpawnError::Failed(error)) => {
                panic!("the spawn must not have been attempted: {error}")
            }
            Ok(_) => panic!("a latched cancel must refuse the spawn"),
        }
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

        match run_unspawnable(Some(&signal)) {
            Err(SpawnError::Cancelled) => {}
            Err(SpawnError::Failed(error)) => {
                panic!("the latch, not the empty queue, must answer for the call: {error}")
            }
            Ok(_) => panic!("a consumed cancel must still refuse the next child"),
        }
    }

    /// The gate is not a blanket refusal: with a live call the spawn is attempted
    /// and the OS error surfaces unchanged, so a broken binary still reports as a
    /// broken binary.
    #[test]
    fn a_live_call_attempts_the_spawn() {
        let (signal, _handle) = cancel_pair();

        match run_unspawnable(Some(&signal)) {
            Err(SpawnError::Failed(error)) => {
                // The OS's own failure, not the gate's: `std` renders a spawn
                // failure as the platform error text plus its code.
                assert!(
                    error.to_string().contains("os error"),
                    "a live call's failure must be the spawn's: {error}"
                );
            }
            Err(SpawnError::Cancelled) => panic!("a live call must not refuse the spawn"),
            Ok(_) => panic!("a program that cannot exist must fail to spawn"),
        }
        assert!(!signal.is_cancelled(), "a live call stays live");
    }

    /// A call with no signal at all (a direct or test call) has nothing to
    /// consult, so the spawn always proceeds — `None` is not "cancelled".
    #[test]
    fn a_call_with_no_signal_attempts_the_spawn() {
        match run_unspawnable(None) {
            Err(SpawnError::Failed(_)) => {}
            Err(SpawnError::Cancelled) => {
                panic!("a missing signal must not read as a cancel")
            }
            Ok(_) => panic!("a program that cannot exist must fail to spawn"),
        }
    }

    /// The reason the two shapes are variants: the message a caller would fall
    /// back to still names a cancel for the refusal, and still carries the OS
    /// error for a real failure — no caller has to ask the latch which it got.
    #[test]
    fn a_refusal_and_a_failure_each_carry_their_own_text() {
        let refused = SpawnError::Cancelled.to_string();
        assert!(
            refused.contains("cancelled"),
            "the refusal must name the cancel: {refused}"
        );

        let (signal, _handle) = cancel_pair();
        let Err(SpawnError::Failed(error)) = run_unspawnable(Some(&signal)) else {
            panic!("a program that cannot exist must fail to spawn");
        };
        assert!(!error.to_string().contains("cancelled"), "{error}");
    }

    // ── the kill policy ──────────────────────────────────────────────────

    #[test]
    fn cancellable_is_graceful_on_a_cancel_and_hard_on_a_deadline() {
        // The split is by trigger, not by tool: a cancel is a request to stop now,
        // so the tree gets a grace to flush; an expired deadline means the budget
        // was already ignored, so there is nothing left to be polite about.
        let grace = Duration::from_millis(1000);
        let policy = KillPolicy::cancellable(grace);
        assert_eq!(policy.on_cancel, Kill::Graceful { grace });
        assert_eq!(policy.on_deadline, Kill::Hard);

        // Probes and other throwaway processes have nothing to flush on either
        // trigger.
        let hard = KillPolicy::hard();
        assert_eq!(hard.on_cancel, Kill::Hard);
        assert_eq!(hard.on_deadline, Kill::Hard);
    }

    // ── the per-child budget ─────────────────────────────────────────────

    #[test]
    fn a_child_budget_is_the_smaller_of_the_ceiling_and_the_time_left() {
        let ceiling = Duration::from_secs(600);

        // The call has less time left than the step's ceiling: the call wins, so
        // the child cannot outlive it.
        assert_eq!(
            clamp_to_remaining(ceiling, Some(Duration::from_secs(10))),
            Duration::from_secs(10)
        );
        // The call has more time left than the ceiling: the step's own ceiling
        // still bounds it, so one generous call cannot let a step run forever.
        assert_eq!(
            clamp_to_remaining(Duration::from_secs(30), Some(ceiling)),
            Duration::from_secs(30)
        );
        // A spent deadline is zero, not the ceiling: the timer arm fires at once
        // instead of handing a child time the call does not have.
        assert_eq!(
            clamp_to_remaining(ceiling, Some(Duration::ZERO)),
            Duration::ZERO
        );
    }

    #[test]
    fn a_child_of_an_unbounded_call_keeps_the_step_ceiling() {
        // No dispatcher behind the call means no deadline, which is unbounded: the
        // ceiling is the only number, exactly as a direct call has always been.
        assert_eq!(
            clamp_to_remaining(Duration::from_secs(30), None),
            Duration::from_secs(30)
        );
    }
}
