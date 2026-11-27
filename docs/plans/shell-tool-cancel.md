# Plan: terminate a shell tool's processes when its request is cancelled

**Status:** proposed — research complete, nothing implemented.
**Date:** 2026-11-27
**Touches:** `choreo-daemon` only (`tools/{context,shell_util,sh,exec,fish,nu,powershell}.rs`,
`requests/{tool_execution,tool_use_turn}.rs`, `tests/it/`), plus one paragraph of
`ARCHITECTURE.md` and one row of `README.md`. **No wire change**: the TUI already
sends `ClientMessageType::Cancel` on Esc (`choreo-tui/src/connection/chat.rs:116`),
so `choreo-proto` and `PROTOCOL_VERSION` are untouched.

> **TL;DR.** Cancel is cooperative today: the worker sets `ToolContext.cancelled`
> and the shell tools ignore it (`_ctx`), so the only thing that ever kills a
> command's processes is its own timeout watchdog. The fix is a per-call cancel
> **channel** that the spawn helper selects on, reusing the pidfd/`killpg` (Unix)
> and Job Object (Windows) kill that already exists. One product decision has to
> be made first: the kill takes the child's whole **process group**, so a
> backgrounded `cmd &` dies with it. Making backgrounded jobs survive needs a PTY
> and job control — a much larger change (§2).

---

## 1. What happens today

| Layer | Code | Behaviour |
|---|---|---|
| Client | `choreo-tui/src/connection/chat.rs:116` | bare Esc sends `Cancel { stream_id: 0 }` (`CANCEL_ALL`) |
| Daemon loop | `choreo-daemon/src/daemon.rs:2781` `handle_cancel_request` | forwards `SessionCommand::Cancel`, cancels child sessions, force-closes the session's **provider** sockets, cancels MCP calls. The comment at `:2800` states the contract: *"Only provider sockets are affected — client connections and tools are untouched."* |
| Session | `sessions/handlers/inference.rs:232` `handle_cancel` | sends `()` on the request's `cancel_tx` |
| Worker | `requests/tool_use_turn.rs:809` | `select_biased!` cancel arm: sets `ToolContext.cancelled`, sends every wait-loop a kill, drains completed results |
| Wait loop | `requests/tool_execution.rs:1320` (serial), `:807` (concurrent) | records `tool '…' cancelled`, stops the streaming forwarder, discards the tool's late result. The execution thread "keeps running in the background" (`:815-819`) |
| Tool | `tools/sh.rs:95` (`_ctx`), `exec.rs:91`, `fish.rs:76`, `nu.rs:76`, `powershell.rs:121` | ignore the context entirely |
| Spawn helper | `tools/shell_util.rs:1700` `run_shell_streaming` → `:1439` `spawn_with_streaming` → `:628` `spawn_watchdog` | the **only** killer: the timeout expiry calls `kill_child_tree` (`:236`, pidfd pin + `killpg`, `Signal::KILL`) |

So Esc ends the turn and stops the live stream (the forwarder is killed, which is
why it *looks* stopped) while the command keeps running until its own deadline —
30 s by default (`sh.rs:98`) or whatever `timeout` the model passed.

`spawn_watchdog` is the single choke point every shell tool (and the shell-probe
path, `shell_resolver.rs:253`) funnels through, next to `setup_child`
(`shell_util.rs:156`), which already puts the child in its own process group.
That is where the new stop condition belongs.

## 2. The semantics decision: which processes die

The child is a **process-group leader** (`setup_child` calls `process_group(0)`),
and a non-interactive `sh -c` does **no job control**, so a backgrounded `cmd &`
stays in the shell's group. Nothing in the spawn path knows which group member is
"the foreground job" — only a controlling terminal knows that.

| Design | Dies | Survives | Cost |
|---|---|---|---|
| **A1 — group SIGKILL** (recommended) | every process in the child's group: the command, its pipelines, and anything it is waiting on | only what left the group (`setsid`, `nohup` with its own session, a daemonizing double-fork) | small: reuses `kill_child_tree` / `ChildJob::terminate` exactly as the timeout path does |
| **A2 — direct child only** | the direct child (often the command itself, since `sh -c` execs a single simple command) | `a \| b` pipelines' other members; grandchildren | small but unreliable — the "anything it was waiting on" part is left to `SIGPIPE` |
| **B — PTY + foreground-group signal** | only the terminal's *foreground* process group, so `cmd &` survives | backgrounded jobs | large: `openpty`/`grantpt`/`unlockpt` (`rustix::pty`, feature `pty`), a custom `TIOCSCTTY`/`TIOCGPGRP` ioctl (rustix has no `tcgetpgrp` wrapper), `setsid()` in a `pre_exec`, job control enabled in the shell, PTY master drains replacing the pipe drains, CRLF/echo decoding, and Windows falling back to A1 anyway (ConPTY) |

