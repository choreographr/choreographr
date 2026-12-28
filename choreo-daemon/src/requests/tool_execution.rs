//! Tool-dispatch and execution machinery for one agent-loop turn: channel
//! wiring, the per-call budget resolution, the wait loops (which also fire each
//! call's cancel signal so the tool can stop the child it spawned), and the
//! streaming forwarder — shared by the serial (`execute_tool_with_timeout`) and
//! concurrent (`spawn_single_tool`) paths.
//!
//! Writing a call's outcome into the session and the database is not dispatch,
//! so it lives in the sibling `requests::turn_record` module (the per-tool
//! completion record, the attachment writes that must land before a client can
//! fetch an image, the turn checkpoint, and the final turn write). The
//! system-prompt / tool-result side-effect helpers (`build_system_content`,
//! `apply_tool_result_side_effects`, `persist_loaded_skill`, …) live in
//! `requests::system_content`. All three are re-exported from `requests.rs` via
//! `pub(crate) use <mod>::*;` so every `crate::requests::X` reference keeps
//! resolving, and `run_agent_loop` stays in `requests.rs`.
//!
//! # Thread topology
//!
//! Each concurrent tool runs on three threads: an **execution thread** that
//! runs the tool via `ToolDyn::execute_streaming_json`, a **forwarding thread**
//! that relays streaming chunks to subscribers, and a **wait-loop thread** that
//! enforces the per-tool timeout and drains the image channel. Dispatching N
//! tools therefore adds up to 3N threads beyond the agent loop's own thread;
//! the kernel scheduler handles that for typical N (< 10) with no trouble.

use crate::sessions::{RequestContext, SessionCommand, SessionState};
use crate::tools::cancel::CancelHandle;
use crate::tools::context::ToolContext;
use crate::tools::{
    DEFAULT_TOOL_BUDGET, PreparedImage, STREAMING_CHANNEL_CAPACITY, ToolBudget, ToolError,
    ToolOutput, ToolOutputFormat, ToolRegistry,
};
use choreo_ai_protocols::ChatToolCall;
use choreo_keystore::ServiceCredential;
use choreo_proto::{DaemonMessageType, SessionEvent};

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

/// Extra time added on top of a tool call's budget to form the outer wait's
/// deadline: the call's own deadline stops its children at exactly the budget,
/// and the grace covers the **ordinary** teardown of the step that was running —
/// the kill, the pipe drains, and serializing the result. It is a per-CALL
/// allowance of teardown time, not one per child: a call that runs several
/// children in sequence kills at most the one that was running when the deadline
/// expired.
///
/// It is deliberately **not** the worst case. A surviving grandchild still
/// holding a pipe write-end, or a stalled subscriber blocking the stream merger,
/// can send a teardown past this deadline and into the drain detach graces. Those
/// graces bound the *tool thread*, which still has to finish its own teardown and
/// release what it holds; they are not budget the transcript waits for, because
/// the outer wait synthesizes its own stop message when this deadline expires and
/// discards whatever the tool produces afterwards. Letting the transcript wait out
/// the graces would only delay the user.
pub(crate) const TOOL_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// Spawn a forwarding thread that relays streaming output chunks to session
/// subscribers in real time.  Exits when the output channel is disconnected
/// (tool finished) or a kill signal is received (caller stopped waiting).
///
/// Fully event-driven: `select_biased!` blocks until either an output chunk
/// or a kill signal arrives, so a kill is observed the instant it is sent
/// instead of at the next poll boundary.  The output arm is listed first and,
/// when a kill is observed between chunks, the output already queued at that
/// instant is drained — bounded by the queue length sampled at kill time —
/// before the thread stops (output priority, matching the old `recv_timeout`
/// semantics; the biased select only makes the output arm *more likely* to
/// win a simultaneous race, and a chunk is either forwarded or dropped
/// whole, never partially recorded).  A continuously-streaming tool keeps the
/// output arm always-ready, which would starve the kill arm's preference, so
/// after every forwarded chunk the thread also re-checks the kill channel
/// non-blocking: on a busy stream the kill is honored after one bounded final
/// drain instead of streaming on forever.
///
/// Returns the spawned `JoinHandle` so tests can deterministically observe
/// thread exit (no polling); production callers discard it.
pub(crate) fn spawn_forwarding_thread(
    cmd_tx: crossbeam_channel::Sender<SessionCommand>,
    session_id: u64,
    stream_id: u64,
    call_id: String,
    output_rx: crossbeam_channel::Receiver<Vec<u8>>,
    kill_rx: crossbeam_channel::Receiver<()>,
) -> std::thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            crossbeam_channel::select_biased! {
                recv(output_rx) -> msg => match msg {
                    Ok(data) => {
                        if cmd_tx
                            .send(SessionCommand::Broadcast(DaemonMessageType::Session {
                                session_id: Some(session_id),
                                event: SessionEvent::ToolResultChunk {
                                    stream_id,
                                    call_id: call_id.clone(),
                                    data,
                                },
                            }))
                            .is_err()
                        {
                            // Subscribers are gone — nothing left to stream to.
                            break;
                        }
                        // A continuously-streaming tool keeps the output arm
                        // always ready, so the biased kill arm below would
                        // never fire until the stream pauses.  Re-check the
                        // kill channel between chunks (non-blocking): a kill
                        // message OR a dropped kill sender means "stop".
                        // Before stopping, drain the output already queued at
                        // this instant — the budget is the queue length
                        // sampled here, so even a tool that keeps producing
                        // cannot extend the drain forever: at most
                        // `drain_budget` chunks are forwarded (the transcript
                        // keeps that produced output) and then the thread
                        // exits.  A chunk the tool produces *during* the
                        // drain may slip in and be forwarded within the
                        // budget — acceptable, since the total is still
                        // capped — and everything produced after the drain is
                        // dropped.
                        if matches!(
                            kill_rx.try_recv(),
                            Ok(()) | Err(crossbeam_channel::TryRecvError::Disconnected)
                        ) {
                            let drain_budget = output_rx.len();
                            for _ in 0..drain_budget {
                                let Ok(data) = output_rx.try_recv() else {
                                    break;
                                };
                                if cmd_tx
                                    .send(SessionCommand::Broadcast(
                                        DaemonMessageType::Session {
                                            session_id: Some(session_id),
                                            event: SessionEvent::ToolResultChunk {
                                                stream_id,
                                                call_id: call_id.clone(),
                                                data,
                                            },
                                        },
                                    ))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            break;
                        }
                    }
                    // Output sender dropped → the tool finished; stop forwarding.
                    Err(_) => break,
                },
                // A kill message OR the kill sender being dropped both mean
                // "stop" — identical to the old Ok(()) | Disconnected => break.
                recv(kill_rx) -> _ => break,
            }
        }
    })
}

