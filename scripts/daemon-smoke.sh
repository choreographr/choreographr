#!/usr/bin/env bash
# daemon-smoke.sh — boots the SHIPPED daemon from a release artifact and
# proves the socket listener actually comes up, hermetically.
#
#   Usage: daemon-smoke.sh <archive>
#     e.g. daemon-smoke.sh dist/choreographr-0.1.0-x86_64-unknown-linux-gnu.tar.gz
#          daemon-smoke.sh dist/choreographr-0.1.0-x86_64-pc-windows-msvc.zip
#
# Why this exists on top of smoke-test.sh: that script only exercises
# --version/--help (clap paths that never touch the daemon). A glibc/MSVC/darwin
# build can pass all of that and still die at startup — bad linking of the
# keypair/DB paths, an env-dependent dirs::config_dir() resolution, a
# missing syscall in the release profile. This script catches exactly that by
# running the daemon the way a user would, with every piece of mutable state
# redirected into a scratch dir:
#
#   * CHOREOGRAPHR_BASE_DIR → one scratch root for ALL of it, using the daemon's
#     own base-dir layout (the same one `--base-dir` selects): {base}/config
#     (transport.sec, authorized_clients.toml, config.toml, accounts.toml),
#     {base}/data (the database), {base}/run (the socket), and {base}/log (the
#     per-process log files). This is the ONE redirect that has to work, and it
#     has to work the same way everywhere: the platform dirs it replaces do not
#     agree across OSes, and each one defeats a different attempt to intercept
#     it — `XDG_CONFIG_HOME` is honoured only on Linux (macOS always resolves
#     `$HOME/Library/Application Support`), and `dirs` on Windows goes through
#     the known-folder API, which ignores %APPDATA% redirects entirely. Because
#     the daemon resolves the base itself, the assertion below does not have to
#     model any of that: the shipped binary either lays its identity down under
#     the scratch root or it does not.
#   * HOME → scratch on POSIX, belt-and-braces against anything that bypasses
#     the resolver and reads $HOME directly (Windows has no equivalent knob).
#
# Scope of the "prove serve" check (deliberate, not laziness): the shipped
# artifact set is the daemon (a server) and choreo-tui — and the TUI has NO
# non-interactive mode. Its CLI only takes TCP flags (--tcp-addr/
# --server-pubkey/--trust-pubkey, which are for the Noise XX first-contact
# flow), and after that flow it enters crossterm raw mode, which cannot run
# headless. So a full Noise-encrypted client round-trip is NOT achievable with
# shipped binaries alone and is NOT faked here. The check is:
#   * the socket endpoint exists (a real Unix socket on Linux/macOS; on
#     Windows the daemon binds via uds_windows, whose endpoint is likewise a
#     FILE, not a named pipe — hence test -e, not Test-Path \\.\pipe\),
#   * the daemon log shows the "choreographr listening" line,
#   * on Linux/macOS a plain localhost socket connect succeeds when python3
#     is available (proves something is accepting, not just that the file
#     exists), and
#   * the daemon stays alive through all of it.
#
# The Windows Job Object kill-switch (choreo-daemon's tools/shell_util.rs)
# is likewise NOT exercised here: driving a shell-tool request through the
# server pipeline requires a connected, authenticated client, which the
# shipped binaries cannot provide headless (see above). It remains covered by
# the crate's unit/integration tests.
#
# Polling note: the readiness loop sleeps 0.1s per iteration — a time-based
# wait. That does not violate the workspace's no-sleeps-in-tests discipline:
# that rule is about determinism in Rust unit tests, whereas this is CI
# orchestration around a real multi-process boot, where polling a filesystem
# event (the socket appearing) is the only available synchronization.
set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <archive>" >&2
    echo "  e.g. $0 dist/choreographr-0.1.0-x86_64-unknown-linux-gnu.tar.gz" >&2
    echo "       $0 dist/choreographr-0.1.0-x86_64-pc-windows-msvc.zip" >&2
    exit 1
fi
ARCHIVE="$1"
[ -f "$ARCHIVE" ] || { echo "error: archive not found: $ARCHIVE" >&2; exit 1; }

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The version assertion mirrors smoke-test.sh: --version must report the
# workspace manifest's version, and the fallback keeps that meaningful if the
# script runs outside the checkout.
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n1)"
VERSION="${VERSION:-0.1.0}"

