# Plan: ReactOS target

**Status:** research complete; no build attempted. The cross-compile path is
identified (Tier-3 `i686-win7-windows-gnu` + `-Z build-std`), and three runtime
ports are required before the daemon can *run* on ReactOS. The full workspace
build for the ReactOS target has **not** been attempted; C-dependency
cross-compilation is the largest unproven step.
**Date:** 2026-12-31
**Target:** ReactOS 0.4.16 (x86 32-bit; the only asset the 0.4.16 release ships)
→ `i686-win7-windows-gnu`. Experimental ReactOS x64 → `x86_64-win7-windows-gnu`
(the same plan, different triple).
**Touches (prospective):** `choreo-daemon/src/server/lifecycle.rs`,
`choreo-daemon/src/tools/child/platform.rs`, `choreo-daemon/src/cli/mod.rs`
(optional `--no-uds` / transport selection), `justfile` (new
`build-reactos` recipe), `docs/` (this file).

> **TL;DR.** ReactOS is ABI-compatible with Windows, so "build for ReactOS"
> means "build a Windows PE". **Do not build the stock `*-pc-windows-gnu`
> targets**: since Rust 1.78 every Windows target has a **Windows 10 baseline**,
> and `std` statically imports `WaitOnAddress` / `WakeByAddressAll` /
> `WakeByAddressSingle` from `api-ms-win-core-synch-l1-2-0.dll`. ReactOS does
> not export them (its `ntdll` `RtlWaitOnAddress`/`RtlWakeAddress*` are
> `UNIMPLEMENTED`), so even a hello-world Rust binary fails to load. Rust now
> ships **Tier-3 `*-win7-windows-gnu` targets** (same Windows ABI, Windows-7
> API baseline, `std` calls `WaitOnAddress` only dynamically and falls back to
> keyed events); a hello world built for `x86_64-win7-windows-gnu` and
> `i686-win7-windows-gnu` imports nothing ReactOS 0.4.16 lacks. Three runtime
> ports remain: the daemon's **AF_UNIX local socket** (ReactOS Winsock has no
> `AF_UNIX`; use the existing TCP+Noise transport and skip the UDS bind), the
> **Job-Object child isolation** (currently hard-fails spawns; ReactOS's kernel
> job objects are brand new and may not honour `KILL_ON_JOB_CLOSE`), and
> `SetFileInformationByHandle` being a ReactOS stub (soft-fails truncate/time/
> permission std calls; `fs::rename`'s primary path is `MoveFileExW`, which
> works).

---

## Table of contents

