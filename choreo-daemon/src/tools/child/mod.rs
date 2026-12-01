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
//!   hardening, starts the drains, waits over done / cancel / deadline, and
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
//! `SIGKILL` (see `platform`'s `signal_child_tree`), so a leader that exited
//! during the grace cannot have its group id recycled under the signal.

mod drain;
mod platform;

use self::drain::{BufferedDrains, Sink, StreamedDrains};
use self::platform::{Isolation, setup_child, stop_tree};
use super::ToolExecError;
use super::cancel::CancelSignal;
use crossbeam_channel::{Receiver, Sender};
use std::process::{Child, Command, ExitStatus, Output};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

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

/// Reserved bytes of record framing that a caller will add around a streamed
/// body — the `$ {cmd}\n` header, the worst-case exit-code footer, and the
/// truncation markers. [`SpawnSpec::framing`] carries it so the stream budget
/// excludes exactly the bytes the record will add, which makes the cap the
/// caller applies at format time a no-op: the recorded body then contains
/// exactly the bytes that were streamed, truncation marker included.
///
/// A newtype (rather than a raw `usize`) so a caller cannot pass an arbitrary
/// reservation: the shell group derives its value from the *same* display
/// command it will format
/// ([`RecordFraming::shell`](super::shell_util::RecordFraming::shell)), so the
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
pub(super) struct Reaper {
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
    pub(super) fn wait_within(&mut self, limit: Duration) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::cancel::cancel_pair;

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
}
