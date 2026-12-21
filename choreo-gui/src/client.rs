use crate::state::{AppState, UiEvent};
use choreo_client_core::{
    AutoBindAttempt, ClientError, Command, ConnectionMode, McpCommand, Pending, PendingReplies,
    attempt_keystore_auto_bind, build_add_credential_message, command_echo,
    dispatch_daemon_message, parse_input_line, record_unlock_key, resolve_private_key,
    run_daemon_connection_with_mode,
};
use choreo_proto::{
    ClientMessage, ClientMessageType, DaemonMessage, DaemonMessageType, SessionEvent,
    SessionStatus, SessionSummary, TimestampMs, socket_path,
};
use std::cell::RefCell;
use std::rc::Rc;
use zeroize::Zeroize;

/// The GUI's single outbound handle: the framed-message sender plus the
/// pending-request table that allocates the per-connection request ids.
///
/// The UI's `Ui` struct holds one of these in `daemon: Option<DaemonHandle>`;
/// every send site clones the handle out and calls [`DaemonHandle::send`],
/// which allocates the id and records the slot so the daemon's reply resolves
/// it by id (see [`PendingReplies`]). The table is plain single-threaded state
/// shared through an `Rc<RefCell<..>>` because the handle is cloned into
/// several Slint callbacks — all of which run on the one UI thread, so a
/// `RefCell` (never a lock) is the right cell. This is the GUI's only
/// id-allocation path: the connection writer forwards the already-framed
/// [`ClientMessage`] unchanged.
#[derive(Clone)]
pub(crate) struct DaemonHandle {
    tx: crossbeam_channel::Sender<ClientMessage>,
    pending: Rc<RefCell<PendingReplies>>,
}

impl DaemonHandle {
    /// Wrap a framed-message sender with a fresh (empty) pending table.
    pub(crate) fn new(tx: crossbeam_channel::Sender<ClientMessage>) -> Self {
        Self {
            tx,
            pending: Rc::new(RefCell::new(PendingReplies::new())),
        }
    }

    /// Allocate a request id, record the pending slot, frame `inner`, and send
    /// it — the one path every GUI request takes. Returns the allocated id so a
    /// caller can attach request-specific context if it needs to.
    pub(crate) fn send(&self, inner: ClientMessageType) -> u64 {
        self.pending.borrow_mut().send(&self.tx, inner)
    }

    /// Resolve the pending slot a reply's id answers (a side effect; the
    /// payload is still dispatched normally by the caller).
    pub(crate) fn resolve(&self, id: u64) -> Option<Pending> {
        self.pending.borrow_mut().resolve(id)
    }
}

// needless_pass_by_value waived: the sender is handed to the daemon
// closure for the whole connection lifetime.
#[expect(clippy::needless_pass_by_value)]
pub(crate) fn run_client(
    mode: ConnectionMode,
    client_rx: crossbeam_channel::Receiver<ClientMessage>,
    ui_tx: crossbeam_channel::Sender<UiEvent>,
) -> Result<(), ClientError> {
    let result = run_daemon_connection_with_mode(
        mode,
        |message| {
            if let Err(e) = ui_tx.send(UiEvent::Daemon(message)) {
                tracing::error!("failed to send Daemon UI event: {e}");
            }
            // Wake the Slint event loop so the queued event is drained on the
            // UI thread (the reader thread itself blocks in the transport).
            crate::ui::wake_ui();
        },
        client_rx,
        None,
    );
    if result.is_ok() {
        if let Err(e) = ui_tx.send(UiEvent::ReaderClosed) {
            tracing::warn!("failed to send ReaderClosed UI event: {e}");
        }
        crate::ui::wake_ui();
    }
    result
}

pub(crate) fn submit_input(state: &mut AppState, daemon_tx: Option<DaemonHandle>) {
    let line = state.input.trim().to_string();
    state.input.clear();
    let command = parse_input_line(&line);
    handle_shell_command(state, daemon_tx, command);
}

