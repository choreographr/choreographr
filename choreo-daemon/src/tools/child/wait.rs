//! The child wait's decision core: what ended the wait, and the arms that decide
//! it.
//!
//! [`await_wake`] is the whole stop decision, and it is a pure function of
//! channel state: it spawns nothing, kills nothing, and touches no clock except
//! the timer arm. Nothing an arm answers is settled by a process, so every bias
//! below is exercised by queueing a message on a channel.
//!
//! The arms are ordered exit → cancel → deadline. [`super`]'s "One wait, three
//! arms" section is where that order's reasoning lives — beside the
//! [`run_child`](super::run_child) a reader arrives from — and this module is
//! where the arms themselves are written.
//!
//! What a wake *means* for the tree is the driver's, and the driver stays in the
//! parent: [`run_child`](super::run_child) spawns and arms the child, and the
//! parent's `watch` kills the tree a stop named and reports the stop. A decision
//! here is an answer, never an action.

use crate::tools::cancel::CancelSignal;
use crossbeam_channel::Receiver;
use std::time::{Duration, Instant};

/// What ended a child wait.
pub(super) enum Wake {
    /// The child terminated. It is reapable, but not yet reaped: its pid — and so
    /// its process-group id — stays allocated until
    /// [`Reaper::wait`](super::reaper::Reaper::wait) releases it.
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
pub(super) fn await_wake(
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
/// [`CancelHandle`](crate::tools::cancel::CancelHandle) leaves behind: that one is
/// ready forever with an error (see [`await_wake`]).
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
}
