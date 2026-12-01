//! Reproduction tests for the "Ctrl+C stops working after client
//! connections" bug report.
//!
//! Scenario from the bug report: a freshly started daemon exits cleanly on
//! SIGINT, but after one or more clients have connected and disconnected the
//! same SIGINT no longer terminates the process (the operator has to force
//! kill it).
//!
//! These tests run the REAL `run_server` and deliver a real SIGINT to the
//! test process (the same delivery path as pressing Ctrl+C in a terminal,
//! since the test process IS the daemon's process — the `signal_hook` handler
//! is registered in-process). They then POLL the server thread's exit with a
//! hard deadline instead of joining it, so a wedged shutdown fails the test
//! loudly instead of hanging the suite forever.
//!
//! These tests rely on an ordering guarantee in `run_server` (server/lifecycle.rs):
//! the SIGINT/SIGTERM handler is registered **synchronously** on the `run_server`
//! thread *before* the Unix socket is bound (and before the TCP listener is made
//! connectable) — so once the harness's readiness gate passes (socket file
//! exists AND a TCP connect succeeds), the handler is already installed. That is
//! what makes delivering SIGINT with no startup `sleep` safe: a SIGINT cannot
//! land in an uninstalled-handler window and kill the test process with the
//! kernel's default action. See the registration site in `run_server` for the
//! full rationale.
//!
//! Belongs to the `#[ignore = "integration"]` integration suite (real sockets, real signal
//! delivery, real threads).
//!
//! Each test that opens a connection first waits for the daemon to finish with
//! it, because the bug is about the state left AFTER a completed disconnect. The
//! wait is an event where one exists: the two raw-socket tests keep their read
//! half open and wait for the daemon to close its side (see
//! [`wait_for_daemon_close`]). The two that drive the connection through the
//! client library fall back to a short bounded settle, because that library owns
//! the socket and the only cheap round trip available (`Ping`/`Pong`) is answered
//! on the connection thread rather than by the daemon command loop — see
//! [`DISCONNECT_SETTLE`].

// AGENTS.md permits unwrap/expect/panic in tests/ files, but clippy's
// allow-*-in-tests config only recognizes #[test]-annotated functions —
// helper fns in this file need this file-level allowance.
#![expect(clippy::expect_used, clippy::panic)]
use choreo_client_core::run_daemon_connection;
use choreo_proto::{
    ClientMessage, ClientMessageType, DaemonMessage, DaemonMessageType, SessionEvent,
};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::common;

/// How long to wait for the daemon's server thread to exit after SIGINT.
/// A healthy shutdown takes well under a second (empty daemon); the drain
/// graces sum to a few seconds at most. Anything past this is the wedge.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(20);

/// How long to wait for the daemon to close its side of a raw connection.
///
/// Generous next to the measured latency (a few milliseconds; the Unix accept
/// loop picks the connection up on its own poll tick), because this is a
/// liveness bound, not a timing assertion: it only has to fail loudly instead
/// of hanging if the close never comes.
const DAEMON_CLOSE_DEADLINE: Duration = Duration::from_secs(10);

/// How long to let the daemon run its disconnect cleanup (detach,
/// `ClientDisconnected`, client-map removal, writer drain) before the signal,
/// for the tests that drive the connection through the client library.
///
/// Those two tests have no in-process witness of that cleanup: `Ping` is
/// answered by the connection thread itself rather than by the daemon command
/// loop (so a later `Pong` says nothing about the loop having advanced past the
/// earlier `ClientDisconnected`), and `run_daemon_connection` owns the socket,
/// so this side cannot observe the daemon closing it — unlike the two
/// raw-socket tests, which wait on exactly that close and need no settle at all
/// (see [`wait_for_daemon_close`]). Measured from the client's close to the
/// connection threads' exit — the same cleanup, observed on the ping/pong path —
/// both on an idle box and with every core loaded: median ~5 ms, worst ~10 ms.
/// This value is several times that.
const DISCONNECT_SETTLE: Duration = Duration::from_millis(50);

