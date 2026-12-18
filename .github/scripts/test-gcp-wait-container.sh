#!/usr/bin/env bash
# Offline regression tests for gcp-find-container.sh and gcp-wait-container.sh
# using a single env-driven gcloud stub.

set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
find_script="${repo_root}/.github/workflows/scripts/gcp-find-container.sh"
wait_script="${repo_root}/.github/workflows/scripts/gcp-wait-container.sh"

tmp_root="$(mktemp -d)"
trap 'rm -rf "${tmp_root}"' EXIT

cid="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
failures=0

mkdir -p "${tmp_root}/bin"
cat > "${tmp_root}/bin/gcloud" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ -n "${FAKE_ARGS_FILE:-}" ]] && printf '%s\n' "$*" >> "${FAKE_ARGS_FILE}"
case "$*" in
  *"instances describe"*)
    printf '%s\n' "${FAKE_VM_STATUS:-RUNNING}"
    exit 0
    ;;
  *"docker logs"*)
    echo "log line"
    exit 0
    ;;
esac
if [[ -n "${FAKE_SSH_HANGS:-}" ]]; then
  sleep 30
fi
count=1
if [[ -n "${FAKE_CALLS_FILE:-}" ]]; then
  count=$(( $(cat "${FAKE_CALLS_FILE}" 2>/dev/null || echo 0) + 1 ))
  printf '%s' "${count}" > "${FAKE_CALLS_FILE}"
fi
if [[ "${count}" -le "${FAKE_SSH_FAILS:-0}" ]]; then
  exit 255
fi
if [[ "$*" == *"docker ps"* ]]; then
  if [[ "${count}" -eq 1 && -n "${FAKE_FIRST_NOISE:-}" ]]; then
    echo "Generating public/private rsa key pair."
    exit 0
  fi
  printf '%s\n' "${FAKE_FIND_OUT:-}"
  exit 0
fi
printf '%s\n' "${FAKE_INSPECT:-exited false 0 false}"
EOF
chmod +x "${tmp_root}/bin/gcloud"

expect_case() {
  local script="$1" expected_status="$2" expected_out="$3" desc="$4"
  shift 4
  local out="${tmp_root}/out-${RANDOM}" calls="${tmp_root}/calls-${RANDOM}"
  : > "${out}"
  : > "${calls}"
  if env PATH="${tmp_root}/bin:${PATH}" \
    INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${cid}" \
    SLICE_SECONDS=0 POLL_INTERVAL_SECONDS=0 WAIT_SECONDS=10 \
    MAX_CONSECUTIVE_SSH_FAILURES=3 GITHUB_OUTPUT="${out}" FAKE_CALLS_FILE="${calls}" \
    "$@" "${script}" >/dev/null 2>&1; then
    actual=pass
  else
    actual=fail
  fi
  local got_out
  got_out="$(cat "${out}")"
  if [[ "${actual}" == "${expected_status}" && ( -z "${expected_out}" || "${got_out}" == "${expected_out}" ) ]]; then
    echo "ok: ${desc}"
  else
    echo "FAILED: ${desc}: status=${actual} (want ${expected_status}), out='${got_out}' (want '${expected_out}')" >&2
    failures=$((failures + 1))
  fi
}

# gcp-find-container.sh
args_file="${tmp_root}/find-args"
expect_case "${find_script}" pass "CONTAINER_ID=${cid}" "find-container retries past noise and filters to running/exited" \
  FAKE_FIRST_NOISE=1 FAKE_FIND_OUT="${cid}" FAKE_ARGS_FILE="${args_file}"
if grep -q -- '--filter status=running --filter status=exited' "${args_file}"; then
  echo "ok: find-container excludes created containers"
else
  echo "FAILED: find-container missing running/exited status filter" >&2
  failures=$((failures + 1))
fi
expect_case "${find_script}" fail "" "find-container fails on deadline timeout" WAIT_SECONDS=0 FAKE_FIND_OUT=""

# gcp-wait-container.sh (wait mode)
expect_case "${wait_script}" fail "" "wait rejects malformed CONTAINER_ID" CONTAINER_ID="not-hex"
expect_case "${wait_script}" pass "done=true" "wait finishes when container exited" FAKE_INSPECT="exited false 0 false"
expect_case "${wait_script}" pass "done=false" "wait hands off when slice elapses while running" FAKE_INSPECT="running true 0 false"
expect_case "${wait_script}" pass "done=false" "wait keeps waiting on never-started created container" FAKE_INSPECT="created false 0 false"
expect_case "${wait_script}" pass "done=true" "wait recovers from transient SSH errors" SLICE_SECONDS=10 FAKE_SSH_FAILS=2 FAKE_INSPECT="exited false 0 false"
expect_case "${wait_script}" fail "" "wait fails after persistent SSH loss on RUNNING VM" SLICE_SECONDS=10 FAKE_SSH_FAILS=10
expect_case "${wait_script}" fail "" "wait bounds hung SSH commands with timeout" SLICE_SECONDS=10 SSH_COMMAND_TIMEOUT_SECONDS=1 MAX_CONSECUTIVE_SSH_FAILURES=1 FAKE_SSH_HANGS=1
expect_case "${wait_script}" pass "done=true" "wait ends slice when VM is TERMINATED" SLICE_SECONDS=10 FAKE_SSH_FAILS=10 FAKE_VM_STATUS=TERMINATED

# gcp-wait-container.sh (check-result mode)
expect_case "${wait_script}" pass "" "check-result passes on exited 0" MODE=check-result FAKE_INSPECT="exited false 0 false"
expect_case "${wait_script}" fail "" "check-result fails on never-started created container" MODE=check-result FAKE_INSPECT="created false 0 false"
expect_case "${wait_script}" fail "" "check-result fails on non-zero exit code" MODE=check-result FAKE_INSPECT="exited false 137 true"
expect_case "${wait_script}" fail "" "check-result fails on timeout (still running)" MODE=check-result FAKE_INSPECT="running true 0 false"
expect_case "${wait_script}" pass "infra_failed=true" "check-result flags SSH loss as infra failure" MODE=check-result FAKE_SSH_FAILS=10
expect_case "${wait_script}" pass "infra_failed=true" "check-result flags stopped VM as infra failure" MODE=check-result FAKE_VM_STATUS=TERMINATED

if [[ "${failures}" -ne 0 ]]; then
  echo "${failures} test(s) failed" >&2
  exit 1
fi
