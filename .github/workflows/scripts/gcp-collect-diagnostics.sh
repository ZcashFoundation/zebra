#!/usr/bin/env bash
#
# Collects kernel OOM kills, memory/process state, container state, disk state,
# and bounded kernel/journal logs from a GCE test instance after a failure or
# cancellation.

set -uo pipefail

for var in INSTANCE_NAME ZONE DISK_DEVICE; do
  if [[ -z "${!var:-}" ]]; then
    echo "::warning::Skipping diagnostics because ${var} is not set"
    exit 0
  fi
done

CONTAINER_ID="${CONTAINER_ID:-}"
if [[ -n "${CONTAINER_ID}" && ! "${CONTAINER_ID}" =~ ^[0-9a-f]{64}$ ]]; then
  echo "::warning::Ignoring malformed CONTAINER_ID in diagnostics: ${CONTAINER_ID}"
  CONTAINER_ID=""
fi

SSH_KEY_EXPIRE_AFTER="${SSH_KEY_EXPIRE_AFTER:-1h}"
SSH_COMMAND_TIMEOUT_SECONDS="${SSH_COMMAND_TIMEOUT_SECONDS:-120}"

timeout --kill-after=10s "${SSH_COMMAND_TIMEOUT_SECONDS}" \
  gcloud compute ssh "${INSTANCE_NAME}" \
    --zone "${ZONE}" \
    --quiet \
    --ssh-key-expire-after="${SSH_KEY_EXPIRE_AFTER}" \
    --ssh-flag="-o ServerAliveInterval=5" \
    --ssh-flag="-o ServerAliveCountMax=3" \
    --ssh-flag="-o ConnectionAttempts=20" \
    --ssh-flag="-o ConnectTimeout=5" \
    --command="
echo '::group::Kernel OOM kills';
sudo dmesg -T | grep -iE 'out of memory|oom-kill|killed process' || echo 'no OOM kills in the kernel log';
echo '::endgroup::';

echo '::group::Memory and largest processes';
head -5 /proc/meminfo;
ps -eo pid,rss,comm --sort=-rss 2>/dev/null | head -20 || true;
echo '::endgroup::';

echo '::group::Container state';
sudo docker ps -a;
if [ -n '${CONTAINER_ID}' ]; then
  sudo docker inspect --format 'Status={{.State.Status}} OOMKilled={{.State.OOMKilled}} ExitCode={{.State.ExitCode}} Error={{.State.Error}}' '${CONTAINER_ID}' || true;
fi;
echo '::endgroup::';

echo '::group::Disks';
lsblk;
if command -v lsof >/dev/null; then sudo lsof '${DISK_DEVICE}' || true; else echo 'lsof is not installed on this image'; fi;
echo '::endgroup::';

echo '::group::Kernel log (last 1000 lines)';
sudo dmesg -T | tail -n 1000;
echo '::endgroup::';

echo '::group::System journal (last 2000 lines)';
sudo journalctl -b --no-pager -n 2000;
echo '::endgroup::';
" < /dev/null
