//! The output side of a tool child: the drain sets, their bounded collection,
//! and the two waves that keep neither side blocked on the other.
//!
//! A child must never block on a full pipe, and the tool must never block on a
//! child that is already gone. Those two constraints set the shape of everything
//! here, as two waves.
//!
//! **Wave one** runs before the wait begins: every drain (and, for a streamed
//! run, the merger) is already on its own thread by the time the child can write,
//! so a full pipe never blocks it — see [`Sink`]. **Wave two** runs once the
//! direct child is reaped: every handoff back to the caller is a completion
//! message on a channel — the message-passing analogue of a join, so the caller
//! waits with a bounded `recv_timeout` instead of polling `is_finished`. Past that
//! bound the handle is dropped to detach the thread rather than hang the tool.
//!
//! Reading a pipe and shaping what it produced are separate jobs with separate
//! arguments, so each lives beside this module rather than in it: [`pipe`] owns
//! the transport (a child's pipe read to EOF without ever blocking the child) and
//! [`merge`] owns the shaping (line splitting, the shared byte budget, the
//! merger). What stays here is the layer that uses both — the two drain sets and
//! the bounded collection that stops them.

mod merge;
mod pipe;

use self::merge::{StreamByteCap, spawn_line_drain};
use self::pipe::{DrainStop, spawn_capped_drain};
#[cfg(windows)]
use super::platform::ChildJob;
use super::platform::Isolation;
use super::{RecordFraming, Stop, Watched};
use crate::tools::{
    MAX_TOOL_OUTPUT_BYTES, STREAMING_CHANNEL_CAPACITY, ToolExecError, sanitize_transcript,
};
use crossbeam_channel::Sender;
use std::process::{ChildStderr, ChildStdout, Output};
#[cfg(windows)]
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracing::warn;

/// How long a drain is given to deliver its completion message after the direct
/// child is reaped before the caller gives up on it. A healthy drain delivers in
/// microseconds-to-milliseconds (EOF follows the child's exit); the bound exists
/// only for the wedged case — a surviving grandchild that inherited a pipe
/// write-end. Deliberately generous (1s) so a drain that is merely slow to be
/// scheduled — or still consuming a large buffered output — is never mistaken for
/// wedged.
///
/// What happens past the bound is platform-specific (see [`Unwedge`]): on Unix
/// the handle is dropped to detach the thread; on Windows the Job Object is
/// terminated to force EOF (killing the survivor — the only way to close the
/// write-end a blocking read waits on), then [`DRAIN_DETACH_GRACE`] is given for
/// delivery.
///
/// A streamed run's two line drains share one grace rather than taking a copy
/// each, because they have been draining concurrently since the run started (see
/// [`collect_line_drains`]).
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

/// How a drain that has not delivered within [`DRAIN_COMPLETION_GRACE`] is
/// unblocked. This is the only thing the two platforms disagree about.
enum Unwedge {
    /// Nothing can force EOF on a pipe a survivor still writes to and the daemon
    /// holds no handle to that survivor, so the thread is detached.
    ///
    /// Nothing constructs this on Windows — a Windows run always has the Job Object
    /// to terminate — but the variant stays unconditional so the enum remains one
    /// description of both platforms' choices.
    #[cfg_attr(
        windows,
        expect(dead_code, reason = "a Windows run always unwedges through the job")
    )]
    Detach,
    /// The Job Object is terminated, which closes every descendant's write end.
    ///
    /// The job is held as a shared handle rather than a borrow so the enum needs no
    /// lifetime: `ChildJob` exists only on Windows, and a lifetime parameter that
    /// one platform's variant alone used would not compile on the other.
    #[cfg(windows)]
    Job(Arc<ChildJob>),
}

impl Unwedge {
    /// The unwedge this platform can offer the run.
    fn for_run(
        // A Unix run holds no handle to a survivor: nothing can close the pipe
        // write-end it keeps open, so `isolation` goes unused there.
        #[cfg_attr(
            unix,
            expect(unused_variables, reason = "a Unix run holds no handle to a survivor")
        )]
        isolation: &Isolation,
    ) -> Self {
        #[cfg(unix)]
        {
            Self::Detach
        }
        #[cfg(windows)]
        {
            Self::Job(isolation.job())
        }
    }
}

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
    out_stop: DrainStop,
    err_stop: DrainStop,
}

