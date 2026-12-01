//! The pipe side of a tool child: bounded drains and the stdout/stderr line
//! merger.
//!
//! A child must never block on a full pipe, and the tool must never block on a
//! child that is already gone. Those two constraints set the shape of everything
//! here: every drain runs on its own thread from the moment the child is spawned,
//! and every handoff back to the caller is a completion message on a channel —
//! the message-passing analogue of a join, so the caller waits with a bounded
//! `recv_timeout` instead of polling `is_finished`. Past that bound the handle is
//! dropped to detach the thread rather than hang the tool.
//!
//! # Two platforms, two bounds
//!
//! Unix drains in `poll(2)` slices, so the stop signal sent once the direct child
//! is reaped is observed within one slice: a surviving grandchild that inherited
//! the pipe write-end can keep producing without holding the tool open. Windows
//! anonymous pipes have neither `poll` nor a non-blocking mode, so a drain there
//! is a plain blocking read bounded by the Job Object instead — terminating the
//! job closes every descendant's write-end, the only thing that unblocks the
//! read. [`drain_fd`] and [`drain_reader`] are the two halves of that split;
//! everything above them (the accumulation cap, line splitting, the merger) is
//! shared.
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
//! Lines are split only at char boundaries ([`partial_tail_len`]), so a
//! multi-byte character straddling a flush boundary cannot render as a
//! replacement char live and as the real character in the record.

#[cfg(windows)]
use super::platform::ChildJob;
use super::platform::Isolation;
use super::{RecordFraming, Stop, Watched};
use crate::tools::{
    MAX_TOOL_OUTPUT_BYTES, STREAMING_CHANNEL_CAPACITY, ToolExecError, sanitize_transcript,
};
use choreo_sanitize::ByteBudget;
use crossbeam_channel::{Receiver, Sender};
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd};
use std::process::{ChildStderr, ChildStdout, Output};
use std::sync::mpsc;
use std::time::Duration;
use tracing::{debug, warn};

/// Bounded wait used by the Unix pipe-drain helpers: `poll(2)` in 100ms slices
/// so a stop signal (sent once the direct child is reaped) is observed quickly.
/// See [`poll_readable`] for why the drain must be bounded.
#[cfg(unix)]
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a drain is given to deliver its completion message after the direct
/// child is reaped before the caller gives up on it. A healthy drain delivers in
/// microseconds-to-milliseconds (EOF follows the child's exit); the bound exists
/// only for the wedged case — a surviving grandchild that inherited a pipe
/// write-end. Deliberately generous (1s, not the 100ms poll slice) so a drain
/// that is merely slow to be scheduled — or still consuming a large buffered
/// output — is never mistaken for wedged.
///
/// What happens past the bound is platform-specific (see [`collect_capped_drain`]
/// / [`collect_line_drains`]): on Unix the handle is dropped to detach the
/// thread; on Windows the Job Object is terminated to force EOF (killing the
/// survivor — the only way to close the write-end a blocking read waits on),
/// then [`DRAIN_DETACH_GRACE`] is given for delivery.
const DRAIN_COMPLETION_GRACE: Duration = Duration::from_secs(1);

/// Bound for joining a thread after it has been given every chance to finish: a
/// Windows drain AFTER the Job Object was terminated to force EOF (terminating
/// the job closes every descendant's pipe write-end, so a blocked read unblocks
/// in microseconds; the grace covers the essentially-unreachable case where
/// termination fails), or the stream merger after both drains have disconnected
/// its merge channel (a stalled subscriber can keep it blocked in a send). Past
/// the bound the handle is dropped to detach the thread rather than hang the
/// tool.
const DRAIN_DETACH_GRACE: Duration = Duration::from_secs(5);

/// Maximum bytes buffered for an unterminated line before it is flushed forward
/// as a partial chunk. A pathological child that writes megabytes without ever
/// emitting a newline would otherwise grow `pending` without bound (two pipes ×
/// unbounded per-line buffers). Real-world lines are far smaller; the partial
/// chunks are concatenated back together downstream, so the byte stream is
/// unchanged — only the chunking differs.
const MAX_PENDING_LINE_BYTES: usize = 16 * 1024;

/// A drain thread and the one-shot channel it delivers its result on.
///
/// The completion message is the message-passing analogue of a join: the caller
/// waits with `recv_timeout` instead of polling `is_finished`.
type Drain<T> = (std::thread::JoinHandle<()>, mpsc::Receiver<T>);

