#!/usr/bin/env bash
#
# Creates a cached state image from an integration test's state disk.
#
# Two workflows run it, so the image name and labels stay identical however a test ends:
#   - the `create-state-image` job in zfnd-deploy-integration-tests-gcp.yml, right after a
#     short test passes, and
#   - zfnd-e2e-long-test-finalize.yml, when a long test launched asynchronously has passed.
# The finalize workflow runs from a different run, branch and commit than the one that
# launched the test, so everything that names the image comes from the inputs below,
# never from the current run's GitHub context.
#
# Inputs, as environment variables:
#   INSTANCE_NAME, ZONE          The test instance. It must still be running.
#   CONTAINER_ID                 The finished test container on that instance.
#   DISK_NAME                    The state disk attached to the instance.
#   NETWORK                      Mainnet or Testnet, in any case.
#   DISK_PREFIX, DISK_SUFFIX     Image name prefix (zebrad-cache, lwd-cache) and suffix (checkpoint, tip).
#   TEST_ID, APP_NAME            The test and the application it runs.
#   NEEDS_ZEBRA_STATE            `true` if the test started from a Zebra cached state.
#   NEEDS_LWD_STATE              `true` if the test started from a lightwalletd cached state.
#   FORCE_SAVE_TO_DISK           `true` to create the image even when it is not far enough ahead.
#   CACHED_DISK_NAME             The image the test started from. Empty for a new disk.
#   STATE_VERSION                The state version the disk lookup chose. Only logged.
#   HEIGHT_GREP_TEXT             Regular expression before the sync height in the test logs.
#   SOURCE_SHA                   The commit the test ran.
#   REF_SLUG_URL                 GITHUB_REF_SLUG_URL of the launching run, for the `branch` label.
#   REF_POINT_SLUG_URL           GITHUB_REF_POINT_SLUG_URL of the launching run, for the cache scope.
#   GITHUB_REPOSITORY            Set by GitHub Actions.
#   GITHUB_REPOSITORY_ID         Set by GitHub Actions.
#   IMAGE_NAME_FILE              Optional. Receives the created image name, or nothing when the
#                                update is skipped.
#
# Exits 0 when the image was created or the update was skipped, and 1 otherwise.

set -euo pipefail

# How many blocks to wait before creating an updated cached state image.
# 1 day is approximately 1152 blocks.
CACHED_STATE_UPDATE_LIMIT="${CACHED_STATE_UPDATE_LIMIT:-576}"

for var in INSTANCE_NAME ZONE CONTAINER_ID DISK_NAME NETWORK DISK_PREFIX DISK_SUFFIX TEST_ID \
  APP_NAME HEIGHT_GREP_TEXT SOURCE_SHA REF_SLUG_URL REF_POINT_SLUG_URL GITHUB_REPOSITORY \
  GITHUB_REPOSITORY_ID; do
  if [[ -z "${!var:-}" ]]; then
    echo "ERROR: ${var} is not set"
    exit 1
  fi
done
CACHED_DISK_NAME="${CACHED_DISK_NAME:-}"
STATE_VERSION="${STATE_VERSION:-}"

# Runs a command on the test instance with a fresh SSH key that gcloud writes only to this
# instance's metadata (the instance blocks project-wide keys) and that expires after an hour.
instance_ssh() {
  gcloud compute ssh "${INSTANCE_NAME}" \
    --zone "${ZONE}" \
    --quiet \
    --ssh-key-expire-after=1h \
    --ssh-flag="-o ServerAliveInterval=5" \
    --ssh-flag="-o ConnectionAttempts=20" \
    --ssh-flag="-o ConnectTimeout=5" \
    --command="$1" < /dev/null
}

# Prints the digits after the last match of "$1[0-9]+" in the logs on stdin, or nothing.
last_number_after() {
  { grep --extended-regexp --only-matching "$1[0-9]+" || true; } \
    | { grep --extended-regexp --only-matching '[0-9]+$' || true; } \
    | tail -1
}

# Disk images in GCP are required to be in lowercase, but the blockchain network
# uses sentence case.
NETWORK="${NETWORK,,}"
COMMIT_SHORT="${SOURCE_SHA:0:7}"

