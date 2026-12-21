use crate::onboarding::SetupState;
use choreo_client_core::{
    KeystoreAutoBind, SessionStateData, SessionView, ToolCallEvent, TurnEventHandler,
};
use choreo_proto::{OutputStream, SessionStatus, SessionSummary, TokenUsage, Turn};
use std::borrow::Cow;
use std::collections::BTreeMap;
use tracing::{debug, trace, warn};

#[expect(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub(crate) enum UiEvent {
    Daemon(choreo_proto::DaemonMessage),
    ReaderClosed,
    ReaderFailed(String),
}

#[derive(Debug, Clone)]
pub(crate) struct AppState {
    pub(crate) input: String,
    pub(crate) session_view: SessionView,
    pub(crate) status_texts: Vec<String>,
    pub(crate) pending_cancel: String,
    pub(crate) attached_session_id: Option<u64>,
    /// The strengthen-unlock key sent in the most recent `Unlock` (or the
    /// auto-bind), held until the daemon CONFIRMS it (an `Unlocked` or `Bound`
    /// reply) and then recorded via
    /// [`choreo_client_core::record_unlock_key`]. Never persisted on send —
    /// only on confirmed success. Cleared once recorded (or on any send).
    /// `AddCredential` no longer carries a key, so it never populates this.
    pub(crate) pending_unlock_key: Option<Vec<u8>>,
    /// Once-per-connection keystore auto-bind state machine (shared policy in
    /// `choreo_client_core`, so TUI and GUI cannot drift): the first
    /// `KeystoreUnbound` report mints+sends a bind, later ones surface an
    /// error instead of re-minting (bind-loop guard — see
    /// [`choreo_client_core::KeystoreAutoBind`]).
    pub(crate) keystore_auto_bind: KeystoreAutoBind,
    /// The first-run setup popup's state (see `crate::onboarding`).
    pub(crate) setup: SetupState,
    /// The sidebar's session rows, kept current from the initial `Sessions`
    /// reply and the daemon's session-lifecycle broadcasts (`SessionCreated`,
    /// `SessionStatusChanged`, `SessionDeleted`, `SessionTitleSet`, and the
    /// `Sessions` refresh on attach/creation).
    pub(crate) sessions: Vec<SessionSummary>,
}

impl AppState {
    pub(crate) fn new(socket_path: &str) -> Self {
        let socket_path = socket_path.to_string();
        Self {
            input: String::new(),
            session_view: SessionView::new(),
            status_texts: vec![format!("Connected to Choreographr at {socket_path}")],
            pending_cancel: String::new(),
            attached_session_id: None,
            pending_unlock_key: None,
            // No bind sent yet on this connection (see the field docs). The
            // latch lives for the whole `AppState` — it is constructed once
            // when the UI starts (per process, i.e. per daemon connection) and
            // is not rebuilt if the reader thread fails; re-connecting means
            // relaunching with fresh state.
            keystore_auto_bind: KeystoreAutoBind::new(),
            setup: SetupState::default(),
            sessions: Vec::new(),
        }
    }

    /// Replace the sidebar's session list from a `Sessions` reply, applying
    /// the daemon's own list order (`SessionSummary::cmp_for_list`).
    pub(crate) fn set_sessions(&mut self, sessions: Vec<SessionSummary>) {
        self.sessions = sessions;
        self.sessions.sort_by(SessionSummary::cmp_for_list);
    }

    /// Insert or replace one session row, keeping the list order.
    pub(crate) fn upsert_session(&mut self, summary: SessionSummary) {
        match self
            .sessions
            .iter_mut()
            .find(|session| session.session_id == summary.session_id)
        {
            Some(existing) => *existing = summary,
            None => self.sessions.push(summary),
        }
        self.sessions.sort_by(SessionSummary::cmp_for_list);
    }

    /// Drop a session row (`SessionDeleted` broadcast).
    pub(crate) fn remove_session(&mut self, session_id: u64) {
        self.sessions
            .retain(|session| session.session_id != session_id);
    }

    /// Apply a rename (`SessionTitleSet` broadcast).
    pub(crate) fn set_session_title(&mut self, session_id: u64, title: String) {
        if let Some(session) = self
            .sessions
            .iter_mut()
            .find(|session| session.session_id == session_id)
        {
            session.title = Some(title);
        }
    }
}

impl TurnEventHandler for AppState {
    fn handle_turn_appended(&mut self, _session_id: u64, turn_id: u32, turn: Turn) {
        debug!(%turn_id, "turn appended");
        self.session_view.insert_or_replace(turn_id, turn);
    }

    fn handle_turns_undone(&mut self, _session_id: u64, turn_ids: &[u32]) {
        trace!(?turn_ids, "handle_turns_undone");
        for &id in turn_ids {
            if let Some(turn) = self.session_view.turns.get_mut(&id) {
                turn.undone = true;
            }
        }
    }

    fn handle_turns_redone(&mut self, _session_id: u64, turns: BTreeMap<u32, Turn>) {
        trace!(count = %turns.len(), "handle_turns_redone");
        for (id, turn) in turns {
            self.session_view.insert_or_replace(id, turn);
        }
    }

    fn handle_request_stream(
        &mut self,
        _session_id: u64,
        stream_id: u64,
        stream: OutputStream,
        data: Cow<'_, str>,
    ) {
        trace!(%stream_id, ?stream, len = %data.len(), "handle_request_stream");
        self.session_view.stream_chunk(stream_id, &stream, &data);
    }