/// The address string used to key per-daemon unlock keys in `known_servers`:
/// the actual dial address for TCP, the unix socket path otherwise. This is
/// the same address the daemon's keystore binding is recorded against, so
/// every `Unlock`/record must use it consistently.
pub(crate) fn connection_addr() -> String {
    match crate::CONNECTION_MODE.get() {
        Some(ConnectionMode::UnixSocket(path)) => path.clone(),
        Some(ConnectionMode::Tcp { addr, .. }) => addr.clone(),
        Some(ConnectionMode::TcpPinned(addr)) => addr.clone(),
        // In-process (embedded daemon, iOS): a DISTINCT stable key string, not
        // the unix socket path — a real unix daemon's keystore binding lives
        // under socket_path(), and the embedded daemon must never collide with
        // it (different daemon, different database, different unlock keys).
        Some(ConnectionMode::InProcess { .. }) => "embedded".to_string(),
        // Unset (e.g. unit tests, or a mis-wired launcher): default to the
        // unix socket path, which is what a local default-mode connection uses.
        None => socket_path(),
    }
}

pub(crate) fn handle_shell_command(
    state: &mut AppState,
    daemon_tx: Option<DaemonHandle>,
    command: Command,
) {
    match command {
        Command::Empty => {}
        Command::InvalidCancel(value) => state
            .status_texts
            .push(format!("invalid request id: {value}")),
        Command::UnknownCommand(error) => state.status_texts.push(error),
        Command::Login { .. } => state
            .status_texts
            .push("OAuth sign-in is not available in the GUI yet".to_string()),
        Command::Send(message) => send_client_message(state, daemon_tx, message),
        Command::Unlock { method } => match resolve_private_key(&method, &connection_addr()) {
            Ok(private_key) => {
                // Hold the key until the daemon confirms the unlock, then
                // record it per-daemon (see [`record_pending_unlock_key`]).
                state.pending_unlock_key = Some(private_key.clone());
                send_client_message(state, daemon_tx, ClientMessageType::Unlock { private_key });
            }
            Err(e) => {
                state.status_texts.push(format!("[error] {e}"));
            }
        },
        Command::AddCredential {
            service,
            credential_type,
            fields,
        } => {
            // The add carries a TYPED plaintext credential and no key: the
            // daemon encrypts it to its own binding. It requires an UNLOCKED
            // keystore; a locked daemon replies `CredentialAddFailed`, which
            // the daemon-message handler surfaces.
            match build_add_credential_message(service, credential_type, fields) {
                Ok(msg) => send_client_message(state, daemon_tx, msg),
                Err(e) => state.status_texts.push(format!("[error] {e}")),
            }
        }
        Command::AclAdd { pubkey } => {
            // The daemon enforces local-only; forward like any other command
            // and surface the refusal if this GUI connection is remote.
            send_client_message(state, daemon_tx, ClientMessageType::AclAdd { pubkey });
        }
        Command::RemoveCredential { service } => {
            send_client_message(
                state,
                daemon_tx,
                ClientMessageType::RemoveCredential { service },
            );
        }
        Command::Undo => {
            send_client_message(state, daemon_tx, ClientMessageType::Undo);
        }
        Command::Redo => {
            send_client_message(state, daemon_tx, ClientMessageType::Redo);
        }
        Command::Continue => {
            if state.attached_session_id.is_some() {
                // The daemon assigns the run's stream id (reported on `Started`).
                send_client_message(state, daemon_tx, ClientMessageType::ContinueGeneration);
            } else {
                state.status_texts.push("no session attached".to_string());
            }
        }
        Command::Stop => {
            // Send Cancel with stream_id 0 (CANCEL_ALL sentinel) to stop
            // whatever request is currently active on the attached session.
            if state.attached_session_id.is_some() {
                send_client_message(state, daemon_tx, ClientMessageType::Cancel { stream_id: 0 });
            } else {
                state.status_texts.push("no session attached".to_string());
            }
        }
        Command::RefreshModels { force } => {
            state.status_texts.push(if force {
                "refreshing models… (forced)".to_string()
            } else {
                "refreshing models…".to_string()
            });
            send_client_message(state, daemon_tx, ClientMessageType::RefreshModels { force });
        }
        Command::Mcp(mcp) => match mcp {
            McpCommand::Status => {
                send_client_message(state, daemon_tx, ClientMessageType::McpStatusRequest);
            }
            McpCommand::Reconnect { slug } => {
                state
                    .status_texts
                    .push(format!("reconnecting MCP server {slug}…"));
                send_client_message(state, daemon_tx, ClientMessageType::McpReconnect { slug });
            }
            McpCommand::Reload => {
                state
                    .status_texts
                    .push("reloading MCP configuration…".to_string());
                send_client_message(state, daemon_tx, ClientMessageType::McpReload);
            }
            McpCommand::Trust => {
                state
                    .status_texts
                    .push("trusting project MCP root…".to_string());
                send_client_message(state, daemon_tx, ClientMessageType::McpTrust);
            }
            McpCommand::Untrust => {
                state
                    .status_texts
                    .push("revoking project MCP trust…".to_string());
                send_client_message(state, daemon_tx, ClientMessageType::McpUntrust);
            }
            McpCommand::TrustList => {
                send_client_message(state, daemon_tx, ClientMessageType::McpTrustList);
            }
            // Interactive sign-in is not yet wired into the GUI; the login
            // surface is a stub (see AGENTS.md).
            McpCommand::Login { .. } | McpCommand::Logout { .. } => {}
        },
        // TODO(task 3): the unified command model's local-UI variants
        // (open session manager / accounts / model picker, reasoning
        // cycle/list, quit) are not yet wired into the GUI; a later task
        // hooks them into the corresponding Slint surfaces in `ui.rs`.
        Command::OpenSessions
        | Command::OpenAccounts
        | Command::OpenModelSelector
        | Command::OpenTerminalHelp
        | Command::OpenHelp
        | Command::ReasoningCycle
        | Command::ReasoningList
        | Command::ReasoningToggle
        | Command::Quit => {}
    }
}

