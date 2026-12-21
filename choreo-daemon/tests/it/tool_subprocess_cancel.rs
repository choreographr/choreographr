//! A cancelled tool call must kill the process tree it started — and an expired
//! budget must kill it without waiting for a cancel at all.
//!
//! Every test here spawns real processes, which is why the suite lives under
//! `tests/` rather than beside the code it pins (AGENTS.md → Test Discipline).
//! The behaviour under test is the spawn primitive's (`tools::child`, which is
//! crate-private — every item used here arrives through the `test-utils` seam
//! below): a stop signals the child's whole **process
//! group** (a Job Object on Windows), never just the direct child, and the kill
//! style is chosen by the *trigger* — a cancel gets `SIGTERM` and a short grace
//! so handlers can flush and clean up, an expired deadline gets `SIGKILL` at
//! once.
//!
//! The suite is layered by how much of the stack each case needs:
//!
//! - [`spawn_with_streaming`] (the shell group's exported wrapper over
//!   `run_child`) for the stop shapes that must synchronise on live output — the
//!   test waits for a readiness line before firing the cancel, so the cancel
//!   always lands on a *running* child. The streaming helper below rebuilds that
//!   wrapper's exact spec and takes the kill policy as an argument, so a case
//!   whose subject is the escalation's *order* can arm its own grace instead of
//!   the production one.
//! - [`run_child`] directly for the deadline shape, where a buffered capture is
//!   all the test needs and the point is the primitive itself.
//! - The real tool registry for `run_riscv`, where the point is the wiring: the
//!   call's budget and cancel signal reach the compiler the tool spawns three
//!   layers down. The cancelled `git_push` case drives the same wiring one layer
//!   lower — a real push through the git group's own spawn chain, under a
//!   `ToolContext` carrying the call's budget and cancel signal — because the
//!   short escalation grace that keeps it fast is a parameter of that chain; its
//!   rustdoc says what name dispatch it therefore leaves to the `run_riscv`
//!   cases.
//!
//! Fake `rustc`/`git` binaries are shell scripts in a tempdir prepended to
//! `PATH`. cargo-nextest runs each test in its own process, so that mutation
//! cannot leak into a sibling test; the cases that need the real binaries never
//! touch `PATH`.
//!
//! ## What "gone" means
//!
//! A process reports its exit to its parent, and these tests are not the parent
//! of everything they watch (a backgrounded `sleep`, a `setsid` escapee, a
//! compiler shim). So liveness is observed the portable way —
//! `getpgid(2)` on Unix, `tasklist` on Windows — and every assertion waits for
//! **eventually gone** within a bounded deadline instead of demanding immediate
//! absence: a killed orphan's zombie is reaped by init a moment later.

use choreo_daemon::tools::test_support::{
    CancelSignal, KillPolicy, OutputMode, RecordFraming, SpawnSpec, Stop, cancel_pair, run_child,
    spawn_with_streaming,
};
#[cfg(unix)]
use choreo_daemon::tools::test_support::{open_pidfd, setup_child, signal_child_tree};
use crossbeam_channel::{Receiver, RecvTimeoutError};
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long a cancelled call may run before *its own deadline* is what stopped
/// it. Generous on purpose: a test that fails must be reporting a broken cancel
/// path, not an accidentally expired budget.
const CALL_BUDGET: Duration = Duration::from_secs(60);

/// How long the call gets to come back after its cancel. A cancel that has not
/// returned the call by now is a hang, not a race.
///
/// It sits far above the per-case escalation graces ([`PUSH_CANCEL_GRACE`] and
/// [`SHELL_HANDLER_CANCEL_GRACE`]) on purpose: a graceful stop that is slow to
/// escalate must still be *awaited* here, so that what it did is reported by the
/// assertions on the outcome rather than by this cap.
const RESULT_DEADLINE: Duration = Duration::from_secs(30);

/// How long a child gets to emit its readiness line (or a shim its pid file).
const READY_DEADLINE: Duration = Duration::from_secs(20);

/// How long a stopped process may linger before it counts as a leak. A killed
/// process is gone in milliseconds; the bound exists for the orphan whose zombie
/// is still awaiting a reaper.
const GONE_DEADLINE: Duration = Duration::from_secs(10);

/// Poll interval for the two observations only a poll can make: a process this
/// test did not spawn reports its exit to nobody it can reach, and a shim writes
/// its pid file when the scheduler gets to it. Every other wait in this file is
/// an event on a channel.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// The shell group's **production** cancel grace, mirrored here because the
/// constant itself is crate-private. The streaming helper arms it by default, so
/// every test that does not ask for a grace of its own exercises the policy
/// production ships.
const SHELL_CANCEL_GRACE: Duration = Duration::from_secs(1);

/// The grace the cancelled-push case arms: how long the stop waits for the
/// shim's `SIGTERM` handler before escalating to `SIGKILL`.
///
/// It is an **escalation deadline**, not a wait the case means to sit through.
/// The fixture's graceful path takes milliseconds — the shim's `trap` removes the
/// index lock and exits — and the grace is bounded by the leader's exit notice
/// rather than by the timer, so the passing case returns as soon as the handler
/// is done. Two seconds is therefore orders of magnitude of headroom, and no more
/// than that: it is short enough that a graceful path which never runs reaches the
/// `SIGKILL` and the call returns in about two seconds, turning a lost window into
/// a **fast failure at the index-lock assertion** instead of a slow one blamed on
/// [`RESULT_DEADLINE`].
const PUSH_CANCEL_GRACE: Duration = Duration::from_secs(2);

/// The grace the SIGTERM-handler case arms, in place of the shell group's
/// production one.
///
/// It is an **escalation deadline**, not a wait the case means to sit through:
/// the handler is already waiting when the cancel lands (the script starts its
/// sleep before reporting readiness), so it writes its marker and exits in
/// milliseconds, and the escalation ends on the leader's exit notice rather than
/// on the timer. Five seconds is orders of magnitude of headroom over that path
/// while sitting far below [`RESULT_DEADLINE`], so a graceful path that never
/// completes still reaches the `SIGKILL` and the call returns after one grace —
/// a fast failure at the marker assertion that names the handler, not a timeout
/// blamed on the await cap.
const SHELL_HANDLER_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// A streamed run's outcome with its error flattened to a string, so a worker
/// thread can hand it back over a channel without carrying the error type's
/// lifetime into the test.
type RunOutcome = Result<(Output, Option<Stop>), String>;

/// A push's own outcome, flattened the same way so a worker thread can hand it
/// back over a channel without carrying the tool's error type into the test.
#[cfg(unix)]
type PushOutcome = Result<String, String>;

// ── channels and pids ────────────────────────────────────────────────────────

