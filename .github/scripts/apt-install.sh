#!/usr/bin/env bash
#
# Install apt packages on an Ubuntu runner or in a build container, bounding how long a
# stalling mirror can block the job.
#
# The runner images point apt at `mirror+file:/etc/apt/apt-mirrors.txt`, which
# lists azure.archive.ubuntu.com first and archive.ubuntu.com as the fallback.
# When the Azure mirror answers `Ign:` for every index, apt keeps retrying it
# instead of failing over, and emits nothing at all under `-qq`: the step hangs
# silently until the job timeout fires. See actions/runner-images#14594.
#
# Capping apt's retry and socket budget makes the fallback happen in seconds.
# The `timeout` wrapper is the backstop for anything that stalls regardless.
#
# Usage: .github/scripts/apt-install.sh <package>...
#
# Exit codes:
#   0 - packages installed
#   1 - no packages or index, the download failed twice, or the install failed

set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "ERROR: no packages given. Usage: apt-install.sh <package>..." >&2
  exit 1
fi

# Stop apt from spending minutes on an unresponsive mirror before it tries the
# next entry in the mirror list.
APT_OPTS=(
  -o Acquire::Retries=2
  -o Acquire::http::Timeout=15
  -o Acquire::https::Timeout=15
)

# `sudo timeout`, not `timeout sudo`: timeout then runs as root and signals
# apt-get directly, rather than depending on sudo to forward the signal. And no
# `--foreground`, so the signal reaches the whole process group -- apt's acquire
# helpers are the processes that stall, and they outlive a kill aimed only at
# apt-get itself.
apt_get() {
  local limit="$1"
  local -a prefix=()
  shift

  if (( EUID != 0 )); then
    prefix+=(sudo)
  fi
  if command -v timeout > /dev/null; then
    prefix+=(timeout --kill-after=10s "$limit")
  fi
  "${prefix[@]}" apt-get "${APT_OPTS[@]}" "$@"
}

# `-q` rather than `-qq` keeps the `Hit:`/`Ign:` lines that identify which mirror
# is stalling. Hosted runners ship an index, but a fresh container has none.
if ! apt_get 90s -q update; then
  if ! compgen -G '/var/lib/apt/lists/*_Packages*' > /dev/null; then
    echo "::error::apt-get update failed and no package index is available"
    exit 1
  fi
  echo "::warning::apt-get update timed out or failed; continuing with the available package index"
fi

# Download first and install separately, so a timeout only ever interrupts a
# download. apt-get runs dpkg in a session of its own, so the process-group kill
# above does not reach it: an install killed during dpkg leaves dpkg holding the
# lock, and then dying with the package database half-configured, which fails
# any retry. A killed download leaves only partial files, which a retry resumes.
#
# These packages are required, so retry the download once -- a second attempt
# redoes the mirror failover -- then fail loudly, instead of leaving a later
# step to break on a missing header or binary.
#
# `-q` here too: under `-qq` a stalled download prints nothing before the
# timeout kills it. `-q` keeps the `Get:` lines that show which mirror stalled,
# and the `Unpacking`/`Setting up` lines that show a dpkg hang.
downloaded=false
for attempt in 1 2; do
  if apt_get 240s -q install -y --no-install-recommends --download-only "$@"; then
    downloaded=true
    break
  fi

  echo "::warning::apt-get download attempt $attempt of 2 failed or timed out"
done

if [ "$downloaded" != "true" ]; then
  echo "::error::apt-get download failed for: $*"
  exit 1
fi

# The install reads the package cache, so a stalling mirror cannot hold it up.
# It is not retried: a timeout here means dpkg hung, and the dpkg it leaves
# behind would fail the retry anyway.
if ! apt_get 120s -q install -y --no-install-recommends "$@"; then
  echo "::error::apt-get install failed for: $*"
  exit 1
fi
