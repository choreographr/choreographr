//! Tool-dispatch and execution machinery for one agent-loop turn: channel
//! wiring, per-tool timeout resolution, the wait loops (which also fire each
//! call's cancel signal so the tool can stop the child it spawned), the
//! streaming forwarder, and per-tool result recording — shared by the serial
//! (`execute_tool_with_timeout`) and concurrent (`spawn_single_tool`) paths.
//!
//! The system-prompt / tool-result side-effect helpers (`build_system_content`,
//! `apply_tool_result_side_effects`, `persist_loaded_skill`, …) live in the sibling
//! `requests::system_content` module; both are re-exported from `requests.rs`
//! via `pub(crate) use <mod>::*;` so every `crate::requests::X` reference keeps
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

use crate::db::Store;
use crate::requests::system_content::{
    ToolResultSideEffectsParams, apply_tool_result_side_effects,
};
use crate::sessions::{RequestContext, SessionCommand, SessionState, turn_for_client};
use crate::tools::cancel::CancelHandle;
use crate::tools::context::ToolContext;
use crate::tools::{
    PreparedImage, STREAMING_CHANNEL_CAPACITY, ToolError, ToolOutput, ToolOutputFormat,
    ToolRegistry, sanitize_transcript, truncate_tool_output,
};
use choreo_ai_protocols::ChatToolCall;
use choreo_keystore::ServiceCredential;
use choreo_proto::{
    DaemonMessageType, DisplayedImageRecord, ImageMetadata, SessionEvent, TokenUsage,
};

/// Extra time added on top of a tool call's budget to form the outer wait's
/// deadline: the call's own deadline stops its children at exactly the budget,
/// and the grace covers killing the (possibly deep) process tree that step had
/// running, draining buffered output, and serializing the result. It is a
/// per-CALL allowance of teardown time, not one per child: a call that runs
/// several children in sequence kills at most the one that was running when the
/// deadline expired.
pub(crate) const TOOL_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// The generic budget for a tool with no reason to run longer: the guard that
/// eventually stops a hanging tool instead of pinning its worker forever.
const DEFAULT_TOOL_BUDGET: Duration = Duration::from_secs(60);

/// Headroom added on top of the image adapters' computed worst case when
/// deriving the `generate_image` tool timeout: covers the inter-attempt
/// retry backoffs (the shared agent's short initial backoff) and the small
/// per-attempt setup/teardown costs that sit outside the bounded attempt
/// deadlines themselves.
const IMAGE_TIMEOUT_HEADROOM_SECS: u64 = 60;

/// Derived floor for the `generate_image` outer deadline: (POST attempts +
/// URL-download attempts) × the adapters' per-attempt deadline, plus headroom
/// for the inter-attempt backoffs. Derived from the shared adapter constants
/// (choreo-ai-protocols) so the daemon's budget can never fall behind the
/// adapters' retry policy — raising an adapter's attempts or deadline raises
/// this floor automatically instead of silently discarding a PAID generation
/// as an outer timeout.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(
    (choreo_ai_protocols::images::IMAGE_MAX_ATTEMPTS as u64
        + choreo_ai_protocols::images::IMAGE_DOWNLOAD_ATTEMPTS as u64)
        * choreo_ai_protocols::images::IMAGE_TOTAL_TIMEOUT_SECS
        + IMAGE_TIMEOUT_HEADROOM_SECS,
);

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tracing::{debug, warn};
/// Broadcast a `TurnAppended` message to all session subscribers, if the
/// given `turn_id` exists in the session's turn map.
pub(crate) fn broadcast_turn_appended(
    cmd_tx: &crossbeam_channel::Sender<SessionCommand>,
    session: &SessionState,
    session_id: u64,
    turn_id: u32,
) {
    if let Some(turn) = session.turns.get(&turn_id)
        && let Err(e) = cmd_tx.send(SessionCommand::Broadcast(DaemonMessageType::Session {
            session_id: Some(session_id),
            event: SessionEvent::TurnAppended {
                turn_id,
                turn: turn_for_client(turn),
            },
        }))
    {
        warn!(%turn_id, error = %e, "failed to broadcast TurnAppended");
    }
}

