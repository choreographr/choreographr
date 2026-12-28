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
//! `shell_run` resolves the one thing the shell group adds to a call's run
//! control: the model's own `timeout` argument, defaulted here, so all five
//! shell tools (buffered and streaming) agree on what "no timeout" means. The
//! budget and the cancel signal themselves come from the crate's one run control
//! (`tools::run::RunControl`). The policy is the same everywhere: `SIGTERM` with
//! a one-second grace on a cancel, `SIGKILL` at once on an expired deadline.
//!
//! [`RecordFraming`] is the bridge between the two halves: it is derived from the
//! *shell record's* own framing (`$ {cmd}` header, exit-code footer, truncation
//! markers) and handed to [`child`](super::child) so the streamed budget excludes
//! exactly the bytes the record will add.

use super::cancel::CancelSignal;
use super::child::{KillPolicy, OutputMode, SpawnSpec, Stop, run_child};
// Re-exported so `tools::shell_util::RecordFraming` resolves: the newtype belongs
// to the spawn primitive (it is a field of [`SpawnSpec`]), but the value the shell
// group reserves is derived from its own record format, which is this module's
// concern.
pub(crate) use super::child::RecordFraming;
use super::context::ToolContext;
use super::run::{RunControl, spawn_error};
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

/// The step name every shell tool reports a stopped or refused command under.
///
/// One name for the whole group: from the model's side the five tools run the same
/// kind of step, so a cancel says `command was cancelled` whichever shell it hit
/// and whichever side of the spawn it landed on. The two spawn wrappers below map
/// their refusal through it, which is why no tool in the group names a step of its
/// own.
const SHELL_STEP: &str = "command";

/// The run control for one shell call: the dispatcher's budget when a context is
/// present, else the model's own `timeout` argument, defaulted to
/// [`SHELL_DEFAULT_TIMEOUT_MS`].
///
/// The single place the shell group's argument defaulting lives, so the five
/// shell tools cannot disagree about it. The budget is the CALL's — a dispatched
/// one comes from the dispatcher, which resolved it through the tool's own
/// [`budget`](super::Tool::budget) — and the guard against a shell step
/// outliving its call is [`RunControl::from_context`]'s ([`super::run`]).
pub(crate) fn shell_run(ctx: Option<&ToolContext>, timeout_ms: Option<u64>) -> RunControl<'_> {
    RunControl::from_context(ctx, shell_budget_for(timeout_ms))
}

/// The run control for a direct shell call — the `execute_*_tool` convenience
/// entry points, tests — which has no dispatcher behind it: nothing can cancel
/// it, and its budget is the model's own `timeout` argument.
pub(crate) fn shell_run_direct(timeout_ms: Option<u64>) -> RunControl<'static> {
    RunControl::direct(shell_budget_for(timeout_ms))
}

/// The budget the shell group declares for one call, from its raw arguments.
///
/// The model's own `timeout` argument (milliseconds) IS the budget, so a missing,
/// malformed, zero, or negative value falls back to the shared shell default and
/// the guard always exists: a zero bound would arm the child with a budget that
/// expires before it starts, so it is no more usable than a missing one. That
/// filter is `shell_budget_for`'s, because it is the construct both entry points
/// share — the raw-argument path here and the already-resolved field `shell_run`
/// receives — and the two must not read `timeout: 0` differently. This is
/// [`Tool::budget`](super::Tool::budget)'s answer for every tool in the group, and
/// `shell_run` arms the command's watchdog from the same number, so the outer wait
/// and the kill cannot disagree. ONLY the shell group accepts a `timeout` argument
/// — structurally: a tool that does not override `budget` never looks at its
/// arguments at all.
pub(crate) fn shell_budget(args_json: &str) -> Duration {
    shell_budget_for(
        serde_json::from_str::<serde_json::Value>(args_json)
            .ok()
            .and_then(|args| args.get("timeout").and_then(serde_json::Value::as_u64)),
    )
}