/// Wait for the daemon to close its side of `stream`, which it does only after
/// its connection cleanup has run: `cleanup_client` sends `ClientDisconnected`,
/// drops its writer sink, and joins the writer thread before the connection
/// thread returns and releases the last handle to the socket. An EOF (or a
/// reset) here is therefore a genuine happens-before witness of a completed
/// disconnect, which is the state these tests put SIGINT into.
///
/// Bounded, so a daemon that never closes fails the test with a clear message
/// instead of hanging it: a read timeout is the only error treated as failure.
fn wait_for_daemon_close(stream: &mut UnixStream) {
    stream
        .set_read_timeout(Some(DAEMON_CLOSE_DEADLINE))
        .expect("set read timeout on the test socket");
    let mut buf = [0u8; 64];
    loop {
        match stream.read(&mut buf) {
            // EOF: the daemon's side is closed.
            Ok(0) => return,
            // No protocol traffic is expected on these paths; drain anything
            // unexpected and keep waiting for the close.
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                panic!("daemon did not close its side within {DAEMON_CLOSE_DEADLINE:?}");
            }
            // A reset means the daemon closed with our unread bytes still in
            // its buffer: the close this waits for, reported as an error.
            Err(_) => return,
        }
    }
}

/// Deliver SIGINT to our own process (the daemon's `signal_hook` handler is
/// registered in-process) and poll — never join — the server thread until it
/// exits or the deadline passes. Returns `true` when it exited in time.
fn sigint_and_wait(daemon: &mut common::SpawnedDaemon) -> bool {
    // Take the handle out so `SpawnedDaemon::drop` doesn't ALSO signal/join
    // (and hang the test teardown) if the shutdown wedged.
    let handle = daemon.take_handle();
    let Some(handle) = handle else {
        return true; // already exited
    };
    // The same syscall sequence as raise(2)/Ctrl+C in the foreground group:
    // the daemon's in-process signal_hook iterator is registered for SIGINT.
    let _ = rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::INT);
    let deadline = Instant::now() + SHUTDOWN_DEADLINE;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            // Detach: the test process exits when the test binary finishes,
            // so a wedged server thread doesn't block the runner.
            eprintln!("DAEMON DID NOT EXIT within {SHUTDOWN_DEADLINE:?} after SIGINT");
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let result = handle.join().expect("server thread panicked");
    if let Err(e) = result {
        panic!("run_server exited with an error during shutdown: {e}");
    }
    true
}

/// CONTROL: a fresh daemon with zero connections must exit promptly on
/// SIGINT (the bug report confirms this works in the field).
///
/// This is the regression test for the startup-ordering race: it is the only
/// test here that signals with NO `sleep` after readiness, so it is the one
/// that would expose a handler installed later than the readiness the harness
/// observes. It is safe only because `run_server` registers the handler before
/// binding the socket (see the file-level note).
#[test]
#[ignore = "integration"]
fn sigint_exits_fresh_daemon_with_no_connections() {
    let mut daemon = common::SpawnedDaemon::start(&[]);
    assert!(
        sigint_and_wait(&mut daemon),
        "fresh daemon must exit on SIGINT"
    );
}

/// A client that connects, exchanges a Ping/Pong, and disconnects cleanly —
/// the minimal "opened and closed a connection" from the bug report.
#[test]
#[ignore = "integration"]
fn sigint_exits_after_ping_pong_connect_and_disconnect() {
    let mut daemon = common::SpawnedDaemon::start(&[]);
    {
        let (tx, rx) = mpsc::channel::<DaemonMessage>();
        let (from_ui, to_daemon) = crossbeam_channel::unbounded::<ClientMessage>();
        let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
        let socket = daemon.socket_str();
        let handle = thread::spawn(move || {
            run_daemon_connection(
                &socket,
                move |m| {
                    let _ = tx.send(m);
                },
                to_daemon,
                Some(shutdown_rx),
            )
        });
        from_ui
            .send(ClientMessage::request(0, ClientMessageType::Ping))
            .expect("send ping");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).expect("pong").inner,
            DaemonMessageType::Pong
        );
        // Clean disconnect: stop the writer, sever the socket, join.
        drop(from_ui);
        let _ = shutdown_tx.send(());
        handle.join().expect("client thread").expect("clean close");
    }

    // A disconnect has no in-process witness on this path: `Ping` is answered
    // on the connection thread, so a `Pong` proves nothing about the daemon
    // command loop, and the client library owns the socket. A short bounded
    // settle stands in for "the disconnect has been processed" — the bug is
    // about the state left behind AFTER a completed disconnect (see
    // `DISCONNECT_SETTLE` for the measured latency behind the value).
    thread::sleep(DISCONNECT_SETTLE);

    assert!(
        sigint_and_wait(&mut daemon),
        "daemon must exit on SIGINT after a completed client connection"
    );
}

