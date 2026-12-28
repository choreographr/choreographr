//! Storage statistics (`db::database_stats`), end to end against a real store
//! on disk.
//!
//! These tests open real files in a tempdir, so per AGENTS.md they live here
//! and are `#[ignore = "integration"]`: `cargo nextest run -p choreo-daemon
//! --run-ignored only`.

use choreo_daemon::db::{self, SessionRecord, StatsError};
use choreo_proto::{TimestampMs, Turn};

/// A freshly built store reports its tables sorted by name, with the `sessions`
/// and `session_turns` rows carrying the data written through the public
/// helpers, and an allocated size at least as large as the stored bytes.
#[test]
#[ignore = "integration"]
fn database_stats_reports_tables_and_sizes() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let path = dir.path().join("state.redb");
    {
        let store = db::open_db_at(&path, db::DEFAULT_DB_CACHE_SIZE).expect("open the store");
        db::write_session(&store, 7, &session_record()).expect("write a session");
        db::write_turn(&store, 7, 0, &turn()).expect("write a turn");
        // Drop the handle so the exclusive file lock is released before the
        // offline statistics command opens the store.
    }

    let stats = db::database_stats(&path, db::DEFAULT_DB_CACHE_SIZE).expect("read the statistics");
    assert_eq!(stats.path, path);
    assert!(stats.page_size > 0, "page size must be reported");
    assert!(stats.file_len > 0, "file length must be reported");
    assert!(
        stats.allocated_bytes() >= stats.stored_bytes,
        "allocated bytes must cover the stored bytes: {} < {}",
        stats.allocated_bytes(),
        stats.stored_bytes
    );

    let names: Vec<&str> = stats.tables.iter().map(|t| t.name.as_str()).collect();
    assert!(
        names.windows(2).all(|pair| pair[0] <= pair[1]),
        "tables must be sorted by name ascending: {names:?}"
    );

    let sessions = stats
        .tables
        .iter()
        .find(|t| t.name == "sessions")
        .expect("sessions table must be reported");
    assert!(sessions.rows >= 1, "sessions must hold the written record");
    assert!(
        sessions.stored_bytes > 0,
        "sessions must report stored bytes"
    );

    let turns = stats
        .tables
        .iter()
        .find(|t| t.name == "session_turns")
        .expect("session_turns table must be reported");
    assert!(turns.rows >= 1, "session_turns must hold the written turn");
    assert!(
        turns.stored_bytes > 0,
        "session_turns must report stored bytes"
    );
}

/// A nonexistent path is reported `NotFound` and is never created.
#[test]
#[ignore = "integration"]
fn database_stats_does_not_create_a_missing_store() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let path = dir.path().join("missing.redb");

    match db::database_stats(&path, db::DEFAULT_DB_CACHE_SIZE) {
        Err(StatsError::NotFound(reported)) => assert_eq!(reported, path),
        other => panic!("expected NotFound, got {other:?}"),
    }
    assert!(
        !path.exists(),
        "database_stats must never create the database file"
    );
}

/// While any handle holds the exclusive file lock (the running daemon, or an
/// open `Store` here), the statistics command reports `AlreadyOpen`.
#[test]
#[ignore = "integration"]
fn database_stats_reports_an_already_open_store() {
    let dir = tempfile::tempdir().expect("tempdir for the store");
    let path = dir.path().join("state.redb");
    let store = db::open_db_at(&path, db::DEFAULT_DB_CACHE_SIZE).expect("open the store");

    match db::database_stats(&path, db::DEFAULT_DB_CACHE_SIZE) {
        Err(StatsError::AlreadyOpen(reported)) => assert_eq!(reported, path),
        other => panic!("expected AlreadyOpen, got {other:?}"),
    }
    drop(store);
}

/// A minimal session record for the stats fixture.
fn session_record() -> SessionRecord {
    SessionRecord {
        title: Some("stats fixture".into()),
        selected_model: None,
        reasoning_effort: None,
        parent_session_id: None,
        working_dir: None,
        turn_count: 1,
        created_at: 1,
        last_modified: 1,
        active_tool_groups: vec![],
        context_config: choreo_proto::ContextConfig::default(),
        account_name: None,
        last_response_id: None,
        last_response_id_producer: None,
        pinned: false,
        archived_at: None,
    }
}

/// A minimal turn for the stats fixture.
fn turn() -> Turn {
    Turn {
        created_at: TimestampMs::now(),
        undone: false,
        error: None,
        user_text: Some("hello".into()),
        assistant_text: None,
        assistant_reasoning: None,
        tool_calls: Vec::new(),
        token_usage: None,
        tool_results: Vec::new(),
        displayed_images: Vec::new(),
        reasoning_artifact: None,
        reasoning_producer: None,
    }
}
