#!/usr/bin/env sh
# The declared version lives in one place, the workspace Cargo.toml.
# frontend/package.json must match it, as must the two places
# frontend/package-lock.json records it, which nothing else reads
# (npm ci installs from a lockfile whose own version is behind). A
# release tag must match them all. Exit 1 with the mismatch named.
#
#   tools/version-check.sh            # Cargo.toml vs the frontend package
#   tools/version-check.sh v0.2.0     # ...and vs a tag (v0.2.0-rc1 proves 0.2.0)
#
# Cargo.lock records the version too and is not read here: the locked
# builds are its check (cargo --locked refuses a lockfile that is
# behind its manifest), so a test run, an image build or a release
# rehearsal fails on it.
#
# This is also the one rule for what a release tag may be: "v" and a
# Semantic Versioning 2.0.0 version, vX.Y.Z or vX.Y.Z-<pre-release>, of
# at most 128 characters. The pre-release part is dot-separated
# identifiers of letters, digits and hyphens, none empty, and an
# all-digit identifier has no leading zero (rc1, rc.1 and rc-1 pass; 01
# and rc..1 do not). Build metadata (+...) is refused and the length is
# capped because the tag is also an image tag, which holds neither "+"
# nor more than 128 characters.
#
# Needs jq, for the two JSON files.
set -eu
LC_ALL=C
export LC_ALL
here=$(cd "$(dirname "$0")/.." && pwd)

[ $# -le 1 ] || {
  echo "version-check.sh takes one tag at most, not $# arguments"; exit 1; }

if [ "${1:-}" != "" ]; then
  [ "${#1}" -le 128 ] || {
    echo "the tag is ${#1} characters; an image tag holds at most 128"; exit 1; }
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
    printf '%s\n' "tag '$1' is not vX.Y.Z or vX.Y.Z-<pre-release> (Semantic Versioning 2.0.0)"; exit 1; }
fi

command -v jq >/dev/null 2>&1 || { echo "version-check.sh needs jq"; exit 1; }

cargo_v=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$here/Cargo.toml" | head -1)
[ -n "$cargo_v" ] || { echo "no workspace version in Cargo.toml"; exit 1; }

# The comparisons are made inside jq, on the JSON values. Read into the
# shell first, a field holding "0.2.0\n" would lose its line feed and
# pass for 0.2.0. A missing field, or one that is not this string,
# fails; the values print as JSON, through printf since echo would
# turn the escape back into the character, so that it shows.
jq -e --arg v "$cargo_v" '.version == $v' "$here/frontend/package.json" >/dev/null 2>&1 || {
  got=$(jq -c '.version' "$here/frontend/package.json" 2>/dev/null) || got=unreadable
  printf '%s\n' "version mismatch: Cargo.toml \"$cargo_v\", frontend/package.json ${got:-unreadable}"; exit 1; }

# The lockfile's own version and its entry for the root package (the
# one keyed by the empty path), wherever in the file they stand.
jq -e --arg v "$cargo_v" '.version == $v and .packages[""].version == $v' \
  "$here/frontend/package-lock.json" >/dev/null 2>&1 || {
  got=$(jq -c '[.version, .packages[""].version]' "$here/frontend/package-lock.json" 2>/dev/null) || got=unreadable
  printf '%s\n' "version mismatch: Cargo.toml \"$cargo_v\", frontend/package-lock.json ${got:-unreadable} as its own and its root package's version (npm install --package-lock-only)"; exit 1; }

if [ "${1:-}" != "" ]; then
  tag_v=${1#v}
  tag_v=${tag_v%%-*}   # a pre-release tag (v0.2.0-rc1) proves its base version
  [ "$cargo_v" = "$tag_v" ] || {
    printf '%s\n' "version mismatch: tag $1 but the code declares $cargo_v"; exit 1; }
fi
echo "version $cargo_v"