/// Check whether a cancellation signal has been received.
///
/// This is a one-shot check — call this when you only need to check once
/// and don't need to cache the result across loop iterations.  The channel
/// is crossbeam so callers that need to *wait* on cancellation (rather than
/// poll) can `select!` on it directly.
pub(crate) fn is_cancelled_once(rx: &crossbeam_channel::Receiver<()>) -> bool {
    rx.try_recv().is_ok()
}

/// Status label shown while a batch of concurrent tool calls executes.
///
/// Every non-session-config tool call lands in the concurrent dispatch
/// bucket, even a lone one — so the label must not claim parallelism for a
/// single call. Show the real tool name for `len == 1` and reserve
/// "(parallel)" for genuine multi-tool batches.
pub(crate) fn concurrent_tool_status_label(tools: &[ChatToolCall]) -> String {
    if tools.len() == 1 {
        // Single-element slice per the len() check above; fallback is unreachable.
        tools.first().map_or_default(|t| t.name.clone())
    } else {
        "(parallel)".into()
    }
}

/// The budget a dispatched call runs under.
///
/// The budget is per CALL, not per child: all of a call's children together run
/// under this one number, not one allowance each. `run_riscv` formats, probes,
/// then builds; `run_series` runs one sub-tool after another; each of those
/// children is armed with what the call has left of it (see
/// `ToolContext::deadline` and `remaining`).
///
/// The session's project (MCP) tools win by name at execution time and declare no
/// budget of their own, so a name they hold is answered with the generic default
/// rather than a daemon tool's — otherwise a server that happened to expose `sh`
/// would inherit the shell group's `timeout` argument and the budget behind it.
/// An unregistered name falls back to the generic default too; a call is refused
/// before dispatch when nothing can run it.
pub(crate) fn resolve_tool_budget(
    registry: &ToolRegistry,
    session_tools: &crate::mcp::ProjectToolSet,
    name: &str,
    args_json: &str,
) -> Option<Duration> {
    if session_tools.has(name) {
        return Some(DEFAULT_TOOL_BUDGET);
    }
    match registry.budget(name, args_json) {
        // Nothing can run a name no tool registered, but the wait still needs a
        // number before the refusal comes back.
        ToolBudget::Unregistered => Some(DEFAULT_TOOL_BUDGET),
        // A tool that declares no budget runs unbounded: an answer, not a
        // fallback to override.
        ToolBudget::Unbounded => None,
        ToolBudget::Budgeted(budget) => Some(budget),
    }
}

/// The outer wait's deadline for a call: its budget plus [`TOOL_TIMEOUT_GRACE`].
/// `None` for a call with no budget (a sub-session), which then runs unbounded.
///
/// The grace is the only difference between this and the call's own ceiling, so
/// the outer wait always gives the call its full budget plus the time it needs to
/// die, drain, and serialize its result.
pub(crate) fn outer_deadline(budget: Option<Duration>) -> Option<Duration> {
    budget.map(|budget| budget + TOOL_TIMEOUT_GRACE)
}

/// The timeout message a wait synthesizes when its deadline fires.
///
/// It names the call's **budget**, not the outer wait's deadline: the deadline
/// is that budget plus [`TOOL_TIMEOUT_GRACE`], and reporting the grace would
/// tell the model a 60s tool ran for 65s. `budget` is `None` only for a call
/// that runs unbounded, whose wait then has no deadline to fire; the generic
/// guard is the only number such a wait could have been armed with.
pub(crate) fn timed_out_message(name: &str, budget: Option<Duration>) -> String {
    format!(
        "tool '{name}' timed out after {}",
        choreo_shared::quantity::format_duration(budget.unwrap_or(DEFAULT_TOOL_BUDGET), None)
    )
}

