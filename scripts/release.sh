#!/usr/bin/env bash
# release.sh — orchestrates a Choreographr release: versioned build, release
# tarball, checksums, optional .deb/.rpm, and (only with --upload) the GitHub
# release. The default is a DRY RUN: it produces all artifacts in dist/ and
# prints the exact commands to run, but never uploads anything.
#
# Usage:
#   scripts/release.sh                 # dry-run: artifacts + instructions
#   scripts/release.sh --upload        # also run `gh release create`
#   scripts/release.sh --allow-dirty   # skip the dirty-tree guard
#   scripts/release.sh --only <triple> # build ONE tarball (repeatable)
#
# Requires: cargo install cargo-zigbuild (the Linux glibc tarball build below —
# x86_64 and arm64 — cross-compiles via zig).
#
# Dist/release binaries are built on STABLE Rust (reproducible; matches the
# crates.io/MSRV story) under the workspace's dedicated [profile.dist] profile
# (see root Cargo.toml): `--profile dist` rather than `--release` puts the
# shipped artifacts in target/<triple>/dist, separate from any local
# `cargo build --release` output, so the staging below can only ever pick up
# binaries this pipeline produced. Each cargo build goes through
# scripts/build-stable.sh, which temporarily strips the nightly-only
# profile-rustflags bits the dev toolchain uses, runs the build under
# `cargo +stable`, then restores them.
set -euo pipefail

