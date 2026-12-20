//! The stdio child-process transport for an MCP server.
//!
//! The transport itself is `rmcp`'s native
//! [`TokioChildProcess`]: it reads newline-delimited JSON with rmcp's built-in
//! per-line bound ([`MAX_STDIO_FRAME_BYTES`], rmcp's default line limit) and,
//! by default, gives the child its own process group on Unix (a Job Object on
//! Windows) so a launcher's descendants die with it on shutdown and drop. This
//! module only configures and spawns that transport: it builds the command,
//! strips the code-injection environment, applies the configured `env`/`cwd`,
//! captures `stderr` when a per-server log is configured, and hands the
//! transport to the engine.
//!
//! A server's own `stderr` capture (the size-capped, owner-only per-server log)
//! lives in the [`log`] child module, so this module stays focused on the spawn
//! configuration and the environment hygiene.

use crate::config::{McpServerConfig, McpTransport};
use crate::error::McpError;
use process_wrap::tokio::CommandWrap;
use rmcp::transport::child_process::TokioChildProcess;
use std::process::Stdio;

mod log;

/// Maximum size, in bytes, of a single newline-delimited JSON frame read from a
/// stdio server.
///
/// This aliases rmcp's default per-line bound rather than defining a local
/// cap: the stdio transport is rmcp's native child-process transport, and it
/// uses that default. A line larger than this is dropped by rmcp (logged and
/// the rest discarded without buffering) rather than growing memory without
/// limit.
pub const MAX_STDIO_FRAME_BYTES: usize = rmcp::transport::async_rw::DEFAULT_MAX_LINE_LENGTH;

/// Strip the code-injection environment variables from a child command, so an
/// untrusted stdio server does not inherit them from the daemon.
///
/// An MCP server is an untrusted, operator-configured (and, for a project tier,
/// checkout-provided) binary. It is spawned with the daemon's whole environment
/// minus the code-injection set — the canonical
/// [`choreo_sanitize::child_env::INJECTION_ENV_VARS`], the same list the daemon's
/// shell/exec tool strips. Those variables would let the dynamic loader or a
/// language runtime pull attacker-chosen code into the child. Applied to the
/// `std::process::Command` a `tokio::process::Command` wraps, before the config's
/// explicit `env` additions, so a config value can still set a variable it names.
///
/// # Residual environment exposure
///
/// Removing the injection set is *not* a full environment scrub: every other
/// variable the daemon process carries is still inherited by the child. A
/// blanket `env_clear()` would be worse than the cure — real servers rely on
/// inherited variables such as `PATH`, `HOME`, and `SSH_AUTH_SOCK` — so the
/// remaining environment is passed through untouched. The consequence is
/// explicit: **operators must not rely on the daemon's environment to carry
/// secrets to an MCP server.** Anything a server needs must be set via the
/// server's `env` in the MCP config, where the value (and any `${VAR}` expansion
/// it names) is scoped to that one server rather than leaked to every spawned
/// child.
pub fn sanitize_child_env(cmd: &mut std::process::Command) {
    choreo_sanitize::child_env::strip_injection_env(cmd);
}

/// Spawn the configured subprocess as rmcp's native child-process transport.
///
/// rmcp's builder leaves the default per-line bound in place and enables its
/// default process-tree cleanup, which places the child in its own process
/// group on Unix (a Job Object on Windows) so a launcher chain (`npx` → `node`)
/// is killed together on shutdown rather than orphaning the grandchild that
/// holds the pipe.
///
/// # Errors
///
/// Returns [`McpError::SpawnFailed`] when the subprocess cannot be spawned, and
/// [`McpError::ProtocolError`] when called for a non-stdio server.
pub(crate) fn spawn(config: &McpServerConfig) -> Result<TokioChildProcess, McpError> {
    let McpTransport::Stdio {
        command,
        args,
        env,
        cwd,
        log_path,
    } = &config.transport
    else {
        return Err(McpError::ProtocolError(
            "stdio::spawn called for a non-stdio server".into(),
        ));
    };

    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args);
    // An explicit executable + args only — never a shell string — so config
    // values cannot be reinterpreted as shell syntax.
    //
    // Strip the daemon's code-injection environment from the child (it would
    // otherwise inherit the daemon's whole environment), THEN apply the
    // config's explicit additions, so a config value can still set any
    // variable it names.
    sanitize_child_env(cmd.as_std_mut());
    for (key, value) in env {
        cmd.env(key, value);
    }
    // A configured working directory is applied to the child only; it must
    // exist, or the spawn fails with a clear error rather than the child
    // silently inheriting the daemon's cwd.
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    // rmcp's builder owns stdin/stdout piping and defaults stderr to inherited.
    // Capture stderr only when a per-server log is configured, so the server's
    // own logging otherwise reaches the daemon's stderr.
    let mut builder = TokioChildProcess::builder(CommandWrap::from(cmd));
    if log_path.is_some() {
        builder = builder.stderr(Stdio::piped());
    }
    // Do not override `max_line_length` or `process_tree_cleanup`: rmcp's
    // defaults are the bounded line cap and the process-group/Job-Object
    // cleanup this transport relies on.
    let (transport, stderr) = builder
        .spawn()
        .map_err(|e| McpError::SpawnFailed(e.to_string()))?;

    // With a per-server log configured, drain the child's stderr into it on a
    // dedicated blocking thread (never the rmcp sidecar runtime — see `log`).
    // The thread ends when the child closes stderr.
    if let Some(path) = log_path
        && let Some(stderr) = stderr
    {
        log::spawn_stderr_logger(stderr, path.clone());
    }

    Ok(transport)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::McpProtocolMode;
    use std::collections::HashMap;

    /// A non-stdio config must be rejected before any subprocess is spawned.
    #[test]
    fn spawn_rejects_a_non_stdio_config() {
        let config = McpServerConfig {
            slug: "remote".to_string(),
            transport: McpTransport::Http {
                url: "https://example.com/mcp".to_string(),
                headers: HashMap::new(),
                oauth: None,
            },
            enabled: true,
            timeout: None,
            protocol: McpProtocolMode::Auto,
            max_concurrent_calls: None,
            max_restarts: None,
            disabled_tools: Vec::new(),
        };

        let Err(err) = spawn(&config) else {
            panic!("an HTTP config is not a stdio server");
        };
        assert!(
            matches!(err, McpError::ProtocolError(_)),
            "expected ProtocolError, got: {err:?}"
        );
    }

    /// A missing executable surfaces as `SpawnFailed` rather than panicking.
    #[test]
    fn spawn_maps_a_missing_command_to_spawn_failed() {
        let config = McpServerConfig {
            slug: "missing".to_string(),
            transport: McpTransport::Stdio {
                command: "definitely-not-a-real-mcp-command-12345".to_string(),
                args: Vec::new(),
                env: HashMap::new(),
                cwd: None,
                log_path: None,
            },
            enabled: true,
            timeout: None,
            protocol: McpProtocolMode::Auto,
            max_concurrent_calls: None,
            max_restarts: None,
            disabled_tools: Vec::new(),
        };

        crate::runtime::init().expect("runtime init");
        let result =
            crate::runtime::block_on(async { spawn(&config) }).expect("sidecar runtime available");
        let Err(err) = result else {
            panic!("a missing executable must fail to spawn");
        };
        assert!(
            matches!(err, McpError::SpawnFailed(_)),
            "expected SpawnFailed, got: {err:?}"
        );
    }
}