/// Aggregated result of a single concurrent tool execution, including any
/// image the tool emitted through its streaming channel.
pub(crate) struct ToolHandle {
    pub(crate) tool_call: ChatToolCall,
    pub(crate) output: ToolOutput,
    pub(crate) image: Option<PreparedImage>,
    /// When the wait-loop thread started (≈ dispatch time), carried on the
    /// handle so the collector can log per-tool elapsed independent of the
    /// batch's arrival order.
    pub(crate) started_at: Instant,
}

/// Parameters for spawning a single concurrent tool call.
pub(crate) struct SpawnToolArgs {
    pub(crate) tool_call: ChatToolCall,
    /// The call's own budget — the number a synthesized timeout message names.
    /// It is **not** the deadline the wait arms: that is [`outer_deadline`] of
    /// this, one teardown grace larger, because a call whose children were
    /// killed at `budget` still needs time to drain its output and serialize a
    /// result.
    pub(crate) budget: Option<Duration>,
    /// How long the wait blocks before it stops the call — in production
    /// [`outer_deadline`] of `budget`, so one teardown grace over the tool's own
    /// ceiling. `None` waits unbounded, until the tool delivers or the collector
    /// kills the wait.
    pub(crate) timeout: Option<Duration>,
    pub(crate) stream_id: u64,
    pub(crate) session_id: u64,
    pub(crate) registry: Arc<ToolRegistry>,
    /// The session's private MCP tool set, consulted BEFORE `registry` on the
    /// execution path (a project server replaces a daemon-tier one). Empty when
    /// the session has no project servers.
    pub(crate) session_tools: Arc<crate::mcp::ProjectToolSet>,
    pub(crate) cmd_tx: crossbeam_channel::Sender<SessionCommand>,
    pub(crate) x_credentials: Option<ServiceCredential>,
    pub(crate) working_dir: Option<PathBuf>,
    pub(crate) ctx: ToolContext,
    /// Sending side of this call's cancel signal. It travels to the wait-loop
    /// thread and is fired there when that thread decides the call must stop
    /// (a collector kill or an expired deadline) — that thread is the one that
    /// knows the stop, and dropping the handle early would only disconnect the
    /// signal.
    pub(crate) cancel: CancelHandle,
    pub(crate) invocation_description: String,
    /// Dispatch-time instant, threaded through the wait-loop thread onto the
    /// handle so the collector logs per-tool elapsed from dispatch (not from
    /// whenever the wait-loop thread happened to start), and reused by the
    /// panic-synthesis fallback so both paths agree on the timestamp.
    pub(crate) started_at: Instant,
    /// Shared batch channel: the wait-loop thread delivers its final
    /// `ToolHandle` here the moment the tool completes, so the caller can
    /// collect results in completion order without joining.
    pub(crate) result_tx: crossbeam_channel::Sender<ToolHandle>,
}

/// Dispatch-order metadata for a single concurrent tool call, retained so a
/// wait-loop thread that dies before delivering its result can be
/// synthesized with the tool's real name, arguments, description, and start
/// time — matching what the old join-based path reconstructed.
pub(crate) struct CallInfo {
    pub(crate) call_id: String,
    pub(crate) tool_name: String,
    pub(crate) arguments_json: String,
    pub(crate) invocation_description: String,
    pub(crate) started_at: Instant,
    /// Collector-side sender of the per-tool kill channel.  Held for the
    /// whole batch drain and sent to on cancel, so a still-running wait-loop
    /// stops its forwarder, fires the call's cancel signal (which stops the
    /// child the tool spawned), sets the cooperative `ToolContext.cancelled`
    /// flag, and delivers a "cancelled" result instead of waiting for the
    /// tool to finish.  Dropping this sender (the batch drain ended) is
    /// itself a stop signal to any wait-loop still blocked on the channel.
    pub(crate) kill_tx: crossbeam_channel::Sender<()>,
}

/// The subset of dispatched calls whose results were never delivered.
///
/// Handles arrive in *completion* order, not dispatch order, so the missing
/// set must be computed by `call_id` — skipping the first N entries by index
/// would misattribute the fallback to the wrong tools whenever a fast tool
/// finished before a slower one that died.
pub(crate) fn missing_calls<'a>(
    call_infos: &'a [CallInfo],
    delivered: &HashSet<String>,
) -> impl Iterator<Item = &'a CallInfo> {
    call_infos
        .iter()
        .filter(move |info| !delivered.contains(&info.call_id))
}

/// Rebuild the `ToolHandle` for a call whose wait-loop thread died before
/// delivering — the same "tool thread panicked" output the old join-based
/// path produced, using the dispatch-order metadata so the synthesized result
/// carries the tool's real name, arguments, description, and start time.
/// Shared by the normal batch-end path and the post-cancel drain.
pub(crate) fn panic_tool_handle(info: &CallInfo) -> ToolHandle {
    ToolHandle {
        tool_call: ChatToolCall {
            id: info.call_id.clone(),
            name: info.tool_name.clone(),
            arguments_json: info.arguments_json.clone(),
            caller: None,
        },
        output: ToolOutput {
            content: "tool thread panicked".to_string(),
            is_error: true,
            invocation_description: info.invocation_description.clone(),
            ..Default::default()
        },
        image: None,
        started_at: info.started_at,
    }
}

