//! Shared scaffolding for daemon-level integration tests.
//!
//! End-to-end tests run the REAL daemon (`choreo_daemon::run_server`) with
//! both listeners (Unix socket + TCP/Noise) and drive it with the real
//! client library (`choreo_client_core::run_daemon_connection` /
//! `run_daemon_tcp_connection`). Every such test needs the same scaffolding:
//! a temp DB, a minimal [`DaemonState`], a temp socket path, an ACL TOML, a
//! free TCP port, and graceful shutdown via SIGINT. That scaffolding lives
//! here so the per-test files stay focused on what they exercise.
//!
//! This module is declared once, at the crate root of the single integration
//! binary (`tests/it/main.rs`), and the test modules reach it via
//! `use crate::common;`. An item unused by a particular test module (e.g.
//! `test_db` in the lifecycle test, or `SpawnedDaemon` until the
//! `daemon_client_*` tests land) would otherwise trip `dead_code`. The harness
//! is intentionally a superset of what any single test module uses.
// AGENTS.md permits unwrap/expect/panic in tests/ files, but clippy's
// allow-*-in-tests config is ATTRIBUTE-based: it covers a `#[test]` function's
// body and anything under a `#[cfg(test)]` module, and an integration-test module
// has neither (the target is compiled with `cfg(test)` set but carries no such
// attribute) — so this file's helper fns need a file-level allowance. It must
// stay FULFILLED: `#[expect]` warns when a listed lint never fires, which the
// gate's `-D warnings` makes fatal, so drop a name here in the change that
// removes its last use.
#![expect(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(dead_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use choreo_daemon::accounts::{AccountConfig, AccountManager};
use choreo_daemon::broadcast::LagLimits;
use choreo_daemon::db::Store;
use choreo_daemon::server::acl::SharedAcl;
use choreo_daemon::{DaemonState, run_server};
use choreo_keystore::ServiceCredential;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// A throwaway store for tests that need one directly. Built through the real
/// open path (`db::open_db_at`), so a test fixture is the same file the daemon
/// would produce — created, hardened, and schema-stamped.
pub fn test_db() -> Store {
    let dir = tempfile::tempdir().unwrap();
    choreo_daemon::db::open_db_at(
        &dir.path().join("state.redb"),
        choreo_daemon::DEFAULT_DB_CACHE_SIZE,
    )
    .unwrap()
}

/// Build a minimal [`DaemonState`] suitable for running the real server
/// under test. The `daemon_tx` channel is a dummy — `run_server` overwrites
/// it with the real command channel before serving.
pub fn test_daemon_state() -> DaemonState {
    test_daemon_state_with_limits(LagLimits::default())
}

/// Like [`test_daemon_state`], but returns the other end of the state's command
/// channel so a test can PUMP the async background-connect results back through
/// the command loop by hand: there is no real `run_server` loop in these tests,
/// so a `DaemonCommand::McpConnected` posted by a connect worker only lands once
/// the test dispatches it (see [`pump_until`]).
pub fn test_daemon_state_pair() -> (
    DaemonState,
    crossbeam_channel::Receiver<choreo_daemon::daemon::DaemonCommand>,
) {
    let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded();
    let mut state = test_daemon_state_with_limits(LagLimits::default());
    // Replace the dummy command sender with a live one whose receiver we keep.
    state.daemon_tx = daemon_tx;
    (state, daemon_rx)
}

/// Dispatch commands a background worker posted onto `rx` through
/// `state.handle_command` until `done(state)` holds or `timeout` elapses. This
/// stands in for the real command loop, which these tests do not run: it is how
/// an async connect's `DaemonCommand::McpConnected` reaches the state.
pub fn pump_until(
    state: &mut DaemonState,
    rx: &crossbeam_channel::Receiver<choreo_daemon::daemon::DaemonCommand>,
    timeout: Duration,
    mut done: impl FnMut(&DaemonState) -> bool,
) {
    let deadline = Instant::now() + timeout;
    while !done(state) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        match rx.recv_timeout(remaining) {
            Ok(cmd) => state.handle_command(cmd),
            Err(_) => return,
        }
    }
}

