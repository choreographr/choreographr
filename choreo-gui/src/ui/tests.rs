//! Unit tests for the pure projection layer (`super::projection`).
//!
//! Everything asserted here is `AppState` in, Slint data out: no window, no
//! event loop, no daemon — the renderer-free half of the view layer.

use super::projection::{
    MarkdownCache, account_rows, hidden_models_hint, markdown_body, normalize_markdown,
    session_rows, step_presentations, transcript_rows,
};
use super::slint_ui::RowKind;
use crate::state::AppState;
use choreo_client_core::SetupProgress;
use choreo_proto::{
    AccountInfo, AssistantToolCallRecord, DisplayedImageRecord, ImageMetadata, SessionStatus,
    SessionSummary, TimestampMs, ToolResultRecord, Turn,
};
use slint::StyledText;

fn stub_turn() -> Turn {
    Turn {
        created_at: TimestampMs::now(),
        undone: false,
        error: None,
        user_text: None,
        assistant_text: None,
        assistant_reasoning: None,
        tool_calls: vec![],
        token_usage: None,
        tool_results: vec![],
        displayed_images: vec![],
        reasoning_artifact: None,
        reasoning_producer: None,
    }
}

fn account(name: &str, provider: &str, has_credential: bool) -> AccountInfo {
    AccountInfo {
        name: name.to_string(),
        provider: provider.to_string(),
        has_credential,
    }
}

/// A minimal `SessionSummary` for the sidebar-projection tests.
fn session(id: u64, title: Option<&str>, last_modified: i64, pinned: bool) -> SessionSummary {
    SessionSummary {
        session_id: id,
        title: title.map(str::to_string),
        selected_model: None,
        reasoning_effort: None,
        parent_session_id: None,
        working_dir: None,
        created_at: 0,
        last_modified,
        turn_count: 0,
        status: SessionStatus::Inactive,
        active_tool_groups: vec![],
        account_name: None,
        token_usage: None,
        context_window: None,
        last_prompt_tokens: None,
        pinned,
        archived_at: None,
    }
}

#[test]
fn transcript_rows_keep_status_first_then_turns_in_order() {
    let mut state = AppState::new("/tmp/choreographr.sock");
    state.status_texts.push("second status".to_string());
    state.session_view.turns.insert(1, stub_turn());
    state.session_view.turns.insert(2, stub_turn());

    let mut cache = MarkdownCache::new();
    let rows = transcript_rows(&state, &mut cache);
    // One seeded "Connected to …" status + the pushed status, then a header for
    // each of the two turns (ascending id).
    assert_eq!(rows.len(), 2 + 2);
    assert_eq!(rows[0].kind, RowKind::Status);
    assert_eq!(rows[0].label, "");
    assert_eq!(
        rows[0].body,
        StyledText::from_plain_text(&format!(
            "Connected to Choreographr at {}",
            "/tmp/choreographr.sock"
        ))
    );
    assert_eq!(rows[1].kind, RowKind::Status);
    assert_eq!(rows[2].kind, RowKind::TurnHeader);
    assert_eq!(rows[2].body, StyledText::from_plain_text("Turn #1"));
    assert_eq!(rows[3].kind, RowKind::TurnHeader);
    assert_eq!(rows[3].body, StyledText::from_plain_text("Turn #2"));
}

