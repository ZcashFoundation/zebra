#!/usr/bin/env bash
#
# Monitors a running long-test container on a GCE instance in bounded wait slices
# (`MODE=wait`, default) or inspects the final container result (`MODE=check-result`).
#
# In `MODE=wait`, writes `done=true` to GITHUB_OUTPUT once the container reaches a
# terminal state (`exited` or `dead`) or the instance stops, or `done=false` when
# SLICE_SECONDS elapses while still active so the next chained workflow job continues
# waiting. Exits non-zero only on persistent infrastructure/SSH failures.
#
# In `MODE=check-result`, exits 0 only when the container status is `exited` with
# ExitCode 0, exits 1 when the test failed, never started, or timed out (still running),
# and sets `ssh_failed=true` or `vm_stopped=true` (exiting 0) so the caller's follow-up
# step can fail as an infrastructure error.

set -uo pipefail

for var in INSTANCE_NAME ZONE CONTAINER_ID; do
  if [[ -z "${!var:-}" ]]; then
    echo "::error::${var} is not set"
    exit 1
  fi
done

if [[ ! "${CONTAINER_ID}" =~ ^[0-9a-f]{64}$ ]]; then
  echo "::error::Invalid CONTAINER_ID (expected 64 lowercase hex chars): ${CONTAINER_ID}"
  exit 1
fi

MODE="${MODE:-wait}"
TEST_ID="${TEST_ID:-${INSTANCE_NAME}}"
SLICE_SECONDS="${SLICE_SECONDS:-18000}"
POLL_INTERVAL_SECONDS="${POLL_INTERVAL_SECONDS:-90}"
LOG_TAIL_INTERVAL_SECONDS="${LOG_TAIL_INTERVAL_SECONDS:-600}"
MAX_CONSECUTIVE_SSH_FAILURES="${MAX_CONSECUTIVE_SSH_FAILURES:-10}"
SSH_KEY_EXPIRE_AFTER="${SSH_KEY_EXPIRE_AFTER:-6h}"
SSH_COMMAND_TIMEOUT_SECONDS="${SSH_COMMAND_TIMEOUT_SECONDS:-60}"
OUTPUT_FILE="${GITHUB_OUTPUT:-/dev/null}"

instance_ssh() {
  timeout --kill-after=10s "${SSH_COMMAND_TIMEOUT_SECONDS}" \
    gcloud compute ssh "${INSTANCE_NAME}" \
      --zone "${ZONE}" \
      --quiet \
      --ssh-key-expire-after="${SSH_KEY_EXPIRE_AFTER}" \
      --ssh-flag="-o ServerAliveInterval=5" \
      --ssh-flag="-o ServerAliveCountMax=3" \
      --ssh-flag="-o ConnectionAttempts=20" \
      --ssh-flag="-o ConnectTimeout=5" \
      --command="$1" < /dev/null
}

describe_vm_status() {
  timeout --kill-after=10s "${SSH_COMMAND_TIMEOUT_SECONDS}" \
    gcloud compute instances describe "${INSTANCE_NAME}" \
      --zone "${ZONE}" \
      --format='value(status)' < /dev/null 2>/dev/null | tr -d '\r' | tail -n 1
}

inspect_container() {
  instance_ssh "sudo docker inspect --format '{{.State.Status}} {{.State.Running}} {{.State.ExitCode}} {{.State.OOMKilled}}' '${CONTAINER_ID}'" \
    | tr -d '\r' | tail -n 1
}