/// Channels wiring one tool execution, returned by [`spawn_tool_execution`].
pub(crate) struct SpawnedToolExecution {
    /// The execution thread delivers its final result here.
    exec_rx: crossbeam_channel::Receiver<Result<ToolOutput, ToolError>>,
    /// Send to stop the forwarding thread (also stops when the sender is
    /// dropped, e.g. by the serial path's drop guard).
    kill_tx: crossbeam_channel::Sender<()>,
    /// Images the tool emits during execution (an MCP result can carry
    /// several, so this is a multi-message stream, not a one-shot reply).
    image_rx: crossbeam_channel::Receiver<PreparedImage>,
    /// Forwarding-thread handle, kept alive for this frame then detached
    /// (never joined) so the thread can finish a busy stream in the
    /// background after the caller stops waiting. Named without the
    /// underscore prefix because keeping the handle alive IS its purpose —
    /// it is intentionally never joined.
    forwarder: std::thread::JoinHandle<()>,
}

/// Everything [`spawn_tool_execution`] needs to wire one tool call: the call,
/// its output format, the registry, and the per-session context. Grouped so
/// the spawner takes one value instead of nine positional arguments (and the
/// `too_many_arguments` lint needs no suppression).
pub(crate) struct ToolExecutionSpec<'a> {
    pub(crate) tool_call: &'a ChatToolCall,
    pub(crate) format: ToolOutputFormat,
    pub(crate) registry: Arc<ToolRegistry>,
    /// The session's private MCP tool set, consulted BEFORE `registry`.
    pub(crate) session_tools: Arc<crate::mcp::ProjectToolSet>,
    pub(crate) x_credentials: Option<ServiceCredential>,
    pub(crate) working_dir: Option<PathBuf>,
    pub(crate) tool_ctx: ToolContext,
    pub(crate) cmd_tx: crossbeam_channel::Sender<SessionCommand>,
    pub(crate) session_id: u64,
    pub(crate) stream_id: u64,
}

/// Spawn the forwarding thread and the tool execution thread for one call,
/// wiring them to fresh channels.  Shared by the serial
/// (`execute_tool_with_timeout`) and concurrent (`spawn_single_tool`) paths so
/// the channel topology — bounded streaming output, forwarder kill, exec
/// result, image — exists in exactly one place.
///
/// The streaming output channel is *bounded* ([`STREAMING_CHANNEL_CAPACITY`]):
/// a tool that streams faster than the forwarder can broadcast to subscribers
/// blocks on `send` instead of buffering an unbounded number of chunks in
/// memory (backpressure, matching the SSE reader's bounded channel).  The
/// forwarder drains continuously and the session command channel it forwards
/// into is unbounded (an unbounded `send` never blocks), so this cannot
/// deadlock; when the forwarder exits it drops the receiver, failing any
/// blocked `send`.
pub(crate) fn spawn_tool_execution(spec: ToolExecutionSpec<'_>) -> SpawnedToolExecution {
    let ToolExecutionSpec {
        tool_call,
        format,
        registry,
        session_tools,
        x_credentials,
        working_dir,
        tool_ctx,
        cmd_tx,
        session_id,
        stream_id,
    } = spec;
    // The execution thread delivers its final result here.
    let (exec_tx, exec_rx) = crossbeam_channel::unbounded::<Result<ToolOutput, ToolError>>();

    // Streaming output forwarded to subscribers in real time (bounded — see
    // the function docs for the backpressure rationale).
    let (output_tx, output_rx) = crossbeam_channel::bounded::<Vec<u8>>(STREAMING_CHANNEL_CAPACITY);

    // Kill signal for the forwarding thread — sent when the caller stops
    // waiting (also fires when the sender is dropped).
    let (kill_tx, kill_rx) = crossbeam_channel::unbounded::<()>();

    // Images the tool emits during execution — multi-message (an MCP result
    // can carry several image blocks), so it lives on crossbeam.
    let (image_tx, image_rx) = crossbeam_channel::unbounded::<PreparedImage>();

    // ── Forwarding thread ──────────────────────────────────────────
    //
    // Forwards streaming output chunks to subscribers as they arrive.
    // Exits when the output channel is disconnected (tool finished) or
    // a kill signal is received (we stopped waiting).
    let forwarder = spawn_forwarding_thread(
        cmd_tx,
        session_id,
        stream_id,
        tool_call.id.clone(),
        output_rx,
        kill_rx,
    );

    // ── Execution thread ───────────────────────────────────────────
    let tc = tool_call.clone();
    thread::spawn(move || {
        // The session's project tools win by name; a call the session does not
        // hold falls through to the shared registry.
        let result = session_tools
            .execute_streaming_json(
                &tc,
                format,
                output_tx.clone(),
                x_credentials.as_ref(),
                working_dir.as_deref(),
                Some(&tool_ctx),
                Some(image_tx.clone()),
            )
            .unwrap_or_else(|| {
                registry.execute_streaming_json(
                    &tc,
                    format,
                    output_tx,
                    x_credentials.as_ref(),
                    working_dir.as_deref(),
                    Some(&tool_ctx),
                    Some(image_tx),
                )
            });
        let _ = exec_tx.send(result);
    });

    SpawnedToolExecution {
        exec_rx,
        kill_tx,
        image_rx,
        forwarder,
    }
}