**Recommendation: A1.** It delivers what the request needs — the command and
everything it is waiting on stop when Esc is pressed — with a small, testable
change that reuses the process-group machinery already proven by the timeout
path. The cost is that a deliberately backgrounded job dies too; the escape
hatch for work that must outlive the turn is `setsid`/`nohup`, which A1 leaves
alone.

Design B is the only one that reproduces "backgrounded jobs survive" exactly,
and it should be treated as its own project, not as part of this change.

## 3. Design A1

### 3.1 The signal

`ToolContext` (`tools/context.rs:15`) gains one field next to the existing flag:

```rust
/// Wakeup that accompanies `cancelled`: receiving `()` means the request was
/// cancelled and any blocking tool work should stop *now*. The receipt is
/// buffered, so a cancel that lands before the tool starts blocking is still
/// observed. `None` for direct test calls with no request behind them.
pub cancel: Option<CancelSignal>,
```

with `CancelSignal` a newtype over `crossbeam_channel::Receiver<()>` in a new
`tools/cancel.rs`, holding `CancelSignal::never()` (`crossbeam_channel::never()`)
for the test/`ToolContext::new` path and a `CancelHandle` (sender side) for the
canceller.

The flag stays: `generate_image`, `edit_image`, the iOS bridge, and the MCP
wrapper read `ctx.cancelled` today and need no change. The channel is the
*wakeup* for a thread blocked in the OS; the flag remains the *cooperative hint*
for tools that poll at boundaries. AGENTS.md's exception 1 covers the flag; the
channel is ordinary message passing and needs no new exception.

**The signal must be per call, not per batch.** The concurrent collector builds
one `ToolContext` per batch (`tool_use_turn.rs:654`) and clones it per call
(`:728`). A cloned crossbeam receiver *splits* a single wakeup between two
consumers, so a batch of two shell calls would only cancel one of them. Fix it
structurally:

- extract `ToolContextSeed` — the immutable per-session/per-config half
  (`session_id`, `db`, `daemon_tx`, tool groups, effort, model, working dir,
  account, discovered skills) — with `fn for_call(&self) -> (ToolContext, CancelHandle)`;
- build the context **per call** in both dispatch paths
  (`tool_use_turn.rs:654` and `tool_execution.rs:1258`, which today duplicate
  those eleven field initialisers);
- drop `Clone` from `ToolContext` so a batch-wide context cannot be shared by
  accident — a compile error rather than a silent lost wakeup.

That refactor is worth doing on its own account: it deletes the duplicated
initialiser and makes the per-call lifetime explicit.

Rejected: polling `cancelled` inside the spawn helper (the repo bans
sleep/flag-poll waits); a global child-pid registry that the command loop could
reach into (a new shared-state exception for something the channel already
expresses, and it crosses thread ownership for no gain).

### 3.2 The wait

`spawn_watchdog` today blocks in `done_rx.recv_timeout(timeout_ms)`.
It becomes a three-arm wait — `done` first (a child that has already been reaped
has a real result and must not be reported as killed; the daemon's cancel arm
drains a queued result for the same reason), then the cancel, then the exact
timer:

```rust
// `done_rx` and `killed_tx` move to crossbeam so all three arms live in one
// select. Both are one-shot channels, so either family is legal; only crossbeam
// can wait on them together with `after`.
let mut cancel = cancel.map(|c| c.into_receiver()); // Option<Receiver<()>>
let stop = loop {
    if let Some(rx) = &cancel {
        match crossbeam_channel::select_biased! {
            recv(done_rx) -> _ => break Stop::Finished,
            recv(rx) -> msg => match msg {
                // Only an actual send is a cancel. A disconnect means the
                // requester is gone (the request finished); it is NOT a stop
                // signal — the same trap `StreamByteCap::forward` documents at
                // shell_util.rs:1248.
                Ok(()) => break Stop::Cancelled,
                Err(_) => { cancel = None; continue; }
            },
            recv(crossbeam_channel::after(remaining)) -> _ => break Stop::TimedOut,
        }
    } else {
        match crossbeam_channel::select_biased! {
            recv(done_rx) -> _ => break Stop::Finished,
            recv(crossbeam_channel::after(remaining)) -> _ => break Stop::TimedOut,
        }
    }
};
// Both a timeout and a cancel kill the tree; only a finished child does not.
if stop != Stop::Finished && kill_tree() { /* log, signal killed_tx, abort_tx */ }
```