1. [Motivation & scope](#1-motivation--scope)
2. [What ReactOS 0.4.16 is](#2-what-reactos-0416-is)
3. [Toolchain evidence](#3-toolchain-evidence)
4. [Blocker matrix](#4-blocker-matrix)
5. [Build recipe](#5-build-recipe)
6. [Change inventory](#6-change-inventory)
7. [Testing strategy](#7-testing-strategy)
8. [Risks & unknowns](#8-risks--unknowns)
9. [References](#9-references)

---

## 1. Motivation & scope

ReactOS is a reimplementation of the Windows NT user/kernel ABI. A Windows PE
binary built for x86 (or x64) is the expected artifact — there is **no
`*-reactos-*` Rust target** (`rustc --print target-list` has none).

What would run on ReactOS:

- `choreographr` (the daemon) — the main target.
- `chor` (TUI) — crossterm over the Win32 console; pure Rust except `onig`
  (C, via `syntect`) for syntax highlighting.
- `choreo-im` / `choreo-acp` bridges — network clients, but they dial the
  daemon over the local socket (see blocker 1).

Out of scope:

- `choreo-gui` — rust-skia publishes MSVC-only prebuilt Skia binaries and is
  already absent from every other non-MSVC target; it is a stub crate
  (`publish = false`) and not a release target.
- `--features blockchain` / `content` / `avif` / `mimalloc`: not enabled by
  default. `blockchain` pulls `native-tls` and a large tokio stack; `mimalloc`
  and `avif` are C; skip all of them for bring-up.

The root package currently hard-enables two `choreo-daemon` features —
`choreo-daemon = { workspace = true, features = ["pdf", "mcp"] }` — so building
the root `choreographr` binary always pulls `pdf-inspector` (pure Rust) and
`choreo-mcp` (tokio + rmcp + reqwest/rustls + process-wrap). For a first
bring-up, either accept them or add a way to build the daemon without `mcp`
(the `choreo-daemon` crate itself defaults to `["pdf", "mcp"]`; only the root
package forces them on top).

## 2. What ReactOS 0.4.16 is

Checked against the ReactOS `master` tree on 2026-12-31 and the release API:

| Fact | Evidence |
|---|---|
| 0.4.16 released 2026-08-29; the release ships **only `ReactOS-0.4.16-i386.zip`** | GitHub releases API |
| Supported target lineage is Windows Server 2003 (NT 5.2); PEB reports `5.2` by default | Wikipedia; `ntdll` `RtlGetVersion` reads PEB versions |
| The API-set rework (table in `sdk/lib/apisets/`, resolved inside `ntdll`, no fake forwarder DLLs) is **in 0.4.16**, absent from 0.4.15 | `sdk/lib/apisets/apisets.c` exists at tag `0.4.16-release`, 404 at `0.4.15-release`; `dll/apisets/CMakeLists.txt` 404 at 0.4.16 |
| `ucrtbase.dll` exists and most `api-ms-win-crt-*` exports are implemented (not stubs); the API-set table maps them to `ucrtbase.dll` with the `APISET_WIN10` flag | `dll/win32/ucrtbase/ucrtbase.spec`; `sdk/lib/apisets/apisets.table.c` |
| APISet resolution is gated on `g_Apisets[i].dwOsVersions & ApisetVersion` | `sdk/lib/apisets/apisets.c` |
| `bcryptprimitives!ProcessPrng` is implemented via `RtlGenRandom` | `dll/win32/bcryptprimitives/main.c` |
| **`WaitOnAddress` / `WakeByAddress*` are not exported by kernel32**, and `RtlWaitOnAddress` / `RtlWakeAddress*` are `UNIMPLEMENTED` stubs | `dll/win32/kernel32/kernel32.spec` (no such entries), `kernel32_vista.spec` (none), `sdk/lib/rtl/waitaddress.c` |
| `WS2_32!WSAPoll` is a `-stub` export; `GetHostNameW` is not exported | `dll/win32/ws2_32/ws2_32.spec` |
| `SetFileInformationByHandle`, `CreateWaitableTimerExW`, `InitializeProcThreadAttributeList`, `UpdateProcThreadAttribute`, `DeleteProcThreadAttributeList` are `-stub` exports | `dll/win32/kernel32/kernel32.spec` |
| `SetThreadDescription` / `GetThreadDescription` are exported and implemented | `kernel32.spec`, `kernel32_vista/ThreadDescription.c` |
| Keyed events are implemented | `ntoskrnl/ex/keyedevt.c` |
| Kernel **Job Objects** only got *basic* support on 2026-08-22 (`[NTOS:PS] Basic support for jobs … Create/Open/Assign/Remove/Terminate/Delete (#7500)`) — days before the 0.4.16 cut; before that `NtSetInformationJobObject` merely accepted the struct | ReactOS commits `5556344`, `b0b7437` |
| `user32!RegisterSuspendResumeNotification` is exported (`-version=0x602+`) | `win32ss/user/user32/user32.spec` |
| No `AF_UNIX`: no file/driver implements it and no commit mentions it; `drivers/network/afd/afd/` has no Unix-socket path | ReactOS tree; GitHub commit search `AF_UNIX` = 0 results |

Version reporting: `ntdll` `RtlGetVersion` returns the PEB `OSMajorVersion`/
`OSMinorVersion` (5.2 on a default install). The only per-install override in
`dll/ntdll/rtl/version.c` is `…\Control\ReactOS\Settings\Version\ReportAsWorkstation`
(product type), not the version number. **Open question to test on 0.4.16:**
whether the loader passes a Win10 `ApisetVersion` (so `api-ms-win-crt-*`
resolves to `ucrtbase.dll`) on a default 5.2-reporting install. A search-result
summary of a third-party 0.4.15 report describes a Rust program crashing inside
`api-ms-win-crt-stdio-l1-1-0.dll` at `0x6107104d` — consistent with the old
fake-forwarder apiset DLL (whose base was `0x61070000`), not the reworked
table; the article itself could not be opened to confirm the details.

## 3. Toolchain evidence

### 3.1 Rust's Windows baseline is Windows 10

[The Rust blog, 2024-02-26](https://blog.rust-lang.org/2024/02/26/Windows-7/):
from 1.78, "Windows 10 will now be the minimum supported version for the
`*-pc-windows-*` targets … These requirements apply both to the Rust toolchain
itself and to binaries produced by Rust." Two new **Tier 3** targets keep a
Windows 7 baseline; on the installed nightly (1.103.0-nightly, 2026-12-24) both
MSVC and GNU variants exist:

```
i686-win7-windows-gnu    i686-win7-windows-msvc
x86_64-win7-windows-gnu  x86_64-win7-windows-msvc
```

They are **not** rustup-installable (`rustup target list | grep win7` is
empty), so they need `-Z build-std=std,panic_abort` (requires nightly + the
`rust-src` component — both present in the repo's pinned toolchain setup).

### 3.2 What a stock Rust binary imports (verified by building one)

Built a hello-world (HashMap, Mutex, Condvar, SystemTime) twice with
`cargo zigbuild`; import tables from `llvm-readobj --coff-imports`:

| DLL | Stock `*-pc-windows-gnu` | `*-win7-windows-gnu` |
|---|---|---|
| `api-ms-win-core-synch-l1-2-0.dll` | **`WaitOnAddress`, `WakeByAddressAll`, `WakeByAddressSingle`** | — (absent) |
| `bcryptprimitives.dll` | **`ProcessPrng`** | — |
| `WS2_32.dll` | includes **`GetHostNameW`** | — (uses `gethostname`) |
| `ADVAPI32.dll` | — | `SystemFunction036`, `OpenProcessToken` |
| `KERNEL32.dll` | ~140 imports incl. `SetFileInformationByHandle`, `CreateWaitableTimerExW`, `InitializeProcThreadAttributeList`, `UpdateProcThreadAttribute`, `DeleteProcThreadAttributeList`, `GetSystemTimePreciseAsFileTime`, `SetThreadDescription`, `CompareStringOrdinal`, `SleepConditionVariableSRW`, SRW/condvar APIs | same minus the Win8/10-only ones; adds `AcquireSRWLockExclusive`/`ReleaseSRWLockExclusive`/`SleepConditionVariableSRW`/`WakeConditionVariable` |
| `ntdll.dll` | `NtCreateFile`, `NtCreateNamedPipeFile`, `NtOpenFile`, `NtQueryVolumeInformationFile`, `NtReadFile`, `NtSetInformationFile`, `NtWriteFile`, `RtlNtStatusToDosError` | same minus `NtQueryVolumeInformationFile` |
| `USERENV.dll` | `GetUserProfileDirectoryW` | `GetUserProfileDirectoryW` |
| `api-ms-win-crt-*.dll` | 8 CRT API-set DLLs (env/heap/locale/math/runtime/stdio/string) | same |

Consequences:

1. **Stock targets cannot load on ReactOS.** The static import of
   `WaitOnAddress` from `api-ms-win-core-synch-l1-2-0.dll` hits a missing
   export (or missing DLL); `GetHostNameW` is missing from ReactOS `ws2_32` too.
   This is a load-time failure before `main` for *any* Rust binary.
2. **The win7-baseline target's import set is satisfiable by ReactOS 0.4.16** —
   every kernel32/ws2_32/ntdll/advapi32 entry it needs is in ReactOS's specs
   (including the stub-marked ones, which resolve at load but may fail at
   runtime — see the blocker matrix).
3. `std`'s dynamic behaviour on the win7 baseline (from `rust-src`):
   - `sys/pal/windows/compat.rs` loads `WaitOnAddress` via `GetProcAddress`
     from `api-ms-win-core-synch-l1-2-0` and uses it only if present; otherwise
     `sys/sync/thread_parking/windows7.rs` falls back to
     `NtCreateKeyedEvent`/`NtWaitForKeyedEvent` — ReactOS implements these.
   - `thread::sleep` tries high-resolution `CreateWaitableTimerExW`
     (Vista+ API, **ReactOS stub** → returns NULL) and **falls back to
     `Sleep`** — safe.
   - `thread::set_name` calls `SetThreadDescription` (ReactOS implements it).
   - `File::set_len` / `set_times` / `set_permissions` / `remove` and the
     `rename` access-denied fallback use `SetFileInformationByHandle`, which is
     a **ReactOS stub** → those return errors at runtime (not a crash).
     `fs::rename`'s primary path is `MoveFileExW`, which ReactOS implements.
   - `Command::spawn` does **not** use `InitializeProcThreadAttributeList`
     (only the unstable `ProcThreadAttributeList` API does) — safe.
   - `std::fs::read_dir` uses `FindFirstFileExW`/`FindNextFileW` — implemented.
   - Random uses `ProcessPrng` on non-win7, `RtlGenRandom` (`SystemFunction036`)
     on win7; ReactOS has both (`bcryptprimitives!ProcessPrng` → `RtlGenRandom`).

## 4. Blocker matrix

| # | Component / call | ReactOS status | Impact | Fix |
|---|---|---|---|---|
| **1** | Stock `*-pc-windows-gnu`: `WaitOnAddress`/`WakeByAddress*` from `api-ms-win-core-synch-l1-2-0.dll` | not exported; `Rtl*` = `UNIMPLEMENTED` | **load failure for every Rust binary** | build the Tier-3 `*-win7-windows-gnu` target (`-Z build-std`), or patch ReactOS to export a working `WaitOnAddress` (its `waitaddress.c` says "implemented in another PR") |
| **1b** | Stock target: `WS2_32!GetHostNameW` (also `WSAPoll` stub) | `GetHostNameW` absent; `WSAPoll` stub | load failures (GetHostNameW); `choreo-sockreg::prune_dead` conservative (WSAPoll failure = keep socket, non-fatal) | win7 target drops `GetHostNameW`; accept `WSAPoll` behaviour (or replace probe with `recv(MSG_PEEK)` via a non-blocking flip on ReactOS) |
| **2** | Local daemon socket = **AF_UNIX** via `uds_windows` 1.2.1 (`choreo-proto/src/io/path.rs`, `server/lifecycle.rs` binds `UnixListener::bind`, all clients dial it) | ReactOS Winsock/AFD has no `AF_UNIX` | **daemon cannot start**: `run_server` always binds the UDS first; clients cannot attach | use the **existing TCP + Noise IK listener** (`--tcp-addr`) and add a way to skip the UDS bind on ReactOS (a `--no-uds` switch or `cfg` on a ReactOS build); point clients at the TCP endpoint via `known_servers` (TLS-free Noise, already supported). Alternative: implement the local transport over **named pipes** (`CreateNamedPipeW` etc. — ReactOS has npfs), which is a larger change |
| **3** | Child-process isolation: `Isolation::windows` creates a Job Object and fails the spawn if `SetInformationJobObject(KILL_ON_JOB_CLOSE)` / `AssignProcessToJobObject` fail (`choreo-daemon/src/tools/child/platform.rs`, `run_child` propagates with `?`) | kernel job objects only "basic" since 2026-08-22; `KILL_ON_JOB_CLOSE` honouring unverified; `NtSetInformationJobObject` historically accepted the struct without enforcing it | **every shell/tool child fails to spawn** if the calls return FALSE | make `Isolation::windows` **best-effort**: on failure log and continue without a job (fall back to `TerminateProcess` on the direct child); or verify `KILL_ON_JOB_CLOSE` works on 0.4.16 first |
| **4** | `SetFileInformationByHandle` (std truncate, set_times, set_permissions, remove fallback, rename fallback) | `-stub` in kernel32 | runtime errors on `File::set_len` (redb resizing?), `set_times`, `set_permissions`; `fs::rename` primary path (`MoveFileExW`) is fine | implement the few `FileInformationClass` cases in ReactOS, or avoid those std calls in the daemon |
| **5** | `CreateWaitableTimerExW` (std high-res sleep) | `-stub` → NULL | std falls back to `Sleep` | none needed |
| **6** | `InitializeProcThreadAttributeList` / `UpdateProcThreadAttribute` / `DeleteProcThreadAttributeList` | `-stub` | only the unstable raw-attribute API; ordinary `Command::spawn` unaffected | none |
| **7** | `api-ms-win-crt-*` → `ucrtbase.dll` | reworked table in 0.4.16; `APISET_WIN10`-flagged | resolves if the loader's `ApisetVersion` includes Win10; **must be verified on a default 5.2-reporting install** (0.4.15 used fake forwarder DLLs and crashed) | use ReactOS ≥ 0.4.16 (master/0.4.16+); if resolution fails on 5.2, ship a Win10 compatibility shim or patch the loader's version argument |
| **8** | `choreo-power-events` Windows backend imports `RegisterSuspendResumeNotification` | exported (`-version=0x602+`) | resolves; implementation may be inert (no suspend events) | acceptable (best-effort monitor); no change |
| **9** | TUI `chor`: crossterm over Win32 console; `onig` C build via `syntect` | console APIs exist; VT processing support unclear | may render without colour/VT on the ReactOS console; `onig` adds a C build | test; consider `NO_COLOR`/fallback or disable syntect for bring-up |
| **10** | `ReadDirectoryChangesW` via `notify` (config watcher) | stdcall export exists in kernel32 | should work; verify | none expected |
| **11** | `GetSystemTimePreciseAsFileTime` | exported by kernel32 (0x602+), forwarded to `GetSystemTimeAsFileTime` in the vista spec | resolves; lower precision | none |
| **12** | `bcryptprimitives!ProcessPrng`, `advapi32!SystemFunction036` | implemented (`RtlGenRandom`) | none | none |

## 5. Build recipe

Host: Linux x86_64 with `zig` and `cargo-zigbuild` (already the repo's
cross-check toolchain, see `just check-windows`) + nightly Rust + `rust-src`.

```bash
# 1. The target is Tier 3: no rustup target add. Build std from source.
rustup component add rust-src --toolchain nightly

# 2. Cross-build the workspace library set for ReactOS's 32-bit ABI.
#    -Z build-std must come AFTER `zigbuild` (cargo-zigbuild forwards its own
#    args to the inner cargo build; a top-level `cargo -Z … zigbuild` is
#    swallowed by the parent cargo and never reaches the build).
#    Clear the manifest's `profile.*.rustflags` (it carries -Z flags and
#    `-C target-cpu=native`) and mask machine-level RUSTFLAGS from the
#    cargo-zigbuild probe (matches the `cross_config`/`cross_rustflags`
#    pattern in the justfile).
RUSTFLAGS="-Cdebuginfo=0" cargo +nightly zigbuild \
    -Z build-std=std,panic_abort \
    --target i686-win7-windows-gnu --release \
    --config 'profile.release.rustflags=[]' \
    -p choreo-daemon --lib

# 3. The daemon binary is in the ROOT package (src/bin/choreographr.rs):
RUSTFLAGS="-Cdebuginfo=0" cargo +nightly zigbuild \
    -Z build-std=std,panic_abort \
    --target i686-win7-windows-gnu --release \
    --config 'profile.release.rustflags=[]' \
    -p choreographr
```

Notes:

- `x86_64-win7-windows-gnu` is the same command with the triple swapped (for
  the experimental x64 ReactOS build).
- C dependencies that run a build script: `aws-lc-sys` (CMake + NASM/C; via
  `rustls` ← `ureq` and `reqwest`), `zlob` (daemon), `onig` (TUI via
  `syntect`), `ckb-vm` (daemon VM). `cargo-zigbuild` supplies `zig cc` as the
  C compiler, but `aws-lc-sys`'s **CMake** configure still has to pick up the
  zig toolchain — this is the first thing to spike. A native MinGW-w64
  toolchain on a Windows build host (the same gcc/mingw family ReactOS itself
  builds with) is the fallback.
- No `--features` flags: the defaults already omit `blockchain`/`content`/
  `avif`/`mimalloc`. The root package still forces `choreo-daemon`'s `pdf` and
  `mcp` features; `mcp` pulls tokio (IOCP-based sockets) and spawns MCP server
  subprocesses. For the first bring-up prefer building the daemon library and
  launching it through a minimal bin, or gate those two features behind a
  root-level feature so they can be turned off.
- `i686-pc-windows-gnu` / `x86_64-pc-windows-gnu` are deliberately **not**
  used for ReactOS; they exist only for the generic Windows cross-check.

## 6. Change inventory

Measured against the tree at this writing. None of these is implemented yet.

1. **`choreo-daemon/src/server/lifecycle.rs`** — make the local (AF_UNIX)
   listener optional. Today `run_server` unconditionally does
   `UnixListener::bind(socket_path)` before the TCP listener starts. Add a
   `no_local_socket` flag (or make the bind failure non-fatal when a TCP
   address is given and the platform lacks `AF_UNIX`), and skip the
   remove-stale-socket / chmod steps with it. The startup readiness contract
   (`scripts/daemon-smoke.sh` waits for the socket file) then relies on the TCP
   port instead.
2. **`choreo-daemon/src/cli/mod.rs`** — expose that switch (e.g.
   `--no-unix-socket`), thread it into `run_server`. The `--tcp-addr` flag and
   the client-side TCP/Noise path already exist (`choreo-client-core`'s
   `run_daemon_tcp_connection*`, `known_servers` addresses as `host:port`).
3. **`choreo-daemon/src/tools/child/platform.rs`** — make `Isolation::windows`
   degrade instead of failing: if `CreateJobObjectW` /
   `SetInformationJobObject` / `AssignProcessToJobObject` fail, log and return
   an isolation that only holds the direct child's `ProcessIsAlive` (kill =
   `TerminateProcess` on the child, not the tree). This is a general
   robustness improvement for any Windows lacking full job support.
4. **`choreo-sockreg/src/socket_registry.rs`** — on ReactOS `WSAPoll` is a
   stub, so `prune_dead` never prunes; that is already conservative (keeps the
   socket) and non-fatal. No change strictly required; a follow-up can use a
   non-blocking `recv(MSG_PEEK)` probe on ReactOS if pruning matters.
5. **`justfile`** — add `build-reactos` (the `cargo +nightly zigbuild -Z
   build-std … --target i686-win7-windows-gnu` recipe) alongside
   `check-windows`; optionally a CI job (a ReactOS VM is not a GitHub runner,
   so this would be an artifact-only build job plus a manual VM smoke test).
6. **Optional, upstream ReactOS** — implementing `WaitOnAddress`/
   `WakeByAddress*` (and exporting them from kernel32) plus
   `SetFileInformationByHandle` would let the stock `*-pc-windows-gnu` targets
   work and close blocker 1 without a Tier-3 toolchain. Both are already
   acknowledged gaps in the ReactOS tree (`waitaddress.c` says "implemented in
   another PR"; `SetFileInformationByHandle` is a `-stub`).
7. **Docs** — this file; no `ARCHITECTURE.md` change (nothing crosses a crate
   boundary yet).

## 7. Testing strategy

There is no ReactOS host in CI. Verification is manual in a VM (QEMU with the
0.4.16 i386 ISO, or the live ISO), in stages:

1. **Hello-world gate.** A Tier-3 `i686-win7-windows-gnu` hello binary runs on
   0.4.16 and prints. If it fails, inspect the loader error (missing DLL /
   `STATUS_ENTRYPOINT_NOT_FOUND`): that confirms blocker 1 (or the
   `api-ms-win-crt` apiset resolution question in §2/§8).
2. **Daemon `--version`** — proves the whole dependency graph loads (every
   static import resolves: aws-lc linked in, `RegisterSuspendResumeNotification`,
   `GetUserProfileDirectoryW`, etc.).
3. **Daemon start with `--tcp-addr 127.0.0.1:9443`** (plus the UDS skip from
   change 1) — then from a Linux/Windows client, enrol via the printed pubkey
   and connect over Noise IK/XX. This proves the Winsock TCP path and a chunk of
   the daemon's threading/timeouts.
4. **Tool calls:** `shell`/`sh` through `run_child` (exercises blocker 3 and
   `std::process`), `read_file`/`write_file`/`edit_file` (blocker 4:
   `set_len`, `set_times`), `grep`, `list_files` (FindFirstFileExW), the MCP
   stdio subprocess path (tokio process + pipes).
5. **`chor` TUI** — attach over TCP; check crossterm renders on the ReactOS
   console.
6. **Long-running smoke** — the daemon's shutdown drain (signals via
   `SetConsoleCtrlHandler`), DB writes (redb file I/O), and `notify`-based
   config watching.

## 8. Risks & unknowns

- **APISet version gate on 5.2.** `api-ms-win-crt-*` rows in
  `apisets.table.c` are `APISET_WIN10`-only, and `ApiSetResolveToHost` requires
  the caller's `ApisetVersion` to intersect. We did not find the loader call
  site's version derivation; test on 0.4.16 immediately (hello-world gate). If
  it fails, the same fix as upstream `WaitOnAddress` is needed, or ship a
  ReactOS-side table entry.
- **CMake-based `aws-lc-sys` under `cargo-zigbuild`.** The workspace's Windows
  cross-check is libs-only via `cargo-zigbuild check`; the release Windows
  binary is built natively with MSVC. Cross-*building* the full C chain for
  `i686-pc-windows-gnu` is unproven and is the biggest schedule unknown.
- **Job-object semantics on 0.4.16.** The kernel job support landed 8 days
  before the release and is described as "basic". Whether
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` kills the tree on handle close is
  unknown; change 3 makes the daemon tolerate either outcome.
- **Tokio/mio on ReactOS Winsock.** `mcp` pulls tokio's IOCP-based `mio`
  (AcceptEx/ConnectEx via `WSAIoctl(SIO_GET_EXTENSION_FUNCTION_POINTER)`). The
  `choreo-daemon` process is thread-only, but `choreo-mcp` runs a tokio
  runtime; verify when MCP is enabled. Same for `reqwest`.
- **Tier 3 targets have no CI.** `*-win7-windows-gnu` is not built or tested by
  rust-lang; treat the toolchain itself as a moving part and pin the nightly.
- **32-bit address space / memory.** A 32-bit ReactOS VM typically has
  256–512 MB; the daemon holds all session turns in memory (see the MIPS32
  plan's footprint note), so keep concurrency low.
- **Console/VT.** ReactOS's console may not implement
  `ENABLE_VIRTUAL_TERMINAL_PROCESSING`; crossterm's Windows backend may need
  the legacy console path or the TUI may render without colour.

## 9. References

- Rust platform support / Windows baseline:
  <https://blog.rust-lang.org/2024/02/26/Windows-7/>;
  `rustc --print target-list` (1.103.0-nightly, 2026-12-24) lists
  `i686-win7-windows-gnu` and `x86_64-win7-windows-gnu`.
- `std` win7-baseline implementation (in `rust-src`):
  `library/std/src/sys/pal/windows/compat.rs` (`load_synch_functions`),
  `sys/sync/thread_parking/windows7.rs`, `sys/pal/windows/time.rs`
  (`WaitableTimer`), `sys/pal/windows/c.rs` (raw-dylib imports).
- ReactOS 0.4.16 release: <https://github.com/reactos/reactos/releases/tag/0.4.16-release>.
- ReactOS source inspected on `master`:
  `dll/win32/kernel32/kernel32.spec`, `…/kernel32_vista/kernel32_vista.spec`,
  `dll/win32/ws2_32/ws2_32.spec`, `sdk/lib/rtl/waitaddress.c`,
  `sdk/lib/apisets/apisets.c`, `sdk/lib/apisets/apisets.table.c`,
  `dll/win32/ucrtbase/{CMakeLists.txt,ucrtbase.spec}`,
  `dll/win32/bcryptprimitives/main.c`, `ntoskrnl/ex/keyedevt.c`,
  `win32ss/user/user32/user32.spec`, `drivers/network/afd/afd/`.
- ReactOS job-object history: commits `5556344` ("Basic support for jobs in the
  kernel …", 2026-08-22) and `b0b7437` ("Make NtSetInformationJobObject()
  success for JobObjectExtendedLimitInformation", 2018).
- Workspace Windows paths: `choreo-proto/src/io/path.rs` (uds_windows shim),
  `choreo-daemon/src/server/lifecycle.rs` (Windows listener `UnixListener`),
  `choreo-daemon/src/tools/child/platform.rs` (Job Object isolation),
  `choreo-sockreg/src/{socket_registry,tuning}.rs` (Winsock FFI, `WSAPoll`),
  `choreo-power-events/src/platform/windows.rs`
  (`RegisterSuspendResumeNotification`), `justfile` `check-windows`.
