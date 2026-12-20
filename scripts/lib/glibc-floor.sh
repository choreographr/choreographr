#!/bin/bash
# Shared by scripts/release.sh and scripts/smoke-test.sh: the glibc floor the
# Linux release artifacts are pinned to, and the readelf scan that measures a
# binary against it.
#
# WHY A LIB: both callers need the same floor number and the same scan —
# release.sh asserts it on the binaries it is about to tar up, smoke-test.sh on
# the binaries an unpacked artifact actually contains. They were two copies of
# the same `readelf`/`sed`/`sort -V` pipeline plus two literals of the floor,
# and the pair would eventually have drifted.
#
# The floor is the oldest glibc in a still-maintained distro (the RHEL 8
# family). glibc is forward-compatible, so a binary linked at that version runs
# on every newer one. cargo-zigbuild pins it with a version suffix on its
# target (`<triple>.2.28` — see release.sh's build branches); the artifact
# directory stays the UNVERSIONED triple.
GLIBC_FLOOR="2.28"

# Highest GLIBC_<version> symbol version a binary requires, or empty when the
# binary requires none (i.e. it is not a glibc binary at all).
#
# The `Name: GLIBC_...` lines come from the version-needs section that
# `readelf --version-info` prints; the dynamic symbol table that `--dyn-syms`
# would add spells its versions `@GLIBC_...` on the symbol line instead, so it
# is not needed here. `sort -V` compares the version components numerically, so
# 2.2.5 sorts below 2.28 (a plain `sort` would rank it above).
glibc_max_required() {
    readelf -W --version-info "$1" \
        | sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\).*/\1/p' \
        | sort -V | tail -n1
}

# True when $1 (a version like 2.34) is ABOVE the floor. Takes the max version
# from glibc_max_required: the floor is the largest of the two versions, so a
# maximum at or below it means the candidate sorts no higher than the floor.
# Both callers are Linux-only paths, so GNU sort's -V is available.
glibc_above_floor() {
    [ "$(printf '%s\n%s\n' "$1" "$GLIBC_FLOOR" | sort -V | tail -n1)" != "$GLIBC_FLOOR" ]
}