pub(crate) fn send_client_message(
    state: &mut AppState,
    daemon_tx: Option<DaemonHandle>,
    message: ClientMessageType,
) {
    let Some(handle) = daemon_tx else {
        state
            .status_texts
            .push("[client] not connected".to_string());
        return;
    };

    if let Some(echo) = command_echo(&Command::Send(message.clone())) {
        state.status_texts.push(echo);
    }

    // Allocate the id and record the pending slot; a closed connection is
    // logged inside the table and the slot simply times out.
    handle.send(message);
}

/// Handles session lifecycle messages (auto-attach, session creation, attaching).
///
/// Returns `true` if the message was fully handled and should skip
/// [`dispatch_daemon_message`]. Returns `false` if dispatch should run after
/// this function.
fn handle_session_message(
    state: &mut AppState,
    daemon_tx: Option<&DaemonHandle>,
    message: &DaemonMessage,
) -> bool {
    match &message.inner {
        DaemonMessageType::Session {
            session_id: Some(session_id),
            event: SessionEvent::SessionCreatedForRequester { .. } | SessionEvent::SessionAttached,
        } => {
            // Attach ONLY to the direct reply to this connection's own
            // CreateSession (`SessionCreatedForRequester`) or an AttachSession
            // ack — never to the broadcast `SessionCreated` notification, which
            // would make the GUI follow a session another client created.
            // Record the new attached session id, but let dispatch emit the
            // informational text message.
            state.attached_session_id = Some(*session_id);
            false
        }
        DaemonMessageType::Session {
            session_id: Some(session_id),
            event:
                SessionEvent::SessionCreated {
                    title,
                    parent_session_id,
                    working_dir,
                    account_name,
                    selected_model,
                    reasoning_effort,
                },
        } => {
            // Broadcast notification that some client created a session: add a
            // sidebar row so the list stays live between `Sessions` replies.
            // The daemon pairs this with a `SessionStatusChanged` carrying the
            // real creation timestamp, which corrects the provisional times.
            let now = TimestampMs::now().as_millis();
            state.upsert_session(SessionSummary {
                session_id: *session_id,
                title: title.clone(),
                selected_model: selected_model.clone(),
                reasoning_effort: reasoning_effort.clone(),
                parent_session_id: *parent_session_id,
                working_dir: working_dir.clone(),
                created_at: now,
                last_modified: now,
                turn_count: 0,
                status: SessionStatus::Inactive,
                active_tool_groups: Vec::new(),
                account_name: account_name.clone(),
                token_usage: None,
                context_window: None,
                last_prompt_tokens: None,
                pinned: false,
                archived_at: None,
            });
            false
        }
        DaemonMessageType::Session {
            session_id: Some(session_id),
            event: SessionEvent::SessionDeleted,
        } => {
            state.remove_session(*session_id);
            false
        }
        DaemonMessageType::Session {
            session_id: Some(session_id),
            event: SessionEvent::SessionTitleSet { title },
        } => {
            state.set_session_title(*session_id, title.clone());
            false
        }
        DaemonMessageType::Sessions { sessions } => {
            // Keep the sidebar's session rows in step with the daemon's
            // authoritative list (the reply to ListSessions).
            state.set_sessions(sessions.clone());
            if sessions.is_empty() {
                state.status_texts.push("[daemon] no sessions".to_string());
            } else {
                state
                    .status_texts
                    .push(format!("[daemon] sessions ({})", sessions.len()));
                for session in sessions {
                    let prefix = if Some(session.session_id) == state.attached_session_id {
                        "*"
                    } else {
                        " "
                    };
                    let title = session.title.as_deref().unwrap_or("untitled");
                    let model = session.selected_model.as_deref().unwrap_or("-");
                    state.status_texts.push(format!(
                        "{} {}: \"{title}\" ({model}) — {} turns",
                        prefix, session.session_id, session.turn_count,
                    ));
                }
            }
            if state.attached_session_id.is_none()
                && let Some(handle) = daemon_tx
            {
                if let Some(first) = sessions.first() {
                    handle.send(ClientMessageType::AttachSession {
                        session_id: first.session_id,
                    });
                } else {
                    handle.send(ClientMessageType::CreateSession {
                        title: Some("default".to_string()),
                        parent_session_id: None,
                        working_dir: None,
                        context_config: None,
                        account_name: None,
                        selected_model: None,
                        reasoning_effort: None,
                    });
                }
            }
            true
        }
        _ => false,
    }
}