/// Run `cmd` on a worker thread through [`run_child`]'s streaming path under an
/// explicit kill policy, so the test thread can watch the output and fire the
/// cancel while the child is still running.
///
/// The spec is the one the shell group's [`spawn_with_streaming`] builds — the
/// same streamed output, the same no-framing — with the policy lifted into a
/// parameter. A test whose subject is the escalation's order rather than the
/// production grace arms a grace of its own here; the caller that wants the
/// shipped behaviour uses [`spawn_streaming_in_background`].
///
/// Returns the outcome channel and the streamed-output channel. The stream
/// disconnects when the run ends, so a test that over-reads it fails with a
/// message rather than blocking.
fn spawn_streaming_in_background_with(
    mut cmd: Command,
    signal: CancelSignal,
    kill: KillPolicy,
) -> (Receiver<RunOutcome>, Receiver<Vec<u8>>) {
    let (stream_tx, stream_rx) = crossbeam_channel::unbounded();
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let outcome = run_child(SpawnSpec {
            cmd: &mut cmd,
            budget: CALL_BUDGET,
            cancel: Some(&signal),
            kill,
            output: OutputMode::Streamed(stream_tx),
            framing: RecordFraming::none(),
        })
        .map_err(|e| e.to_string());
        // The receiver may already be gone if the test failed and dropped it;
        // the outcome is simply lost then.
        let _ = done_tx.send(outcome);
    });
    (done_rx, stream_rx)
}

/// Run `cmd` through the shell group's streaming path on a worker thread under
/// the policy production ships: graceful on a cancel, hard on a deadline.
fn spawn_streaming_in_background(
    cmd: Command,
    signal: CancelSignal,
) -> (Receiver<RunOutcome>, Receiver<Vec<u8>>) {
    spawn_streaming_in_background_with(cmd, signal, KillPolicy::cancellable(SHELL_CANCEL_GRACE))
}

/// Wait for a background run to return, bounded by [`RESULT_DEADLINE`].
fn await_run(done: &Receiver<RunOutcome>) -> Result<(Output, Option<Stop>), String> {
    match done.recv_deadline(Instant::now() + RESULT_DEADLINE) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "the call did not return within {RESULT_DEADLINE:?} of its cancel or deadline"
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("the worker thread dropped the call's outcome channel".to_string())
        }
    }
}

/// Read streamed output into `text` until it contains `needle`.
///
/// The wait is an event on the output channel with a deadline — never a sleep —
/// and the buffer is the caller's so one test can wait for several markers in
/// sequence (a pid line from the shell and a pid line from a grandchild arrive
/// in either order).
fn await_stream_line(
    stream: &Receiver<Vec<u8>>,
    text: &mut String,
    needle: &str,
) -> Result<(), String> {
    if text.contains(needle) {
        return Ok(());
    }
    let until = Instant::now() + READY_DEADLINE;
    loop {
        match stream.recv_deadline(until) {
            Ok(chunk) => {
                text.push_str(&String::from_utf8_lossy(&chunk));
                if text.contains(needle) {
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "the child never wrote `{needle}` within {READY_DEADLINE:?}; output so far: {text}"
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!(
                    "the child's output ended before `{needle}` appeared; output: {text}"
                ));
            }
        }
    }
}

/// The first integer following `prefix` in the child's output.
fn pid_after(text: &str, prefix: &str) -> Result<u32, String> {
    let after = text.split_once(prefix).map_or_else(
        || Err(format!("no `{prefix}` line in the child's output: {text}")),
        |(_before, after)| Ok(after),
    )?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse::<u32>()
        .map_err(|e| format!("`{prefix}` is not followed by a pid ({e}): {text}"))
}

/// Is `pid` still a live process?
///
/// `getpgid(2)` is the `/proc`-free way to ask: it fails with `ESRCH` once the
/// process is gone. It still *succeeds* for a zombie nobody has reaped yet, which
/// is why callers wait for "eventually gone" rather than asserting absence.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    rustix::process::Pid::from_raw(raw)
        .is_some_and(|pid| rustix::process::getpgid(Some(pid)).is_ok())
}

/// Is `pid` still a live process? `tasklist` filtered to that pid is the
/// `/proc`-free answer, and needs no handle we would have to close.
#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    Command::new("tasklist")
        .args(["/FI", &filter, "/NH"])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&pid.to_string()))
}

