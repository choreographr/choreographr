#!/usr/bin/env bash
# build-rpm.sh — builds the single "fat" .rpm containing the release
# binaries plus the systemd user unit.
#
# Usage: build-rpm.sh [bindir]
#   bindir defaults to the release pipeline's glibc-2.28 artifact dir
#   (target/<host-triple>/dist, via scripts/lib/release-bindir.sh) and falls
#   back to target/dist for a plain host `cargo build --profile dist`.
#   scripts/release.sh passes the directory explicitly so the .rpm carries the
#   same binaries and glibc floor as the Linux tarball.
#
# Prerequisites:
#   - dist-profile artifacts in the bindir — produced by scripts/release.sh
#     (glibc 2.28 build at target/<TARGET>/dist) or, for the standalone
#     default, a glibc build staging into target/dist
#   - packaging/choreographr.service + packaging/rpm/choreographr.spec
#   - rpmbuild (install on Arch with: pacman -S rpm-tools)
#
# How it works (why): the spec (packaging/rpm/choreographr.spec) builds
# nothing — the binaries are prebuilt and staged here into a build root at the
# exact layout %files expects (/usr/bin/*, /usr/lib/systemd/user/...). We then
# point rpmbuild's --buildroot at that staging root so the spec's %files
# section picks up the staged files verbatim. __os_install_post is disabled so
# rpm's brp scripts don't re-process the prebuilt binaries — which are already
# stripped by the workspace [profile.dist] (inherited from [profile.release])
# strip = "symbols" setting.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$REPO_ROOT/scripts/lib/release-bindir.sh"
if [ "$#" -gt 1 ]; then
    echo "usage: $0 [bindir]" >&2
    exit 1
fi
BINDIR="${1:-$(release_bindir "$REPO_ROOT")}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/Cargo.toml" | head -n1)"
[ -n "$VERSION" ] || { echo "error: could not read version from Cargo.toml" >&2; exit 1; }

BINARIES=(choreographr choreo-tui)

# Host arch → the package arch tag, matching the tarballs (x86_64/aarch64).
# Passed to the spec as the `pkg_arch` macro (the spec's BuildArch uses it) so
# a native arm64 host builds an aarch64 .rpm instead of a mislabelled x86_64
# one. Only the two archs release.sh ships are supported.
case "$(uname -m)" in
    x86_64)  PKG_ARCH="x86_64" ;;
    aarch64|arm64) PKG_ARCH="aarch64" ;;
    *)
        echo "error: unsupported host arch for .rpm: $(uname -m) (need x86_64 or aarch64)" >&2
        exit 1
        ;;
esac

command -v rpmbuild >/dev/null 2>&1 || {
    echo "error: rpmbuild not found — install it with: pacman -S rpm-tools" >&2
    exit 1
}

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

# STAGE doubles as the rpm build root; TOPDIR is rpmbuild's private scratch
# tree (kept out of $HOME/rpmbuild so builds are hermetic and cleanable).
STAGE="$(mktemp -d)"
TOPDIR="$(mktemp -d)"
trap 'rm -rf "$STAGE" "$TOPDIR"' EXIT
mkdir -p "$STAGE/usr/bin" "$STAGE/usr/lib/systemd/user"
mkdir -p "$TOPDIR"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS,tmp}
for b in "${BINARIES[@]}"; do
    install -m 0755 "$BINDIR/$b" "$STAGE/usr/bin/$b"
done
install -m 0644 "$REPO_ROOT/packaging/choreographr.service" \
    "$STAGE/usr/lib/systemd/user/choreographr.service"

rpmbuild -bb \
    --buildroot "$STAGE" \
    --define "_topdir $TOPDIR" \
    --define "_tmppath $TOPDIR/tmp" \
    --define "__os_install_post %{nil}" \
    --define "pkg_arch $PKG_ARCH" \
    --define "pkg_version $VERSION" \
    "$REPO_ROOT/packaging/rpm/choreographr.spec"

mkdir -p "$REPO_ROOT/dist"
RPM="$(find "$TOPDIR/RPMS" -type f -name 'choreographr-*.rpm' | head -n1)"
[ -n "$RPM" ] || { echo "error: rpmbuild produced no .rpm" >&2; exit 1; }
install -m 0644 "$RPM" "$REPO_ROOT/dist/choreographr-${VERSION}-${PKG_ARCH}.rpm"
echo "built dist/choreographr-${VERSION}-${PKG_ARCH}.rpm"
