//! `tokio` runtimes for the MCP client.
//!
//! The daemon (and this crate's blocking `McpServer::*` methods) is
//! synchronous, thread-based code; only `rmcp` is async. There is no
//! process-wide runtime: each MCP server gets its own `current_thread` runtime,
//! created at connect and moved into that server's dispatcher thread, which
//! drives it with `block_on`. The dispatcher's event loop, the spawned call
//! tasks, the `rmcp` service loop, the list-change listener, and the reconnect
//! task all run on that one thread, so an MCP server adds no worker threads of
//! its own.
//!
//! Code that runs outside any runtime (the unit tests, and any embedder driving
//! an async helper from a plain thread) runs its future on a throwaway
//! `current_thread` runtime via [`block_on`]; that runtime is built, driven, and
//! dropped within the call, so this crate spawns no `tokio` worker threads at
//! all.

use crate::error::McpError;

/// Build a `current_thread` runtime with the IO and time drivers enabled.
///
/// Fails only if the OS refuses the runtime's resources, surfaced as a
/// [`McpError`] rather than panicking so a caller can skip the server cleanly.
///
/// # Errors
///
/// Returns [`McpError::ProtocolError`] if `tokio::runtime::Builder` cannot
/// build the runtime.
fn build_current_thread_runtime() -> Result<tokio::runtime::Runtime, McpError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| McpError::ProtocolError(format!("failed to build MCP runtime: {e}")))
}

/// Build the `current_thread` runtime one server's dispatcher thread will own
/// and drive.
///
/// Called by `session::connect_with_auth` to drive the initial connect, then
/// moved into the spawned dispatcher thread. The runtime is never driven
/// concurrently: it is idle between the connect `block_on` and the dispatcher's
/// own `block_on`.
///
/// # Errors
///
/// Returns [`McpError::ProtocolError`] if the runtime cannot be built.
pub(crate) fn server_runtime() -> Result<tokio::runtime::Runtime, McpError> {
    build_current_thread_runtime()
}

/// Run `fut` to completion on a throwaway `current_thread` runtime.
///
/// The runtime is built, driven, and dropped within this call; no worker
/// threads are spawned. Available to callers outside any runtime (the unit tests
/// use it) so no process-wide runtime is needed.
///
/// Must NOT be called from inside an async context (a `tokio` runtime worker or
/// a task), because building and blocking on a runtime from within one panics
/// in `tokio`. The daemon's threads and the unit-test threads qualify.
///
/// # Errors
///
/// Returns [`McpError::ProtocolError`] if the runtime cannot be built.
pub fn block_on<F: std::future::Future>(fut: F) -> Result<F::Output, McpError> {
    let rt = build_current_thread_runtime()?;
    Ok(rt.block_on(fut))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_on_runs_a_future_on_a_throwaway_runtime() {
        let out = block_on(async { 42u8 }).expect("block_on builds a runtime");
        assert_eq!(out, 42);
    }

    #[test]
    fn block_on_returns_the_future_output() {
        let out = block_on(async { Ok::<_, &str>(7) }).expect("block_on builds a runtime");
        assert_eq!(out, Ok(7));
    }

    #[test]
    fn server_runtime_builds_and_drives_a_future() {
        let rt = server_runtime().expect("server runtime builds");
        assert_eq!(rt.block_on(async { 3 + 4 }), 7);
    }
}
