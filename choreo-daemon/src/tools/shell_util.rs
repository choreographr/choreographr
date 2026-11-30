//! The shell tools' own half of process execution: which binary to run, how a
//! shell command's result is framed, and the stream budget that keeps the
//! recorded result byte-identical to what the client saw live.
//!
//! The process half — spawning, the pre-exec hardening, the platform kill
//! switches, the bounded pipe drains and the line merger — lives in
//! [`child`](super::child), which is the one way a tool spawns a subprocess.
//! The spawn helpers here (`spawn_with_watchdog`, [`spawn_with_streaming`],
//! [`run_shell_streaming`]) are thin wrappers that pass the shell group's policy
//! and then format the output; nothing in this module spawns, signals, or drains
//! a child itself.
//!
//! [`RecordFraming`] is the bridge between the two halves: it is derived from the
//! *shell record's* own framing (`$ {cmd}` header, exit-code footer, truncation
//! markers) and handed to [`child`](super::child) so the streamed budget excludes
//! exactly the bytes the record will add.

use super::child::{KillPolicy, OutputMode, SpawnSpec, Stop, run_child};
use super::{ToolExecError, finish_tool_output_sanitized};
use choreo_sanitize::TRUNCATION_SUFFIX;
use crossbeam_channel;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

/// Candidate file names PATH lookup would consider for `name`.
///
/// On Unix this is just the name itself (PATH entries are searched for an
/// exact, executable file). On Windows the loader resolves executables through
/// PATHEXT: a bare "nu" is really nu.exe / nu.cmd / nu.bat / ... — a plain
/// `dir.join("nu").is_file()` probe misses every installed binary — so each
/// PATHEXT extension is appended as a separate candidate. A name that already
/// carries an extension (e.g. "pwsh.exe") also matches its own bare entry first,
/// so callers may pass either form.
///
/// `pathext` is the raw PATHEXT value (`None` = unset); `windows` selects the
/// resolution mode so the extension logic stays unit-testable on Unix.
fn executable_candidate_names(name: &str, pathext: Option<&str>, windows: bool) -> Vec<String> {
    let mut candidates = vec![name.to_string()];
    if windows {
        // Windows' documented fallback when PATHEXT is unset (CreateProcess
        // itself only ever appends .exe, but PATHEXT governs cmd/PowerShell
        // resolution — cover both).
        let raw = pathext.unwrap_or(".COM;.EXE;.BAT;.CMD");
        for ext in raw.split(';') {
            let ext = ext.trim();
            if ext.is_empty() {
                continue;
            }
            // PATHEXT is case-insensitive but is_file() is not on all file
            // systems; canonicalize to lowercase (the real-world form).
            let ext = ext.to_ascii_lowercase();
            // Skip the extension when the name already ends with it
            // (case-insensitive) — appending would yield the pathological
            // "name.exe.exe".
            let candidate = format!("{name}{ext}");
            if !name.to_ascii_lowercase().ends_with(&ext) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// Check whether a binary with the given name exists somewhere in PATH.
///
/// Windows-aware: because PATHEXT resolution means an installed binary is almost
/// never a file literally named `nu` (it is `nu.exe`), every PATHEXT extension is
/// probed on Windows. Unix behavior is unchanged (exact name).
pub(crate) fn binary_exists(name: &str) -> bool {
    let windows = cfg!(windows);
    let pathext = std::env::var("PATHEXT").ok();
    let candidates = executable_candidate_names(name, pathext.as_deref(), windows);
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            candidates
                .iter()
                .any(|candidate| dir.join(candidate).is_file())
        })
    })
}

/// Resolve the working directory the child process should start in.
///
/// This only *resolves* the directory — it does not verify that it stays inside
/// the session working directory, and nothing in this crate confines the child.
/// Confinement is meant to be OS-level (Landlock on Linux, Seatbelt on macOS);
/// until that lands (see README → Future Functionality → Sandboxing) the session
/// working directory is a default, not a boundary, for anything a shell tool
/// spawns.
pub(crate) fn resolve_workdir(workdir: Option<&str>, working_dir: Option<&Path>) -> PathBuf {
    super::resolve_path(workdir.unwrap_or("."), working_dir)
}

/// Strip environment variables that could be used for code injection.
///
/// Delegates to the shared canonical list
/// ([`choreo_sanitize::child_env::INJECTION_ENV_VARS`]) so the shell/exec tool
/// and the MCP stdio child strip exactly the same set. This is the environment
/// half of [`child::setup_child`](super::child), which applies it to every child
/// a tool spawns.
pub(crate) fn sanitize_env(cmd: &mut Command) {
    choreo_sanitize::child_env::strip_injection_env(cmd);
}

