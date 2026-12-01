# Plan: terminate a tool's subprocess tree when its request is cancelled

**Status:** implemented on `master` (2026-12-01) — see *Implementation status*
below for the commits, and *Still open* for the three gaps that remain.
**Date:** 2026-11-27
**Supersedes:** `shell-tool-cancel.md` (renamed; the scope grew from the shell
group to every tool subprocess).
**Touches:** `choreo-daemon` (`tools/child.rs` new, `tools/{shell_util,sh,exec,fish,nu,powershell,git,vm,retrieve_webpage,shell_resolver,context}.rs`,
`requests/{tool_execution,tool_use_turn}.rs`, `tests/it/`), plus `ARCHITECTURE.md`
and `README.md`. **No wire change** — the TUI already sends
`ClientMessageType::Cancel` on Esc (`choreo-tui/src/connection/chat.rs:116`), so
`choreo-proto` and `PROTOCOL_VERSION` are untouched.

> **TL;DR.** Eight tool spawn sites start subprocesses; only the shell group has
> a timeout kill, and **none** reacts to a cancel. A cancelled tool's turn ends
> while its process keeps running. The fix is one spawn primitive
> (`tools/child.rs`) that always isolates the child in its own process group
> (Job Object on Windows), waits on `done | cancel | deadline` in one
> `select_biased!`, and kills the tree with a policy split by **trigger**: a
> cancel gets SIGTERM and a short grace before SIGKILL, a deadline that expired
> gets SIGKILL at once. Budgets are declared once and consumed by both the
> dispatcher's wait and the tool's watchdog, so "the turn gave up" and "the
> process died" cannot drift apart, and `PR_SET_PDEATHSIG` gives Unix the orphan
> protection Windows already has.

## Implementation status

Shipped on `master`, in this order:

- `c3a3fd1e` — give each tool call its own cancel signal and budget
- `4f85d33a` — run every tool child through one spawn primitive
- `cee80b64` — stop a cancelled tool's command, not just its wait
- `cb7e9e31` — bound and cancel the `git push` subprocess
- `60e675de` — bound and cancel the RISC-V tool's compiler children
- `0c39430b` — prove a cancelled tool kills its process tree
- `dceba709` — keep a cancelled tool call cancelled
- `63456f9d` — state what a cancelled tool actually stops

A review then produced these follow-ups, also on `master`:

- `26e4d1ae` — split the spawn primitive by concern into
  `tools/child/{mod,drain,platform}.rs`
- `3811a446` — keep the leader **unreaped through the grace**
  (`waitid(WNOWAIT)`), so its pid — which is the process-group id the final
  sweep addresses — stays allocated until the `SIGKILL` runs, and a descendant
  that ignored the `SIGTERM` is still reached; Windows' `ProcessIsAlive` owns a
  duplicated process handle instead of borrowing the `Child`'s
- `6f77c45b` — one cancellation answer (`ToolContext::is_cancelled()`, the latch
  or the flag), one call-scoped `deadline` with each child armed with what is
  left of it, `CancelSignal::latched_only()` for a nested call, and a
  `rustc --version` probe that now honours a cancel
- `fdf6e87b` — `RunControl` replaces the three per-tool resolver types, the
  stop-message vocabulary is unified, and `git_push` redacts URL credentials out
  of its output and its invocation description
- `40cc27fa` — each tool declares its own budget (`Tool::budget`) instead of a
  name-matched table, so a session MCP tool that shadows a daemon tool name
  inherits neither that tool's budget nor its `timeout` argument
- `98ee20cb` — one `define_tool!` body for every tool form
- `c80c9402` — delete the unused `ctx` form of `define_tool!`

**Everything from §1 down predates those follow-ups and keeps its original
wording** — the *Still open* list below is current — including the code sketches
that name shapes the follow-ups replaced (`Stop::Finished`,
`KillPolicy::for_reason`, `tool_budget`, `determine_tool_timeout`, the single
`tools/child.rs` file). The shipped mechanism is documented in-source:
`choreo-daemon`'s `tools::child` (the spawn, wait, kill and pre-spawn cancel
gate), `tools::cancel` (the per-call signal and its latch), `tools::run`
(`RunControl`: per-call budget, deadline, stop vocabulary) and `ToolContext`
(deadline, `remaining`, `is_cancelled`).