#[test]
fn transcript_rows_map_every_turn_part() {
    let mut state = AppState::new("/tmp/choreographr.sock");
    state.status_texts.clear();

    let mut turn = stub_turn();
    turn.undone = true;
    turn.user_text = Some("hello".to_string());
    turn.assistant_reasoning = Some("thinking".to_string());
    turn.assistant_text = Some("**bold** answer".to_string());
    turn.tool_calls = vec![AssistantToolCallRecord {
        call_id: "c1".to_string(),
        name: "read_file".to_string(),
        arguments_json: "{\"path\":\"a\"}".to_string(),
        caller: None,
    }];
    turn.tool_results = vec![
        ToolResultRecord {
            call_id: "c1".to_string(),
            name: "read_file".to_string(),
            content: "contents".to_string(),
            is_error: false,
            invocation_description: "Reading a".to_string(),
            image: None,
        },
        ToolResultRecord {
            call_id: "c2".to_string(),
            name: "write_file".to_string(),
            content: "denied".to_string(),
            is_error: true,
            invocation_description: String::new(),
            image: None,
        },
    ];
    turn.displayed_images = vec![DisplayedImageRecord {
        metadata: ImageMetadata {
            mime_type: "image/png".to_string(),
            width: 2,
            height: 3,
            byte_len: 4,
            alt: None,
        },
        data: vec![],
        tool_call_id: None,
    }];
    turn.error = Some("boom".to_string());
    state.session_view.turns.insert(1, turn);

    let mut cache = MarkdownCache::new();
    let rows = transcript_rows(&state, &mut cache);
    let kinds: Vec<RowKind> = rows.iter().map(|row| row.kind).collect();
    assert_eq!(
        kinds,
        vec![
            RowKind::TurnHeader,
            RowKind::Undone,
            RowKind::User,
            RowKind::Reasoning,
            RowKind::Assistant,
            RowKind::ToolCall,
            RowKind::ToolResult,
            RowKind::ToolResult,
            RowKind::Image,
            RowKind::Error,
        ]
    );

    assert_eq!(rows[1].body, StyledText::from_plain_text("[undone]"));
    assert_eq!(rows[2].label, "user");
    assert_eq!(rows[2].body, StyledText::from_plain_text("hello"));
    assert_eq!(rows[3].label, "reasoning");
    assert_eq!(rows[3].body, StyledText::from_plain_text("thinking"));
    // Assistant text is markdown-styled, not plain.
    assert_eq!(rows[4].label, "assistant");
    assert_eq!(
        rows[4].body,
        StyledText::from_markdown("**bold** answer").expect("valid markdown")
    );
    assert_eq!(rows[5].label, "tool call");
    assert_eq!(
        rows[5].body,
        StyledText::from_plain_text("read_file({\"path\":\"a\"})")
    );
    assert_eq!(rows[6].label, "tool result");
    assert_eq!(
        rows[6].body,
        StyledText::from_plain_text("Reading a\nread_file: contents")
    );
    assert_eq!(rows[7].label, "tool error");
    assert_eq!(
        rows[7].body,
        StyledText::from_plain_text("write_file: denied")
    );
    assert_eq!(rows[8].label, "image");
    assert_eq!(
        rows[8].body,
        StyledText::from_plain_text("[displayed image: image/png (2x3)]")
    );
    assert_eq!(rows[9].label, "error");
    assert_eq!(rows[9].body, StyledText::from_plain_text("boom"));
}

#[test]
fn a_fenced_code_block_keeps_the_rest_of_the_markdown_styled() {
    // Slint's parser rejects a fenced code block outright, and a rejected
    // message drops to plain text as a whole. Stripping the fence delimiters
    // leaves a message it can parse, so the bold text either side stays
    // styled.
    let raw = "**intro**\n\n```\nlet x = 1;\n```\n\n**outro**";
    assert!(StyledText::from_markdown(raw).is_err());
    assert_eq!(
        normalize_markdown(raw),
        "**intro**\n\nlet x = 1;\n\n**outro**"
    );
    assert_eq!(
        markdown_body(raw),
        StyledText::from_markdown("**intro**\n\nlet x = 1;\n\n**outro**").expect("parses")
    );
}

#[test]
fn headings_and_quotes_lose_only_their_marker() {
    let raw = "# Title\n\n> quoted\n\n###### Deep";
    assert!(StyledText::from_markdown(raw).is_err());
    assert_eq!(normalize_markdown(raw), "Title\n\nquoted\n\nDeep");
    assert_eq!(
        markdown_body(raw),
        StyledText::from_markdown("Title\n\nquoted\n\nDeep").expect("parses")
    );
    // A hashtag is not a heading, and seven `#` is not either.
    assert_eq!(normalize_markdown("#hashtag"), "#hashtag");
    assert_eq!(normalize_markdown("####### deep"), "####### deep");
}

#[test]
fn markdown_body_falls_back_to_plain_when_normalization_cannot_rescue_it() {
    // An indented code block is rejected too, and keeps its indentation, so
    // the retry fails as well — the raw text is shown verbatim rather than
    // dropped.
    let indented = "text\n\n    let x = 1;\n";
    assert!(StyledText::from_markdown(indented).is_err());
    assert_eq!(
        markdown_body(indented),
        StyledText::from_plain_text(indented)
    );
}

#[test]
fn markdown_cache_reuses_a_rendering_until_the_text_changes() {
    let mut cache = MarkdownCache::new();
    let first = cache.render(7, "**hello**");
    assert_eq!(
        first,
        StyledText::from_markdown("**hello**").expect("parses")
    );
    // Unchanged text comes back as the same value (a refcounted clone, not a
    // re-parse); a changed text is re-rendered.
    assert_eq!(cache.render(7, "**hello**"), first);
    assert_eq!(
        cache.render(7, "**hello**!"),
        StyledText::from_markdown("**hello**!").expect("parses")
    );
    // A different turn is its own entry.
    assert_eq!(
        cache.render(8, "other"),
        StyledText::from_markdown("other").expect("parses")
    );
}

