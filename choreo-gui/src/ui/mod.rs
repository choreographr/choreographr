//! The Slint view layer: constructs the window, wires its callbacks to the
//! plain `AppState`, and projects state into the window's properties.
//!
//! Module layout: this file owns the window, the UI-thread state ([`Ui`]) and
//! the event plumbing that reaches it from the daemon reader thread;
//! [`callbacks`] holds the callback wiring and [`projection`] the pure
//! `AppState` → view-data functions (the only layer testable without a
//! renderer).
//!
//! Threading model: the daemon reader thread posts [`UiEvent`]s over a
//! crossbeam channel and then calls [`wake_ui`], which schedules
//! [`drain_events`] on the Slint event loop with `slint::invoke_from_event_loop`.
//! The drain is a plain `fn` item (the closure handed to
//! `invoke_from_event_loop` must be `Send + 'static`, so it cannot capture the
//! `Rc<RefCell<Ui>>` the callbacks hold); it reaches the UI through the UI
//! thread's `thread_local!` slot instead. Everything that touches the window or
//! `AppState` therefore runs on the UI thread.

mod callbacks;
mod projection;
#[cfg(test)]
mod tests;

use crate::client::{DaemonHandle, apply_daemon_message, run_client};
use crate::settings::ThemeSetting;
use crate::state::{AppState, UiEvent};
use choreo_client_core::ConnectionMode;
use slint::{ComponentHandle as _, ModelRc, VecModel};
use std::cell::{RefCell, RefMut};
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

use projection::MarkdownCache;
use slint_ui::{MainWindow, SessionRow, TranscriptRow};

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
    /// The sidebar's session rows, same in-place-replace pattern.
    sessions: Rc<VecModel<SessionRow>>,
    /// The last markdown rendering per turn, so a re-projection only re-parses
    /// the turn whose text changed (see [`MarkdownCache`]).
    markdown: MarkdownCache,
    /// The persisted appearance preference (System follows the OS; Light/Dark
    /// pin a scheme). Mirrors `gui-settings.toml`; the window's re-exposed
    /// `color-scheme` property carries the applied value to the style.
    theme: ThemeSetting,
}

/// What a callback re-projects after it mutates the state.
///
/// A full projection rebuilds the transcript model, so each callback asks only
/// for what its mutation can show: the text-edit callbacks' value is already on
/// screen through the two-way `<=>` binding of the property they edit, so they
/// re-project nothing at all.
#[derive(Clone, Copy)]
enum Reproject {
    /// The whole window: the transcript, the shell and the setup dialog.
    All,
    /// The setup dialog only; the transcript is untouched.
    Setup,
    /// Nothing — the mutation is a plain field write the edited property's
    /// two-way binding already reflects.
    None,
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
        if let Some(mut ui) = borrow_ui(&ui) {
            ui.drain();
        }
    });
}

/// Borrow the UI state for one callback.
///
/// `try_borrow_mut` rather than `borrow_mut`: a Slint handler that fires while
/// the state is already borrowed (a property set that synchronously invokes
/// another callback) would otherwise panic the process. Dropping the re-entrant
/// callback is the right failure — the state is mid-mutation, so the work it
/// would do is already in flight on the outer borrow.
fn borrow_ui(ui: &Rc<RefCell<Ui>>) -> Option<RefMut<'_, Ui>> {
    if let Ok(ui) = ui.try_borrow_mut() {
        Some(ui)
    } else {
        tracing::error!("re-entrant UI borrow — dropping the callback");
        None
    }
}