### Still open

- **A guest's tool call inside the RISC-V VM cannot be woken by a parent
  cancel.** It runs inline in the dispatching call under
  `ToolContext::for_nested_call`, which shares that call's cooperative
  `cancelled` flag, budget and deadline and carries a latched-only copy of its
  cancel signal (`CancelSignal::latched_only`). A nested child therefore
  **consults** the call's cancel and **refuses to start** once the parent is
  cancelled — but a nested child that is already running is still bounded only
  by its budget, because a latch answers questions and cannot wake a wait.
  (Owned by `ToolContext::for_nested_call` and `CancelSignal::latched_only`; the
  pre-spawn gate is `tools::child`'s `run_child`.)
- **`run_riscv`'s invocation description spawns `rustfmt` before dispatch.**
  `describe_invocation` formats the guest source through
  `RunControl::direct(VM_COMPILE_BUDGET)`, which arms that one child with
  `VM_COMPILE_BUDGET` as its budget but carries no cancel signal and no call
  deadline, so a cancel during the formatting step is observed only once the
  call reaches dispatch. (Owned by `RunControl::direct` in `tools::run` and
  `tools::vm`'s `describe_invocation`.)
- **A `run_series` step already running when the cancel lands keeps running.**
  The series reads the call's latch before each step and returns the shared
  cancel message instead of starting the next one, so a cancel costs at most the
  step in flight — but that step is not interrupted, and stays bounded only by
  its budget. (Owned by the per-step latch gate in `tools::series` and the
  pre-spawn gate in `tools::child`'s `run_child`.)

---

## 1. Decisions

| Question | Decision |
|---|---|
| Kill scope | **Process group**, for every per-call subprocess — tree kill is the default, direct-child kill is not offered |
| Kill signal | **Tailored by trigger, not by tool**: a cancel signals the group with `SIGTERM`, waits a short grace, then `SIGKILL`; an expired deadline signals `SIGKILL` at once, because the command already ignored its budget. Only the grace length varies per tool (1 s shells and compiler, 2 s `git`). |
| `git` budget | A **large fixed budget** — 600 s — declared once and applied to both the outer wait and the inner watchdog |
| Scope of the change | **Everything** in one run: primitive + all eight spawn sites |
| `retrieve_webpage` | **Excluded** from the primitive — the browser crate kills its own child on `Browser` drop; the tool only needs a cancel check at its boundaries so the drop happens early |
| MCP stdio servers | **Excluded** — they are long-lived per-connection children shared by every call; a call cancel is a protocol message (`notifications/cancelled`, already implemented), not a kill |
| Orphan safety (Unix) | `PR_SET_PDEATHSIG(SIGTERM)` armed in `setup_child`, so a daemon that dies takes its shell children with it — the Unix counterpart of the Windows Job Object's `KILL_ON_JOB_CLOSE` |
| Background / async tools | **Out of scope here, planned separately.** A later change adds an explicit `background: true` flag with a handle and a kill tool — the shape §12 finds across the surveyed agents. Until then `setsid`/`nohup` remain the escape hatch |
| Foreground-timeout handoff | **Deferred deliberately.** Handing an overran foreground command to a background manager instead of killing it (what two of the surveyed agents do) conflicts with "the deadline kills the tree" and needs its own design |

## 2. What exists today

| Tool | Spawn | Bounded by | Cancel kills it? | Own group? |
|---|---|---|---|---|
| `sh`, `exec`, `fish`, `nu`, `powershell` (streaming + buffered) | `spawn_with_streaming` / `spawn_with_watchdog` | inner watchdog (tool `timeout`, default 30 s) | no | yes (`setup_child`) |
| `shell_resolver` probe (`shell_resolver.rs:253`) | `spawn_with_watchdog` | 5 s probe timeout | n/a (startup) | yes |
| `git` (`git/mod.rs:119` `run_git_command`) | `Command::new("git").output()` | **nothing** | no | no |
| `vm` → `rustc` compile (`vm.rs:1050`) | `.spawn()` + 50 ms `try_wait` poll loop | inner 60 s, then `child.kill()` (direct child) | no | no |
| `vm` → `rustc --version` (`vm.rs:1026`) | `.output()` | nothing | no | no |
| `vm` → `rustfmt` (`vm.rs:690`) | `.spawn()` + `wait_with_output()` | nothing | no | no |
| `retrieve_webpage` | `Browser::new` (per call) | navigation + idle-browser timeouts | no (drop kills) | crate-owned |
| MCP stdio servers | `choreo-mcp` | connection lifecycle | protocol cancel | n/a |

Three consequences worth stating plainly:

- **`git` has no timeout at all.** `run_git_command` blocks the tool thread
  forever; a hung fetch, a credential prompt, or an index lock outlives the turn.
- **`vm`'s compiler wait is a 50 ms sleep-poll loop**, which the repo's wait
  rules ban, and `child.kill()` reaches rustc only — the linker it spawned
  survives.
- **`retrieve_webpage`** launches a per-call Chromium tree; the crate's `Drop`
  handles it, but a cancel is never observed, so the drop happens only when the
  capture finishes.

For the record, the daemon has had **exactly one** process-kill site in its
entire history — the shell timeout watchdog — and it has never been reachable
from the cancel path. `daemon.rs` was created (not split) by `1919cb7f`; the
pre-split `server.rs` and the async-era tree contain no process kill at all. The
kill itself evolved: `libc::kill(pid, SIGKILL)` on the direct child
(`8687e442`, 2026-07-05) → `killpg` on the group (`a3f1ecae`, 2026-08-07) →
pidfd-pinned SIGKILL (`ca96c5fa`, `117e79b3`, `5611c466`) → Job Object on Windows
(`8caad5e6`, `1c3a2dce`). Only the *scope* changed; the *trigger* stayed the
deadline.

## 3. The primitive: `tools/child.rs`

One function is the only way a tool spawns a subprocess.

```rust
/// Why the child stopped. `None` on a normal exit.
pub enum Stop { Finished, TimedOut, Cancelled }

/// One kill style. The tree is always signalled as a process group; only the
/// signal differs.
pub enum Kill {
    Hard,                          // SIGKILL the group
    Graceful { grace: Duration },  // SIGTERM the group, SIGKILL after `grace`
}

/// Both triggers, because they mean different things. A cancel is a request to
/// stop now, so the tree gets SIGTERM and a short grace to flush and clean up;
/// a deadline that has already expired means the command ignored its budget, so
/// there is nothing left to be polite about.
pub struct KillPolicy {
    pub on_cancel: Kill,
    pub on_deadline: Kill,
}

impl KillPolicy {
    /// The policy every real tool uses: graceful on cancel, hard on deadline.
    pub const fn cancellable(grace: Duration) -> Self;
    /// Probes and other throwaway processes.
    pub const fn hard() -> Self;
    /// The style this stop reason calls for.
    pub const fn for_reason(&self, stop: Stop) -> Kill;
}

pub enum OutputMode {
    Buffered,                                // capture, return `Output`
    Streamed(crossbeam_channel::Sender<Vec<u8>>), // interleaved stdout+stderr lines
}

pub struct SpawnSpec<'a> {
    pub cmd: &'a mut Command,
    /// Arms the inner watchdog; comes from `ToolContext::budget`, which the
    /// dispatcher computed from the same table — one number, two consumers.
    pub budget: Duration,
    pub cancel: Option<&'a CancelSignal>,
    /// How to stop it, per trigger — see [`KillPolicy`].
    pub kill: KillPolicy,
    pub output: OutputMode,
    /// Streamed only: reserves `format_shell_output`'s framing bytes inside the
    /// stream budget so the recorded body equals the streamed bytes.
    pub framing: RecordFraming,
}

pub fn run_child(spec: SpawnSpec<'_>) -> Result<(Output, Option<Stop>), ToolExecError>;
```

Everything the shell path already does correctly moves in unchanged:
`setup_child` (env sanitization + `process_group(0)` / Job Object), pidfd
pinning, bounded drains with a completion channel, the streaming merger with its
byte cap and abort, the drain-completion grace, and the log lines.

The wait becomes one three-arm select, biased `done` first so an already-reaped
child's real result always wins:

```rust
let stop = loop {
    match crossbeam_channel::select_biased! {
        recv(done_rx)   -> _   => break Stop::Finished,
        recv(cancel_rx) -> msg => match msg {
            // Only a send is a cancel. A disconnect means the requester is
            // gone, and is NOT a stop signal — the trap `StreamByteCap::forward`
            // documents at shell_util.rs:1248.
            Ok(()) => break Stop::Cancelled,
            Err(_) => { cancel_rx = crossbeam_channel::never(); continue; }
        },
        recv(crossbeam_channel::after(remaining)) -> _ => break Stop::TimedOut,
    }
};
if !matches!(stop, Stop::Finished) {
    // `policy.on_cancel` is graceful: SIGTERM the group, then SIGKILL after the
    // grace, gated on the leader still being alive (see §7).
    // `policy.on_deadline` is hard: one SIGKILL, as the timeout path does today.
    kill_tree(spec.kill.for_reason(stop));
    let _ = abort_tx.send(());   // unwedge a stalled streaming merger
}
```

**The safety precondition.** Group kill is only correct for a child that *is* its
own group's leader, and that is a property of the spawn, not of the kill. The
primitive therefore always calls `setup_child`; a tool never passes a
pre-configured `Command` around it. `kill_child_tree`'s existing leader check
(`shell_util.rs:291`) and pidfd pin stay exactly as they are. §12 records two
surveyed agents that had to learn this the hard way: one refuses `kill(-pid)`
unless it launched the process itself, and another carries a comment about a
`killpg` that reached its own parent.

`setup_child` also gains `PR_SET_PDEATHSIG(SIGTERM)` (Linux), with the
fork/exec re-check (`getppid()` after arming, `raise(SIGTERM)` if it already
changed) — the Unix answer to "the daemon died and left a build running", which
the Windows Job Object already provides via `KILL_ON_JOB_CLOSE`. Note the Linux
semantics: the signal fires when the **thread that created the child** exits, so
the spawn must happen on a thread that outlives the child — true here, since the
tool execution thread blocks inside `run_child` until the child is reaped.
Non-Linux Unix has no equivalent and is left with the group kill alone.

## 4. One budget, declared once

Today the budget is declared twice: `determine_tool_timeout` re-parses the raw
argument JSON (`requests/tool_execution.rs:365`) for the *outer* wait, while the
tool re-parses `args.timeout` for its *inner* watchdog. They drift — the outer is
currently the inner plus a 5 s teardown grace, and no other tool has an inner
one at all.

Collapse that into a single table:

```rust
// requests/tool_execution.rs
pub(crate) fn tool_budget(name: &str, args_json: &str) -> Option<Duration>;
//  spawn_subsession              -> None (its own agent loop)
//  sh/exec/fish/nu/powershell    -> args.timeout, default 30 s
//  generate_image/edit_image     -> IMAGE_TIMEOUT (unchanged)
//  git                           -> GIT_TIMEOUT = 600 s
//  run_riscv                     -> 60 s (compile); rustfmt 30 s; rustc probe 30 s
//  everything else               -> 60 s
```

`determine_tool_timeout` becomes `tool_budget(..).map(|b| b + TEARDOWN_GRACE)`,
and the resolved budget rides into the tool on `ToolContext::budget` so the
watchdog arms from it. A tool that overruns is killed at its budget with
`Stop::TimedOut` instead of the turn quietly giving up while the process runs on
— which is what happens to `git`, `rustc`, and `rustfmt` today.

The model-facing `sh`/`exec`/`fish`/`nu`/`powershell` `timeout` parameter keeps
its meaning (it *is* the budget); only its plumbing changes.

## 5. The cancel signal

`ToolContext` gains two fields and loses `Clone`:

```rust
/// The budget this call was dispatched with (`None` for direct/test calls).
pub budget: Option<Duration>,
/// Wakeup accompanying `cancelled`: receiving `()` means stop now. Buffered,
/// so a cancel that lands before the tool blocks is still observed.
pub cancel: Option<CancelSignal>,
```

The pair is a pair of plain crossbeam channels in `tools/cancel.rs`:
`CancelSignal` is a newtype over `crossbeam_channel::Receiver<()>`,
`CancelHandle` over the sender, and `CancelSignal::never()`
(`crossbeam_channel::never()`) covers direct and test calls. Nothing here is a
new shared-state exception — AGENTS.md's exception 1 still covers the flag,
while the wakeup is ordinary message passing.

**The signal must be per call, not per batch.** The concurrent collector builds
one `ToolContext` per batch (`tool_use_turn.rs:654`) and clones it per call
(`:728`); a cloned crossbeam receiver *splits* a single wakeup, so a two-tool
batch would cancel only one. Fix structurally: extract `ToolContextSeed` (the
immutable per-session half) with `for_call(budget) -> (ToolContext, CancelHandle)`,
build it per call in both dispatch paths (which today duplicate the same eleven
field initialisers), and drop `Clone` so sharing is a compile error.

Senders are the two wait loops that already learn about the stop:
`execute_tool_with_timeout` (`tool_execution.rs:1320`, `:1348`) and
`spawn_single_tool`'s `WaitOutcome::Kill` / `Deadline` arms (`:807`, `:785`).
Both also send on the deadline arm: an overrun tool should stop.

## 6. Migration

`Policy` reads `cancel → deadline`: what a cancel signals, then what an expired
deadline signals. Every real tool is `G → H`; only the grace varies.

| Site | Budget | Policy | Notes |
|---|---|---|---|
| `run_shell_streaming` (`shell_util.rs:1700`) | model `timeout`, default 30 s | `G 1 s → H` | streamed; framing math and the recorded-body-equals-stream invariant unchanged |
| `execute_{sh,exec,fish,nu,powershell}_with` (buffered) | same | `G 1 s → H` | `OutputMode::Buffered` |
| `shell_resolver` probe (`:253`) | 5 s | `H → H` | no cancel signal; a `--version` probe has nothing to flush |
| `run_git_command` (`git/mod.rs:119`) | 600 s | `G 2 s → H` | must keep stdin closed, as `.output()` does today, so a credential prompt fails fast instead of hanging |
| `vm::compile` → `rustc` (`vm.rs:1050`) | 60 s | `G 1 s → H` | deletes the 50 ms `try_wait` poll loop |
| `vm::compile` → `rustc --version` (`vm.rs:1026`) | 30 s | `H → H` | trivial probe |
| `vm::format_rust_source` → `rustfmt` (`vm.rs:690`) | 30 s | `G 1 s → H` | keeps the "fall back to the original source" behaviour on any failure |
| `retrieve_webpage` | crate timeouts | crate drop | **not** migrated: check `cancel`/`budget` at the boundaries (after launch, between navigation and capture) and return early so `Browser`'s drop kills its tree |

`run_shell_streaming` shrinks to: build `SpawnSpec`, call `run_child`, format
with `format_shell_output`. Its signature drops `timeout_ms` (the budget comes
from the context) and gains the `cancel` reference.

## 7. Risks and edge cases

- **PGID reuse.** Unchanged protection: the child is a leader by construction,
  the pidfd pins identity on Linux, and the non-Linux path checks
  `getpgid(pid) == pid`. This is also why `kill_child_tree` is reused rather
  than a second kill path being written.
- **Graceful escalation weakens that protection**, because the SIGKILL happens
  after a delay, by which time the leader may have exited and its pgid begun to
  age. Mitigation: the escalation step re-checks leadership and signals the
  group only while the leader is verifiably alive. A survivor that ignores
  SIGTERM after its leader exited is therefore orphaned rather than at risk of
  hitting an unrelated group — the safe side of the trade, and rare, since
  SIGTERM already reached the whole group.
- **A cancel is not free of latency.** The stop returns as soon as the child is
  reaped, which a `SIGTERM`-ignoring command only does after the grace. One
  second is chosen so Esc still feels immediate; the surveyed implementations
  range from 50 ms to 5 s, and anything longer belongs to a background-tool
  design, not here.
- **`PR_SET_PDEATHSIG` covers Linux only.** It fires on the exit of the thread
  that spawned the child, so it must be armed from `run_child`'s own thread — it
  is — and it is a no-op on macOS/BSD, where a daemon killed with `SIGKILL`
  still orphans its tree. The Windows Job Object has no such gap.
- **Disconnect is not a cancel.** Only `Ok(())` stops; a dropped sender is a
  finished request.
- **Late kill.** A child that exits in the same instant makes `kill_tree()`
  report false; the real result stands and `Stop` stays `None`.
- **`git`'s 600 s budget** means a wedged `git` pins a tool thread for ten
  minutes if nobody cancels. That is the chosen trade; cancel is now the fast
  path, and the outer wait no longer abandons it silently.
- **Windows.** `ChildJob::terminate()` is the hard kill; `Graceful` degrades to
  it after the grace (`GenerateConsoleCtrlEvent` is not worth the complexity
  here). The blocking drains unblock on job termination exactly as on the
  wedged-drain path.
- **Signature churn.** `spawn_with_streaming`, `run_shell_streaming`,
  `spawn_with_watchdog` are `pub` inside `choreo-daemon` only (verified across
  the workspace).

## 8. Tests

Deterministic unit tests (no sleeps, no timers):

- the stop decision as a pure function of channel state: `done` beats a
  simultaneous cancel; a cancel after `done` is a no-op; a **disconnected**
  cancel channel does not stop the wait; the timer fires via
  `after(Duration::ZERO)`.
- `KillPolicy` ordering against a recording kill sink: a cancel lands SIGTERM
  then SIGKILL only after the grace; a deadline lands SIGKILL with no SIGTERM;
  and neither fires when the child finished first.
- `setup_child` arms `PR_SET_PDEATHSIG` (Linux): a child spawned from a thread
  that is then dropped receives SIGTERM while the test process lives on.
- `tool_budget` table: every tool, the default, the raise from `args.timeout`,
  malformed/zero fallbacks.
- `format_shell_output`: `TimedOut` byte-identical to today; `Cancelled` renders
  the new text; `None` unchanged.
- `ToolContextSeed::for_call` gives each call its own signal and budget.

Integration (`choreo-daemon/tests/it/tool_subprocess_cancel.rs`, `#[ignore]`):

- `sh -c "echo ready; sleep 60"`: wait for `ready`, cancel, assert
  `Stop::Cancelled` within a `recv_deadline` and the pid gone.
- **the group semantics, pinned**: `sh -c "sleep 60 & echo $!; sleep 60"` — after
  the cancel the backgrounded pid is gone too.
- a `setsid`-detached grandchild survives (documents the escape hatch).
- `Kill::Graceful`: a shell script that traps SIGTERM and writes a marker proves
  the escalation ran the handler before the SIGKILL.
- budget expiry with no cancel: `run_child` returns `Stop::TimedOut` and the tree
  is gone (this is the `git`/`rustc` fix, exercised through the primitive).
- `run_riscv` cancelled mid-compile: no `rustc` survives.
- Windows (`#[cfg(windows)]` suite): job termination on cancel kills the
  descendant tree.

## 9. Docs

- In-source: `tools/child.rs` module docs (the stop tri-state, the kill policy,
  the leadership precondition), `ToolContext` field docs, both wait loops.
- `ARCHITECTURE.md` §"Tool execution": the cancellation paragraph must say a
  cancelled request terminates a tool's process group, and name the two
  exceptions (MCP servers, the browser).
- `README.md`: the Esc row becomes "stops the running request **and terminates
  the command it is running**".

## 10. Work breakdown

Ordered so each step is reviewable and the gate stays green:

1. `tools/cancel.rs` + `ToolContextSeed`/`for_call`, `ToolContext::{cancel,budget}`,
   drop `Clone` — no behaviour change.
2. `tool_budget` table; `determine_tool_timeout` = budget + grace; thread the
   budget through the dispatcher — no behaviour change yet.
3. `tools/child.rs` with `Stop`, `KillPolicy`, `run_child`, and the
   `PR_SET_PDEATHSIG` arm in `setup_child`; port the shell group onto it
   (behaviour on a deadline unchanged: hard kill, same budget).
4. Send the cancel from both wait loops; add the cancel checks to
   `retrieve_webpage`'s boundaries.
5. Port `git` (600 s, graceful) and delete `.output()`.
6. Port the `vm` sites (compile, probe, rustfmt) and delete the poll loop.
7. Integration tests + Windows cfg tests.
8. Docs and `just pre-commit`.

## 11. Open questions

None — both were settled before implementation:

1. **`git` budget** — one flat 600 s for every git invocation. A per-subcommand
   split buys nothing: `stage`/`commit`/`diff` finish in milliseconds, and a
   slow `push`/`fetch` is exactly the case the large ceiling exists for.
2. **Graceful on Windows** — `Graceful` degrades to `ChildJob::terminate()`
   after the grace. `GenerateConsoleCtrlEvent` addresses a console process
   group, not a job, so it would not reach the tree the job already covers and
   would add a code path that cannot be tested on this machine.

## 12. Prior art

Thirteen of the sixteen reference implementations surveyed for this plan spawn
shells of their own. Eleven isolate the child in its own process group (or a
Job Object / `taskkill /T` tree) and signal the group; the two that signal only
the direct child leak grandchildren and say so in their own issue trackers.
Five specific findings shaped the design above.

- **Graceful on cancel, hard on deadline.** codex (`core/src/exec.rs`), zero
  (`internal/background/process_posix.go`), opencode (`core/src/shell.ts`), and
  turnstone's MCP path all escalate `SIGTERM → grace → SIGKILL`; codex reserves
  the immediate `SIGKILL` for the timeout arm. The graces measured: 50 ms
  (codex, cancel), 3 s (zero, opencode), 5 s (pi). This is why `KillPolicy`
  splits by trigger instead of by tool.
- **The leader check is a precondition.** zero refuses `kill(-pid)` unless it
  launched the child with `Setpgid` at `Pgid == 0`, with the comment that a
  non-leader's group is "possibly OUR OWN"; hermes-agent records the same hazard
  in `agent/lsp/client.py` after a sweeper `killpg` reached its TUI parent.
  Hence the primitive owns both spawn and kill.
- **Orphan protection is a separate layer.** codex arms
  `PR_SET_PDEATHSIG(SIGTERM)`; mercury-agent installs a `process.on('exit')`
  hook that `SIGTERM`s every live group "since a detached group no longer
  receives the terminal's Ctrl+C". Our Windows Job Object is already the
  equivalent; Unix gains the `PDEATHSIG` arm.
- **Nobody relies on a dropped handle.** Two implementations set
  `kill_on_drop(true)` (goose, jcode) and both still signal explicitly on
  cancel — the handle is a backstop, never the mechanism.
- **Backgrounding is an explicit escape hatch, not an accident.** turnstone
  documents that killing the group when a call returns removed the ability to
  keep a dev server alive, then added an opt-in background-shell registry with
  a handle, a delta reader, and a kill tool. That is the shape the deferred
  background-tool change (§1) should take.