if [[ "${MODE}" == "check-result" ]]; then
  if ! vm_status=$(describe_vm_status) || [[ -z "${vm_status}" ]]; then
    echo "::warning::Could not describe instance ${INSTANCE_NAME} in ${ZONE}"
    echo "ssh_failed=true" >> "${OUTPUT_FILE}"
    exit 0
  fi
  if [[ "${vm_status}" != "RUNNING" ]]; then
    echo "::warning::Instance ${INSTANCE_NAME} is ${vm_status} before the test result could be inspected"
    echo "vm_stopped=true" >> "${OUTPUT_FILE}"
    echo "vm_status=${vm_status}" >> "${OUTPUT_FILE}"
    exit 0
  fi

  if ! state=$(inspect_container); then
    echo "::warning::Could not inspect container ${CONTAINER_ID} on ${INSTANCE_NAME} over SSH"
    echo "ssh_failed=true" >> "${OUTPUT_FILE}"
    exit 0
  fi
  read -r container_status running exit_code oom_killed <<< "${state}"
  if [[ ! "${container_status}" =~ ^(created|running|paused|restarting|removing|exited|dead)$ || ! "${running}" =~ ^(true|false)$ || ! "${exit_code}" =~ ^[0-9]+$ ]]; then
    echo "::warning::Unexpected container inspect output on ${INSTANCE_NAME}: ${state}"
    echo "ssh_failed=true" >> "${OUTPUT_FILE}"
    exit 0
  fi

  echo "::group::Container logs (last 200 lines)"
  instance_ssh "sudo docker logs --tail 200 '${CONTAINER_ID}' 2>&1 || true" || true
  echo "::endgroup::"

  if [[ "${container_status}" == "created" ]]; then
    echo "::error::Container ${CONTAINER_ID} on ${INSTANCE_NAME} never started (status=created)"
    exit 1
  fi

  if [[ "${running}" == "true" || "${container_status}" != "exited" && "${container_status}" != "dead" ]]; then
    echo "::error::Test ${TEST_ID} on ${INSTANCE_NAME} did not finish after all wait slices elapsed (status=${container_status}, timed out)"
    exit 1
  fi

  echo "Container status=${container_status}, exit status=${exit_code} (OOMKilled=${oom_killed})"
  if [[ "${container_status}" != "exited" || "${exit_code}" -ne 0 ]]; then
    echo "::error::Test ${TEST_ID} on ${INSTANCE_NAME} failed (status=${container_status}, exit code=${exit_code}, OOMKilled=${oom_killed})"
    exit 1
  fi

  echo "Test ${TEST_ID} succeeded with exit code 0"
  exit 0
fi

if [[ "${MODE}" != "wait" ]]; then
  echo "::error::Unknown MODE: ${MODE} (expected 'wait' or 'check-result')"
  exit 1
fi

consecutive_ssh_failures=0
last_log_tail=-1

while true; do
  if state=$(inspect_container); then
    read -r container_status running exit_code oom_killed <<< "${state}"
  else
    container_status=""
    running=""
    exit_code=""
    oom_killed=""
  fi

  if [[ "${container_status}" =~ ^(created|running|paused|restarting|removing|exited|dead)$ && "${running}" =~ ^(true|false)$ && "${exit_code}" =~ ^[0-9]+$ ]]; then
    consecutive_ssh_failures=0
    if [[ "${container_status}" == "exited" || "${container_status}" == "dead" ]]; then
      echo "Container ${CONTAINER_ID} reached terminal status=${container_status} after ${SECONDS}s in this slice (ExitCode=${exit_code}, OOMKilled=${oom_killed})"
      echo "done=true" >> "${OUTPUT_FILE}"
      exit 0
    fi

    echo "Container ${CONTAINER_ID} is ${container_status} (${SECONDS}s / ${SLICE_SECONDS}s in this slice)"
    if [[ "${container_status}" == "running" ]] && [[ "${last_log_tail}" -lt 0 || $(( SECONDS - last_log_tail )) -ge "${LOG_TAIL_INTERVAL_SECONDS}" ]]; then
      last_log_tail="${SECONDS}"
      echo "::group::Recent container output (${SECONDS}s)"
      instance_ssh "sudo docker logs --tail 5 '${CONTAINER_ID}' 2>&1 || true" || true
      echo "::endgroup::"
    fi
  else
    vm_status=$(describe_vm_status || true)
    case "${vm_status}" in
      TERMINATED | STOPPED | SUSPENDED | STOPPING)
        echo "Instance ${INSTANCE_NAME} is ${vm_status}; ending wait slice so test-result can report it"
        echo "done=true" >> "${OUTPUT_FILE}"
        exit 0
        ;;
    esac

    consecutive_ssh_failures=$(( consecutive_ssh_failures + 1 ))
    echo "::warning::Could not inspect container on ${INSTANCE_NAME} (attempt ${consecutive_ssh_failures}/${MAX_CONSECUTIVE_SSH_FAILURES}, VM status=${vm_status:-unknown}): ${state}"
    if [[ "${consecutive_ssh_failures}" -ge "${MAX_CONSECUTIVE_SSH_FAILURES}" ]]; then
      echo "::error::Lost SSH connection to ${INSTANCE_NAME} for ${consecutive_ssh_failures} consecutive checks"
      exit 1
    fi
  fi

  if [[ "${SECONDS}" -ge "${SLICE_SECONDS}" ]]; then
    echo "Wait slice reached ${SLICE_SECONDS}s while container is still active; handing off to next slice"
    echo "done=false" >> "${OUTPUT_FILE}"
    exit 0
  fi

  remaining=$(( SLICE_SECONDS - SECONDS ))
  sleep_for="${POLL_INTERVAL_SECONDS}"
  if [[ "${remaining}" -lt "${sleep_for}" ]]; then
    sleep_for="${remaining}"
  fi
  if [[ "${sleep_for}" -gt 0 ]]; then
    sleep "${sleep_for}"
  fi
done