impl Ui {
    /// Apply every queued [`UiEvent`] — a daemon message, a reader that
    /// closed, a reader that failed — then re-project the window once.
    fn drain(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Daemon(message) => {
                    // The message is fully applied (state + any reply send);
                    // the apply path cannot fail.
                    apply_daemon_message(&mut self.state, message, self.daemon.clone());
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

    /// Re-project what a callback's mutation asks for.
    fn reproject(&mut self, what: Reproject) {
        match what {
            Reproject::All => self.sync(),
            Reproject::Setup => self.sync_setup(),
            Reproject::None => {}
        }
    }

    /// Cycle the appearance preference (System → Light → Dark), persist it, and
    /// apply it to the live window. The file is the source of truth: adopt the
    /// new preference only after the write succeeds, so a failed persist leaves
    /// the window matching what survives on disk.
    fn cycle_theme(&mut self) {
        let next = self.theme.next();
        // LOAD-modify-persist preserves the other settings (on_device_tools).
        let mut settings = crate::settings::load();
        settings.theme = next;
        match settings.persist() {
            Ok(()) => {
                self.theme = next;
                if let Some(window) = self.window.upgrade() {
                    window.set_color_scheme(color_scheme_for(next));
                }
                tracing::info!(theme = ?next, "gui appearance preference updated");
            }
            Err(error) => {
                tracing::warn!(%error, "could not persist gui appearance preference");
                self.state.status_texts.push(format!(
                    "[settings] could not save appearance preference: {error}"
                ));
            }
        }
    }

    /// Project `AppState` onto every window property and model.
    fn sync(&mut self) {
        self.sync_transcript();
        self.sync_sessions();
        self.sync_shell();
        self.sync_setup();
    }

    /// Rebuild the transcript row model.
    ///
    /// Split out of [`Self::sync`] because it is the expensive half: a full
    /// rebuild resets the `VecModel`, so the `ListView` re-creates its delegates.
    /// Only the mutations that can change a row (a daemon event, a status line)
    /// take this path.
    fn sync_transcript(&mut self) {
        let rows = projection::transcript_rows(&self.state, &mut self.markdown);
        self.rows.set_vec(rows);
    }

    /// Rebuild the sidebar's session rows from `AppState`.
    fn sync_sessions(&mut self) {
        let rows = projection::session_rows(&self.state.sessions, self.state.attached_session_id);
        self.sessions.set_vec(rows);
    }

    /// Project the toolbar and composer: the two-way bound text properties plus
    /// the iOS-only on-device tools toggle.
    fn sync_shell(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.set_cancel_id(self.state.pending_cancel.clone().into());
        window.set_composer_text(self.state.input.clone().into());
        window.set_on_device_tools_text(on_device_tools_text().into());
        window.set_theme_text(theme_label(self.theme).into());
    }

    /// Project the first-run setup dialog.
    fn sync_setup(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let setup = &self.state.setup;

        window.set_setup_visible(setup.popup_visible(
            self.state.attached_session_id,
            self.state.session_view.turns.is_empty(),
        ));

        let progress = setup.progress();
        let [(label0, active0), (label1, active1), (label2, active2)] =
            projection::step_presentations(progress);
        window.set_step0_label(label0.into());
        window.set_step0_active(active0);
        window.set_step1_label(label1.into());
        window.set_step1_active(active1);
        window.set_step2_label(label2.into());
        window.set_step2_active(active2);
        window.set_setup_complete(progress.is_complete());

        window.set_setup_provider(setup.form.provider.clone().into());
        window.set_setup_account_name(setup.form.account_name.clone().into());
        window.set_setup_api_key(setup.form.api_key.clone().into());
        window.set_setup_form_error(setup.form.error.clone().unwrap_or_default().into());
        window.set_keyed_accounts(Rc::new(VecModel::from(projection::account_rows(setup))).into());

        window.set_models_loaded(!setup.models.is_empty());
        window.set_setup_model_filter(setup.form.model_filter.clone().into());
        let (shown, hidden) = setup.visible_models();
        window.set_shown_models(projection::string_model(
            shown.into_iter().map(str::to_string).collect(),
        ));
        window.set_hidden_models_hint(projection::hidden_models_hint(hidden).into());
    }
}

/// The address this connection dials, as the user-visible "Connected to …"
/// label.
fn display_path_for(mode: &ConnectionMode) -> String {
    match mode {
        ConnectionMode::UnixSocket(path) => path.clone(),
        ConnectionMode::Tcp { addr, .. } => addr.clone(),
        // Pinned mode also dials an address — display it exactly like the
        // explicit-key Tcp variant (the pin itself is not secret).
        ConnectionMode::TcpPinned(addr) => addr.clone(),
        // In-process (embedded daemon, iOS): no dial address; show the
        // stable user-visible label for the local trust domain (see
        // client.rs's `connection_addr`, which keys the keystore under the
        // distinct "embedded" string so an embedded daemon can never collide
        // with a real unix daemon's binding under socket_path()).
        ConnectionMode::InProcess { .. } => "embedded daemon".to_string(),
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

    // Read the global connection mode set from the CLI args in `main`, and
    // derive the status label from the same value the transport dials.
    let mode = crate::CONNECTION_MODE.get().cloned().unwrap_or_default();
    let mut state = AppState::new(&display_path_for(&mode));

    let (client_tx, client_rx) = crossbeam_channel::unbounded::<choreo_proto::ClientMessage>();
    let (ui_tx, ui_rx) = crossbeam_channel::unbounded::<UiEvent>();
    // The handle owns the pending table, so every connect-time request below
    // allocates its id through the same single path the UI uses.
    let handle = DaemonHandle::new(client_tx);
    handle.send(choreo_proto::ClientMessageType::ListSessions);
    // The GUI keeps its session list live via daemon push broadcasts
    // (SessionCreated / SessionStatusChanged / SessionDeleted). The daemon
    // does not auto-register TCP clients as summary subscribers, so the GUI
    // opts in explicitly at connect — same as the TUI does on the Unix path.
    handle.send(choreo_proto::ClientMessageType::SubscribeSessionsSummary);
    // The address that keys this daemon's unlock key in known_servers; derived
    // once so the migration check, the auto-unlock lookup, and the confirm-time
    // record all use the same address.
    let keystore_addr = crate::client::connection_addr();
    // One-time unlock-key migration for the default-socket-path change: the
    // key is stored under the socket path, so a key recorded under the legacy
    // default path is re-addressed here before the auto-unlock lookup below.
    // The helper skips the migration for a non-unix dial (TCP, embedded).
    match choreo_client_core::migrate_legacy_unlock_key_addr(&keystore_addr) {
        Ok(true) => {
            tracing::info!("migrated known_servers unlock key to the current socket path");
        }
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, "known-servers unlock-key migration failed"),
    }
    // Connect-time keystore bootstrap. The GUI does not subscribe to the
    // all-activity bus, so it never receives the daemon's authoritative
    // `Keystore` status push; it drives the keystore itself. If a stored/legacy
    // key resolves, unlock with it; otherwise PROBE with a freshly minted
    // `BindKeystore` — an UNBOUND daemon adopts it (replies `Bound`, now
    // unlocked), a BOUND daemon rejects the mismatch (verify-only, no
    // overwrite) and stays locked until the real key is supplied. The probe
    // key is recorded into known_servers PRE-SEND by `bind_fresh_daemon`, so a
    // lost confirmation cannot orphan it.
    match choreo_client_core::prepare_auto_unlock(&keystore_addr) {
        Some(unlock) => {
            // Hold the key pending: the `Unlocked`/`Bound` reply records it
            // per-daemon (`pending_unlock_key`), so a legacy identity.pk
            // fallback is persisted only after the daemon accepts it.
            state.pending_unlock_key = Some(unlock.key);
            handle.send(unlock.message);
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
    let sessions = Rc::new(VecModel::<SessionRow>::from(Vec::new()));
    window.set_sessions(sessions.clone().into());
    // Constant for the process: the toggle only exists on iOS, and the
    // provider shortcuts are a fixed list. Both are set once here rather than
    // on every projection.
    window.set_show_on_device_tools(cfg!(target_os = "ios"));
    let featured: ModelRc<slint::SharedString> = projection::featured_providers_model();
    window.set_featured_providers(featured);

    // Apply the persisted appearance preference before the first frame: System
    // leaves the style's colour scheme `unknown` (follow the OS), Light/Dark
    // pin it. `sync_shell` keeps the toolbar label in step.
    let theme = crate::settings::load().theme;
    window.set_color_scheme(color_scheme_for(theme));

    let ui = Rc::new(RefCell::new(Ui {
        window: window.as_weak(),
        state,
        daemon: Some(handle),
        rx: ui_rx,
        rows,
        sessions,
        markdown: MarkdownCache::new(),
        theme,
    }));

    UI.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&ui));
    });