impl BufferedDrains {
    pub(super) fn new(stdout: Option<ChildStdout>, stderr: Option<ChildStderr>) -> Self {
        let (out_stop, out_stop_guard) = DrainStop::pair();
        let (err_stop, err_stop_guard) = DrainStop::pair();
        Self {
            stdout: stdout.map(|s| spawn_capped_drain(s, out_stop_guard)),
            stderr: stderr.map(|s| spawn_capped_drain(s, err_stop_guard)),
            out_stop,
            err_stop,
        }
    }

    /// Stop both drains and collect what they captured. A pipe that was not
    /// piped (`None`) yields an empty buffer, matching `wait_with_output`.
    ///
    /// `isolation` decides only how a wedged drain is unblocked (see [`Unwedge`]).
    fn finish(self, isolation: &Isolation) -> (Vec<u8>, Vec<u8>) {
        // The direct child is reaped. Stop the drainers: anything still holding
        // a pipe write end is a surviving grandchild or backgrounded process,
        // and waiting for its output could exceed the budget we were enforcing.
        // On Unix the stop wakes each drain's `poll(2)` at once; on Windows it is
        // a send nothing consults — the Job Object bounds those drains instead
        // (see [`collect_drain`]).
        self.out_stop.stop();
        self.err_stop.stop();
        let unwedge = Unwedge::for_run(isolation);
        (
            collect_drain(self.stdout, &unwedge, DRAIN_COMPLETION_GRACE, "stdout")
                .unwrap_or_default(),
            collect_drain(self.stderr, &unwedge, DRAIN_COMPLETION_GRACE, "stderr")
                .unwrap_or_default(),
        )
    }
}

/// The line drains and the interleaving merger of a streamed run.
pub(super) struct StreamedDrains {
    stdout: Drain<()>,
    stderr: Drain<()>,
    out_stop: DrainStop,
    err_stop: DrainStop,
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
        let (out_stop, out_stop_guard) = DrainStop::pair();
        let (err_stop, err_stop_guard) = DrainStop::pair();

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
        let stdout_drain = spawn_line_drain(stdout, out_stop_guard, merge_tx.clone());
        let stderr_drain = spawn_line_drain(stderr, err_stop_guard, merge_tx.clone());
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
    /// `isolation` decides only how a wedged drain is unblocked (see [`Unwedge`]).
    fn finish(self, isolation: &Isolation, stopped: bool) -> (Vec<u8>, Vec<u8>) {
        if stopped {
            let _ = self.abort.send(());
        }
        // The direct child is reaped; stop the drainers (see `BufferedDrains`).
        self.out_stop.stop();
        self.err_stop.stop();
        // Collect the drain threads first so the merge channel disconnects, then
        // the merger — its `recv` loop ends on that disconnect and delivers the
        // fully accumulated interleaved body.
        //
        // A drain still silent at the deadline is wedged on a pipe a surviving
        // grandchild holds open: it is detached on Unix, and on Windows the Job
        // Object is terminated (killing the survivor and closing its write-end →
        // EOF) before waiting for delivery.
        let unwedge = Unwedge::for_run(isolation);
        collect_line_drains(self.stdout, self.stderr, &unwedge, DRAIN_COMPLETION_GRACE);
        let body = collect_merger_body(self.merger, &self.merger_body);
        (body, Vec::new())
    }
}