/// Like [`test_daemon_state`] but with injectable lag thresholds. The
/// default caps (64 MiB / 512 MiB) are far too large for a test to cross with
/// a few KiB of streamed output, so the eviction integration test builds its
/// daemon state through this seam with tiny caps (see
/// `tests/stream_integrity.rs`).
pub fn test_daemon_state_with_limits(limits: LagLimits) -> DaemonState {
    let (daemon_tx, _daemon_rx) = crossbeam_channel::unbounded();

    let dir = tempfile::tempdir().expect("tempdir");
    let db = Arc::new(
        choreo_daemon::db::open_db_at(
            &dir.path().join("state.redb"),
            choreo_daemon::DEFAULT_DB_CACHE_SIZE,
        )
        .expect("test database"),
    );
    let tool_registry = choreo_daemon::tools::ToolRegistry::new()
        .build()
        .into_shared();
    let config_dir = tempfile::tempdir().expect("tempdir for config");
    let accounts_path = config_dir.path().join("accounts.toml");
    // The stays-alive detail: account seeding (add/save) later rewrites the
    // accounts file, so its directory must outlive the state — forgetting
    // the TempDir leaks its cleanup, an acceptable cost in a test process.
    std::mem::forget(config_dir);

    DaemonState {
        next_session_id: 1,
        max_turns: 10,
        active_sessions: HashMap::new(),
        session_metadata: HashMap::new(),
        deleted_sessions: std::collections::HashSet::new(),
        children: HashMap::new(),
        accounts: AccountManager::load(&accounts_path).unwrap(),
        // Daemon-owned registry for NON-session clients (prefetch/maintenance);
        // sessions create their own registries at spawn time in unit tests.
        daemon_registry: choreo_ai_protocols::SocketRegistry::default(),
        session_registries: HashMap::new(),
        session_mcp_projects: HashMap::new(),
        credentials: HashMap::new(),
        access_tokens: HashMap::new(),
        dead_oauth: HashSet::new(),
        x_credentials: None,
        // Test daemons start locked, matching the production daemon.
        locked: true,
        // No binding in a fresh test DB.
        keystore_bound: false,
        db,
        tool_registry,
        tool_policy: choreo_daemon::tools::ToolPolicy::Full,
        platform_tool_bridge: None,
        daemon_tx,
        clients: HashMap::new(),
        global_lag: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        lag_limits: limits,
        // Production default. Tests that exercise the wedged-writer eviction
        // path override this on the returned state with a tiny timeout (see
        // `stream_integrity::evicts_client_that_stops_reading`) so they do not
        // have to wait out the real 5 s write timeout.
        peer_stall: Duration::from_secs(5),
        model_cache: HashMap::new(),
        model_prefetch_in_flight: HashSet::new(),
        mcp_manager: choreo_daemon::mcp::McpManager::empty(),
        pending_mcp_reconnects: std::collections::HashMap::new(),
        mcp_connects_completed: 0,
        mcp_trust: choreo_daemon::mcp::trust::McpTrustStore::load(
            accounts_path.with_file_name("trust.toml"),
        ),
        // The integration harness runs the real `run_server`, which spawns the
        // catalog-maintenance thread and fills this in; a dummy value here is
        // overwritten before any client connects.
        maintenance_tx: None,
        // Installed by run_server from the `acl` parameter.
        acl: None,
        catalog_paths: choreo_daemon::catalog::CatalogPaths::default(),
        catalog_applied_base: None,
        cache_warming: choreo_daemon::cache_warm::CacheWarmingConfig::default(),
    }
}

