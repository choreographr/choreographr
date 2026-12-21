//! Pure projections of `AppState` onto the Slint view data.
//!
//! Nothing here touches the window, the daemon handle or the event loop: every
//! function is `AppState` (plus the markdown cache) in, Slint data out, so the
//! whole presentation layer is unit-tested without a renderer (see
//! `super::tests`).

use super::slint_ui::{AccountRow, RowKind, SessionRow, TranscriptRow};
use crate::onboarding::{SetupState, StepMark, checklist};
use crate::state::AppState;
use choreo_client_core::{FEATURED_PROVIDERS, SetupProgress};
use choreo_proto::SessionSummary;
use slint::{ModelRc, SharedString, StyledText, VecModel};
use std::collections::HashMap;
use std::rc::Rc;

/// Build one plain-text transcript row.
fn plain_row(kind: RowKind, label: &str, body: &str) -> TranscriptRow {
    TranscriptRow {
        kind,
        label: label.into(),
        body: StyledText::from_plain_text(body),
    }
}

/// Render assistant markdown for a turn, reusing the previous result when the
/// turn's text has not changed.
///
/// A projection rebuilds the whole transcript model, but only the turn that
/// just received a streamed chunk has new text: without the cache every
/// re-projection re-parses every assistant message, and Slint's markdown parse
/// plus a `StyledText` allocation per message is the expensive part of the
/// rebuild.
///
/// Entries are keyed by turn id and hold the raw text they were rendered from,
/// so a streaming turn replaces its own entry instead of adding one — the map
/// cannot grow past the turn count, and [`Self::retain_turns`] drops the turns
/// that left the transcript.
#[derive(Default)]
pub(super) struct MarkdownCache {
    entries: HashMap<u32, (String, StyledText)>,
}

impl MarkdownCache {
    /// An empty cache; the first projection fills it.
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// The rendered body for a turn's assistant text, re-parsed only when the
    /// text differs from what the entry was rendered from.
    pub(super) fn render(&mut self, turn_id: u32, raw: &str) -> StyledText {
        if let Some((cached_text, rendered)) = self.entries.get(&turn_id)
            && cached_text == raw
        {
            // StyledText is a refcounted SharedVector, so this clone is cheap.
            return rendered.clone();
        }
        let rendered = markdown_body(raw);
        self.entries
            .insert(turn_id, (raw.to_string(), rendered.clone()));
        rendered
    }

    /// Drop the entries for turns no longer in the transcript, so a session
    /// switch does not keep the previous session's text alive.
    fn retain_turns(&mut self, keep: impl Fn(u32) -> bool) {
        self.entries.retain(|turn_id, _| keep(*turn_id));
    }

    /// How many renderings are held — the cache's size for the tests that
    /// assert a removed turn's entry is dropped.
    #[cfg(test)]
    pub(super) fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

/// Render assistant text as Slint styled text.
///
/// `from_markdown` reports an error for any construct Slint's parser does not
/// support (headings, fenced code blocks, block quotes, tables, images, raw
/// HTML) and hands back no partial result, so one such construct would drop
/// the WHOLE message to plain text — losing the bold, italics and lists the
/// parser does support. Assistant output routinely contains a fenced code
/// block, so the block markers are stripped and the parse retried before
/// giving up; plain text is the last resort, so nothing is ever dropped from
/// the transcript.
pub(super) fn markdown_body(raw: &str) -> StyledText {
    if let Ok(styled) = StyledText::from_markdown(raw) {
        return styled;
    }
    if let Ok(styled) = StyledText::from_markdown(&normalize_markdown(raw)) {
        return styled;
    }
    StyledText::from_plain_text(raw)
}

/// Strip the block-level markdown markers Slint's parser rejects, keeping their
/// text: a fenced-code delimiter (` ``` ` / `~~~`) is dropped entirely, and the
/// `#` of an ATX heading and the `>` of a block quote are removed so the rest
/// of the message parses.
pub(super) fn normalize_markdown(raw: &str) -> String {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            // A fence delimiter carries no text of its own.
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                return None;
            }
            if let Some(text) = heading_text(trimmed) {
                return Some(text.to_string());
            }
            if let Some(text) = trimmed.strip_prefix('>') {
                return Some(text.trim_start().to_string());
            }
            Some(line.to_string())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The text of an ATX heading (`#`…`######` followed by a space), or `None`
/// when the line is not one. A run of seven `#`, or a `#word` (a hashtag, not
/// a heading), is left alone.
fn heading_text(line: &str) -> Option<&str> {
    let mut rest = line;
    let mut hashes = 0;
    while let Some(stripped) = rest.strip_prefix('#') {
        rest = stripped;
        hashes += 1;
    }
    if (1..=6).contains(&hashes)
        && let Some(text) = rest.strip_prefix(' ')
    {
        return Some(text.trim_start());
    }
    None
}

/// Project `AppState` into the transcript rows in render order: every status
/// line first, then each turn (ascending turn id) with its header and each
/// populated part.
pub(super) fn transcript_rows(
    state: &AppState,
    markdown: &mut MarkdownCache,
) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    for text in &state.status_texts {
        rows.push(plain_row(RowKind::Status, "", text));
    }
    for (&turn_id, turn) in &state.session_view.turns {
        rows.push(plain_row(
            RowKind::TurnHeader,
            "",
            &format!("Turn #{turn_id}"),
        ));
        if turn.undone {
            rows.push(plain_row(RowKind::Undone, "", "[undone]"));
        }
        if let Some(text) = &turn.user_text {
            rows.push(plain_row(RowKind::User, "user", text));
        }
        if let Some(reasoning) = &turn.assistant_reasoning {
            rows.push(plain_row(RowKind::Reasoning, "reasoning", reasoning));
        }
        if let Some(text) = &turn.assistant_text {
            rows.push(TranscriptRow {
                kind: RowKind::Assistant,
                label: "assistant".into(),
                body: markdown.render(turn_id, text),
            });
        }
        for tool_call in &turn.tool_calls {
            rows.push(plain_row(
                RowKind::ToolCall,
                "tool call",
                &format!("{}({})", tool_call.name, tool_call.arguments_json),
            ));
        }
        for result in &turn.tool_results {
            let label = if result.is_error {
                "tool error"
            } else {
                "tool result"
            };
            // The invocation description (e.g. "Running command: …") is the
            // primary summary; the tool name + verbatim content follow it.
            let content = if result.invocation_description.is_empty() {
                format!("{}: {}", result.name, result.content)
            } else {
                format!(
                    "{}\n{}: {}",
                    result.invocation_description, result.name, result.content
                )
            };
            rows.push(plain_row(RowKind::ToolResult, label, &content));
        }
        for image in &turn.displayed_images {
            rows.push(plain_row(
                RowKind::Image,
                "image",
                &format!(
                    "[displayed image: {} ({}x{})]",
                    image.metadata.mime_type, image.metadata.width, image.metadata.height
                ),
            ));
        }
        if let Some(error) = &turn.error {
            rows.push(plain_row(RowKind::Error, "error", error));
        }
    }
    // Turns that left the transcript (a session switch) take their cached
    // rendering with them, so the map stays bounded by the live turn count.
    markdown.retain_turns(|turn_id| state.session_view.turns.contains_key(&turn_id));
    rows
}