/// Reserved bytes of record framing that `format_shell_output` will add around
/// a streamed body — the `$ {cmd}\n` header, the worst-case exit-code footer, and
/// the truncation markers. [`spawn_with_streaming`] subtracts this from the
/// stream budget so the cap `finish_tool_output_sanitized` applies at format time
/// is a no-op: the recorded body then contains exactly the bytes that were
/// streamed, truncation marker included.
///
/// A newtype (rather than a raw `usize`) so a caller cannot pass an arbitrary
/// reservation: [`RecordFraming::shell`] derives the value from the *same* display
/// command that [`run_shell_streaming`] passes to `format_shell_output`, so the
/// reserved and the actual framing cannot drift. Direct callers that format the
/// output themselves use [`RecordFraming::none`].
#[derive(Debug, Clone, Copy)]
pub struct RecordFraming(usize);

impl RecordFraming {
    /// No record framing: the stream caps at the full
    /// [`MAX_TOOL_OUTPUT_BYTES`](super::MAX_TOOL_OUTPUT_BYTES) budget (the caller
    /// formats the output without a reserved frame).
    #[must_use]
    pub const fn none() -> Self {
        Self(0)
    }

    /// Framing for `format_shell_output`'s `$ {display_cmd}\n` record, computed
    /// from the same display command that will be formatted.
    #[must_use]
    pub fn shell(display_cmd: &str) -> Self {
        Self(shell_output_framing_reservation(display_cmd))
    }

    /// The number of framing bytes reserved inside the stream budget.
    pub(crate) const fn bytes(self) -> usize {
        self.0
    }
}

/// Spawn the command, run its watchdog budget, and return the process output
/// along with a flag indicating whether the budget's kill landed.
///
/// The process side is [`run_child`]'s: child hardening, process-tree isolation
/// (a pidfd on Linux, a Job Object on Windows), and bounded drains, so a
/// surviving grandchild cannot hang the tool past the budget. `was_killed` is
/// true only when the timeout's signal actually landed — a command that finished
/// in the same instant keeps its real result.
///
/// `KillPolicy::hard` and no cancel signal are the caller contract until the
/// dispatcher wires one up: a shell tool has nothing to flush on a cancel that a
/// deadline kill does not cover, and the model-facing `timeout` argument *is* the
/// budget.
pub(crate) fn spawn_with_watchdog(
    cmd: &mut Command,
    timeout_ms: u64,
) -> Result<(Output, bool), ToolExecError> {
    let (output, stop) = run_child(SpawnSpec {
        cmd,
        budget: Duration::from_millis(timeout_ms),
        cancel: None,
        kill: KillPolicy::hard(),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    })?;
    Ok((output, matches!(stop, Some(Stop::TimedOut))))
}

/// Spawn the command with piped stdout/stderr and stream their lines through
/// `output_tx` in real time as the process produces them, returning the collected
/// output along with why it stopped.
///
/// Both streams are drained in background threads so the child can never block on
/// a full pipe buffer (the classic pipe deadlock), and **both are streamed**:
/// complete lines from either stream are forwarded through the same byte budget
/// in the order the child produced them, and the returned `Output.stdout` is
/// exactly that interleaved body (`stderr` is empty) — so `format_shell_output`'s
/// final body is byte-identical to what the client saw live. A tool that writes
/// its progress to stderr (cargo, nextest, make, …) therefore shows a live view
/// instead of appearing all at once when it exits.
///
/// `framing` reserves `format_shell_output`'s record framing (the `$ {cmd}\n`
/// prefix, the exit-code footer, and the truncation marker) *inside* the stream
/// budget so the final cap is a no-op and the recorded body contains exactly the
/// streamed bytes, even when the stream is truncated. [`run_shell_streaming`]
/// computes it via [`RecordFraming::shell`]; direct callers that format the output
/// themselves pass [`RecordFraming::none`].
///
/// A stop (a deadline here, a cancel once the dispatcher wires one) unwedges the
/// merger through its abort channel, so a stalled subscriber can never wedge the
/// tool past it.
///
/// # Errors
///
/// Returns Err if the child cannot be spawned, its pipes were not piped, or
/// waiting for it fails.
pub fn spawn_with_streaming(
    cmd: &mut Command,
    timeout_ms: u64,
    framing: RecordFraming,
    output_tx: crossbeam_channel::Sender<Vec<u8>>,
) -> Result<(Output, Option<Stop>), ToolExecError> {
    run_child(SpawnSpec {
        cmd,
        budget: Duration::from_millis(timeout_ms),
        cancel: None,
        kill: KillPolicy::hard(),
        output: OutputMode::Streamed(output_tx),
        framing,
    })
}