/// A running child's output path: every drain (and, for a streamed run, the
/// merger) is already running by the time this exists, so the child can never
/// block on a full pipe while [`watch`](super::watch) waits for it to exit.
pub(super) enum Sink {
    Buffered(BufferedDrains),
    Streamed(StreamedDrains),
}

impl Sink {
    /// Stop the drains, collect what they captured, and pair it with the run's
    /// status and stop reason.
    pub(super) fn finish(
        self,
        isolation: &Isolation,
        watched: Watched,
    ) -> Result<(Output, Option<Stop>), ToolExecError> {
        let (stdout, stderr) = match self {
            Sink::Buffered(drains) => drains.finish(isolation),
            // Only a stop that actually landed unwedges the merger early: it can
            // then be blocked on a stalled subscriber while the merge channel is
            // still open, and the stop is what says nobody is waiting for the
            // rest of the stream.
            Sink::Streamed(drains) => drains.finish(isolation, watched.stop.is_some()),
        };
        let status = watched.status?;
        Ok((
            Output {
                stdout,
                stderr,
                status,
            },
            watched.stop,
        ))
    }
}

/// The two bounded pipe drains of a buffered run.
pub(super) struct BufferedDrains {
    stdout: Option<Drain<Vec<u8>>>,
    stderr: Option<Drain<Vec<u8>>>,
    out_stop: mpsc::Sender<()>,
    err_stop: mpsc::Sender<()>,
}

impl BufferedDrains {
    pub(super) fn new(stdout: Option<ChildStdout>, stderr: Option<ChildStderr>) -> Self {
        let (out_stop, out_stop_rx) = mpsc::channel::<()>();
        let (err_stop, err_stop_rx) = mpsc::channel::<()>();
        Self {
            stdout: stdout.map(|s| spawn_capped_drain(s, out_stop_rx)),
            stderr: stderr.map(|s| spawn_capped_drain(s, err_stop_rx)),
            out_stop,
            err_stop,
        }
    }

    /// Stop both drains and collect what they captured. A pipe that was not
    /// piped (`None`) yields an empty buffer, matching `wait_with_output`.
    ///
    /// `isolation` is the Windows teardown handle — a wedged drain is unblocked by
    /// terminating the Job Object there; on Unix a wedged drain cannot be forced
    /// to EOF at all, so the grace alone bounds it.
    #[cfg_attr(unix, expect(unused_variables))]
    fn finish(self, isolation: &Isolation) -> (Vec<u8>, Vec<u8>) {
        // The direct child is reaped. Stop the drainers: anything still holding
        // a pipe write end is a surviving grandchild or backgrounded process,
        // and waiting for its output could exceed the budget we were enforcing.
        // (On Windows these sends are no-ops — the drains ignore the stop
        // channel; the Job Object bounds them, see `collect_capped_drain`.)
        let _ = self.out_stop.send(());
        let _ = self.err_stop.send(());
        #[cfg(unix)]
        {
            (
                collect_capped_drain(self.stdout, DRAIN_COMPLETION_GRACE).unwrap_or_default(),
                collect_capped_drain(self.stderr, DRAIN_COMPLETION_GRACE).unwrap_or_default(),
            )
        }
        #[cfg(windows)]
        {
            let job = isolation.job();
            (
                collect_capped_drain(self.stdout, job).unwrap_or_default(),
                collect_capped_drain(self.stderr, job).unwrap_or_default(),
            )
        }
    }
}

/// The line drains and the interleaving merger of a streamed run.
pub(super) struct StreamedDrains {
    stdout: Drain<()>,
    stderr: Drain<()>,
    out_stop: mpsc::Sender<()>,
    err_stop: mpsc::Sender<()>,
    /// Unwedges the merger when a stop lands (see [`StreamByteCap::forward`]).
    abort: Sender<()>,
    merger: std::thread::JoinHandle<()>,
    merger_body: mpsc::Receiver<Vec<u8>>,
}