/// Seed `state` with a credentialed OpenAI-protocol account whose base URL
/// is a local mock server, plus (optionally) a fresh model-cache entry.
/// This replaces the old `state.providers` injection: provider clients are
/// now built lazily by the SESSION (via the daemon's `ResolveAccountCmd`),
/// against the session's own socket registry — so the injected ingredients
/// are the account config + decrypted key, exactly what production holds.
/// The warm model cache also suppresses the create-session background
/// prefetch (no stray mock hits) and lets `SetModel` validate locally.
pub fn seed_mock_account(state: &mut DaemonState, name: &str, base_url: String, models: &[&str]) {
    let mut config = AccountConfig::simple(name, "openai");
    config.base_url = Some(base_url);
    config.streaming = Some(true);
    // Fail fast instead of the provider-default timeouts.
    config.retry_max_attempts = Some(1);
    config.connect_timeout_secs = Some(5);
    config.request_timeout_secs = Some(30);
    config.total_timeout_secs = Some(60);
    state.accounts.add(config).expect("seed mock account");
    state.credentials.insert(
        name.to_string(),
        ServiceCredential::ApiKey {
            key: "test-key".to_string(),
        },
    );
    if !models.is_empty() {
        state.model_cache.insert(
            name.to_string(),
            (
                models
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>(),
                std::time::Instant::now(),
            ),
        );
    }
}