/// Wait until `pid` is gone, failing with a message naming what should have
/// killed it.
///
/// This is the bounded, documented poll the harness notes allow: the process is
/// often not this test's child, so no channel can report its exit and the loop
/// *is* the wait. It fails loudly rather than hanging.
fn await_pid_gone(pid: u32, why: &str) -> Result<(), String> {
    let until = Instant::now() + GONE_DEADLINE;
    while pid_alive(pid) {
        if Instant::now() >= until {
            return Err(format!(
                "pid {pid} was still alive {GONE_DEADLINE:?} after {why}"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Ok(())
}

/// Is `name` runnable on this host? Used to skip a case cleanly instead of
/// failing it on a machine that simply lacks the binary.
fn binary_available(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

// ── the shell group: what a cancel does to a real command ────────────────────

/// A `sh -c` command with both pipes taken, as the streamed runner requires.
#[cfg(unix)]
fn sh(script: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// A cancel must kill the command's process group, and the call must report that
/// it was cancelled.
///
/// The pids come from the command itself: `$$` is the shell running the script,
/// which is also its group's id because `run_child` makes every child a group
/// leader. That makes the shell's own pid the name of the tree the cancel has to
/// take down — one process here, the whole group in the cases below.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_cancelled_shell_call_kills_its_process_group() {
    let (signal, handle) = cancel_pair();
    let (done, stream) = spawn_streaming_in_background(sh("echo ready $$; sleep 60"), signal);

    // Waiting for the readiness line first is what makes the cancel land on a
    // running child instead of racing the spawn.
    let mut text = String::new();
    await_stream_line(&stream, &mut text, "ready ").expect("the child must report readiness");
    let leader = pid_after(&text, "ready ").expect("the readiness line must carry the shell's pid");
    assert!(
        pid_alive(leader),
        "the shell must still be running when the cancel fires"
    );

    handle.send();
    let (_output, stop) = await_run(&done).expect("the cancelled call must return");
    assert_eq!(
        stop,
        Some(Stop::Cancelled),
        "a fired cancel must be reported as one"
    );
    await_pid_gone(leader, "the cancel").expect("the cancel must kill the shell");
}

/// The group kill's documented trade-off, pinned: everything the command started
/// inside its own process group dies with it, **including a job it deliberately
/// backgrounded**.
///
/// `sleep 60 &` is a real grandchild, so a direct-child kill would leave it
/// running with the tool's pipes — the exact leak the group kill exists to
/// prevent. Keeping work alive past a call is what `setsid`/`nohup` are for (see
/// [`a_setsid_detached_grandchild_survives_the_cancel`]); a background job is
/// not a way to outlive the call, and that is the intended behaviour rather than
/// an accident.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_background_job_dies_with_the_group() {
    let (signal, handle) = cancel_pair();
    let (done, stream) =
        spawn_streaming_in_background(sh("sleep 60 & echo bg $!; echo ready $$; sleep 60"), signal);

    let mut text = String::new();
    await_stream_line(&stream, &mut text, "ready ").expect("the child must report readiness");
    await_stream_line(&stream, &mut text, "bg ").expect("the child must report the job's pid");
    let background = pid_after(&text, "bg ").expect("the `bg` line must carry a pid");
    let leader = pid_after(&text, "ready ").expect("the readiness line must carry the shell's pid");
    assert!(pid_alive(background), "the background job must be running");
    assert!(pid_alive(leader), "the shell must be running");

    handle.send();
    let (_output, stop) = await_run(&done).expect("the cancelled call must return");
    assert_eq!(stop, Some(Stop::Cancelled));
    await_pid_gone(leader, "the cancel").expect("the cancel must kill the shell");
    await_pid_gone(background, "the group kill")
        .expect("the group kill must reach the backgrounded job");
}

/// A cancel must kill a **grandchild that ignores `SIGTERM`** — the process the
/// escalation after the grace exists for.
///
/// The `SIGTERM` reaches the whole group, and the outer shell (default disposition)
/// exits at once, which leaves the grandchild. The final `SIGKILL` is addressed by
/// the leader's pid, which is the process-group id, so it only reaches the group
/// while the leader is still allocated: the reaper observes the exit without
/// reaping, and the leader stays a zombie until the tree has been signalled.
///
/// The grandchild sets `SIG_IGN` before the cancel fires, and `SIG_IGN` is
/// inherited across `exec`, so its own `sleep` ignores the `SIGTERM` too. Its
/// readiness line makes "the trap is installed" an event rather than a timing
/// assumption.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_cancel_kills_a_grandchild_that_ignores_sigterm() {
    let (signal, handle) = cancel_pair();
    let (done, stream) = spawn_streaming_in_background(
        sh(
            "sh -c 'trap \"\" TERM; echo innerready; sleep 60' &\necho inner $!\necho ready $$\nsleep 60",
        ),
        signal,
    );

    let mut text = String::new();
    await_stream_line(&stream, &mut text, "innerready")
        .expect("the grandchild must install its SIGTERM trap before the cancel");
    await_stream_line(&stream, &mut text, "inner ")
        .expect("the child must report the grandchild's pid");
    await_stream_line(&stream, &mut text, "ready ").expect("the child must report readiness");
    let ignored = pid_after(&text, "inner ").expect("the `inner` line must carry a pid");
    let leader = pid_after(&text, "ready ").expect("the readiness line must carry the shell's pid");
    assert!(
        pid_alive(leader),
        "the shell must still be running when the cancel fires"
    );
    assert!(
        pid_alive(ignored),
        "the grandchild must be running when the cancel fires"
    );

    handle.send();
    let (_output, stop) = await_run(&done).expect("the cancelled call must return");
    assert_eq!(stop, Some(Stop::Cancelled));
    await_pid_gone(leader, "the cancel").expect("the cancel must kill the shell");
    await_pid_gone(ignored, "the escalation's SIGKILL")
        .expect("the escalation must kill a grandchild that ignored SIGTERM");
}

/// The escape hatch, and the counterweight to the test above: a grandchild that
/// leaves the process group with `setsid` **survives** the cancel.
///
/// Signalling a group is a deliberate choice over walking a process tree: it
/// cannot miss a descendant that stayed in the group, and by the same token it
/// cannot reach one that left. This test states that boundary so a future change
/// to tree-kill semantics has to notice it.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_setsid_detached_grandchild_survives_the_cancel() {
    if !binary_available("setsid") {
        eprintln!("setsid not available; skipping the escape-hatch test");
        return;
    }

    let (signal, handle) = cancel_pair();
    // The inner script prints its OWN pid, so the assertion does not depend on
    // whether this `setsid` execs or forks.
    let (done, stream) = spawn_streaming_in_background(
        sh("setsid sh -c 'echo escaped $$; sleep 60' &\necho ready $$\nsleep 60"),
        signal,
    );

    let mut text = String::new();
    await_stream_line(&stream, &mut text, "escaped ")
        .expect("the detached grandchild must report its pid");
    await_stream_line(&stream, &mut text, "ready ").expect("the child must report readiness");
    let escaped = pid_after(&text, "escaped ").expect("the `escaped` line must carry a pid");
    let leader = pid_after(&text, "ready ").expect("the readiness line must carry the shell's pid");

    handle.send();
    let (_output, stop) = await_run(&done).expect("the cancelled call must return");
    assert_eq!(stop, Some(Stop::Cancelled));
    await_pid_gone(leader, "the cancel").expect("the cancel must kill the shell");
    assert!(
        pid_alive(escaped),
        "a setsid-detached grandchild is outside the group and must survive the cancel"
    );

    // Clean up what the test deliberately let escape, and prove the cleanup
    // landed so a failing run cannot leave a `sleep 60` behind.
    kill_escaped(escaped).expect("the escapee must be killable");
    await_pid_gone(escaped, "the test's own cleanup").expect("the cleanup must land");
}

/// Best-effort teardown of a tree this test let escape: `setsid` made it a
/// session and group leader, so the group signal reaches the `sleep` it started
/// as well as itself.
#[cfg(unix)]
fn kill_escaped(pid: u32) -> Result<(), String> {
    let raw = i32::try_from(pid).map_err(|e| format!("pid {pid} does not fit an i32: {e}"))?;
    let pid = rustix::process::Pid::from_raw(raw)
        .ok_or_else(|| format!("{raw} does not name a process"))?;
    let signal = rustix::process::Signal::KILL;
    if rustix::process::kill_process_group(pid, signal).is_err() {
        // Not a group leader after all (a `setsid` that forked): fall back to
        // the process itself rather than leaving it running.
        rustix::process::kill_process(pid, signal).map_err(|e| format!("kill {pid}: {e}"))?;
    }
    Ok(())
}

/// A cancel is **graceful on purpose**: the group gets `SIGTERM` and a grace
/// before the `SIGKILL`, so a command's handler runs.
///
/// The marker file is the proof: the script only writes it from its `SIGTERM`
/// handler, so its presence means the escalation gave the handler its moment
/// rather than killing outright.
///
/// The shell starts its `sleep` **before** reporting readiness and waits on it
/// with `wait`, so the cancel always lands on a group that already contains the
/// sleep. Announcing readiness before starting the sleep leaves a window where
/// the group `SIGTERM` misses the not-yet-forked sleep, and a shell with a
/// pending trapped signal waits for its foreground child before running the
/// handler — so the grace would elapse and the `SIGKILL` would take the handler
/// with it. Putting the sleep first closes that window: the handler is already
/// waiting and runs in milliseconds.
///
/// The grace is this test's **own**, not the shell group's production one: the
/// property is the order of the two signals, and the production grace's length
/// is a tuning decision the shell group owns rather than something to pin here.
/// It is short ([`SHELL_HANDLER_CANCEL_GRACE`]) so a lost handler fails fast at
/// the marker assertion, well short of [`RESULT_DEADLINE`].
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_cancel_runs_the_sigterm_handler_before_the_hard_kill() {
    let dir = tempfile::tempdir().expect("tempdir for the marker");
    let marker = dir.path().join("handled.txt");
    let marker_path = marker
        .to_str()
        .expect("the marker path must be valid UTF-8")
        .to_string();

    let (signal, handle) = cancel_pair();
    // The trap is installed first and the sleep is running in the group before
    // the readiness line, so a cancel sent after that line always reaches both
    // the shell and its sleep. See the doc comment for the race this closes.
    let script = format!(
        "trap 'printf handled > {marker_path}; exit 0' TERM\nsleep 60 &\necho ready $$\nwait"
    );
    let (done, stream) = spawn_streaming_in_background_with(
        sh(&script),
        signal,
        KillPolicy::cancellable(SHELL_HANDLER_CANCEL_GRACE),
    );

    let mut text = String::new();
    await_stream_line(&stream, &mut text, "ready ").expect("the child must report readiness");
    let leader = pid_after(&text, "ready ").expect("the readiness line must carry the shell's pid");

    handle.send();
    let (_output, stop) = await_run(&done).expect("the cancelled call must return");
    assert_eq!(stop, Some(Stop::Cancelled));

    let handled = std::fs::read_to_string(&marker).unwrap_or_else(|e| {
        panic!(
            "the SIGTERM handler never ran (no marker at {}): {e}",
            marker.display()
        )
    });
    assert_eq!(handled, "handled", "the handler's own output is the proof");
    await_pid_gone(leader, "the cancel").expect("the cancel must kill the shell");
}

/// No signal fires at all: an expired budget is the whole trigger, and the kill
/// is hard — a command that already overran its budget has nothing left to be
/// polite about.
///
/// This is the `git`/`rustc` fix at the primitive, so it goes through
/// [`run_child`] with no cancel signal: a buffered capture is enough, and both
/// pids (`$!` for the grandchild, `$$` for the leader) prove the group died
/// rather than just the direct child.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn an_expired_budget_kills_the_tree_without_any_cancel() {
    let mut cmd = sh("sleep 60 & echo child $!; echo leader $$; wait");
    let (output, stop) = run_child(SpawnSpec {
        cmd: &mut cmd,
        // One second. The budget counts from the spawn — `run_child` starts the
        // clock immediately before `cmd.spawn()` — so what has to fit inside it
        // is `sh` starting and running its two `echo`s, not the `wait` that
        // follows. Measured on a 16-core host, both pid lines are written
        // 1.5-3.3 ms after the fork when idle and at worst 8.7 ms with every
        // core saturated, so a second is over a hundred times the headroom the
        // shell needs; and since the deadline is what this test's wall time is,
        // that bound is what keeps it at about a second.
        budget: Duration::from_secs(1),
        cancel: None,
        kill: KillPolicy::cancellable(Duration::from_secs(1)),
        output: OutputMode::Buffered,
        framing: RecordFraming::none(),
    })
    .expect("the child must be spawned and reaped");

    assert_eq!(
        stop,
        Some(Stop::TimedOut),
        "an exhausted budget must be reported as a timeout"
    );
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let leader = pid_after(&text, "leader ").expect("the `leader` line must carry the shell's pid");
    let child = pid_after(&text, "child ").expect("the `child` line must carry the job's pid");
    await_pid_gone(leader, "the deadline").expect("the deadline must kill the shell");
    await_pid_gone(child, "the deadline's group kill")
        .expect("the deadline's group kill must reach the grandchild");
}

// ── the tools: the call's signal has to reach the child ──────────────────────

/// Prepend `dir` to this process's `PATH` so the tool's children resolve a
/// shimmed binary first.
///
/// Safe to do process-wide here for two reasons: cargo-nextest runs each test in
/// its own process, so the change cannot reach a sibling test, and every caller
/// installs the shim before it spawns its first thread — which is what makes
/// `set_var`'s "no concurrent reader" requirement hold.
#[cfg(unix)]
fn prepend_path(dir: &Path) -> Result<(), String> {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let entries = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&inherited));
    let joined = std::env::join_paths(entries).map_err(|e| format!("join PATH: {e}"))?;
    unsafe { std::env::set_var("PATH", joined) };
    Ok(())
}