/// Spawn a single tool call on a dedicated thread with its own forwarding
/// channel, timeout guard, and image drain.
///
/// The wait-loop thread delivers the final `ToolHandle` through the shared
/// `result_tx` batch channel the moment the tool completes — the caller
/// collects results in *completion* order without joining, so a fast tool is
/// never gated by a slower one the model listed before it. The spawned
/// thread handles all channel wiring, timeouts, and error recording
/// internally.
///
/// Returns the collector-side sender of the per-tool *kill* channel.  The
/// collector keeps one per call and sends to it when the request is
/// cancelled, so a still-running wait-loop stops its forwarder (streaming
/// halts promptly), sets the cooperative `ToolContext.cancelled` flag (the
/// tool can stop early), and delivers a "cancelled" result instead of
/// waiting for the tool to finish.  Dropping the returned sender is itself
/// a stop signal — a wait-loop whose kill receiver disconnects selects
/// immediately — so the sender must live exactly as long as the batch drain.
pub(crate) fn spawn_single_tool(args: SpawnToolArgs) -> crossbeam_channel::Sender<()> {
    let SpawnToolArgs {
        tool_call,
        budget,
        timeout,
        stream_id,
        session_id,
        registry,
        session_tools,
        cmd_tx,
        x_credentials,
        working_dir,
        ctx,
        cancel,
        invocation_description,
        started_at,
        result_tx,
    } = args;
    // This call's cooperative cancellation flag (the same one its context
    // carries): set when this wait-loop observes a kill or the deadline
    // expires, so a tool that consults `ToolContext.cancelled` can stop early.
    // The flag is per call — its context is built per call — so the collector
    // keeps one per dispatched call rather than a single batch-wide one. This is
    // the one sanctioned shared-state exception to the repo's channel-only
    // thread-communication rule (see AGENTS.md): a channel message cannot
    // interrupt a blocking tool call, so the flag is a best-effort, data-free
    // stop hint.
    let cancel_flag = Arc::clone(&ctx.cancelled);

    // Kill signal for *this wait-loop* — sent by the collector when the
    // request is cancelled (a message), or implicitly when it drops the
    // sender after the batch drain ends (a disconnect).  The wait-loop
    // selects on it so a cancel stops streaming and flags the tool without
    // waiting for the tool to finish.
    let (tool_kill_tx, tool_kill_rx) = crossbeam_channel::unbounded::<()>();

    // Shared channel wiring: the forwarding thread, the execution thread, and
    // the channels between them (see [`spawn_tool_execution`]).  The wait-loop
    // below consumes `exec_rx`/`image_rx` and stops the forwarder via
    // `kill_tx`; the forwarder's handle lives in this frame and is detached
    // (never joined) when this function returns.
    let SpawnedToolExecution {
        exec_rx,
        kill_tx,
        image_rx,
        // Destructured by value to keep the handle alive for this frame, then
        // detached (never joined) — see the field docs.
        forwarder: _forwarder_handle,
    } = spawn_tool_execution(ToolExecutionSpec {
        tool_call: &tool_call,
        format: ToolOutputFormat::Text,
        registry,
        session_tools,
        x_credentials,
        working_dir,
        tool_ctx: ctx,
        cmd_tx,
        session_id,
        stream_id,
    });

    // ── Wait loop ──────────────────────────────────────────────────
    //
    // Two modes:
    //   Some(dur) — bounded wait with an exact deadline timer.
    //   None      — unbounded wait; blocks until the tool completes or a
    //               kill arrives.
    let deadline = timeout.map(|d| Instant::now() + d);
    thread::spawn(move || {
        // What woke this wait-loop: the tool's result (delivered through the
        // exec channel), a collector kill (message or dropped sender), or —
        // in the bounded mode — the exact deadline timer.
        enum WaitOutcome {
            Result(Result<Result<ToolOutput, ToolError>, crossbeam_channel::RecvError>),
            Kill,
            Deadline,
        }

        // The call's cancel sender fires from this wait: this thread owns the
        // call for as long as it can be stopped, so the signal stays connected
        // here rather than being dropped before the tool has finished.

        // Dispatch-time instant captured by the caller (not when this thread
        // happened to start), carried on the handle so the collector can log
        // per-tool elapsed independent of batch arrival order.
        let outcome = match deadline {
            // No timeout — block until the tool finishes or the collector
            // kills this wait-loop.  Result arm first: a tool that finished
            // in the same instant as the kill still delivers its real result.
            None => crossbeam_channel::select_biased! {
                recv(exec_rx) -> msg => WaitOutcome::Result(msg),
                recv(tool_kill_rx) -> _ => WaitOutcome::Kill,
            },
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                // Wait for the tool's result, a kill, or an exact timer for
                // the remaining budget.  Result first: a tool that finished
                // just before its deadline is not reported as timed out, and
                // one that finished in the same instant as a kill still
                // delivers its real result.  A zero `remaining` makes
                // `after(Duration::ZERO)` fire immediately, so this also
                // covers the deadline-already-passed case without a separate
                // pre-check (which could itself miss a result queued in the
                // same instant).
                crossbeam_channel::select_biased! {
                    recv(exec_rx) -> msg => WaitOutcome::Result(msg),
                    recv(tool_kill_rx) -> _ => WaitOutcome::Kill,
                    recv(crossbeam_channel::after(remaining)) -> _ => WaitOutcome::Deadline,
                }
            }
        };
        let output = match outcome {
            WaitOutcome::Result(msg) => {
                // Shared message→output mapping, used by the serial path too:
                // records the per-tool execution metric once per outcome and
                // carries the invocation description onto error/panic outputs
                // (the concurrent path previously dropped both).
                tool_result_from_channel(
                    &tool_call.name,
                    started_at,
                    msg,
                    &invocation_description,
                    false,
                )
                .0
            }
            WaitOutcome::Deadline => {
                // The exact deadline timer fired.  Drain any result that was
                // already queued (non-blocking) BEFORE doing anything that can
                // make the tool produce one, then fire this call's cancel
                // signal (which stops the child it spawned) and flag its
                // context (which stops a tool that polls).
                //
                // The order is load-bearing.  A tool blocked in its own wait
                // on THIS call's signal — the shape a subprocess tool has — is
                // woken BY that signal, so a send placed before the drain lets
                // the tool return into the middle of it: the drain then finds
                // that result and has to honour it as "a result that queued in
                // the same instant", which would record a call that genuinely
                // overran its budget with the tool's own return value instead
                // of its timeout.  Draining first makes the outcome
                // deterministic — a result queued before the deadline is still
                // honoured (that is what the drain is for), while a result
                // that appears only because the signal woke the tool is a
                // consequence of the timeout and cannot be mistaken for a real
                // finish.  The drain is a non-blocking `try_recv`, so it delays
                // the signal by microseconds; it does not weaken why the signal
                // fires here.
                let outcome = drain_queued_or_synthesize(
                    &tool_call.name,
                    started_at,
                    &invocation_description,
                    &exec_rx,
                    timed_out_message(&tool_call.name, budget),
                    false,
                );
                cancel.send();
                cancel_flag.store(true, Ordering::Relaxed);
                outcome.0
            }
            WaitOutcome::Kill => {
                // The collector killed this wait-loop (or dropped the kill
                // sender, e.g. the batch drain ended).  Fire this call's own
                // cancel signal FIRST, so the tool starts killing the child it
                // spawned while the transcript below settles; then stop the
                // forwarder so streaming halts promptly, flag the tool so a
                // polling tool can stop early, and deliver a "cancelled"
                // result: the collector's post-cancel drain always collects
                // this handle, so the transcript records the cancelled outcome
                // deterministically (it is never dropped by a race with the
                // placeholder sweep).  The tool's *execution thread* keeps
                // running (Rust threads cannot be interrupted mid-call) but
                // every channel it would send to — exec, streaming output,
                // image — has been dropped by this exit, so its late result
                // is discarded harmlessly.
                cancel.send();
                cancel_flag.store(true, Ordering::Relaxed);
                let _ = kill_tx.send(());
                let image = image_rx.try_recv().ok();
                let content = format!("tool '{}' cancelled", tool_call.name);
                // Record the execution metric for this outcome too — the
                // serial path's cancel arm does the same, so both phases
                // account for a cancelled tool exactly once.
                crate::metrics::record_tool_execution(
                    &tool_call.name,
                    started_at.elapsed().as_secs_f64(),
                    true,
                );
                let _ = result_tx.send(ToolHandle {
                    tool_call,
                    output: ToolOutput {
                        content,
                        is_error: true,
                        invocation_description: invocation_description.clone(),
                        ..Default::default()
                    },
                    image,
                    started_at,
                });
                return;
            }
        };

        // Drain any image that was emitted during execution.
        let image = image_rx.try_recv().ok();

        // Signal the forwarding thread to stop — we have our result and
        // won't be streaming any more output from this tool call.
        let _ = kill_tx.send(());

        let _ = result_tx.send(ToolHandle {
            tool_call,
            output,
            image,
            started_at,
        });
    });
    tool_kill_tx
}

