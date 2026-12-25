// Only compiled with the `mcp` feature: the whole test exercises the real
// MCP stack (McpManager + choreo-mcp), which does not exist in a plain build.
// `test-utils` too: it is what enables the fixture bin target this suite spawns
// (the self dev-dependency turns it on for test builds only).
#![cfg(all(feature = "mcp", feature = "test-utils"))]

//! Integration test for MCP server spawning, tool discovery, and tool
//! execution through the full Choreographr stack (`McpManager` + `ToolRegistry`).
//!
//! Drives the in-tree scripted fixture server (`choreo-mcp/tests/fixtures/`,
//! shared into this crate's own `mcp-daemon-fixture-server` bin) instead of the
//! former `npx`-based official server, so the suite needs neither Node.js nor
//! the network.
//!
//! Marked `#[ignore = "integration"]` per AGENTS.md — integration tests belong
//! in crate-level `tests/` directories and must be ignored; `cargo test` runs
//! only unit tests.

use choreo_daemon::daemon::DaemonCommand;
use choreo_daemon::tools::ToolOutputFormat;
use choreo_keystore::{OAuthKind, ServiceCredential};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// Absolute path to the fixture server binary, provided by Cargo to this
/// package's integration tests.
const FIXTURE_BIN: &str = env!("CARGO_BIN_EXE_mcp-daemon-fixture-server");

/// Budget for one blocking overlay resolve (`ensure_session_blocking`). The
/// daemon never blocks on an overlay, so this only bounds the test seam; it is
/// generous because a real fixture server still has to start and handshake.
const OVERLAY_BUDGET: Duration = Duration::from_secs(30);

#[test]
#[ignore = "integration"]
fn mcp_fixture_tools_are_discovered_and_callable() {
    watchdog();

    // ── 1. Create a temporary config directory with mcp.json ──
    let config_dir = tempfile::tempdir().expect("tempdir for config");
    let config_path = config_dir.path().join("choreographr");
    std::fs::create_dir_all(&config_path).expect("create Choreographr config dir");

    let mcp_config = serde_json::json!({
        "mcpServers": {
            "fixture": {
                "command": FIXTURE_BIN,
                "enabled": true,
                "timeout": 10
            }
        }
    });

    std::fs::write(
        config_path.join("mcp.json"),
        serde_json::to_string_pretty(&mcp_config).expect("serialize mcp config"),
    )
    .expect("write mcp.json");

    // ── 2. Override the config dir so load_mcp_config finds our file ──
    // XDG_CONFIG_HOME cannot be used for this: `dirs::config_dir()` ignores it
    // on macOS (it always returns $HOME/Library/Application Support). The
    // daemon exposes a test-only config-root hook instead.
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    // ── 3. Build registry and spawn MCP servers via McpManager ──
    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut mcp_manager = choreo_daemon::mcp::McpManager::new_from_config();
    mcp_manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let registry = Arc::new(registry);

    // ── 4. Verify the dynamic group was registered ──
    let group_names = registry.group_names();
    assert!(
        group_names.iter().any(|g| g == "mcp/fixture"),
        "expected 'mcp/fixture' group, got: {group_names:?}"
    );

    // ── 5. Verify tool definitions are available ──
    let mut active = HashSet::new();
    active.insert("mcp/fixture".to_string());
    active.insert("core".to_string());
    let defs = registry.available_definitions(&active);
    let echo_name = "mcp__fixture__echo";
    assert!(
        defs.iter().any(|d| d.function.name == echo_name),
        "expected tool '{echo_name}', got: {:?}",
        defs.iter().map(|d| &d.function.name).collect::<Vec<_>>()
    );

    // ── 6. Call the echo tool through the registry ──
    let echo_call = choreo_ai_protocols::ChatToolCall {
        id: "call_1".to_string(),
        name: echo_name.to_string(),
        arguments_json: r#"{"message": "hello from choreo"}"#.to_string(),
        caller: None,
    };
    let output = registry
        .execute_json(&echo_call, ToolOutputFormat::Text, None, None, None, None)
        .expect("tool execution should succeed");
    assert!(!output.is_error, "echo should succeed: {}", output.content);
    assert!(
        output.content.contains("echo: hello from choreo"),
        "echo should return our message, got: {}",
        output.content
    );

    // ── 7. A server-flagged error surfaces as `is_error` ──
    let boom_call = choreo_ai_protocols::ChatToolCall {
        id: "call_2".to_string(),
        name: "mcp__fixture__boom".to_string(),
        arguments_json: "{}".to_string(),
        caller: None,
    };
    let boom = registry
        .execute_json(&boom_call, ToolOutputFormat::Text, None, None, None, None)
        .expect("boom execution should return an output");
    assert!(boom.is_error, "boom should be flagged as an error");

    // ── 8. Image content is attached via the image sink ──
    let image_call = choreo_ai_protocols::ChatToolCall {
        id: "call_3".to_string(),
        name: "mcp__fixture__image".to_string(),
        arguments_json: "{}".to_string(),
        caller: None,
    };
    let (image_tx, image_rx) = crossbeam_channel::unbounded();
    let image_output = registry
        .execute_json(
            &image_call,
            ToolOutputFormat::Text,
            None,
            None,
            None,
            Some(image_tx),
        )
        .expect("image execution should succeed");
    let image = image_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("image should be attached via the sink");
    assert_eq!(image.mime_type(), "image/png");
    assert_eq!(image.dimensions(), (1, 1));
    assert!(
        !image_output.content.contains("[Image:"),
        "an attached image must not also appear as a text placeholder: {}",
        image_output.content
    );

    // ── 9. Shut down ──
    drop(mcp_manager);

    // ── 10. Restore the config-root override ──
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// Write an `mcp.json` for a single server into a fresh config dir and
/// return the tempdir (kept alive by the caller) plus the server slug.
fn write_single_server_config(
    slug: &str,
    scenario: &str,
) -> Result<(tempfile::TempDir, String), Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config_path = config_dir.path().join("choreographr");
    std::fs::create_dir_all(&config_path)?;
    let server = serde_json::json!({
        "command": FIXTURE_BIN,
        "args": [scenario],
        "protocol": "modern",
        "enabled": true,
        "timeout": 10
    });
    let mut servers = serde_json::Map::new();
    servers.insert(slug.to_string(), server);
    let mcp_config = serde_json::json!({ "mcpServers": servers });
    std::fs::write(
        config_path.join("mcp.json"),
        serde_json::to_string_pretty(&mcp_config)?,
    )?;
    Ok((config_dir, slug.to_string()))
}

