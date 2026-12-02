//! The per-call cancel signal: the wakeup that tells one running tool call to
//! stop, complementing the cooperative `ToolContext::cancelled` flag.
//!
//! A tool that has spawned a subprocess is blocked inside a wait rather than
//! polling a flag, so a flag alone cannot reach it. [`CancelSignal`] is what the
//! wait can select on; [`CancelHandle`] is the dispatcher's side of the same
//! channel.
//!
//! # One signal per call
//!
//! A signal belongs to exactly ONE tool call — never to a batch. The concurrent
//! dispatcher runs several calls at once, each with its own wait, and cloning a
//! `crossbeam_channel::Receiver` does not broadcast: it *splits* the stream, so
//! one wakeup would reach one clone and leave the other waiting forever. That is
//! why [`CancelSignal`] is not `Clone` and why the context owning it is not
//! cloneable either — the per-call construction in `ToolContextSeed::for_call`
//! is the only way to produce one, so the sharing bug cannot be written.
//!
//! Work that runs *inside* another call — a guest tool call in the RISC-V VM, a
//! sub-tool of `run_series` — must still be able to ask whether the call is
//! cancelled without taking a second consumer of the one wakeup.
//! [`CancelSignal::latched_only`] is that shape: the same latch, no receiver of
//! its own.
//!
//! # A cancel is sticky
//!
//! One call can run several children in sequence: `run_riscv` formats the source,
//! probes the toolchain, then builds; `run_series` runs one sub-tool after
//! another. The channel alone cannot tell those later children that the call is
//! over — it is a one-message queue, so whichever child is waiting when the
//! cancel fires consumes it, and the next one would start with an empty queue and
//! run its whole budget while the dispatcher had already reported the call as
//! cancelled.
//!
//! The pair therefore shares a **latch** — an `Arc<AtomicBool>` set by
//! [`CancelHandle::send`] *before* the message is sent — and
//! [`CancelSignal::is_cancelled`] reads it without waiting. Every child the call
//! starts afterwards sees the cancel whether or not the message is still queued.
//! The latch is ordinary message-passing state in the shape the cooperative
//! `ToolContext::cancelled` flag already uses: a single bit, no payload, no
//! protocol data, and no control flow of its own — the wakeup still travels over
//! the channel, and the latch only answers "has this call already been
//! cancelled?" for a worker that is about to start something new.
//!
//! # Semantics a waiter must honour
//!
//! - **Exactly one waiter.** The receiver is a queue, not a broadcast: the
//!   message is consumed by whoever receives it first. A second consumer would
//!   silently steal the wakeup from the first. (The latch does not change that:
//!   it is read, never consumed, so it cannot be stolen — but only the one
//!   waiting child is woken, which is why a call must not run two children at
//!   once.)
//! - **A disconnect is NOT a cancel.** Only a received `()` means "stop now".
//!   A dropped [`CancelHandle`] means the requester is gone; the call may still
//!   deliver a real result, and reporting it as cancelled would discard work
//!   that actually completed. A waiter therefore treats a disconnected channel
//!   as "no signal available", not as a stop — and a disconnect does not latch
//!   either, so only a send cancels.
//!
//!   That is a different channel state from [`CancelSignal::never`], which has no
//!   sender at all: it receives no message **and never disconnects**, so a wait
//!   armed on it simply blocks on its other arms. A dropped handle leaves a
//!   receiver that is ready forever with an error instead, which a waiter has to
//!   recognise and drop rather than read as a stop.
//! - **The send is buffered.** A cancel that lands before the tool reaches its
//!   wait is still observed when it gets there, so no wakeup is lost to timing.
//!
//! # Visibility
//!
//! This module is crate-private: a call's cancel signal is an implementation
//! detail of the tools here, so the pair is not part of the published surface —
//! `ToolContext::is_cancelled()` is the question a caller asks instead. The
//! integration suite reaches the pair through the crate's `test_support` seam,
//! the same way it reaches the spawn primitive in `tools::child`.

use crossbeam_channel::{Receiver, Sender};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The receiving side of one tool call's cancel signal.
///
/// Receiving `()` means "stop now". Deliberately not `Clone`: two clones would
/// split a single wakeup between two consumers (see the module docs). Carries the
/// call's latch next to the receiver, so a waiter that arrives after an earlier
/// child consumed the message still learns that the call was cancelled.
pub struct CancelSignal {
    /// The one wakeup, for a wait that is already blocked.
    receiver: Receiver<()>,
    /// The call's sticky latch, for a worker about to start a new child.
    latched: Arc<AtomicBool>,
}

