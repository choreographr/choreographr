//! The context handed to every tool call.
//!
//! A call's context has two halves. The immutable per-session configuration —
//! who the caller is, the database and daemon handles, the config a sub-session
//! inherits — lives in `ToolContextSeed` and is shared by every call of a
//! session. The per-call state — the cooperative `cancelled` flag, the cancel
//! signal, and the resolved budget — must never be shared, so it is installed
//! fresh by `ToolContextSeed::for_call` for each call.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::daemon::DaemonCommand;
use crate::db::Store;
use crate::tools::cancel::{CancelHandle, CancelSignal, cancel_pair};

/// The immutable per-session half of a tool call's [`ToolContext`].
///
/// One seed per session (or per dispatch batch), cloned per call: cloning shares
/// only read-only configuration. Everything that belongs to a single call is
/// created by [`for_call`](ToolContextSeed::for_call), which is the only way to
/// obtain a [`ToolContext`].
#[derive(Clone)]
pub(crate) struct ToolContextSeed {
    session_id: u64,
    db: Arc<Store>,
    daemon_tx: crossbeam_channel::Sender<DaemonCommand>,
    active_tool_groups: HashSet<String>,
    reasoning_effort: Option<String>,
    selected_model: Option<String>,
    working_dir: Option<PathBuf>,
    account_name: Option<String>,
    discovered_skills: Option<Arc<Vec<crate::context::SkillMeta>>>,
}

impl ToolContextSeed {
    /// Build the per-session half from the request's daemon handles and the
    /// session's configuration.
    ///
    /// `working_dir` is passed explicitly rather than read from `config` because
    /// the dispatcher resolves it per turn: a `set_working_dir` earlier in the
    /// same response must not retroactively re-target a call planned before it.
    pub(crate) fn new(
        session_id: u64,
        db: Arc<Store>,
        daemon_tx: crossbeam_channel::Sender<DaemonCommand>,
        config: &crate::sessions::SessionConfig,
        working_dir: Option<PathBuf>,
        discovered_skills: Option<Arc<Vec<crate::context::SkillMeta>>>,
    ) -> Self {
        Self {
            session_id,
            db,
            daemon_tx,
            active_tool_groups: config.active_tool_groups.clone(),
            reasoning_effort: config.reasoning_effort.clone(),
            selected_model: config.selected_model.clone(),
            working_dir,
            account_name: config.account_name.clone(),
            discovered_skills,
        }
    }

    /// Build the context for ONE tool call: a fresh cooperative flag, a fresh
    /// cancel pair, and the budget the dispatcher resolved for this call.
    ///
    /// The returned [`CancelHandle`] is the only way to fire this call's signal,
    /// so it belongs with whoever waits on the call. Nothing may be shared with
    /// another call — in particular a cloned crossbeam receiver splits a single
    /// wakeup between its clones, so a per-batch signal would cancel only one of
    /// two concurrent calls (see the [`cancel`](crate::tools::cancel) module).
    #[must_use]
    pub(crate) fn for_call(&self, budget: Option<Duration>) -> (ToolContext, CancelHandle) {
        let (cancel, handle) = cancel_pair();
        let ctx = ToolContext {
            session_id: self.session_id,
            db: Arc::clone(&self.db),
            daemon_tx: self.daemon_tx.clone(),
            active_tool_groups: self.active_tool_groups.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            selected_model: self.selected_model.clone(),
            working_dir: self.working_dir.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
            account_name: self.account_name.clone(),
            discovered_skills: self.discovered_skills.clone(),
            cancel: Some(cancel),
            budget,
        };
        (ctx, handle)
    }
}

