//! One run control for every tool child: how long a step may take, the call's
//! cancel signal, and the single vocabulary a stopped step is reported in.
//!
//! Every tool family that spawns a subprocess — the shell group, `git`, and the
//! RISC-V compiler — resolves the same two numbers from the dispatching
//! [`ToolContext`], and each has to say why a child stopped in the same words.
//! This module is that one place: a tool takes a [`RunControl`] and never
//! re-derives a budget, a signal, or a message of its own. The one number it
//! does hand in is a step's own budget — the clamped
//! [`RunControl::step_budget`] a multi-child call arms each child with — and
//! [`stop_message`] takes it as an argument so the report names the number that
//! expired rather than whatever another control carries.
//!
//! A step that never started is the other half of the same vocabulary. The spawn
//! primitive reports it as a typed [`SpawnError`] rather than as a message, and
//! [`spawn_error`] is the one mapping from that type into what the model reads: a
//! cancel becomes [`cancelled_message`] and a spent budget [`out_of_time_message`],
//! each under the name of the step that did not run, and a real failure keeps the
//! message its own layer wrote. No call site asks the cancel latch which of them it
//! got — the return value already says.

use std::time::{Duration, Instant};

use super::ToolExecError;
use super::cancel::CancelSignal;
use super::child::{SpawnError, Stop, budget_millis, clamp_to_remaining};
use super::context::ToolContext;

/// How one tool call's subprocesses run: how long a child may take, the call's
/// cancel signal, and the deadline that clamps it.
///
/// Resolved once per call and copied into every helper that spawns one of its
/// children, so all of them agree about the time that is left and about the
/// signal that stops them. A plain [`Copy`] value — a budget, a borrowed signal,
/// and an instant — so passing it down a call chain costs nothing and no helper
/// has to take two extra parameters.
#[derive(Clone, Copy)]
pub(crate) struct RunControl<'a> {
    /// The budget a child of this call is armed with. It is the CALL's budget,
    /// not one child's allowance: a tool that runs several children in sequence
    /// spends one budget across them, which is why the value is already clamped
    /// to what the call had left when the control was resolved.
    budget: Duration,
    /// The call's cancel signal. `None` for a direct or test call, which nothing
    /// can cancel.
    cancel: Option<&'a CancelSignal>,
    /// The instant the call must be finished by, or `None` when it has no
    /// deadline. [`from_context`](RunControl::from_context) clamps the call's
    /// budget to it.
    deadline: Option<Instant>,
}

impl<'a> RunControl<'a> {
    /// Resolve the control for one call.
    ///
    /// The budget is the SMALLER of the context's own and `ceiling`, because the
    /// two are authoritative in different cases:
    ///
    /// - For a **dispatched** call they are equal by construction: the dispatcher
    ///   resolved `ctx.budget` from the same model-facing argument the tool would
    ///   have used, so it is the number its outer wait counts down from, and
    ///   re-deriving it here could make the two disagree about how long the call
    ///   may run. `ceiling` is the fallback for a call the dispatcher did not
    ///   budget.
    /// - For a **nested** call the context belongs to the PARENT: `run_series`
    ///   hands its own context straight to every step, and a guest tool call
    ///   inside the RISC-V VM carries one derived by
    ///   [`ToolContext::for_nested_call`]. That budget was resolved for the parent
    ///   and says nothing about what this step may take, so the step's own
    ///   `ceiling` — parsed from this call's arguments — must still bound it.
    ///   Otherwise a series step asking for `"timeout": 2000` would be armed with
    ///   the whole series' budget and the requested bound would be silently
    ///   ignored.
    ///
    /// The result is then clamped to the time the call has left (see
    /// [`clamp_to_remaining`] and [`ToolContext::remaining`]) because the
    /// context's budget is the CALL's ceiling: a step of a multi-child call gets
    /// what earlier steps did not spend, and no child can outlive the call that
    /// asked for it. A spent deadline arms the child with `Duration::ZERO`, which
    /// the spawn refuses rather than starting work the call has no time for.
    #[must_use]
    pub(crate) fn from_context(ctx: Option<&'a ToolContext>, ceiling: Duration) -> Self {
        let mut run = Self {
            budget: ctx
                .and_then(|ctx| ctx.budget)
                .map_or(ceiling, |budget| budget.min(ceiling)),
            cancel: ctx.and_then(|ctx| ctx.cancel.as_ref()),
            deadline: ctx.and_then(|ctx| ctx.deadline),
        };
        run.budget = clamp_to_remaining(run.budget, run.remaining());
        run
    }

