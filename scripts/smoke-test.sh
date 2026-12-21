#!/usr/bin/env bash
# smoke-test.sh — smoke test for a release artifact produced by the release
# pipeline. Two artifact kinds, dispatched on the filename suffix:
#
#   *.tar.gz  — scripts/release.sh's release tarball: extracts it, checks the
#               shipped binaries are present and executable, verifies each
#               binary's `--version` reports the release version, and confirms
#               each binary's `--help` exits 0. For the Linux glibc tarballs
#               (`*-linux-gnu.tar.gz`) it also verifies each binary is
#               dynamically linked against libc.so.6 and that its highest
#               required GLIBC symbol version is at or below the 2.28 floor.
#   *.deb     — scripts/build-deb-termux.sh's Termux package: STRUCTURAL
#               validation only IN THIS SCRIPT (control fields, file list,
#               exec bits) — there is no Termux on the host, so the Android
#               binaries inside cannot be executed here. Executing them is
#               the release workflow's job: the release.yml android-termux
#               job installs the .deb and runs the binaries under qemu-user
#               in a Termux aarch64 rootfs (see release.yml); on-device
#               install remains the final smoke test. For host-native
#               tarballs, daemon bring-up is covered by scripts/daemon-smoke.sh
#               (release.yml's native jobs); this script covers the
#               --version/--help clap surface.
#
# Why the timeout guard: the TUI/ACP/IM clients cannot run fully headless
# (they try to connect to the daemon), but --help/--version must never hang
# or crash. timeout(1) converts a hang into a 124 failure instead of wedging
# the test.
set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "usage: $0 <release-artifact>" >&2
    echo "  e.g. $0 dist/choreographr-0.1.0-x86_64-unknown-linux-gnu.tar.gz" >&2
    echo "       $0 dist/choreographr-termux_0.1.0_aarch64.deb" >&2
    exit 1
fi
TARBALL="$1"
[ -f "$TARBALL" ] || { echo "error: tarball not found: $TARBALL" >&2; exit 1; }

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The release version lives in the workspace manifest; the fallback keeps the
# assertion meaningful if the script is run outside the repo checkout.
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n1)"
VERSION="${VERSION:-0.1.0}"
# The glibc floor the Linux tarballs are pinned to — the shared constant and
# the readelf scan behind it live in scripts/lib/glibc-floor.sh, which
# scripts/release.sh sources too (one floor number for the build and for the
# check on the artifact it produced).
source "$REPO_ROOT/scripts/lib/glibc-floor.sh"

BINARIES=(choreographr choreo-tui)
FAIL=0

# ── Termux .deb path (structural only — see the header comment) ──────────────
# Runs on the CI android job (ubuntu: dpkg-deb preinstalled) and locally; it
# validates whatever .deb is handed to it, so it also catches a partially
# rebuilt or hand-edited package, not just a freshly built one. Execution of
# the packaged binaries happens later in the release workflow (dpkg-deb
# extraction under qemu — see release.yml), not here.
if [[ "$TARBALL" == *.deb ]]; then
    command -v dpkg-deb >/dev/null 2>&1 || {
        echo "error: dpkg-deb not found — needed to inspect $TARBALL (pacman -S dpkg)" >&2
        exit 1
    }
    INFO="$(dpkg-deb --info "$TARBALL")"
    CONTENTS="$(dpkg-deb --contents "$TARBALL")"

    echo "==> checking control fields"
    # dpkg-deb --info indents the verbatim control dump by one space.
    for field in \
        "Package: choreographr" \
        "Version: $VERSION" \
        "Architecture: aarch64"; do   # Termux's tag — NOT Debian's arm64
        if grep -q "^ $field\$" <<<"$INFO"; then
            echo "  ok: $field"
        else
            echo "  FAIL: control field missing/wrong: $field" >&2
            FAIL=1
        fi
    done
    if grep -q '^ Depends:' <<<"$INFO"; then
        echo "  FAIL: must not declare Depends (static bionic binaries)" >&2
        FAIL=1
    else
        echo "  ok: no Depends"
    fi
    # Archive members must be xz, not zstd: Termux's dpkg has no zstd support
    # (it searches control.tar{xz,lzma,} only), and dpkg >= 1.22 build hosts
    # default to zstd — exactly the failure seen on-device 2026-09-02.
    MEMBERS="$(ar t "$TARBALL")"
    if [ "$MEMBERS" = "$(printf 'debian-binary\ncontrol.tar.xz\ndata.tar.xz')" ]; then
        echo "  ok: members are xz (debian-binary + control.tar.xz + data.tar.xz)"
    else
        echo "  FAIL: archive members not the Termux-compatible xz set: $MEMBERS" >&2
        FAIL=1
    fi
    # No maintainer scripts / conffiles: the control archive holds only the
    # control file itself (plus tar's "./" root entry).
    CTRL_TAR="$(dpkg-deb --ctrl-tarfile "$TARBALL" | tar -t)"
    CTRL_BAD=0
    for entry in $CTRL_TAR; do
        case "$entry" in ./|./control) ;; *) CTRL_BAD=1 ;; esac
    done
    if [ "$CTRL_BAD" -eq 0 ]; then
        echo "  ok: no maintainer scripts or conffiles"
    else
        echo "  FAIL: unexpected control-archive entries (postinst/conffiles?):" \
            "$CTRL_TAR" >&2
        FAIL=1
    fi

    echo "==> checking contents (the shipped binaries in Termux's \$PREFIX/bin, mode 0755)"
    # Termux's dpkg installs against / with no chroot, so the package carries
    # the real on-device path of $PREFIX (like Termux's own repo packages).
    TERMUX_BIN='\./data/data/com\.termux/files/usr/bin'
    for b in "${BINARIES[@]}"; do
        if grep -q "^-rwxr-xr-x .* ${TERMUX_BIN}/$b\$" <<<"$CONTENTS"; then
            echo "  ok: \$PREFIX/bin/$b (0755)"
        else
            echo "  FAIL: \$PREFIX/bin/$b missing, wrong mode, or not executable" >&2
            FAIL=1
        fi
    done

    if [ "$FAIL" -ne 0 ]; then
        echo "SMOKE TEST FAILED" >&2
        exit 1
    fi
    echo "SMOKE TEST PASSED"
    exit 0