/// Everything one tool call needs.
///
/// Holds the session identity, the database handle, a channel to the daemon
/// command loop, and the parent session config so tools (especially
/// `spawn_subsession`) can create child sessions with inherited settings — plus
/// this call's own cancellation state and budget.
///
/// Deliberately not `Clone`: a clone would share this call's cancel signal, and
/// a cloned crossbeam receiver *splits* a wakeup between its clones, so a context
/// cloned from a batch-wide one into two calls would cancel only one of them.
/// Making the type non-cloneable turns that silent lost wakeup into a compile
/// error; per-call contexts come from `ToolContextSeed::for_call`.
pub struct ToolContext {
    /// The session that initiated this tool call.
    pub session_id: u64,
    /// Handle to the daemon's shared redb database.
    pub db: Arc<Store>,
    /// Channel to the daemon command loop for daemon-level operations.
    pub daemon_tx: crossbeam_channel::Sender<DaemonCommand>,
    /// Tool groups active in the parent session (inherited by sub-sessions).
    pub active_tool_groups: HashSet<String>,
    /// Reasoning effort configured for the parent session.
    pub reasoning_effort: Option<String>,
    /// Model selected for the parent session (inherited by sub-sessions).
    pub selected_model: Option<String>,
    /// Working directory for the parent session (used as fallback `working_dir`).
    pub working_dir: Option<PathBuf>,
    /// Cancellation flag: set to `true` when the parent session is cancelled.
    /// Tools that block indefinitely (e.g. `spawn_subsession`) should poll this
    /// and abort when it becomes `true`.
    ///
    /// This is the one sanctioned shared-mutable-state exception to the repo's
    /// channel-only thread-communication rule (see AGENTS.md): a channel
    /// message cannot interrupt a blocking tool call, so the flag is a
    /// best-effort, data-free stop hint. All control flow — results,
    /// cancellation events, kills, streaming — still travels over channels.
    pub cancelled: Arc<AtomicBool>,
    /// Account name used by the parent session (inherited by sub-sessions so
    /// they can resolve the provider for model inference).
    pub account_name: Option<String>,
    /// The session's discovered skills, computed once at the start of the agent
    /// loop and shared with tools so a `load_skill` call resolves against the SAME
    /// snapshot the system-prompt listing used — no second filesystem walk and no
    /// divergence between the body returned to the model and the body persisted
    /// into the system prompt. `None` = not provided (e.g. a direct unit-test call);
    /// `load_skill` then falls back to a fresh ambient walk.
    pub discovered_skills: Option<std::sync::Arc<Vec<crate::context::SkillMeta>>>,
    /// Wakeup accompanying [`cancelled`](ToolContext::cancelled): receiving `()`
    /// means stop now. The channel is buffered, so a cancel that lands before
    /// the tool blocks is still observed when it gets there. `None` for direct
    /// and test calls, which have no request behind them.
    pub cancel: Option<CancelSignal>,
    /// How long this call may run before it is stopped, as resolved by the
    /// dispatcher's one budget table. `None` for direct and test calls (and for
    /// tools that run unbounded, such as a sub-session's own agent loop).
    pub budget: Option<Duration>,
}

impl ToolContext {
    /// Convenience constructor for tests and simple usage where only the
    /// session ID, database, and daemon channel are needed.
    /// New config fields (`active_tool_groups`, `reasoning_effort`, `selected_model`, `working_dir`, `account_name`)
    /// default to empty/None, and there is no cancel signal and no budget: a
    /// direct call has no dispatcher to raise either.
    #[must_use]
    pub fn new(
        session_id: u64,
        db: Arc<Store>,
        daemon_tx: crossbeam_channel::Sender<DaemonCommand>,
    ) -> Self {
        Self {
            session_id,
            db,
            daemon_tx,
            active_tool_groups: HashSet::new(),
            reasoning_effort: None,
            selected_model: None,
            working_dir: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            account_name: None,
            discovered_skills: None,
            cancel: None,
            budget: None,
        }
    }

