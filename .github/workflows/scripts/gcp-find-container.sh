#!/usr/bin/env bash
#
# Waits for konlet to create the test container (`klt-<instance>`) on a freshly booted
# GCE COS instance, validates its 64-hex container ID, and writes `CONTAINER_ID=<id>`
# to GITHUB_OUTPUT.

set -euo pipefail

for var in INSTANCE_NAME ZONE; do
  if [[ -z "${!var:-}" ]]; then
    echo "::error::${var} is not set"
    exit 1
  fi
done

WAIT_SECONDS="${WAIT_SECONDS:-600}"
POLL_INTERVAL_SECONDS="${POLL_INTERVAL_SECONDS:-5}"
SSH_KEY_EXPIRE_AFTER="${SSH_KEY_EXPIRE_AFTER:-1h}"
CONTAINER_PREFIX="klt-${INSTANCE_NAME}"

echo "Looking for container with prefix: ${CONTAINER_PREFIX}"

# Wait is bounded by wall clock rather than attempt count because each SSH round trip
# takes several seconds and konlet routinely needs >2 minutes to pull the ~2GB image.
DEADLINE=$(( SECONDS + WAIT_SECONDS ))
attempt=0
CONTAINER_ID=""

until [[ -n "${CONTAINER_ID}" ]]; do
  if [[ "${SECONDS}" -ge "${DEADLINE}" ]]; then
    echo "::error::Container ${CONTAINER_PREFIX} did not start within ${WAIT_SECONDS}s"
    exit 1
  fi
  attempt=$(( attempt + 1 ))
  echo "Attempt ${attempt} (${SECONDS}s elapsed): Checking for container..."
  # Include exited containers (`-a`) so an immediate startup crash is found right away
  # rather than spinning until WAIT_SECONDS expires.
  CONTAINER_ID=$(gcloud compute ssh "${INSTANCE_NAME}" \
    --zone "${ZONE}" \
    --quiet \
    --ssh-key-expire-after="${SSH_KEY_EXPIRE_AFTER}" \
    --ssh-flag="-o ServerAliveInterval=5" \
    --ssh-flag="-o ConnectionAttempts=20" \
    --ssh-flag="-o ConnectTimeout=5" \
    --command="sudo docker ps -a --filter name=${CONTAINER_PREFIX} -q --no-trunc" 2>/dev/null \
    | tr -d '\r' | tail -n 1 || true)
  if [[ ! "${CONTAINER_ID}" =~ ^[0-9a-f]{64}$ ]]; then
    CONTAINER_ID=""
  fi
  if [[ -z "${CONTAINER_ID}" ]]; then
    echo "No container found yet, waiting ${POLL_INTERVAL_SECONDS} seconds..."
    sleep "${POLL_INTERVAL_SECONDS}"
  fi
done

echo "Found container after ${SECONDS}s: ${CONTAINER_ID}"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
  echo "CONTAINER_ID=${CONTAINER_ID}" >> "${GITHUB_OUTPUT}"
fi