impl StreamedDrains {
    /// Start both line drains and the merger. The caller must have piped both
    /// stdout and stderr.
    pub(super) fn new(
        stdout: ChildStdout,
        stderr: ChildStderr,
        output_tx: Sender<Vec<u8>>,
        framing: RecordFraming,
    ) -> Self {
        let (out_stop, out_stop_rx) = mpsc::channel::<()>();
        let (err_stop, err_stop_rx) = mpsc::channel::<()>();

        // ── Merge channel ────────────────────────────────────────────────
        //
        // Both drain threads forward complete lines here in arrival order; a
        // single consumer (the merger thread below) forwards them to the client
        // and accumulates the body. Merging through a channel — rather than
        // having the two drains write to a shared buffer — keeps the interleave
        // deterministic (FIFO channel order) without sharing mutable state
        // between threads. Bounded so a stalled client backpressures the child
        // (the merger blocks on `output_tx`, the channel fills, the drains
        // block, the child blocks on its pipe) instead of buffering unboundedly.
        let (merge_tx, merge_rx) =
            crossbeam_channel::bounded::<Vec<u8>>(STREAMING_CHANNEL_CAPACITY);
        let stdout_drain = spawn_line_drain(stdout, out_stop_rx, merge_tx.clone());
        let stderr_drain = spawn_line_drain(stderr, err_stop_rx, merge_tx.clone());
        // The main thread drops its sender so the merge channel disconnects the
        // moment BOTH drain threads finish — that disconnect is what terminates
        // the merger below. Without this drop, the merger would wait forever.
        drop(merge_tx);

        // Abort signal: sent when a stop actually lands. The merger selects on
        // it while blocked on a full output channel, so a stalled subscriber can
        // never wedge the tool past a cancel or a deadline — the abort drops the
        // merge receiver, the drains' sends fail, and every thread joins
        // promptly.
        let (abort, abort_rx) = crossbeam_channel::bounded::<()>(1);

        // The merger consumes merged lines in arrival order, forwards each
        // through the shared byte cap (the live view), and accumulates the same
        // capped bytes into the body returned to the caller. One budget for both
        // streams keeps the streamed total and the recorded body capped at
        // MAX_TOOL_OUTPUT_BYTES with a single `...[truncated]` marker — the same
        // "first N bytes + one marker" contract the client's live accumulation
        // uses, so the recorded result reads exactly like the stream.
        //
        // The budget is reduced by `framing` (the record framing the caller adds
        // — header, footer, marker) so the caller's final cap is a no-op: the
        // recorded body then contains exactly the streamed bytes, truncation
        // marker included, and the exit-code footer always survives.
        //
        // The merger delivers its accumulated body over a completion channel so
        // the caller can wait for it with a bounded receive (channel-based, no
        // polling) — see `collect_merger_body`.
        let (merger_body_tx, merger_body) = mpsc::channel::<Vec<u8>>();
        let stream_budget = MAX_TOOL_OUTPUT_BYTES.saturating_sub(framing.bytes());
        let merger = std::thread::spawn(move || {
            let mut stream_cap = StreamByteCap::new(stream_budget, output_tx, abort_rx);
            let mut full: Vec<u8> = Vec::new();
            while let Ok(line) = merge_rx.recv() {
                // Escape Cf chars (the spoofing class) BEFORE the bytes enter the
                // stream budget, so the budget accounts for the escaped form the
                // client and the record both see. Sanitizing here — instead of
                // only at format time — makes the recorded body byte-identical to
                // the live view even for Cf-heavy output, which would otherwise
                // expand past the cap at format time and get re-cut (dropping
                // streamed tail bytes and appending a second marker).
                // `from_utf8_lossy_owned` is lossless here: the drains only emit
                // char-aligned chunks (see `flush_partial_line`), so no real char
                // is ever split across chunks. Taking the line by value lets the
                // fast path reuse its buffer instead of copying it.
                let lossy = String::from_utf8_lossy_owned(line);
                let escaped = sanitize_transcript(&lossy);
                if !stream_cap.push(escaped.as_bytes(), &mut full) {
                    // Abort (a stop landed) or client gone: stop accumulating.
                    // The record is discarded on the stop path anyway.
                    break;
                }
            }
            let _ = merger_body_tx.send(full);
        });

        Self {
            stdout: stdout_drain,
            stderr: stderr_drain,
            out_stop,
            err_stop,
            abort,
            merger,
            merger_body,
        }
    }

