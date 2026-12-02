//! The host-subprocess pipeline that builds a guest `source` program.
//!
//! `rustfmt` formats the source (best-effort), a `rustc +stable --version` probe
//! confirms the toolchain exists, and the real `rustc` build emits a
//! `riscv64imac-unknown-none-elf` ELF with the generated boilerplate prepended.
//! All three run through the shared child runner under one [`RunControl`], each
//! with its own ceiling clamped to what the call has left and each honouring the
//! call's cancel signal; the tool-level budget and cancel semantics are described
//! in the parent module's docs.

use super::boilerplate::build_boilerplate;
use crate::tools::child::{KillPolicy, OutputMode, SpawnError, SpawnSpec, Stop, run_child};
use crate::tools::run::{RunControl, cancelled_message, out_of_time_message, stop_message};
use crate::tools::shell_util::RecordFraming;
use std::io::{Seek as _, SeekFrom, Write};
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::tempdir;
use tracing::{error, info, warn};

/// How long the `rustc` build of a guest program may run: one minute.
///
/// A guest build is a single `rustc` invocation plus the linker it spawns, so a
/// minute is generous headroom for a real build while still bounding one that is
/// wedged rather than working. [`RunRiscV`](super::RunRiscV) declares it to the
/// dispatcher as its
/// [`budget`](crate::tools::Tool::budget) and the call's run control is resolved
/// from the same number, so the outer wait and this build's deadline cannot
/// disagree.
pub(crate) const VM_COMPILE_BUDGET: Duration = Duration::from_secs(60);

/// How long the `rustc +stable --version` probe may run: thirty seconds, because
/// a version check that has not answered by then is a broken toolchain rather
/// than a slow compiler. This is the step's ceiling; the probe is armed with it
/// clamped to what the call has left.
const RUSTC_PROBE_BUDGET: Duration = Duration::from_secs(30);

/// How long `rustfmt` may run: formatting one file is milliseconds of work, so
/// thirty seconds bounds a hung binary without ever cutting a real format short.
/// This is the step's ceiling; the formatter is armed with it clamped to what the
/// call has left.
const RUSTFMT_BUDGET: Duration = Duration::from_secs(30);

/// How long a cancelled subprocess's process group gets between `SIGTERM` and
/// the `SIGKILL` that follows it.
///
/// One second, the same grace the shell group uses: a cancel is a request to
/// stop now, and the grace exists only so `rustc` can flush the diagnostics it
/// has already produced. The deadline path stays hard — a build that already
/// overran its budget has nothing left to be polite about.
const VM_CANCEL_GRACE: Duration = Duration::from_secs(1);

/// `Err` with this call's cancellation message once its cancel has fired.
///
/// The gate in front of the compiler step. The signal is a one-message queue, so
/// the first child to be waiting consumes the wakeup, and the latch read by
/// [`RunControl::is_cancelled`] is what tells the step that has not started yet
/// that the call is over (see [`crate::tools::cancel`]). A non-blocking read — never a
/// wait.
///
/// It is only ever a gate *before* a step. A spawn that refused to start needs no
/// re-check afterwards: [`run_child`] answers [`SpawnError::Cancelled`] itself, so
/// the caller downstream cannot mistake a refusal for a broken toolchain.
///
/// One helper for both gates so every cancel in the sequence reports the same
/// text: the three children are a single "compilation" step as far as the caller
/// is concerned, and naming an internal helper (`rustc +stable --version`) would
/// describe scaffolding the model never asked for.
fn ensure_not_cancelled(run: RunControl<'_>) -> Result<(), String> {
    if run.is_cancelled() {
        Err(cancelled_message("compilation"))
    } else {
        Ok(())
    }
}

/// Format `source` with `rustfmt`, falling back to the source as given.
///
/// Test-only seam over [`format_rust_source`], compiled under the crate's
/// `test-utils` feature (the crate's own dev-dependency enables it for test
/// builds) so it never reaches the published API. The integration suite uses it
/// because formatting spawns a real `rustfmt`, and AGENTS.md's test discipline
/// keeps subprocess-spawning tests out of the unit suite — see
/// `tests/it/tool_subprocess_cancel.rs`.
#[cfg(feature = "test-utils")]
#[doc(hidden)]
#[must_use]
pub fn format_rust_source_for_test(source: &str) -> String {
    format_rust_source(source, RunControl::direct(VM_COMPILE_BUDGET))
}

