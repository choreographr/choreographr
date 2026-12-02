//! Reading a tool child's pipe to EOF without ever blocking the child.
//!
//! # Two platforms, two bounds
//!
//! A Unix drain waits in `poll(2)` on two fds at once: the child's pipe and a
//! self-pipe of its own. The self-pipe is the stop signal — one byte written into
//! it once the direct child is reaped wakes the wait immediately — so a stop is an
//! event the drain observes at once, and a surviving grandchild that inherited the
//! pipe write-end can keep producing without holding the tool open. Windows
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
#[cfg(unix)]
use rustix::event::{PollFd, PollFlags};
#[cfg(windows)]
use std::io::Read;
#[cfg(unix)]
use std::io::{PipeReader, PipeWriter};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::sync::mpsc;
use tracing::debug;

/// The sending side of a drain's stop signal.
///
/// A Unix drain waits in `poll(2)` on its child's pipe, a wait with no other exit
/// while a surviving grandchild keeps that pipe's write end open — so the stop has
/// to arrive as another fd becoming readable. [`DrainStop::stop`] writes one byte
/// into a self-pipe and [`PollSet`] waits on its read end beside the child's
/// pipe; the byte is never read, only waited on.
#[cfg(unix)]
pub(super) struct DrainStop {
    /// `None` when the stop pipe could not be created: the drain then runs with no
    /// stop signal at all (see [`DrainStop::pair`]).
    write_end: Option<PipeWriter>,
}

/// The drain side of the stop signal: polled beside the child's pipe, never read
/// from.
///
/// Dropping the [`DrainStop`] hangs this end up as well, so a drain left running
/// past its completion grace wakes and exits as soon as the run releases the
/// sending side, instead of staying blocked until the survivor closes its pipe.
#[cfg(unix)]
pub(super) struct DrainStopGuard {
    /// `None` for a guard that can never fire: the drain then polls its child
    /// alone and waits for a real EOF (see [`DrainStop::pair`]).
    read_end: Option<PipeReader>,
}

#[cfg(unix)]
impl DrainStop {
    /// Create the stop pair, degrading to a guard that never fires if the pipe
    /// cannot be created.
    ///
    /// Losing the stop signal costs only the bound on a drain that a survivor
    /// could hold open — the drain still reads its child to EOF — so it must not
    /// fail the run. Returning the pair rather than a `Result` keeps that
    /// fallback in one place instead of at each of the two drain sets.
    pub(super) fn pair() -> (DrainStop, DrainStopGuard) {
        match open_stop_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                debug!(
                    error = %e,
                    "could not create the drain stop pipe; draining without a stop signal"
                );
                (
                    DrainStop { write_end: None },
                    DrainStopGuard { read_end: None },
                )
            }
        }
    }

    /// Wake the drain's `poll(2)`.
    ///
    /// One byte, never blocking: the write end is non-blocking (see
    /// [`open_stop_pipe`]), so a full pipe buffer — which can only mean the stop is
    /// already pending — drops the byte instead of stalling the thread that reaped
    /// the child. Errors are ignored for the same reason: a failed write says the
    /// drain already stopped, or that there is no stop pipe at all, and neither is
    /// a reason to fail the run.
    pub(super) fn stop(&self) {
        let Some(write_end) = self.write_end.as_ref() else {
            return;
        };
        let _ = rustix::io::write(write_end, &[1u8]);
    }
}

#[cfg(unix)]
impl DrainStopGuard {
    /// The fd to poll beside the child's pipe, or `None` for a guard that can
    /// never fire.
    fn pollable(&self) -> Option<rustix::fd::BorrowedFd<'_>> {
        self.read_end.as_ref().map(AsFd::as_fd)
    }
}

/// Create the stop pipe: a read end for the drain to poll, a write end for
/// [`DrainStop::stop`].
///
/// `std::io::pipe` creates both ends close-on-exec (through `pipe2` where the
/// kernel has it), which is what keeps a tool child the daemon spawns next from
/// inheriting them: a control fd leaked into an unrelated process stays open for
/// as long as that process lives, and a stop written into a self-pipe whose other
/// end a stranger holds is a wake-up nobody is waiting for.
///
/// Only the write end is made non-blocking, because only it is written to; the
/// read end is never read, only passed to `poll(2)`.
#[cfg(unix)]
fn open_stop_pipe() -> std::io::Result<(DrainStop, DrainStopGuard)> {
    let (read_end, write_end) = std::io::pipe()?;
    set_nonblocking(write_end.as_fd())?;
    Ok((
        DrainStop {
            write_end: Some(write_end),
        },
        DrainStopGuard {
            read_end: Some(read_end),
        },
    ))
}

/// The descriptors one drain waits on, built once and reused for every round:
/// the child's pipe, plus the stop guard when the platform created one. The set's
/// membership never changes for the life of a drain, and `poll` overwrites
/// `revents` on each call, so one set serves every round — a large output's
/// thousands of waits cost no per-round heap allocation.
#[cfg(unix)]
struct PollSet<'a> {
    fds: [PollFd<'a>; 2],
    count: usize,
}