/// Persist a `PreparedImage` to the session's current active turn, write it
/// through to the DB immediately, and broadcast it to live subscribers
/// mid-turn so the image appears as soon as the tool finishes rather than
/// waiting for request completion.  Used by both the serial and concurrent
/// tool paths.
///
/// The DB write is the important half: the client receives a `TurnAppended`
/// whose image carries only metadata (see `turn_for_client`) and fetches the
/// bytes on demand via `GetImage`, so the bytes MUST already be in
/// `session_attachments` when that fetch arrives. Persisting here — rather
/// than waiting for the turn's iteration-boundary checkpoint or the
/// `RequestFinished` merge — makes the DB the single source of truth for image
/// bytes at every instant, including mid-turn: the bytes must be readable
/// before the turn they belong to has been written at all.
///
/// The emit-time write is a single-slot insert
/// ([`crate::db::write_attachment`] with an [`ImageKey::Displayed`]): just the
/// one `d{index}` row, in its own transaction. That makes an N-image turn cost
/// O(N) disk writes across its emits, instead of the O(N²) a whole-turn rewrite
/// per image would incur (`write_turn` clears and rewrites every attachment
/// slot). The turn blob itself is not touched here — it is (re)written in full,
/// blob plus ALL attachments atomically, at `finalize_turn`.
///
/// [`ImageKey::Displayed`]: choreo_proto::ImageKey::Displayed
pub(crate) fn emit_image(
    cmd_tx: &crossbeam_channel::Sender<SessionCommand>,
    db: &Store,
    image: PreparedImage,
    tool_call_id: Option<String>,
    session: &mut SessionState,
    session_id: u64,
    turn_id: u32,
) {
    let record = DisplayedImageRecord {
        metadata: ImageMetadata {
            mime_type: image.mime_type,
            width: image.width,
            height: image.height,
            byte_len: image.data.len() as u64,
            alt: image.alt,
        },
        data: image.data,
        tool_call_id,
    };
    // The image's position in the turn's `displayed_images` BEFORE the push is
    // exactly the slot the wire `GetImage` will carry (and the slot written
    // below). A turn not yet present in `turns` has no images, so index 0.
    let index = session
        .turns
        .get(&turn_id)
        .map_or(0, |t| t.displayed_images.len());
    // usize→u32: a turn's image count is bounded far below u32; saturate at the
    // theoretical cap (the slot name stays total, matching display_slot).
    let index = u32::try_from(index).unwrap_or(u32::MAX);
    // Persist-at-emit: write ONLY this image's slot right now — BEFORE adding
    // the image to the in-memory turn and BEFORE broadcasting — so an on-demand
    // `GetImage` that arrives with the broadcast already resolves. A failure is
    // logged and swallowed: the image still renders from the in-memory turn,
    // and both the iteration-boundary checkpoint and `finalize_and_broadcast_turn`
    // rewrite the full turn (blob + all attachments) later.
    if let Err(e) = crate::db::write_attachment(
        db,
        session_id,
        turn_id,
        &choreo_proto::ImageKey::Displayed { index },
        &record.data,
    ) {
        warn!(turn_id, error = %e, "failed to persist displayed image at emit time");
    }
    session.add_displayed_image(turn_id, record);
    broadcast_turn_appended(cmd_tx, session, session_id, turn_id);
}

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

/// Accumulate per-turn token usage into the session-level counter, log it, and
/// feed the prompt-cache hit ratio to `/metrics`.
///
/// `provider`/`model` key the metric so a cache-hit rate can be read per
/// provider+model pair; only token COUNTS are recorded, never prompt or
/// response content.
pub(crate) fn accumulate_token_usage(
    session: &mut SessionState,
    token_usage: Option<&TokenUsage>,
    turn: u32,
    provider: &str,
    model: &str,
    ctx: &RequestContext,
) {
    if let Some(u) = token_usage {
        session.config.accumulated_usage.accumulate(*u);
        // Track the latest prompt_tokens (the actual context size being sent
        // to the model) separately from the accumulated billing counter.
        session.config.last_prompt_tokens = Some(u.input_tokens);
        // The provider-side cache-hit rate for this turn: cached tokens are a
        // subset of the prompt, so this is `cached / input` (see
        // `metrics::record_prompt_cache_hit_ratio`).
        crate::metrics::record_prompt_cache_hit_ratio(
            provider,
            model,
            u.input_tokens,
            u.cached_tokens,
        );
        debug!(
            session_id = ctx.session_id,
            turn,
            input_tokens = u.input_tokens,
            output_tokens = u.output_tokens,
            total_tokens = u.total_tokens,
            cached_tokens = u.cached_tokens,
            accumulated_input = session.config.accumulated_usage.input_tokens,
            accumulated_output = session.config.accumulated_usage.output_tokens,
            "accumulated token usage"
        );
    }
}

