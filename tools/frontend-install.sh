#!/usr/bin/env sh
# Install the frontend packages (npm ci) unless the last successful
# install was made from these manifests on this Node. The Makefile's
# frontend targets call it in the dev container.
#
# The record is a hash, not a file time: a git checkout changes times
# and leaves content alone. It is removed before npm ci starts and
# written after npm ci succeeds, so an install that fails at any point
# leaves no record. It says what was installed, not that node_modules
# is still whole: after editing or deleting packages by hand, remove
# node_modules (make clean).
#
# The check and the install run under a lock on the frontend directory,
# so a second caller waits for the first and then finds its record.
#
#   tools/frontend-install.sh
set -eu
cd "$(dirname "$0")/../frontend"
exec 9<.
flock 9
want="$(cat package.json package-lock.json | sha256sum | cut -d' ' -f1) node $(node --version)"
stamp=node_modules/.zenith-install
if [ -f "$stamp" ] && [ "$(cat "$stamp")" = "$want" ]; then
  echo "frontend packages: current for this lockfile on node $(node --version)"
  exit 0
fi
rm -f "$stamp"
npm ci
printf '%s\n' "$want" > "$stamp"
