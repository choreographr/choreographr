//! Reading a tool child's pipe to EOF without ever blocking the child.
//!
//! # Two platforms, two bounds
//!
//! Unix drains in `poll(2)` slices, so the stop signal sent once the direct child
//! is reaped is observed within one slice: a surviving grandchild that inherited
//! the pipe write-end can keep producing without holding the tool open. Windows
//! anonymous pipes have neither `poll` nor a non-blocking mode, so a drain there
//! is a plain blocking read bounded by the Job Object instead — terminating the
//! job closes every descendant's write-end, the only thing that unblocks the
//! read. [`drain_fd`] and [`drain_reader`] are the two halves of that split.
//!
//! # Why a drain must be bounded
//!
//! Both halves share one contract: a drain consumes every byte the child wrote, so
//! the child can never deadlock on a full pipe, while what it *keeps* is bounded
//! separately — [`DrainAccumulate::Capped`] holds the first `n` bytes and
//! [`DrainAccumulate::None`] holds nothing, letting a streaming caller take the
//! bytes through `on_data` instead. Without that bound a `cat /dev/zero` class
//! command would buffer its entire output in daemon memory even though the final
//! tool result is truncated at `MAX_TOOL_OUTPUT_BYTES` anyway.
//!
//! What the bytes become — complete lines, a capped live stream — belongs to
//! [`merge`](super::merge); this module only moves them.

use super::Drain;
use crate::tools::MAX_TOOL_OUTPUT_BYTES;
use choreo_sanitize::ByteBudget;
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
use std::sync::mpsc;
#[cfg(unix)]
use std::time::Duration;
use tracing::debug;

/// Bounded wait used by the Unix pipe-drain helpers: `poll(2)` in 100ms slices
/// so a stop signal (sent once the direct child is reaped) is observed quickly.
/// See [`poll_readable`] for why the drain must be bounded.
#[cfg(unix)]
pub(super) const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(100);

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
/// (sent by [`Sink::finish`](super::Sink::finish) once the child is reaped) cut
/// the wait short.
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
pub(super) enum DrainAccumulate {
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
pub(super) fn drain_fd<R: Read + AsFd>(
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
pub(super) fn drain_reader<R: Read + Send>(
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

/// Spawn a background thread that drains a capped stdout/stderr pipe into a Vec,
/// delivering the buffer over a completion channel. The `JoinHandle` is only
/// reaped once the buffer has been delivered; on the give-up path it is dropped
/// instead, detaching the (wedged) thread.
///
/// Unix: non-blocking poll slices, bounded by `stop_rx`.
/// Windows: blocking reads, bounded by the Job Object (see [`drain_reader`]).
#[cfg(unix)]
pub(super) fn spawn_capped_drain<R: Read + AsFd + Send + 'static>(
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
pub(super) fn spawn_capped_drain<R: Read + Send + 'static>(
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::io::Write;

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
}