# Git Bash on windows-latest reports MINGW*_NT; Linux and macOS take the POSIX
# branches. Only Windows differs in endpoint checking, shutdown, and env vars.
case "$(uname -s)" in
    MINGW*) OS=windows ;;
    *)      OS=posix  ;;
esac

TMP="$(mktemp -d)"
# The one scratch root the daemon is pointed at; every path it writes resolves
# under it (see the header).
BASE="$TMP/base"
mkdir -p "$BASE"
DAEMON_LOG="$TMP/daemon.log"
FAIL=0
DAEMON_PID=""

# dump_log prints the captured daemon output — required on EVERY failure path
# (the daemon's own error lines are usually the entire diagnosis).
dump_log() {
    echo "───── daemon log ($DAEMON_LOG) ─────" >&2
    cat "$DAEMON_LOG" >&2 2>/dev/null || echo "(log file missing or unreadable)" >&2
    echo "─────────────────────────────────────" >&2
}

cleanup() {
    # Last-resort reaping: every normal path stops the daemon explicitly; this
    # covers a mid-script set -e abort so the runner is never left with an
    # orphaned daemon holding the scratch socket.
    if [ -n "$DAEMON_PID" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
        kill "$DAEMON_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

# windows-latest's Git Bash image no longer ships `unzip`, so a zip is
# extracted with whichever tool is available: `unzip` when present, else
# Windows' System32 tar.exe (bsdtar — Git Bash's /usr/bin/tar is GNU tar and
# cannot read zip; the release workflow creates the zip with the same tool).
extract_zip() {
    if command -v unzip >/dev/null 2>&1; then
        unzip -q "$ARCHIVE" -d "$TMP"
    elif [ -x /c/Windows/System32/tar.exe ]; then
        /c/Windows/System32/tar.exe -xf "$ARCHIVE" -C "$TMP"
    else
        echo "error: no zip extractor available (need unzip or /c/Windows/System32/tar.exe): $ARCHIVE" >&2
        exit 1
    fi
}

echo "==> extracting $ARCHIVE"
case "$ARCHIVE" in
    *.tar.gz) tar -xzf "$ARCHIVE" -C "$TMP" ;;
    *.zip)    extract_zip ;;
    *) echo "error: unsupported archive type (want .tar.gz or .zip): $ARCHIVE" >&2; exit 1 ;;
esac

# Binary name: the zip ships .exe files at archive root, the tarballs ship
# extensionless ELF/Mach-O binaries.
if [ "$OS" = windows ]; then
    DAEMON="$TMP/choreographr.exe"
else
    DAEMON="$TMP/choreographr"
fi

# Point the daemon at the scratch base. Git Bash passes arbitrary env vars to
# native Windows processes verbatim, so a "/tmp/..." value would resolve
# relative to the current drive instead of to the MSYS temp dir — convert it once
# here with cygpath. The daemon then resolves config, data, the socket, and its
# log files under that root itself.
if [ "$OS" = windows ]; then
    # Assigned before exporting so a cygpath failure is not masked by the
    # export's own exit status (shellcheck SC2155).
    NATIVE_BASE="$(cygpath -w "$BASE")"
    export CHOREOGRAPHR_BASE_DIR="$NATIVE_BASE"
else
    export CHOREOGRAPHR_BASE_DIR="$BASE"
    export HOME="$TMP"
fi
# The same three paths in the script's OWN (MSYS/POSIX) spelling, which is what
# `test` and `rm` below operate on. They are derived from the documented
# under-base layout, so a change to that layout has to be made here too.
SOCKET="$BASE/run/choreographr.sock"
SEC_PATH="$BASE/config/transport.sec"
# Pin the log level: the readiness check greps for the daemon's own
# "choreographr listening" line, which the default (info) filter emits —
# setting RUST_LOG explicitly keeps that contract independent of flag defaults.
export RUST_LOG=info

[ -x "$DAEMON" ] || { echo "error: $DAEMON missing or not executable after extraction" >&2; exit 1; }

