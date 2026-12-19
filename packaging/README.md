# Packaging

This directory holds the packaging assets for Choreographr releases. The
release scripts that consume them live in [`../scripts`](../scripts), and the
end-to-end release runbook is [`../RELEASE.md`](../RELEASE.md).

All service files follow one policy, stated up front so no installer, package
post-install hook, or release script ever gets clever:

> **Installed, never auto-enabled.**

## Policy: installed, never auto-enabled

The daemon is a *user* service. It needs accounts and API keys configured
before it can do anything useful, and running a background agent is a personal
choice — so no package manager script, installer, or release tool ever enables
it. Every installer:

1. places the unit/agent in the user's own config area —
   `~/.config/systemd/user/` (Linux) or `~/Library/LaunchAgents/` (macOS) — or,
   on FreeBSD, stages the `rc.d` script next to the binaries for a root install
   under `/usr/local/etc/rc.d/` — and
2. prints the exact one-liner to opt in:

```bash
systemctl --user enable --now choreographr                                       # Linux (systemd)
launchctl load ~/Library/LaunchAgents/com.choreographr.daemon.plist              # macOS (launchd)
sudo service choreographr start                                                  # FreeBSD (rc.d; after installing the script)
```

Consequences: no `%post`/`%preun` in the RPM spec, no `postinst` in the .deb,
no `systemctl enable` in `scripts/install.sh`, and no `RunAtLoad` surprises —
the launchd agent ships with `RunAtLoad`/`KeepAlive` true so it *behaves*
correctly once the user loads it, but loading is always the user's action.

## Assets