/// Bytes of record framing that [`format_shell_output`] adds around the streamed
/// body and that must therefore be reserved *inside* the stream budget: the
/// `$ {display_cmd}\n` header, the worst-case `\n\nExit code: N` footer (an i32
/// exit code is at most 11 chars), and the `...[truncated]` marker twice — once
/// for the stream's own marker (which rides in the recorded body) and once for the
/// room `finish_tool_output` holds back for its generic marker. Reserving them
/// keeps `finish_tool_output`'s cap a no-op, so the recorded result contains
/// exactly the bytes that were streamed — truncation marker included — and the
/// exit-code footer always survives (including the transcript re-cap in
/// `record_tool_completion`).
///
/// The header length is measured *after* `sanitize_transcript`: the whole record
/// is escaped before the cap, so Cf chars in the display command expand and must
/// be reserved at their escaped size or the cap could still re-cut the body.
fn shell_output_framing_reservation(display_cmd: &str) -> usize {
    // `format_shell_output` renders the footer as `\n` + `\nExit code: {code}`;
    // i32::MIN ("-2147483648") is the longest possible exit code.
    const WORST_CASE_FOOTER_LEN: usize = "\n\nExit code: -2147483648".len();
    let escaped_header_len = super::sanitize_transcript(&format!("$ {display_cmd}\n")).len();
    escaped_header_len + WORST_CASE_FOOTER_LEN + 2 * TRUNCATION_SUFFIX.len()
}

/// Convenience wrapper that combines [`spawn_with_streaming`] (which applies the
/// child hardening itself) and `format_shell_output` into a single call — used
/// by shell tool `execute_streaming` implementations to avoid repeating the same
/// spawn-and-format sequence across `sh`, `fish`, `nu`, and `exec`.
///
/// Reserves the record framing (`$ {cmd}\n` + exit-code footer + truncation
/// marker) inside the stream budget so the recorded body is byte-identical to the
/// live view even when the output is truncated.
///
/// The caller must have set `Stdio::piped()` on both stdout and stderr.
///
/// # Errors
///
/// Returns Err under the same conditions as [`spawn_with_streaming`] (spawn
/// failure, a wait failure).
pub fn run_shell_streaming(
    cmd: &mut Command,
    display_cmd: &str,
    timeout_ms: u64,
    output_tx: crossbeam_channel::Sender<Vec<u8>>,
) -> Result<String, ToolExecError> {
    // `RecordFraming::shell` derives the reservation from the SAME display command
    // passed to `format_shell_output` below, so the reserved and the actual framing
    // cannot drift.
    let (output, stop) = spawn_with_streaming(
        cmd,
        timeout_ms,
        RecordFraming::shell(display_cmd),
        output_tx,
    )?;
    Ok(format_shell_output(
        display_cmd,
        &output,
        timeout_ms,
        matches!(stop, Some(Stop::TimedOut)),
    ))
}