/// Poll `cond` every 10 ms until it returns `true`, panicking with a
/// descriptive message after ~5 s. Readiness checks must be bounded so a
/// wedged daemon fails the test loudly instead of hanging it forever.
/// Integration tests exercise the system boundary, so short sleeps are
/// acceptable here — but never unbounded ones.
fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(
            Instant::now() < deadline,
            "timed out after 5s waiting for {what}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// A running daemon under test with both the Unix-socket and TCP/Noise
/// listeners active. Spawns `run_server` in a background thread and waits
/// until both listeners are ready. Dropping it triggers graceful shutdown.
pub struct SpawnedDaemon {
    pub socket_path: std::path::PathBuf,
    pub tcp_addr: SocketAddr, // 127.0.0.1:<free port>
    pub server_pk: [u8; 32],  // X25519 public key of the server
    /// The ACL file the daemon loaded at startup — tests for ACL hot-reload
    /// rewrite this file and reconnect with newly-authorized clients.
    pub acl_path: std::path::PathBuf,
    handle: Option<thread::JoinHandle<std::io::Result<()>>>,
    _tmp: tempfile::TempDir, // keeps socket + ACL file alive
    /// Objects the daemon depends on for its lifetime (e.g. a
    /// `MockProvider` whose serve thread must outlive the daemon). Kept in
    /// the same struct so dropping the daemon also tears them down, in the
    /// right order (the `Drop` impl shuts the daemon down first).
    _keepalive: Vec<Box<dyn std::any::Any + Send>>,
}

impl SpawnedDaemon {
    /// Start a daemon whose Noise ACL authorizes exactly `authorized_pks`
    /// (an empty slice => empty ACL => every Noise connection rejected).
    ///
    /// Retries up to `START_ATTEMPTS` times: the ephemeral TCP port is chosen
    /// by binding `127.0.0.1:0`, reading the port, and *dropping* the probe so
    /// `run_server` can bind it. Under parallel load another process can grab
    /// that port in the window; `run_server` then fails fast on the bind error
    /// and the daemon dies before serving — which we detect as an early
    /// `handle` exit while waiting for readiness and recover from with a fresh
    /// tempdir/port/socket/state.
    pub fn start(authorized_pks: &[[u8; 32]]) -> Self {
        Self::start_with_state(|| (test_daemon_state(), Vec::new()), authorized_pks)
    }

    /// Like [`Self::start`] but builds each attempt's [`DaemonState`] from
    /// `build`, which may also hand back keep-alive objects (e.g. a
    /// `choreo_ai_protocols::test_utils::MockProvider` whose serve thread
    /// must outlive the daemon — see the `_keepalive` field). The factory is
    /// re-invoked per retry attempt because `run_server` consumes the state.
    pub fn start_with_state(
        build: impl Fn() -> (DaemonState, Vec<Box<dyn std::any::Any + Send>>) + Send + 'static,
        authorized_pks: &[[u8; 32]],
    ) -> Self {
        const START_ATTEMPTS: usize = 5;

        for attempt in 1..=START_ATTEMPTS {
            let (state, keepalive) = build();
            if let Some(daemon) = Self::try_start(state, keepalive, authorized_pks, attempt) {
                return daemon;
            }
        }
        panic!("failed to start test daemon after {START_ATTEMPTS} attempts");
    }

    /// One attempt at starting a daemon, or `None` when `run_server` fails to
    /// bind and report its TCP port (a Unix-socket or state error, or an
    /// unlikely bind failure) — so [`Self::start_with_state`] can retry with a
    /// fresh tempdir/socket/state (and, via `build`, a fresh keepalive).
    fn try_start(
        state: DaemonState,
        keepalive: Vec<Box<dyn std::any::Any + Send>>,
        authorized_pks: &[[u8; 32]],
        attempt: usize,
    ) -> Option<Self> {
        // Fresh Noise keypair for the server. `rand::rng()` is the
        // thread-local CSPRNG; `random_from_rng` fills the 32-byte secret
        // from it. The public half is what tests hand to the client side;
        // the secret half goes into `run_server` via `TransportSecretKey`.
        let server_sk = x25519_dalek::StaticSecret::random_from_rng(&mut rand::rng());
        let server_pk = x25519_dalek::PublicKey::from(&server_sk).to_bytes();
        let transport_sk = choreo_transport::key::TransportSecretKey::from(server_sk.to_bytes());

        // One temp dir holds the socket and the ACL file — keeping them
        // alive for the daemon's whole lifetime (the DB lives in its own
        // tempdir inside `test_daemon_state`).
        let tmp = tempfile::tempdir().expect("tempdir for daemon test");
        let socket_path = tmp.path().join("daemon.sock");
        let socket_str = socket_path
            .to_str()
            .expect("socket path must be valid UTF-8")
            .to_string();

        // Always write the ACL file — even when there are no authorized keys
        // — so `Acl::load` exercises its real TOML parsing path instead of
        // the file-not-found early return.
        let acl_path = tmp.path().join("authorized_clients.toml");
        let mut acl_toml = String::new();
        for pk in authorized_pks {
            let _ = write!(acl_toml, "[[client]]\npubkey = \"{}\"\n", BASE64.encode(pk));
        }
        std::fs::write(&acl_path, acl_toml).expect("write ACL file");
        let acl = SharedAcl::load(&acl_path);

        // Ask `run_server` to bind an OS-assigned loopback port and report the
        // address it ACTUALLY bound. Pre-binding a `:0` probe, reading its
        // port, and dropping it for `run_server` to re-bind leaves a window
        // where another test process steals that exact ephemeral port: our
        // `run_server` then fails to bind and exits, yet a readiness
        // `TcpStream::connect` would SUCCEED against the thief's listener,
        // handing back a daemon whose own accept loop never started (a Noise
        // handshake against the wrong server then fails fast, or a client's
        // `send` panics on the dead channel). Reporting the bound port removes
        // the window: the address we connect to is unambiguously this process's
        // listener.
        let tcp_addr_str = "127.0.0.1:0".to_string();
        // Carries the bound TCP address; disconnects if `run_server` returns
        // before binding (a Unix-socket or state error), which the readiness
        // wait treats as "retry".
        let (tcp_bound_tx, tcp_bound_rx) = crossbeam_channel::bounded::<SocketAddr>(1);

        let mut handle: Option<thread::JoinHandle<std::io::Result<()>>> =
            Some(thread::spawn(move || {
                run_server(
                    &socket_str,
                    state,
                    None,
                    Some(&tcp_addr_str),
                    transport_sk,
                    &acl,
                    false,
                    Some(tcp_bound_tx),
                )
            }));

        // Readiness, bounded: first the Unix socket file (created by the bind
        // inside `run_server`), then the TCP address it reports it bound, then
        // a connect probe to that address. A stuck daemon fails the test with a
        // clear message instead of hanging; one that exits before reporting
        // signals a retry.
        wait_until("daemon Unix socket", || socket_path.exists());

        // The address the server actually bound. If `run_server` returns before
        // reporting it (a Unix-socket or state error), the sender drops and this
        // errors — treat it as an early exit and retry.
        let tcp_addr = match tcp_bound_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(addr) => addr,
            Err(err) => {
                let result = handle
                    .take()
                    .expect("server thread must be present")
                    .join()
                    .expect("server thread panicked");
                tracing::warn!(
                    attempt,
                    ?result,
                    ?err,
                    "daemon exited before reporting its TCP port — retrying start"
                );
                return None;
            }
        };

        // Confirm the reported listener accepts, and keep watching for an early
        // exit (bound successfully, then crashed before serving). `tcp_addr` is
        // the address THIS process bound, so a successful connect is
        // unambiguously our own server. `handle` is an Option so the finished
        // branch can `take()` it (join consumes) while the success branch still
        // owns it for the daemon struct.
        let deadline = Instant::now() + Duration::from_secs(5);
        let ready = loop {
            if handle
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
            {
                let result = handle
                    .take()
                    .expect("server thread panicked")
                    .join()
                    .expect("server thread panicked");
                tracing::warn!(
                    attempt,
                    ?result,
                    "daemon exited early while waiting for readiness — retrying start"
                );
                break false;
            }
            if TcpStream::connect(tcp_addr).is_ok() {
                break true;
            }
            assert!(
                Instant::now() < deadline,
                "timed out after 5s waiting for daemon TCP listener"
            );
            thread::sleep(Duration::from_millis(10));
        };
        if ready {
            return Some(SpawnedDaemon {
                socket_path,
                tcp_addr,
                server_pk,
                acl_path: acl_path.clone(),
                handle,
                _tmp: tmp,
                _keepalive: keepalive,
            });
        }
        None
    }

    /// Gracefully shut the daemon down (SIGINT) and join the server thread.
    /// Idempotent. If the server thread already exited, just reclaims the
    /// `JoinHandle` result without sending a signal (sending SIGINT after the
    /// `signal_hook` handler is unregistered would kill the test process!).
    pub fn shutdown(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };

        if handle.is_finished() {
            // The server thread exited on its own (e.g. the test triggered
            // the shutdown path itself). Reclaim the JoinHandle result but
            // do NOT signal: run_server's signal_hook handler may already be
            // gone, and a stray SIGINT would then kill the test process.
            let result = handle.join().expect("server thread panicked");
            tracing::debug!(?result, "daemon server thread already finished");
            return;
        }

        // Graceful shutdown via SIGINT — the same pattern the lifecycle test
        // uses. rustix has no dedicated raise(); killing our own pid is the
        // same syscall sequence as raise(2) and delivers SIGINT to this
        // process, which run_server's signal handler is still registered for.
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::INT);
        let result = handle.join().expect("server thread panicked");
        if let Err(e) = result {
            panic!("run_server exited with an error during shutdown: {e}");
        }
    }

    /// Reclaim the server thread's `JoinHandle` without signaling or joining.
    /// For tests that deliver SIGINT themselves and poll — rather than join —
    /// the server thread, so a wedged shutdown fails the test instead of
    /// hanging the teardown's unbounded `handle.join()`.
    pub fn take_handle(&mut self) -> Option<thread::JoinHandle<std::io::Result<()>>> {
        self.handle.take()
    }

    /// Convenience: the socket path as a String for client APIs.
    pub fn socket_str(&self) -> String {
        self.socket_path
            .to_str()
            .expect("socket path must be valid UTF-8")
            .to_string()
    }
}

impl Drop for SpawnedDaemon {
    fn drop(&mut self) {
        // Tear the daemon down even when the test panics mid-way — a leaked
        // background server would keep the socket/port alive and flake the
        // next test.
        self.shutdown();
    }
}