`abort_tx` (the merger unwedge) fires for both stop reasons, so a stalled
subscriber cannot hold the tool past a cancel either.

The `kill_tree` closure is unchanged: on Unix it is `kill_child_tree(pid, pidfd)`
(pidfd-pinned SIGKILL of the leader, then `killpg`), on Windows
`ProcessIsAlive` + `ChildJob::terminate()`. A cancel therefore reuses the
identity protection that makes the timeout kill safe: the PID cannot have been
recycled onto an unrelated process, and `killpg` is only reached when the child
is confirmed to be its own group's leader (`shell_util.rs:291`).

### 3.3 The outcome

`killed_tx: Sender<()>` becomes `Sender<Stop>`, and both spawn helpers return
`Option<Stop>` instead of `bool`:

```rust
pub enum Stop { TimedOut, Cancelled }
```

`format_shell_output` (`:1731`) takes `stop: Option<Stop>` and keeps the
`TimedOut` text byte-identical (the existing tests assert it), adding a
cancelled variant (`[command cancelled]`, `Exit code: -1`). Five tools × two
paths thread the value through; `shell_resolver`'s probe path passes `None` and
ignores it.

In practice the cancelled text is rarely rendered: the turn already records
`tool '…' cancelled` from the wait loop. It matters when the tool wins the race
or when a shell tool is driven directly (tests, VM guests).

### 3.4 Who sends the cancel

Both wait loops already learn about the stop and already hold the handle, so
nothing new crosses a thread boundary:

- **serial** — `execute_tool_with_timeout`, `tool_execution.rs:1319`: the
  `recv(cancel_rx)` arm and the `after(remaining)` arm store the flag today;
  each gains `let _ = cancel_handle.send(())`.
- **concurrent** — `spawn_single_tool`, `tool_execution.rs:748` and `:807`:
  `WaitOutcome::Kill` and `WaitOutcome::Deadline` do the same.

Sending on the deadline arm as well as the cancel arm is recommended: a tool
that overran its *outer* deadline should stop too. For shell tools the inner
watchdog fires first (`determine_tool_timeout` = requested + 5 s grace), so their
observable behaviour is unchanged.

### 3.5 Windows

Nothing extra: the same closure calls `ChildJob::terminate()`, which kills the
whole job (descendants included) and closes the pipe write-ends, so the
blocking-read drains unblock exactly as they do on the wedged-drain path
(`collect_capped_drain`, `collect_line_drains`). The `ProcessIsAlive` gate exists
so a *timeout* landing as the child exits is not misreported; a cancel may
terminate an already-empty job harmlessly.

### 3.6 Change inventory

| File | Change |
|---|---|
| `tools/cancel.rs` (new) | `CancelSignal`, `CancelHandle`, `never()` |
| `tools/context.rs` | new `cancel` field; `ToolContextSeed` + `for_call()`; drop `Clone` |
| `tools/shell_util.rs` | `Stop` enum; cancel arm in `spawn_watchdog`; `done_rx`/`killed_tx` → crossbeam; `Option<Stop>` return on both spawn helpers; `format_shell_output` signature |
| `tools/{sh,exec,fish,nu,powershell}.rs` | pass `ctx.cancel` into `run_shell_streaming`/`spawn_with_watchdog`; drop `_ctx` |
| `tools/shell_resolver.rs` | probe call passes `None` |
| `requests/tool_execution.rs` | per-call ctx in the serial path; cancel sends in both arms; `SpawnToolArgs.ctx` becomes the per-call context |
| `requests/tool_use_turn.rs` | build the per-call context from the seed; send the cancel in the collector's kill broadcast path |
| `tools/ios/*`, `tools/admin/get_session.rs`, `requests/tests*` | struct-literal updates |
| `ARCHITECTURE.md` §"Tool execution" cancellation paragraph (~640-657) | state that a cancelled request now terminates a shell tool's process group |
| `README.md` Esc row | "stops the running request **and terminates the command it is running**" |

## 4. Optional follow-up: interrupt, then kill

A single SIGKILL is deterministic and matches the timeout path. A friendlier
two-phase variant — SIGINT to the group, a short grace, then SIGKILL — lets
`cargo`/`make`/build scripts run their own cleanup, and is what an interactive
terminal does on Ctrl+C. It costs a two-method kill handle
(`interrupt()`/`kill()`), a grace timer inside the watchdog thread, and a
platform split (Windows would keep `terminate()`), and it makes the stop latency
non-deterministic (the tests would have to bound it). Land A1 first; treat this
as a separate change if the hard kill proves disruptive.

