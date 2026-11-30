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
//! # Semantics a waiter must honour
//!
//! - **Exactly one waiter.** The receiver is a queue, not a broadcast: the
//!   message is consumed by whoever receives it first. A second consumer would
//!   silently steal the wakeup from the first.
//! - **A disconnect is NOT a cancel.** Only a received `()` means "stop now".
//!   A dropped [`CancelHandle`] means the requester is gone; the call may still
//!   deliver a real result, and reporting it as cancelled would discard work
//!   that actually completed. A waiter therefore treats a disconnected channel
//!   as "no signal available", not as a stop.
//! - **The send is buffered.** A cancel that lands before the tool reaches its
//!   wait is still observed when it gets there, so no wakeup is lost to timing.

use crossbeam_channel::{Receiver, Sender};

/// The receiving side of one tool call's cancel signal.
///
/// Receiving `()` means "stop now". Deliberately not `Clone`: two clones would
/// split a single wakeup between two consumers (see the module docs).
pub struct CancelSignal(Receiver<()>);

/// The sending side of one tool call's cancel signal, held by the dispatcher.
///
/// Dropping it does not cancel anything — it only disconnects the channel, which
/// every waiter must treat as "no signal available" (see the module docs).
pub struct CancelHandle(Sender<()>);

/// Create a connected signal/handle pair for one tool call.
///
/// The channel is unbounded because a cancel is a single buffered message: the
/// sender may fire at most once, and the receiver must still observe it if the
/// tool was not yet waiting when it arrived.
#[must_use]
pub fn cancel_pair() -> (CancelSignal, CancelHandle) {
    let (tx, rx) = crossbeam_channel::unbounded();
    (CancelSignal(rx), CancelHandle(tx))
}

impl CancelSignal {
    /// A signal that never fires, for direct and test calls with no request
    /// behind them.
    ///
    /// Backed by [`crossbeam_channel::never`]: a receiver with no live sender, so
    /// no `()` can ever arrive. A wait that selects on it simply stays blocked on
    /// its other arms, and the "disconnect is not a cancel" rule keeps it from
    /// reporting a stop.
    #[must_use]
    pub fn never() -> Self {
        Self(crossbeam_channel::never())
    }

    /// Borrow the receiver to wait on (`recv`, `recv_deadline`, or a
    /// `select!` arm).
    ///
    /// This is what a spawn helper hands its wait loop when the signal is owned
    /// by a context that outlives the wait.
    #[must_use]
    pub fn receiver(&self) -> &Receiver<()> {
        &self.0
    }

    /// Take the receiver, for a wait loop that owns its signal rather than
    /// borrowing one (e.g. one moved into a thread).
    #[must_use]
    pub fn into_receiver(self) -> Receiver<()> {
        self.0
    }
}

impl CancelHandle {
    /// Wake the call's waiter.
    ///
    /// A disconnected receiver is not an error: it means the call is already
    /// over and there is nothing left to wake, so the send is dropped.
    pub fn send(&self) {
        let _ = self.0.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `never()` must never deliver a message: it is the signal for calls with
    /// no request behind them, so any wakeup would be a spurious cancel. Both a
    /// connected-but-empty and a disconnected channel satisfy this, and
    /// `try_recv` distinguishes neither — which is exactly right, because the
    /// contract is about the `()` that arrives, not about the channel state.
    #[test]
    fn never_signal_delivers_nothing() {
        let signal = CancelSignal::never();
        assert!(signal.receiver().try_recv().is_err());
        assert!(signal.into_receiver().try_recv().is_err());
    }

    /// A live pair fires exactly the one message the handle sends.
    #[test]
    fn send_wakes_the_signal() {
        let (signal, handle) = cancel_pair();
        assert!(signal.receiver().try_recv().is_err());
        handle.send();
        assert_eq!(signal.receiver().try_recv(), Ok(()));
        // One send, one wakeup: the queue is not a latch that stays readable.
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
}