/// A client that connects, CREATES a session (the default tool-group set),
/// and disconnects — leaving a live session thread behind, as the phone/local
/// TUI flow does. The session thread persists after the client is gone.
#[test]
#[ignore = "integration"]
fn sigint_exits_after_create_session_connect_and_disconnect() {
    let mut daemon = common::SpawnedDaemon::start(&[]);
    {
        let (tx, rx) = mpsc::channel::<DaemonMessage>();
        let (from_ui, to_daemon) = crossbeam_channel::unbounded::<ClientMessage>();
        let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
        let socket = daemon.socket_str();
        let handle = thread::spawn(move || {
            run_daemon_connection(
                &socket,
                move |m| {
                    let _ = tx.send(m);
                },
                to_daemon,
                Some(shutdown_rx),
            )
        });
        from_ui
            .send(ClientMessage::request(
                0,
                ClientMessageType::CreateSession {
                    title: Some("repro".into()),
                    parent_session_id: None,
                    working_dir: None,
                    context_config: None,
                    account_name: None,
                    selected_model: None,
                    reasoning_effort: None,
                },
            ))
            .expect("send create session");
        // Wait for the create reply (it follows the direct-reply path), so
        // the session thread is up before the client goes away. A short
        // per-iteration timeout keeps the loop responsive to the deadline, but a
        // timeout only means "no message yet" — under full-suite load the reply
        // can take longer than one slice, so keep waiting until the deadline
        // rather than stopping at the first empty read. Only a closed channel
        // (the connection thread has exited) means no reply can ever arrive.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut created = false;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(msg)
                    if matches!(
                        msg.inner,
                        DaemonMessageType::Session {
                            event: SessionEvent::SessionCreatedForRequester { .. },
                            ..
                        }
                    ) =>
                {
                    created = true;
                    break;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(created, "session was never created");
        // Clean disconnect: stop the writer, sever the socket, join.
        drop(from_ui);
        let _ = shutdown_tx.send(());
        handle.join().expect("client thread").expect("clean close");
    }

    // Same settle as the ping/pong test above: the session thread outlives the
    // client, so there is no close for this side to observe either.
    thread::sleep(DISCONNECT_SETTLE);

    assert!(
        sigint_and_wait(&mut daemon),
        "daemon must exit on SIGINT after a session was created and the client left"
    );
}

/// A raw connect + close with NO protocol traffic at all: the accept path
/// runs, the connection thread starts and immediately sees EOF.
#[test]
#[ignore = "integration"]
fn sigint_exits_after_bare_connect_and_close() {
    let mut daemon = common::SpawnedDaemon::start(&[]);
    {
        let mut stream = UnixStream::connect(&daemon.socket_path).expect("connect");
        // Half-close the write side (EOF to the daemon) but keep the read half:
        // the daemon closing its own side is then the witness that its
        // connection cleanup — accept path, `ClientDisconnected`, writer drain
        // — completed. No fixed wait is needed because the close is the event.
        stream.shutdown(Shutdown::Write).expect("half-close");
        wait_for_daemon_close(&mut stream);
    }
    assert!(
        sigint_and_wait(&mut daemon),
        "daemon must exit on SIGINT after a bare connect/close"
    );
}

/// A connect that never sends a valid preamble (the TCP-path failure mode,
/// driven over the Unix socket here as the cheapest equivalent: connect and
/// write one garbage byte, then close).
#[test]
#[ignore = "integration"]
fn sigint_exits_after_garbage_byte_connect_and_close() {
    let mut daemon = common::SpawnedDaemon::start(&[]);
    {
        let mut stream = UnixStream::connect(&daemon.socket_path).expect("connect");
        stream.write_all(&[0xFF]).expect("write garbage");
        // Same witness as the bare connect: the daemon's close (after it
        // rejects the preamble and cleans the connection up) is the event the
        // signal must wait for, so no fixed wait is needed.
        stream.shutdown(Shutdown::Write).expect("half-close");
        wait_for_daemon_close(&mut stream);
    }
    assert!(
        sigint_and_wait(&mut daemon),
        "daemon must exit on SIGINT after a garbage-byte connect/close"
    );
}