/// Wrap a raw tool-execution channel message into the caller-facing
/// `(ToolOutput, bool)` pair, recording the per-tool execution metric once
/// for every outcome.
///
/// `invocation_description` is carried onto the error/panic outputs so a
/// failed execution renders with the same invocation context the success
/// path provides — shared by the serial path and the concurrent wait-loop.
///
/// `cancelled` is the sticky-cancel flag to report alongside the output: it is
/// `true` only when the message was drained *after* a cancel was observed
/// (the tool's real outcome is recorded, but the request still stops).
pub(crate) fn tool_result_from_channel(
    tool_name: &str,
    exec_start: std::time::Instant,
    msg: Result<Result<ToolOutput, ToolError>, crossbeam_channel::RecvError>,
    invocation_description: &str,
    cancelled: bool,
) -> (ToolOutput, bool) {
    match msg {
        Ok(Ok(output)) => {
            crate::metrics::record_tool_execution(
                tool_name,
                exec_start.elapsed().as_secs_f64(),
                output.is_error,
            );
            (output, cancelled)
        }
        Ok(Err(e)) => {
            crate::metrics::record_tool_execution(
                tool_name,
                exec_start.elapsed().as_secs_f64(),
                true,
            );
            (
                ToolOutput {
                    content: e.to_string(),
                    is_error: true,
                    invocation_description: invocation_description.to_string(),
                    ..Default::default()
                },
                cancelled,
            )
        }
        // The execution thread died without sending a final message.
        Err(_) => {
            crate::metrics::record_tool_execution(
                tool_name,
                exec_start.elapsed().as_secs_f64(),
                true,
            );
            (
                ToolOutput {
                    content: "tool execution thread panicked".to_string(),
                    is_error: true,
                    invocation_description: invocation_description.to_string(),
                    ..Default::default()
                },
                cancelled,
            )
        }
    }
}