    /// The control for a call with no dispatcher behind it — the `execute_*_tool`
    /// convenience entry points, the invocation descriptions, tests. Nothing can
    /// cancel it and it has no deadline, so `ceiling` is the whole budget.
    #[must_use]
    pub(crate) fn direct(ceiling: Duration) -> Self {
        Self {
            budget: ceiling,
            cancel: None,
            deadline: None,
        }
    }

    /// How long a child of this call may run.
    #[must_use]
    pub(crate) fn budget(&self) -> Duration {
        self.budget
    }

    /// The budget one STEP of this call may give its child: the step's own
    /// ceiling clamped to what the call has left.
    ///
    /// [`budget`](RunControl::budget) is what an ordinary single-child tool arms
    /// from; this is the multi-child form. A tool that runs several children in
    /// sequence (`run_riscv` formats, probes, then builds) arms every one of them
    /// through here, so no step can outlive the call that asked for it, and a
    /// later step inherits the remainder instead of a fresh copy of its ceiling.
    #[must_use]
    pub(crate) fn step_budget(&self, ceiling: Duration) -> Duration {
        clamp_to_remaining(ceiling, self.remaining())
    }

    /// [`budget`](RunControl::budget) in whole milliseconds — the unit a shell
    /// record's timeout line is rendered in, and the unit a spawn log reports.
    #[must_use]
    pub(crate) fn budget_millis(&self) -> u64 {
        budget_millis(self.budget)
    }

    /// The call's cancel signal, for a spawn's wait to select on. `None` for a
    /// direct or test call, which nothing can cancel.
    #[must_use]
    pub(crate) fn cancel(&self) -> Option<&'a CancelSignal> {
        self.cancel
    }

    /// Has this call been cancelled?
    ///
    /// A non-blocking read of the signal's latch — never a wait — answering "may
    /// this step start at all?": a tool refuses to begin work the call can no
    /// longer use, rather than spawning a child that would run out its budget on
    /// a call the dispatcher has already reported as cancelled. It is **not** how
    /// a running child is stopped; waking a blocked wait is the receiver's job, so
    /// a child's own wait selects on [`cancel`](RunControl::cancel) instead.
    ///
    /// The latch rather than the queue: the signal carries one message, so a
    /// wakeup consumed by an earlier step of the call leaves nothing to receive
    /// while the call stays cancelled (see [`super::cancel`]).
    #[must_use]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(CancelSignal::is_cancelled)
    }

    /// What is left of the call's deadline, or `None` when it has none.
    /// Saturating: an expired deadline is `Duration::ZERO`, never an underflow.
    fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }
}

/// The message for a child that did not exit on its own, or `None` when it did —
/// the one stop vocabulary every tool family reports in.
///
/// A timeout and a cancel read the same way whichever tool hit them. The message
/// names the step and the reason, and never the argv, the source text, or the
/// captured output: the model needs to know why the step stopped, not what it was
/// doing with which arguments. `step` is the human-readable name of the work
/// ("git command", "compilation"), so a tool that runs several children names the
/// one that stopped, and a cancel delegates to [`cancelled_message`] so a stop
/// that landed on a running child and a spawn refused before it started read in
/// one wording.
///
/// `budget` is the number the caller ARMED the child with, and a timeout names it
/// because that is the number which actually expired. It is an argument rather
/// than a number read off a control because the two are not always equal: a
/// multi-child call hands each child [`RunControl::step_budget`] — the call's
/// remainder clamped by the step's ceiling — so a single-child tool passes
/// [`RunControl::budget`] and a step of a longer sequence passes its own clamped
/// number, which may be the smaller one.
#[must_use]
pub(crate) fn stop_message(stop: Option<Stop>, step: &str, budget: Duration) -> Option<String> {
    match stop {
        // `run_child` reports a stop only for a trigger that actually fired on a
        // running child, so no stop means a real result.
        None => None,
        Some(Stop::TimedOut) => Some(format!(
            "{step} timed out after {}",
            choreo_shared::quantity::format_duration(budget, None)
        )),
        Some(Stop::Cancelled) => Some(cancelled_message(step)),
    }
}

/// The message for a step that never started because the call was already
/// cancelled.
///
/// The refused-spawn shape has no [`Stop`] to map — nothing ran, so no trigger
/// landed — but it is the same user action as a cancel that stopped a running
/// child, and it must read the same way ([`stop_message`] uses this function for
/// its own `Stop::Cancelled` arm). One wording for a cancel, whichever side of
/// the spawn it arrived on.
#[must_use]
pub(crate) fn cancelled_message(step: &str) -> String {
    format!("{step} was cancelled")
}

