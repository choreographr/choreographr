#!/usr/bin/env bash
# build-deb.sh — builds the single "fat" .deb containing the release
# binaries plus the systemd user unit.
#
# Usage: build-deb.sh [bindir]
#   bindir defaults to the release pipeline's glibc-2.28 artifact dir
#   (target/<host-triple>/dist, via scripts/lib/release-bindir.sh) and falls
#   back to target/dist for a plain host `cargo build --profile dist`.
#   scripts/release.sh passes the directory explicitly so the .deb carries the
#   same binaries and glibc floor as the Linux tarball.
#
# Prerequisites:
#   - dist-profile artifacts in the bindir — produced by scripts/release.sh
#     (glibc 2.28 build at target/<TARGET>/dist) or, for the standalone
#     default, `./scripts/build-stable.sh zigbuild --profile dist ...` staging
#     into target/dist (binaries: choreographr choreo-tui)
#   - packaging/choreographr.service
#   - dpkg-deb (install on Arch with: pacman -S dpkg)
#
# No postinst: the daemon is a user service, installed but never auto-enabled.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$REPO_ROOT/scripts/lib/release-bindir.sh"
if [ "$#" -gt 1 ]; then
    echo "usage: $0 [bindir]" >&2
    exit 1
fi
BINDIR="${1:-$(release_bindir "$REPO_ROOT")}"
# Single source of truth for the version: the workspace manifest.
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n1)"
[ -n "$VERSION" ] || { echo "error: could not read version from Cargo.toml" >&2; exit 1; }

BINARIES=(choreographr choreo-tui)

# Host arch → the two arch spellings this package needs. DEB_ARCH is Debian's
# control-file tag (amd64/arm64); PKG_ARCH is the filename tag, matching the
# tarballs (x86_64/aarch64). Only x86_64 and aarch64 hosts are supported — the
# same set release.sh builds for — so anything else fails loudly here rather
# than producing a mislabelled package.
case "$(uname -m)" in
    x86_64)  DEB_ARCH="amd64"; PKG_ARCH="x86_64" ;;
    aarch64|arm64) DEB_ARCH="arm64"; PKG_ARCH="aarch64" ;;
    *)
        echo "error: unsupported host arch for .deb: $(uname -m) (need x86_64 or aarch64)" >&2
        exit 1
        ;;
esac

command -v dpkg-deb >/dev/null 2>&1 || {
    echo "error: dpkg-deb not found — install it with: pacman -S dpkg" >&2
    exit 1
}

# Fail fast on missing inputs so we never ship a half-built package.
for b in "${BINARIES[@]}"; do
    [ -x "$BINDIR/$b" ] || {
        echo "error: missing $BINDIR/$b — run the release pipeline first (scripts/release.sh) or build the glibc artifacts into that directory" >&2
        exit 1
    }
done
[ -f "$REPO_ROOT/packaging/choreographr.service" ] || {
    echo "error: missing $REPO_ROOT/packaging/choreographr.service" >&2
    exit 1
}

# Stage the Debian layout in a throwaway root, then let dpkg-deb archive it.
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/usr/bin" "$STAGE/usr/lib/systemd/user" "$STAGE/DEBIAN"
for b in "${BINARIES[@]}"; do
    install -m 0755 "$BINDIR/$b" "$STAGE/usr/bin/$b"
done
install -m 0644 "$REPO_ROOT/packaging/choreographr.service" \
    "$STAGE/usr/lib/systemd/user/choreographr.service"

# The binaries are dynamically linked against glibc 2.28 (the release tarball's
# floor) and libgcc_s, so declare those runtime dependencies. The set is kept
# honest by scripts/smoke-test.sh, which FAILS on a NEEDED entry outside
# {libc.so.6, libgcc_s.so.1, libm.so.6, libdl.so.2, libpthread.so.0, librt.so.1}
# — add a package here before a new library can reach the binary. No postinst —
# the user starts the daemon themselves (installed, never auto-enabled policy).
cat > "$STAGE/DEBIAN/control" <<EOF
Package: choreographr
Version: $VERSION
Architecture: $DEB_ARCH
Maintainer: Choreographr Maintainers <maintainers@choreographr.com>
Depends: libc6 (>= 2.28), libgcc-s1
Section: utils
Priority: optional
Description: Agentic coding assistant — daemon, TUI, and bridges
 Prebuilt $VERSION binaries for the Choreographr daemon and its clients, plus the
 systemd user unit. The unit is installed but never auto-enabled; start the
 daemon with: systemctl --user enable --now choreographr
EOF

mkdir -p "$REPO_ROOT/dist"
# -Zxz: force xz members — NOT dpkg-deb's default. dpkg >= 1.22 defaults to
# zstd, but this package targets old-dpkg distros (the same old-CPU floor the
# build targets — Ubuntu 22.04's dpkg 1.21.1 has no zstd support), which fail
# with "could not locate member control.tar{xz,lzma,}" on a zstd package.
# xz is universally supported; the assertion below guards the choice so a
# future dpkg default flip fails here, not at install time.
DEB="$REPO_ROOT/dist/choreographr-${VERSION}-${PKG_ARCH}.deb"
# --root-owner-group stamps the archive files as root:root regardless of who
# builds, so the .deb is byte-stable across builders.
dpkg-deb --build --root-owner-group -Zxz "$STAGE" "$DEB"

# The archive members must be exactly the xz flavor (see the -Zxz comment).
MEMBERS="$(ar t "$DEB")"
if [ "$MEMBERS" != "$(printf 'debian-binary\ncontrol.tar.xz\ndata.tar.xz')" ]; then
    echo "error: $DEB archive members are not the compat-safe xz set, found:" >&2
    echo "$MEMBERS" >&2
    exit 1
fi
echo "==> members ok: debian-binary + control.tar.xz + data.tar.xz (no zstd)"

echo "built dist/choreographr-${VERSION}-${PKG_ARCH}.deb"