    callbacks::wire(&window, &ui);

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

    // First projection: `drain`, not `sync`, so anything the reader thread
    // queued before the event loop started is applied rather than waiting for
    // a wake that may never come (an `invoke_from_event_loop` issued before
    // the loop runs is dropped if it fails).
    if let Some(mut ui) = borrow_ui(&ui) {
        ui.drain();
    }

    if let Err(error) = window.run() {
        tracing::error!(%error, "Slint event loop exited with an error");
    }
}

/// Map the persisted appearance preference to Slint's colour-scheme enum.
/// `System` is Slint's `unknown` — "let the OS decide".
fn color_scheme_for(theme: ThemeSetting) -> slint::language::ColorScheme {
    match theme {
        ThemeSetting::System => slint::language::ColorScheme::Unknown,
        ThemeSetting::Light => slint::language::ColorScheme::Light,
        ThemeSetting::Dark => slint::language::ColorScheme::Dark,
    }
}

/// The toolbar appearance button's label for the current preference.
fn theme_label(theme: ThemeSetting) -> &'static str {
    match theme {
        ThemeSetting::System => "Appearance: System",
        ThemeSetting::Light => "Appearance: Light",
        ThemeSetting::Dark => "Appearance: Dark",
    }
}

/// The iOS toolbar toggle's label; empty where the toggle is hidden.
#[cfg(target_os = "ios")]
fn on_device_tools_text() -> String {
    let label = if crate::settings::on_device_tools_cached() {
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
fn toggle_on_device_tools(state: &mut AppState) {
    #[cfg(target_os = "ios")]
    match crate::settings::toggle_on_device_tools() {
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
    #[cfg(not(target_os = "ios"))]
    let _ = state;
}