usage() {
    cat <<EOF
Usage: $0 [--upload] [--allow-dirty] [--only <triple>]... [--help]

Dry-run by default: builds, tarballs, checksums, .deb/.rpm, and prints the
exact upload + checklist commands. Never uploads unless --upload is passed.

  --upload            also run \`gh release create\` with the built artifacts
  --allow-dirty       skip the "working tree must be clean" guard
  --only <triple>     build only this tarball triple (repeatable). Default is
                      every triple this host builds. A Darwin-arm64 host
                      builds both darwin triples in one pass by default; each
                      is its own cargo invocation, so a CI matrix can build
                      them on separate runners.
  --help              show this help
EOF
}

UPLOAD=0
ALLOW_DIRTY=0
ONLY=()
while [ "$#" -gt 0 ]; do
    case "$1" in
        --upload) UPLOAD=1 ;;
        --allow-dirty) ALLOW_DIRTY=1 ;;
        --only)
            [ "$#" -ge 2 ] || { echo "$0: error: --only needs a target triple" >&2; usage >&2; exit 1; }
            ONLY+=("$2")
            shift
            ;;
        --only=*) ONLY+=("${1#*=}") ;;
        --help|-h) usage; exit 0 ;;
        *) echo "$0: error: unknown option: $1" >&2; usage >&2; exit 1 ;;
    esac
    shift
done

# Whether this pass builds `triple`. With no --only the answer is always yes:
# the host decides what it builds (see the host detection below) and this script
# produces all of it. --only narrows that set, which is what lets a CI matrix
# give each tarball its own runner.
wants() {
    [ "${#ONLY[@]}" -eq 0 ] && return 0
    local requested
    for requested in "${ONLY[@]}"; do
        [ "$requested" = "$1" ] && return 0
    done
    return 1
}

# The release build links the large binaries in one go; linking can open
# thousands of files at once, and on machines with a low default soft fd limit
# (e.g. 1024) the link dies with "ProcessFdQuotaExceeded". Raise the soft
# limit best-effort — the hard limit is typically far higher (here 1048576).
# If this fails, the operator must run the build under a raised limit
# (e.g. `ulimit -n 65536 && just release`) or the link will fail the same way.
if ! ulimit -n 65536 2>/dev/null; then
    echo "warning: could not raise fd limit — release linking may fail with ProcessFdQuotaExceeded; run under a raised limit (ulimit -n 65536)" >&2
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

# Dist/release binaries are built on STABLE Rust (see the header comment), so a
# stable toolchain is a hard prerequisite — fail fast with a clear hint instead
# of letting `cargo +stable` fail obscurely mid-build.
if ! rustup toolchain list 2>/dev/null | grep -q '^stable'; then
    echo "error: a stable Rust toolchain is required for release builds — run \`rustup toolchain install stable\`" >&2
    exit 1
fi

# The glibc floor every Linux tarball is pinned to: 2.28 is the oldest glibc in
# a still-maintained distro (the RHEL 8 family). glibc is forward-compatible, so
# a binary linked against 2.28 runs on every newer glibc. cargo-zigbuild pins
# the floor with a version suffix on its target (see the build branches below);
# the artifact directory stays the UNVERSIONED triple.
GLIBC_FLOOR="2.28"

# Version comes from the workspace manifest — the single source of truth that
# packaging/homebrew/choreographr.rb and packaging/aur/PKGBUILD mirror.
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
[ -n "$VERSION" ] || { echo "error: could not read version from Cargo.toml" >&2; exit 1; }

# Portable SHA-256 for the SHA256SUMS file. GNU/Linux ships `sha256sum`; FreeBSD's
# BASE system ships `sha256` (whose `-r` flag emits the same coreutils "hash
# filename" form) and NOT `sha256sum`; macOS ships `shasum`. Detect once so a
# native FreeBSD release (and the freebsd CI job) writes the identical checksum
# file to the Linux/macOS builds.
if command -v sha256sum >/dev/null 2>&1; then
    SHA256_CMD=(sha256sum)
elif command -v sha256 >/dev/null 2>&1; then
    SHA256_CMD=(sha256 -r)
elif command -v shasum >/dev/null 2>&1; then
    SHA256_CMD=(shasum -a 256)
else
    echo "error: no SHA-256 tool found (need sha256sum, sha256, or shasum)" >&2
    exit 1
fi

# Releasing from a dirty tree risks shipping uncommitted changes; the flag is
# an explicit escape hatch for CI-style flows that stage files first.
if [ "$ALLOW_DIRTY" -eq 0 ] && [ -n "$(git status --porcelain)" ]; then
    echo "error: working tree is dirty — commit or stash changes first (or pass --allow-dirty)" >&2
    exit 1
fi

# Host-target detection mirrors scripts/install.sh. (Cross-compiling other
# targets is out of scope for this script.) Both Linux hosts map to the glibc
# triple — the Linux release tarball is a glibc build pinned to a 2.28 floor
# (see below), on x86_64 AND aarch64. A Darwin-arm64 host builds BOTH darwin
# tarballs in one pass: native aarch64-apple-darwin plus a cross-built
# x86_64-apple-darwin (Apple's clang targeting x86_64 from an arm64 host is
# first-class and shares the single Xcode SDK both triples need — no extra SDK
# install). A FreeBSD amd64 host builds the native x86_64-unknown-freebsd
# tarball (base-system clang/ld, not glibc). Each host builds its own arch's
# tarball; the CI release workflow pairs an x86_64 runner with an arm64 one so
# both Linux tarballs are produced natively.
# NOTE: FreeBSD's `uname -m` is `amd64`, not `x86_64`.
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) TARGET="x86_64-unknown-linux-gnu"; HOST_TARGETS=("$TARGET") ;;
    Linux-aarch64) TARGET="aarch64-unknown-linux-gnu"; HOST_TARGETS=("$TARGET") ;;
    FreeBSD-amd64) TARGET="x86_64-unknown-freebsd"; HOST_TARGETS=("$TARGET") ;;
    Darwin-arm64)
        # The host tarball plus the cross-built x86_64 one; see the build branch.
        TARGET="aarch64-apple-darwin"
        HOST_TARGETS=("aarch64-apple-darwin" "x86_64-apple-darwin")
        ;;
    *)
        echo "error: unsupported platform: $(uname -s) $(uname -m)" >&2
        echo "error: ${VERSION} ships Linux x86_64 + arm64 (glibc 2.28+), macOS arm64, macOS x86_64, and FreeBSD x86_64" >&2
        echo "error: the macOS x86_64 tarball is cross-built on the Darwin-arm64 host" >&2
        exit 1
        ;;
esac

# Reject an --only this host cannot build BEFORE the first build starts: caught
# afterwards, a typo would surface as a failure following tens of minutes of dist
# building, and it would read like a build failure rather than a bad argument.
# `HOST_TARGETS` (host detection above) is the set this script can produce here;
# the per-branch `wants` gates below are what actually select the work.
for requested in ${ONLY[@]+"${ONLY[@]}"}; do
    known=0
    for host_target in "${HOST_TARGETS[@]}"; do
        [ "$requested" = "$host_target" ] && known=1
    done
    if [ "$known" -ne 1 ]; then
        echo "error: --only $requested is not buildable on this host ($(uname -s) $(uname -m)); this host builds: ${HOST_TARGETS[*]}" >&2
        exit 1
    fi
done

# Linux package arch tag for the .deb/.rpm filenames — the same spelling the
# tarballs use (x86_64 / aarch64), NOT Debian's control-file arch (amd64 /
# arm64, which build-deb.sh maps it to internally). Empty on the macOS target,
# where .deb/.rpm are not built; used both to gate that block and to name its
# artifacts.
case "$TARGET" in
    x86_64-unknown-linux-gnu) PKG_ARCH="x86_64" ;;
    aarch64-unknown-linux-gnu) PKG_ARCH="aarch64" ;;
    *) PKG_ARCH="" ;;
esac

# The release binaries (must match scripts/install.sh and the formula). The
# IM and ACP bridges are feature-gated (`im` / `acp`) and NOT built for
# release — release binaries ship only the daemon + TUI suite.
BINARIES=(choreographr choreo-tui)

# Build only the shipped binaries, from their two owning packages: the daemon
# (root package `choreographr`) and the TUI (the `choreo-tui` crate) are now
# SEPARATE packages (binary-split refactor), so a single `-p choreographr` no
# longer produces the TUI binary — both packages must be selected explicitly.
# Neither package is choreo-gui (its dioxus/webkit2gtk stack is not shipped
# and must not be a build requirement of the release machine). The bridge
# binaries (`choreo-im`, `choreo-acp`) are required-features-gated and
# therefore skipped by this build. Features use PACKAGE-SCOPED syntax
# (`pkg/feature`) because two packages are selected: with multiple packages,
# bare feature names rely on cargo's ambiguity resolution (a name found in
# exactly one selected package), which silently changes meaning the moment
# the other package grows a same-named feature — explicit scoping is stable
# regardless. `choreographr/metrics,choreographr/blockchain` enable the
# Prometheus `/metrics` endpoint and the EVM/Substrate blockchain tools for
# the daemon — both are off by default so the published crates.io manifests
# stay lean (the metrics machinery and the optional `choreo-blockchain`
# crate, which pulls tokio/alloy/subxt into the binary). The `mcp` tool group,
# by contrast, is ON by default (the daemon's `default` and the root package's
# re-enabled feature): a plain `cargo build` ships it, so these explicit
# `--features` lists gain it automatically — no flag needed. It links the
# `choreo-mcp`/`rmcp`/`reqwest` tree and the sidecar tokio runtime. Measured on
# a local `cargo build --release -p choreographr` when the default flipped, the
# shipped daemon grew ~11 MB (50.9 MB → 61.9 MB, ~+21.7%) for that tree. The
# tarball build does NOT enable the `mimalloc` features: their rationale was
# musl's weaker default allocator, and the glibc build keeps glibc's system
# allocator (the same allocator the .deb/.rpm use). The features themselves
# remain available on the packages.
# The native PDF tools (pdf_classify / pdf_to_markdown) need no feature
# flag: `pdf-inspector` has been an unconditional dependency since 1.15.0
# replaced the RUSTSEC-2026-0187-vulnerable lopdf ^0.41 pin.

# ── Tarball build ────────────────────────────────────────────────────────────
# The Linux tarballs are glibc builds pinned to the 2.28 floor —
# x86_64-unknown-linux-gnu (built on the Linux-x86_64 host) and
# aarch64-unknown-linux-gnu (built on the Linux-aarch64 host; each host
# produces its own arch's tarball, and the CI workflow pairs an x86_64 runner
# with an arm64 one). 2.28 is the oldest glibc in a still-maintained distro
# (the RHEL 8 family), and glibc's forward compatibility means a binary linked
# at 2.28 runs on every newer glibc.
#
# `cargo-zigbuild` pins the floor with a version suffix on the target
# (`x86_64-unknown-linux-gnu.2.28` / `aarch64-unknown-linux-gnu.2.28`): zig cc
# compiles and links the C dependencies and the Rust code against that glibc's
# headers and stubs. The artifact directory stays the UNVERSIONED triple
# (`target/x86_64-unknown-linux-gnu/dist`), which is what TARBALL_JOBS and the
# .deb/.rpm packaging below consume. Running the build through cargo-zigbuild
# is also what makes cc-rs's full Rust triple (`<arch>-unknown-linux-gnu`) and
# `zig cc`'s target-query grammar agree — zig rejects the `unknown` vendor slot
# (`UnknownOperatingSystem`); cargo-zigbuild translates the triple for cc-rs and
# the linker. zlob is unaffected — its build.rs already maps the triple itself.
#
# The glibc floor (`GLIBC_FLOOR` above) is asserted per binary after the build
# (see `assert_glibc_floor` below): every Linux tarball must require no GLIBC
# symbol newer than the floor. The tarball build does NOT enable `mimalloc` (its
# rationale was musl's weaker allocator; glibc's system allocator is used
# instead). The macOS tarballs are built in the SAME pass on the Darwin-arm64
# host: native aarch64-apple-darwin plus a cross-built x86_64-apple-darwin
# (Apple builds keep the system allocator).
#
# The .deb/.rpm are derived from the SAME glibc-2.28 build artifacts as the
# Linux tarball (no separate host build), so the packages carry the same
# glibc floor instead of the CI runner's glibc.
# `--locked` on every release build is a supply-chain control: it makes the
# committed Cargo.lock authoritative, so a silent lockfile regeneration during
# a release can never pick up a freshly republished (potentially compromised)
# semver-compatible version like the 2026-08-20 arrayref@0.3.10 attack
# (RUSTSEC-2026-0260). The lockfile itself is also checked by
# scripts/check-supply-chain.sh (deny.toml bans) in the release workflow.
#
# The two darwin builds are separate cargo INVOCATIONS even though they share
# a feature set, because they do NOT share RUSTFLAGS (a single invocation with
# two --target triples gets one rustflags value for both) — and only the
# `--target` form is used for the native triple too, so the artifacts land in
# distinct keyed target/<triple>/dist dirs and the staging loop below is
# uniform across all shipped targets.
TARBALL_JOBS=()
if [ "$TARGET" = "x86_64-unknown-linux-gnu" ] && wants "$TARGET"; then
    echo "==> building release binaries (daemon + TUI packages)"
    # CPU floor: x86-64-v2 (SSE3/SSSE3/SSE4.1/SSE4.2/POPCNT/CMPXCHG16B) — the
    # level every AMD64 CPU since Intel Nehalem (2008) / AMD Bulldozer (2011)
    # implements, and the direction enterprise distros have moved (RHEL 10
    # baseline = v3, SLES 16 = v2; Debian/Arch/Fedora stay v1). RUSTFLAGS env,
    # NOT profile rustflags, because (a) profile rustflags ignore --target and
    # would poison cross builds (the build-android.sh lesson), and (b) env
    # rustflags override any user ~/.cargo/config.toml [build] rustflags (e.g.
    # a developer's target-cpu=native), so local and CI artifacts are
    # comparable. Future per-CPU-level artifacts (e.g. a v3 tarball) reuse this
    # exact mechanism with a different value.
    # The versioned target (`${TARGET}.${GLIBC_FLOOR}`) pins the glibc floor;
    # the artifacts land in the unversioned `target/${TARGET}/dist`.
    RUSTFLAGS="-C target-cpu=x86-64-v2" ./scripts/build-stable.sh zigbuild --locked --profile dist -p choreographr -p choreo-tui --target "${TARGET}.${GLIBC_FLOOR}" --features choreographr/metrics,choreographr/blockchain
    TARBALL_JOBS+=("$TARGET target/$TARGET/dist")
    # Expected, benign output of this link (once per binary): "warning: linker
    # stderr: ignoring deprecated linker optimization setting '1'"
    # (#[warn(linker_messages)]). rustc emits `-Wl,-O1` for every optimized
    # GNU-flavor link itself (GccLinker::optimize() in
    # rustc_codegen_ssa/src/back/linker.rs) — a GNU-ld output-optimization hint
    # that zig's bundled lld knows as deprecated and drops. It never appears on
    # `cargo -v`'s rustc line because rustc builds linker args internally at
    # link time (same as the relro args), which is why pinning it down needs a
    # spy-linker. Do NOT silence it with `-A linker_messages`: that hides real
    # linker warnings too.
elif [ "$TARGET" = "aarch64-unknown-linux-gnu" ] && wants "$TARGET"; then
    echo "==> building release binaries (daemon + TUI packages)"
    # aarch64 glibc: the SAME 2.28-floor story as x86_64, cross-built through
    # cargo-zigbuild the same way (zig cc compiles the C deps — ring, aws-lc-sys
    # — for the aarch64-linux target against glibc 2.28). NO target-cpu flag:
    # the generic aarch64 baseline already includes NEON (SIMD is mandatory in
    # AArch64), so there is no x86-style v1/v2/v3 tier split to aim at and the
    # target default is the correct, fleet-safe choice — the same reasoning as
    # the Darwin-arm64 arm below.
    ./scripts/build-stable.sh zigbuild --locked --profile dist -p choreographr -p choreo-tui --target "${TARGET}.${GLIBC_FLOOR}" --features choreographr/metrics,choreographr/blockchain
    TARBALL_JOBS+=("$TARGET target/$TARGET/dist")
elif [ "$TARGET" = "x86_64-unknown-freebsd" ] && wants "$TARGET"; then
    echo "==> building release binaries (daemon + TUI packages)"
    # FreeBSD: a NATIVE stable build via the base-system clang/ld — no glibc
    # (FreeBSD uses its own libc) and no mimalloc (its allocator is fine;
    # the release tarballs use the system allocator). Generic x86-64 CPU floor:
    # never target-cpu=native, so the tarball runs on every amd64 FreeBSD host. The
    # C deps (aws-lc-sys, ring, onig_sys, secp256k1-sys, zlob/zig) compile with
    # base clang — validated by `just check-freebsd` and a full link.
    RUSTFLAGS="-C target-cpu=x86-64" ./scripts/build-stable.sh build --locked --profile dist -p choreographr -p choreo-tui --target x86_64-unknown-freebsd --features choreographr/metrics,choreographr/blockchain
    TARBALL_JOBS+=("x86_64-unknown-freebsd target/x86_64-unknown-freebsd/dist")
else
    # Only the darwin branch can build MORE than one triple, so it is the only
    # branch where --only can select a subset of what the host would otherwise
    # produce — each tarball is its own cargo invocation with its own RUSTFLAGS,
    # so they are independent and can be built on separate CI runners.
    if wants aarch64-apple-darwin; then
        echo "==> building release binaries (daemon + TUI packages)"
        # Native aarch64: NO target-cpu flag — the aarch64-apple-darwin target
        # spec already defaults to apple-a14 (Apple-Silicon-tuned), and the
        # fleet is homogeneous by definition, so the target default is the right
        # answer here.
        ./scripts/build-stable.sh build --locked --profile dist -p choreographr -p choreo-tui --target aarch64-apple-darwin --features choreographr/metrics,choreographr/blockchain
        TARBALL_JOBS+=("aarch64-apple-darwin target/aarch64-apple-darwin/dist")
    fi

    if wants x86_64-apple-darwin; then
        # Cross x86_64: -C target-cpu=x86-64-v3 (AVX2/FMA). Unlike the aarch64
        # case, the x86_64-apple-darwin target defaults to GENERIC baseline
        # x86-64 (2003 SSE2), which undershoots the real fleet: the last
        # Intel-capable macOS (26 Tahoe) supports only 2019–2020 Intel Macs
        # (Coffee/Ice/Comet Lake + mac Pro 2019), every one of which implements
        # AVX2 — so v3 DESCRIBES the fleet rather than betting on it (contrast
        # the Linux glibc build's v2 floor over an open-ended Linux fleet). The fleet
        # can only shrink from here (macOS 27 is Apple-Silicon-only), so v3 can
        # never become too aggressive; Rosetta 2 emulates AVX2/FMA, so the
        # binary also stays valid if ever run translated on Apple Silicon. Same
        # env-RUSTFLAGS-not-profile-rustflags reasoning as the Linux glibc
        # branch above, and the same reason this build is its own cargo invocation:
        # rustflags differ per triple within one pass.
        echo "==> cross-building the macOS x86_64 tarball"
        # --toolchain stable is REQUIRED (not the default bare invocation): the
        # workspace default toolchain is NIGHTLY (rust-toolchain.toml), so a
        # bare `rustup target add` installs x86_64-apple-darwin std on nightly —
        # and then the build-stable.sh cross build (cargo +stable) fails with
        # E0463 "can't find crate for `core`" because STABLE has no std for that
        # target (seen in the 2026-09-16 release run). add --toolchain stable
        # (build-stable.sh resolves `stable`; this installs for the same
        # toolchain the build actually uses).
        rustup target add x86_64-apple-darwin --toolchain stable
        RUSTFLAGS="-C target-cpu=x86-64-v3" ./scripts/build-stable.sh build --locked --profile dist -p choreographr -p choreo-tui --target x86_64-apple-darwin --features choreographr/metrics,choreographr/blockchain
        TARBALL_JOBS+=("x86_64-apple-darwin target/x86_64-apple-darwin/dist")
    fi
fi

# Refuse to stage an EMPTY selection: the --only validation above already
# rejected anything this host cannot build, so an empty set means the `wants`
# gates and the host detection disagree — a bug in this script, not a bad
# argument. Failing here keeps it from emitting a SHA256SUMS over nothing.
[ "${#TARBALL_JOBS[@]}" -gt 0 ] || { echo "error: no tarball selected for this host" >&2; exit 1; }

# Highest GLIBC_<version> symbol version a binary requires (empty when the
# binary requires none). The `Name: GLIBC_...` lines live in the version-info
# section; sed captures the numeric version after `GLIBC_`.
glibc_max_required() {
    readelf -W --version-info --dyn-syms "$1" \
        | sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\).*/\1/p' \
        | sort -V | tail -n1
}

# Assert a Linux binary's highest required GLIBC symbol version is at or below
# $GLIBC_FLOOR. `sort -V` compares the version components numerically, so e.g.
# 2.2.5 sorts below 2.28. Empty output means no GLIBC requirement at all — not a
# glibc binary, so fail rather than pass it silently.
assert_glibc_floor() {
    local bin="$1"
    command -v readelf >/dev/null 2>&1 || {
        echo "error: readelf not found — needed to verify the glibc floor of $bin (install binutils)" >&2
        exit 1
    }
    local max
    max="$(glibc_max_required "$bin")"
    if [ -z "$max" ]; then
        echo "error: $bin requires no GLIBC symbols — expected a dynamically linked glibc >= $GLIBC_FLOOR binary" >&2
        exit 1
    fi
    local highest
    highest="$(printf '%s\n%s\n' "$max" "$GLIBC_FLOOR" | sort -V | tail -n1)"
    if [ "$highest" != "$GLIBC_FLOOR" ]; then
        echo "error: $bin requires GLIBC_$max, above the $GLIBC_FLOOR floor" >&2
        exit 1
    fi
}

# Stage each tarball: the shipped binaries plus the service files (systemd
# unit, launchd agent, FreeBSD rc.d script), all at the top level of the
# archive (no bin/ prefix) so install.sh and the Homebrew formula can reference
# them directly. tar preserves exec bits.
# Every entry of TARBALL_JOBS (“triple bindir”) MUST produce a tarball — the
# hard-fail below fires on a missing binary BEFORE the SHA256SUMS step, so a
# half-successful pass can never emit an incomplete checksum file (with two
# darwin tarballs in one run, a skipped x86_64 cross build must abort, not
# silently checksum only the arm64 one).
mkdir -p dist
STAGE=""
trap 'rm -rf "$STAGE"' EXIT
TARBALL=""
for job in "${TARBALL_JOBS[@]}"; do
    triple="${job%% *}"
    bindir="${job#* }"
    STAGE="$(mktemp -d)"
    for b in "${BINARIES[@]}"; do
        [ -x "$bindir/$b" ] || {
            echo "error: missing $bindir/$b — build did not produce $triple's binary set" >&2
            exit 1
        }
        install -m 0755 "$bindir/$b" "$STAGE/$b"
    done
    # Assert the glibc floor on every Linux (glibc) tarball's binaries; darwin
    # and FreeBSD triples carry their own libc and are not checked.
    case "$triple" in
        *-linux-gnu)
            for b in "${BINARIES[@]}"; do
                assert_glibc_floor "$STAGE/$b"
            done
            ;;
    esac
    install -m 0644 packaging/choreographr.service "$STAGE/choreographr.service"
    install -m 0644 packaging/com.choreographr.daemon.plist "$STAGE/com.choreographr.daemon.plist"
    install -m 0755 packaging/choreographr.rc "$STAGE/choreographr.rc"

    TARBALL="dist/choreographr-${VERSION}-${triple}.tar.gz"
    tar czf "$TARBALL" -C "$STAGE" \
        "${BINARIES[@]}" choreographr.service com.choreographr.daemon.plist choreographr.rc
    rm -rf "$STAGE"
    STAGE=""
done

# ── .deb/.rpm build (same glibc-2.28 artifacts as the tarball) ───────────────
# The .deb/.rpm are derived from the SAME glibc-2.28 build artifacts the Linux
# tarball is staged from (`target/<TARGET>/dist`): no separate host build, so
# the packages carry the same 2.28 glibc floor instead of the CI runner's glibc
# (2.39 on ubuntu-24.04). The tarball build does NOT enable `mimalloc`;
# glibc's system allocator is used (see the tarball-build comment above). (On
# macOS this step is skipped — dpkg/rpmbuild are not present.) The block runs
# on EITHER Linux host: build-deb.sh/build-rpm.sh detect the host arch and name
# the artifacts accordingly (x86_64 / aarch64), so a native arm64 box produces
# the arm64 .deb/.rpm the same way.
if [ -n "$PKG_ARCH" ]; then
    # .deb/.rpm are best-effort: skip with a warning when the toolchain is
    # absent so a Linux release can still proceed without dpkg/rpmbuild
    # installed. The whole block is gated on the Linux package arch because
    # .deb/.rpm are Linux-only artifacts — on the macOS build these checks
    # would otherwise print irrelevant "dpkg-deb/rpmbuild not found" warnings
    # (seen for real in the 2026-08-31 workflow_dispatch macOS job).
    if command -v dpkg-deb >/dev/null 2>&1; then
        "$REPO_ROOT/scripts/build-deb.sh" "$REPO_ROOT/target/$TARGET/dist"
    else
        echo "warning: dpkg-deb not found — skipping .deb (install with: pacman -S dpkg)" >&2
    fi
    if command -v rpmbuild >/dev/null 2>&1; then
        "$REPO_ROOT/scripts/build-rpm.sh" "$REPO_ROOT/target/$TARGET/dist"
    else
        echo "warning: rpmbuild not found — skipping .rpm (install with: pacman -S rpm-tools)" >&2
    fi
fi

# ── Checksums over EVERY artifact for this version ──────────────────────────
# SHA256SUMS ships beside the tarball (install.sh verifies against this file).
# It covers every `choreographr-${VERSION}-*` file already in dist/: every
# tarball this pass built (on the macOS host: BOTH the native arm64 and the
# cross-built x86_64 tarballs), the .deb/.rpm just built above, and any
# other-arch tarball an operator staged into dist/ before upload (the CI
# release job builds x86_64 and arm64 on separate runners and merges their
# artifacts, so the combined file spans both). Regenerating
# here, after the .deb/.rpm
# step and from the glob rather than the single host tarball, means a combined
# file is produced and `--upload` never clobbers it with a single-host one.
( cd dist && "${SHA256_CMD[@]}" choreographr-${VERSION}-* > SHA256SUMS )

echo
echo "==> artifacts in dist/:"
ls -lh dist/

# Assemble the artifact list the same way for printing and uploading: every
# tarball present in dist/ for this version (the host's plus any staged
# other-arch tarballs), the checksum file, then the .deb/.rpm when built. The
# glob always matches at least the host tarball just created, so it needs no
# nullglob guard under `set -u`. The .deb/.rpm are named for THIS host's
# package arch (PKG_ARCH is empty on macOS, where neither exists).
GH_ARTIFACTS=("dist/SHA256SUMS")
for tarball in dist/choreographr-${VERSION}-*.tar.gz; do
    GH_ARTIFACTS+=("$tarball")
done
[ -f "dist/choreographr-${VERSION}-${PKG_ARCH}.deb" ] && GH_ARTIFACTS+=("dist/choreographr-${VERSION}-${PKG_ARCH}.deb")
[ -f "dist/choreographr-${VERSION}-${PKG_ARCH}.rpm" ] && GH_ARTIFACTS+=("dist/choreographr-${VERSION}-${PKG_ARCH}.rpm")

echo
echo "==> validate before uploading:"
echo "    scripts/smoke-test.sh ${TARBALL}"
echo
echo "==> release command (run manually, or re-run this script with --upload):"
echo "    scripts/release-notes.sh ${VERSION} > /tmp/release-notes.md"
echo "    gh release create v${VERSION} ${GH_ARTIFACTS[*]} --title \"choreographr ${VERSION}\" --notes-file /tmp/release-notes.md"
echo
echo "==> post-publish checklist:"
echo "  - Homebrew: bump packaging/homebrew/choreographr.rb (version, urls,"
echo "    shasum -a 256) and push to the choreographr/homebrew-choreographr tap"
echo "  - AUR: bump pkgver in packaging/aur/PKGBUILD + regenerate .SRCINFO"
echo "    (makepkg --printsrcinfo > .SRCINFO)"
echo "  - crates.io: cargo release (version bump + tag + publish of the 13"
echo "    publish-set members in dependency order) runs BEFORE this script;"
echo "    the metrics and blockchain tools are feature-gated and off by default"
echo "    on crates.io — release binaries build them via"
echo "    --features metrics,blockchain)"
echo "  - choreographr.com: publish scripts/install.sh and add download"
echo "    redirects for v${VERSION}"

if [ "$UPLOAD" -eq 1 ]; then
    command -v gh >/dev/null 2>&1 || {
        echo "error: gh not found — install it (e.g. pacman -S github-cli)" >&2
        exit 1
    }
    echo
    echo "==> uploading release v${VERSION}"
    # Release notes are generated from the commit messages (git-cliff), matching
    # the CI release job — never the GitHub auto-generated notes.
    NOTES="$(mktemp)"
    ./scripts/release-notes.sh "${VERSION}" > "$NOTES"
    gh release create "v${VERSION}" "${GH_ARTIFACTS[@]}" \
        --title "choreographr ${VERSION}" --notes-file "$NOTES"
    rm -f "$NOTES"
    echo "==> upload complete"
fi