/// Replace this process's `PATH` with `dir` alone — the "this binary does not
/// exist" shape for a test that needs a spawn to fail.
///
/// The same `set_var` reasoning as [`prepend_path`] applies; this variant is used
/// before any thread exists.
fn restrict_path_to(dir: &Path) -> Result<(), String> {
    let joined = std::env::join_paths([dir]).map_err(|e| format!("join PATH: {e}"))?;
    unsafe { std::env::set_var("PATH", joined) };
    Ok(())
}

/// Write an executable shell script named `name` into `dir`.
#[cfg(unix)]
fn write_shim(dir: &Path, name: &str, body: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.join(name);
    std::fs::write(&path, body).map_err(|e| format!("write {}: {e}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

/// Wait until a shim has recorded its pid, then return it.
///
/// The shim is a different process writing a file, so a bounded poll is the only
/// observation available — and seeing the pid is what proves the cancel below
/// lands inside the step it is aimed at.
#[cfg(unix)]
fn await_pid_file(path: &Path) -> Result<u32, String> {
    let until = Instant::now() + READY_DEADLINE;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Ok(pid);
        }
        if Instant::now() >= until {
            return Err(format!(
                "no pid appeared in {} within {READY_DEADLINE:?}",
                path.display()
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Dispatch one tool call through the REAL registry on a worker thread, with a
/// context carrying this call's budget and cancel signal — the same pair the
/// dispatcher resolves for a real request.
///
/// The context is built on the worker thread so the signal can be moved in
/// rather than shared: a cancel signal is a queue, and handing the same receiver
/// to two waiters would split the one wakeup between them.
#[cfg(unix)]
fn dispatch_tool_in_background(
    name: &str,
    args_json: String,
    working_dir: Option<std::path::PathBuf>,
    signal: CancelSignal,
    budget: Duration,
) -> Receiver<Result<choreo_daemon::tools::ToolOutput, String>> {
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    let name = name.to_string();
    std::thread::spawn(move || {
        use choreo_daemon::tools::context::ToolContext;
        use choreo_daemon::tools::{ToolOutputFormat, ToolRegistry};

        let registry = ToolRegistry::new().build();
        let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded();
        let mut ctx = ToolContext::new(1, std::sync::Arc::new(crate::common::test_db()), daemon_tx);
        choreo_daemon::tools::test_support::install_cancel_signal(&mut ctx, signal);
        ctx.budget = Some(budget);

        let call = choreo_ai_protocols::ChatToolCall {
            id: "choreo-cancel-test".to_string(),
            name,
            arguments_json: args_json,
            caller: None,
        };
        // Nobody consumes the streamed chunks in these tests (both tools emit at
        // most a command header); the receiver stays alive so the sends succeed.
        let (output_tx, _output_rx) = crossbeam_channel::unbounded();
        let outcome = registry
            .execute_streaming_json(
                &call,
                ToolOutputFormat::Text,
                output_tx,
                None,
                working_dir.as_deref(),
                Some(&ctx),
                None,
            )
            .map_err(|e| e.to_string());
        // Held for the whole call: a dropped receiver would turn any daemon
        // command the tool sent into a silent no-op. Dropped here, after the
        // call, rather than at the end of the closure for that reason.
        drop(daemon_rx);
        let _ = done_tx.send(outcome);
    });
    done_rx
}

/// Wait for a dispatched tool call to return, bounded by [`RESULT_DEADLINE`].
#[cfg(unix)]
fn await_tool_output(
    done: &Receiver<Result<choreo_daemon::tools::ToolOutput, String>>,
) -> Result<choreo_daemon::tools::ToolOutput, String> {
    match done.recv_deadline(Instant::now() + RESULT_DEADLINE) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "the tool call did not return within {RESULT_DEADLINE:?} of its cancel"
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("the worker thread dropped the tool call's outcome channel".to_string())
        }
    }
}

/// A cancelled `run_riscv` build must take the compiler's tree with it.
///
/// `rustc` on `PATH` is a shim: it answers the tool's `--version` probe normally
/// and hangs on the real build, recording its pid. Cancelling *mid-build* is the
/// case that matters — the compiler is the one step of this tool that can run for
/// a minute — and the pid file is what proves the cancel landed there rather than
/// during the probe or the `rustfmt` pass that precede it.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_cancelled_riscv_compile_kills_the_compiler() {
    let dir = tempfile::tempdir().expect("tempdir for the shim");
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("create the shim directory");
    let pid_file = dir.path().join("rustc.pid");
    let shim = format!(
        "#!/bin/sh\n\
         # Stand-in rustc: answer the version probe, otherwise record this pid and\n\
         # hang, standing in for a build that is still working.\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             --version) printf 'rustc 1.999.0 (choreo test shim)\\n'; exit 0 ;;\n\
           esac\n\
         done\n\
         printf '%s' \"$$\" > '{pid}'\n\
         sleep 60\n",
        pid = pid_file.display()
    );
    write_shim(&bin, "rustc", &shim).expect("write the rustc shim");
    prepend_path(&bin).expect("prepend the shim directory to PATH");

    let (signal, handle) = cancel_pair();
    let args = serde_json::json!({ "source": "fn main() { choreo::exit(0); }" }).to_string();
    let done = dispatch_tool_in_background(
        "run_riscv",
        args,
        Some(dir.path().to_path_buf()),
        signal,
        CALL_BUDGET,
    );

    let compiler = await_pid_file(&pid_file).expect("the shim must record its pid");
    assert!(pid_alive(compiler), "the compiler must be running");

    handle.send();
    let output = await_tool_output(&done).expect("the cancelled tool call must return");
    assert!(
        output.is_error,
        "a cancelled compile is an error, not a result: {}",
        output.content
    );
    assert!(
        output.content.contains("cancelled"),
        "the result must name the cancel: {}",
        output.content
    );
    await_pid_gone(compiler, "the cancel").expect("the cancel must kill the compiler");
}

/// Install a `rustc` shim in a fresh `bin` directory under `dir`, prepend it to
/// `PATH`, and return the path of the pid file it writes.
///
/// The shim records its pid as its very first action — for the `--version` probe
/// and for the real build alike — so the file's existence is the proof that
/// `run_riscv` started *some* `rustc`. It answers the probe normally and hangs
/// where a build would be, so a test that sees it record a pid can also watch the
/// cancellation kill it.
///
/// `rustfmt` is deliberately left to the host. `run_riscv` formats the source once
/// for the invocation description (before the call is dispatched, with no signal
/// behind it) and again inside the compile sequence, so a shim for it would be
/// invoked by a step no cancel can reach; the compiler is the child whose start a
/// cancelled call must actually prevent.
#[cfg(unix)]
fn install_rustc_shim(dir: &Path) -> Result<PathBuf, String> {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| format!("create {}: {e}", bin.display()))?;
    let pid_file = dir.join("rustc.pid");
    let shim = format!(
        "#!/bin/sh\n\
         # Stand-in rustc: record that this step ran, answer the version probe, then\n\
         # hang, standing in for a build that is still working.\n\
         printf '%s' \"$$\" > '{pid}'\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             --version) printf 'rustc 1.999.0 (choreo test shim)\\n'; exit 0 ;;\n\
           esac\n\
         done\n\
         sleep 60\n",
        pid = pid_file.display()
    );
    write_shim(&bin, "rustc", &shim)?;
    prepend_path(&bin)?;
    Ok(pid_file)
}

/// A `run_riscv` call cancelled **before it is dispatched** must not start the
/// compiler at all — not the build, and not even the `rustc --version` probe that
/// precedes it.
///
/// The shim's pid file is the assertion: it records its pid as its very first
/// action, so its absence means no `rustc` of any kind was executed. This is the
/// shape a user sees when Esc lands before the call gets going, and it must read
/// as a cancellation rather than as anything the compiler did.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_riscv_call_cancelled_before_dispatch_starts_no_compiler() {
    let dir = tempfile::tempdir().expect("tempdir for the shim");
    let rustc_pid = install_rustc_shim(dir.path()).expect("install the rustc shim");

    // Latched before the worker thread exists, so the call is already cancelled by
    // the time its first child would be spawned — the pre-spawn gate's own case,
    // with no race to lose against a running process.
    let (signal, handle) = cancel_pair();
    handle.send();
    let args = serde_json::json!({ "source": "fn main() { choreo::exit(0); }" }).to_string();
    let done = dispatch_tool_in_background(
        "run_riscv",
        args,
        Some(dir.path().to_path_buf()),
        signal,
        CALL_BUDGET,
    );

    let output = await_tool_output(&done).expect("the cancelled tool call must return");
    assert!(
        output.is_error,
        "a cancelled call is an error, not a result: {}",
        output.content
    );
    assert!(
        output.content.contains("compilation was cancelled"),
        "the result must name the cancel: {}",
        output.content
    );
    assert!(
        !output.content.contains("compilation error"),
        "a cancelled call must not read as a failed build: {}",
        output.content
    );
    assert!(
        !rustc_pid.exists(),
        "the compiler must never have been started: {}",
        rustc_pid.display()
    );
}

/// A cancel is sticky at the primitive's own boundary: once it has been consumed by
/// the child it stopped, a **later child of the same call is refused** rather than
/// started.
///
/// This is the shell shape of the `run_riscv` defect — one call, several children in
/// sequence, one signal — and it uses real processes because the property is about
/// what the wait does: the first child is killed by the wakeup it consumed, and a
/// second child under the same signal must not run to its full budget on a call the
/// dispatcher has already reported as cancelled.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_cancel_consumed_by_one_child_refuses_the_next() {
    let (signal, handle) = cancel_pair();
    let (stream_tx, stream_rx) = crossbeam_channel::unbounded();
    // Scoped, so the signal outlives the child it stopped: the second run below is
    // the same call, and its whole point is the state the first one left behind.
    let first = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut cmd = sh("echo ready $$; sleep 60");
            spawn_with_streaming(
                &mut cmd,
                CALL_BUDGET,
                Some(&signal),
                RecordFraming::none(),
                stream_tx,
            )
        });
        // Readiness first, so the cancel lands on a running child rather than
        // racing the spawn.
        let mut text = String::new();
        await_stream_line(&stream_rx, &mut text, "ready ")
            .expect("the child must report readiness");
        handle.send();
        worker
            .join()
            .expect("the child's run thread must not panic")
    })
    .map_err(|e| e.to_string());
    let (_output, stop) = first.expect("the cancelled child must return");
    assert_eq!(
        stop,
        Some(Stop::Cancelled),
        "the first child must be stopped by the cancel"
    );

    // The one wakeup is gone; the call is not. A second child of the same call must
    // be refused, and refused *as a cancellation* — not as a spawn failure.
    let mut second = sh("echo should-not-run");
    let (sink, _sink_rx) = crossbeam_channel::unbounded();
    let refused = spawn_with_streaming(
        &mut second,
        CALL_BUDGET,
        Some(&signal),
        RecordFraming::none(),
        sink,
    );
    let Err(error) = refused else {
        panic!("a cancelled call must not start another child");
    };
    assert!(
        error.to_string().contains("cancelled"),
        "the refusal must name the cancel: {error}"
    );
}

