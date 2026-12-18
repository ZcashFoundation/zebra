#!/usr/bin/env bash
# Regression tests for gcp-find-container.sh and gcp-wait-container.sh using a fake gcloud binary.

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
find_script="${repository_root}/.github/workflows/scripts/gcp-find-container.sh"
wait_script="${repository_root}/.github/workflows/scripts/gcp-wait-container.sh"

tmp_root="$(mktemp -d)"
trap 'rm -rf "${tmp_root}"' EXIT

valid_cid="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
failures=0

pass() { echo "ok: $1"; }
fail() {
  echo "FAILED: $1" >&2
  failures=$((failures + 1))
}

assert_eq() {
  local expected="$1" actual="$2" label="$3"
  if [[ "${expected}" == "${actual}" ]]; then
    pass "${label}"
  else
    fail "${label}: expected '${expected}', got '${actual}'"
  fi
}

make_fake_gcloud() {
  local dir="$1" body="$2"
  mkdir -p "${dir}/bin"
  cat > "${dir}/bin/gcloud" <<EOF
#!/usr/bin/env bash
set -euo pipefail
${body}
EOF
  chmod +x "${dir}/bin/gcloud"
}

# 1. gcp-find-container.sh ignores malformed output, retries, and captures valid 64-hex container ID.
t1="${tmp_root}/t1"
mkdir -p "${t1}"
printf '0' > "${t1}/calls"
make_fake_gcloud "${t1}" "
count=\$(cat '${t1}/calls')
count=\$((count + 1))
printf '%s' \"\${count}\" > '${t1}/calls'
if [[ \"\${count}\" -eq 1 ]]; then
  echo 'Generating public/private rsa key pair.'
  exit 0
fi
echo '${valid_cid}'
"
out="${t1}/output"
: > "${out}"
if PATH="${t1}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b WAIT_SECONDS=10 POLL_INTERVAL_SECONDS=0 GITHUB_OUTPUT="${out}" "${find_script}" >/dev/null 2>&1; then
  assert_eq "CONTAINER_ID=${valid_cid}" "$(cat "${out}")" "find-container ignores spurious stdout and captures 64-hex ID"
else
  fail "find-container should succeed once valid container ID appears"
fi

# 2. gcp-find-container.sh fails when container never appears before WAIT_SECONDS.
t2="${tmp_root}/t2"
mkdir -p "${t2}"
make_fake_gcloud "${t2}" "echo ''"
if PATH="${t2}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b WAIT_SECONDS=0 POLL_INTERVAL_SECONDS=0 "${find_script}" >/dev/null 2>&1; then
  fail "find-container should fail when deadline expires"
else
  pass "find-container fails cleanly on deadline timeout"
fi

# 3. gcp-wait-container.sh (wait mode) rejects malformed CONTAINER_ID.
t3="${tmp_root}/t3"
mkdir -p "${t3}"
make_fake_gcloud "${t3}" "exit 0"
if PATH="${t3}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="not-a-hex-id" "${wait_script}" >/dev/null 2>&1; then
  fail "wait-container should reject malformed CONTAINER_ID"
else
  pass "wait-container rejects malformed CONTAINER_ID"
fi

# 4. gcp-wait-container.sh (wait mode) outputs done=true immediately when container has exited.
t4="${tmp_root}/t4"
mkdir -p "${t4}"
make_fake_gcloud "${t4}" "
if [[ \"\$*\" == *'docker inspect'* ]]; then
  echo 'false 0 false'
  exit 0
fi
echo 'RUNNING'
"
out="${t4}/output"
: > "${out}"
if PATH="${t4}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" SLICE_SECONDS=10 POLL_INTERVAL_SECONDS=1 GITHUB_OUTPUT="${out}" "${wait_script}" >/dev/null 2>&1; then
  assert_eq "done=true" "$(cat "${out}")" "wait mode emits done=true when container exited"
else
  fail "wait mode should exit 0 when container exited"
fi

# 5. gcp-wait-container.sh (wait mode) outputs done=false when slice elapses while container still runs.
t5="${tmp_root}/t5"
mkdir -p "${t5}"
make_fake_gcloud "${t5}" "
if [[ \"\$*\" == *'docker inspect'* ]]; then
  echo 'true 0 false'
  exit 0
fi
if [[ \"\$*\" == *'docker logs'* ]]; then
  echo 'syncing block 1000'
  exit 0
fi
echo 'RUNNING'
"
out="${t5}/output"
: > "${out}"
if PATH="${t5}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" SLICE_SECONDS=0 POLL_INTERVAL_SECONDS=0 LOG_TAIL_INTERVAL_SECONDS=600 GITHUB_OUTPUT="${out}" "${wait_script}" >/dev/null 2>&1; then
  assert_eq "done=false" "$(cat "${out}")" "wait mode emits done=false when slice budget elapses"
else
  fail "wait mode should exit 0 at end of slice"
fi

# 6. gcp-wait-container.sh (wait mode) recovers from transient SSH failures and finishes when container exits.
t6="${tmp_root}/t6"
mkdir -p "${t6}"
printf '0' > "${t6}/calls"
make_fake_gcloud "${t6}" "
if [[ \"\$*\" == *'instances describe'* ]]; then
  echo 'RUNNING'
  exit 0
fi
count=\$(cat '${t6}/calls')
count=\$((count + 1))
printf '%s' \"\${count}\" > '${t6}/calls'
if [[ \"\${count}\" -le 2 ]]; then
  exit 255
fi
echo 'false 0 false'
"
out="${t6}/output"
: > "${out}"
if PATH="${t6}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" SLICE_SECONDS=10 POLL_INTERVAL_SECONDS=0 MAX_CONSECUTIVE_SSH_FAILURES=4 GITHUB_OUTPUT="${out}" "${wait_script}" >/dev/null 2>&1; then
  assert_eq "done=true" "$(cat "${out}")" "wait mode recovers from transient SSH errors"
else
  fail "wait mode should tolerate transient SSH errors below threshold"
fi

# 7. gcp-wait-container.sh (wait mode) fails as infra error after MAX_CONSECUTIVE_SSH_FAILURES on RUNNING VM.
t7="${tmp_root}/t7"
mkdir -p "${t7}"
make_fake_gcloud "${t7}" "
if [[ \"\$*\" == *'instances describe'* ]]; then
  echo 'RUNNING'
  exit 0
fi
exit 255
"
if PATH="${t7}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" SLICE_SECONDS=10 POLL_INTERVAL_SECONDS=0 MAX_CONSECUTIVE_SSH_FAILURES=3 "${wait_script}" >/dev/null 2>&1; then
  fail "wait mode should exit non-zero after persistent SSH failures"
else
  pass "wait mode fails after persistent SSH failures on RUNNING VM"
fi

# 8. gcp-wait-container.sh (wait mode) exits done=true when VM becomes TERMINATED during SSH failure.
t8="${tmp_root}/t8"
mkdir -p "${t8}"
make_fake_gcloud "${t8}" "
if [[ \"\$*\" == *'instances describe'* ]]; then
  echo 'TERMINATED'
  exit 0
fi
exit 255
"
out="${t8}/output"
: > "${out}"
if PATH="${t8}/bin:${PATH}" INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" SLICE_SECONDS=10 POLL_INTERVAL_SECONDS=0 MAX_CONSECUTIVE_SSH_FAILURES=3 GITHUB_OUTPUT="${out}" "${wait_script}" >/dev/null 2>&1; then
  assert_eq "done=true" "$(cat "${out}")" "wait mode emits done=true when VM stops"
else
  fail "wait mode should hand off stopped VM to check-result"
fi

# 9. gcp-wait-container.sh (check-result) passes on exit code 0.
t9="${tmp_root}/t9"
mkdir -p "${t9}"
make_fake_gcloud "${t9}" "
if [[ \"\$*\" == *'instances describe'* ]]; then echo 'RUNNING'; exit 0; fi
if [[ \"\$*\" == *'docker inspect'* ]]; then echo 'false 0 false'; exit 0; fi
echo 'test passed'
"
if PATH="${t9}/bin:${PATH}" MODE=check-result INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" "${wait_script}" >/dev/null 2>&1; then
  pass "check-result exits 0 when container exited 0"
else
  fail "check-result should exit 0 when container exited 0"
fi

# 10. gcp-wait-container.sh (check-result) fails on non-zero exit code.
t10="${tmp_root}/t10"
mkdir -p "${t10}"
make_fake_gcloud "${t10}" "
if [[ \"\$*\" == *'instances describe'* ]]; then echo 'RUNNING'; exit 0; fi
if [[ \"\$*\" == *'docker inspect'* ]]; then echo 'false 137 true'; exit 0; fi
echo 'oom killed'
"
if PATH="${t10}/bin:${PATH}" MODE=check-result INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" "${wait_script}" >/dev/null 2>&1; then
  fail "check-result should exit 1 when container failed"
else
  pass "check-result exits 1 on non-zero container exit code"
fi

# 11. gcp-wait-container.sh (check-result) fails on timeout (container still running after all slices).
t11="${tmp_root}/t11"
mkdir -p "${t11}"
make_fake_gcloud "${t11}" "
if [[ \"\$*\" == *'instances describe'* ]]; then echo 'RUNNING'; exit 0; fi
if [[ \"\$*\" == *'docker inspect'* ]]; then echo 'true 0 false'; exit 0; fi
echo 'still syncing'
"
if PATH="${t11}/bin:${PATH}" MODE=check-result INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" "${wait_script}" >/dev/null 2>&1; then
  fail "check-result should exit 1 when container is still running after all slices"
else
  pass "check-result exits 1 on wait-slice timeout"
fi

# 12. gcp-wait-container.sh (check-result) sets ssh_failed=true (exits 0) on SSH failure for infra classification.
t12="${tmp_root}/t12"
mkdir -p "${t12}"
make_fake_gcloud "${t12}" "
if [[ \"\$*\" == *'instances describe'* ]]; then echo 'RUNNING'; exit 0; fi
exit 255
"
out="${t12}/output"
: > "${out}"
if PATH="${t12}/bin:${PATH}" MODE=check-result INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" GITHUB_OUTPUT="${out}" "${wait_script}" >/dev/null 2>&1; then
  assert_eq "ssh_failed=true" "$(cat "${out}")" "check-result marks ssh_failed=true on SSH loss"
else
  fail "check-result should exit 0 and set ssh_failed=true on SSH failure"
fi

# 13. gcp-wait-container.sh (check-result) sets vm_stopped=true (exits 0) when VM is TERMINATED.
t13="${tmp_root}/t13"
mkdir -p "${t13}"
make_fake_gcloud "${t13}" "
if [[ \"\$*\" == *'instances describe'* ]]; then echo 'TERMINATED'; exit 0; fi
exit 1
"
out="${t13}/output"
: > "${out}"
if PATH="${t13}/bin:${PATH}" MODE=check-result INSTANCE_NAME=test-vm ZONE=us-east1-b CONTAINER_ID="${valid_cid}" GITHUB_OUTPUT="${out}" "${wait_script}" >/dev/null 2>&1; then
  if grep -qx 'vm_stopped=true' "${out}" && grep -qx 'vm_status=TERMINATED' "${out}"; then
    pass "check-result marks vm_stopped=true on terminated VM"
  else
    fail "check-result output missing vm_stopped/vm_status: $(cat "${out}")"
  fi
else
  fail "check-result should exit 0 and set vm_stopped=true on terminated VM"
fi

if [[ "${failures}" -gt 0 ]]; then
  echo "${failures} test(s) failed" >&2
  exit 1
fi
echo "All gcp-find-container / gcp-wait-container tests passed."