/// Shared stop-arm handling for the serial and concurrent waits: a result
/// that queued in the same instant the stop signal fired is a real result and
/// must not be discarded, so it is drained first; only when nothing queued is
/// the stop message synthesized.  A disconnected exec channel means the
/// execution thread died — that is reported as a panic, not as the stop
/// message (the stop may be unrelated to the death), matching the `Result`
/// arm's mapping.
///
/// Returns the tool output and the sticky-cancel flag: `true` only for a
/// genuine request cancel in the serial path (a timeout or per-tool kill is
/// not a request cancel).  The caller sets the cooperative
/// `ToolContext.cancelled` flag before calling.
///
/// The ORDER against the stop actions is the caller's responsibility, and it
/// differs by reason for stopping.  A timeout must drain FIRST and fire the
/// call's cancel signal afterwards: the signal wakes a tool blocked on it, so
/// a send before the drain would let the tool's own return value land in the
/// drain and read as a real finish (the call would be recorded as successful
/// although it overran its budget).  A cancel drains AFTER the signal, because
/// there the tool's return *is* the real outcome of stopping early.
pub(crate) fn drain_queued_or_synthesize(
    tool_name: &str,
    exec_start: std::time::Instant,
    invocation_description: &str,
    exec_rx: &crossbeam_channel::Receiver<Result<ToolOutput, ToolError>>,
    stop_message: String,
    sticky_cancelled: bool,
) -> (ToolOutput, bool) {
    match exec_rx.try_recv() {
        // A result that completed in the same instant the stop fired is a
        // real result — record it as-is, carrying the sticky flag when the
        // stop was a genuine request cancel.
        Ok(msg) => tool_result_from_channel(
            tool_name,
            exec_start,
            Ok(msg),
            invocation_description,
            sticky_cancelled,
        ),
        // The tool is still running past its budget / after the stop signal.
        Err(crossbeam_channel::TryRecvError::Empty) => {
            crate::metrics::record_tool_execution(
                tool_name,
                exec_start.elapsed().as_secs_f64(),
                true,
            );
            (
                ToolOutput {
                    content: stop_message,
                    is_error: true,
                    invocation_description: invocation_description.to_string(),
                    ..Default::default()
                },
                sticky_cancelled,
            )
        }
        // The execution thread died (panicked) in the same instant — report
        // the real cause rather than the stop message.
        Err(crossbeam_channel::TryRecvError::Disconnected) => {
            crate::metrics::record_tool_execution(
                tool_name,
                exec_start.elapsed().as_secs_f64(),
                true,
            );
            (
                ToolOutput {
                    content: "tool execution thread panicked".to_string(),
                    is_error: true,
                    invocation_description: invocation_description.to_string(),
                    ..Default::default()
                },
                sticky_cancelled,
            )
        }
    }
}

/// Inputs for [`execute_tool_with_timeout`]'s serial path, grouped so the
/// function takes one value instead of ten positional arguments (and the
/// `too_many_arguments` lint needs no suppression).
pub(crate) struct ExecuteToolParams<'a> {
    pub(crate) tool_call: &'a ChatToolCall,
    pub(crate) x_credentials: Option<&'a ServiceCredential>,
    pub(crate) working_dir: Option<&'a Path>,
    /// This call's budget — the tool's own declaration, resolved once by
    /// [`resolve_tool_budget`] before the call reached the dispatcher. It is what
    /// the tool's context (and so its children) is armed from; `None` for a tool
    /// that runs unbounded.
    pub(crate) budget: Option<Duration>,
    /// How long the outer wait blocks before it reports the call timed out —
    /// [`outer_deadline`] of `budget`, so one teardown grace over the tool's own
    /// ceiling. A call with no budget has no ceiling to derive from, so its
    /// caller supplies the generic guard instead.
    pub(crate) timeout_dur: Duration,
    pub(crate) stream_id: u64,
    pub(crate) session_id: u64,
    pub(crate) session: &'a mut SessionState,
    /// The session's private MCP tool set (see `ToolExecutionSpec`).
    pub(crate) session_tools: Arc<crate::mcp::ProjectToolSet>,
    pub(crate) cancel_rx: &'a crossbeam_channel::Receiver<()>,
    pub(crate) ctx: &'a RequestContext,
    pub(crate) invocation_description: &'a str,
}