/// The same budget from an already-resolved `timeout`: the model's value when it
/// supplied a usable one, [`SHELL_DEFAULT_TIMEOUT_MS`] otherwise.
///
/// "Usable" excludes zero: a zero budget would expire before the child started,
/// so it takes the default exactly as a missing value does. The filter lives here
/// rather than in `shell_budget` because both ways into the shell group's budget
/// come through this function — the raw JSON arguments and the typed field — and a
/// `timeout: 0` must mean the default on either one.
fn shell_budget_for(timeout_ms: Option<u64>) -> Duration {
    Duration::from_millis(
        timeout_ms
            .filter(|ms| *ms > 0)
            .unwrap_or(SHELL_DEFAULT_TIMEOUT_MS),
    )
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
    pub(crate) fn shell(display_cmd: &str) -> Self {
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
/// A stop that arrives **before** the spawn is a different shape: [`run_child`]
/// refuses to start the command for an already-cancelled call or a call whose
/// budget is already spent, so this returns `Err` instead of an `Output` carrying a
/// stop — nothing ran, so there is no command output to frame. Each refusal is
/// mapped here, through `spawn_error` and the group's step name, rather than in the
/// five shell tools: the group reports one step name ("command") for everything it
/// runs, so mapping at the wrapper is the shallowest place that keeps a single
/// wording — and five copies of it, one per tool, could drift apart.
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
    .map_err(|error| spawn_error(error, SHELL_STEP))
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
/// computes it via `RecordFraming::shell`; direct callers that format the output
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
/// The cancellation reads as the shell group's step name (`command was
/// cancelled`), mapped here for the same reason the buffered wrapper maps it: one
/// wording for the group, in the one place the group builds a streamed run.
// Declared `pub` so the `test-utils` seam re-exported as `tools::test_support`
// can hand it outside the crate: a `pub(crate)` item cannot be re-exported
// publicly (E0364), and the integration suite drives this wrapper directly. This
// module is crate-private, so the declaration is what the seam reaches through,
// not what an embedder sees.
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
    .map_err(|error| spawn_error(error, SHELL_STEP))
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
/// Returns Err under the same conditions as [`spawn_with_streaming`] — a cancel
/// that refused the spawn (nothing ran), a spawn failure, or a wait failure — in
/// the same wording.
// `pub` for the same reason as `spawn_with_streaming`: this module is
// crate-private, and the seam re-exports the wrapper the integration suite
// calls.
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
        // `child::budget_millis` is the one conversion: the spawn log and the
        // shell record must never round the same budget differently.
        super::child::budget_millis(budget),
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
///
/// # The two texts a cancelled call can leave
///
/// A cancelled shell call usually shows the **dispatcher's** line in the
/// transcript — `tool '<name>' cancelled` — because the dispatcher's wait loop
/// fires the call's cancel signal and then reports the stop itself, without
/// waiting for the tool's result. The `[command cancelled]` record rendered here
/// is what a caller sees when the tool observes the stop itself and delivers its
/// result first (the waiter drains a queued result ahead of synthesizing its own
/// message), and what a direct caller of [`run_shell_streaming`] sees.
///
/// The two texts are not interchangeable: this record keeps the command header
/// and ends with the `Exit code: -1` sentinel — the same sentinel the timeout
/// record ends with, and the one a signalled child's missing exit code renders
/// as — while the dispatcher's line carries no shell record and no exit code at
/// all. Match on either, but name which one when the distinction matters.
pub(crate) fn format_shell_output(
    display_cmd: &str,
    output: &Output,
    timeout_ms: u64,
    stop: Option<Stop>,
) -> String {
    match stop {
        // The timeout text is a stable part of the record: clients and tests
        // match on it, so its wording and byte layout do not change. The
        // duration itself is rendered through the shared quantity formatter,
        // so a 5000 ms budget reads `5 s` rather than `5000ms`.
        Some(Stop::TimedOut) => {
            return finish_tool_output_sanitized(
                &format!("$ {display_cmd}"),
                Some(format!(
                    "\n[command timed out after {}]\n\nExit code: -1",
                    choreo_shared::quantity::format_duration(
                        std::time::Duration::from_millis(timeout_ms),
                        None
                    )
                )),
            );
        }
        Some(Stop::Cancelled) => {
            // A stop this tool observed itself. A cancel the dispatcher's wait
            // loop fired without receiving a result is reported with the
            // dispatcher's own `tool '<name>' cancelled` line instead, which
            // carries no shell record and no exit code (see the doc comment).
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
            "$ sleep 10\n\n[command timed out after 5 s]\n\nExit code: -1",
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

    /// The shell group's cancel text, through the real wrapper: a latched call is
    /// refused before anything is spawned, and the refusal reads in the group's one
    /// wording rather than as the primitive's step-less message.
    ///
    /// No process starts here: the latch gate answers before `run_child` reaches
    /// the spawn, which is why the unspawnable program below is worth naming — had
    /// the gate regressed, the assertion would report the OS's ENOENT instead of a
    /// cancel, and nothing would have been left running.
    #[test]
    fn a_refused_shell_spawn_reads_as_a_cancelled_command() {
        use crate::tools::cancel::cancel_pair;
        use crate::tools::run::cancelled_message;

        let (signal, handle) = cancel_pair();
        handle.send();
        let mut cmd = Command::new("/nonexistent/choreo-test-program-3f9a2");

        let refused = spawn_with_watchdog(&mut cmd, Duration::from_secs(5), Some(&signal));
        let Err(error) = refused else {
            panic!("a latched cancel must refuse the shell spawn");
        };
        assert_eq!(error.to_string(), "command was cancelled");
        // The wrapper's mapping is the shared one, not a second wording that
        // happens to read alike.
        assert_eq!(error.to_string(), cancelled_message(SHELL_STEP));
    }

    #[test]
    fn shell_run_defaults_the_model_timeout_to_the_shared_shell_budget() {
        // The shell group's only addition to a run control: the model's own
        // `timeout` argument, and the shared default when it is absent. A direct
        // call (no dispatcher) can never be cancelled.
        assert_eq!(
            shell_run_direct(Some(2_500)).budget(),
            Duration::from_millis(2_500)
        );
        assert_eq!(
            shell_run_direct(None).budget(),
            Duration::from_millis(SHELL_DEFAULT_TIMEOUT_MS)
        );
        assert!(shell_run_direct(Some(2_500)).cancel().is_none());
        assert_eq!(
            shell_run(None, Some(2_500)).budget(),
            Duration::from_millis(2_500),
            "a context-less call still honours the requested timeout"
        );
        assert_eq!(
            shell_run(None, None).budget(),
            Duration::from_millis(SHELL_DEFAULT_TIMEOUT_MS)
        );
    }

    /// A zero timeout is not a usable bound: it would arm the child with a budget
    /// that expires before it starts. Both ways into the group's budget must read
    /// it as "no timeout" and take the shared default — the raw-argument path
    /// (`shell_budget`, which every shell tool's `Tool::budget` answers from) and
    /// the already-resolved field (`shell_run_direct`, which arms the watchdog).
    #[test]
    fn a_zero_timeout_means_the_shell_default_on_both_paths() {
        assert_eq!(
            shell_run_direct(Some(0)).budget(),
            Duration::from_millis(SHELL_DEFAULT_TIMEOUT_MS)
        );
        assert_eq!(
            shell_budget(r#"{"timeout":0}"#),
            Duration::from_millis(SHELL_DEFAULT_TIMEOUT_MS)
        );

        // A real value is still taken verbatim on both paths.
        assert_eq!(
            shell_run_direct(Some(250)).budget(),
            Duration::from_millis(250)
        );
        assert_eq!(
            shell_budget(r#"{"timeout":250}"#),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn shell_budget_reads_the_requested_milliseconds_and_defaults_otherwise() {
        // The model's `timeout` IS the budget, so any usable value is taken
        // verbatim — including one far above the default, which is the whole
        // point of the argument (a full workspace build).
        assert_eq!(
            shell_budget(r#"{"timeout": 2500}"#),
            Duration::from_millis(2_500)
        );
        assert_eq!(
            shell_budget(r#"{"timeout": 1800000}"#),
            Duration::from_mins(30)
        );
        // Missing, zero, negative, non-numeric, and non-JSON arguments all fall
        // back to the shared default — the guard always exists.
        for args in [
            "{}",
            r#"{"timeout": 0}"#,
            r#"{"timeout": -1}"#,
            r#"{"timeout": "big"}"#,
            "oops",
        ] {
            assert_eq!(
                shell_budget(args),
                Duration::from_millis(SHELL_DEFAULT_TIMEOUT_MS),
                "args {args} should fall back to the shell default",
            );
        }
    }

    #[test]
    fn every_shell_tool_declares_its_budget_from_the_timeout_argument() {
        // One group, one answer: every shell tool's `budget` IS `shell_budget`, so
        // the outer wait can never disagree with the watchdog the same call arms
        // from the same argument. A stray `timeout` on any of them is no special
        // case — these are the only tools whose schema carries the field.
        use crate::tools::{
            Tool, exec::Exec, fish::FishShell, nu::NuShell, powershell::PowerShell, sh::Sh,
        };

        let sh = Sh::for_test();
        for args in [
            "{}",
            r#"{"timeout": 2500}"#,
            r#"{"timeout": 0}"#,
            r#"{"timeout": "big"}"#,
            "oops",
        ] {
            let expected = Some(shell_budget(args));
            for (name, declared) in [
                ("sh", Tool::budget(&sh, args)),
                ("exec", Tool::budget(&Exec, args)),
                ("fish", Tool::budget(&FishShell, args)),
                ("nushell", Tool::budget(&NuShell, args)),
                ("powershell", Tool::budget(&PowerShell, args)),
            ] {
                assert_eq!(
                    declared, expected,
                    "{name} must declare the shared shell budget for args {args}",
                );
            }
        }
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