    /// The context for a tool call made *inside* another tool call — a RISC-V
    /// guest's ecall, where the guest's call runs inline on the thread already
    /// executing the parent.
    ///
    /// It shares the parent's cooperative `cancelled` flag, because a cancel of
    /// the parent must reach work the guest starts, and it inherits the parent's
    /// budget. It gets no cancel signal of its own: a nested call cannot be
    /// cancelled independently, and a second receiver would only split the
    /// parent's wakeup (see the [`cancel`](crate::tools::cancel) module).
    #[must_use]
    pub fn for_nested_call(&self) -> Self {
        Self {
            session_id: self.session_id,
            db: Arc::clone(&self.db),
            daemon_tx: self.daemon_tx.clone(),
            active_tool_groups: self.active_tool_groups.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            selected_model: self.selected_model.clone(),
            working_dir: self.working_dir.clone(),
            cancelled: Arc::clone(&self.cancelled),
            account_name: self.account_name.clone(),
            discovered_skills: self.discovered_skills.clone(),
            cancel: None,
            budget: self.budget,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    /// A seed with no session behind it: the per-call behaviour under test is
    /// independent of what the configuration holds.
    fn test_seed() -> (tempfile::TempDir, ToolContextSeed) {
        let (daemon_tx, _daemon_rx) = crossbeam_channel::unbounded::<DaemonCommand>();
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).expect("Database"),
        ));
        let config = crate::sessions::SessionConfig {
            selected_model: Some("test-model".into()),
            ..Default::default()
        };
        let seed = ToolContextSeed::new(1, db, daemon_tx, &config, None, None);
        (dir, seed)
    }

    /// The whole point of the seed: two calls of one session get independent
    /// cancel signals, so firing one leaves the other untouched. A shared
    /// (cloned) receiver would split the wakeup instead.
    #[test]
    fn for_call_gives_each_call_its_own_signal() {
        let (_dir, seed) = test_seed();
        let (first, first_handle) = seed.for_call(Some(Duration::from_secs(30)));
        let (second, second_handle) = seed.for_call(Some(Duration::from_secs(30)));

        let first_rx = first.cancel.as_ref().expect("first signal").receiver();
        let second_rx = second.cancel.as_ref().expect("second signal").receiver();
        assert!(first_rx.try_recv().is_err());
        assert!(second_rx.try_recv().is_err());

        first_handle.send();
        assert_eq!(first_rx.try_recv(), Ok(()));
        // The sibling call's signal must still be silent: cancelling one call
        // says nothing about the other.
        assert!(second_rx.try_recv().is_err());

        // The unused handle simply disconnects its signal on drop.
        drop(second_handle);
        assert!(second_rx.try_recv().is_err());
    }

    /// Each call carries its own cooperative flag, so the dispatcher can flip
    /// one call's flag without touching a sibling's.
    #[test]
    fn for_call_gives_each_call_a_fresh_cancelled_flag() {
        let (_dir, seed) = test_seed();
        let (first, _first_handle) = seed.for_call(None);
        let (second, _second_handle) = seed.for_call(None);

        assert!(!first.cancelled.load(Ordering::Relaxed));
        assert!(!second.cancelled.load(Ordering::Relaxed));
        first.cancelled.store(true, Ordering::Relaxed);
        assert!(first.cancelled.load(Ordering::Relaxed));
        assert!(!second.cancelled.load(Ordering::Relaxed));
        assert!(!Arc::ptr_eq(&first.cancelled, &second.cancelled));
    }

    /// The dispatcher's resolved budget rides on the context; a call with no
    /// dispatcher behind it has none.
    #[test]
    fn for_call_installs_the_budget() {
        let (_dir, seed) = test_seed();
        let (bounded, _bounded_handle) = seed.for_call(Some(Duration::from_secs(600)));
        let (unbounded, _unbounded_handle) = seed.for_call(None);

        assert_eq!(bounded.budget, Some(Duration::from_secs(600)));
        assert_eq!(unbounded.budget, None);
        assert_eq!(bounded.selected_model.as_deref(), Some("test-model"));
        assert_eq!(bounded.session_id, 1);
        // A direct call built without a dispatcher has neither a signal nor a
        // budget, and a `None` signal is the "nothing will ever fire" shape.
        let direct = ToolContext::new(1, Arc::clone(&bounded.db), bounded.daemon_tx.clone());
        assert!(direct.cancel.is_none());
        assert!(direct.budget.is_none());
    }

    /// The seed's immutable half is shared by reference, not rebuilt per call —
    /// and `working_dir` still reaches the call.
    #[test]
    fn for_call_copies_the_seed_configuration() {
        let (daemon_tx, _daemon_rx) = crossbeam_channel::unbounded::<DaemonCommand>();
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).expect("Database"),
        ));
        let config = crate::sessions::SessionConfig::default();
        let seed = ToolContextSeed::new(
            7,
            Arc::clone(&db),
            daemon_tx,
            &config,
            Some(Path::new("/tmp/a-batch-directory").to_path_buf()),
            None,
        );
        let (ctx, _handle) = seed.for_call(Some(Duration::from_secs(30)));
        assert_eq!(ctx.session_id, 7);
        assert_eq!(
            ctx.working_dir.as_deref(),
            Some(Path::new("/tmp/a-batch-directory"))
        );
        assert!(Arc::ptr_eq(&ctx.db, &db));
    }
}