## 5. Alternatives considered and rejected

- **Kill from the tool when it notices `cancelled`.** A tool blocked in
  `child.wait()` cannot notice anything without a wakeup; the channel *is* that
  wakeup, so this collapses into A1.
- **Kill from the daemon command loop.** It has no handle on the child; reaching
  one needs a registry of live children (a new sanctioned shared-state
  exception), and it would have to destroy a `Child` owned by another thread.
- **Direct-child-only kill (A2).** Leaves `a | b`'s other member running, which
  is precisely the "anything it was waiting on" case.
- **Rely on the pipe closing.** A foreground child only dies of `SIGPIPE` when it
  next writes; a silent one (`sleep`, a waiting `wait4`) never does.

## 6. Tests

Deterministic unit tests (no sleeps, no timers):

- the wait decision is a pure function of channel state: `done` beats a
  simultaneous cancel; a cancel after `done` is a no-op; a **disconnected**
  cancel channel does not stop the wait; the timer arm fires via
  `after(Duration::ZERO)`.
- `format_shell_output`: `TimedOut` output unchanged byte-for-byte;
  `Cancelled` renders the new text; `None` unchanged.
- `spawn_single_tool` with a test tool that blocks on the cancel signal: the
  collector's kill makes the tool return and the handle reports cancelled —
  channel-driven, no wall clock.
- `ToolContextSeed::for_call` gives each call its own signal (a second call's
  receiver does not see the first call's cancel).

Integration tests (`choreo-daemon/tests/it/shell_cancel.rs`, `#[ignore]`, run by
`cargo test-integration`):

- `sh -c "echo ready; sleep 60"`: wait for `ready` on the stream, send the
  cancel, assert the call returns with `Stop::Cancelled` within a
  `recv_deadline`, and that the child's pid is gone.
- **the trade-off, pinned**: `sh -c "sleep 60 & echo $!; sleep 60"` — after the
  cancel the backgrounded pid is gone too. This test *is* the decision in §2; if
  design B is ever implemented, this is the test that flips.
- a `setsid`-detached grandchild survives, documenting the escape hatch.
- optional end-to-end: the daemon harness with a mock provider that returns one
  `sh` call, `Cancel` on the wire, assert `SessionEvent::Cancelled` and the pid
  gone.

Windows coverage stays in the `#[cfg(windows)]` suite: job termination on cancel
kills the descendant tree.

## 7. Risks

- **PGID reuse.** Bounded by the existing protection: `setup_child` guarantees
  leadership, the pidfd pins identity on Linux, and the non-Linux path checks
  `getpgid(pid) == pid` before `killpg`.
- **Lost or stolen wakeup.** The channel buffers, so an early cancel is still
  observed; one signal per call (non-`Clone` context) means one consumer.
- **Disconnect misread as cancel.** Explicitly handled — only `Ok(())` stops.
- **Late kill.** If the child exits in the same instant, `kill_tree()` reports
  `false` and the real result stands.
- **Signature churn.** `spawn_with_streaming` and `run_shell_streaming` are `pub`
  but used only inside `choreo-daemon` (verified across the workspace).
- **Surprise.** A command the user expected to keep running dies; `setsid`/
  `nohup` remain the way to detach, and the tool description should say so.

## 8. Open questions

1. **Backgrounded jobs** — accept that `cmd &` dies with the group (A1), or is
   "background survives" a hard requirement that justifies design B?
2. **Grace period** — hard SIGKILL only, or the interrupt-then-kill escalation
   (§4)?
3. **Outer deadline** — should an overrun tool also be killed, or only a user
   cancel?
4. **Scope** — this plan covers the shell group (`sh`, `exec`, `fish`, `nu`,
   `powershell`). `run_riscv` and MCP calls already cancel through their own
   paths.

## 9. Work breakdown

Ordered so each step is independently reviewable and the gate stays green:

1. `tools/cancel.rs` + `ToolContextSeed`/`for_call` refactor — no behaviour change.
2. `Stop` enum, the watchdog's cancel arm, `format_shell_output` — wires the
   capability but nothing sends on it yet.
3. Send the cancel from both wait loops.
4. Thread the signal through the five shell tools (drops `_ctx` everywhere).
5. Integration tests + Windows cfg tests.
6. Docs (`ARCHITECTURE.md`, `README.md`, in-source) and `just pre-commit`.
