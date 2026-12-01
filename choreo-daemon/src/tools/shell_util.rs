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
//! `ShellRun` carries the two numbers a shell call runs under — its budget and
//! its cancel signal — resolved once per call from the tool's context
//! ([`context::ToolContext`](super::context::ToolContext)), so all five shell
//! tools (buffered and streaming) agree on both. The policy is the same
//! everywhere: `SIGTERM` with a one-second grace on a cancel, `SIGKILL` at once
//! on an expired deadline.
//!
//! [`RecordFraming`] is the bridge between the two halves: it is derived from the
//! *shell record's* own framing (`$ {cmd}` header, exit-code footer, truncation
//! markers) and handed to [`child`](super::child) so the streamed budget excludes
//! exactly the bytes the record will add.

use super::cancel::CancelSignal;
use super::child::{KillPolicy, OutputMode, SpawnSpec, Stop, clamp_to_remaining, run_child};
// Re-exported so `tools::shell_util::RecordFraming` resolves: the newtype belongs
// to the spawn primitive (it is a field of [`SpawnSpec`]), but the value the shell
// group reserves is derived from its own record format, which is this module's
// concern.
pub use super::child::RecordFraming;
use super::context::ToolContext;
use super::{SHELL_DEFAULT_TIMEOUT_MS, ToolExecError, finish_tool_output_sanitized};
use choreo_sanitize::TRUNCATION_SUFFIX;
use crossbeam_channel;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

/// How long a cancelled shell command's process group gets between `SIGTERM`
/// and the `SIGKILL` that follows it.
///
/// Short on purpose: Esc must still feel immediate, while a command that handles
/// `SIGTERM` — or a wrapper that forwards it — gets a moment to flush and drop
/// its lock files. A command that ignores the signal is killed a second later.
/// The deadline path stays hard: a command that already overran its budget has
/// nothing left to be polite about.
const SHELL_CANCEL_GRACE: Duration = Duration::from_secs(1);

/// How one shell call runs: the budget its watchdog arms from, and the call's
/// cancel signal.
///
/// Both are resolved once per call from the [`ToolContext`], so the five shell
/// tools cannot drift on either. The dispatcher's budget is authoritative when a
/// context is present: it was derived from the same model-facing `timeout`
/// argument (see `requests::tool_execution::tool_budget`), so the dispatcher's
/// outer wait and the tool's own watchdog read one number. It is the *call's*
/// budget, though, so the child is armed with the smaller of it and the time the
/// call has left (see [`clamp_to_remaining`]) — a shell step inside a multi-step
/// call cannot spend a budget the call has already used. A direct call with no
/// dispatcher behind it — the `execute_*_tool` convenience entry points, tests —
/// falls back to that argument, and to the shared shell default when it is
/// absent.
///
/// A plain pair of `Copy` values — a budget and a borrowed signal — so it can be
/// handed to each helper without threading two parameters through every
/// signature.
#[derive(Clone, Copy)]
pub(crate) struct ShellRun<'a> {
    /// How long the child may run before its deadline kill.
    pub(crate) budget: Duration,
    /// The call's cancel signal, borrowed from its context. `None` for direct
    /// and test calls, which nothing can cancel.
    pub(crate) cancel: Option<&'a CancelSignal>,
}

impl<'a> ShellRun<'a> {
    /// Resolve a dispatched call's budget and signal from its context.
    pub(crate) fn from_context(ctx: Option<&'a ToolContext>, timeout_ms: Option<u64>) -> Self {
        let ceiling = ctx
            .and_then(|c| c.budget)
            .unwrap_or_else(|| Self::requested_budget(timeout_ms));
        Self {
            budget: clamp_to_remaining(ceiling, ctx.and_then(ToolContext::remaining)),
            cancel: ctx.and_then(|c| c.cancel.as_ref()),
        }
    }

    /// A call with no dispatcher behind it: nothing can cancel it, and its
    /// budget is the model's own `timeout` argument.
    pub(crate) fn direct(timeout_ms: Option<u64>) -> Self {
        Self {
            budget: Self::requested_budget(timeout_ms),
            cancel: None,
        }
    }

    /// The budget a caller asked for, defaulting to the shared shell budget.
    fn requested_budget(timeout_ms: Option<u64>) -> Duration {
        Duration::from_millis(timeout_ms.unwrap_or(SHELL_DEFAULT_TIMEOUT_MS))
    }

    /// The budget in whole milliseconds — the unit the shell record's timeout
    /// line is rendered in.
    pub(crate) fn budget_millis(&self) -> u64 {
        budget_millis(self.budget)
    }
}

/// The budget in whole milliseconds, saturating rather than truncating.
///
/// [`super::child::budget_millis`] is the one conversion: the spawn log and the
/// shell record must never round the same budget differently.
fn budget_millis(budget: Duration) -> u64 {
    super::child::budget_millis(budget)
}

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

impl RecordFraming {
    /// Framing for `format_shell_output`'s `$ {display_cmd}\n` record, computed
    /// from the same display command that will be formatted.
    #[must_use]
    pub fn shell(display_cmd: &str) -> Self {
        Self(shell_output_framing_reservation(display_cmd))
    }
}