    /// Stop both drains and the merger, then return the interleaved body as
    /// stdout (stderr is always empty for a streamed run: it is folded into the
    /// body).
    ///
    /// `isolation` is the Windows teardown handle (see
    /// [`BufferedDrains::finish`]); on Unix the stop signal bounds each drain.
    #[cfg_attr(unix, expect(unused_variables))]
    fn finish(self, isolation: &Isolation, stopped: bool) -> (Vec<u8>, Vec<u8>) {
        if stopped {
            let _ = self.abort.send(());
        }
        // The direct child is reaped; stop the drainers (see `BufferedDrains`).
        let _ = self.out_stop.send(());
        let _ = self.err_stop.send(());
        // Collect the drain threads first so the merge channel disconnects, then
        // the merger — its `recv` loop ends on that disconnect and delivers the
        // fully accumulated interleaved body.
        //
        // Unix: the stop signal ends each drain at its next poll slice.
        // Windows: a drain still silent at the deadline is wedged on a pipe a
        // surviving grandchild holds open, so the Job Object is terminated
        // (killing the survivor and closing its write-end → EOF) before waiting
        // for delivery.
        #[cfg(unix)]
        collect_line_drains(self.stdout, self.stderr, DRAIN_COMPLETION_GRACE);
        #[cfg(windows)]
        collect_line_drains(self.stdout, self.stderr, isolation.job());
        let body = collect_merger_body(self.merger, &self.merger_body);
        (body, Vec::new())
    }
}

/// Collect a capped drain's buffer (Windows): bounded, channel-based wait. A
/// drain still silent at [`DRAIN_COMPLETION_GRACE`] is wedged on a pipe a
/// surviving grandchild holds open — the Job Object is terminated to force EOF
/// (killing the survivor: on Windows that is the only way to close the write-end
/// a blocking read is waiting on; the direct child is always already reaped at
/// this point, so only descendants are affected), then the drain is given
/// [`DRAIN_DETACH_GRACE`] to deliver. If it still does not (termination failed),
/// the handle is dropped to detach the thread rather than hang the tool. `None`
/// (never piped) returns `None`.
#[cfg(windows)]
fn collect_capped_drain(thread: Option<Drain<Vec<u8>>>, job: &ChildJob) -> Option<Vec<u8>> {
    let (handle, rx) = thread?;
    let buf = match rx.recv_timeout(DRAIN_COMPLETION_GRACE) {
        Ok(buf) => buf,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("tool drain wedged past the child's exit; terminating job to force EOF");
            job.terminate();
            match rx.recv_timeout(DRAIN_DETACH_GRACE) {
                Ok(buf) => buf,
                Err(_) => {
                    warn!("tool drain still blocked after job termination; detaching it");
                    drop(handle); // detach: the thread stays blocked in its read
                    return None;
                }
            }
        }
        // Disconnected: the drain panicked before delivering.
        Err(_) => Vec::new(),
    };
    // The message arrived, so the drain has finished: reap the thread.
    let _ = handle.join();
    Some(buf)
}

/// Collect a capped drain's buffer (Unix): the stop signal ends the drain at its
/// next poll slice, so the completion message arrives promptly; the bounded
/// `recv_timeout` waits for it and the handle is reaped. A drain still silent at
/// `grace` is wedged on a pipe a surviving grandchild keeps producing — the stop
/// signal is only checked when `poll` returns with no data, so a producer never
/// lets the drain see it. There is no way to force EOF on Unix short of killing
/// the survivor (which we have no handle to), so the handle is dropped to detach
/// the thread — it exits on its own once the survivor does — rather than hang the
/// tool.
#[cfg(unix)]
fn collect_capped_drain(thread: Option<Drain<Vec<u8>>>, grace: Duration) -> Option<Vec<u8>> {
    let (handle, rx) = thread?;
    let buf = match rx.recv_timeout(grace) {
        Ok(buf) => buf,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("tool drain did not deliver within {grace:?}; detaching it");
            drop(handle); // detach: the thread keeps draining until the survivor exits
            return None;
        }
        // Disconnected: the drain panicked before delivering.
        Err(_) => Vec::new(),
    };
    let _ = handle.join();
    Some(buf)
}