#[cfg(unix)]
impl<'a> PollSet<'a> {
    /// Build the set for one drain: slot 0 is the child's pipe and slot 1 the
    /// stop guard. A guard that could not be created is simply absent — the
    /// child's descriptor fills slot 1 as well and `count` keeps that slot out of
    /// the polled slice, so the drain waits for data or EOF alone, with no stop
    /// signal and so no bound on a surviving grandchild.
    fn new(fd: BorrowedFd<'a>, stop: &'a DrainStopGuard) -> Self {
        let child = PollFd::from_borrowed_fd(fd, PollFlags::IN);
        match stop.pollable() {
            Some(guard) => Self {
                fds: [child, PollFd::from_borrowed_fd(guard, PollFlags::IN)],
                count: 2,
            },
            None => Self {
                fds: [child, PollFd::from_borrowed_fd(fd, PollFlags::IN)],
                count: 1,
            },
        }
    }

    /// Wait until the child's pipe has something to read or the drain is
    /// stopped, using `poll(2)`. Returns `true` when a read should be attempted
    /// (data or EOF pending); returns `false` when the stop fired or `poll`
    /// failed, in which case the caller stops draining.
    ///
    /// The wait is event-driven on both sides and has no timeout: `poll(2)`
    /// blocks until one of the two fds is ready, and the stop wakes it through a
    /// byte written into the self-pipe (see [`DrainStop`]). The drain still has
    /// to be bounded by *something*, because after the direct child is reaped a
    /// surviving grandchild (e.g. a backgrounded `sleep 10 &` that inherited the
    /// stdout pipe) would otherwise keep a blocking `read(2)` in the drain thread
    /// open until the grandchild exits on its own — turning a 500ms tool budget
    /// into a multi-second hang.
    ///
    /// The child's pipe wins a tie: when it has data or is at EOF the drain
    /// reads it even though a stop is pending, so whatever the child wrote
    /// before the stop landed is still returned and the stop ends the wait only
    /// once there is nothing left to read.
    fn wait(&mut self) -> bool {
        loop {
            // No timeout: the only ways out of this call are a ready fd and a
            // failed poll.
            match rustix::event::poll(self.polled(), None) {
                // poll(2) reports 0 only when the timeout expires, and this call
                // has none, so it cannot happen here; treating it as a stop keeps
                // a wake nobody asked for from spinning the loop.
                Ok(0) => return false,
                Ok(_) => {
                    // HUP and ERR count as ready: the read that follows returns
                    // the EOF or the error that ends the drain.
                    let child_ready = self.fds.first().is_some_and(|child| {
                        child
                            .revents()
                            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                    });
                    // Every other fd in the set is the stop guard, so a wake the
                    // child's pipe did not cause is the stop.
                    return child_ready;
                }
                // rustix does not auto-retry EINTR, so the INTR branch loops back
                // to match libc's behaviour.
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => {
                    debug!(error = %e, "poll on child pipe failed; stopping drain");
                    return false;
                }
            }
        }
    }

