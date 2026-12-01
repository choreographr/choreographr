//! Integration test: the daemon hot-reloads `authorized_clients.toml`.
//!
//! Starts the REAL daemon with one authorized client, connects it (IK over
//! TCP), then APPENDS a second client's key to the ACL file on disk. The
//! config watcher → `AclReload` → `SharedAcl::reload` chain must make the
//! second client's handshake succeed WITHOUT a daemon restart — the whole
//! point of the hot-reload (and the prerequisite for phase 5's `/acl add`
//! and phase 6's `choreographr acl-add`, which rely on the same chain).
//!
//! `#[ignore = "integration"]` per test discipline (real sockets, spawned daemon). Waiting
//! for the watcher is bounded POLLING: reconnect attempts in a deadline
//! loop — never a fixed sleep — so the test is as deterministic as the
//! filesystem event delivery allows and fails loudly on timeout.

// AGENTS.md permits unwrap/expect/panic in tests/ files, but clippy's
// allow-*-in-tests config only recognizes #[test]-annotated functions —
// helper fns in this file need this file-level allowance.
#![expect(clippy::unwrap_used)]
use crate::common;

use choreo_client_core::error::ClientError;
use choreo_client_core::run_daemon_tcp_connection;
use choreo_proto::{ClientMessage, ClientMessageType};
use choreo_transport::key::{ensure_transport_keypair, set_test_config_root};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(5);
/// Overall deadline for the watcher to observe the ACL edit and the command
/// loop to apply it. Generous: a healthy system lands in well under a
/// second, but notify latency on loaded CI boxes can spike.
const RELOAD_DEADLINE: Duration = Duration::from_secs(10);
/// Pause between connect attempts in the bounded retry loops below. The connect
/// round trip is the real pace and the deadline is the bound: each attempt dials
/// and runs a handshake (rejected within milliseconds while the reload has not
/// landed), so this step only keeps rejected attempts from firing back-to-back.
/// It is far below the watcher latency the loops wait out, so it adds no
/// measurable latency of its own.
const RETRY_STEP: Duration = Duration::from_millis(20);

/// Same client harness as `daemon_client_noise.rs` (`NoiseClient`), reduced
/// to what this test needs. The keypair override must be re-installed inside
/// the connection thread (thread-local) — see the doc comment there.
struct Client {
    from_ui: crossbeam_channel::Sender<ClientMessage>,
    /// The next per-connection request id (the front-end owns id allocation
    /// so replies correlate by id).
    next_id: Cell<u64>,
    rx: mpsc::Receiver<choreo_proto::DaemonMessage>,
    result_rx: mpsc::Receiver<Result<(), ClientError>>,
}