/// Format the tool output string for a shell-style command.
///
/// The body is sanitized for the transcript and capped with the exit code
/// reserved *inside* the budget (`finish_tool_output_sanitized`), so the
/// "Exit code" signal always survives — including the transcript re-cap in
/// `record_tool_completion`, which re-applies the cap after `sanitize_transcript`
/// (escaping expands Cf chars, so a raw near-cap body could otherwise push past
/// the budget and lose its tail).
pub(crate) fn format_shell_output(
    display_cmd: &str,
    output: &Output,
    timeout_ms: u64,
    was_killed: bool,
) -> String {
    if was_killed {
        return finish_tool_output_sanitized(
            &format!("$ {display_cmd}"),
            Some(format!(
                "\n[command timed out after {timeout_ms}ms]\n\nExit code: -1"
            )),
        );
    }
    // The streaming path folds stderr into `output.stdout` (see
    // `spawn_with_streaming`), so no copy is needed there; the buffered path
    // concatenates stdout then stderr into an owned buffer.
    let combined_str = if output.stderr.is_empty() {
        String::from_utf8_lossy(&output.stdout)
    } else {
        let mut combined = output.stdout.clone();
        combined.extend_from_slice(&output.stderr);
        std::borrow::Cow::Owned(String::from_utf8_lossy_owned(combined))
    };
    let exit_code = output.status.code().unwrap_or(-1);
    finish_tool_output_sanitized(
        &format!("$ {display_cmd}\n{combined_str}"),
        Some(format!("\nExit code: {exit_code}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn executable_candidate_names_unix_is_exact() {
        // Unix PATH lookup is exact-name; no extension probing.
        assert_eq!(executable_candidate_names("nu", None, false), vec!["nu"]);
        // PATHEXT must be ignored in Unix mode.
        assert_eq!(
            executable_candidate_names("nu", Some(".EXE;.CMD"), false),
            vec!["nu"]
        );
    }

    #[test]
    fn executable_candidate_names_windows_probes_pathext() {
        // Bare name (a file may exist without extension) plus every PATHEXT
        // entry, lowercased; the default when PATHEXT is unset.
        assert_eq!(
            executable_candidate_names("pwsh", None, true),
            vec!["pwsh", "pwsh.com", "pwsh.exe", "pwsh.bat", "pwsh.cmd"]
        );
        // Custom PATHEXT honored; empty entries skipped.
        assert_eq!(
            executable_candidate_names("nu", Some(".exe;.MSI;"), true),
            vec!["nu", "nu.exe", "nu.msi"]
        );
        // A name already carrying .exe dedupes (name+.exe == the bare entry);
        // the other extensions still append, matching real PATHEXT lookup.
        assert_eq!(
            executable_candidate_names("powershell.exe", None, true),
            vec![
                "powershell.exe",
                "powershell.exe.com",
                "powershell.exe.bat",
                "powershell.exe.cmd"
            ]
        );
    }

    #[test]
    fn format_shell_output_was_killed_shows_timeout() {
        let output = Output {
            stdout: b"some output".to_vec(),
            stderr: b"".to_vec(),
            status: std::process::ExitStatus::from_raw(0),
        };
        let result = format_shell_output("sleep 10", &output, 5000, true);
        assert!(result.contains("timed out after 5000ms"));
        assert!(result.contains("Exit code: -1"));
    }

    #[test]
    fn format_shell_output_not_killed_shows_exit_code() {
        let output = Output {
            stdout: b"hello\nworld".to_vec(),
            stderr: b"".to_vec(),
            status: std::process::ExitStatus::from_raw(0),
        };
        let result = format_shell_output("echo hello", &output, 5000, false);
        assert!(!result.contains("timed out"));
        assert!(result.contains("hello"));
        assert!(result.contains("world"));
        assert!(result.contains("Exit code: 0"));
    }

    #[test]
    fn format_shell_output_includes_stderr() {
        // On Linux, the raw status encodes the exit code in bits 8-15.
        // `from_raw(1 << 8)` means exit code 1 (normal exit).
        let output = Output {
            stdout: b"stdout".to_vec(),
            stderr: b"stderr".to_vec(),
            status: std::process::ExitStatus::from_raw(1 << 8),
        };
        let result = format_shell_output("cmd", &output, 1000, false);
        assert!(result.contains("stdout"));
        assert!(result.contains("stderr"));
        assert!(result.contains("Exit code: 1"));
    }

    #[test]
    fn framing_reservation_covers_prefix_footer_and_markers() {
        // The reservation must cover the `$ {cmd}\n` prefix plus the longest
        // possible exit-code footer plus both truncation markers, so the stream
        // budget keeps `finish_tool_output` from re-cutting the recorded body (the
        // byte-identical guarantee under truncation).
        let prefix = "$ echo\n".len();
        let worst_footer = "\n\nExit code: -2147483648".len();
        assert_eq!(
            shell_output_framing_reservation("echo"),
            prefix + worst_footer + 2 * TRUNCATION_SUFFIX.len()
        );
        // Sanity: the framing is small relative to the budget.
        assert!(
            shell_output_framing_reservation("echo") < crate::tools::MAX_TOOL_OUTPUT_BYTES / 100
        );

        // A Cf char in the display command expands when escaped; the reservation
        // must cover the escaped header or the final cap could still re-cut the
        // body.
        assert!(
            shell_output_framing_reservation("echo\u{200b}")
                > shell_output_framing_reservation("echo"),
            "Cf chars in the display command must be reserved at escaped size"
        );
    }
}