/// Spawn the command, run it under its budget, and return the process output
/// along with why it stopped (`None` = it exited on its own).
///
/// The process side is [`run_child`]'s: child hardening, process-tree isolation
/// (a pidfd on Linux, a Job Object on Windows), and bounded drains, so a
/// surviving grandchild cannot hang the tool past the budget. The stop is only
/// reported when a signal actually landed — a command that finished in the same
/// instant keeps its real result.
///
/// A cancel reaches the whole tree through [`SHELL_CANCEL_GRACE`] (`SIGTERM`,
/// then `SIGKILL`), so a command may flush and clean up before it dies; an
/// expired deadline kills at once.
///
/// A cancel that arrives **before** the spawn is a different shape: [`run_child`]
/// refuses to start the command for an already-cancelled call, so this returns
/// `Err` naming the cancellation instead of an `Output` carrying a stop — nothing
/// ran, so there is no command output to frame.
pub(crate) fn spawn_with_watchdog(
    cmd: &mut Command,
    budget: Duration,
    cancel: Option<&CancelSignal>,
) -> Result<(Output, Option<Stop>), ToolExecError> {
    run_child(SpawnSpec {
        cmd,
        budget,
        cancel,
        kill: KillPolicy::cancellable(SHELL_CANCEL_GRACE),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    })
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
/// A stop — an expired deadline or the call's cancel signal — unwedges the
/// merger through its abort channel, so a stalled subscriber can never wedge the
/// tool past it.
///
/// # Errors
///
/// Returns Err if the call is already cancelled (nothing is spawned at all), the
/// child cannot be spawned, its pipes were not piped, or waiting for it fails.
pub fn spawn_with_streaming(
    cmd: &mut Command,
    budget: Duration,
    cancel: Option<&CancelSignal>,
    framing: RecordFraming,
    output_tx: crossbeam_channel::Sender<Vec<u8>>,
) -> Result<(Output, Option<Stop>), ToolExecError> {
    run_child(SpawnSpec {
        cmd,
        budget,
        cancel,
        kill: KillPolicy::cancellable(SHELL_CANCEL_GRACE),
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
    budget: Duration,
    cancel: Option<&CancelSignal>,
    output_tx: crossbeam_channel::Sender<Vec<u8>>,
) -> Result<String, ToolExecError> {
    // `RecordFraming::shell` derives the reservation from the SAME display command
    // passed to `format_shell_output` below, so the reserved and the actual framing
    // cannot drift.
    let (output, stop) = spawn_with_streaming(
        cmd,
        budget,
        cancel,
        RecordFraming::shell(display_cmd),
        output_tx,
    )?;
    Ok(format_shell_output(
        display_cmd,
        &output,
        budget_millis(budget),
        stop,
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
///
/// A stopped command's captured output is discarded in favour of the stop
/// marker: the tool is the only layer that knows the child died from a signal
/// rather than on its own, and a half-written line from a killed process would
/// otherwise read as output that succeeded. `None` renders like a normal exit.
/// `Stop::Cancelled` here always describes a cancel that landed on the
/// *running* command; one that arrived before it started never reaches this
/// function, because the spawn itself was refused (see
/// [`spawn_with_watchdog`]).
pub(crate) fn format_shell_output(
    display_cmd: &str,
    output: &Output,
    timeout_ms: u64,
    stop: Option<Stop>,
) -> String {
    match stop {
        // The timeout text is a stable part of the record: clients and tests
        // match on it, so its wording and byte layout do not change.
        Some(Stop::TimedOut) => {
            return finish_tool_output_sanitized(
                &format!("$ {display_cmd}"),
                Some(format!(
                    "\n[command timed out after {timeout_ms}ms]\n\nExit code: -1"
                )),
            );
        }
        Some(Stop::Cancelled) => {
            return finish_tool_output_sanitized(
                &format!("$ {display_cmd}"),
                Some("\n[command cancelled]\n\nExit code: -1".to_string()),
            );
        }
        None => {}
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
    use crate::tools::cancel::cancel_pair;
    use std::os::unix::process::ExitStatusExt;
    use std::time::Instant;

    /// A `ToolContext` whose database is a throwaway temp file: the shell tools
    /// read only `budget` and `cancel` from it, so nothing else matters here.
    fn test_context(budget: Option<Duration>, cancel: Option<CancelSignal>) -> ToolContext {
        let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded();
        // Dropped on purpose: no shell path sends on the daemon channel.
        drop(daemon_rx);
        let dir = tempfile::tempdir().expect("tempdir");
        let db = std::sync::Arc::new(crate::db::Store::from_db(
            redb::Database::create(dir.path().join("test.redb")).expect("Database"),
        ));
        let mut ctx = ToolContext::new(1, db, daemon_tx);
        ctx.budget = budget;
        ctx.cancel = cancel;
        ctx
    }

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

    /// A command's output as the shell tools hand it to `format_shell_output`.
    fn shell_output(stdout: &[u8], stderr: &[u8], status: std::process::ExitStatus) -> Output {
        Output {
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
            status,
        }
    }

    #[test]
    fn format_shell_output_timed_out_is_the_pinned_timeout_record() {
        // Byte-identical to the record the timeout has always produced: the
        // captured partial output is dropped, the marker names the budget, and
        // the exit code is the sentinel -1. Clients and tests match on this
        // text, so it must not drift.
        let output = shell_output(b"some output", b"", std::process::ExitStatus::from_raw(0));
        assert_eq!(
            format_shell_output("sleep 10", &output, 5000, Some(Stop::TimedOut)),
            "$ sleep 10\n\n[command timed out after 5000ms]\n\nExit code: -1",
        );
    }

    #[test]
    fn format_shell_output_cancelled_renders_the_cancel_record() {
        // Same shape as the timeout record — the stop marker is the whole
        // result, because a killed command's captured bytes are a half-written
        // line that would otherwise read as output that succeeded.
        let output = shell_output(
            b"some output",
            b"",
            std::process::ExitStatus::from_raw(1 << 8),
        );
        assert_eq!(
            format_shell_output("sleep 10", &output, 5000, Some(Stop::Cancelled)),
            "$ sleep 10\n\n[command cancelled]\n\nExit code: -1",
        );
    }

    #[test]
    fn format_shell_output_finished_shows_exit_code() {
        // No stop trigger renders the command's real body and exit code.
        let output = shell_output(b"hello\nworld", b"", std::process::ExitStatus::from_raw(0));
        let result = format_shell_output("echo hello", &output, 5000, None);
        assert!(!result.contains("timed out"), "{result}");
        assert!(!result.contains("cancelled"), "{result}");
        assert!(result.contains("hello"), "{result}");
        assert!(result.contains("world"), "{result}");
        assert!(result.contains("Exit code: 0"), "{result}");
    }

    #[test]
    fn format_shell_output_includes_stderr() {
        // On Linux, the raw status encodes the exit code in bits 8-15.
        // `from_raw(1 << 8)` means exit code 1 (normal exit).
        let output = shell_output(
            b"stdout",
            b"stderr",
            std::process::ExitStatus::from_raw(1 << 8),
        );
        let result = format_shell_output("cmd", &output, 1000, None);
        assert!(result.contains("stdout"));
        assert!(result.contains("stderr"));
        assert!(result.contains("Exit code: 1"));
    }

    #[test]
    fn shell_run_takes_the_budget_and_signal_from_the_context() {
        // The dispatcher resolved the budget from the same `timeout` argument
        // and owns the call's cancel pair, so its numbers are authoritative —
        // the tool must not re-derive either one.
        let (signal, handle) = cancel_pair();
        let ctx = test_context(Some(Duration::from_secs(90)), Some(signal));
        let run = ShellRun::from_context(Some(&ctx), Some(5_000));

        assert_eq!(run.budget, Duration::from_secs(90));
        assert_eq!(run.budget_millis(), 90_000);
        let cancel = run.cancel.expect("a dispatched call carries its signal");
        // The signal is the one the dispatcher's handle fires — not a copy.
        handle.send();
        assert_eq!(cancel.receiver().try_recv(), Ok(()));
    }

    #[test]
    fn shell_run_without_a_context_uses_the_requested_timeout() {
        // Direct calls (the `execute_*_tool` entry points, tests) have no
        // dispatcher: the model's own `timeout` argument is the budget, and
        // nothing can cancel them.
        let requested = ShellRun::from_context(None, Some(2_500));
        assert_eq!(requested.budget, Duration::from_millis(2_500));
        assert!(requested.cancel.is_none());

        let defaulted = ShellRun::direct(None);
        assert_eq!(
            defaulted.budget,
            Duration::from_millis(SHELL_DEFAULT_TIMEOUT_MS)
        );
    }

    #[test]
    fn a_shell_child_is_clamped_to_the_time_the_call_has_left() {
        // The context's budget is the call's ceiling; a call with 10 s left arms
        // this command with those 10 s, not the 90 s it was dispatched with — the
        // child cannot outlive the call that asked for it.
        let mut ctx = test_context(Some(Duration::from_secs(90)), None);
        ctx.deadline = Some(
            Instant::now()
                .checked_add(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        );

        let run = ShellRun::from_context(Some(&ctx), Some(5_000));
        assert!(
            run.budget < Duration::from_secs(90),
            "the call's ceiling must not be handed to the child whole: {:?}",
            run.budget
        );
        assert!(
            run.budget <= Duration::from_secs(10),
            "the child cannot get more time than the call has left: {:?}",
            run.budget
        );
        // The clock has moved by at most a hair, so anything near the full 10 s
        // proves the deadline (not the ceiling) is what clamped it.
        assert!(
            run.budget > Duration::from_secs(9),
            "the child gets what is left of the call: {:?}",
            run.budget
        );

        // A spent deadline arms the child with nothing, so its timer arm fires at
        // once instead of handing it time the call does not have.
        ctx.deadline = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
        );
        assert_eq!(
            ShellRun::from_context(Some(&ctx), None).budget,
            Duration::ZERO
        );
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