impl Client {
    fn connect(addr: &str, server_pk: &[u8; 32], key_dir: PathBuf) -> Self {
        let (from_ui, to_daemon) = crossbeam_channel::unbounded::<ClientMessage>();
        let (tx, rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let addr = addr.to_string();
        let server_pk = *server_pk;
        thread::spawn(move || {
            set_test_config_root(Some(key_dir));
            let result = run_daemon_tcp_connection(
                &addr,
                &server_pk,
                |m| {
                    let _ = tx.send(m);
                },
                to_daemon,
                None,
            );
            set_test_config_root(None);
            let _ = result_tx.send(result);
        });
        Client {
            from_ui,
            next_id: Cell::new(0),
            rx,
            result_rx,
        }
    }

    /// Frame `msg` with a fresh per-connection request id.
    fn frame(&self, msg: ClientMessageType) -> ClientMessage {
        let id = self.next_id.get();
        self.next_id.set(id.wrapping_add(1));
        ClientMessage::request(id, msg)
    }

    /// Whether the handshake succeeded and the encrypted channel answers a
    /// Ping. A rejected client (ACL miss) surfaces as a failed connection
    /// result within milliseconds of the dial — checked FIRST, so a refusal
    /// costs milliseconds, not a full Pong timeout; a live client waits for
    /// the Pong instead (its connection result only arrives at teardown).
    fn is_alive(&mut self) -> bool {
        if self
            .from_ui
            .send(self.frame(ClientMessageType::Ping))
            .is_err()
        {
            return false;
        }
        // Short bounded peek for a handshake rejection...
        if let Ok(result) = self.result_rx.recv_timeout(Duration::from_millis(500)) {
            return result.is_ok();
        }
        // ...otherwise the connection is (still) up: expect the Pong.
        matches!(
            self.rx.recv_timeout(TIMEOUT),
            Ok(m) if m.inner == choreo_proto::DaemonMessageType::Pong
        )
    }
}

/// Generate a client keypair into a fresh temp config root; return
/// `(key_dir, client_pk)`.
fn test_keypair() -> (tempfile::TempDir, [u8; 32]) {
    let key_dir = tempfile::tempdir().unwrap();
    set_test_config_root(Some(key_dir.path().to_path_buf()));
    let (_sk, client_pk) = ensure_transport_keypair().unwrap();
    set_test_config_root(None);
    (key_dir, client_pk)
}

#[test]
#[ignore = "integration"]
fn acl_edit_authorizes_new_client_without_restart() {
    use base64::Engine as _;
    let (key_dir_a, client_pk_a) = test_keypair();
    let (key_dir_b, client_pk_b) = test_keypair();
    let mut daemon = common::SpawnedDaemon::start(&[client_pk_a]);

    // Sanity: the second client is rejected BEFORE the edit (the ACL gates).
    {
        let mut rejected = Client::connect(
            &daemon.tcp_addr.to_string(),
            &daemon.server_pk,
            key_dir_b.path().to_path_buf(),
        );
        assert!(
            !rejected.is_alive(),
            "a client absent from the ACL must be rejected before the edit"
        );
    }

    // THE hot-reload trigger: append client B's key to the ACL file the
    // running daemon loaded. File format per server/acl.rs ([[client]] with
    // base64 pubkey) — the same the daemon wrote at startup.
    let existing = std::fs::read_to_string(&daemon.acl_path).expect("read ACL");
    let addition = format!(
        "[[client]]\npubkey = \"{}\"\n",
        base64::engine::general_purpose::STANDARD.encode(client_pk_b)
    );
    std::fs::write(&daemon.acl_path, format!("{existing}{addition}")).expect("append to ACL");

    // Bounded retry loop: each attempt either connects (the reload landed)
    // or fails fast (handshake rejected); the loop re-attempts until the
    // deadline. No fixed sleep — the connect round trip itself is the pace.
    let deadline = Instant::now() + RELOAD_DEADLINE;
    let mut connected = None;
    while Instant::now() < deadline {
        let mut client = Client::connect(
            &daemon.tcp_addr.to_string(),
            &daemon.server_pk,
            key_dir_b.path().to_path_buf(),
        );
        if client.is_alive() {
            connected = Some(client);
            break;
        }
        // Pace the retry: the attempt itself (dial + handshake, rejected
        // within milliseconds) does the work, and the deadline bounds the total.
        thread::sleep(RETRY_STEP);
    }

    let client_b = connected.expect("the ACL edit must authorize the new client without a restart");

    // Prove the channel is live, then clean shutdown.
    client_b
        .from_ui
        .send(client_b.frame(ClientMessageType::Ping))
        .expect("send over hot-authorized connection");
    assert_eq!(
        client_b.rx.recv_timeout(TIMEOUT).expect("Pong").inner,
        choreo_proto::DaemonMessageType::Pong
    );
    drop(client_b);

    // The FIRST client must still work — a reload must never disturb
    // already-authorized clients.
    let mut client_a = Client::connect(
        &daemon.tcp_addr.to_string(),
        &daemon.server_pk,
        key_dir_a.path().to_path_buf(),
    );
    assert!(
        client_a.is_alive(),
        "pre-existing authorized client must survive the reload"
    );

    daemon.shutdown();
    let _ = client_a.result_rx.recv_timeout(TIMEOUT);
}

/// THE /acl add enrollment path end to end: a LOCAL (Unix socket) client
/// sends `AclAdd` with a new client's public key, the daemon writes the ACL
/// entry + hot-reloads, and the new client connects over TCP WITHOUT a
/// daemon restart. This is the phase-5 flow that replaces the manual
/// file-edit from `acl_edit_authorizes_new_client_without_restart`.
#[test]
#[ignore = "integration"]
fn acl_add_from_local_client_enrolls_new_tcp_client() {
    use base64::Engine as _;
    use choreo_client_core::run_daemon_connection;
    let (_key_dir_a, client_pk_a) = test_keypair();
    let (key_dir_b, client_pk_b) = test_keypair();
    let mut daemon = common::SpawnedDaemon::start(&[client_pk_a]);

    // Local unix client: the trust approver. Carries a shutdown channel so
    // the reader can be severed deterministically at teardown (the daemon
    // does not close an idle connection just because the client's writer
    // side dropped).
    let (from_ui, to_daemon) = crossbeam_channel::unbounded();
    let (tx, rx) = mpsc::channel();
    let (unix_shutdown_tx, unix_shutdown_rx) = crossbeam_channel::bounded::<()>(1);
    let socket = daemon.socket_str();
    let unix_handle = thread::spawn(move || {
        run_daemon_connection(
            &socket,
            |m| {
                let _ = tx.send(m);
            },
            to_daemon,
            Some(unix_shutdown_rx),
        )
    });

    // Subscribe to activity broadcasts, exactly like the real TUI does at
    // startup — that is the channel the AclUpdated control broadcast rides.
    from_ui
        .send(ClientMessage::request(
            0,
            ClientMessageType::SubscribeAllActivity,
        ))
        .expect("subscribe to activity");

    let pubkey_b64 = base64::engine::general_purpose::STANDARD.encode(client_pk_b);
    // Sanity: client B is rejected BEFORE enrollment.
    {
        let mut rejected = Client::connect(
            &daemon.tcp_addr.to_string(),
            &daemon.server_pk,
            key_dir_b.path().to_path_buf(),
        );
        assert!(
            !rejected.is_alive(),
            "a client absent from the ACL must be rejected before /acl add"
        );
    }

    // Enroll client B via the LOCAL connection.
    from_ui
        .send(ClientMessage::request(
            1,
            ClientMessageType::AclAdd {
                pubkey: pubkey_b64.clone(),
            },
        ))
        .expect("send AclAdd");
    // The AclUpdated broadcast is written to this client's writer BEFORE the
    // direct AclAddResult reply (the broadcast happens inside the handler,
    // the reply after it returns), so accept both here and pin the ordering
    // fact; the direct reply is what ends the wait.
    let mut enrolled = false;
    loop {
        match rx.recv_timeout(TIMEOUT).expect("AclAdd reply").inner {
            choreo_proto::DaemonMessageType::AclUpdated { clients } => {
                assert_eq!(clients, 2, "the broadcast carries the new total");
                enrolled = true;
            }
            choreo_proto::DaemonMessageType::AclAddResult { ok, message: _ } => {
                assert!(ok, "/acl add from a local client must succeed");
                break;
            }
            choreo_proto::DaemonMessageType::CatalogUpdated { .. } => {}
            // The earlier SubscribeAllActivity request is acked with
            // `Accepted`; treat it as informational.
            choreo_proto::DaemonMessageType::Accepted { .. } => {}
            // The daemon pushes its current keystore status to every activity
            // subscriber on subscribe (like CatalogUpdated) and re-broadcasts
            // it on any keystore change, so an unsolicited `Keystore` can
            // arrive mid-wait — treat it as informational and keep going.
            choreo_proto::DaemonMessageType::Keystore { .. } => {}
            other => panic!("expected AclAddResult, got {other:?}"),
        }
    }
    let _ = enrolled;

    // The new client connects over TCP immediately — no daemon restart.
    let deadline = Instant::now() + RELOAD_DEADLINE;
    let mut connected = None;
    while Instant::now() < deadline {
        let mut client = Client::connect(
            &daemon.tcp_addr.to_string(),
            &daemon.server_pk,
            key_dir_b.path().to_path_buf(),
        );
        if client.is_alive() {
            connected = Some(client);
            break;
        }
        // Pace the retry (integration-test bounded wait; see the deadline).
        thread::sleep(RETRY_STEP);
    }
    let client_b = connected.expect("the enrolled client must connect without a daemon restart");
    client_b
        .from_ui
        .send(client_b.frame(ClientMessageType::Ping))
        .expect("send over enrolled connection");
    assert_eq!(
        client_b.rx.recv_timeout(TIMEOUT).expect("Pong").inner,
        choreo_proto::DaemonMessageType::Pong
    );
    drop(client_b);

    // Shut the daemon down FIRST: that closes every connection, so the unix
    // client's reader observes EOF and the thread exits (joining before the
    // shutdown would block forever on an idle open socket).
    daemon.shutdown();
    drop(from_ui);
    let _ = unix_shutdown_tx.send(());
    let _ = unix_handle.join().expect("unix client thread");
}