/// The sending side of one tool call's cancel signal, held by the dispatcher.
///
/// Dropping it does not cancel anything — it only disconnects the channel, which
/// every waiter must treat as "no signal available" (see the module docs).
pub struct CancelHandle {
    /// The wakeup, delivered to whichever child is waiting.
    sender: Sender<()>,
    /// Shared with the signal: set by [`CancelHandle::send`] and never cleared.
    latched: Arc<AtomicBool>,
}

/// Create a connected signal/handle pair for one tool call.
///
/// The channel is unbounded because a cancel is a single buffered message: the
/// sender may fire at most once, and the receiver must still observe it if the
/// tool was not yet waiting when it arrived. The latch is shared by the two
/// halves and starts unset, so a fresh pair is a live call.
#[must_use]
pub fn cancel_pair() -> (CancelSignal, CancelHandle) {
    let (tx, rx) = crossbeam_channel::unbounded();
    let latched = Arc::new(AtomicBool::new(false));
    (
        CancelSignal {
            receiver: rx,
            latched: Arc::clone(&latched),
        },
        CancelHandle {
            sender: tx,
            latched,
        },
    )
}

impl CancelSignal {
    /// A signal that never fires, for a test call with no request behind it.
    ///
    /// Backed by [`crossbeam_channel::never`], which is not a channel whose sender
    /// was dropped but a channel that has no sender at all: it never receives a
    /// message **and never disconnects**. A wait that selects on it therefore
    /// simply blocks on its other arms, and it never reads as a cancel — nothing
    /// ever arrives, so there is nothing to mistake for a stop. (The "a disconnect
    /// is not a cancel" rule covers the opposite shape: a *dropped* handle, whose
    /// receiver is ready forever with an error.) Its latch has no handle pointing
    /// at it either, so [`is_cancelled`](CancelSignal::is_cancelled) stays `false`
    /// for its whole life — which is what a call nothing can cancel means.
    #[cfg(test)]
    #[must_use]
    pub fn never() -> Self {
        // Test-only constructor: a production call carries `None` in
        // `ToolContext::cancel` for "nothing can cancel this", and only the unit
        // tests need the connected-but-never-ready shape told apart from it. Kept
        // `#[cfg(test)]` so a build without the test harness never holds it.
        Self {
            receiver: crossbeam_channel::never(),
            latched: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Borrow the receiver to wait on (`recv`, `recv_deadline`, or a
    /// `select!` arm).
    ///
    /// This is what a spawn helper hands its wait loop when the signal is owned
    /// by a context that outlives the wait. Borrowing keeps the latch reachable,
    /// so a wait can be armed and a later child still asked whether the call is
    /// cancelled.
    #[must_use]
    pub fn receiver(&self) -> &Receiver<()> {
        &self.receiver
    }

    /// A copy of this signal that shares the latch but has no wakeup of its own.
    ///
    /// For work that runs *inside* another call — a guest tool call in the RISC-V
    /// VM, a sub-tool of `run_series` that derives a nested context — which must
    /// be able to ask "is the call cancelled?" without taking a second consumer
    /// of the one wakeup (see the module docs on why the receiver is not
    /// cloneable).
    ///
    /// The copy answers [`is_cancelled`](Self::is_cancelled) exactly as the
    /// original does, because it reads the same latch. What it cannot do is
    /// *sleep* on a cancel: its receiver is [`crossbeam_channel::never`], so a
    /// wait armed on it stays blocked on its other arms. That split is the point
    /// — a nested child refuses to start once the call is cancelled (the
    /// pre-spawn latch gate in `run_child`), while a child that is already
    /// running is still bounded only by its budget, since a latch answers
    /// questions and cannot wake a wait.
    #[must_use]
    pub fn latched_only(&self) -> Self {
        Self {
            receiver: crossbeam_channel::never(),
            latched: Arc::clone(&self.latched),
        }
    }

    /// Has this call been cancelled?
    ///
    /// A non-blocking read of the pair's latch — never a wait. "Is a message
    /// queued" is the wrong question for a second child of the same call: the
    /// first one may already have consumed the message while the call stayed
    /// cancelled, so this answers for the life of the signal instead.
    ///
    /// `Relaxed` because the bit carries no data of its own: it says only that
    /// the call is over, and the wakeup that acts on that travels over the
    /// channel. The same ordering the cooperative `ToolContext::cancelled` flag
    /// uses.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.latched.load(Ordering::Relaxed)
    }
}

impl CancelHandle {
    /// Cancel the call: latch the signal, then wake its waiter.
    ///
    /// The order is load-bearing. Latching first means a child that reads the
    /// latch a moment later refuses to start, while a child already waiting is
    /// still woken by the message — so there is no instant in which the cancel is
    /// visible to neither. Sending first would let a wait consume the message
    /// with the latch still unset, which is exactly the window that lets a later
    /// child of a cancelled call run to its full budget.
    ///
    /// A disconnected receiver is not an error: it means the call is already
    /// over and there is nothing left to wake, so the send is dropped. The latch
    /// is set either way — the call was cancelled, whether or not anyone was
    /// still listening.
    pub fn send(&self) {
        self.latched.store(true, Ordering::Relaxed);
        let _ = self.sender.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::TryRecvError;

    /// `never()` must never deliver a message: it is the signal for calls with no
    /// request behind them, so any wakeup would be a spurious cancel.
    ///
    /// The assertion is on `Empty`, not on "some error": the two absent-signal
    /// shapes are different channel states, and a waiter has to tell them apart
    /// (`tools::child`'s wait drops the disconnected arm and keeps the never-ready
    /// one). A dropped handle is `Disconnected` (see the latch case below);
    /// `never()` is empty forever.
    #[test]
    fn never_signal_delivers_nothing() {
        let signal = CancelSignal::never();
        assert_eq!(signal.receiver().try_recv(), Err(TryRecvError::Empty));
        assert!(!signal.is_cancelled());
    }

    /// A live pair fires exactly the one message the handle sends.
    #[test]
    fn send_wakes_the_signal() {
        let (signal, handle) = cancel_pair();
        assert!(signal.receiver().try_recv().is_err());
        handle.send();
        assert_eq!(signal.receiver().try_recv(), Ok(()));
        // One send, one wakeup: the queue is not what makes the cancel stick (the
        // latch is), so a second receive finds nothing.
        assert!(signal.receiver().try_recv().is_err());
    }

    /// Sending after the signal is gone is a no-op, not a panic: a call that
    /// already finished must not be able to take the dispatcher down.
    #[test]
    fn send_after_the_signal_is_dropped_is_a_no_op() {
        let (signal, handle) = cancel_pair();
        drop(signal);
        handle.send();
    }

    /// The latch is what makes a cancel survive being consumed.
    ///
    /// The first child of a call takes the queued message and is woken by it; a
    /// second child must still see that the call is over, even though the queue
    /// is now empty. Without the latch the second child starts a process that
    /// runs to its full budget on a call the dispatcher has already reported as
    /// cancelled.
    #[test]
    fn a_send_latches_the_signal_past_the_message_being_consumed() {
        let (signal, handle) = cancel_pair();
        assert!(!signal.is_cancelled(), "a fresh pair is a live call");

        handle.send();
        assert!(signal.is_cancelled(), "a send must latch the signal");

        // The first child's wait consumes the wakeup — the exact case that used
        // to leave nothing behind for the rest of the call.
        assert_eq!(signal.receiver().try_recv(), Ok(()));
        assert!(
            signal.receiver().try_recv().is_err(),
            "queue is empty again"
        );
        assert!(
            signal.is_cancelled(),
            "the cancel must outlive the message that carried it"
        );
    }

    /// A signal nothing can cancel never latches — it is the shape a direct or
    /// test call gets, and it must never read as cancelled.
    #[test]
    fn never_never_latches() {
        let signal = CancelSignal::never();
        assert!(!signal.is_cancelled());
        // Reading is not consuming: a repeated check answers the same thing, and
        // drains nothing.
        assert!(!signal.is_cancelled());
        assert_eq!(signal.receiver().try_recv(), Err(TryRecvError::Empty));
    }

    /// A disconnect is NOT a cancel, and that holds for the latch too: only a
    /// send cancels. A requester that went away leaves the call free to deliver
    /// the real result it may still produce.
    #[test]
    fn a_dropped_handle_does_not_latch() {
        let (signal, handle) = cancel_pair();
        drop(handle);
        assert!(!signal.is_cancelled(), "a dropped handle cancels nothing");
        // The channel is *disconnected* — every receive fails with
        // `Disconnected`, unlike the `Empty` a `never()` receiver answers forever —
        // and the latch is still clear. The two are independent, and only the
        // latch means "cancelled".
        assert_eq!(
            signal.receiver().try_recv(),
            Err(TryRecvError::Disconnected)
        );
        assert!(!signal.is_cancelled());
    }

    /// A nested copy shares the fact but not the wakeup: it answers
    /// `is_cancelled` after the handle fires, and it never holds a message — so
    /// the parent's single wakeup stays the parent's.
    #[test]
    fn a_latched_only_copy_answers_but_never_wakes() {
        let (signal, handle) = cancel_pair();
        let nested = signal.latched_only();

        assert!(!nested.is_cancelled(), "a live call reads as live");
        assert!(nested.receiver().try_recv().is_err());

        handle.send();
        assert!(
            nested.is_cancelled(),
            "the copy reads the same latch as the signal it came from"
        );
        // The wakeup went to the parent's queue; the copy has no queue at all,
        // which is what keeps a nested child from stealing it.
        assert_eq!(signal.receiver().try_recv(), Ok(()));
        assert!(nested.receiver().try_recv().is_err());
    }
}