/// Run real `git` in `repo` (used to build the fixture before the shim takes
/// over `PATH`).
#[cfg(unix)]
fn real_git(repo: &Path, args: &[&str]) -> Result<(), String> {
    let status = Command::new("git")
        .args(args)
        .current_dir(repo)
        .status()
        .map_err(|e| format!("spawn git {args:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("git {args:?} failed with {status}"))
    }
}

/// Run one real `git_push` on a worker thread under an explicit kill policy.
///
/// The context is the one a dispatched call gets — this call's budget and cancel
/// signal — so the cancel still has to travel from the tool entry point, through
/// the push's own spawn chain, to the `git` child three layers down. Only the
/// grace is the test's, so a case whose subject is the escalation's *order* arms
/// its own with the bound its failure mode needs: short enough that a stop which
/// never escalates still returns the call in seconds (see
/// [`PUSH_CANCEL_GRACE`]), while every other push keeps the git group's
/// production policy.
///
/// The context is built on the worker thread so the signal can be moved in
/// rather than shared: a cancel signal is a queue, and handing the same receiver
/// to two waiters would split the one wakeup between them.
#[cfg(unix)]
fn push_in_background_with(
    args_json: String,
    signal: CancelSignal,
    budget: Duration,
    kill: KillPolicy,
) -> Receiver<PushOutcome> {
    let (done_tx, done_rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        use choreo_daemon::tools::context::ToolContext;

        let (daemon_tx, daemon_rx) = crossbeam_channel::unbounded();
        let mut ctx = ToolContext::new(1, std::sync::Arc::new(crate::common::test_db()), daemon_tx);
        choreo_daemon::tools::test_support::install_cancel_signal(&mut ctx, signal);
        ctx.budget = Some(budget);

        let outcome = choreo_daemon::tools::test_support::git_push_with_policy_for_test(
            &args_json,
            None,
            Some(&ctx),
            kill,
        );
        // Held for the whole call: a dropped receiver would turn any daemon
        // command the push sent into a silent no-op.
        drop(daemon_rx);
        let _ = done_tx.send(outcome);
    });
    done_rx
}

