#!/bin/bash
# Shared by scripts/build-deb.sh and scripts/build-rpm.sh: pick the release
# artifact directory when the caller did not name one.
#
# WHY A LIB: the two packaging scripts take the same optional `bindir`
# argument and had the same hardcoded `target/dist` default, which stopped
# being where a Linux release build lands when scripts/release.sh moved to the
# glibc-2.28 + cargo-zigbuild flow (`target/<triple>/dist` — the versioned
# target suffix is stripped from the artifact path). `just package-deb` after
# `just release` then failed with "missing target/dist/choreographr".
#
# The preference order mirrors those two producers: the release pipeline's
# per-triple directory when it exists, else the plain host `cargo build
# --profile dist` directory. Both scripts still take an explicit bindir as
# their first argument, which wins over this entirely.
release_bindir() {
    local repo_root="$1"
    local triple=""
    case "$(uname -s)-$(uname -m)" in
        # The triples scripts/release.sh builds for (its host detection is the
        # same mapping). Anything else has no per-triple directory to look in.
        Linux-x86_64) triple="x86_64-unknown-linux-gnu" ;;
        Linux-aarch64) triple="aarch64-unknown-linux-gnu" ;;
    esac
    if [ -n "$triple" ] && [ -d "$repo_root/target/$triple/dist" ]; then
        printf '%s\n' "$repo_root/target/$triple/dist"
    else
        printf '%s\n' "$repo_root/target/dist"
    fi
}