/// Route the worker's cumulative token usage through the main session thread
/// so the authoritative `config.accumulated_usage` is updated BEFORE the
/// update is broadcast.  The worker accumulates usage on its private clone of
/// `SessionState` and only merges it back at `RequestFinished`; a direct
/// broadcast here would leave the main thread's config at the pre-request
/// value for the whole turn, leaking stale totals into attach snapshots and
/// session metadata.  Routing through `SyncAccumulatedUsage` keeps every
/// consumer fresh mid-turn.
pub(crate) fn broadcast_token_usage(ctx: &RequestContext, session: &SessionState) {
    let _ = ctx.cmd_tx.send(SessionCommand::SyncAccumulatedUsage {
        token_usage: session.config.accumulated_usage,
        last_prompt_tokens: session.config.last_prompt_tokens,
    });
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

/// The budget a tool **call** is dispatched with: how long the whole call may run
/// before it is stopped, or `None` when it runs unbounded.
///
/// This is the ONE table for tool budgets, and the budget is per call — all of a
/// call's children together, not one allowance per child. `run_riscv` formats,
/// probes, then builds; `run_series` runs one sub-tool after another; each of
/// those children is armed with what the call has left of this number (see
/// `ToolContext::deadline` and `remaining`). The tool reads it through
/// `ToolContext::budget`, and the dispatcher's outer wait reads the same number
/// plus [`TOOL_TIMEOUT_GRACE`] through [`determine_tool_timeout`], so the "turn
/// gave up" and "process died" decisions cannot drift apart.
pub(crate) fn tool_budget(name: &str, args_json: &str) -> Option<Duration> {
    match name {
        // Sub-sessions run their own agent loop, which may need many turns
        // across multiple LLM calls — no wall-clock budget.
        "spawn_subsession" => None,
        // Shell commands may involve compilation, tests, or long-running
        // processes, so the model's own `timeout` argument (milliseconds) IS the
        // budget: a missing, malformed, or zero value falls back to the shared
        // default, so the guard always exists. ONLY the shell group accepts a
        // `timeout` argument — a stray field sent to a tool whose schema lacks
        // it must not extend that tool's life.
        "sh" | "exec" | "fish" | "nushell" | "powershell" => Some(
            serde_json::from_str::<serde_json::Value>(args_json)
                .ok()
                .and_then(|args| args.get("timeout").and_then(serde_json::Value::as_u64))
                .filter(|ms| *ms > 0)
                .map_or(
                    Duration::from_millis(crate::tools::SHELL_DEFAULT_TIMEOUT_MS),
                    Duration::from_millis,
                ),
        ),
        // Image generation/editing is slow BY PROVIDER CONTRACT, not slow
        // because the process is stuck: the tool's adapters own a bounded worst
        // case the generic 60 s default cannot cover without discarding a
        // PAID-for request. The floor is derived from the shared adapter
        // constants — 2 frugal POST attempts × the 180 s per-attempt agent
        // deadline (gpt-image high renders minutes-long) plus the z.ai URL
        // download's own 3-fetch retry budget (bounded by the same
        // per-attempt deadline via the shared agent), with a small headroom
        // margin for the inter-attempt backoffs. See [`IMAGE_TIMEOUT`]:
        // because it is computed from the adapters' own budget, an adapter
        // policy change automatically keeps the budget in sync.
        "generate_image" | "edit_image" => Some(IMAGE_TIMEOUT),
        // `git_push` reaches the network, and a large fetch or push legitimately
        // outlasts the generic default. The budget bounds a WEDGED invocation
        // (a credential prompt, an index lock, a dead remote), not a slow but
        // progressing one, so it is deliberately generous. The constant lives
        // with the git group (`tools::git::GIT_TIMEOUT`) because the tool arms
        // its own watchdog from it when no dispatcher resolved a budget; naming
        // it in one place keeps the outer wait and the child's deadline equal.
        //
        // Only `git_push` is in this branch: it is the one git tool that spawns
        // a child to bound. The rest of the group (`git_add`, `git_commit`,
        // `git_diff`, `git_log`, `git_show`, `git_status`) are in-process `gix`
        // calls, which the generic guard covers.
        "git_push" => Some(crate::tools::git::GIT_TIMEOUT),
        // `run_riscv` builds a guest with a real `rustc` invocation when it is
        // given inline source, so its budget covers the whole compile sequence
        // (`rustfmt`, the toolchain probe, then the build). The constant lives
        // with the tool (`tools::vm::VM_COMPILE_BUDGET`) for the same reason the
        // git one does: the compiler arms its own deadline from it when no
        // dispatcher resolved a budget, so naming it here keeps the outer wait
        // and the child's deadline equal. The build is armed with whatever the
        // two helpers leave of it, and the helpers carry smaller local ceilings
        // of their own.
        "run_riscv" => Some(crate::tools::vm::VM_COMPILE_BUDGET),
        // Everything else: the generic guard that stops a hanging tool.
        _ => Some(DEFAULT_TOOL_BUDGET),
    }
}

/// The outer wait's deadline for a tool call: its [`tool_budget`] plus
/// [`TOOL_TIMEOUT_GRACE`].
///
/// Returns `None` for sub-sessions (run unbounded). The grace is the only
/// difference between this and the call's own deadline, so the outer wait always
/// gives the call its full budget plus the time it needs to die, drain, and
/// serialize its result.
pub(crate) fn determine_tool_timeout(name: &str, arguments_json: &str) -> Option<Duration> {
    tool_budget(name, arguments_json).map(|budget| budget + TOOL_TIMEOUT_GRACE)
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
                // The exact deadline timer fired.  A result that queued in
                // the same instant is still a real result — drain it
                // (non-blocking) before reporting the timeout, closing the
                // finish-vs-deadline race as far as a deadline-based wait
                // can.  The tool is still running past its budget, so fire
                // its cancel signal (which stops the child it spawned) and
                // flag its context (which stops a tool that polls).
                cancel.send();
                cancel_flag.store(true, Ordering::Relaxed);
                drain_queued_or_synthesize(
                    &tool_call.name,
                    started_at,
                    &invocation_description,
                    &exec_rx,
                    format!(
                        "tool '{}' timed out after {}s",
                        tool_call.name,
                        timeout.unwrap_or(Duration::ZERO).as_secs(),
                    ),
                    false,
                )
                .0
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

/// Persist the finalized turn to the database and broadcast it to all
/// connected clients.
///
/// The final snapshot rides [`SessionEvent::TurnAppended`] — the same
/// delivery the turn already used when it was appended mid-stream.
/// `TurnFinalized` (a second, redundant repair snapshot repeating an already
/// delivered turn) was removed from the protocol entirely (v3);
/// `TurnAppended` is now the single authoritative turn delivery, so clients
/// render the final/error turn from it. The DB write inside `finalize_turn`
/// is required and unchanged.
pub(crate) fn finalize_and_broadcast_turn(
    session: &mut SessionState,
    ctx: &RequestContext,
    current_turn_id: u32,
) -> io::Result<()> {
    session.finalize_turn(&ctx.db, ctx.session_id, current_turn_id)?;
    // Record the write so the `RequestFinished` merge skips re-persisting this
    // turn: it is now on disk and the loop never mutates it again before the
    // request ends (the terminal turn's arm returns right after this call).
    session.persisted_turns.insert(current_turn_id);
    if let Some(turn) = session.turns.get(&current_turn_id) {
        let _ = ctx
            .cmd_tx
            .send(SessionCommand::Broadcast(DaemonMessageType::Session {
                session_id: Some(ctx.session_id),
                event: SessionEvent::TurnAppended {
                    turn_id: current_turn_id,
                    turn: turn_for_client(turn),
                },
            }));
    }
    Ok(())
}

/// Write a completed turn to the database at the agent loop's iteration
/// boundary, without broadcasting it.
///
/// The agent loop owns the durable turn set for the duration of a request: it
/// builds each turn on the worker's private `SessionState` clone, which the
/// session thread only merges at `RequestFinished`. Waiting for that merge
/// makes the whole request the unit of durability, and a request can run an
/// unbounded number of tool-loop iterations over a long wall-clock window — so
/// a process death mid-request loses every turn it produced. Checkpointing each
/// iteration bounds that loss to the single turn in flight, which is the most a
/// turn-at-a-time write can promise: the iteration boundary is the first point
/// at which the turn is complete (assistant message and one recorded result per
/// call), and it comes before the next provider round-trip.
///
/// No broadcast: the turn's final in-iteration state already reached clients
/// through the per-tool-result `TurnAppended` deliveries, so a checkpoint is a
/// storage concern only. A failed write is logged and swallowed rather than
/// failing the request — the turn is still in memory, the loop can continue,
/// and `RequestFinished`'s merge retries the write (it is an idempotent
/// `write_turn` of the same blob plus attachments). On success the turn id is
/// recorded in [`SessionState::persisted_turns`] so that merge can skip the
/// redundant re-write for a turn that already matches disk.
pub(crate) fn persist_turn_checkpoint(
    session: &mut SessionState,
    ctx: &RequestContext,
    turn_id: u32,
) {
    match session.finalize_turn(&ctx.db, ctx.session_id, turn_id) {
        Ok(()) => {
            session.persisted_turns.insert(turn_id);
            debug!(
                session_id = ctx.session_id,
                turn_id, "checkpointed the completed turn at its loop-iteration boundary",
            );
        }
        Err(e) => warn!(
            session_id = ctx.session_id,
            turn_id,
            error = %e,
            "failed to persist the turn at its loop-iteration boundary; \
             it stays in memory and RequestFinished retries the write",
        ),
    }
}

pub(crate) fn finish_tool_call(
    stream_id: u64,
    session: &mut SessionState,
    tool_call: &ChatToolCall,
    output: &mut ToolOutput,
    ctx: &RequestContext,
    turn_id: u32,
) {
    let is_error = output.is_error;
    let content = output.content.clone();

    // The five per-record fields come from `output` (content, is_error,
    // invocation_description, image_ref); only `name` is taken from the tool
    // call, since `ToolOutput` does not carry it.
    session.update_tool_result(turn_id, &tool_call.id, tool_call.name.clone(), output);

    broadcast_turn_appended(&ctx.cmd_tx, session, ctx.session_id, turn_id);

    let event = if is_error {
        DaemonMessageType::Session {
            session_id: Some(ctx.session_id),
            event: SessionEvent::ToolCallFailed {
                stream_id,
                call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
                error: content,
            },
        }
    } else {
        DaemonMessageType::Session {
            session_id: Some(ctx.session_id),
            event: SessionEvent::ToolCallFinished {
                stream_id,
                call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
            },
        }
    };
    if let Err(e) = ctx.cmd_tx.send(SessionCommand::Broadcast(event)) {
        warn!(%stream_id, error = %e, "failed to broadcast tool call finished/failed event");
    }
}

/// Inputs for [`record_tool_completion`], grouped so the recorder takes one
/// value instead of ten positional arguments (and the `too_many_arguments`
/// lint needs no suppression).
pub(crate) struct ToolCompletionParams<'a> {
    pub(crate) stream_id: u64,
    pub(crate) session: &'a mut SessionState,
    pub(crate) tool_call: &'a ChatToolCall,
    pub(crate) output: &'a mut ToolOutput,
    pub(crate) image: Option<PreparedImage>,
    pub(crate) ctx: &'a RequestContext,
    pub(crate) current_turn_id: u32,
    pub(crate) known_hint_paths: &'a mut Vec<PathBuf>,
    pub(crate) pending_hints: &'a mut Vec<String>,
}

/// Record a completed tool in the session.
///
/// Shared by the serial and concurrent completion paths so both record a
/// result identically: emit any produced image and fill the tool's seeded
/// placeholder result in place (see [`SessionState::update_tool_result`]).
/// The provider's next request is rebuilt from that session turn (which
/// carries the result in the model's call order), so there is no separate
/// result buffer to populate here.
pub(crate) fn record_tool_completion(params: ToolCompletionParams<'_>) {
    let ToolCompletionParams {
        stream_id,
        session,
        tool_call,
        output,
        image,
        ctx,
        current_turn_id,
        known_hint_paths,
        pending_hints,
    } = params;
    // Escape Unicode format characters (bidi overrides, ZWSP, …) before the
    // content enters the transcript — the session record (the sole source the
    // next request is rebuilt from) derives from `output.content`, so this
    // single point covers every tool at once. ESC/ANSI, newlines, and tabs pass through
    // untouched (shell/VM colors survive); only the text-reordering chars
    // that could spoof the model are escaped. The terminal is defended
    // separately by the TUI's render filter.
    //
    // Escaping *expands* (a Cf char becomes `\u{202e}`), so content that was
    // byte-capped at the source as raw output (shell/VM/series) could exceed
    // the budget after sanitizing; re-applying the cap after the escape keeps
    // the transcript within MAX_TOOL_OUTPUT_BYTES for every tool. The cap is
    // idempotent — already-capped content passes through unchanged.
    output.content = truncate_tool_output(&sanitize_transcript(&output.content));

    if let Some(image) = image {
        emit_image(
            &ctx.cmd_tx,
            &ctx.db,
            image,
            Some(tool_call.id.clone()),
            session,
            ctx.session_id,
            current_turn_id,
        );
    }

    // Persist-at-emit for a tool-result VISION image (e.g. `read_image`): write
    // this call's `r{call_id}` attachment slot right now so a client's
    // on-demand `GetImage` — which may arrive as soon as the turn is
    // (re)broadcast below, mid-request, long before `finalize_turn` — already
    // resolves. Mirrors the displayed-image emit write: ONE slot, its own
    // transaction, no whole-turn rewrite; a failure is logged and swallowed
    // because `finalize_turn` rewrites blob + all attachments at completion.
    if let Some(reference) = &output.image_ref
        && let Err(e) = crate::db::write_attachment(
            &ctx.db,
            ctx.session_id,
            current_turn_id,
            &choreo_proto::ImageKey::ToolResult {
                call_id: tool_call.id.clone(),
            },
            &reference.data,
        )
    {
        warn!(turn_id = current_turn_id, error = %e, "failed to persist tool-result vision image at emit time");
    }

    finish_tool_call(stream_id, session, tool_call, output, ctx, current_turn_id);
    apply_tool_result_side_effects(ToolResultSideEffectsParams {
        session,
        tool_call,
        known_hint_paths,
        pending_hints,
    });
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
    // The budget is the same one `timeout_dur` was derived from
    // (`determine_tool_timeout` is this budget plus the teardown grace), so the
    // outer wait and the tool's own watchdog read one number, not two.
    let budget = tool_budget(&tool_call.name, &tool_call.arguments_json);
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
        // The exact deadline timer fired.  A result that queued in the same
        // instant is still a real result — drain it (non-blocking) before
        // reporting the timeout, closing the finish-vs-deadline race as far
        // as a deadline-based wait can.  The tool is still running past its
        // budget, so flag its context AND fire its cancel signal, so the child
        // it spawned dies now rather than whatever the tool's own watchdog
        // eventually decides.
        recv(crossbeam_channel::after(remaining)) -> _ => {
            cancel_handle.send();
            cancel_flag.store(true, Ordering::Relaxed);
            drain_queued_or_synthesize(
                &tool_call.name,
                exec_start,
                invocation_description,
                &result_rx,
                format!(
                    "tool '{}' timed out after {}s",
                    tool_call.name,
                    timeout_dur.as_secs()
                ),
                false,
            )
        }
    };
    // Drain any image the tool emitted during execution (the caller records
    // it on the turn alongside the output).
    let image = image_rx.try_recv().ok();
    (output, cancelled, image)
}
