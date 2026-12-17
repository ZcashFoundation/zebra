#!/usr/bin/env bash
#
# Finalizes the long end-to-end tests that zfnd-deploy-integration-tests-gcp.yml launched
# and handed over. zfnd-e2e-long-test-finalize.yml runs it every 30 minutes.
#
# A handed-over test runs on an instance labelled `long-test=true` that carries `e2e-*`
# metadata, written by the `Hand ... over to the finalize workflow` step. For each one:
#
#   - Still starting (no `e2e-container-id` yet), or launched by a run that follows the test
#     itself: left alone.
#   - Container still running: left alone.
#   - Container exited 0: saves the cached state image when the test saves to disk, starts the
#     lightwalletd sync when `e2e-trigger-lwd-sync` asks for it, then deletes the instance and
#     its disks.
#   - Container exited non-zero, or the instance stopped after its 5-day `--max-run-duration`:
#     collects diagnostics, reports the failure in the `ci-fail/main` issue, and deletes the
#     instance. A stopped instance keeps its state disk for inspection, and the daily cleanup
#     in zfnd-delete-gcp-resources.yml deletes it later.
#
# Every step that must not happen twice records itself in the instance metadata first, so a
# poll that fails part way through can be retried by the next poll. When saving a passed
# test's disk keeps failing, the instance is reported as an infrastructure failure after
# MAX_FINALIZE_ATTEMPTS polls, and deleted with its state disk kept.
#
# Inputs, as environment variables:
#   GCP_PROJECT        Optional. The project to search, instead of gcloud's default.
#   GH_TOKEN           A token that can open issues and dispatch tests-e2e.yml.
#   GITHUB_REPOSITORY, GITHUB_SERVER_URL, GITHUB_RUN_ID, GITHUB_STEP_SUMMARY
#                      Set by GitHub Actions.
#
# Exits 1 when a test failed and is not allowed to, or when an instance could not be
# finalized, and 0 otherwise.

set -uo pipefail

# Pre-generate an ephemeral SSH key quietly so `gcloud compute ssh` never prints
# `ssh-keygen` output into captured stdout.
if [ ! -f "${HOME}/.ssh/google_compute_engine" ] && command -v ssh-keygen >/dev/null 2>&1; then
  mkdir -p "${HOME}/.ssh"
  chmod 700 "${HOME}/.ssh"
  ssh-keygen -q -t rsa -b 3072 -N "" -f "${HOME}/.ssh/google_compute_engine"
fi

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# An instance gets its `e2e-container-id` a few minutes after it is created, once the
# container is running. Before then it is starting, not stuck.
STARTUP_GRACE_SECONDS=900
MAX_FINALIZE_ATTEMPTS=3
E2E_WORKFLOW_FILE=tests-e2e.yml
E2E_WORKFLOW_NAME="End-to-End Tests"
FINALIZE_RUN_URL="${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}/actions/runs/${GITHUB_RUN_ID}"
SUMMARY="${GITHUB_STEP_SUMMARY:-/dev/null}"

PROJECT="${GCP_PROJECT:-$(gcloud config get-value project 2> /dev/null)}"
if [[ -z "${PROJECT}" ]]; then
  echo "::error::No GCP project: set GCP_PROJECT or a gcloud default project"
  exit 1
fi

# The instance being finalized, as gcloud JSON, and the fields every function uses.
INSTANCE_JSON=""
NAME=""
ZONE=""

# Prints the instance's metadata value for key $1, or nothing when it is missing.
meta() {
  jq -r --arg key "$1" '[.metadata.items // [] | .[] | select(.key == $key) | .value][0] // ""' \
    <<< "${INSTANCE_JSON}"
}

# Sets instance metadata key $1 to the value $2.
set_meta() {
  gcloud compute instances add-metadata "${NAME}" --project "${PROJECT}" --zone "${ZONE}" \
    --metadata="$1=$2" < /dev/null
}