pub(crate) fn execute_tool_with_timeout(
    params: ExecuteToolParams<'_>,
) -> (ToolOutput, bool, Option<PreparedImage>) {
    let ExecuteToolParams {
        tool_call,
        x_credentials,
        working_dir,
        budget,
        timeout_dur,
        stream_id,
        session_id,
        session,
        session_tools,
        cancel_rx,
        ctx,
        invocation_description,
    } = params;

    let format = match &tool_call.caller {
        Some(caller) if caller.kind == "program" => ToolOutputFormat::Json,
        _ => ToolOutputFormat::Text,
    };
    // Capture start time for tool execution metrics.
    let exec_start = std::time::Instant::now();

    // This call's context: the immutable per-session half, plus a fresh
    // cooperative flag and a fresh cancel pair for THIS call alone — a shared
    // signal would split a single wakeup between concurrent calls.
    //
    // The budget arrives already resolved, and `timeout_dur` was derived from
    // that same number, so the outer wait and the tool's own watchdog read one
    // budget, not two.
    let seed = crate::tools::context::ToolContextSeed::new(
        ctx.session_id,
        Arc::clone(&ctx.db),
        ctx.daemon_tx.clone(),
        &session.config,
        working_dir.map(std::path::Path::to_path_buf),
        // Share the session's discovered-skill snapshot with the tool so
        // `load_skill` resolves against the SAME list the system-prompt listing
        // used (one resolution, no divergence between the returned and
        // persisted body).
        session.discovered_skills.clone().map(std::sync::Arc::new),
    );
    // This wait is the call's canceller: holding the handle keeps the signal
    // connected for as long as the call can be stopped. The flag the stop arms
    // set is the one the tool sees on its context.
    let (tool_ctx, cancel_handle) = seed.for_call(budget);
    let cancel_flag = Arc::clone(&tool_ctx.cancelled);

    // Shared channel wiring: forwarding thread + execution thread + the
    // channels between them (see [`spawn_tool_execution`]).  The wait below
    // consumes `result_rx`/`image_rx` and the drop guard stops the forwarder
    // via `kill_tx` when this function returns for any reason.
    let SpawnedToolExecution {
        exec_rx: result_rx,
        kill_tx,
        image_rx,
        // Destructured by value to keep the handle alive for this frame, then
        // detached (never joined) — see the field docs.
        forwarder: _forwarder_handle,
    } = spawn_tool_execution(ToolExecutionSpec {
        tool_call,
        format,
        registry: ctx.tool_registry.load_full(),
        session_tools,
        x_credentials: x_credentials.cloned(),
        working_dir: working_dir.map(std::path::Path::to_path_buf),
        tool_ctx,
        cmd_tx: ctx.cmd_tx.clone(),
        session_id,
        stream_id,
    });

    // Drop guard: when the main loop exits (for any reason), signal the
    // forwarder to stop so it doesn't orphan waiting on output_rx.
    let _kill_guard = std::mem::DropGuard::new(kill_tx, |tx| {
        let _ = tx.send(());
    });

    // Event-driven wait: `select_biased!` waits on the cancellation channel,
    // the tool's result channel, and an exact timer for the remaining budget
    // simultaneously — no polling interval, timeouts fire precisely.  The
    // cancel arm is listed first because an *already-queued* cancel is
    // selected deterministically (the biased fast path scans the arms in
    // order); a cancel that arrives mid-block merely *tends* to beat a
    // simultaneously-ready result, and both outcomes are handled correctly
    // below (the request still stops; a completed result is still drained).
    // Every arm terminates the wait, so no loop is needed; a zero `remaining`
    // makes the timer fire immediately, covering a deadline that already
    // passed without a separate pre-check (which could itself miss a result
    // queued in the same instant).
    let deadline = std::time::Instant::now() + timeout_dur;
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let (output, cancelled) = crossbeam_channel::select_biased! {
        recv(cancel_rx) -> _ => {
            // Bias for cancel: the request stops the instant Escape is
            // pressed, even if the tool's result was queued in the same
            // instant.  But a result that actually completed isn't discarded —
            // drain it so the transcript records the tool's real outcome and
            // Phase 3 mirrors any config change it made.  `true` is still
            // returned so the caller stops the request: the cancel signal was
            // consumed, so without the sticky flag a mid-tool cancel would be
            // silently swallowed.  The tool's context flag is set too, so a
            // tool that checks `ToolContext.cancelled` can stop early.
            //
            // The call's own signal is fired FIRST, before the drain: a tool
            // blocked in a subprocess wait cannot read the flag, so this is
            // what makes it kill the child it spawned — while the transcript
            // is still settling.
            cancel_handle.send();
            cancel_flag.store(true, Ordering::Relaxed);
            drain_queued_or_synthesize(
                &tool_call.name,
                exec_start,
                invocation_description,
                &result_rx,
                format!("tool '{}' cancelled", tool_call.name),
                true,
            )
        }
        recv(result_rx) -> msg => {
            tool_result_from_channel(&tool_call.name, exec_start, msg, invocation_description, false)
        }
        // The exact deadline timer fired.  Drain any result that was already
        // queued (non-blocking) FIRST, then flag the tool's context and fire
        // its cancel signal so the child it spawned dies now rather than
        // whatever the tool's own watchdog eventually decides.
        //
        // The order is load-bearing, and it is the opposite of the cancel arm's
        // for the same reason that arm sends first: a tool blocked on THIS
        // call's signal is woken by that signal, so a send before the drain
        // would let the tool return into the middle of the drain and be
        // recorded as "a result that queued in the same instant" — a call that
        // genuinely overran its budget would carry the tool's own return value
        // instead of its timeout.  Draining first keeps the finish-vs-deadline
        // race real (a result queued before the deadline is honoured) while
        // making the new outcome deterministic (a result produced by the wakeup
        // is a consequence of the timeout, not a finish).  The drain is a
        // non-blocking `try_recv`, so the signal is delayed by microseconds.
        recv(crossbeam_channel::after(remaining)) -> _ => {
            let outcome = drain_queued_or_synthesize(
                &tool_call.name,
                exec_start,
                invocation_description,
                &result_rx,
                timed_out_message(&tool_call.name, budget),
                false,
            );
            cancel_handle.send();
            cancel_flag.store(true, Ordering::Relaxed);
            outcome
        }
    };
    // Drain any image the tool emitted during execution (the caller records
    // it on the turn alongside the output).
    let image = image_rx.try_recv().ok();
    (output, cancelled, image)
}