# Disk image names in GCP are limited to 63 characters, so the cache scope is
# limited to 12. The scope is the branch slug in ZcashFoundation/zebra and
# `r<repository id>` elsewhere, so a copy of the repository never writes `main` images.
# The lookup in `zfnd-find-cached-disks.yml` must compute the same scope.
if [[ "${GITHUB_REPOSITORY}" == "ZcashFoundation/zebra" ]]; then
  SCOPE="${REF_POINT_SLUG_URL}"
else
  SCOPE="r${GITHUB_REPOSITORY_ID}"
fi
CACHE_SCOPE="${SCOPE:0:12}"
# The lookup skips `r<digits>` scopes in ZcashFoundation/zebra as copies' images,
# so a branch slug of that shape gets a prefix.
if [[ "${GITHUB_REPOSITORY}" == "ZcashFoundation/zebra" && "${CACHE_SCOPE}" =~ ^r[0-9]+$ ]]; then
  CACHE_SCOPE="b${CACHE_SCOPE:0:11}"
fi

# UPDATE_SUFFIX is "-u" if updating a previous cached state, and the empty string otherwise.
UPDATE_SUFFIX=""
if [[ "${NEEDS_ZEBRA_STATE:-false}" == "true" ]] && [[ "${APP_NAME}" == "zebrad" ]]; then
  UPDATE_SUFFIX="-u"
fi
# TODO: find a better logic for the lwd-sync-full case
if [[ "${NEEDS_LWD_STATE:-false}" == "true" ]] && [[ "${APP_NAME}" == "lightwalletd" ]] && [[ "${TEST_ID}" != 'lwd-sync-full' ]]; then
  UPDATE_SUFFIX="-u"
fi

# We're going to delete old images after a few days, so we only need the time here
TIME_SUFFIX=$(date '+%H%M%S' --utc)

# Get the full initial and running database versions from the test logs.
# These versions are used as part of the disk description and labels.
#
# If these versions are missing from the logs, the image is not created.
#
# Typically, the database versions are around line 20 in the logs.
# But we check the first 1000 log lines, just in case the test harness recompiles all the
# dependencies before running the test. (This can happen if the cache is invalid.)
echo "Fetching first 1000 log entries via SSH for instance ${INSTANCE_NAME} to find DB versions..."
if ! DOCKER_LOGS=$(instance_ssh "sudo docker logs ${CONTAINER_ID} | head -1000") || [[ -z "${DOCKER_LOGS}" ]]; then
  echo "Failed to retrieve logs via SSH."
  exit 1
fi

# either a semantic version or "creating new database"
INITIAL_DISK_DB_VERSION=$( \
  { grep --extended-regexp --only-matching 'initial disk state version: [0-9a-z\.]+' <<< "${DOCKER_LOGS}" || true; } \
  | { grep --extended-regexp --only-matching '[0-9a-z\.]+$' || true; } \
  | tail -1)

if [[ -z "${INITIAL_DISK_DB_VERSION}" ]]; then
  # Check for new database creation
  if grep -q "creating.new.database" <<< "${DOCKER_LOGS}"; then
    INITIAL_DISK_DB_VERSION="new"
  else
    echo "Checked logs:"
    echo ""
    echo "${DOCKER_LOGS}"
    echo ""
    # Zebra didn't log the initial disk database version, or the regex here is wrong.
    echo "Missing initial disk database version in logs"
    exit 1
  fi
else
  INITIAL_DISK_DB_VERSION="v${INITIAL_DISK_DB_VERSION//./-}"
fi
echo "Found initial disk database version in logs: ${INITIAL_DISK_DB_VERSION}"

RUNNING_DB_VERSION=$( \
  { grep --extended-regexp --only-matching 'running state version: [0-9\.]+' <<< "${DOCKER_LOGS}" || true; } \
  | { grep --extended-regexp --only-matching '[0-9\.]+$' || true; } \
  | tail -1)

if [[ -z "${RUNNING_DB_VERSION}" ]]; then
  echo "Checked logs:"
  echo ""
  echo "${DOCKER_LOGS}"
  echo ""
  # Zebra didn't log the running database version, or the regex here is wrong.
  echo "Missing running database version in logs"
  exit 1
