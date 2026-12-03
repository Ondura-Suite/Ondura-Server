#!/usr/bin/env bash
#
# Gives Debian packages a development version, for the dev suite of the APT repository:
#
#   dev-version.sh <build number> <commit> <package.deb>...
#
# 1.0.111-1 becomes 1.0.111+dev.<build>.g<commit>-1. That sorts after the release it was built on
# (1.0.111-1) and before the next release (1.0.112-1), and later builds sort after earlier ones,
# so apt updates a dev install in the right order. Each package is rewritten next to the original
# under its new file name; the original is removed.
set -euo pipefail

if [ "$#" -lt 3 ]; then
    echo "usage: dev-version.sh <build number> <commit> <package.deb>..." >&2
    exit 2
fi
build="$1"
commit="${2:0:7}"
shift 2
case "$build" in ''|*[!0-9]*) echo "dev-version: build number must be a number" >&2; exit 2 ;; esac

for deb in "$@"; do
    [ -f "$deb" ] || { echo "dev-version: $deb not found" >&2; exit 1; }
    dir=$(mktemp -d)
    chmod 0755 "$dir"   # the package root; mktemp makes it private
    dpkg-deb -R "$deb" "$dir"
    control="$dir/DEBIAN/control"
    old=$(sed -n 's/^Version:[[:space:]]*//p' "$control")
    if [[ "$old" == *-* ]]; then
        upstream="${old%-*}"
        revision="-${old##*-}"
    else
        upstream="$old"
        revision=""
    fi
    new="${upstream}+dev.${build}.g${commit}${revision}"
    sed -i "s/^Version:.*/Version: ${new}/" "$control"
    package=$(sed -n 's/^Package:[[:space:]]*//p' "$control")
    arch=$(sed -n 's/^Architecture:[[:space:]]*//p' "$control")
    out="$(dirname "$deb")/${package}_${new#*:}_${arch}.deb"
    dpkg-deb --root-owner-group -Zxz -b "$dir" "$out" >/dev/null
    rm -rf "$dir"
    [ "$out" -ef "$deb" ] || rm -f "$deb"
    echo "dev-version: $(basename "$deb") -> $(basename "$out")"
done