/// Wait for both streaming line drains (Windows): bounded, channel-based wait; a
/// drain still silent at the deadline is wedged on a survivor's pipe — the Job
/// Object is terminated to force EOF, then a grace period is given before the
/// handle is dropped to detach it (see [`collect_capped_drain`]).
#[cfg(windows)]
fn collect_line_drains(stdout: Drain<()>, stderr: Drain<()>, job: &ChildJob) {
    for (handle, rx, name) in [
        (stdout.0, stdout.1, "stdout"),
        (stderr.0, stderr.1, "stderr"),
    ] {
        match rx.recv_timeout(DRAIN_COMPLETION_GRACE) {
            Ok(()) => {
                let _ = handle.join();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                warn!(
                    "tool {name} line drain wedged past the child's exit; terminating job to force EOF"
                );
                job.terminate();
                match rx.recv_timeout(DRAIN_DETACH_GRACE) {
                    Ok(()) => {
                        let _ = handle.join();
                    }
                    Err(_) => {
                        warn!(
                            "tool {name} line drain still blocked after job termination; detaching it"
                        );
                        drop(handle);
                    }
                }
            }
            // Disconnected: the drain panicked before delivering.
            Err(_) => {
                let _ = handle.join();
            }
        }
    }
}

/// Wait for both streaming line drains (Unix): the stop signal ends each drain at
/// its next poll slice, so the completion messages arrive promptly; the bounded
/// `recv_timeout` waits for them and the handles are reaped. A drain still silent
/// at `grace` is wedged (see [`collect_capped_drain`]): its handle is dropped to
/// detach it rather than hang the tool.
#[cfg(unix)]
fn collect_line_drains(stdout: Drain<()>, stderr: Drain<()>, grace: Duration) {
    for (handle, rx, name) in [
        (stdout.0, stdout.1, "stdout"),
        (stderr.0, stderr.1, "stderr"),
    ] {
        match rx.recv_timeout(grace) {
            Ok(()) => {
                let _ = handle.join();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                warn!("tool {name} line drain did not deliver within {grace:?}; detaching it");
                drop(handle);
            }
            // Disconnected: the drain panicked before delivering.
            Err(_) => {
                let _ = handle.join();
            }
        }
    }
}