fi
RUNNING_DB_VERSION="v${RUNNING_DB_VERSION//./-}"
echo "Found running database version in logs: ${RUNNING_DB_VERSION}"

if [[ "${INITIAL_DISK_DB_VERSION}" = "${RUNNING_DB_VERSION}" ]]; then
  DB_VERSION_SUMMARY="${RUNNING_DB_VERSION}"
elif [[ "${INITIAL_DISK_DB_VERSION}" = "new" ]]; then
  DB_VERSION_SUMMARY="${RUNNING_DB_VERSION} in new database"
else
  DB_VERSION_SUMMARY="${INITIAL_DISK_DB_VERSION} changing to ${RUNNING_DB_VERSION}"
fi
echo "Summarised database versions from logs: ${DB_VERSION_SUMMARY}"

# Get the sync height from the test logs, which is later used as part of the
# disk description and labels.
#
# HEIGHT_GREP_TEXT lets each test say how it logs its height.
#
# If the sync height is missing from the logs, the image is not created.
echo "Fetching last 200 log entries via SSH for instance ${INSTANCE_NAME} to find sync height..."
if ! DOCKER_LOGS=$(instance_ssh "sudo docker logs --tail 200 ${CONTAINER_ID}") || [[ -z "${DOCKER_LOGS}" ]]; then
  echo "Failed to retrieve logs via SSH."
  exit 1
fi

SYNC_HEIGHT=$(last_number_after "${HEIGHT_GREP_TEXT}" <<< "${DOCKER_LOGS}")
if [[ -z "${SYNC_HEIGHT}" ]]; then
  echo "Checked logs:"
  echo ""
  echo "${DOCKER_LOGS}"
  echo ""
  # Zebra and lightwalletd didn't log their sync heights, or HEIGHT_GREP_TEXT is wrong.
  echo "Missing sync height in logs"
  exit 1
fi
echo "Found sync height in logs: ${SYNC_HEIGHT}"

# Get the original cached state height from google cloud.
#
# If the height is missing from the image labels, uses zero instead.
#
# TODO: fail if needs_zebra_state but the height is missing
ORIGINAL_HEIGHT="0"
ORIGINAL_DISK_NAME="${CACHED_DISK_NAME}"
if [[ -n "${ORIGINAL_DISK_NAME}" ]]; then
  ORIGINAL_HEIGHT=$(gcloud compute images list --filter="status=READY AND name=${ORIGINAL_DISK_NAME}" --format="value(labels.height)")
  ORIGINAL_HEIGHT=${ORIGINAL_HEIGHT:-0}
  echo "${ORIGINAL_DISK_NAME} height: ${ORIGINAL_HEIGHT}"
else
  ORIGINAL_DISK_NAME="new-disk"
  echo "newly created disk, original height set to 0"
fi

# Create an image from the state disk, which will be used for any tests that start
# after it is created. These tests can be in the same workflow, or in a different PR.
#
# Using the newest image makes future jobs faster, because it is closer to the chain tip.
#
# Skips creating updated images if the original image is less than $CACHED_STATE_UPDATE_LIMIT behind the current tip.
# Full sync images, and images upgraded from an earlier database major version, are always created.
#
# The image can contain:
# - Zebra cached state, or
# - Zebra + lightwalletd cached state.
# Which cached state is being saved to the disk is defined by DISK_PREFIX.
#
# Google Cloud doesn't have an atomic image replacement operation.
# We don't want to delete and re-create the image, because that causes a ~5 minute
# window where might be no recent image. So we add an extra image with a unique name,
# which gets selected because it has a later creation time.
# This also simplifies the process of deleting old images,
# because we don't have to worry about accidentally deleting all the images.
#
# The timestamp makes images from the same commit unique,
# as long as they don't finish in the same second.
# (This is unlikely, because each image created by a workflow has a different name.)
#
# The image name must also be 63 characters or less.
# More info: https://cloud.google.com/compute/docs/naming-resources#resource-name-format
#
# Force the image creation (--force) as the disk is still attached even though is not being
# used by the container.

