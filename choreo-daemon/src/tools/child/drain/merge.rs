//! Turning a tool child's pipe bytes into the merged, capped, char-aligned
//! stream the client sees.
//!
//! The transport below this (see [`pipe`](super::pipe)) hands over raw chunks;
//! this module decides what a chunk *is*, and two rules shape that.
//!
//! # One budget for the stream and the record
//!
//! A streamed run's body is both forwarded live and returned to the caller, and
//! the two must be byte-identical. One [`ByteBudget`] bounds the forwarded bytes
//! and the same bytes are accumulated into the body in send order
//! ([`StreamByteCap::push`]), so the client's live view, the recorded body, and
//! the caller's final cap all agree. The budget is reduced by the caller's record
//! framing first, which makes the cap applied at format time a no-op.
//!
//! # Lines break only at char boundaries
//!
//! Lines are split only at char boundaries ([`partial_tail_len`]), so a
//! multi-byte character straddling a flush boundary cannot render as a
//! replacement char live and as the real character in the record.

use super::Drain;
#[cfg(unix)]
use super::pipe::drain_fd;
#[cfg(windows)]
use super::pipe::drain_reader;
use super::pipe::{DrainAccumulate, DrainStopGuard};
use choreo_sanitize::ByteBudget;
use crossbeam_channel::{Receiver, Sender};
// Only the Windows drain still goes through `Read`: a Unix drain polls and reads
// its descriptor directly (see `pipe::PollSet`), so its bound is `AsFd` alone.
#[cfg(windows)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::AsFd;
use std::sync::mpsc;

/// Maximum bytes buffered for an unterminated line before it is flushed forward
/// as a partial chunk. A pathological child that writes megabytes without ever
/// emitting a newline would otherwise grow `pending` without bound (two pipes ×
/// unbounded per-line buffers). Real-world lines are far smaller; the partial
/// chunks are concatenated back together downstream, so the byte stream is
/// unchanged — only the chunking differs.
const MAX_PENDING_LINE_BYTES: usize = 16 * 1024;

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
    // `split_off` moves only the tail into a fresh buffer and leaves the flushed
    // line owning `pending`'s original allocation, so emitting a full 16 KiB
    // chunk costs no copy: the ≤5-byte tail is all that is copied out.
    let tail = pending.split_off(split);
    let line = std::mem::replace(pending, tail);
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

/// Forward a bounded total of bytes through a streaming channel, appending the
/// shared `...[truncated]` byte-cap marker exactly once when the cap is hit and
/// dropping everything after. The bounded streaming *channel* only bounds
/// in-flight chunks (backpressure); this caps the *total*, so a long-running
/// command cannot push an unbounded live view to the client. The final recorded
/// result is separately capped by the caller's formatting, but the streamed view
/// must not diverge from it — the stream budget reserves the record framing (see
/// [`RecordFraming`](super::super::RecordFraming)) so that final cap is a no-op.
/// The cap accounting itself is the shared [`ByteBudget`] (the same engine
/// `drain_fd` and the VM's guest-WRITE path use), so all streaming paths agree on
/// the "first N bytes + one marker" contract.
pub(super) struct StreamByteCap {
    budget: ByteBudget,
    tx: Sender<Vec<u8>>,
    /// Signalled when a stop lands — interrupts a send that is blocked on a full
    /// channel so the tool cannot be wedged past its cancel or deadline by a
    /// stalled subscriber.
    abort_rx: Receiver<()>,
}

impl StreamByteCap {
    pub(super) fn new(limit: usize, tx: Sender<Vec<u8>>, abort_rx: Receiver<()>) -> Self {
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
    pub(super) fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> bool {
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
    pub(super) fn forward(&self, bytes: &[u8]) -> bool {
        // One copy for the non-blocking attempt: a full channel hands the buffer
        // back inside `TrySendError::Full`, so the blocking send below reuses it
        // instead of copying the chunk again. The backpressure path — the common
        // one — therefore copies once.
        let pending = match self.tx.try_send(bytes.to_vec()) {
            Ok(()) => return true,
            // The receiver is gone, so nothing can ever be delivered: that is the
            // same answer the `select!` send arm would reach on its first poll,
            // just without waiting for the abort channel to say so.
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return false,
            Err(crossbeam_channel::TrySendError::Full(value)) => value,
        };
        // Whichever arm is ready decides — and if both are, whichever the
        // (non-biased) `select!` picks: the chunk is delivered, or the stop is
        // honoured. `pending` is moved into the send arm, so the abort fallback
        // below builds a fresh buffer from `bytes`.
        crossbeam_channel::select! {
            send(self.tx, pending) -> res => res.is_ok(),
            recv(self.abort_rx) -> abort => match abort {
                Ok(()) => false,
                // A disconnected abort channel is not a stop (see above). This
                // fallback is the one place a chunk is copied twice.
                Err(_) => self.tx.send(bytes.to_vec()).is_ok(),
            },
        }
    }
}

/// Spawn a background thread that drains `reader` (a piped stdout or stderr
/// handle) to EOF — or until the drain is stopped — splitting the bytes into
/// complete lines (CRLF folded) and forwarding each to `merge_tx` in arrival
/// order. Any final unterminated remainder is flushed at EOF, matching
/// `BufRead::lines()` semantics. Shared by both drains in
/// [`StreamedDrains`](super::StreamedDrains) so the stdout/stderr handling cannot
/// drift.
///
/// `reader` is fully drained (never blocking the child on a full pipe), but the
/// per-stream accumulation is [`DrainAccumulate::None`]: the merger thread
/// accumulates the body, so the drain's own buffer is kept empty while `on_data`
/// still observes every chunk.
///
/// Unix: bounded by the stop signal, which wakes the drain's `poll(2)`.
/// Windows: bounded by the Job Object (`stop` is unused there).
#[cfg(unix)]
pub(super) fn spawn_line_drain<R>(
    reader: R,
    stop: DrainStopGuard,
    merge_tx: Sender<Vec<u8>>,
) -> Drain<()>
where
    R: AsFd + Send + 'static,
{
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        drain_fd(
            reader,
            &stop,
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
/// the blocking [`drain_reader`] and ignores `stop`: the Job Object bounds the
/// drain (terminating it closes the write-ends), so no stop signal is needed.
#[cfg(windows)]
pub(super) fn spawn_line_drain<R>(
    reader: R,
    _stop: DrainStopGuard,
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
    #[cfg(unix)]
    use super::super::pipe::DrainStop;
    use super::*;
    #[cfg(unix)]
    use std::io::Write;

    // ── line splitting ───────────────────────────────────────────────────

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
        let (_out_stop, out_stop_guard) = DrainStop::pair();
        let (_err_stop, err_stop_guard) = DrainStop::pair();
        let t1 = spawn_line_drain(out_r, out_stop_guard, merge_tx.clone());
        let t2 = spawn_line_drain(err_r, err_stop_guard, merge_tx.clone());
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
}