/// Wait for a background push to return, bounded by [`RESULT_DEADLINE`].
#[cfg(unix)]
fn await_push(done: &Receiver<PushOutcome>) -> Result<PushOutcome, String> {
    match done.recv_deadline(Instant::now() + RESULT_DEADLINE) {
        Ok(outcome) => Ok(outcome),
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "the push did not return within {RESULT_DEADLINE:?} of its cancel"
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err("the worker thread dropped the push's outcome channel".to_string())
        }
    }
}

/// A cancelled `git_push` must stop the `git` child, and the stop must be
/// **graceful**: git's own `SIGTERM` handler runs before the `SIGKILL` that
/// follows it.
///
/// The shim does what a real push would around the stop: it takes
/// `.git/index.lock`, installs a `SIGTERM` handler that removes it, and then
/// hangs. So the lock's absence after the call is a direct assertion that the
/// graceful path ran a handler before the hard kill — a hard kill would leave the
/// lock behind and wedge the next invocation.
///
/// The grace is this test's **own**, not the git group's production one: the
/// property is that a cancel is graceful at all and that the escalation is
/// `SIGTERM`-then-`SIGKILL`, while the production grace's length is a tuning
/// decision the git group owns rather than something to pin here; the two values
/// coinciding is a coincidence of tuning, not a dependency, and a change to the
/// production grace does not move this one. It is short
/// ([`PUSH_CANCEL_GRACE`]) because it bounds only the escalation: the shim's
/// handler finishes in milliseconds, so a lost window — the `SIGTERM` never
/// reaching a handler that cleans up — costs one grace and then fails here, at
/// the index-lock assertion that names the graceful path, rather than sitting out
/// [`RESULT_DEADLINE`] and blaming a timeout on a hang that never happened.
///
/// Driving the push through the crate's `test-utils` seam rather than the tool
/// registry is what makes that possible, and it costs this case one property: it
/// no longer covers *name* dispatch. The `run_riscv` cases above still cover that
/// a dispatched call's budget and signal reach a child the tool spawns three
/// layers down; what is asserted here is the escalation itself, on the real spawn
/// chain.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn a_cancelled_git_push_kills_git_and_leaves_no_index_lock() {
    let dir = tempfile::tempdir().expect("tempdir for the fixture repo and the shim");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create the fixture repo");
    std::fs::write(repo.join("a.txt"), "a").expect("write the fixture file");
    real_git(&repo, &["init", "-b", "main"]).expect("git init");
    real_git(&repo, &["config", "user.name", "Choreographr Test"]).expect("git config name");
    real_git(&repo, &["config", "user.email", "choreo@example.com"]).expect("git config email");
    real_git(&repo, &["add", "a.txt"]).expect("git add");
    real_git(&repo, &["commit", "-m", "fixture"]).expect("git commit");

    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("create the shim directory");
    let pid_file = dir.path().join("git.pid");
    let shim = format!(
        "#!/bin/sh\n\
         # Stand-in git: answer a version probe, otherwise take the index lock the\n\
         # way a push's packing step does and hang until something stops it.\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             --version) printf 'git version 2.999.0 (choreo test shim)\\n'; exit 0 ;;\n\
           esac\n\
         done\n\
         : > .git/index.lock\n\
         trap 'rm -f .git/index.lock; exit 0' TERM\n\
         printf '%s' \"$$\" > '{pid}'\n\
         sleep 60\n",
        pid = pid_file.display()
    );
    write_shim(&bin, "git", &shim).expect("write the git shim");
    prepend_path(&bin).expect("prepend the shim directory to PATH");

    let repo_path = repo.to_str().expect("the repo path must be valid UTF-8");
    let (signal, handle) = cancel_pair();
    let args = serde_json::json!({ "repo_path": repo_path, "remote": "origin" }).to_string();
    let done = push_in_background_with(
        args,
        signal,
        CALL_BUDGET,
        KillPolicy::cancellable(PUSH_CANCEL_GRACE),
    );

    let git_pid = await_pid_file(&pid_file).expect("the shim must record its pid");
    // The shim takes the lock before it records its pid, so a running shim means
    // the lock is held — which is what makes the absence check below meaningful
    // rather than vacuous.
    assert!(
        repo.join(".git/index.lock").exists(),
        "the shim must hold the index lock while it runs"
    );
    handle.send();
    let Err(error) = await_push(&done).expect("the cancelled push must return") else {
        panic!("a cancelled push is an error, not a result");
    };
    assert!(
        error.contains("cancelled"),
        "the result must name the cancel: {error}"
    );
    await_pid_gone(git_pid, "the cancel").expect("the cancel must kill git");
    assert!(
        !repo.join(".git/index.lock").exists(),
        "the graceful stop must let git remove its index lock before the SIGKILL"
    );
}