/// Pipe Rust source through `rustfmt` and return the formatted output.
///
/// Falls back to the original source on **any** failure — `rustfmt` not
/// installed, a spawn or wait failure, a non-zero exit (a parse error, syntax the
/// default edition cannot read), or a stop (the helper's budget expiring, the
/// call being cancelled) — because formatting is best-effort and the guest is
/// compiled from whatever this returns.
///
/// A cancel reaches here in either shape: [`run_child`] refuses the spawn
/// ([`SpawnError::Cancelled`]) when the call was already cancelled by the time this
/// step ran, and reports `Stop::Cancelled` when the cancel landed on the running
/// formatter. Both fall back like any other failure — formatting is not worth
/// reporting — and [`compile`] then surfaces the cancellation before it starts
/// anything else, so a cancelled call still says it was cancelled instead of
/// quietly proceeding.
///
/// A spent budget falls back the same way and for the same reason
/// ([`SpawnError::OutOfTime`]): there is no time left to format in, and the
/// unformatted source is still the input the build needs.
///
/// The source reaches `rustfmt` as its stdin, from a temp file opened as the
/// child's stdin rather than a pipe this caller writes: [`run_child`] owns the
/// spawn, so nothing here may touch the child's pipes once it starts, and a pipe
/// filled before the spawn would block as soon as the source outgrew the pipe
/// buffer. A file handle is EOF-bounded, so `rustfmt` reads its input exactly as
/// it would from a terminal pipe.
pub(super) fn format_rust_source(source: &str, run: RunControl<'_>) -> String {
    let Ok(mut source_file) = tempfile::tempfile() else {
        return source.to_string();
    };
    if source_file.write_all(source.as_bytes()).is_err()
        || source_file.seek(SeekFrom::Start(0)).is_err()
    {
        return source.to_string();
    }

    let mut cmd = Command::new("rustfmt");
    cmd.stdin(Stdio::from(source_file))
        .stdout(Stdio::piped())
        // rustfmt explains any refusal on stderr; the fallback is the original
        // source either way, so nothing reads them.
        .stderr(Stdio::null());
    // Any failure falls back to the source, and both refusal shapes are named here
    // rather than swallowed: a cancel or a spent budget that stopped this step
    // before it ran is no more worth reporting than a `rustfmt` that would not
    // start, because the unformatted source compiles just as well and the next step
    // refuses to run on a call that is already over.
    let (output, _stop) = match run_child(SpawnSpec {
        cmd: &mut cmd,
        // The formatter is the first step of the call, so this is the ceiling
        // clamped to what the call has left rather than a fresh allowance.
        budget: run.step_budget(RUSTFMT_BUDGET),
        cancel: run.cancel(),
        // A cancel gives the formatter its grace to exit cleanly; the deadline
        // is already too late for that.
        kill: KillPolicy::cancellable(VM_CANCEL_GRACE),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    }) {
        Ok(outcome) => outcome,
        Err(SpawnError::Cancelled | SpawnError::OutOfTime) => return source.to_string(),
        Err(SpawnError::Failed(_)) => return source.to_string(),
    };

    if !output.status.success() {
        return source.to_string();
    }
    // Trim trailing newline so the output doesn't get a gratuitous
    // blank line when embedded in a markdown code block.
    let formatted = String::from_utf8_lossy_owned(output.stdout);
    if formatted.ends_with('\n') {
        // Strip exactly the trailing newline; len() >= 1 per the
        // ends_with check, fallback preserves behavior.
        formatted
            .get(..formatted.len() - 1)
            .unwrap_or(&formatted)
            .to_string()
    } else {
        formatted
    }
}