fi

# timeout(1) is not on every platform (macOS lacks it by default); when it is
# present, use it as a 5s guard on every binary invocation.
if command -v timeout >/dev/null 2>&1; then
    run_guarded() { timeout 5 "$@"; }
else
    run_guarded() { "$@"; }
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "==> extracting $TARBALL"
tar -xzf "$TARBALL" -C "$TMP"

echo "==> checking the shipped binaries exist and are executable (tarball path)"
for b in "${BINARIES[@]}"; do
    if [ -x "$TMP/$b" ]; then
        echo "  ok: $b"
    else
        echo "  FAIL: $b missing or not executable" >&2
        FAIL=1
    fi
done

# Linux glibc tarballs only: verify the binaries are dynamically linked, that
# they need nothing outside the runtime set the .deb declares, and that they
# require no GLIBC symbol newer than the floor. macOS/FreeBSD tarballs carry
# their own libc and are untouched.
case "$TARBALL" in
    *-linux-gnu.tar.gz)
        echo "==> checking the glibc floor and dynamic linkage (Linux binaries)"
        if ! command -v readelf >/dev/null 2>&1; then
            echo "  FAIL: readelf not found — needed to inspect the glibc binaries (install binutils)" >&2
            FAIL=1
        else
            for b in "${BINARIES[@]}"; do
                # A missing binary already failed above; skip it here.
                [ -x "$TMP/$b" ] || continue
                NEEDED="$(readelf -d "$TMP/$b" 2>/dev/null | sed -n 's/.*(NEEDED).*\[\(.*\)\].*/\1/p')"
                if [ -z "$NEEDED" ]; then
                    echo "  FAIL: $b has no NEEDED entries (expected a dynamically linked glibc binary)" >&2
                    FAIL=1
                elif ! printf '%s\n' "$NEEDED" | grep -qx 'libc.so.6'; then
                    echo "  FAIL: $b is not linked against libc.so.6 (NEEDED: $(printf '%s' "$NEEDED" | tr '\n' ' '))" >&2
                    FAIL=1
                else
                    echo "  ok: $b is dynamically linked (libc.so.6)"
                fi
                # Every NEEDED entry must be covered by the runtime set the
                # .deb declares (scripts/build-deb.sh's `Depends`: libc6,
                # libgcc-s1) or by the C runtime every glibc distro has. An
                # entry outside this list is a new runtime dependency the
                # packaging does not declare — the package would install and
                # then fail to load, or (for the tarball, which declares
                # nothing) fail on a minimal host.
                #
                # The glibc dynamic loader is in that runtime set already
                # (`libc6` / `glibc` ship it alongside libc.so.6). It appears
                # as NEEDED — not only as the PT_INTERP entry — because the
                # loader provides `__tls_get_addr`, which Rust std's TLS use
                # pulls in when linked against glibc's libc.so linker script;
                # the linker then records ld-linux-*.so.* as a dependency.
                for lib in $NEEDED; do
                    case "$lib" in
                        libc.so.6|libgcc_s.so.1|libm.so.6|libdl.so.2|libpthread.so.0|librt.so.1|ld-linux*.so.*) ;;
                        *)
                            echo "  FAIL: $b needs $lib, which the packages do not declare" >&2
                            FAIL=1
                            ;;
                    esac
                done
                MAX_GLIBC="$(glibc_max_required "$TMP/$b")"
                if [ -z "$MAX_GLIBC" ]; then
                    echo "  FAIL: $b requires no GLIBC symbol versions (expected glibc <= $GLIBC_FLOOR)" >&2
                    FAIL=1
                elif glibc_above_floor "$MAX_GLIBC"; then
                    echo "  FAIL: $b requires GLIBC_$MAX_GLIBC (above the $GLIBC_FLOOR floor)" >&2
                    FAIL=1
                else
                    echo "  ok: $b highest required GLIBC symbol is $MAX_GLIBC (<= $GLIBC_FLOOR)"
                fi
            done
        fi
        ;;
esac

echo "==> --version must report $VERSION (all shipped binaries)"
for b in "${BINARIES[@]}"; do
    VER_OUT="$(run_guarded "$TMP/$b" --version 2>&1)" || {
        echo "  FAIL: $b --version exited non-zero" >&2
        FAIL=1
        continue
    }
    case "$VER_OUT" in
        *"$VERSION"*) echo "  ok: $b --version reports $VERSION" ;;
        *)
            echo "  FAIL: $b --version output did not contain $VERSION: $(printf '%s' "$VER_OUT" | head -c 200)" >&2
            FAIL=1
            ;;
    esac
done

# All shipped binaries are clap clients, so --help is safe on every one of
# them: clap handles it before any daemon connection attempt.
echo "==> --help must exit 0 without hanging (all shipped binaries)"
for b in "${BINARIES[@]}"; do
    if run_guarded "$TMP/$b" --help >/dev/null 2>&1; then
        echo "  ok: $b --help"
    else
        echo "  FAIL: $b --help exited non-zero (or timed out)" >&2
        FAIL=1
    fi
done

if [ "$FAIL" -ne 0 ]; then
    echo "SMOKE TEST FAILED" >&2
    exit 1
fi
echo "SMOKE TEST PASSED"