    /// The polled slice: the slots the set actually holds. `count` never exceeds
    /// the array's length, so the fallback is unreachable — and a degenerate
    /// empty set would report no ready fd rather than panic.
    fn polled(&mut self) -> &mut [PollFd<'a>] {
        let count = self.count;
        self.fds.get_mut(..count).unwrap_or_default()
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

/// Read `reader`'s descriptor to EOF, or until the drain is stopped, returning
/// everything read. `on_data` is invoked with each chunk (used for
/// line-streaming). [`DrainAccumulate::Capped`] bounds the returned buffer at `n`
/// bytes — the *first* `n` bytes are kept, matching the byte-cap truncation the
/// final tool result applies — while `on_data` still sees every chunk and the
/// drain keeps consuming, so a child that out-produces the cap can never deadlock
/// on a full pipe.
///
/// The fd is put in non-blocking mode first so the drain loop can consume every
/// byte available per `poll` verdict (full throughput for large outputs) without
/// ever blocking on an empty pipe whose write end is still open (a surviving
/// grandchild). If `fcntl` fails — which never happens on a freshly-created pipe
/// — the code falls back to reading a single chunk per poll verdict, which is
/// safe but slower.
#[cfg(unix)]
pub(super) fn drain_fd<R: AsFd>(
    reader: R,
    stop: &DrainStopGuard,
    on_data: &mut dyn FnMut(&[u8]),
    accumulate: DrainAccumulate,
) -> Vec<u8> {
    // The one descriptor this drain polls and reads. Both go through the borrow
    // rather than through `Read` on `reader`, because the poll set holds that
    // borrow for the drain's whole life while the set is reused across rounds;
    // `reader` is kept only to own the pipe's read end until the last round. No
    // raw-fd unsafe is involved.
    let fd = reader.as_fd();
    let nonblocking = set_nonblocking(fd).is_ok();
    if !nonblocking {
        debug!(
            fd = fd.as_raw_fd(),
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
    let mut set = PollSet::new(fd, stop);
    loop {
        if !set.wait() {
            break;
        }
        // Drain everything currently buffered (non-blocking reads loop until
        // EAGAIN). In the blocking-fd fallback, read at most once per poll
        // verdict so the read is always bounded by the poll result.
        loop {
            match rustix::io::read(fd, &mut buf) {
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
                Err(rustix::io::Errno::WOULDBLOCK) => break, // drained
                Err(rustix::io::Errno::INTR) => {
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

/// Put `fd` in non-blocking mode.
#[cfg(unix)]
fn set_nonblocking(fd: rustix::fd::BorrowedFd<'_>) -> rustix::io::Result<()> {
    // F_GETFL then F_SETFL with O_NONBLOCK is the standard way to make a pipe
    // non-blocking; only the fd's own behaviour changes (the child's writes to the
    // other end of its pipe are unaffected).
    let flags = rustix::fs::fcntl_getfl(fd)?;
    rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK)
}

/// The sending side of a drain's stop signal.
///
/// A Windows drain is a plain blocking read that only the Job Object can unblock
/// (see [`drain_reader`]), so nothing on this side consults the signal: the type
/// keeps the shape it has on Unix — a channel this end sends on and the drain end
/// never receives from — so both platforms present the same type to the drain
/// sets.
#[cfg(windows)]
pub(super) struct DrainStop {
    stop: mpsc::Sender<()>,
}

/// The drain side of the stop signal on Windows: held, never received from. The
/// Job Object is what bounds a Windows drain.
#[cfg(windows)]
pub(super) struct DrainStopGuard {
    // `_`-prefixed because nothing reads it: the receiver exists only so the
    // sender has a peer.
    _stop: mpsc::Receiver<()>,
}

#[cfg(windows)]
impl DrainStop {
    /// Create the signal pair. A channel cannot fail, so there is no fallback
    /// here.
    pub(super) fn pair() -> (DrainStop, DrainStopGuard) {
        let (stop, guard) = mpsc::channel::<()>();
        (DrainStop { stop }, DrainStopGuard { _stop: guard })
    }

    /// Send the signal. Nothing receives it on Windows (see the type docs), so this
    /// is a no-op; a failed send means the receiver is gone, which is equally
    /// nothing to act on.
    pub(super) fn stop(&self) {
        let _ = self.stop.send(());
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
/// Unix: non-blocking reads off the descriptor, bounded by the stop signal (see
/// [`DrainStop`]). Windows: blocking reads, bounded by the Job Object (see
/// [`drain_reader`]).
#[cfg(unix)]
pub(super) fn spawn_capped_drain<R: AsFd + Send + 'static>(
    reader: R,
    stop: DrainStopGuard,
) -> Drain<Vec<u8>> {
    let (done_tx, done_rx) = mpsc::channel::<Vec<u8>>();
    let handle = std::thread::spawn(move || {
        let buf = drain_fd(
            reader,
            &stop,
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
    _stop: DrainStopGuard, // Windows drains are bounded by the Job Object, not a stop signal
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
        // everything without the stop ever firing. Deterministic — the data is
        // buffered and EOF is signalled by drop, so nothing waits on a clock.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(b"line1\nline2\n").expect("write");
        drop(writer); // EOF

        let (_stop, guard) = DrainStop::pair();
        let got = drain_fd(reader, &guard, &mut |_| {}, DrainAccumulate::None);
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

        let (_stop, guard) = DrainStop::pair();
        let got = drain_fd(reader, &guard, &mut |_| {}, DrainAccumulate::None);
        assert_eq!(got, payload);
    }

    #[test]
    #[cfg(unix)]
    fn drain_fd_stops_when_signalled_even_with_open_writer() {
        // A pipe whose write end stays open simulates a surviving grandchild
        // holding the shell's stdout pipe after the direct child is reaped.
        // Signalling the stop must end the drain instead of leaving it waiting for
        // the writer to close, and already-buffered data is still returned.
        //
        // This is also the proof that the wait is event-driven rather than sliced:
        // the poll has no timeout, so observing the guard is the only way the drain
        // can return here. The stop fires before the drain starts and the writer
        // never closes, so nothing in the test waits on a clock.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(b"hello").expect("write");
        let (stop, guard) = DrainStop::pair();
        stop.stop();

        let got = drain_fd(reader, &guard, &mut |_| {}, DrainAccumulate::None);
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
        // drop before the drain starts. The payload must stay under the OS pipe
        // buffer (16 KiB on macOS, 64 KiB on Linux) or the blocking write_all would
        // deadlock against a drain that has not started yet.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let payload = vec![b'x'; 12 * 1024];
        writer.write_all(&payload).expect("write");
        drop(writer); // EOF

        let (_stop, guard) = DrainStop::pair();
        let mut seen = 0usize;
        let got = drain_fd(
            reader,
            &guard,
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