/// Collect the stream merger's accumulated body: a bounded, channel-based wait.
/// The merger delivers its body right before exiting, once both drains have
/// disconnected the merge channel; `recv_timeout` is the wait (no polling). The
/// grace covers a merger wedged on a stalled subscriber (a plain join could hang
/// the daemon thread forever in that case) — past it the handle is dropped to
/// detach rather than hang.
fn collect_merger_body(
    handle: std::thread::JoinHandle<()>,
    rx: &mpsc::Receiver<Vec<u8>>,
) -> Vec<u8> {
    match rx.recv_timeout(DRAIN_DETACH_GRACE) {
        Ok(body) => {
            let _ = handle.join();
            body
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("stream merger did not finish within {DRAIN_DETACH_GRACE:?}; detaching it");
            drop(handle);
            Vec::new()
        }
        // Disconnected: the merger panicked before delivering.
        Err(_) => {
            let _ = handle.join();
            Vec::new()
        }
    }
}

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
/// (sent by [`Sink::finish`] once the child is reaped) cut the wait short.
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
enum DrainAccumulate {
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
fn drain_fd<R: Read + AsFd>(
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
fn drain_reader<R: Read + Send>(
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

/// Spawn a background thread that drains a capped stdout/stderr pipe into a Vec,
/// delivering the buffer over a completion channel. The `JoinHandle` is only
/// reaped once the buffer has been delivered; on the give-up path it is dropped
/// instead, detaching the (wedged) thread.
///
/// Unix: non-blocking poll slices, bounded by `stop_rx`.
/// Windows: blocking reads, bounded by the Job Object (see [`drain_reader`]).
#[cfg(unix)]
fn spawn_capped_drain<R: Read + AsFd + Send + 'static>(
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
fn spawn_capped_drain<R: Read + Send + 'static>(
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

/// Forward a bounded total of bytes through a streaming channel, appending the
/// shared `...[truncated]` byte-cap marker exactly once when the cap is hit and
/// dropping everything after. The bounded streaming *channel* only bounds
/// in-flight chunks (backpressure); this caps the *total*, so a long-running
/// command cannot push an unbounded live view to the client. The final recorded
/// result is separately capped by the caller's formatting, but the streamed view
/// must not diverge from it — the stream budget reserves the record framing (see
/// [`RecordFraming`]) so that final cap is a no-op. The cap accounting itself is
/// the shared [`ByteBudget`] (the same engine `drain_fd` and the VM's guest-WRITE
/// path use), so all streaming paths agree on the "first N bytes + one marker"
/// contract.
struct StreamByteCap {
    budget: ByteBudget,
    tx: Sender<Vec<u8>>,
    /// Signalled when a stop lands — interrupts a send that is blocked on a full
    /// channel so the tool cannot be wedged past its cancel or deadline by a
    /// stalled subscriber.
    abort_rx: Receiver<()>,
}

impl StreamByteCap {
    fn new(limit: usize, tx: Sender<Vec<u8>>, abort_rx: Receiver<()>) -> Self {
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
    fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> bool {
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
    fn forward(&self, bytes: &[u8]) -> bool {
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
/// handle) to EOF — or until `stop_rx` is signalled — splitting the bytes into
/// complete lines (CRLF folded) and forwarding each to `merge_tx` in arrival
/// order. Any final unterminated remainder is flushed at EOF, matching
/// `BufRead::lines()` semantics. Shared by both drains in [`StreamedDrains`] so
/// the stdout/stderr handling cannot drift.
///
/// `reader` is fully drained (never blocking the child on a full pipe), but the
/// per-stream accumulation is [`DrainAccumulate::None`]: the merger thread
/// accumulates the body, so the drain's own buffer is kept empty while `on_data`
/// still observes every chunk.
///
/// Unix: bounded by a stop signal (poll slices).
/// Windows: bounded by the Job Object (`stop_rx` is unused there).
#[cfg(unix)]
fn spawn_line_drain<R>(
    reader: R,
    stop_rx: mpsc::Receiver<()>,
    merge_tx: Sender<Vec<u8>>,
) -> Drain<()>
where
    R: Read + AsFd + Send + 'static,
{
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        drain_fd(
            reader,
            &stop_rx,
            DRAIN_POLL_INTERVAL,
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
/// the blocking [`drain_reader`] and ignores `stop_rx`: the Job Object bounds the
/// drain (terminating it closes the write-ends), so no stop signal is needed.
#[cfg(windows)]
fn spawn_line_drain<R>(
    reader: R,
    _stop_rx: mpsc::Receiver<()>,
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
        let (_out_stop_tx, out_stop_rx) = mpsc::channel::<()>();
        let (_err_stop_tx, err_stop_rx) = mpsc::channel::<()>();
        let t1 = spawn_line_drain(out_r, out_stop_rx, merge_tx.clone());
        let t2 = spawn_line_drain(err_r, err_stop_rx, merge_tx.clone());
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

    #[test]
    #[cfg(unix)]
    fn collect_capped_drain_detaches_when_drain_never_delivers() {
        // A drain that never delivers (a surviving grandchild keeping the pipe
        // producing past the completion grace) must not hang the caller: the wait
        // is bounded, and past it the handle is dropped (the thread detaches and
        // exits on its own once the survivor does). Deterministic — a zero grace
        // fires the timeout immediately, no time passes.
        let (done_tx, done_rx) = mpsc::channel::<Vec<u8>>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            // Hold the sender alive forever to simulate a wedged drain; the
            // completion message is never sent. Block on the release channel so
            // the test can let the (detached) thread exit cleanly.
            let _done_tx = done_tx;
            let _ = release_rx.recv();
        });
        let got = collect_capped_drain(Some((handle, done_rx)), Duration::ZERO);
        assert!(
            got.is_none(),
            "a never-delivering drain must detach, not hang"
        );
        // Release the wedged drain so the detached thread exits promptly.
        release_tx.send(()).expect("release wedged drain");
    }

    #[test]
    #[cfg(unix)]
    fn collect_line_drains_detaches_when_drain_never_delivers() {
        // Same wedged-drain contract as the buffered path: line drains that never
        // deliver must be detached, not awaited forever.
        let (done_tx1, done_rx1) = mpsc::channel::<()>();
        let (rel1_tx, rel1_rx) = mpsc::channel::<()>();
        let h1 = std::thread::spawn(move || {
            let _done_tx1 = done_tx1;
            let _ = rel1_rx.recv();
        });
        let (done_tx2, done_rx2) = mpsc::channel::<()>();
        let (rel2_tx, rel2_rx) = mpsc::channel::<()>();
        let h2 = std::thread::spawn(move || {
            let _done_tx2 = done_tx2;
            let _ = rel2_rx.recv();
        });
        collect_line_drains((h1, done_rx1), (h2, done_rx2), Duration::ZERO);
        rel1_tx.send(()).expect("release stdout drain");
        rel2_tx.send(()).expect("release stderr drain");
    }
}