| Asset | What it is | Where it is published |
|---|---|---|
| `choreographr.service` | systemd **user** unit (runs `~/.local/bin/choreographr`, `Restart=on-failure`) | inside the release tarball, the desktop `.deb`, and the `.rpm`; installed by `scripts/install.sh`. NOT in the Termux `.deb` — there is no systemd on Android |
| `com.choreographr.daemon.plist` | launchd agent for **non-Homebrew** macOS installs (logs to `/tmp/choreographr.log`) | inside the release tarball; installed by `scripts/install.sh`. Homebrew installs use the formula's `service do` block instead |
| `choreographr.rc` | FreeBSD `rc.d` script (runs the daemon as an unprivileged `choreographr` user with `--base-dir /var/db/choreographr`) | inside the release tarball; staged by `scripts/install.sh` for a root system install |
| `homebrew/choreographr.rb` | Homebrew formula — prebuilt tarball variant, no build toolchain | the `choreographr/homebrew-choreographr` tap |
| `aur/PKGBUILD` + `aur/.SRCINFO` | Arch package `choreographr-bin` (prebuilt; no extra `depends=` because glibc is in Arch's base — the binaries are dynamically linked against glibc >= 2.28) | the AUR |
| `rpm/choreographr.spec` | RPM spec for the fat package (shipped binaries + systemd unit) | consumed by `scripts/build-rpm.sh`; the resulting `.rpm` ships in the GitHub release |

**Termux `.deb` — no tracked asset.** The Termux package's control file is
generated inline by `scripts/build-deb-termux.sh` because it shares nothing
with the desktop package: package `choreographr` with `Architecture: aarch64`
(Termux's tag — NOT Debian's `arm64`), files at
`./data/data/com.termux/files/usr/bin/<name>` — Termux's dpkg installs
against `/` (an app cannot chroot), so the package must carry the real
on-device path of the fixed `$PREFIX`, exactly as upstream Termux packages
do; a `./bin/` layout makes dpkg try to write `/bin` at the read-only device
root (on-device failure, 2026-09-02). No `Depends:` (the binaries are static
bionic executables linking only Android system libs), and no maintainer
scripts or conffiles — Termux has
no root (dpkg runs as the app uid) and nothing to configure; runtime state
lives in `~/.local/share/choreographr/`, unpackaged. The archive is forced to
xz compression (`-Zxz`): Termux's dpkg build has no zstd support, while
`dpkg-deb` on the ubuntu runners defaults to zstd since 1.22 — a zstd package
fails on-device with `could not locate member control.tar{xz,lzma,}`. The
"installed, never
auto-enabled" policy above degenerates to "never auto-enabled" here: there is
no init system on Android, so the user starts `choreographr` themselves inside
the Termux session.

## Release tarball

`scripts/release.sh` packs the shipped binaries — `choreographr choreo-tui`
— plus the service files (systemd unit, launchd agent, FreeBSD `rc.d` script)
into
`dist/choreographr-<version>-<target>.tar.gz`, with the binaries at the **top
level** of the archive (no `bin/` prefix) and their exec bits preserved. The
Linux tarballs are **glibc 2.28** builds (`x86_64-unknown-linux-gnu` and
`aarch64-unknown-linux-gnu`, built with cargo-zigbuild pinned to that floor and
using glibc's system allocator), so each serves its arch of general Linux —
including the AUR `choreographr-bin` package — on any host with glibc >= 2.28
(the RHEL 8 / AlmaLinux 8 / Rocky 8 family and every newer distro); musl-based
systems such as Alpine are not served by the prebuilt tarball;
the macOS tarballs are the native `aarch64-apple-darwin` build and a
cross-built `x86_64-apple-darwin` one; the FreeBSD tarball is the native
`x86_64-unknown-freebsd` build (base-system clang/ld). The
tarballs are published to the GitHub release
(`https://github.com/choreographr/choreographr/releases`) and mirrored at
`https://choreographr.com/download/<version>/`, where a `SHA256SUMS` file sits
beside it for `scripts/install.sh`.

`choreo-mcp` is a **library-only crate** (an MCP client used by the daemon) —
it has no `[[bin]]` target and is **not** shipped as a binary in the tarball
or in any package (.deb/.rpm/Homebrew/AUR).

## Bumping for a release

`scripts/release.sh` automates the mechanical work — version read from the
root `Cargo.toml`, release build, tarball, `SHA256SUMS`, optional
`.deb`/`.rpm`, and prints the `gh release create` command plus the manual
bump checklist. The manual steps that must stay in lockstep:

- **Homebrew** — run `scripts/update-homebrew-tap.sh` (dry-run) then
  `scripts/update-homebrew-tap.sh --push` from the Linux box: it reads the
  version from `Cargo.toml`, recomputes both `sha256` digests from the `dist/`
  tarballs (no re-download), rewrites `homebrew/choreographr.rb` (version,
  both `url` lines, both digests), and commits + pushes to the tap repo. The
  manual fallback: bump `version`, both `url` lines, and both `sha256` values
  (recompute each digest with `shasum -a 256 <downloaded>.tar.gz`) in
  `homebrew/choreographr.rb`, then push to the tap repo.
- **AUR** — bump `pkgver` in `aur/PKGBUILD`, reset `pkgrel` to 1, update
  `source_<arch>` URLs and `sha256sums_<arch>` (both arches), then regenerate
  `aur/.SRCINFO`: `makepkg --printsrcinfo > .SRCINFO`.
- **crates.io** — `cargo release publish` for the publish-set members in
  dependency order. Prometheus metrics and the blockchain tools are
  feature-gated and **off by default** on crates.io; the native PDF tools are
  unconditional (`pdf-inspector` is a plain registry dependency). Release
  binaries build the optional features via
  `scripts/release.sh --features metrics,blockchain`.
- **choreographr.com** — publish `scripts/install.sh` and add download
  redirects for the new version.

## Notes

- **Linux ships two arches (x86_64 + aarch64).** Both Linux tarballs are
  glibc 2.28 builds, and the desktop `.deb`/`.rpm` are derived from the same
  glibc-2.28 build as that arch's tarball rather than a separate host build
  (each arch is built on its own host). `scripts/build-deb.sh`/`build-rpm.sh`
  detect the host arch
  (`uname -m`) and tag accordingly: the `.deb` control field uses Debian's
  spelling (`amd64`/`arm64`) while the filename uses the tarball spelling
  (`x86_64`/`aarch64`), and the RPM spec's `Version`/`BuildArch` come from the
  `pkg_version`/`pkg_arch` macros the build script passes (the version read
  from `Cargo.toml`, so the shipped package can't carry a stale version). In CI
  each arch is built on its own
  runner — `linux-x86_64` on `ubuntu-latest`, `linux-arm64` on the native
  `ubuntu-24.04-arm` runner (whose smoke tests execute the arm64 binaries on
  real arm64 hardware, no qemu).
- **`.deb` archives are xz-compressed.** `dpkg-deb` ≥ 1.22 defaults to zstd
  members, but both deb flavors must install on dpkg builds without zstd: the
  desktop `.deb` targets old-dpkg distros (Ubuntu 22.04's dpkg 1.21.1), and
  Termux's dpkg has no zstd at all. Both build scripts pass `-Zxz` and assert
  the `debian-binary + control.tar.xz + data.tar.xz` member set.
- **Binaries are stripped.** The workspace `[profile.dist]` — the shipped-artifact
  profile every release-pipeline build selects with `--profile dist` — sets
  `strip = "symbols"` (root `Cargo.toml`, where the fat-LTO + single-codegen-unit
  tuning and why it lives there instead of `[profile.release]` are documented),
  so the tarball, `.deb`, and `.rpm` all ship stripped binaries (~22% smaller).
  Panic
  `file:line` locations survive (compiled-in
  constants); only `RUST_BACKTRACE=1` symbolization is lost. `panic = "abort"`
  is deliberately NOT set (the daemon catches request-worker panics with
  `catch_unwind`). The RPM spec's `__os_install_post %{nil}` stays so brp
  never re-processes the already-stripped binaries.
- The `-bin` suffix in `choreographr-bin` is an Arch convention **required**
  for prebuilt packages; the plain name is reserved for a source package. A
  future source `choreographr` package with `makedepends=(zig)` is a planned
  option.
- The launchd plist hardcodes `/opt/homebrew/bin/choreographr` (the Homebrew
  layout). Non-Homebrew installs that place binaries elsewhere must edit
  `ProgramArguments` before loading — `scripts/install.sh` prints a reminder
  when it installs the agent.