/// Trigger the once-per-connection auto-bind of an unbound daemon. The bind
/// POLICY (mint + pre-send record + latch + suppression) lives in the shared
/// `choreo_client_core` state machine (`attempt_keystore_auto_bind`) —
/// exactly like the underlying latch — so the GUI and TUI cannot drift on it;
/// this wrapper only maps the outcome to the GUI's status surfaces and
/// performs the send. Returns `false` when the bind-loop guard suppressed it
/// (the callers surface their own reconnect-to-retry message then).
fn trigger_keystore_auto_bind(state: &mut AppState, daemon_tx: Option<DaemonHandle>) -> bool {
    match attempt_keystore_auto_bind(&mut state.keystore_auto_bind, &connection_addr()) {
        AutoBindAttempt::Bind { key, msg } => {
            // Same pending-confirm flow as Unlock: the `Bound` reply records
            // the minted key.
            state.pending_unlock_key = Some(key.to_vec());
            send_client_message(state, daemon_tx, *msg);
            true
        }
        // Bind-loop guard: already attempted on this connection.
        AutoBindAttempt::Suppressed => false,
        // Persist failure (refused pre-send) or store errors: the daemon
        // stays unbound; the user can reconnect to retry.
        AutoBindAttempt::Failed { error } => {
            state
                .status_texts
                .push(format!("[error] auto-bind failed: {error}"));
            true
        }
    }
}

