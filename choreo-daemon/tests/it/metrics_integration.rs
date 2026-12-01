//! Prometheus `/metrics` endpoint integration test.
//!
//! Only compiles when the `metrics` feature is enabled (off by default; opt in
//! with `--features metrics`, as `scripts/release.sh` does). With the feature
//! off the daemon is built with no-op stubs and there is no HTTP server to
//! scrape, so this suite would have nothing to test.
#![cfg(feature = "metrics")]
// AGENTS.md permits unwrap/expect/panic in tests/ files, but clippy's
// allow-*-in-tests config is attribute-based and an integration-test module has
// no such attribute — so this file's helper fns need this file-level allowance.
#![expect(clippy::expect_used)]

use choreo_daemon::metrics;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long to keep trying to connect before declaring the server absent.
/// Generous: binding a loopback listener is immediate, so this only trips when
/// the server genuinely failed to start (and the failure message says so).
const STARTUP_DEADLINE: Duration = Duration::from_secs(10);

/// Pause between readiness attempts. Short enough that the wait is the
/// server's startup time rather than the step, long enough not to be a hot spin.
const RETRY_STEP: Duration = Duration::from_millis(5);

/// Start a metrics server on a free port, scrape `/metrics`, and verify
/// that the response contains the expected `OpenMetrics` format.
#[test]
#[ignore = "integration"]
fn metrics_server_serves_openmetrics_format() {
    let addr = free_loopback_addr();
    let shutdown = Arc::new(AtomicBool::new(false));

    metrics::init().unwrap();

    let srv_shutdown = Arc::clone(&shutdown);
    let server_handle = thread::spawn(move || {
        metrics::serve_metrics(addr, &srv_shutdown);
    });

    // Readiness is the connect itself: the listener is bound before the serve
    // loop starts, so a connection that completes means the server is up. No
    // startup guess, and a server that never appears fails with a clear message.
    assert!(
        wait_for_listener(addr),
        "metrics server did not accept a connection within {STARTUP_DEADLINE:?}"
    );

    // Send a raw HTTP GET request to /metrics.
    let response = fetch_metrics(&addr.to_string());
    assert!(
        response.is_some(),
        "expected a response from metrics server"
    );
    let response = response.unwrap();

    // Should contain the expected OpenMetrics header and our metrics.
    assert!(
        response.contains("text/plain; version=0.0.4"),
        "unexpected content type in response: {response}"
    );
    assert!(
        response.contains("# HELP choreo_sessions_active"),
        "missing HELP line: {response}"
    );
    assert!(
        response.contains("choreo_connections_total 0"),
        "expected connections counter: {response}"
    );

    // Shut down the metrics server and wait for it to exit.
    shutdown.store(true, Ordering::SeqCst);
    // Wake the accept loop so it observes the flag now instead of on its own
    // poll timeout: `recv_timeout` only returns on a complete request, so the
    // probe sends one (a bare connect would leave it blocked for the full tick).
    wake_server_for_shutdown(addr);
    let _ = server_handle.join();
}

/// Discover a free loopback port by binding an OS-assigned one and releasing it,
/// so the server can bind the same number.
///
/// The port is never fixed: two test processes binding one address conflict
/// exactly as two threads would, and `#[serial]` cannot serialize across
/// processes. `serve_metrics` binds its listener internally, so the port has to
/// be chosen before the call; the short window between the probe's release and
/// the server's bind is the cost of that, and a port lost in it shows up as a
/// failed readiness wait or a failed fetch rather than as a silently wrong
/// result.
fn free_loopback_addr() -> SocketAddr {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind loopback port probe");
    probe.local_addr().expect("probe local_addr")
}

/// Try to connect to `addr` until it accepts or `STARTUP_DEADLINE` passes.
/// Returns whether the listener came up in time.
fn wait_for_listener(addr: SocketAddr) -> bool {
    let deadline = Instant::now() + STARTUP_DEADLINE;
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(&addr, RETRY_STEP).is_ok() {
            return true;
        }
        thread::sleep(RETRY_STEP);
    }
    false
}

/// Hand the server one complete request so its `recv_timeout` returns
/// immediately, letting the shutdown flag be observed without waiting out the
/// poll interval. The response is irrelevant — the server is already shutting
/// down — so the socket is dropped as soon as the request is written.
fn wake_server_for_shutdown(addr: SocketAddr) {
    let Ok(mut stream) = TcpStream::connect(addr) else {
        return;
    };
    let _ = stream.write_all(b"GET /metrics HTTP/1.1\r\nConnection: close\r\n\r\n");
    let _ = stream.shutdown(Shutdown::Both);
}

/// Send a minimal HTTP GET request to the metrics server and return the
/// response body (header + body) as a string.
fn fetch_metrics(host: &str) -> Option<String> {
    let mut stream = TcpStream::connect(host).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let request = format!("GET /metrics HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    // Signal EOF on the write side so the server knows the request is complete.
    stream.shutdown(Shutdown::Write).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}
