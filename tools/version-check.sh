#!/usr/bin/env sh
# The declared version lives in one place, the workspace Cargo.toml;
# the frontend package and the two lockfiles, which record it too, must
# match it, and a release tag must match them all. Exit 1 with the
# mismatch named.
#
#   tools/version-check.sh            # Cargo.toml vs package.json and the lockfiles
#   tools/version-check.sh v0.2.0     # ...and vs a tag (v0.2.0-rc1 proves 0.2.0)
#
# This is also the one rule for what a release tag may be: "v" and a
# Semantic Versioning 2.0.0 version, vX.Y.Z or vX.Y.Z-<pre-release>.
# The pre-release part is dot-separated identifiers of letters, digits
# and hyphens, none empty, and an all-digit identifier has no leading
# zero (rc1, rc.1 and rc-1 pass; 01 and rc..1 do not). Build metadata
# (+...) is refused: the tag is also an image tag, which cannot hold "+".
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)

if [ "${1:-}" != "" ]; then
  num='(0|[1-9][0-9]*)'
  ident='(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
  nl='
'
  case $1 in
    *"$nl"*) valid=no ;;
    *) if printf '%s\n' "$1" | grep -Eqx "v$num\.$num\.$num(-$ident(\.$ident)*)?"; then
         valid=yes
       else
         valid=no
       fi ;;
  esac
  [ "$valid" = yes ] || {
    echo "tag '$1' is not vX.Y.Z or vX.Y.Z-<pre-release> (Semantic Versioning 2.0.0)"; exit 1; }
fi

cargo_v=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$here/Cargo.toml" | head -1)
npm_v=$(sed -n 's/^  "version": "\([^"]*\)",/\1/p' "$here/frontend/package.json" | head -1)
[ -n "$cargo_v" ] || { echo "no workspace version in Cargo.toml"; exit 1; }
[ "$cargo_v" = "$npm_v" ] || {
  echo "version mismatch: Cargo.toml $cargo_v, frontend/package.json $npm_v"; exit 1; }
# Each lockfile records the version of the package it locks. The locked
# builds refuse a Cargo.lock that is behind (cargo --locked), and nothing
# else reads package-lock.json's copy, so both are compared here.
cargo_lock_v=$(awk '$0 == "name = \"zenith\"" { getline; gsub(/^version = "|"$/, ""); print; exit }' "$here/Cargo.lock")
[ "$cargo_v" = "$cargo_lock_v" ] || {
  echo "version mismatch: Cargo.toml $cargo_v, Cargo.lock ${cargo_lock_v:-none} (cargo update --workspace)"; exit 1; }
npm_lock_v=$(sed -n 's/^\(  \|      \)"version": "\([^"]*\)",/\2/p' "$here/frontend/package-lock.json" | head -2 | sort -u | paste -s -d ' ' -)
[ "$npm_v" = "$npm_lock_v" ] || {
  echo "version mismatch: frontend/package.json $npm_v, frontend/package-lock.json ${npm_lock_v:-none} (npm install --package-lock-only)"; exit 1; }
if [ "${1:-}" != "" ]; then
  tag_v=${1#v}
  tag_v=${tag_v%%-*}   # a pre-release tag (v0.2.0-rc1) proves its base version
  [ "$cargo_v" = "$tag_v" ] || {
    echo "version mismatch: tag $1 but the code declares $cargo_v"; exit 1; }
fi
echo "version $cargo_v"