# Runs a command on the instance with a fresh SSH key that gcloud writes only to this
# instance's metadata (the instance blocks project-wide keys) and that expires after an hour.
instance_ssh() {
  gcloud compute ssh "${NAME}" \
    --project "${PROJECT}" \
    --zone "${ZONE}" \
    --quiet \
    --ssh-key-expire-after=1h \
    --ssh-flag="-o ServerAliveInterval=5" \
    --ssh-flag="-o ConnectionAttempts=20" \
    --ssh-flag="-o ConnectTimeout=5" \
    --command="$1" < /dev/null
}

# Deletes the instance. `$1` is `all` to delete its state disk too, or `keep-data` to keep it.
delete_instance() {
  local disks_flag="--delete-disks=all"
  [[ "$1" == "keep-data" ]] && disks_flag="--keep-disks=data"
  echo "Deleting ${NAME} in ${ZONE} (${disks_flag})"
  if ! gcloud compute instances delete "${NAME}" --project "${PROJECT}" --zone "${ZONE}" \
    "${disks_flag}" --quiet < /dev/null; then
    echo "::error::Failed to delete ${NAME} in ${ZONE}; the next poll retries"
    return 1
  fi
}

# Adds a row to the job summary.
summary_row() {
  echo "| \`${NAME}\` | ${E2E_TEST_ID:-unknown} | $1 |" >> "${SUMMARY}"
}

# Opens or updates the failure issue, like the `failure-issue` job in tests-e2e.yml: one open
# issue per label, and later failures become comments on it. `$1` is `test` or `infra`, and
# `$2` the issue body.
report_issue() {
  local kind="$1" body="$2" label title number
  if [[ "${kind}" == "test" ]]; then
    label="ci-fail/main"
    title="${E2E_LAUNCH_REF} branch CI failed: ${E2E_LAUNCH_EVENT} in ${E2E_WORKFLOW_NAME}"
  else
    label="ci-fail/main-infra"
    title="${E2E_LAUNCH_REF} branch CI infrastructure failed: ${E2E_LAUNCH_EVENT} in ${E2E_WORKFLOW_NAME}"
  fi

  # tests-e2e.yml leaves pull request failures to the pull request's checks.
  if [[ "${E2E_LAUNCH_EVENT}" == "pull_request" ]]; then
    echo "Not opening an issue for a test launched by a pull request"
    return 0
  fi

  if ! number=$(gh issue list --repo "${GITHUB_REPOSITORY}" --label "${label}" --state open \
    --limit 1 --json number --jq '.[0].number // empty'); then
    echo "::error::Could not search for an open ${label} issue"
    return 1
  fi
  if [[ -n "${number}" ]]; then
    gh issue comment "${number}" --repo "${GITHUB_REPOSITORY}" --body "${body}" > /dev/null \
      && echo "Commented on issue #${number}"
  else
    gh issue create --repo "${GITHUB_REPOSITORY}" --title "${title}" --label "${label}" \
      --body "${body}"
  fi
}

