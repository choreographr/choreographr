use super::{
    SHELL_DEFAULT_TIMEOUT_MS, Tool, ToolExecError,
    context::ToolContext,
    shell_util::{format_shell_output, resolve_workdir, run_shell_streaming, spawn_with_watchdog},
};
use choreo_keystore::ServiceCredential;
use crossbeam_channel;
use schemars::JsonSchema;
use serde::Deserialize;
use std::path::Path;

/// Arguments for the `fish` tool ([`execute_fish_tool`]).
///
/// The command runs in a child `fish -c` process with the same sandboxing as
/// `sh` (timeout, env sanitization, output truncation, non-interactive stdin).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FishArgs {
    /// The fish command to execute (runs via `fish -c`)
    pub command: String,
    /// Working directory for the command (relative to the session working directory, or absolute)
    pub workdir: Option<String>,
    /// Timeout in milliseconds (default 30000; the daemon's outer deadline is raised to cover this when longer)
    pub timeout: Option<u64>,
}

pub(crate) struct FishShell;

impl Tool for FishShell {
    type Args = FishArgs;
    type Return = String;
    type Error = ToolExecError;

    fn name(&self) -> &'static str {
        "fish"
    }

    fn group(&self) -> &'static str {
        "shell"
    }

    fn description(&self) -> &'static str {
        "Execute a fish shell command. Supports fish pipes, globs, and variables. Prefer this over `exec` when you need fish shell features. Non-interactive only — commands that read from stdin will hang. For running a single program without shell features, use `exec` instead."
    }

    fn supports_streaming_output() -> bool {
        true
    }

    fn describe_invocation(&self, args: &Self::Args) -> String {
        let mut parts = vec![format!("Running fish command: `{}`.", args.command)];
        if let Some(ref wd) = args.workdir {
            parts.push(format!(" Working directory: `{wd}`."));
        }
        if let Some(timeout) = args.timeout {
            parts.push(format!(" Timeout: {timeout}ms."));
        }
        parts.concat()
    }

    fn execute(
        &self,
        args: Self::Args,
        _x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        _ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        execute_fish_tool(&args, working_dir)
    }

    fn execute_streaming(
        &self,
        args: Self::Args,
        _x_credentials: Option<&ServiceCredential>,
        working_dir: Option<&Path>,
        output_tx: crossbeam_channel::Sender<Vec<u8>>,
        _ctx: Option<&ToolContext>,
    ) -> Result<Self::Return, Self::Error> {
        let command = &args.command;
        let timeout_ms = args.timeout.unwrap_or(SHELL_DEFAULT_TIMEOUT_MS);
        let resolved = resolve_workdir(args.workdir.as_deref(), working_dir);

        let mut cmd = std::process::Command::new("fish");
        cmd.args(["-c", command])
            .current_dir(&resolved)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        run_shell_streaming(&mut cmd, command, timeout_ms, output_tx)
    }

    fn return_string(ret: &Self::Return) -> String {
        ret.clone()
    }
}

/// Run a command in `fish` and return its output.
///
/// # Errors
///
/// Returns Err if fish cannot be spawned, the command times out, or the
/// command exits non-zero.
pub fn execute_fish_tool(
    args: &FishArgs,
    working_dir: Option<&Path>,
) -> Result<String, ToolExecError> {
    let command = &args.command;
    let timeout_ms = args.timeout.unwrap_or(SHELL_DEFAULT_TIMEOUT_MS);

    let resolved = resolve_workdir(args.workdir.as_deref(), working_dir);

    let mut cmd = std::process::Command::new("fish");
    cmd.args(["-c", command])
        .current_dir(&resolved)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let (output, was_killed) = spawn_with_watchdog(&mut cmd, timeout_ms)?;

    Ok(format_shell_output(
        command, &output, timeout_ms, was_killed,
    ))
}

#[cfg(test)]
mod tests {
    use crate::tools::Tool;

    #[test]
    fn fish_tool_has_valid_metadata() {
        let tool = super::FishShell;
        assert_ne!(tool.name(), "");
        assert_ne!(tool.description(), "");
        let schema = tool.schema();
        assert!(schema.is_object());
    }
}