echo "==> $DAEMON --version must report $VERSION"
VER_OUT="$("$DAEMON" --version 2>&1)" || {
    echo "  FAIL: daemon --version exited non-zero" >&2
    exit 1
}
case "$VER_OUT" in
    *"$VERSION"*) echo "  ok: $VER_OUT" ;;
    *)
        echo "  FAIL: --version did not report $VERSION: $VER_OUT" >&2
        FAIL=1
        ;;
esac

# Boot with a bounded retry: on GitHub's Windows runners, Defender's
# real-time scanner transiently byte-range-locks freshly created files in
# Temp, which the daemon's DB migration hits as "os error 33" (observed in
# CI: create + version stamp succeeded, the migration's first write failed).
# The DB here is a throwaway scratch file, so retrying the whole boot with a
# clean DB absorbs the transient lock without touching daemon semantics —
# a real user's daemon retrying a migration would be wrong; a smoke test
# re-running itself is just a flake guard. POSIX boots are deterministic and
# will simply pass on attempt 1.
BOOT_OK=0
for ATTEMPT in 1 2 3; do
    [ "$ATTEMPT" -gt 1 ] && {
        echo "==> retrying daemon boot (attempt $ATTEMPT/3)"
        # A failed start can leave the scratch root half-built, and every piece
        # of it is disposable: the database, its pre-migration backup
        # (`state.redb.bak-v*`, which the backup path's `create_new` refuses to
        # overwrite — a leftover there turns attempt 2 into a confusing
        # "The file exists" instead of the real error), a stale socket, a
        # keypair, and the generation lock. Clear the WHOLE tree so a retry
        # starts from exactly the state attempt 1 did.
        rm -rf "$BASE/config" "$BASE/data" "$BASE/run" "$BASE/log"
    }

    echo "==> booting daemon (attempt $ATTEMPT; socket: $SOCKET, base: $BASE)"
    # stdout+stderr both go to the log: tracing writes to stdout, and the
    # "listen" line plus any startup panic land here for the readiness check
    # and dump_log.
    "$DAEMON" >"$DAEMON_LOG" 2>&1 &
    DAEMON_PID=$!

    # Readiness poll — bounded (100 × 0.1s = 10s ceiling), NOT a fixed sleep.
    # Each iteration first checks the process is still alive: a daemon that
    # exits during startup must fail IMMEDIATELY with its log dumped, not
    # after the full timeout. (See the header comment for why a sleep-based
    # poll is acceptable here.)
    SOCKET_UP=0
    DAEMON_DIED=0
    for _ in $(seq 1 100); do
        if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
            DAEMON_DIED=1
            break
        fi
        # Unix: the bind creates a real socket inode. Windows: uds_windows
        # creates a regular rendezvous FILE at the path (not a named pipe),
        # so test -e.
        if [ "$OS" = windows ]; then
            if [ -e "$SOCKET" ]; then SOCKET_UP=1; break; fi
        else
            if [ -S "$SOCKET" ]; then SOCKET_UP=1; break; fi
        fi
        sleep 0.1
    done

    if [ "$SOCKET_UP" -eq 1 ]; then
        BOOT_OK=1
        break
    fi

    if [ "$DAEMON_DIED" -eq 1 ]; then
        echo "  FAIL: daemon exited during startup (before socket appeared)" >&2
    else
        echo "  FAIL: socket did not appear within 10s" >&2
    fi
    dump_log
    # Only a startup-time death is retried (the transient-lock case); a
    # timeout with the process still alive is a genuine hang and is fatal.
    if [ "$DAEMON_DIED" -ne 1 ] || [ "$ATTEMPT" -eq 3 ]; then
        [ "$DAEMON_DIED" -ne 1 ] && kill "$DAEMON_PID" 2>/dev/null || true
        exit 1
    fi
done
if [ "$BOOT_OK" -ne 1 ]; then
    exit 1
fi
echo "  ok: socket endpoint exists; daemon alive"

if ! grep -q "choreographr listening" "$DAEMON_LOG"; then
    echo "  FAIL: daemon log lacks the \"choreographr listening\" line" >&2
    dump_log
    exit 1
fi
echo "  ok: daemon log reports the listener started"

