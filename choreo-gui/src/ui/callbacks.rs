//! The window's callbacks: each one mutates the `AppState` on the UI thread and
//! re-projects what that mutation can show.
//!
//! Every handler is built by [`on_ui`] / [`on_ui_text`], which do the three
//! things a handler must never forget: borrow the [`Ui`] without panicking,
//! run the mutation, and re-project the window. Spelling all three out per
//! callback means eighteen copies that drift — one handler that forgets to
//! re-project is a silently stale window.
//!
//! The re-projection level is a parameter rather than always "everything"
//! because a full projection rebuilds the transcript model — the text-edit
//! callbacks fire on every keystroke, and the value they write is already on
//! screen through the edited property's two-way `<=>` binding.

use super::slint_ui::MainWindow;
use super::{Reproject, Ui, borrow_ui};
use crate::client::{send_client_message, submit_input};
use choreo_proto::ClientMessageType;
use slint::SharedString;
use std::cell::RefCell;
use std::rc::Rc;

/// Wire every Slint callback to its `AppState` mutation.
///
/// The handlers capture the `Rc<RefCell<Ui>>` the UI thread owns (never a
/// strong `MainWindow`, which the window itself would hold through these
/// handlers).
pub(super) fn wire(window: &MainWindow, ui: &Rc<RefCell<Ui>>) {
    // ── Toolbar ─────────────────────────────────────────────────────────
    window.on_ping(on_ui(ui, Reproject::All, |ui| {
        let daemon = ui.daemon.clone();
        send_client_message(&mut ui.state, daemon, ClientMessageType::Ping);
    }));
    window.on_models(on_ui(ui, Reproject::All, |ui| {
        let daemon = ui.daemon.clone();
        send_client_message(
            &mut ui.state,
            daemon,
            ClientMessageType::ListModels { account: None },
        );
    }));
    window.on_open_setup(on_ui(ui, Reproject::Setup, |ui| {
        ui.state.setup.open_popup();
    }));
    window.on_cancel(on_ui(ui, Reproject::All, |ui| {
        let request_id_text = ui.state.pending_cancel.trim().to_string();
        if request_id_text.is_empty() {
            ui.state
                .status_texts
                .push("[client] enter a request id to cancel".to_string());
            return;
        }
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
    }));
    window.on_cancel_id_edited(on_ui_text(ui, Reproject::None, |ui, value| {
        ui.state.pending_cancel = value.to_string();
    }));
    window.on_toggle_on_device_tools(on_ui(ui, Reproject::All, |ui| {
        super::toggle_on_device_tools(&mut ui.state);
    }));
    window.on_cycle_theme(on_ui(ui, Reproject::All, |ui| {
        ui.cycle_theme();
    }));

    // ── Sidebar ─────────────────────────────────────────────────────────
    // A sidebar row click attaches this client to that session; the daemon's
    // SessionAttached / SessionState reply drains back and re-projects.
    window.on_session_picked(on_ui_text(ui, Reproject::None, |ui, id| {
        let Ok(session_id) = id.parse::<u64>() else {
            return;
        };
        if let Some(handle) = ui.daemon.clone() {
            handle.send(ClientMessageType::AttachSession { session_id });
        }
    }));

    // ── Composer ────────────────────────────────────────────────────────
    window.on_composer_edited(on_ui_text(ui, Reproject::None, |ui, value| {
        ui.state.input = value.to_string();
    }));
    window.on_send(on_ui(ui, Reproject::All, |ui| {
        let daemon = ui.daemon.clone();
        submit_input(&mut ui.state, daemon);
    }));

    // ── Setup dialog ────────────────────────────────────────────────────
    window.on_setup_close(on_ui(ui, Reproject::Setup, |ui| {
        ui.state.setup.close_popup();
    }));
    window.on_setup_provider_edited(on_ui_text(ui, Reproject::None, |ui, value| {
        ui.state.setup.form.provider = value.to_string();
    }));
    window.on_setup_provider_picked(on_ui_text(ui, Reproject::Setup, |ui, slug| {
        ui.state.setup.pick_provider(slug);
    }));
    window.on_setup_account_name_edited(on_ui_text(ui, Reproject::None, |ui, value| {
        ui.state.setup.form.account_name = value.to_string();
    }));
    window.on_setup_api_key_edited(on_ui_text(ui, Reproject::None, |ui, value| {
        ui.state.setup.form.api_key = value.to_string();
    }));
    window.on_setup_save_key(on_ui(ui, Reproject::Setup, |ui| {
        let handle = ui.daemon.clone();
        crate::onboarding::submit_setup_form(&mut ui.state, handle.as_ref());
    }));
    // Selecting an account or a model only sends; the daemon's confirmation
    // arrives as a `UiEvent`, and the drain that applies it re-projects.
    window.on_setup_account_picked(on_ui_text(ui, Reproject::None, |ui, id| {
        crate::onboarding::select_account(ui.daemon.as_ref(), id);
    }));
    window.on_setup_model_filter_edited(on_ui_text(ui, Reproject::Setup, |ui, value| {
        ui.state.setup.form.model_filter = value.to_string();
    }));
    window.on_setup_model_picked(on_ui_text(ui, Reproject::None, |ui, model| {
        crate::onboarding::select_model(ui.daemon.as_ref(), model);
    }));
    window.on_setup_load_models(on_ui(ui, Reproject::None, |ui| {
        if let Some(handle) = ui.daemon.clone() {
            crate::onboarding::request_models(&mut ui.state, &handle);
        }
    }));
}

/// Build a no-argument Slint callback handler: borrow the [`Ui`], run `f`, then
/// re-project as asked.
fn on_ui<F>(ui: &Rc<RefCell<Ui>>, reproject: Reproject, f: F) -> impl Fn() + 'static
where
    F: Fn(&mut Ui) + 'static,
{
    let ui = Rc::clone(ui);
    move || {
        let Some(mut ui) = borrow_ui(&ui) else {
            return;
        };
        f(&mut ui);
        ui.reproject(reproject);
    }
}

/// [`on_ui`] for a callback that takes a string (every `edited(...)` and
/// `...-picked(...)` handler).
fn on_ui_text<F>(
    ui: &Rc<RefCell<Ui>>,
    reproject: Reproject,
    f: F,
) -> impl Fn(SharedString) + 'static
where
    F: Fn(&mut Ui, &str) + 'static,
{
    let ui = Rc::clone(ui);
    move |value: SharedString| {
        let Some(mut ui) = borrow_ui(&ui) else {
            return;
        };
        f(&mut ui, value.as_str());
        ui.reproject(reproject);
    }
}