#[test]
#[ignore = "integration"]
fn mcp_resource_tools_are_registered_and_callable() {
    watchdog();

    let (config_dir, slug) =
        write_single_server_config("res", "modern-resources").expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let registry = Arc::new(registry);

    let mut active = HashSet::new();
    active.insert(format!("mcp/{slug}"));
    active.insert("core".to_string());
    let defs = registry.available_definitions(&active);
    for expected in ["list_resources", "read_resource"] {
        let name = format!("mcp__{slug}__{expected}");
        assert!(
            defs.iter().any(|d| d.function.name == name),
            "expected resource tool '{name}', got: {:?}",
            defs.iter().map(|d| &d.function.name).collect::<Vec<_>>()
        );
    }

    let list_call = choreo_ai_protocols::ChatToolCall {
        id: "call_r1".to_string(),
        name: format!("mcp__{slug}__list_resources"),
        arguments_json: "{}".to_string(),
        caller: None,
    };
    let listed = registry
        .execute_json(&list_call, ToolOutputFormat::Text, None, None, None, None)
        .expect("list_resources executes");
    assert!(
        listed.content.contains("readme"),
        "listing should name resources, got: {}",
        listed.content
    );

    let read_call = choreo_ai_protocols::ChatToolCall {
        id: "call_r2".to_string(),
        name: format!("mcp__{slug}__read_resource"),
        arguments_json: r#"{"uri": "file:///readme.txt"}"#.to_string(),
        caller: None,
    };
    let read = registry
        .execute_json(&read_call, ToolOutputFormat::Text, None, None, None, None)
        .expect("read_resource executes");
    assert!(
        read.content.contains("hello from a resource"),
        "read should return the resource text, got: {}",
        read.content
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

#[test]
#[ignore = "integration"]
fn mcp_list_change_is_forwarded_and_reregisters() {
    watchdog();

    // The fixture declares `tools.listChanged` and emits one tools list-changed
    // notification right after acknowledging the subscription, so the manager's
    // shared channel receives exactly one event.
    let (config_dir, slug) =
        write_single_server_config("lc", "modern-list-changed").expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let rx = manager
        .take_list_change_rx()
        .expect("a list-change channel is created for connected servers");

    let change = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("expected a forwarded list change");
    assert_eq!(change.slug, slug);
    assert_eq!(change.kind, choreo_mcp::McpListKind::Tools);

    // Rebuild into a fresh registry the way the daemon's list-change handler
    // does, and confirm the server's catalogue is re-registered.
    let mut rebuilt = choreo_daemon::tools::ToolRegistry::new();
    manager.refresh_server(&slug);
    manager.register_cached(&mut rebuilt);
    assert!(
        rebuilt
            .group_names()
            .iter()
            .any(|g| g == &format!("mcp/{slug}")),
        "the refreshed registry must re-register the server's group: {:?}",
        rebuilt.group_names()
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// A list change must re-list ONLY the changed server: the daemon's handler
/// calls `refresh_server(slug)` (one `tools/list`) and then rebuilds the
/// catalogue from cache (`register_cached`), so the unchanged server's tools are
/// reused without a second `tools/list`. Each fixture server appends one line to
/// its own `MCP_FIXTURE_LIST_LOG` per listing, so the line counts prove how many
/// times each was listed — no time-based wait.
#[test]
#[ignore = "integration"]
fn mcp_list_change_only_relists_the_changed_server() {
    watchdog();

    // A per-run directory holds each server's listing log so the two are told
    // apart by file, not by content.
    let dir = tempfile::tempdir().expect("log dir");
    let lc_log = dir.path().join("lc-lists.log");
    let other_log = dir.path().join("other-lists.log");

    // `lc` declares `tools.listChanged` (so it opens a subscription and the
    // manager forwards exactly one event); `other` is an ordinary server that
    // must not be re-listed by that event.
    let mut lc = fixture_entry("modern-list-changed");
    lc["env"] = serde_json::json!({ "MCP_FIXTURE_LIST_LOG": lc_log });
    let mut other = fixture_entry("modern");
    other["env"] = serde_json::json!({ "MCP_FIXTURE_LIST_LOG": other_log });

    let config_dir = write_daemon_config(&serde_json::json!({ "lc": lc, "other": other }))
        .expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let rx = manager
        .take_list_change_rx()
        .expect("a list-change channel is created for connected servers");

    let change = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("expected a forwarded list change");
    assert_eq!(change.slug, "lc");

    // Both servers were listed exactly once by the startup connect (`connect_all_blocking`).
    assert_eq!(
        count_lines(&lc_log),
        1,
        "the changed server lists once at startup"
    );
    assert_eq!(
        count_lines(&other_log),
        1,
        "the unchanged server lists once at startup"
    );

    // The daemon's list-change path: re-list only the changed server, then
    // rebuild the catalogue from cache.
    manager.refresh_server(&change.slug);
    let mut rebuilt = choreo_daemon::tools::ToolRegistry::new();
    manager.register_cached(&mut rebuilt);

    assert_eq!(
        count_lines(&lc_log),
        2,
        "the changed server must be re-listed by the refresh"
    );
    assert_eq!(
        count_lines(&other_log),
        1,
        "an unchanged server must NOT be re-listed by the refresh"
    );

    // The cached rebuild re-registers BOTH groups, identically to a full sweep.
    let groups = rebuilt.group_names();
    for slug in ["lc", "other"] {
        assert!(
            groups.iter().any(|g| g == &format!("mcp/{slug}")),
            "the cached rebuild must re-register mcp/{slug}: {groups:?}"
        );
    }

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// The number of lines in `path`, or 0 when it does not exist yet (a server
/// that never listed leaves no file).
fn count_lines(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

#[test]
#[ignore = "integration"]
fn mcp_startup_budget_bounds_slow_tool_listing() {
    watchdog();

    // The `slow-list` fixture handshakes promptly but never answers
    // `tools/list`. The server's own request timeout is 60 s, so a caller that
    // listed on its own thread (the pre-fix behaviour) would block for that
    // long; the startup budget must bound connect AND discovery together.
    let config_dir = tempfile::tempdir().expect("tempdir for config");
    let config_path = config_dir.path().join("choreographr");
    std::fs::create_dir_all(&config_path).expect("create config dir");
    let mcp_config = serde_json::json!({
        "mcpServers": {
            "wedged": {
                "command": FIXTURE_BIN,
                "args": ["slow-list"],
                "enabled": true,
                "timeout": 60
            }
        }
    });
    std::fs::write(
        config_path.join("mcp.json"),
        serde_json::to_string_pretty(&mcp_config).expect("serialize config"),
    )
    .expect("write mcp.json");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let start = std::time::Instant::now();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    // A short budget: the server answers `initialize` but parks on
    // `tools/list`, so discovery must be cut off by the connect budget rather
    // than the server's 60 s request timeout.
    manager.connect_all_blocking(&mut registry, Duration::from_secs(2));
    let elapsed = start.elapsed();

    // Bound well below the 60 s request timeout so the assertion proves the
    // connect budget (2 s) did the work, not the server's own timeout.
    assert!(
        elapsed < Duration::from_secs(6),
        "a blocking connect must bound slow discovery by its budget, took {elapsed:?}"
    );
    assert_eq!(
        manager.server_count(),
        0,
        "a server that never answers tools/list must be skipped, not registered"
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

#[test]
#[ignore = "integration"]
fn mcp_catalogue_refresh_is_bounded_by_the_refresh_deadline() {
    watchdog();

    // The fixture answers the FIRST `tools/list` (so the server connects and
    // registers normally) then parks on every later one. A catalogue refresh
    // re-lists it on the command loop, so the short catalogue-refresh deadline
    // must bound that re-listing rather than the server's 60 s request timeout.
    let (config_dir, slug) = write_single_server_config("refresh", "modern-slow-list-after-first")
        .expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    assert_eq!(
        manager.server_count(),
        1,
        "the server connects and lists once at startup"
    );

    let mut rebuilt = choreo_daemon::tools::ToolRegistry::new();
    let start = std::time::Instant::now();
    manager.refresh_server(&slug);
    manager.register_cached(&mut rebuilt);
    let elapsed = start.elapsed();

    // The refresh deadline is 3 s; the request timeout here is 10 s. Bound well
    // below the latter so the assertion proves the deadline did the work.
    assert!(
        elapsed < Duration::from_secs(6),
        "the catalogue refresh must bound a slow listing by its deadline, took {elapsed:?}"
    );
    assert!(
        rebuilt
            .group_names()
            .iter()
            .any(|g| g == &format!("mcp/{slug}")),
        "a server that misses the refresh deadline keeps its previous tools: {:?}",
        rebuilt.group_names()
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

#[test]
#[ignore = "integration"]
fn project_server_slug_maps_to_its_referencing_sessions() {
    watchdog();

    // A project whose `.mcp.json` declares the fixture server, so the server is
    // a session's PRIVATE project server (never in the daemon catalogue).
    let project = tempfile::tempdir().expect("project dir");
    let root = project.path();
    let server = serde_json::json!({
        "command": FIXTURE_BIN,
        "args": ["modern"],
        "protocol": "modern",
        "enabled": true,
        "timeout": 10
    });
    std::fs::write(
        root.join(".mcp.json"),
        serde_json::to_string(&serde_json::json!({ "mcpServers": { "proj": server } }))
            .expect("serialize .mcp.json"),
    )
    .expect("write .mcp.json");

    let mut manager = choreo_daemon::mcp::McpManager::empty();
    assert!(
        manager.sessions_for_slug("proj").is_empty(),
        "no session references the project server yet"
    );

    // A session that resolves its overlay references the project server.
    let _overlay = manager.ensure_session_blocking(7, Some(root), true, OVERLAY_BUDGET);
    assert!(
        manager.sessions_for_slug("proj").contains(&7),
        "a session holding the project server must be reported for its slug"
    );

    // Releasing the session drops it from the slug's referencing set (so a
    // later list change no longer refreshes it).
    manager.release_session(7);
    assert!(
        !manager.sessions_for_slug("proj").contains(&7),
        "releasing the session must drop it from the slug's referencing set"
    );

    drop(manager);
}

#[test]
#[ignore = "integration"]
fn mcp_shutdown_all_is_bounded_with_a_stubborn_server() {
    watchdog();

    // A server that ignores stdin EOF and never exits must not be able to wedge
    // `McpManager::shutdown_all`: each slot's `Drop` joins its dispatcher with a
    // bounded wait. `protocol` is left at the default (`auto`) so the legacy
    // `stubborn` fixture is reachable via the discover→initialize fallback.
    let config_dir = tempfile::tempdir().expect("tempdir for config");
    let config_path = config_dir.path().join("choreographr");
    std::fs::create_dir_all(&config_path).expect("create config dir");
    let mcp_config = serde_json::json!({
        "mcpServers": {
            "stubborn": {
                "command": FIXTURE_BIN,
                "args": ["stubborn"],
                "enabled": true,
                "timeout": 60
            }
        }
    });
    std::fs::write(
        config_path.join("mcp.json"),
        serde_json::to_string_pretty(&mcp_config).expect("serialize config"),
    )
    .expect("write mcp.json");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    assert_eq!(
        manager.server_count(),
        1,
        "the stubborn server should connect"
    );

    let start = std::time::Instant::now();
    drop(manager);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(15),
        "shutdown_all exceeded its bounded wait: {elapsed:?}"
    );

    choreo_daemon::mcp::config::set_test_config_root(None);
}

#[test]
#[ignore = "integration"]
fn mcp_progress_streams_through_the_wrapper() {
    watchdog();

    let (config_dir, slug) =
        write_single_server_config("prog", "modern-progress").expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let registry = Arc::new(registry);

    let call = choreo_ai_protocols::ChatToolCall {
        id: "call_p1".to_string(),
        name: format!("mcp__{slug}__progress"),
        arguments_json: "{}".to_string(),
        caller: None,
    };
    let (tx, rx) = crossbeam_channel::unbounded();
    let output = registry
        .execute_streaming_json(&call, ToolOutputFormat::Text, tx, None, None, None, None)
        .expect("progress tool executes");

    let chunks: Vec<String> = rx
        .try_iter()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect();
    assert!(
        chunks.iter().any(|c| c.contains("working")),
        "expected a streamed progress chunk, got: {chunks:?}"
    );
    assert!(
        output.content.contains("progress done"),
        "final output should carry the result, got: {}",
        output.content
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// Install the standard watchdog so a regression that hangs the MCP stack
/// aborts rather than wedging CI forever (the stdlib harness has no per-test
/// timeout), and isolate the suite's log directory (see [`isolate_log_dir`]).
fn watchdog() {
    isolate_log_dir();
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(120));
        eprintln!("mcp_integration: test exceeded 120s; aborting to avoid an indefinite hang");
        std::process::abort();
    });
}

/// Point the suite's log directory at a per-process temp dir (created lazily),
/// so a spawned MCP server's per-server log — resolved through
/// `choreo_shared::paths` in `mcp::config::server_log_path` — is written under
/// the system temp dir, never the developer's real `$XDG_STATE_HOME`.
///
/// The override is process-global, and cargo-nextest runs every test in its own
/// process, so each test gets its own dir. Idempotent within a process.
fn isolate_log_dir() {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let _ = DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("choreo-mcp-it-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        choreo_shared::paths::set_test_log_dir(Some(dir.clone()));
        dir
    });
}

/// Write an `mcp.json` whose `mcpServers` map is `servers`, into a fresh
/// config dir; returns the tempdir (kept alive by the caller).
fn write_daemon_config(
    servers: &serde_json::Value,
) -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
    let config_dir = tempfile::tempdir()?;
    let config_path = config_dir.path().join("choreographr");
    std::fs::create_dir_all(&config_path)?;
    std::fs::write(
        config_path.join("mcp.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": servers }))?,
    )?;
    Ok(config_dir)
}

/// A modern fixture server entry, with optional extra JSON keys merged in.
fn fixture_entry(scenario: &str) -> serde_json::Value {
    serde_json::json!({
        "command": FIXTURE_BIN,
        "args": [scenario],
        "protocol": "modern",
        "enabled": true,
        "timeout": 10
    })
}

/// A same-root re-resolve must REUSE the pooled project connection rather than
/// reconnect it. The fixture appends its pid to `MCP_FIXTURE_CONNECT_LOG` on
/// every startup, so counting the log lines proves how many connections were
/// actually opened — no time-based wait needed.
#[test]
#[ignore = "integration"]
fn same_root_re_resolve_reuses_connections() {
    watchdog();

    let project = tempfile::tempdir().expect("project dir");
    let root = project.path();
    let log_path = root.join("connects.log");
    let mut server = fixture_entry("modern");
    server["env"] = serde_json::json!({ "MCP_FIXTURE_CONNECT_LOG": log_path });
    std::fs::write(
        root.join(".mcp.json"),
        serde_json::to_string(&serde_json::json!({ "mcpServers": { "proj": server } }))
            .expect("serialize .mcp.json"),
    )
    .expect("write .mcp.json");

    let mut manager = choreo_daemon::mcp::McpManager::empty();

    let first = manager.ensure_session_blocking(7, Some(root), true, OVERLAY_BUDGET);
    assert!(
        first.statuses.iter().any(|s| s.slug == "proj"),
        "the project server must connect on the first resolve: {:?}",
        first.statuses
    );
    // A second resolve for the SAME root re-ensures and reuses the connection.
    let second = manager.ensure_session_blocking(7, Some(root), true, OVERLAY_BUDGET);
    assert!(
        second.statuses.iter().any(|s| s.slug == "proj"),
        "the reused server must still be present: {:?}",
        second.statuses
    );

    let connections = std::fs::read_to_string(&log_path)
        .expect("connect log")
        .lines()
        .count();
    assert_eq!(
        connections, 1,
        "a same-root re-resolve must reuse the pooled connection, not reconnect (started {connections} servers)"
    );

    drop(manager);
}

/// An UNTRUSTED project `.mcp.json` is merely reported; its slugs must NOT
/// suppress a daemon-tier `shared = false` server of the same name.
#[test]
#[ignore = "integration"]
fn untrusted_project_does_not_suppress_daemon_per_session_server() {
    watchdog();

    let mut daemon_server = fixture_entry("modern");
    daemon_server["shared"] = serde_json::json!(false);
    let config_dir = write_daemon_config(&serde_json::json!({ "stateful": daemon_server }))
        .expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    // A project declaring the SAME slug, left untrusted.
    let project = tempfile::tempdir().expect("project dir");
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string(
            &serde_json::json!({ "mcpServers": { "stateful": fixture_entry("modern") } }),
        )
        .expect("serialize"),
    )
    .expect("write .mcp.json");

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let overlay = manager.ensure_session_blocking(7, Some(project.path()), false, OVERLAY_BUDGET);

    assert!(
        overlay
            .ignored_project_servers
            .iter()
            .any(|s| s == "stateful"),
        "the untrusted project's slug must be reported as ignored: {:?}",
        overlay.ignored_project_servers
    );
    assert!(
        overlay
            .statuses
            .iter()
            .any(|s| s.slug == "stateful" && s.tier == "daemon"),
        "the daemon per-session server must still connect: {:?}",
        overlay.statuses
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// `/mcp reconnect <slug>` must rebuild a per-session (`shared = false`)
/// daemon-tier server's connection, not report it unknown.
#[test]
#[ignore = "integration"]
fn reconnect_rebuilds_a_daemon_per_session_slot() {
    watchdog();

    let mut server = fixture_entry("modern");
    server["shared"] = serde_json::json!(false);
    let config_dir =
        write_daemon_config(&serde_json::json!({ "stateful": server })).expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let overlay = manager.ensure_session_blocking(7, None, false, OVERLAY_BUDGET);
    assert!(
        overlay.statuses.iter().any(|s| s.slug == "stateful"),
        "the per-session server must connect first: {:?}",
        overlay.statuses
    );

    manager
        .reconnect("stateful")
        .expect("reconnect must rebuild a per-session slot");
    assert!(
        manager
            .session_status(7)
            .iter()
            .any(|s| s.slug == "stateful"),
        "the reconnected per-session server must still be present"
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// `/mcp reload` must drop a daemon `shared = false` slot whose config changed,
/// so the next resolve reconnects with the new config, and report the affected
/// session.
#[test]
#[ignore = "integration"]
fn reload_drops_a_changed_daemon_per_session_slot() {
    watchdog();

    let mut server = fixture_entry("modern");
    server["shared"] = serde_json::json!(false);
    let config_dir =
        write_daemon_config(&serde_json::json!({ "stateful": server })).expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let overlay = manager.ensure_session_blocking(7, None, false, OVERLAY_BUDGET);
    assert!(
        overlay.statuses.iter().any(|s| s.slug == "stateful"),
        "the per-session server must connect first: {:?}",
        overlay.statuses
    );

    // Rewrite the config with a changed value (the timeout).
    let mut changed = fixture_entry("modern");
    changed["shared"] = serde_json::json!(false);
    changed["timeout"] = serde_json::json!(20);
    std::fs::write(
        config_dir.path().join("choreographr").join("mcp.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { "stateful": changed } }))
            .expect("serialize"),
    )
    .expect("rewrite mcp.json");

    let outcome = manager.reload().expect("reload succeeds").0;
    assert!(
        outcome.summary.contains("1 restarted"),
        "a changed per-session server must count as restarted: {}",
        outcome.summary
    );
    assert!(
        outcome.affected_sessions.contains(&7),
        "the session that held the changed slot must be reported: {:?}",
        outcome.affected_sessions
    );
    assert!(
        manager.session_status(7).is_empty(),
        "the stale per-session slot must be dropped by reload"
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// `/mcp reload` must move a daemon server flipped from `shared = true` to
/// `shared = false` OUT of the shared pool. Leaving the stale daemon shared
/// slot would keep it registering its tools under `mcp/<slug>` in the daemon
/// catalogue while the per-session connection registers them again, yielding
/// duplicate tool names.
#[test]
#[ignore = "integration"]
fn reload_moves_a_shared_server_to_per_session() {
    watchdog();

    // Start as a daemon-tier SHARED server and connect it.
    let config_dir = write_daemon_config(&serde_json::json!({ "flip": fixture_entry("modern") }))
        .expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    assert_eq!(
        manager.server_count(),
        1,
        "the shared server must connect on startup"
    );

    // Flip it to per-session and reload.
    let mut per_session = fixture_entry("modern");
    per_session["shared"] = serde_json::json!(false);
    std::fs::write(
        config_dir.path().join("choreographr").join("mcp.json"),
        serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { "flip": per_session } }))
            .expect("serialize"),
    )
    .expect("rewrite mcp.json");

    let outcome = manager.reload().expect("reload succeeds").0;
    assert!(
        outcome.summary.contains("1 restarted"),
        "the flip must count as restarted: {}",
        outcome.summary
    );
    assert_eq!(
        manager.server_count(),
        0,
        "the stale shared slot must be dropped when the server becomes per-session"
    );

    // The next resolve connects it as a per-session server instead.
    let overlay = manager.ensure_session_blocking(7, None, false, OVERLAY_BUDGET);
    assert!(
        overlay.statuses.iter().any(|s| s.slug == "flip"),
        "the server must reconnect per-session on the next resolve: {:?}",
        overlay.statuses
    );
    assert!(
        manager.session_status(7).iter().any(|s| s.slug == "flip"),
        "the per-session connection must now be tracked"
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// A project server that fails to connect must NOT shadow the daemon-tier
/// group of the same slug.
#[test]
#[ignore = "integration"]
fn failed_project_connect_does_not_shadow_daemon_group() {
    watchdog();

    // A daemon-tier shared server that connects, so `mcp/shared` exists.
    let config_dir = write_daemon_config(&serde_json::json!({ "shared": fixture_entry("modern") }))
        .expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    // A project declaring the SAME slug with a command that cannot connect.
    let project = tempfile::tempdir().expect("project dir");
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string(&serde_json::json!({
            "mcpServers": { "shared": { "command": "/nonexistent-mcp-fixture-binary", "enabled": true, "timeout": 5 } }
        }))
        .expect("serialize"),
    )
    .expect("write .mcp.json");

    let mut registry = choreo_daemon::tools::ToolRegistry::new();
    let mut manager = choreo_daemon::mcp::McpManager::new_from_config();
    manager.connect_all_blocking(&mut registry, Duration::from_secs(30));
    let overlay = manager.ensure_session_blocking(7, Some(project.path()), true, OVERLAY_BUDGET);

    assert!(
        !overlay.shadowed_groups.contains("mcp/shared"),
        "a failed project connect must not shadow the daemon group: {:?}",
        overlay.shadowed_groups
    );

    drop(manager);
    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// A stored MCP OAuth grant brings its server up automatically.
///
/// A sign-in stores the grant, but the connection that failed with an
/// auth-required error predates it, so without an automatic reconnect the user
/// would have to run `/mcp reconnect <slug>` by hand. The fixture server
/// appends a line to `MCP_FIXTURE_CONNECT_LOG` on every startup, so the
/// reconnect is observable as a SECOND connect — no time-based wait. The
/// credential key the daemon persists is transport-agnostic
/// (`mcp:<slug>|<hash>`), so a stdio fixture exercises the key→slug→reconnect
/// path the same way an HTTP OAuth server would.
#[test]
#[ignore = "integration"]
fn storing_an_mcp_credential_reconnects_its_server() {
    watchdog();

    let log_dir = tempfile::tempdir().expect("log dir");
    let connect_log = log_dir.path().join("connects.log");
    let mut server = fixture_entry("modern");
    server["env"] = serde_json::json!({ "MCP_FIXTURE_CONNECT_LOG": connect_log });
    let config_dir =
        write_daemon_config(&serde_json::json!({ "docs": server })).expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));

    let (mut state, daemon_rx) = crate::common::test_daemon_state_pair();
    // Load the daemon-tier config so `docs` is known and connected once. The
    // connect is a background worker now, so pump its `McpConnected` through.
    state.handle_command(DaemonCommand::McpTierReload);
    crate::common::pump_until(&mut state, &daemon_rx, Duration::from_secs(30), |s| {
        s.mcp_connects_completed >= 1
    });
    assert_eq!(count_lines(&connect_log), 1, "docs connects once on reload");

    // Unlock so the credential save is accepted (a locked add is refused).
    let (bind_ack, _bind_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::BindKeystore {
        key: vec![7u8; 32],
        reply: None,
        ack: bind_ack,
    });
    assert!(!state.locked, "bind leaves the keystore unlocked");

    // Storing the grant for `docs` must reconnect it — a second connect.
    let (save_ack, _save_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::SaveCredential {
        service: "mcp:docs|abc123".to_string(),
        credential: ServiceCredential::OAuth {
            kind: OAuthKind::Mcp,
            issuer: Some("https://as.example".into()),
            resource: Some("https://example.com/mcp".into()),
            authorization_server: Some("https://as.example".into()),
            token_endpoint: None,
            refresh_encoding: None,
            refresh_token: Some("rt".into()),
            access_token: None,
            account_id: None,
            client_id: Some("client-1".into()),
            client_secret: None,
            granted_scopes: vec!["openid".into()],
            token_type: Some("Bearer".into()),
        },
        reply: None,
        ack: save_ack,
    });
    // Storing the grant schedules a background reconnect for `docs`; pump it
    // through the command loop before asserting (a second connect).
    crate::common::pump_until(&mut state, &daemon_rx, Duration::from_secs(30), |s| {
        s.mcp_connects_completed >= 2
    });

    assert_eq!(
        count_lines(&connect_log),
        2,
        "storing the grant must reconnect the server (a second connect)"
    );

    choreo_daemon::mcp::config::set_test_config_root(None);
}

/// After the keystore unlocks, an already-signed-in MCP server is brought up
/// automatically — the gap that leaves it dead after a daemon restart.
///
/// The daemon starts LOCKED and connects MCP servers before any grant is
/// decryptable, so an OAuth server's first connect fails and nothing retries
/// it. This proves the unlock tail reconnects `mcp:`-keyed servers: the fixture
/// appends to `MCP_FIXTURE_CONNECT_LOG` on every startup, so the reconnect is a
/// second connect.
#[test]
#[ignore = "integration"]
fn unlock_reconnects_signed_in_mcp_servers() {
    watchdog();

    let log_dir = tempfile::tempdir().expect("log dir");
    let connect_log = log_dir.path().join("connects.log");

    // Start with NO config so the manager does not know `docs` yet: the
    // credential is saved first, and the save-path reconnect (a no-op with no
    // configured server) must not disturb the connect count below.
    let empty = tempfile::tempdir().expect("empty config");
    choreo_daemon::mcp::config::set_test_config_root(Some(empty.path().to_path_buf()));

    let key = vec![7u8; 32];
    let (mut state, daemon_rx) = crate::common::test_daemon_state_pair();
    let (bind_ack, _bind_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::BindKeystore {
        key: key.clone(),
        reply: None,
        ack: bind_ack,
    });
    assert!(!state.locked, "bind leaves the keystore unlocked");

    // Persist an `mcp:`-keyed grant (no server configured yet, so no connect).
    let (save_ack, _save_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::SaveCredential {
        service: "mcp:docs|abc123".to_string(),
        credential: ServiceCredential::OAuth {
            kind: OAuthKind::Mcp,
            issuer: Some("https://as.example".into()),
            resource: Some("https://example.com/mcp".into()),
            authorization_server: Some("https://as.example".into()),
            token_endpoint: None,
            refresh_encoding: None,
            refresh_token: Some("rt".into()),
            access_token: None,
            account_id: None,
            client_id: Some("client-1".into()),
            client_secret: None,
            granted_scopes: vec!["openid".into()],
            token_type: Some("Bearer".into()),
        },
        reply: None,
        ack: save_ack,
    });

    // Now configure the fixture server and load it: `docs` connects once.
    let mut server = fixture_entry("modern");
    server["env"] = serde_json::json!({ "MCP_FIXTURE_CONNECT_LOG": connect_log });
    let config_dir =
        write_daemon_config(&serde_json::json!({ "docs": server })).expect("write config");
    choreo_daemon::mcp::config::set_test_config_root(Some(config_dir.path().to_path_buf()));
    state.handle_command(DaemonCommand::McpTierReload);
    crate::common::pump_until(&mut state, &daemon_rx, Duration::from_secs(30), |s| {
        s.mcp_connects_completed >= 1
    });
    assert_eq!(count_lines(&connect_log), 1, "docs connects on reload");

    // Relock, then unlock: the reconnect is gated on a REAL locked→unlocked
    // transition (a redundant re-unlock of an already-unlocked daemon must NOT
    // churn live servers). A restart comes up locked, so this mirrors it.
    let (lock_reply, _lock_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::Lock { reply: lock_reply });
    assert!(state.locked, "lock relatches the daemon");

    let (unlock_ack, _unlock_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::Unlock {
        private_key: key.clone(),
        reply: None,
        ack: unlock_ack,
    });
    assert!(!state.locked, "unlock leaves the daemon unlocked");
    // The unlock schedules the resync on a background worker; pump it through.
    crate::common::pump_until(&mut state, &daemon_rx, Duration::from_secs(30), |s| {
        s.mcp_connects_completed >= 2
    });
    assert_eq!(
        count_lines(&connect_log),
        2,
        "unlocking must reconnect the signed-in server (a second connect)"
    );

    // A redundant re-unlock of an already-unlocked daemon must NOT reconnect
    // again: the reconnect is gated on the locked→unlocked transition, so a
    // second client's auto-unlock does not churn the live connection.
    let (redundant_ack, _redundant_rx) = std::sync::mpsc::channel();
    state.handle_command(DaemonCommand::Unlock {
        private_key: key,
        reply: None,
        ack: redundant_ack,
    });
    assert_eq!(
        count_lines(&connect_log),
        2,
        "a redundant unlock must not reconnect (no third connect)"
    );

    choreo_daemon::mcp::config::set_test_config_root(None);
}
