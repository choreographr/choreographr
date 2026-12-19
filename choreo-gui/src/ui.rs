//! The Slint view layer: constructs the window, wires its callbacks to the
//! plain `AppState`, and projects state into the window's properties.
//!
//! Threading model: the daemon reader thread posts [`UiEvent`]s over a
//! crossbeam channel and then calls [`wake_ui`], which schedules
//! [`drain_events`] on the Slint event loop with
//! `slint::invoke_from_event_loop`. The drain is a plain `fn` item (the
//! closure handed to `invoke_from_event_loop` must be `Send + 'static`, so it
//! cannot capture the `Rc<RefCell<Ui>>` the callbacks hold); it reaches the UI
//! through the UI thread's `thread_local!` slot instead. Everything that
//! touches the window or `AppState` therefore runs on the UI thread.
//!
//! Markdown: assistant text is rendered with `slint::StyledText::from_markdown`
//! and falls back to `from_plain_text` when Slint's parser rejects a construct
//! it does not support (headings, code blocks, tables, images, raw HTML).

use crate::client::{DaemonHandle, run_client, send_client_message, submit_input};
use crate::onboarding::{SetupState, StepMark, checklist};
#[cfg(target_os = "ios")]
use crate::settings;
use crate::state::{AppState, UiEvent};
use choreo_client_core::{ConnectionMode, FEATURED_PROVIDERS, SetupProgress};
use choreo_proto::{ClientMessage, ClientMessageType, socket_path};
use slint::{ComponentHandle as _, ModelRc, SharedString, StyledText, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

/// The generated Slint items, kept in a private module so they are not
/// crate-public (and so do not need public rustdoc).
mod slint_ui {
    // The generated code is a build artifact (`OUT_DIR/app.rs`) and cannot be
    // hand-edited. It uses unwrap/indexing and other patterns the workspace's
    // deny list rejects; the Slint generator's own `#![allow(clippy::all,
    // clippy::pedantic, clippy::nursery)]` does not cover the individually
    // denied restriction lints, so the module carries the suppression itself.
    #![allow(clippy::allow_attributes)]
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::panic_in_result_fn,
        clippy::unreachable,
        clippy::unimplemented,
        clippy::todo,
        clippy::exit,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::unchecked_time_subtraction
    )]
    slint::include_modules!();
}

use slint_ui::{AccountRow, MainWindow, TranscriptRow};

/// The transcript row kinds, one per source rendered in [`transcript_rows`].
const KIND_TURN_HEADER: i32 = 0;
const KIND_UNDONE: i32 = 1;
const KIND_USER: i32 = 2;
const KIND_REASONING: i32 = 3;
const KIND_ASSISTANT: i32 = 4;
const KIND_TOOL_CALL: i32 = 5;
const KIND_TOOL_RESULT: i32 = 6;
const KIND_IMAGE: i32 = 7;
const KIND_ERROR: i32 = 8;
const KIND_STATUS: i32 = 9;

thread_local! {
    /// The UI-thread handle [`drain_events`] reaches from an
    /// `invoke_from_event_loop` closure (which cannot capture it directly).
    static UI: RefCell<Option<Rc<RefCell<Ui>>>> = const { RefCell::new(None) };
}

/// The UI-thread-owned state shared by the callbacks and the event drain.
struct Ui {
    /// A weak handle: callbacks capture `Rc<RefCell<Ui>>`, so a strong
    /// `MainWindow` here would close a reference cycle.
    window: slint::Weak<MainWindow>,
    state: AppState,
    daemon: Option<DaemonHandle>,
    rx: crossbeam_channel::Receiver<UiEvent>,
    /// The model instance the window's `rows` property points at; `sync`
    /// replaces its contents in place (`VecModel::set_vec`).
    rows: Rc<VecModel<TranscriptRow>>,
}

/// Schedule a UI drain on the Slint event loop.
///
/// Called by the daemon reader thread after every send to the UI-event
/// channel. `drain_events` is a plain `fn` item, which is what makes it
/// `Send + 'static` for `invoke_from_event_loop`.
pub(crate) fn wake_ui() {
    if let Err(error) = slint::invoke_from_event_loop(drain_events) {
        tracing::trace!(%error, "could not schedule UI drain on the Slint event loop");
    }
}

/// Runs on the UI thread: apply every queued daemon event and re-project.
fn drain_events() {
    UI.with(|cell| {
        let Some(ui) = cell.borrow().clone() else {
            return;
        };
        let mut ui = ui.borrow_mut();
        ui.drain();
    });
}