/// The Windows stop reaches descendants through the Job Object, not a signal: a
/// job termination is the only tree kill there is, and a cancel degrades to it
/// once the grace runs out.
///
/// The direct child is `cmd.exe` running a script that starts `powershell` and
/// waits, so the process this test watches is a **grandchild** — the property
/// under test is the tree kill, not "the direct child exited" (which
/// `run_child` returning at all already proves, since it blocks until the child
/// is reaped).
#[cfg(windows)]
#[test]
#[ignore = "integration"]
fn a_cancel_terminates_the_windows_job_object_tree() {
    let dir = tempfile::tempdir().expect("tempdir for the batch file");
    let script = "@echo off\npowershell -NoProfile -ExecutionPolicy Bypass -Command \
                  \"Write-Output ('ready ' + $PID); Start-Sleep -Seconds 60\"\n";
    std::fs::write(dir.path().join("shim.cmd"), script).expect("write shim.cmd");

    let (signal, handle) = cancel_pair();
    // A relative batch name keeps `cmd /C` free of the quoting rules a path with
    // spaces would drag in; the tempdir is the working directory instead.
    let mut cmd = Command::new("cmd");
    cmd.current_dir(dir.path())
        .args(["/C", "shim.cmd"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (done, stream) = spawn_streaming_in_background(cmd, signal);

    let mut text = String::new();
    await_stream_line(&stream, &mut text, "ready ").expect("the grandchild must report readiness");
    let descendant = pid_after(&text, "ready ").expect("the readiness line must carry a pid");
    assert!(
        pid_alive(descendant),
        "the grandchild must be running before the cancel"
    );

    handle.send();
    let (_output, stop) = await_run(&done).expect("the cancelled call must return");
    assert_eq!(stop, Some(Stop::Cancelled));
    await_pid_gone(descendant, "the job termination").expect("the job must kill the grandchild");
}

// ── `rustfmt`: the other tool child of the VM crate ──────────────────────────

/// `rustfmt` formatting is best effort: any failure — the binary missing, a
/// non-zero exit, a stop — falls back to the source as given, because the guest
/// is compiled from whatever this returns.
///
/// With `PATH` emptied, spawning `rustfmt` cannot succeed, so the fallback is the
/// only possible outcome. The source is deliberately one `rustfmt` *would*
/// rewrite, so returning it unchanged is the proof the formatter never ran.
#[test]
#[ignore = "integration"]
fn format_rust_source_returns_input_when_rustfmt_unavailable() {
    let dir = tempfile::tempdir().expect("tempdir for the empty PATH");
    restrict_path_to(dir.path()).expect("replace PATH with an empty directory");

    let src = "fn main(){let x=1;}";
    let result = choreo_daemon::format_rust_source_for_test(src);
    // The function either formats (rustfmt available) or returns the original;
    // either way it must not panic and must contain the fn.
    assert!(result.contains("fn main()"), "must contain fn main()");
    assert_eq!(
        result, src,
        "an unavailable rustfmt must fall back to the source as given"
    );
}

/// The real formatter, when the host has one: unformatted source comes back
/// formatted.
#[test]
#[ignore = "integration"]
fn format_rust_source_formats_when_rustfmt_available() {
    if !binary_available("rustfmt") {
        eprintln!("rustfmt not available; skipping the formatting test");
        return;
    }

    let result = choreo_daemon::format_rust_source_for_test("fn main(){let x=1;}");
    assert!(result.contains("fn main()"), "must contain fn main()");
    assert!(
        !result.contains("fn main(){"),
        "formatted source should not lack spaces: {result}"
    );
}

/// Already well-formatted code must not be mangled — the formatter is quotidian,
/// not a transformation step.
#[test]
#[ignore = "integration"]
fn format_rust_source_preserves_valid_code() {
    if !binary_available("rustfmt") {
        eprintln!("rustfmt not available; skipping the formatting test");
        return;
    }

    let src = "fn main() {\n    let x = 1;\n}\n";
    let result = choreo_daemon::format_rust_source_for_test(src);
    assert_eq!(result, "fn main() {\n    let x = 1;\n}");
}

// ── the platform layer: the spawn's own properties ───────────────────────────
//
// Below `run_child`: these call `setup_child`, `signal_child_tree` and
// `open_pidfd` directly (through the crate's `test-utils` seam), because what each
// pins — the process group the child is placed in, the armed parent-death signal,
// the two signal paths — is a property of the spawn, not of the wait.

/// Reap a spawned child on every exit path, including a panicking assertion.
///
/// `setup_child` deliberately places children in their own process group, which
/// also puts them *outside* the test runner's cleanup scope: a leaked child would
/// otherwise run to its own end and nextest could not reach it, because it lives
/// in a different group.
#[cfg(unix)]
struct ReapOnDrop(Child);

#[cfg(unix)]
impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The child must lead its **own** process group, because that is what makes
/// `killpg` reach its tree instead of this process's group.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn setup_child_places_child_in_its_own_process_group() {
    // `sh -c 'echo $$; …'` reports its own pid, then blocks so the test can inspect
    // the process group before killing it. Without `process_group(0)` the child
    // inherits this process's group (pgid == the test's pid) and the assertion
    // fails.
    let mut cmd = sh("echo $$; exec sleep 60");
    setup_child(&mut cmd);

    let mut child = cmd.spawn().expect("spawn child");
    let stdout = child.stdout.take().expect("take stdout");
    // A panicking assertion below must not leave the child behind: it lives in its
    // own group, so nothing else can clean it up.
    let _reap = ReapOnDrop(child);

    let mut reader = BufReader::new(stdout);
    let mut pid_line = String::new();
    reader.read_line(&mut pid_line).expect("read the child pid");
    let child_pid = pid_line.trim().parse::<i32>().expect("parse the child pid");

    let pid = rustix::process::Pid::from_raw(child_pid).expect("a parsed pid is nonzero");
    let pgid = rustix::process::getpgid(Some(pid)).expect("getpgid on a live child");
    assert_eq!(
        pgid.as_raw_pid(),
        child_pid,
        "the child must be the leader of its own process group"
    );
}

/// The parent-death signal must end a child whose spawning thread exits while the
/// daemon lives on — the Unix counterpart of the Windows Job Object's
/// `KILL_ON_JOB_CLOSE`, and the reason a daemon crash cannot leave a build
/// running forever.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "integration"]
fn pdeathsig_terminates_the_child_when_its_spawning_thread_exits() {
    use std::os::unix::process::ExitStatusExt as _;

    let (child_tx, child_rx) = crossbeam_channel::bounded::<Child>(1);
    let spawner = std::thread::spawn(move || {
        let mut cmd = Command::new("sh");
        // The child prints one line AFTER exec, which proves the pre-exec hook ran
        // and the signal is armed, then blocks. `exec sleep` keeps the armed signal
        // on the same process, whose default disposition ends it.
        cmd.args(["-c", "echo armed; exec sleep 5"])
            .stdout(Stdio::piped());
        setup_child(&mut cmd);
        let mut child = cmd.spawn().expect("spawn child");
        let stdout = child.stdout.take().expect("take stdout");
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("read the child's readiness line");
        assert_eq!(line.trim(), "armed");
        // Hand the child over and exit: the armed signal fires on THIS thread's
        // exit, which is the property under test.
        child_tx.send(child).expect("hand the child to the test");
    });

    // Bounded, so a broken hand-off fails the case instead of hanging the suite.
    let child = child_rx.recv_timeout(RESULT_DEADLINE).unwrap_or_else(|e| {
        panic!("the spawner must hand the child over within {RESULT_DEADLINE:?}: {e}")
    });
    let mut reap = ReapOnDrop(child);
    // The wait is the rendezvous: it cannot return until the signal has been
    // delivered (or the child's own `sleep 5` ended it, which the assertion below
    // catches).
    let status = reap.0.wait().expect("wait for the child");
    spawner.join().expect("spawner thread");
    assert_eq!(
        status.signal(),
        Some(rustix::process::Signal::TERM.as_raw()),
        "the child must have been terminated by SIGTERM, not left to finish: {status:?}"
    );
}

/// A child that is **not** its group's leader must be reached by the direct-signal
/// fallback, never by `killpg`.
///
/// Without the group isolation the child shares this process's group, so the pid is
/// not a group id: `killpg` would either fail or — in the recycled-pid case —
/// address an orphaned group and take down an unrelated tree. Guards the fallback
/// branch against silently becoming dead code.
#[cfg(unix)]
#[test]
#[ignore = "integration"]
fn signal_child_tree_falls_back_to_direct_signal_when_not_group_leader() {
    // `exec` makes the shell replace itself with `sleep`, so the direct signal
    // reaches the only process there is and no orphan grandchild outlives it.
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "exec sleep 30"]);
    let child = cmd.spawn().expect("spawn child");
    let pid = child.id();
    let mut reap = ReapOnDrop(child);

    assert!(
        signal_child_tree(pid, None, rustix::process::Signal::KILL),
        "the direct-signal fallback must reach a non-leader child"
    );
    // The child must have been SIGKILLed, not exited cleanly.
    assert!(!reap.0.wait().expect("wait on the killed child").success());
}

/// With a pidfd pinning the child's identity, the signal must reach the leader
/// through `pidfd_send_signal` and then sweep the group. Guards the Linux-only
/// pidfd branch against silently becoming dead code.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "integration"]
fn signal_child_tree_kills_group_through_pinned_pidfd() {
    let mut cmd = sh("sleep 30");
    setup_child(&mut cmd);
    let child = cmd.spawn().expect("spawn child");
    let pid = child.id();
    // Wrapped before the skip below, so the child is reaped on either path (a
    // `sleep 30` would otherwise linger until the test process exits).
    let mut reap = ReapOnDrop(child);
    // pidfd_open can be unavailable (kernel < 5.3, seccomp policy) even though the
    // child is alive; production degrades to the PID-based path in exactly that
    // case, so the case skips rather than failing.
    let Some(pidfd) = open_pidfd(pid) else {
        eprintln!("pidfd_open unavailable on this host; skipping the pinned-pidfd case");
        return;
    };

    assert!(
        signal_child_tree(pid, Some(&pidfd), rustix::process::Signal::KILL),
        "the pinned pidfd must reach a leader child"
    );
    // The child must have been SIGKILLed, not exited cleanly.
    assert!(!reap.0.wait().expect("wait on the killed child").success());
}
