//! Turn recording for one agent-loop request: everything that puts a tool's
//! outcome into the session and the database — the per-tool completion record
//! ([`record_tool_completion`]), the displayed-image and vision-reference
//! attachment writes that must land before a client's on-demand fetch
//! ([`emit_image`]), the mid-request turn checkpoint
//! ([`persist_turn_checkpoint`]), the token-usage mirror
//! ([`accumulate_token_usage`] and [`broadcast_token_usage`]), and the final
//! turn write with its broadcast ([`finalize_and_broadcast_turn`]).
//!
//! One rule governs all of it: **the body recorded for a tool is sanitized and
//! re-capped here**, so the session transcript is the sole source the next
//! provider request is rebuilt from — a tool's own cap on its raw output is not
//! the last word (see [`record_tool_completion`]). The attachment writes keep
//! the same ordering promise in their own direction: the row reaches the
//! database before the broadcast that lets a client ask for it, so an on-demand
//! fetch always resolves.
//!
//! The displayed-image emit and the completion record both end by
//! re-broadcasting the mutated turn ([`broadcast_turn_appended`]), so a client
//! renders the change mid-request rather than at the request's end.
//!
//! Dispatch — the channel wiring, the per-call budget, the wait loops, the
//! streaming forwarder — lives in the sibling `requests::tool_execution` module;
//! this module only records what dispatch produced. It is re-exported from
//! `requests.rs` via `pub(crate) use turn_record::*;`, so every
//! `crate::requests::X` reference keeps resolving.
use crate::db::Store;
use crate::requests::system_content::{
    ToolResultSideEffectsParams, apply_tool_result_side_effects,
};
use crate::sessions::{RequestContext, SessionCommand, SessionState, turn_for_client};
use crate::tools::{PreparedImage, ToolOutput, sanitize_transcript, truncate_tool_output};
use choreo_ai_protocols::ChatToolCall;
use choreo_proto::{
    DaemonMessageType, DisplayedImageRecord, ImageMetadata, SessionEvent, TokenUsage,
};

use std::io;
use std::path::PathBuf;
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

/// Fill the call's seeded placeholder result in the turn, re-broadcast the turn
/// so subscribers see it, and emit the call's terminal
/// `ToolCallFinished`/`ToolCallFailed` event.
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