#[test]
fn transcript_rows_drops_the_markdown_of_a_turn_that_left_the_transcript() {
    let mut state = AppState::new("/tmp/choreographr.sock");
    state.status_texts.clear();
    let mut turn = stub_turn();
    turn.assistant_text = Some("**kept**".to_string());
    state.session_view.turns.insert(1, turn);

    let mut cache = MarkdownCache::new();
    transcript_rows(&state, &mut cache);
    assert_eq!(cache.entry_count(), 1);

    // A session switch: the turn is gone, so its cached rendering is too.
    state.session_view.turns.clear();
    transcript_rows(&state, &mut cache);
    assert_eq!(cache.entry_count(), 0);
}

#[test]
fn step_presentations_mark_only_the_first_unfinished_step_active() {
    let fresh = step_presentations(SetupProgress::default());
    assert_eq!(
        fresh,
        [
            (
                "→ 1. Add an AI provider account and its API key".to_string(),
                true
            ),
            ("○ 2. Use that account in this session".to_string(), false),
            ("○ 3. Choose a model".to_string(), false),
        ]
    );

    let model_left = SetupProgress {
        has_keyed_account: true,
        session_has_account: true,
        session_has_model: false,
    };
    assert_eq!(
        step_presentations(model_left),
        [
            (
                "✓ 1. Add an AI provider account and its API key".to_string(),
                false
            ),
            ("✓ 2. Use that account in this session".to_string(), false),
            ("→ 3. Choose a model".to_string(), true),
        ]
    );

    let complete = SetupProgress {
        has_keyed_account: true,
        session_has_account: true,
        session_has_model: true,
    };
    assert!(
        step_presentations(complete)
            .iter()
            .all(|(_, active)| !active)
    );
}

#[test]
fn hidden_models_hint_names_the_hidden_count() {
    assert_eq!(hidden_models_hint(0), "");
    assert_eq!(
        hidden_models_hint(7),
        "7 more — type to narrow the list".to_string()
    );
}

#[test]
fn account_rows_only_include_keyed_entries() {
    let mut state = AppState::new("/tmp/choreographr.sock");
    state.setup.accounts = vec![
        account("work", "openai", true),
        account("empty", "anthropic", false),
    ];
    let rows = account_rows(&state.setup);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "work");
    assert_eq!(rows[0].label, "work (openai)");
}

#[test]
fn theme_setting_cycles_and_maps_to_slint_color_scheme() {
    use super::{color_scheme_for, theme_label};
    use crate::settings::ThemeSetting;
    use slint::language::ColorScheme;

    // The toolbar toggle cycles System → Light → Dark → System.
    assert_eq!(ThemeSetting::System.next(), ThemeSetting::Light);
    assert_eq!(ThemeSetting::Light.next(), ThemeSetting::Dark);
    assert_eq!(ThemeSetting::Dark.next(), ThemeSetting::System);

    // System maps to Slint's `unknown` so the style follows the OS scheme;
    // Light/Dark pin one.
    assert_eq!(color_scheme_for(ThemeSetting::System), ColorScheme::Unknown);
    assert_eq!(color_scheme_for(ThemeSetting::Light), ColorScheme::Light);
    assert_eq!(color_scheme_for(ThemeSetting::Dark), ColorScheme::Dark);

    assert_eq!(theme_label(ThemeSetting::System), "Appearance: System");
    assert_eq!(theme_label(ThemeSetting::Light), "Appearance: Light");
    assert_eq!(theme_label(ThemeSetting::Dark), "Appearance: Dark");
}

#[test]
fn session_rows_sort_by_the_shared_list_order_and_mark_the_attached_one() {
    // Deliberately out of order; `cmp_for_list` puts pinned first, then the
    // most recently modified, then the highest id.
    let sessions = vec![
        session(7, Some("older"), 100, false),
        session(9, None, 300, false),
        session(3, Some("pinned"), 50, true),
    ];

    let rows = session_rows(&sessions, Some(9));

    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["3", "9", "7"]
    );
    assert_eq!(rows[0].title, "pinned");
    // A missing title gets a readable fallback naming the session.
    assert_eq!(rows[1].title, "Session #9");
    // Only the attached session is flagged.
    assert_eq!(
        rows.iter().map(|row| row.attached).collect::<Vec<_>>(),
        vec![false, true, false]
    );
}

#[test]
fn session_rows_of_an_empty_list_is_empty() {
    assert_eq!(session_rows(&[], None), Vec::new());
}