impl Ui {
    /// Apply every queued [`UiEvent`] in the same way the old async loop did,
    /// then refresh the window once.
    fn drain(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Daemon(message) => {
                    // The message is fully applied (state + any reply send);
                    // the apply path cannot fail.
                    crate::client::apply_daemon_message(
                        &mut self.state,
                        message,
                        self.daemon.clone(),
                    );
                }
                UiEvent::ReaderClosed => {
                    self.state
                        .status_texts
                        .push("daemon connection closed".to_string());
                }
                UiEvent::ReaderFailed(error) => {
                    self.state
                        .status_texts
                        .push(format!("[client] connection error: {error}"));
                }
            }
        }
        self.sync();
    }

    /// Project `AppState` onto the window's properties and models.
    fn sync(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };

        self.rows.set_vec(transcript_rows(&self.state));
        window.set_cancel_id(self.state.pending_cancel.clone().into());
        window.set_composer_text(self.state.input.clone().into());
        window.set_on_device_tools_text(on_device_tools_text().into());
        window.set_show_on_device_tools(cfg!(target_os = "ios"));

        let setup = &self.state.setup;
        window.set_setup_visible(setup.popup_visible(
            self.state.attached_session_id,
            self.state.session_view.turns.is_empty(),
        ));

        let progress = setup.progress();
        let [(label0, active0), (label1, active1), (label2, active2)] =
            step_presentations(progress);
        window.set_step0_label(label0.into());
        window.set_step0_active(active0);
        window.set_step1_label(label1.into());
        window.set_step1_active(active1);
        window.set_step2_label(label2.into());
        window.set_step2_active(active2);
        window.set_setup_complete(progress.is_complete());

        window.set_featured_providers(string_model(
            FEATURED_PROVIDERS
                .iter()
                .map(|slug| (*slug).to_string())
                .collect(),
        ));
        window.set_setup_provider(setup.form.provider.clone().into());
        window.set_setup_account_name(setup.form.account_name.clone().into());
        window.set_setup_api_key(setup.form.api_key.clone().into());
        window.set_setup_form_error(setup.form.error.clone().unwrap_or_default().into());
        window.set_keyed_accounts(Rc::new(VecModel::from(account_rows(setup))).into());

        window.set_models_loaded(!setup.models.is_empty());
        window.set_setup_model_filter(setup.form.model_filter.clone().into());
        let (shown, hidden) = setup.visible_models();
        window.set_shown_models(string_model(
            shown.into_iter().map(str::to_string).collect(),
        ));
        window.set_hidden_models_hint(hidden_models_hint(hidden).into());
    }
}