/// The message for a step that never started because the call's budget was already
/// spent by the time it got there.
///
/// The timeout's refused-spawn shape, following the same rule [`cancelled_message`]
/// does: one wording per reason, on both sides of the spawn — so the reason word is
/// the one [`stop_message`]'s timeout arm uses for a child that did run. A refusal
/// says `timed out before it started` where a running child says `timed out after
/// Ns`, and no number is named because nothing expired during this step: the whole
/// budget was already gone.
#[must_use]
pub(crate) fn out_of_time_message(step: &str) -> String {
    format!("{step} timed out before it started")
}

/// A spawn refusal in the tool's own error type and the shared stop vocabulary: a
/// cancel reads as `"{step} was cancelled"` wherever it landed, a spent budget as
/// `"{step} timed out before it started"`, and a real failure keeps its own
/// message.
///
/// The one mapping every family that spawns a child goes through. `step` is the
/// human-readable name of the work that did not start — "command" for the shell
/// group, "git command", "compilation" — so the model learns which step the user
/// stopped rather than which binary the daemon tried to run.
#[must_use]
pub(crate) fn spawn_error(error: SpawnError, step: &str) -> ToolExecError {
    match error {
        SpawnError::Cancelled => ToolExecError(cancelled_message(step)),
        SpawnError::OutOfTime => ToolExecError(out_of_time_message(step)),
        // A failure that is not a refusal already names itself: the platform's
        // message, or the one the tool wrapped around it.
        SpawnError::Failed(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::cancel::cancel_pair;
    use std::sync::Arc;

    /// A `ToolContext` carrying `budget` and `cancel`: a run control reads
    /// nothing else off it.
    fn context(budget: Option<Duration>, cancel: Option<CancelSignal>) -> ToolContext {
        let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded();
        // Dropped on purpose: nothing here sends on the daemon channel.
        drop(daemon_rx);
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(crate::db::Store::from_db(
            redb::Database::create(dir.path().join("run-control.redb")).expect("Database"),
        ));
        let mut ctx = ToolContext::new(1, db, daemon_tx);
        ctx.budget = budget;
        ctx.cancel = cancel;
        ctx
    }

    /// The dispatcher resolved both values for THIS call, so they are
    /// authoritative — the tool's own ceiling must not override them.
    #[test]
    fn the_context_budget_and_signal_win_over_the_ceiling() {
        let (signal, handle) = cancel_pair();
        let ctx = context(Some(Duration::from_secs(90)), Some(signal));

        let run = RunControl::from_context(Some(&ctx), Duration::from_secs(600));
        assert_eq!(run.budget(), Duration::from_secs(90));
        assert_eq!(run.budget_millis(), 90_000);
        let cancel = run.cancel().expect("a dispatched call carries its signal");
        // The signal is the one the dispatcher's handle fires — not a copy.
        handle.send();
        assert_eq!(cancel.receiver().try_recv(), Ok(()));
    }

    /// A nested call's context was resolved for its PARENT — `run_series` hands
    /// its context straight to every step, and a VM guest call inherits one
    /// through `for_nested_call` — so the step's own ceiling must still bound it.
    #[test]
    fn a_nested_steps_own_ceiling_bounds_the_parents_budget() {
        // The parent has a minute; the step asked for two seconds by its own
        // arguments. Taking the smaller number is what makes the request mean
        // something instead of being swallowed by the series' budget.
        let ctx = context(Some(Duration::from_secs(60)), None);
        assert_eq!(
            RunControl::from_context(Some(&ctx), Duration::from_secs(2)).budget(),
            Duration::from_secs(2),
            "the step's own ceiling is the smaller number and must win"
        );

        // A spent deadline still arms the child with nothing: the comparison
        // above picks the step's two seconds, and the clamp then takes it to
        // zero for the same reason it does for a dispatched call.
        let mut spent = context(Some(Duration::from_secs(60)), None);
        spent.deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        assert_eq!(
            RunControl::from_context(Some(&spent), Duration::from_secs(2)).budget(),
            Duration::ZERO,
            "a nested step cannot outlive the parent's spent deadline"
        );
    }

    /// A call with no dispatcher behind it has no signal, no deadline, and the
    /// ceiling as its whole budget.
    #[test]
    fn a_call_without_a_dispatcher_uses_the_ceiling() {
        for run in [
            RunControl::direct(Duration::from_secs(600)),
            RunControl::from_context(None, Duration::from_secs(600)),
        ] {
            assert_eq!(run.budget(), Duration::from_secs(600));
            assert!(run.cancel().is_none());
            assert!(!run.is_cancelled(), "nothing can cancel a direct call");
        }
    }

    /// The context's budget is the call's ceiling, so a step gets what the call
    /// has left — never the whole ceiling once part of it is spent.
    #[test]
    fn a_child_is_clamped_to_the_time_the_call_has_left() {
        let mut ctx = context(Some(Duration::from_secs(90)), None);
        ctx.deadline = Some(
            Instant::now()
                .checked_add(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        );

        let run = RunControl::from_context(Some(&ctx), Duration::from_secs(600));
        assert!(
            run.budget() < Duration::from_secs(90),
            "the call's ceiling must not be handed to the child whole: {:?}",
            run.budget()
        );
        assert!(
            run.budget() <= Duration::from_secs(10),
            "the child cannot get more time than the call has left: {:?}",
            run.budget()
        );
        // The clock has moved by at most a hair, so anything near the full ten
        // seconds proves the deadline — not the ceiling — is what clamped it.
        assert!(
            run.budget() > Duration::from_secs(9),
            "the child gets what is left of the call: {:?}",
            run.budget()
        );

        // A spent deadline arms the child with nothing, so its timer arm fires at
        // once instead of starting a step the call has no time for.
        ctx.deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        assert_eq!(
            RunControl::from_context(Some(&ctx), Duration::from_secs(600)).budget(),
            Duration::ZERO
        );
    }

    /// Every step of a multi-child call is armed with its own ceiling clamped to
    /// what the call has left — the rule all three `run_riscv` children arm from.
    #[test]
    fn a_step_is_clamped_to_the_time_the_call_has_left() {
        let mut ctx = context(Some(Duration::from_secs(600)), None);
        ctx.deadline = Some(
            Instant::now()
                .checked_add(Duration::from_secs(600))
                .unwrap_or_else(Instant::now),
        );
        let run = RunControl::from_context(Some(&ctx), Duration::from_secs(600));
        // The call has far more time left than the step needs: the step's own
        // ceiling still bounds it, so one generous call cannot let a step run
        // forever.
        assert_eq!(
            run.step_budget(Duration::from_secs(30)),
            Duration::from_secs(30)
        );

        // The call has less time left than the step's ceiling: the call wins, so
        // the step cannot outlive it.
        ctx.deadline = Some(
            Instant::now()
                .checked_add(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        );
        let run = RunControl::from_context(Some(&ctx), Duration::from_secs(600));
        let step = run.step_budget(Duration::from_secs(30));
        assert!(
            step <= Duration::from_secs(10),
            "a step cannot get more time than the call has left: {step:?}"
        );
        // The clock has moved by at most a hair, so anything near the full ten
        // seconds proves the remainder — not the ceiling — is what clamped it.
        assert!(
            step > Duration::from_secs(9),
            "a step gets what is left of the call: {step:?}"
        );

        // A spent deadline arms the step with nothing, so its timer arm fires at
        // once instead of starting work the call has no time for.
        ctx.deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        assert_eq!(
            RunControl::from_context(Some(&ctx), Duration::from_secs(600))
                .step_budget(Duration::from_secs(30)),
            Duration::ZERO
        );

        // A control with no deadline behind it (a direct call) is unbounded: the
        // ceiling stands alone.
        assert_eq!(
            RunControl::direct(Duration::from_secs(600)).step_budget(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    /// The cancel question is answered by the signal's latch, which survives the
    /// one wakeup being consumed — and it is only ever a read, never a wait.
    #[test]
    fn is_cancelled_answers_from_the_latch_without_waiting() {
        let (signal, handle) = cancel_pair();
        let ctx = context(Some(Duration::from_secs(30)), Some(signal));
        let run = RunControl::from_context(Some(&ctx), Duration::from_secs(30));

        assert!(!run.is_cancelled(), "a fresh call is live");
        // Reading is not consuming: a repeated check answers the same thing.
        assert!(!run.is_cancelled());

        handle.send();
        // The first child of the call consumes the single wakeup; the latch is
        // what still tells a later step that the call is over.
        let signal = run.cancel().expect("a dispatched call carries its signal");
        assert_eq!(signal.receiver().try_recv(), Ok(()));
        assert!(
            run.is_cancelled(),
            "the cancel outlives the message that carried it"
        );
    }

    /// A stop is reported as the step that stopped, why, and — for a timeout —
    /// the budget that actually expired: one vocabulary for every tool family.
    #[test]
    fn a_stopped_child_maps_to_the_shared_vocabulary() {
        let minute = Duration::from_secs(60);
        assert_eq!(stop_message(None, "compilation", minute), None);
        assert_eq!(
            stop_message(Some(Stop::TimedOut), "compilation", minute).as_deref(),
            Some("compilation timed out after 1 m"),
            "a timeout names the step and the budget that expired"
        );
        assert_eq!(
            stop_message(Some(Stop::Cancelled), "compilation", minute).as_deref(),
            Some("compilation was cancelled")
        );

        // The number is the budget the caller passes, not a hard-coded 60.
        assert_eq!(
            stop_message(Some(Stop::TimedOut), "git command", Duration::from_secs(5)).as_deref(),
            Some("git command timed out after 5 s")
        );

        // A single-child tool passes the control's own budget — the number it
        // armed its child with — so `git_push` and the shell group report in
        // exactly the same shape as the step below.
        let run = RunControl::direct(Duration::from_secs(600));
        assert_eq!(
            stop_message(Some(Stop::TimedOut), "compilation", run.budget()).as_deref(),
            Some("compilation timed out after 10 m")
        );

        // A multi-child call arms each child with `step_budget`, so the report
        // names the budget the STEP was given. The number came from that caller,
        // not from the control: a 600 s control asked about a 17 s step must not
        // fall back to its own budget.
        let step_budget = Duration::from_secs(17);
        assert_eq!(
            stop_message(Some(Stop::TimedOut), "compilation", step_budget).as_deref(),
            Some("compilation timed out after 17 s"),
            "the step's own clamped budget is the number that expired"
        );
        // The budget only fills the timeout clause: the other two outcomes name
        // no number at all.
        assert_eq!(
            stop_message(Some(Stop::Cancelled), "compilation", step_budget).as_deref(),
            Some("compilation was cancelled")
        );
        assert_eq!(
            stop_message(None, "compilation", step_budget),
            None,
            "a child that exited on its own has no stop report"
        );
    }

    /// The refused-spawn wording is the landed-cancel wording: one phrase for a
    /// cancel, whichever side of the spawn it arrived on.
    #[test]
    fn cancelled_message_matches_a_cancel_that_landed_on_a_child() {
        let stop = stop_message(
            Some(Stop::Cancelled),
            "git command",
            Duration::from_secs(30),
        );
        assert_eq!(
            stop.as_deref(),
            Some(cancelled_message("git command").as_str())
        );
        assert_eq!(
            cancelled_message("compilation"),
            "compilation was cancelled"
        );
    }

    /// [`spawn_error`] is the one mapping: a typed refusal becomes the shared stop
    /// wording under the caller's step name, and a real failure keeps the message
    /// its own layer produced.
    #[test]
    fn a_spawn_refusal_maps_into_the_shared_stop_vocabulary() {
        assert_eq!(
            spawn_error(SpawnError::Cancelled, "git command").to_string(),
            cancelled_message("git command"),
            "a refusal must read exactly like a cancel that stopped a running child"
        );
        assert_eq!(
            spawn_error(SpawnError::Cancelled, "git command").to_string(),
            "git command was cancelled"
        );

        // The other variant is not a cancel and must never borrow its wording.
        let failed = spawn_error(
            SpawnError::Failed(ToolExecError("git: command not found".into())),
            "git command",
        );
        assert_eq!(failed.to_string(), "git: command not found");
        assert!(!failed.to_string().contains("cancelled"), "{failed}");
    }

    /// The refused-spawn timeout wording follows the cancel's rule: it names the
    /// step and uses the same reason word [`stop_message`]'s timeout arm does, so a
    /// step that got no time at all is not mistaken for some other failure. The
    /// number is left out — nothing expired during this step.
    #[test]
    fn a_spent_budget_refusal_maps_into_the_shared_stop_vocabulary() {
        assert_eq!(
            out_of_time_message("compilation"),
            "compilation timed out before it started"
        );
        assert_eq!(
            spawn_error(SpawnError::OutOfTime, "git command").to_string(),
            "git command timed out before it started"
        );

        // The phrase belongs to this shape alone: neither the cancel's wording nor
        // a real failure borrows it.
        assert!(
            !cancelled_message("git command").contains("timed out before it started"),
            "a cancel is not a timeout"
        );
        let failed = spawn_error(
            SpawnError::Failed(ToolExecError("git: command not found".into())),
            "git command",
        );
        assert!(!failed.to_string().contains("timed out before it started"));
    }
}