/// Collect one drain's result: a bounded, channel-based wait, with whatever this
/// platform can do to unblock a drain that has not delivered (see [`Unwedge`]).
///
/// `None` covers both a pipe that was never piped (a buffered run with no such
/// stream) and a drain that had to be detached — either way the caller
/// substitutes an empty buffer. A drain whose thread panicked before delivering
/// disconnects its channel and yields `T::default()`.
///
/// `grace` is the caller's bound — [`DRAIN_COMPLETION_GRACE`] in production, as
/// one deadline shared by a streamed run's two drains (see
/// [`collect_line_drains`]), and zero in the detach tests, which must not wait on
/// a clock; `name` appears in the warnings so a wedged stream is identifiable.
fn collect_drain<T: Default>(
    drain: Option<Drain<T>>,
    unwedge: &Unwedge,
    grace: Duration,
    name: &str,
) -> Option<T> {
    let (handle, rx) = drain?;
    match rx.recv_timeout(grace) {
        Ok(value) => {
            // The message arrived, so the drain has finished: reap the thread.
            let _ = handle.join();
            Some(value)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => match unwedge {
            Unwedge::Detach => {
                warn!("tool {name} drain did not deliver within {grace:?}; detaching it");
                // Detach: the thread keeps draining until the survivor exits, and
                // cannot be waited on without hanging the tool.
                drop(handle);
                None
            }
            #[cfg(windows)]
            Unwedge::Job(job) => {
                // The direct child is always already reaped here, so terminating
                // the job reaches only the descendants holding the write end.
                warn!(
                    "tool {name} drain wedged past the child's exit; terminating job to force EOF"
                );
                job.terminate();
                match rx.recv_timeout(DRAIN_DETACH_GRACE) {
                    Ok(value) => {
                        let _ = handle.join();
                        Some(value)
                    }
                    Err(_) => {
                        warn!(
                            "tool {name} drain still blocked after job termination; detaching it"
                        );
                        drop(handle); // detach: the thread stays blocked in its read
                        None
                    }
                }
            }
        },
        // Disconnected: the drain panicked before delivering.
        Err(_) => {
            let _ = handle.join();
            Some(T::default())
        }
    }
}

/// Wait for both streaming line drains: two calls to [`collect_drain`], so both
/// are waited on in turn and the merge channel disconnects once both have
/// finished. Neither carries a value — a line drain's body belongs to the merger
/// — so the collected `()` is dropped.
///
/// `grace` bounds the **pair**, not each drain: both have been draining
/// concurrently since the run started, so the deadline is fixed once and each
/// drain is armed with what is left of it. A drain given its own full copy would
/// double the bound a wedged stream costs before the merger's own grace even
/// starts.
fn collect_line_drains(stdout: Drain<()>, stderr: Drain<()>, unwedge: &Unwedge, grace: Duration) {
    let deadline = Instant::now() + grace;
    for (drain, name) in [(stdout, "stdout"), (stderr, "stderr")] {
        // What is left of the pair's budget. A deadline the first drain already
        // spent yields zero, so the second can never push the pair past its bound.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let _ = collect_drain(Some(drain), unwedge, remaining, name);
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

#[cfg(test)]
mod tests {
    use super::*;

    // ── the drain handoff ────────────────────────────────────────────────

    #[test]
    #[cfg(unix)]
    fn collect_drain_detaches_when_drain_never_delivers() {
        // A drain that never delivers (a surviving grandchild keeping the pipe
        // producing past the completion grace) must not hang the caller: the wait
        // is bounded, and past it the handle is dropped on Unix (the thread detaches
        // and exits on its own once the survivor does). Deterministic — a zero grace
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
        let got = collect_drain(
            Some((handle, done_rx)),
            &Unwedge::Detach,
            Duration::ZERO,
            "stdout",
        );
        assert!(
            got.is_none(),
            "a never-delivering drain must detach, not hang"
        );
        // Release the wedged drain so the detached thread exits promptly.
        release_tx.send(()).expect("release wedged drain");
    }

    #[test]
    #[cfg(unix)]
    fn collect_drain_yields_the_default_when_the_drain_panicked() {
        // A drain that exits without delivering disconnects its completion channel;
        // the caller must read that as "nothing captured" rather than wait out the
        // grace. Deterministic — the disconnect is already in place when the
        // collect starts, so no time passes.
        let (done_tx, done_rx) = mpsc::channel::<Vec<u8>>();
        drop(done_tx); // the drain thread panicked before sending
        let handle = std::thread::spawn(|| {});
        let got = collect_drain(
            Some((handle, done_rx)),
            &Unwedge::Detach,
            Duration::ZERO,
            "stdout",
        );
        assert_eq!(
            got,
            Some(Vec::new()),
            "a panicked drain must read as an empty buffer"
        );
    }

    #[test]
    #[cfg(unix)]
    fn collect_line_drains_detaches_when_drain_never_delivers() {
        // Same wedged-drain contract for the streamed pair: line drains that never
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
        collect_line_drains(
            (h1, done_rx1),
            (h2, done_rx2),
            &Unwedge::Detach,
            Duration::ZERO,
        );
        rel1_tx.send(()).expect("release stdout drain");
        rel2_tx.send(()).expect("release stderr drain");
    }
}