/// Compile `source` (with the generated boilerplate prepended) to a
/// `riscv64imac-unknown-none-elf` ELF via one `rustc +stable` invocation.
///
/// The codegen flags are performance- and surface-driven: `opt-level=2`
/// measurably beats `opt-level=z` on the interpreter (≈8% fewer cycles in
/// benchmarks), and `+b` lets LLVM emit RISC-V Bitmanip instructions (`cpop`,
/// `clz`, `ctz`, `rev8`, …) that ckb-vm's `ISA_B` fully implements — harmless
/// when unused, faster for bit-manip-heavy guests. `-a` disables the A (atomic)
/// extension, matching the VM's ISA mask (see the mask comment in
/// `run_riscv_impl`).
// Guest builds MUST stay a direct `rustc +stable` invocation: cargo config,
// per-profile rustflags, and RUSTFLAGS can never reach them (rustc itself does
// not read RUSTFLAGS or any cargo config — only cargo does). This is what
// keeps the workspace's local `-C target-cpu=native` and nightly `-Z…` profile
// flags (root Cargo.toml) away from guest code, which must stay on the
// riscv64imac baseline. If this ever moves to `cargo build --target
// riscv64imac-unknown-none-elf`, the per-profile rustflags WOULD apply to the
// guest and this needs revisiting — see the Cargo.toml dev-profile note.
pub(super) fn compile(source: &str, run: RunControl<'_>) -> Result<Vec<u8>, String> {
    let target = "riscv64imac-unknown-none-elf";

    // A cancelled call compiles nothing. `rustfmt` is the child a cancel most
    // often lands on (it runs first), and its own stop is deliberately discarded
    // below — so without this gate the probe and the build would carry on and
    // spend the call's whole budget on work nothing is waiting for.
    ensure_not_cancelled(run)?;

    // The toolchain probe comes first: a missing or broken `rustc` is the common
    // failure, and this is the check whose message names the fix instead of
    // surfacing a linker error from the build below. Only the exit status is
    // read — the version string itself is irrelevant — and stdin is closed rather
    // than inherited because a daemon has no terminal to prompt on.
    let mut probe = Command::new("rustc");
    probe
        .arg("+stable")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // The probe's own ceiling, clamped to what the call has left: the formatter
    // has already spent part of the call, and the probe must not start a fresh
    // thirty seconds the call no longer has. The timeout message below names this
    // number, so it has to be the one the child was armed with.
    let probe_budget = run.step_budget(RUSTC_PROBE_BUDGET);
    let (version, probe_stop) = match run_child(SpawnSpec {
        cmd: &mut probe,
        budget: probe_budget,
        // The probe carries the call's signal, so a cancel that lands while it
        // runs kills this throwaway child at once — its policy is hard on both
        // triggers — instead of letting it sit out its ceiling while the user
        // waits for the call to end.
        cancel: run.cancel(),
        kill: KillPolicy::hard(),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    }) {
        Ok(outcome) => outcome,
        // The refusal names itself, so no latch re-read is needed to tell a
        // cancelled call from a missing toolchain — and telling the model to
        // install rustup over a cancel it asked for would be a wrong diagnosis.
        Err(SpawnError::Cancelled) => return Err(cancelled_message("compilation")),
        // Likewise no toolchain diagnosis: the call's budget was spent before the
        // probe could run, so nothing about `rustc` was learned.
        Err(SpawnError::OutOfTime) => return Err(out_of_time_message("compilation")),
        Err(SpawnError::Failed(e)) => {
            return Err(format!(
                "rustc not found: {e}\nInstall from https://rustup.rs"
            ));
        }
    };
    // A cancel that landed on the probe is the CALL being cancelled, not a helper
    // failing, so it is reported with the wording every other step of the sequence
    // uses. A timeout keeps naming the helper: a toolchain check that hangs is a
    // different problem from one the user stopped, and the number it names is the
    // budget the probe actually expired on.
    match probe_stop {
        Some(Stop::Cancelled) => return Err(cancelled_message("compilation")),
        Some(Stop::TimedOut) => {
            // `Some(Stop::TimedOut)` always maps to a message; the default is
            // unreachable. The budget is the probe's own clamped one — the number
            // that expired — which is not the control's.
            return Err(
                stop_message(probe_stop, "rustc +stable --version", probe_budget)
                    .unwrap_or_default(),
            );
        }
        None => {}
    }
    if !version.status.success() {
        let stderr = String::from_utf8_lossy_owned(version.stderr);
        return Err(format!("rustc +stable check failed: {stderr}"));
    }

    // The formatter ran first and may have consumed the call's one wakeup, which
    // leaves an empty queue and a set latch — so the build is refused here rather
    // than started on a cancelled call. The build is also the child that would
    // spend the rest of the call's budget, so this is the gate that matters most.
    ensure_not_cancelled(run)?;

    let dir = tempdir().map_err(|e| format!("failed to create temp dir: {e}"))?;
    let input_path = dir.path().join("main.rs");
    let output_path = dir.path().join("output.elf");

    let boilerplate = build_boilerplate();
    let full_source = format!("{boilerplate}\n// User code\n{source}");
    std::fs::write(&input_path, &full_source)
        .map_err(|e| format!("failed to write source: {e}"))?;

    info!("compiling guest program");

    let mut build = Command::new("rustc");
    build
        .arg("+stable")
        .args([
            "--target",
            target,
            "-C",
            "opt-level=2",
            "-C",
            "target-feature=+b,-a",
            "--edition",
            "2024",
            "--color",
            "always",
            "-o",
        ])
        .arg(&output_path)
        .arg(&input_path)
        // Both pipes are captured so nothing the compiler — or the linker and
        // `cc` it spawns — writes escapes into the daemon's own stdout. Only
        // stderr is surfaced, and only as the model-facing diagnostics of a
        // failed build.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The build's ceiling clamped to what the call has left: what the formatter
    // and the probe did not spend. `VM_COMPILE_BUDGET` is the number `RunRiscV`
    // declares to the dispatcher, so this is the call's own budget measured from
    // where the build actually begins rather than a fresh copy of it — a call whose
    // helpers burned most of the time must not hand the compiler a full minute it
    // no longer has.
    let build_budget = run.step_budget(VM_COMPILE_BUDGET);
    let (output, stop) = match run_child(SpawnSpec {
        cmd: &mut build,
        budget: build_budget,
        cancel: run.cancel(),
        // A cancel gives rustc its grace so the diagnostics it has already
        // produced still reach the pipe; an expired deadline kills at once,
        // because the build already ignored its budget.
        kill: KillPolicy::cancellable(VM_CANCEL_GRACE),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    }) {
        Ok(outcome) => outcome,
        // As with the probe: the typed refusal is the cancellation, not a compiler
        // that would not run.
        Err(SpawnError::Cancelled) => return Err(cancelled_message("compilation")),
        // And a budget spent before the build began is a timeout, not a compiler
        // that failed: nothing was compiled.
        Err(SpawnError::OutOfTime) => return Err(out_of_time_message("compilation")),
        Err(SpawnError::Failed(e)) => {
            return Err(format!("failed to run the compiler: {e}"));
        }
    };

    // The report names the budget the build was armed with, not the call's
    // resolution-time number: clamped to the call's remainder, the smaller one is
    // what actually expired.
    if let Some(message) = stop_message(stop, "compilation", build_budget) {
        warn!(
            budget_secs = build_budget.as_secs(),
            cancelled = matches!(stop, Some(Stop::Cancelled)),
            "guest compilation did not finish; killed its process tree"
        );
        return Err(message);
    }

    let stderr = String::from_utf8_lossy_owned(output.stderr);
    if !output.status.success() {
        // The diagnostics ARE the model-facing result of a failed build — they
        // quote the offending source line — so they travel as tool output and
        // are logged only as a length.
        error!(stderr_bytes = stderr.len(), "guest compilation failed");
        return Err(format!("compilation error:\n{stderr}"));
    }

    info!("compilation OK");

    let elf =
        std::fs::read(&output_path).map_err(|e| format!("failed to read compiled program: {e}"))?;

    drop(dir);
    Ok(elf)
}