# Prints the body of a failure issue. `$1` is the result, and `$2` optional diagnostics.
issue_body() {
  local result="$1" diagnostics="${2:-}"
  cat << EOF
The \`${E2E_TEST_ID}\` long end-to-end test did not finish cleanly, after the run that launched it had ended.

| | |
|---|---|
| Result | ${result} |
| Instance | \`${NAME}\` in \`${ZONE}\` |
| Launched by | ${E2E_LAUNCH_RUN_URL:-unknown} (\`${E2E_LAUNCH_SHA:0:7}\`) |
| Logs | [Cloud Logging](${E2E_LOGS_URL:-}) |
| Finalized by | ${FINALIZE_RUN_URL} |
EOF
  if [[ -n "${diagnostics}" ]]; then
    # An issue body is limited to 65536 characters. The backticks are a Markdown code fence.
    # shellcheck disable=SC2016
    printf '\n<details><summary>Diagnostics</summary>\n\n```\n%s\n```\n\n</details>\n' \
      "$(tail -c 50000 <<< "${diagnostics}")"
  fi
}

# Collects instance-level diagnostics for a failed test, like the `Show debug logs` step in
# zfnd-deploy-integration-tests-gcp.yml. The kernel log and journal are bounded to their last
# lines; the OOM grep covers the whole kernel log.
collect_diagnostics() {
  instance_ssh "
    echo '== Kernel OOM kills';
    sudo dmesg -T | grep -iE 'out of memory|oom-kill|killed process' || echo 'no OOM kills in the kernel log';
    echo '== Container state';
    sudo docker inspect --format 'OOMKilled={{.State.OOMKilled}} ExitCode={{.State.ExitCode}} Error={{.State.Error}} FinishedAt={{.State.FinishedAt}}' '${E2E_CONTAINER_ID}' || true;
    echo '== Container logs (last 200 lines)';
    sudo docker logs --tail 200 '${E2E_CONTAINER_ID}' 2>&1 || true;
    echo '== Kernel log (last 200 lines)';
    sudo dmesg -T | tail -n 200;
    echo '== System journal (last 200 lines)';
    sudo journalctl -b --no-pager -n 200;
  " 2>&1
}

# Handles a test that failed: `$1` describes how, and `$2` is `all` or `keep-data` (see
# delete_instance).
finalize_failed_test() {
  local result="$1" disks="$2" diagnostics=""

  echo "::group::${NAME}: diagnostics"
  if [[ "${STATUS}" == "RUNNING" ]]; then
    diagnostics=$(collect_diagnostics) || true
    echo "${diagnostics}"
  else
    echo "${NAME} is ${STATUS}, so only its Cloud Logging logs are left: ${E2E_LOGS_URL:-}"
  fi
  echo "::endgroup::"

  if [[ "${E2E_ALLOW_FAILURE}" == "true" ]]; then
    echo "::warning::${E2E_TEST_ID} on ${NAME} failed (${result}), which it is allowed to do"
    summary_row "failed, allowed: ${result}"
    delete_instance "${disks}"
    return 0
  fi

  echo "::error::${E2E_TEST_ID} on ${NAME} failed: ${result}. Logs: ${E2E_LOGS_URL:-}"
  if [[ "$(meta e2e-failure-reported)" != "true" ]]; then
    report_issue test "$(issue_body "${result}" "${diagnostics}")" || return 1
    set_meta e2e-failure-reported true || return 1
  fi
  summary_row "**failed**: ${result}"
  delete_instance "${disks}"
  return 1
}

# Records a failure to finalize a test that passed. Retries at the next poll until
# MAX_FINALIZE_ATTEMPTS, then reports it and deletes the instance, keeping its state disk so
# the image can still be created by hand.
finalize_error() {
  local problem="$1" attempts
  attempts=$(( $(meta e2e-finalize-attempts || true) + 1 ))
  set_meta e2e-finalize-attempts "${attempts}" || true

  if [[ "${attempts}" -lt "${MAX_FINALIZE_ATTEMPTS}" ]]; then
    echo "::warning::${E2E_TEST_ID} on ${NAME} passed, but ${problem} (attempt ${attempts} of ${MAX_FINALIZE_ATTEMPTS}); the next poll retries"
    summary_row "passed, ${problem}; retrying"
    return 0
  fi

  echo "::error::${E2E_TEST_ID} on ${NAME} passed, but ${problem} ${attempts} times"
  summary_row "**passed, but ${problem}**"
  if [[ "${E2E_ALLOW_FAILURE}" != "true" ]]; then
    report_issue infra "$(issue_body "passed, but ${problem} ${attempts} times. The state disk \`${E2E_DISK_NAME}\` is kept until the daily cleanup deletes it.")" || true
  fi
  delete_instance keep-data
  return 1
}

# Handles a test that passed.
finalize_passed_test() {
  local image_file image
  # Set when an earlier poll saved the image but could not finish.
  image=$(meta e2e-image-created)

  if [[ "${E2E_SAVES_TO_DISK}" == "true" || "${E2E_FORCE_SAVE_TO_DISK}" == "true" ]] \
    && [[ -z "${image}" ]]; then
    image_file=$(mktemp)
    echo "::group::${NAME}: create the cached state image"
    if ! INSTANCE_NAME="${NAME}" \
      ZONE="${ZONE}" \
      CONTAINER_ID="${E2E_CONTAINER_ID}" \
      DISK_NAME="${E2E_DISK_NAME}" \
      NETWORK="${E2E_NETWORK}" \
      DISK_PREFIX="${E2E_DISK_PREFIX}" \
      DISK_SUFFIX="${E2E_DISK_SUFFIX}" \
      TEST_ID="${E2E_TEST_ID}" \
      APP_NAME="${E2E_APP_NAME}" \
      NEEDS_ZEBRA_STATE="${E2E_NEEDS_ZEBRA_STATE}" \
      NEEDS_LWD_STATE="${E2E_NEEDS_LWD_STATE}" \
      FORCE_SAVE_TO_DISK="${E2E_FORCE_SAVE_TO_DISK}" \
      CACHED_DISK_NAME="${E2E_CACHED_DISK_NAME}" \
      STATE_VERSION="${E2E_STATE_VERSION}" \
      HEIGHT_GREP_TEXT="${E2E_HEIGHT_GREP_TEXT}" \
      SOURCE_SHA="${E2E_LAUNCH_SHA}" \
      REF_SLUG_URL="${E2E_REF_SLUG_URL}" \
      REF_POINT_SLUG_URL="${E2E_REF_POINT_SLUG_URL}" \
      IMAGE_NAME_FILE="${image_file}" \
      "${SCRIPTS_DIR}/gcp-create-state-image.sh" < /dev/null; then
      echo "::endgroup::"
      finalize_error "creating its cached state image failed"
      return
    fi
    echo "::endgroup::"
    # `skipped` when the disk was not far enough ahead of the one the test started from.
    image=$(cat "${image_file}")
    image="${image:-skipped}"
    if ! set_meta e2e-image-created "${image}"; then
      finalize_error "recording its cached state image failed"
      return
    fi
  fi

  if [[ "${E2E_TRIGGER_LWD_SYNC}" == "true" ]] && [[ -z "$(meta e2e-lwd-sync-dispatched)" ]]; then
    echo "Starting the lightwalletd sync on ${E2E_LAUNCH_REF}"
    if ! gh workflow run "${E2E_WORKFLOW_FILE}" --repo "${GITHUB_REPOSITORY}" --ref "${E2E_LAUNCH_REF}" \
      -f network="${E2E_NETWORK}" -f run-lwd-sync=true; then
      finalize_error "starting the lightwalletd sync failed"
      return
    fi
    set_meta e2e-lwd-sync-dispatched true || true
  fi

  summary_row "passed${image:+, image: \`${image}\`}"
  delete_instance all
}

# Finalizes the instance in INSTANCE_JSON if its test has ended.
finalize_instance() {
  local created age state running exit_code oom_killed

  NAME=$(jq -r .name <<< "${INSTANCE_JSON}")
  ZONE=$(jq -r '.zone | split("/") | last' <<< "${INSTANCE_JSON}")
  STATUS=$(jq -r .status <<< "${INSTANCE_JSON}")
  created=$(jq -r .creationTimestamp <<< "${INSTANCE_JSON}")
  age=$(( $(date +%s) - $(date --date="${created}" +%s) ))

  E2E_CONTAINER_ID=$(meta e2e-container-id)
  E2E_TEST_ID=$(meta e2e-test-id)
  # The container id goes into remote commands, so it must be exactly what docker prints.
  if [[ -n "${E2E_CONTAINER_ID}" && ! "${E2E_CONTAINER_ID}" =~ ^[0-9a-f]{64}$ ]]; then
    echo "::error::${NAME} has an invalid e2e-container-id, so it is left alone: ${E2E_CONTAINER_ID}"
    summary_row "**invalid metadata**"
    return 1
  fi
  if [[ -z "${E2E_CONTAINER_ID}" ]]; then
    if [[ "${age}" -lt "${STARTUP_GRACE_SECONDS}" ]]; then
      echo "${NAME} is still starting"
      summary_row "starting"
    else
      # A test launched before tests were handed over is followed by its own job, and a
      # launch that failed half way is deleted by its run or by the daily cleanup.
      echo "${NAME} was not handed over to this workflow, so it is left alone"
      summary_row "not handed over"
    fi
    return 0
  fi

  E2E_NETWORK=$(meta e2e-network)
  E2E_DISK_NAME=$(meta e2e-disk-name)
  E2E_DISK_PREFIX=$(meta e2e-disk-prefix)
  E2E_DISK_SUFFIX=$(meta e2e-disk-suffix)
  E2E_CACHED_DISK_NAME=$(meta e2e-cached-disk-name)
  E2E_STATE_VERSION=$(meta e2e-state-version)
  E2E_NEEDS_ZEBRA_STATE=$(meta e2e-needs-zebra-state)
  E2E_NEEDS_LWD_STATE=$(meta e2e-needs-lwd-state)
  E2E_SAVES_TO_DISK=$(meta e2e-saves-to-disk)
  E2E_FORCE_SAVE_TO_DISK=$(meta e2e-force-save-to-disk)
  E2E_ALLOW_FAILURE=$(meta e2e-allow-failure)
  E2E_HEIGHT_GREP_TEXT=$(meta e2e-height-grep-text)
  E2E_APP_NAME=$(meta e2e-app-name)
  E2E_TRIGGER_LWD_SYNC=$(meta e2e-trigger-lwd-sync)
  E2E_LAUNCH_RUN_URL=$(meta e2e-launch-run-url)
  E2E_LAUNCH_SHA=$(meta e2e-launch-sha)
  E2E_LAUNCH_REF=$(meta e2e-launch-ref)
  E2E_LAUNCH_EVENT=$(meta e2e-launch-event)
  E2E_REF_SLUG_URL=$(meta e2e-ref-slug-url)
  E2E_REF_POINT_SLUG_URL=$(meta e2e-ref-point-slug-url)
  E2E_LOGS_URL=$(meta e2e-logs-url)

  case "${STATUS}" in
    RUNNING) ;;
    TERMINATED | STOPPED | SUSPENDED)
      # The 5-day `--max-run-duration` stopped the instance before the test finished.
      finalize_failed_test "the instance was ${STATUS} after $(( age / 3600 ))h, before the test finished" keep-data
      return
      ;;
    *)
      echo "${NAME} is ${STATUS}; the next poll checks it again"
      summary_row "${STATUS}"
      return 0
      ;;
  esac

  # The last line is the inspect output; gcloud's own messages go to stderr.
  if ! state=$(instance_ssh "sudo docker inspect --format '{{.State.Running}} {{.State.ExitCode}} {{.State.OOMKilled}}' '${E2E_CONTAINER_ID}'" | tail -1); then
    echo "::warning::Could not inspect the ${E2E_TEST_ID} container on ${NAME}; the next poll retries"
    summary_row "unreachable"
    return 0
  fi
  read -r running exit_code oom_killed <<< "${state}"
  if [[ ! "${running}" =~ ^(true|false)$ || ! "${exit_code}" =~ ^[0-9]+$ ]]; then
    echo "::warning::Unexpected container state on ${NAME}: ${state}; the next poll retries"
    summary_row "unknown state"
    return 0
  fi

  if [[ "${running}" == "true" ]]; then
    echo "${E2E_TEST_ID} on ${NAME} is still running after $(( age / 3600 ))h$(( age % 3600 / 60 ))m"
    summary_row "running for $(( age / 3600 ))h$(( age % 3600 / 60 ))m"
    return 0
  fi

  if [[ "${exit_code}" -eq 0 ]]; then
    echo "${E2E_TEST_ID} on ${NAME} passed"
    finalize_passed_test
  else
    finalize_failed_test "exit code ${exit_code}, OOMKilled=${oom_killed}" all
  fi
}

if ! INSTANCES=$(gcloud compute instances list --project "${PROJECT}" \
  --filter='labels.long-test=true' --format=json); then
  echo "::error::Could not list the long test instances in ${PROJECT}"
  exit 1
fi
COUNT=$(jq length <<< "${INSTANCES}")
if [[ "${COUNT}" -eq 0 ]]; then
  echo "No long tests in flight"
  echo "No long tests in flight." >> "${SUMMARY}"
  exit 0
fi

{
  echo "| Instance | Test | State |"
  echo "|---|---|---|"
} >> "${SUMMARY}"

EXIT_STATUS=0
# Indexed rather than piped into `while read`, so nothing in the loop can consume the list.
for (( i = 0; i < COUNT; i++ )); do
  INSTANCE_JSON=$(jq -c ".[${i}]" <<< "${INSTANCES}")
  finalize_instance || EXIT_STATUS=1
done
exit "${EXIT_STATUS}"