/// Create the window, connect to the daemon, and run the Slint event loop.
///
/// Window-creation and event-loop errors are logged and the function returns
/// without panicking — the GUI has no crash surface for a failed launch.
pub(crate) fn run() {
    let window = match MainWindow::new() {
        Ok(window) => window,
        Err(error) => {
            tracing::error!(%error, "failed to create the Slint main window");
            return;
        }
    };

    // Read the global connection mode set from the CLI args in `main`.
    let mode = crate::CONNECTION_MODE.get().cloned().unwrap_or_default();
    let display_path = match crate::CONNECTION_MODE.get() {
        Some(ConnectionMode::UnixSocket(path)) => path.clone(),
        Some(ConnectionMode::Tcp { addr, .. }) => addr.clone(),
        // Pinned mode also dials an address — display it exactly like the
        // explicit-key Tcp variant (the pin itself is not secret).
        Some(ConnectionMode::TcpPinned(addr)) => addr.clone(),
        // In-process (embedded daemon, iOS): no dial address; show the
        // stable user-visible label for the local trust domain.
        Some(ConnectionMode::InProcess { .. }) => "embedded daemon".to_string(),
        None => socket_path(),
    };
    let mut state = AppState::new(&display_path);

    let (client_tx, client_rx) = crossbeam_channel::unbounded::<ClientMessage>();
    let (ui_tx, ui_rx) = crossbeam_channel::unbounded::<UiEvent>();
    // The handle owns the pending table, so every connect-time request below
    // allocates its id through the same single path the UI uses.
    let handle = DaemonHandle::new(client_tx);
    handle.send(ClientMessageType::ListSessions);
    // The GUI keeps its session list live via daemon push broadcasts
    // (SessionCreated / SessionStatusChanged / SessionDeleted). The daemon
    // does not auto-register TCP clients as summary subscribers, so the GUI
    // opts in explicitly at connect — same as the TUI does on the Unix path.
    handle.send(ClientMessageType::SubscribeSessionsSummary);
    // Connect-time keystore bootstrap. The GUI does not subscribe to the
    // all-activity bus, so it never receives the daemon's authoritative
    // `Keystore` status push; it drives the keystore itself. If a stored/legacy
    // key resolves, unlock with it; otherwise PROBE with a freshly minted
    // `BindKeystore` — an UNBOUND daemon adopts it (replies `Bound`, now
    // unlocked), a BOUND daemon rejects the mismatch (verify-only, no
    // overwrite) and stays locked until the real key is supplied. The probe
    // key is recorded into known_servers PRE-SEND by `bind_fresh_daemon`, so a
    // lost confirmation cannot orphan it.
    let keystore_addr = crate::client::connection_addr();
    match choreo_client_core::try_auto_unlock_key(&keystore_addr) {
        Some(private_key) => {
            handle.send(ClientMessageType::Unlock { private_key });
        }
        None => match choreo_client_core::bind_fresh_daemon(&keystore_addr) {
            Ok((_key, msg)) => {
                handle.send(msg);
            }
            Err(e) => tracing::warn!(%e, "connect-time keystore bind probe failed"),
        },
    }
    // Fetch the account list for the setup popup once the connection is up.
    // The request is quiet (its reply feeds the popup, not the history).
    crate::onboarding::request_accounts(&mut state, &handle);

    let rows = Rc::new(VecModel::<TranscriptRow>::from(Vec::new()));
    window.set_rows(rows.clone().into());

    let ui = Rc::new(RefCell::new(Ui {
        window: window.as_weak(),
        state,
        daemon: Some(handle),
        rx: ui_rx,
        rows,
    }));

    UI.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&ui));
    });

    wire_callbacks(&window, &ui);

    // Spawn the blocking daemon reader thread. It posts events to the UI
    // channel and wakes the event loop; a returned error or a panic is
    // surfaced as a `ReaderFailed` status line.
    std::thread::spawn(move || {
        let error_tx = ui_tx.clone();
        let panic_fallback = ui_tx.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            if let Err(error) = run_client(mode, client_rx, ui_tx) {
                if let Err(e) = error_tx.send(UiEvent::ReaderFailed(error.to_string())) {
                    tracing::error!("failed to send ReaderFailed: {e}");
                }
                wake_ui();
            }
        }));
        if result.is_err() {
            if let Err(e) = panic_fallback.send(UiEvent::ReaderFailed(
                "client reader task panicked".to_string(),
            )) {
                tracing::error!("failed to send panic notification: {e}");
            }
            wake_ui();
        }
    });

    ui.borrow().sync();

    if let Err(error) = window.run() {
        tracing::error!(%error, "Slint event loop exited with an error");
    }
}