# Plain socket connect (Linux/macOS, best-effort on tooling availability): the
# socket file existing only proves the bind ran; a successful connect proves
# the accept queue is live. python3's socket module handles AF_UNIX directly;
# when it is absent, the file+log+process-liveness checks above stand as the
# evidence (they are sufficient — see the scope note in the header).
if [ "$OS" != windows ] && command -v python3 >/dev/null 2>&1; then
    if python3 - "$SOCKET" <<'PYEOF'
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2)
s.connect(sys.argv[1])
s.close()
PYEOF
    then
        echo "  ok: plain socket connect succeeded"
    else
        echo "  FAIL: socket exists but connect failed" >&2
        dump_log
        exit 1
    fi
fi

# Hermeticity proof: the daemon wrote its Noise identity (transport.sec) into
# THIS scratch base's config dir, and `pubkey` — which only DERIVES the public
# half from that secret and never generates one (see choreo-daemon/src/cli/mod.rs)
# — reads it back from there. Both succeeding under the scratch base proves the
# keypair landed where the base dir says it should and the daemon never touched
# the runner's real config directory.
#
# This runs on every OS, Windows included: the base dir is resolved by the
# daemon itself, so the expected path is the same `{base}/config` everywhere
# (see the header on why the platform dirs it replaces could not be asserted
# portably).
if [ -f "$SEC_PATH" ]; then
    echo "  ok: transport identity written to the scratch config dir"
else
    echo "  FAIL: no transport.sec in the scratch config dir ($SEC_PATH)" >&2
    dump_log
    exit 1
fi

echo "==> daemon pubkey (proves config-dir hermeticity)"
if "$DAEMON" pubkey >"$TMP/pubkey.out" 2>"$TMP/pubkey.err"; then
    # `pubkey` writes ONLY the value to stdout (diagnostics travel on stderr
    # through tracing, which the CLI configures with a stderr console sink), so
    # the whole stream is one 44-character standard-base64 line.
    PK_LINE="$(cat "$TMP/pubkey.out")"
    if printf '%s' "$PK_LINE" | grep -Eq '^[A-Za-z0-9+/]{43}=$'; then
        echo "  ok: pubkey from scratch config dir: $PK_LINE"
    else
        echo "  FAIL: pubkey is not a single 44-char base64 line: $PK_LINE" >&2
        cat "$TMP/pubkey.out" >&2 || true
        dump_log
        exit 1
    fi
else
    echo "  FAIL: pubkey failed against the scratch config dir" >&2
    cat "$TMP/pubkey.err" >&2 || true
    dump_log
    exit 1
fi

# Shutdown. POSIX: SIGTERM and REQUIRE exit 0 — the daemon installs a SIGTERM
# handler, so a nonzero exit after TERM is a crash (e.g. a panic in teardown),
# which is exactly what this check exists to catch.
# Windows: Git Bash's kill -TERM cannot be delivered to a native process, and
# taskkill //PID needs a Windows pid while $! is an MSYS pid — the pragmatic
# equivalent here is kill -9 (MSYS maps it to TerminateProcess), so the exit
# code is EXPECTED to be nonzero on Windows and is not asserted there.
echo "==> stopping daemon"
kill "$DAEMON_PID" 2>/dev/null || true
if [ "$OS" != windows ]; then
    WAIT_ATTEMPTS=0
    while kill -0 "$DAEMON_PID" 2>/dev/null; do
        WAIT_ATTEMPTS=$((WAIT_ATTEMPTS + 1))
        if [ "$WAIT_ATTEMPTS" -gt 50 ]; then
            echo "  FAIL: daemon did not exit within 5s of SIGTERM" >&2
            dump_log
            kill -9 "$DAEMON_PID" 2>/dev/null || true
            exit 1
        fi
        sleep 0.1
    done
    set +e
    wait "$DAEMON_PID"
    EXIT_CODE=$?
    set -e
    if [ "$EXIT_CODE" -ne 0 ]; then
        echo "  FAIL: daemon exited with code $EXIT_CODE on SIGTERM (expected 0)" >&2
        dump_log
        exit 1
    fi
    echo "  ok: daemon exited 0 on SIGTERM"
else
    # Force-kill the whole path on Windows (see comment above the block).
    kill -9 "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
    echo "  ok: daemon terminated (Windows force-kill; exit code not asserted)"
fi

if [ "$FAIL" -ne 0 ]; then
    dump_log
    echo "DAEMON SMOKE TEST FAILED" >&2
    exit 1
fi
echo "DAEMON SMOKE TEST PASSED"
