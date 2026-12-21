//! Bridge a tool call's cancellation state into a `heifer` [`DecodeControl`].
//!
//! A HEIC decode has no dispatcher behind it and cannot select on a channel, so
//! the image normalization paths hand `heifer` a [`DecodeControl`] wired to the
//! call's cancellation: the cooperative `ToolContext::cancelled` flag and the
//! per-call cancel latch.
//!
//! # Why the latch, not the live receiver
//!
//! A call's cancel signal carries a **one-shot** wakeup receiver: cloning or
//! re-borrowing it as a second consumer splits the single wakeup and can steal it
//! from the normal waiter. The decode path therefore captures
//! [`CancelSignal::latched_only`] — the same latch, its own never-ready receiver —
//! so it can *ask* whether the call was cancelled without ever touching the live
//! channel.
//!
//! # Best-effort granularity
//!
//! `heifer` checks the control at tile/sequence boundaries and invokes its
//! progress callback as each tile or frame completes. The callback attached here
//! polls the context's flag/latch on each progress report and calls
//! [`DecodeControl::cancel`] when either is set, so a cancel that lands mid-decode
//! is noticed at the next tile boundary — best-effort at that granularity, not
//! an immediate interruption of the current HEVC frame. An already-cancelled call
//! is pre-cancelled before the decode starts so `heifer`'s initial check fails
//! immediately.

use choreo_image::DecodeControl;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::ToolExecError;
use super::cancel::CancelSignal;
use super::context::ToolContext;

/// Build a [`DecodeControl`] for this call, or `None` when there is no context
/// (a direct or test invocation with nothing that can cancel it).
///
/// The returned control:
/// - is pre-cancelled when [`ToolContext::is_cancelled`] is already true;
/// - carries a progress callback that, on each completed tile/sequence unit,
///   reads the context's cooperative flag and cancel latch (captured as
///   [`CancelSignal::latched_only`], never the live receiver) and latches the
///   control's cancellation when either is set.
pub(crate) fn decode_control_for(ctx: Option<&ToolContext>) -> Option<DecodeControl> {
    let ctx = ctx?;
    let control = DecodeControl::new();
    if ctx.is_cancelled() {
        control.cancel();
    }
    // `with_progress` consumes the control, so clone it first: the clone shares
    // the same cancellation state as the returned control, letting the callback
    // latch cancellation without a second control.
    let cancel_target = control.clone();
    let flag = Arc::clone(&ctx.cancelled);
    // `latched_only` shares the call's latch without a second consumer of the
    // one-shot wakeup receiver (see the module docs).
    let signal = ctx.cancel.as_ref().map(CancelSignal::latched_only);
    Some(control.with_progress(move |_progress| {
        if flag.load(Ordering::Relaxed) || signal.as_ref().is_some_and(CancelSignal::is_cancelled) {
            cancel_target.cancel();
        }
    }))
}

/// Map an image-normalization `io::Error` into a [`ToolExecError`]: the
/// decode-cancellation error becomes the caller's cancellation wording, while
/// every other error keeps the caller's existing formatted message.
///
/// Cancellation is detected with [`crate::image_prep::is_decode_cancelled`], so a
/// genuine `Interrupted` syscall is never misreported as a cancellation.
/// Centralising the check keeps every image tool's cancellation wording
/// consistent and stops a cancelled decode from being reported as a generic
/// malformed-image failure.
pub(crate) fn image_io_error(
    error: &std::io::Error,
    cancelled_message: &'static str,
    format: impl FnOnce(&std::io::Error) -> String,
) -> ToolExecError {
    if crate::image_prep::is_decode_cancelled(error) {
        ToolExecError(cancelled_message.to_string())
    } else {
        ToolExecError(format(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::admin::tests::test_context;
    use crate::tools::cancel::cancel_pair;
    use choreo_image::DecodeError;
    use std::sync::atomic::AtomicBool;

    /// A 520x100 tiled HEIC: two tiles, so a progress report happens between
    /// them and the callback can latch cancellation for the next boundary.
    const HEIC_TILED: &[u8] =
        include_bytes!("../../../choreo-image/tests/fixtures/heic-520x100-grid.heic");

    #[test]
    fn no_context_yields_no_control() {
        assert!(decode_control_for(None).is_none());
    }

    #[test]
    fn pre_cancelled_context_yields_a_cancelled_control() {
        let (mut ctx, _tx) = test_context();
        ctx.cancelled = Arc::new(AtomicBool::new(true));
        let control = decode_control_for(Some(&ctx)).expect("a context yields a control");
        assert!(control.is_cancelled());
    }

    #[test]
    fn progress_callback_latches_the_flag_for_the_next_tile() {
        let (ctx, _tx) = test_context();
        let control = decode_control_for(Some(&ctx)).expect("a context yields a control");
        assert!(!control.is_cancelled());
        // Flip the cooperative flag AFTER building the control: the initial
        // check passes, and only the per-tile progress callback can observe it.
        ctx.cancelled.store(true, Ordering::Relaxed);
        let err = choreo_image::decode_heic_with_control(HEIC_TILED, Some(&control))
            .expect_err("the callback must latch cancellation between tiles");
        assert!(
            matches!(err, DecodeError::Cancelled),
            "expected Cancelled, got: {err}"
        );
    }

    #[test]
    fn image_io_error_maps_the_cancelled_error_to_the_cancellation_message() {
        let cancelled = image_io_error(
            &crate::image_prep::decode_cancelled_error(),
            "image read cancelled",
            |e| format!("failed to read image: {e}"),
        );
        assert_eq!(cancelled.0, "image read cancelled");

        // A plain `Interrupted` that is NOT our cancellation marker must not be
        // misreported as a cancellation.
        let interrupted = image_io_error(
            &std::io::Error::new(std::io::ErrorKind::Interrupted, "real eintr"),
            "image read cancelled",
            |e| format!("failed to read image: {e}"),
        );
        assert_eq!(interrupted.0, "failed to read image: real eintr");

        let other = image_io_error(
            &std::io::Error::new(std::io::ErrorKind::InvalidData, "bad heic"),
            "image read cancelled",
            |e| format!("failed to read image: {e}"),
        );
        assert_eq!(other.0, "failed to read image: bad heic");
    }

    #[test]
    fn progress_callback_latches_the_cancel_latch_for_the_next_tile() {
        let (mut ctx, _tx) = test_context();
        let (signal, handle) = cancel_pair();
        ctx.cancel = Some(signal);
        let control = decode_control_for(Some(&ctx)).expect("a context yields a control");
        assert!(!control.is_cancelled());
        // Set the latch (and enqueue the wakeup we deliberately never consume)
        // after the control is built, so only the callback can observe it.
        handle.send();
        let err = choreo_image::decode_heic_with_control(HEIC_TILED, Some(&control))
            .expect_err("the callback must latch cancellation between tiles");
        assert!(
            matches!(err, DecodeError::Cancelled),
            "expected Cancelled, got: {err}"
        );
    }
}