/// Wire every Slint callback to its `AppState` mutation, then re-project.
///
/// Each closure captures the `Rc<RefCell<Ui>>` the UI thread owns (never a
/// strong `MainWindow`, which the window itself would hold through these
/// handlers).
fn wire_callbacks(window: &MainWindow, ui: &Rc<RefCell<Ui>>) {
    {
        let ui = Rc::clone(ui);
        window.on_ping(move || {
            let mut ui = ui.borrow_mut();
            let daemon = ui.daemon.clone();
            send_client_message(&mut ui.state, daemon, ClientMessageType::Ping);
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_models(move || {
            let mut ui = ui.borrow_mut();
            let daemon = ui.daemon.clone();
            send_client_message(
                &mut ui.state,
                daemon,
                ClientMessageType::ListModels { account: None },
            );
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_open_setup(move || {
            let mut ui = ui.borrow_mut();
            ui.state.setup.open_popup();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_cancel(move || {
            let mut ui = ui.borrow_mut();
            let request_id_text = ui.state.pending_cancel.trim().to_string();
            if request_id_text.is_empty() {
                ui.state
                    .status_texts
                    .push("[client] enter a request id to cancel".to_string());
            } else {
                match request_id_text.parse::<u64>() {
                    Ok(stream_id) => {
                        let daemon = ui.daemon.clone();
                        send_client_message(
                            &mut ui.state,
                            daemon,
                            ClientMessageType::Cancel { stream_id },
                        );
                        ui.state.pending_cancel.clear();
                    }
                    Err(_) => ui
                        .state
                        .status_texts
                        .push(format!("invalid request id: {request_id_text}")),
                }
            }
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_cancel_id_edited(move |value| {
            let mut ui = ui.borrow_mut();
            ui.state.pending_cancel = value.to_string();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_toggle_on_device_tools(move || {
            let mut ui = ui.borrow_mut();
            toggle_on_device_tools(&mut ui.state);
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_composer_edited(move |text| {
            let mut ui = ui.borrow_mut();
            ui.state.input = text.to_string();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_send(move || {
            let mut ui = ui.borrow_mut();
            let daemon = ui.daemon.clone();
            submit_input(&mut ui.state, daemon);
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_close(move || {
            let mut ui = ui.borrow_mut();
            ui.state.setup.close_popup();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_provider_edited(move |value| {
            let mut ui = ui.borrow_mut();
            ui.state.setup.form.provider = value.to_string();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_provider_picked(move |slug| {
            let mut ui = ui.borrow_mut();
            ui.state.setup.pick_provider(slug.as_str());
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_account_name_edited(move |value| {
            let mut ui = ui.borrow_mut();
            ui.state.setup.form.account_name = value.to_string();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_api_key_edited(move |value| {
            let mut ui = ui.borrow_mut();
            ui.state.setup.form.api_key = value.to_string();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_save_key(move || {
            let mut ui = ui.borrow_mut();
            let handle = ui.daemon.clone();
            crate::onboarding::submit_setup_form(&mut ui.state, handle.as_ref());
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_account_picked(move |id| {
            let ui = ui.borrow();
            crate::onboarding::select_account(ui.daemon.as_ref(), id.as_str());
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_model_filter_edited(move |value| {
            let mut ui = ui.borrow_mut();
            ui.state.setup.form.model_filter = value.to_string();
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_model_picked(move |model| {
            let ui = ui.borrow();
            crate::onboarding::select_model(ui.daemon.as_ref(), model.as_str());
            ui.sync();
        });
    }
    {
        let ui = Rc::clone(ui);
        window.on_setup_load_models(move || {
            let mut ui = ui.borrow_mut();
            if let Some(handle) = ui.daemon.clone() {
                crate::onboarding::request_models(&mut ui.state, &handle);
            }
            ui.sync();
        });
    }
}

/// The iOS toolbar toggle's label; empty where the toggle is hidden.
#[cfg(target_os = "ios")]
fn on_device_tools_text() -> String {
    let label = if settings::on_device_tools_cached() {
        "ON"
    } else {
        "OFF"
    };
    format!("On-device tools: {label} (next app start)")
}

#[cfg(not(target_os = "ios"))]
fn on_device_tools_text() -> String {
    String::new()
}

/// Flip the persisted on-device tools setting (iOS only; a no-op elsewhere —
/// the Swift bridge exists only there).
#[cfg(target_os = "ios")]
fn toggle_on_device_tools(state: &mut AppState) {
    match settings::toggle_on_device_tools() {
        Ok(enabled) => {
            let verb = if enabled { "enabled" } else { "disabled" };
            state.status_texts.push(format!(
                "[settings] on-device tools {verb} — takes effect after restarting the app"
            ));
        }
        Err(error) => {
            tracing::warn!(error = %error, "on-device tools toggle persist failed");
            state.status_texts.push(format!(
                "[settings] could not save on-device tools setting: {error}"
            ));
        }
    }
}

#[cfg(not(target_os = "ios"))]
fn toggle_on_device_tools(_state: &mut AppState) {}

/// Build one plain-text transcript row.
fn plain_row(kind: i32, label: &str, body: &str) -> TranscriptRow {
    TranscriptRow {
        kind,
        label: label.into(),
        body: StyledText::from_plain_text(body),
    }
}

/// Render assistant markdown, falling back to plain text when Slint's markdown
/// parser rejects a construct it does not support (headings, code blocks,
/// tables, images, raw HTML, …) so the content stays visible.
fn markdown_body(raw: &str) -> StyledText {
    StyledText::from_markdown(raw).unwrap_or_else(|_| StyledText::from_plain_text(raw))
}

/// Project `AppState` into the transcript rows in render order: every status
/// line first, then each turn (ascending turn id) with its header and each
/// populated part.
fn transcript_rows(state: &AppState) -> Vec<TranscriptRow> {
    let mut rows = Vec::new();
    for text in &state.status_texts {
        rows.push(plain_row(KIND_STATUS, "", text));
    }
    for (&turn_id, turn) in &state.session_view.turns {
        rows.push(plain_row(KIND_TURN_HEADER, "", &format!("Turn #{turn_id}")));
        if turn.undone {
            rows.push(plain_row(KIND_UNDONE, "", "[undone]"));
        }
        if let Some(text) = &turn.user_text {
            rows.push(plain_row(KIND_USER, "user", text));
        }
        if let Some(reasoning) = &turn.assistant_reasoning {
            rows.push(plain_row(KIND_REASONING, "reasoning", reasoning));
        }
        if let Some(text) = &turn.assistant_text {
            rows.push(TranscriptRow {
                kind: KIND_ASSISTANT,
                label: "assistant".into(),
                body: markdown_body(text),
            });
        }
        for tool_call in &turn.tool_calls {
            rows.push(plain_row(
                KIND_TOOL_CALL,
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
            rows.push(plain_row(KIND_TOOL_RESULT, label, &content));
        }
        for image in &turn.displayed_images {
            rows.push(plain_row(
                KIND_IMAGE,
                "image",
                &format!(
                    "[displayed image: {} ({}x{})]",
                    image.metadata.mime_type, image.metadata.width, image.metadata.height
                ),
            ));
        }
        if let Some(error) = &turn.error {
            rows.push(plain_row(KIND_ERROR, "error", error));
        }
    }
    rows
}

/// The three checklist rows as `(label, is_active)`: `label` is the marker,
/// the number and the step text (`"✓ 1. Add an AI provider account…"`), and
/// `is_active` is true only for the step to do now (`StepMark::Next`).
fn step_presentations(progress: SetupProgress) -> [(String, bool); 3] {
    let mut number = 0;
    checklist(progress).map(|(label, mark)| {
        number += 1;
        let marker = match mark {
            StepMark::Done => '✓',
            StepMark::Next => '→',
            StepMark::Pending => '○',
        };
        (
            format!("{marker} {number}. {label}"),
            mark == StepMark::Next,
        )
    })
}

/// The "and N more" model-list hint; empty when nothing was hidden.
fn hidden_models_hint(hidden: usize) -> String {
    if hidden > 0 {
        format!("{hidden} more — type to narrow the list")
    } else {
        String::new()
    }
}

/// The keyed accounts the setup dialog's second step offers, each labelled
/// `name (provider)`.
fn account_rows(setup: &SetupState) -> Vec<AccountRow> {
    setup
        .keyed_accounts()
        .map(|account| AccountRow {
            id: account.name.clone().into(),
            label: format!("{} ({})", account.name, account.provider).into(),
        })
        .collect()
}

/// Build a `[string]` model from owned strings.
fn string_model(values: Vec<String>) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        values
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use choreo_proto::{
        AccountInfo, AssistantToolCallRecord, DisplayedImageRecord, ImageMetadata, TimestampMs,
        ToolResultRecord, Turn,
    };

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

    #[test]
    fn transcript_rows_keep_status_first_then_turns_in_order() {
        let mut state = AppState::new("/tmp/choreographr.sock");
        state.status_texts.push("second status".to_string());
        state.session_view.turns.insert(1, stub_turn());
        state.session_view.turns.insert(2, stub_turn());

        let rows = transcript_rows(&state);
        // One seeded "Connected to …" status + the pushed status, then a
        // header for each of the two turns (ascending id).
        assert_eq!(rows.len(), 2 + 2);
        assert_eq!(rows[0].kind, KIND_STATUS);
        assert_eq!(rows[0].label, "");
        assert_eq!(
            rows[0].body,
            StyledText::from_plain_text(&format!(
                "Connected to Choreographr at {}",
                "/tmp/choreographr.sock"
            ))
        );
        assert_eq!(rows[1].kind, KIND_STATUS);
        assert_eq!(rows[2].kind, KIND_TURN_HEADER);
        assert_eq!(rows[2].body, StyledText::from_plain_text("Turn #1"));
        assert_eq!(rows[3].kind, KIND_TURN_HEADER);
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

        let rows = transcript_rows(&state);
        let kinds: Vec<i32> = rows.iter().map(|row| row.kind).collect();
        assert_eq!(
            kinds,
            vec![
                KIND_TURN_HEADER,
                KIND_UNDONE,
                KIND_USER,
                KIND_REASONING,
                KIND_ASSISTANT,
                KIND_TOOL_CALL,
                KIND_TOOL_RESULT,
                KIND_TOOL_RESULT,
                KIND_IMAGE,
                KIND_ERROR,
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
    fn assistant_markdown_falls_back_to_plain_when_unsupported() {
        // A construct Slint's markdown parser rejects (a heading) comes back
        // as plain text, keeping the raw string visible.
        let heading = "# Title";
        assert!(StyledText::from_markdown(heading).is_err());
        assert_eq!(markdown_body(heading), StyledText::from_plain_text(heading));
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
}