/// The three checklist rows as `(label, is_active)`: `label` is the marker,
/// the number and the step text (`"✓ 1. Add an AI provider account…"`), and
/// `is_active` is true only for the step to do now (`StepMark::Next`).
pub(super) fn step_presentations(progress: SetupProgress) -> [(String, bool); 3] {
    // `checklist` always yields exactly three steps, so the collect→try_into
    // cannot fail; the fallback keeps the conversion panic-free rather than
    // asserting on a length the two functions would have to keep in sync.
    checklist(progress)
        .into_iter()
        .enumerate()
        .map(|(index, (label, mark))| {
            let marker = match mark {
                StepMark::Done => '✓',
                StepMark::Next => '→',
                StepMark::Pending => '○',
            };
            (
                format!("{marker} {}. {label}", index + 1),
                mark == StepMark::Next,
            )
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap_or_default()
}

/// The "and N more" model-list hint; empty when nothing was hidden.
pub(super) fn hidden_models_hint(hidden: usize) -> String {
    if hidden > 0 {
        format!("{hidden} more — type to narrow the list")
    } else {
        String::new()
    }
}

/// The keyed accounts the setup dialog's second step offers, each labelled
/// `name (provider)`.
pub(super) fn account_rows(setup: &SetupState) -> Vec<AccountRow> {
    setup
        .keyed_accounts()
        .map(|account| AccountRow {
            id: account.name.clone().into(),
            label: format!("{} ({})", account.name, account.provider).into(),
        })
        .collect()
}

/// Build a `[string]` model from owned strings.
pub(super) fn string_model(values: Vec<String>) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        values
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
    .into()
}

/// The setup dialog's provider shortcuts.
///
/// A constant list, so the window builds this model once at startup instead of
/// re-allocating it on every projection.
pub(super) fn featured_providers_model() -> ModelRc<SharedString> {
    string_model(
        FEATURED_PROVIDERS
            .iter()
            .map(|slug| (*slug).to_string())
            .collect(),
    )
}

/// Project the sidebar's session list: one row per session in the shared
/// `SessionSummary::cmp_for_list` order (pinned first, then most recently
/// modified, then id), with a fallback title when none is set and an
/// `attached` marker for the session this client is attached to.
///
/// `session_id` crosses to Slint as a string because the Slint language has no
/// u64 — the same convention the account and model ids already use.
pub(super) fn session_rows(sessions: &[SessionSummary], attached: Option<u64>) -> Vec<SessionRow> {
    let mut ordered: Vec<&SessionSummary> = sessions.iter().collect();
    ordered.sort_by(|a, b| SessionSummary::cmp_for_list(a, b));
    ordered
        .into_iter()
        .map(|session| {
            let title = match session.title.as_deref() {
                Some(title) if !title.is_empty() => title.to_string(),
                _ => format!("Session #{}", session.session_id),
            };
            SessionRow {
                id: session.session_id.to_string().into(),
                title: title.into(),
                attached: Some(session.session_id) == attached,
            }
        })
        .collect()
}