pub(crate) fn apply_daemon_message(
    state: &mut AppState,
    message: DaemonMessage,
    daemon_tx: Option<DaemonHandle>,
) {
    // Resolve the reply's pending slot FIRST, before any state handling: a
    // `Some(id)` message answers one of our requests, and resolving it is the
    // correlation step (a broadcast `id: None` resolves nothing). Resolving is
    // a side table — the payload's own state dispatch below still runs.
    if let Some(handle) = &daemon_tx
        && let Some(id) = message.id
    {
        handle.resolve(id);
    }

    // Keep the setup popup's view of accounts, the session's account and
    // model, and the first-run follow-through current. It runs before the
    // session handling below, which returns early for `Sessions`. A reply to
    // one of the popup's own requests ends here: the popup shows it.
    if crate::onboarding::track_setup_message(state, &message, daemon_tx.as_ref()) {
        return;
    }

    if handle_session_message(state, daemon_tx.as_ref(), &message) {
        return;
    }

    // Unlock outcome (per-daemon keystore): resolve what the daemon did with
    // the pending key — the key carried by the most recent `Unlock` (or the
    // auto-bind) — and reconcile the client-side record with it.
    match &message.inner {
        // CONFIRMED success (explicit Unlock or our auto-bind of an unbound
        // daemon). Record the pending key per-daemon NOW — the whole point of
        // the per-daemon keystore design is that a key is only trusted/recorded
        // after the daemon accepts it (TOFU adopt, or a binding match). A
        // rejected key never reaches here. `AddCredential` carries no key and
        // never populates the pending slot, so its confirmation is deliberately
        // NOT in this arm — including it could misattribute an unrelated
        // in-flight Unlock key to the add.
        DaemonMessageType::Unlocked | DaemonMessageType::Bound => {
            if let Some(key) = state.pending_unlock_key.take()
                && let Err(e) = record_unlock_key(&connection_addr(), &key)
            {
                state
                    .status_texts
                    .push(format!("[error] failed to record unlock key: {e}"));
            }
        }
        // Verify-only operation against an UNBOUND keystore (the daemon has
        // no binding at all — the pending key was a verify attempt that can
        // never succeed). Drop the pending key, then AUTO-BIND once per
        // connection: `bind_fresh_daemon` mints a fresh CSPRNG key, records
        // it into known_servers PRE-SEND, and returns the `BindKeystore`
        // message; the daemon replies `Bound`, which the arm above treats
        // exactly like `Unlocked`. A second `KeystoreUnbound` after the bind
        // was sent is surfaced as an error, never a re-bind (bind-loop guard).
        DaemonMessageType::KeystoreUnbound { .. } => {
            // The stale verify key belongs to THIS frontend's pending-key
            // lifecycle: drop it (zeroized) BEFORE the shared state machine
            // runs, so the minted bind key can be held pending afterwards.
            if let Some(mut key) = state.pending_unlock_key.take() {
                key.zeroize();
                tracing::info!(
                    "daemon keystore is unbound; discarding the verify-only pending key"
                );
            }
            // Bind-loop guard: a second `KeystoreUnbound` after our bind was
            // sent means the confirmation was lost or the daemon re-keyed —
            // surface an error, leave the connection as-is.
            if !trigger_keystore_auto_bind(state, daemon_tx) {
                state.status_texts.push(
                    "[daemon] keystore still unbound after bind attempt — reconnect to retry"
                        .to_string(),
                );
            }
        }
        // Authoritative keystore status push. The GUI does not subscribe to
        // the all-activity bus, so this normally only reaches it if it ever
        // opts in; it is handled here for correctness and forward-compat. The
        // GUI's connect-time bootstrap (`ui::run`) drives the bind today.
        DaemonMessageType::Keystore { state: ks } => match ks {
            choreo_proto::KeystoreState::Unbound => {
                if !state.keystore_auto_bind.attempted() {
                    // Discard any pending verify key; the minted bind key then
                    // becomes the pending one.
                    if let Some(mut key) = state.pending_unlock_key.take() {
                        key.zeroize();
                    }
                    let _ = trigger_keystore_auto_bind(state, daemon_tx);
                }
            }
            choreo_proto::KeystoreState::Locked => {}
            choreo_proto::KeystoreState::Unlocked => {
                if let Some(key) = state.pending_unlock_key.take()
                    && let Err(e) = record_unlock_key(&connection_addr(), &key)
                {
                    state
                        .status_texts
                        .push(format!("[error] failed to record unlock key: {e}"));
                }
            }
        },
        // REJECTED (an Unlock failure; a `CredentialAddFailed` also routes
        // here, though the add carries no key). Drop the pending key
        // (zeroized — it is secret material) so a later, unrelated
        // confirmation cannot attribute the rejection back. Deliberately does
        // NOT delete the known_servers record: a rejection is not proof the
        // key is bad (the daemon reports transient failures through the same
        // error), and the keystore binding is TOFU-immortal so a confirmed
        // record can never be wrong. Manual re-pair (`remove(addr)`) is the
        // recovery path for a genuinely wrong key.
        DaemonMessageType::LockedError { .. } | DaemonMessageType::CredentialAddFailed { .. } => {
            if let Some(mut key) = state.pending_unlock_key.take() {
                key.zeroize();
                tracing::info!(
                    "daemon rejected the presented unlock key; the known_servers record is kept"
                );
            }
        }
        _ => {}
    }

    dispatch_daemon_message(message, state);
}