    fn handle_started(
        &mut self,
        _session_id: u64,
        stream_id: u64,
        turn_id: u32,
        _estimated_prompt_tokens: u32,
    ) {
        // `start_request` (not a raw insert) so a stale replayed `Started` can
        // never rewind this stream onto a turn the run has already left. The
        // route is the only state this handler records, so a rejected replay
        // needs nothing further — `start_request` logs the drop.
        let routed = self.session_view.start_request(stream_id, turn_id);
        debug!(%stream_id, %turn_id, %routed, "stream started");
    }

    fn handle_done(
        &mut self,
        _session_id: u64,
        stream_id: u64,
        _token_usage: Option<TokenUsage>,
        _last_prompt_tokens: Option<u32>,
    ) {
        trace!(%stream_id, "handle_done");
        // Shared request-terminal teardown (see `SessionView::finish_request`):
        // the final `TurnAppended` usually cleaned the description stash via
        // `insert_or_replace`, but this clears it defensively — and drops the
        // request→turn mapping — even if that broadcast was lost.
        self.session_view.finish_request(stream_id);
    }

    fn handle_failed(&mut self, _session_id: Option<u64>, stream_id: u64, error: String) {
        // Never `%error`: a failure message can embed provider/request text.
        trace!(%stream_id, error_len = error.len(), "handle_failed");
        // A failure ends the request exactly like a cancel; the shared teardown
        // keeps the description stash bounded by in-flight calls, and the error
        // is surfaced on the status feed.
        self.session_view.finish_request(stream_id);
        self.status_texts.push(format!("[error] {error}"));
    }

    fn handle_cancelled(&mut self, _session_id: Option<u64>, stream_id: u64) {
        trace!(%stream_id, "handle_cancelled");
        // A cancel ends the in-flight request exactly like a failure, but a
        // user cancel is not an error, so nothing is pushed to the status feed.
        self.session_view.finish_request(stream_id);
    }

    fn handle_tool_call_event(&mut self, _session_id: u64, stream_id: u64, event: ToolCallEvent) {
        // Never `?event`: it carries the tool's arguments and output.
        trace!(%stream_id, "handle_tool_call_event");
        match event {
            ToolCallEvent::Started {
                call_id,
                tool_name,
                arguments_json,
                invocation_description,
            } => {
                self.session_view.tool_call_started(
                    stream_id,
                    call_id,
                    tool_name,
                    arguments_json,
                    &invocation_description,
                );
            }
            ToolCallEvent::Finished { .. } | ToolCallEvent::Failed { .. } => {}
        }
    }

    fn handle_tool_result_chunk(
        &mut self,
        _session_id: u64,
        stream_id: u64,
        call_id: String,
        data: Vec<u8>,
    ) {
        trace!(%stream_id, %call_id, len = %data.len(), "handle_tool_result_chunk");
        match String::from_utf8(data) {
            Ok(text) => {
                self.session_view
                    .tool_result_chunk(stream_id, &call_id, &text);
            }
            Err(e) => {
                warn!(%stream_id, %call_id, error = %e, "non-UTF-8 tool result chunk");
            }
        }
    }

    fn handle_session_state(&mut self, state: SessionStateData) {
        debug!(session_id = %state.session_id, turn_count = %state.turns.len(), ?state.title, ?state.selected_model, ?state.status, "handle_session_state");
        self.session_view.turns = state.turns;
    }

    fn handle_status_text(&mut self, text: String) {
        self.status_texts.push(text);
    }

    fn handle_error(&mut self, error: String) {
        self.status_texts.push(format!("[error] {error}"));
    }

    fn handle_session_attached(&mut self, session_id: u64) {
        debug!(session_id, "handle_session_attached");
        self.attached_session_id = Some(session_id);
    }

    fn handle_session_created(
        &mut self,
        session_id: u64,
        title: Option<String>,
        working_dir: Option<String>,
        _account_name: Option<String>,
        _selected_model: Option<String>,
        _reasoning_effort: Option<String>,
    ) {
        debug!(session_id, ?title, ?working_dir, "handle_session_created");
        self.attached_session_id = Some(session_id);
    }

    fn handle_session_status_changed(
        &mut self,
        session_id: u64,
        status: SessionStatus,
        last_modified: i64,
    ) {
        debug!(
            session_id,
            ?status,
            last_modified,
            "handle_session_status_changed"
        );
        if let Some(session) = self
            .sessions
            .iter_mut()
            .find(|session| session.session_id == session_id)
        {
            session.status = status;
            session.last_modified = last_modified;
        }
        self.sessions.sort_by(SessionSummary::cmp_for_list);
    }

    fn handle_session_flags_changed(
        &mut self,
        session_id: u64,
        pinned: bool,
        archived_at: Option<i64>,
    ) {
        debug!(
            session_id,
            pinned,
            ?archived_at,
            "handle_session_flags_changed"
        );
        if let Some(session) = self
            .sessions
            .iter_mut()
            .find(|session| session.session_id == session_id)
        {
            session.pinned = pinned;
            session.archived_at = archived_at;
        }
        self.sessions.sort_by(SessionSummary::cmp_for_list);
    }

    fn handle_token_usage_update(
        &mut self,
        _session_id: u64,
        token_usage: TokenUsage,
        last_prompt_tokens: Option<u32>,
    ) {
        trace!(
            ?token_usage,
            ?last_prompt_tokens,
            "handle_token_usage_update"
        );
    }
}