# GCP label values accept only `[a-z0-9_-]`, capped at 63 characters; anything
# else makes GCP reject the whole `images create` call, discarding the image at
# the very end of a multi-day sync. Replacing `/` alone is not enough: an owner
# is limited to alphanumerics and hyphens, but a repository name may also
# contain `.` (`next.js`, `socket.io`), and an owner of 39 plus a name of 100
# is well over the cap.
REPOSITORY_LABEL="${GITHUB_REPOSITORY,,}"
REPOSITORY_LABEL="${REPOSITORY_LABEL//[^a-z0-9_-]/-}"
REPOSITORY_LABEL="${REPOSITORY_LABEL:0:63}"

# Versions look like `v29-0-0`, so the text before the first dash is the major version.
MAJOR_UPGRADED=false
if [[ "${INITIAL_DISK_DB_VERSION}" != "new" && "${INITIAL_DISK_DB_VERSION%%-*}" != "${RUNNING_DB_VERSION%%-*}" ]]; then
  MAJOR_UPGRADED=true
fi

MINIMUM_UPDATE_HEIGHT=$((ORIGINAL_HEIGHT + CACHED_STATE_UPDATE_LIMIT))
if [[ -n "${UPDATE_SUFFIX}" ]] && [[ "${SYNC_HEIGHT}" -le "${MINIMUM_UPDATE_HEIGHT}" ]] && [[ "${FORCE_SAVE_TO_DISK:-false}" != "true" ]] && [[ "${MAJOR_UPGRADED}" != "true" ]]; then
  echo "Skipped cached state update because the new sync height ${SYNC_HEIGHT} was less than ${CACHED_STATE_UPDATE_LIMIT} blocks above the original height ${ORIGINAL_HEIGHT} of ${ORIGINAL_DISK_NAME}"
  exit 0
fi

# Use RUNNING_DB_VERSION for image naming (more reliable than STATE_VERSION).
# Extract just the major version number for the image name.
IMAGE_VERSION_FOR_NAME=${RUNNING_DB_VERSION#v}
IMAGE_VERSION_FOR_NAME=${IMAGE_VERSION_FOR_NAME%%-*}
if [[ -z "${IMAGE_VERSION_FOR_NAME}" ]] || [[ ! "${IMAGE_VERSION_FOR_NAME}" =~ ^[0-9]+$ ]]; then
  echo "ERROR: Invalid version extracted for image naming: ${IMAGE_VERSION_FOR_NAME}"
  echo "RUNNING_DB_VERSION was: ${RUNNING_DB_VERSION}"
  echo "STATE_VERSION was: ${STATE_VERSION}"
  exit 1
fi
echo "Using version ${IMAGE_VERSION_FOR_NAME} for image naming (from RUNNING_DB_VERSION: ${RUNNING_DB_VERSION})"

IMAGE_NAME="${DISK_PREFIX}-${CACHE_SCOPE}-${COMMIT_SHORT}-v${IMAGE_VERSION_FOR_NAME}-${NETWORK}-${DISK_SUFFIX}${UPDATE_SUFFIX}-${TIME_SUFFIX}"

gcloud compute images create "${IMAGE_NAME}" \
  --force \
  --source-disk="${DISK_NAME}" \
  --source-disk-zone="${ZONE}" \
  --storage-location=us \
  --description="Created from commit ${COMMIT_SHORT} with height ${SYNC_HEIGHT} and database format ${DB_VERSION_SUMMARY}" \
  --labels="height=${SYNC_HEIGHT},purpose=${DISK_PREFIX},branch=${REF_SLUG_URL},commit=${COMMIT_SHORT},state-version=${IMAGE_VERSION_FOR_NAME},state-running-version=${RUNNING_DB_VERSION},initial-state-disk-version=${INITIAL_DISK_DB_VERSION},network=${NETWORK},target-height-kind=${DISK_SUFFIX},update-flag=${UPDATE_SUFFIX},force-save=${FORCE_SAVE_TO_DISK:-false},updated-from-height=${ORIGINAL_HEIGHT},updated-from-disk=${ORIGINAL_DISK_NAME},test-id=${TEST_ID},app-name=${APP_NAME},repository=${REPOSITORY_LABEL}"

echo "Created cached state image ${IMAGE_NAME}"
if [[ -n "${IMAGE_NAME_FILE:-}" ]]; then
  printf '%s' "${IMAGE_NAME}" > "${IMAGE_NAME_FILE}"
fi
