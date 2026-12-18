#!/usr/bin/env bash
#
# Creates a cached state image from an integration test's state disk.
# Asynchronous finalization runs on a different branch and commit than the
# launching run, so image naming and labels rely on explicit inputs rather than
# the caller's GitHub context.

set -euo pipefail

# Minimum chain progress (~0.5 days at ~1152 blocks/day) before creating an updated image.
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

# Instance blocks project-wide SSH keys, so use a per-instance key expiring after 1h.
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

last_number_after() {
  { grep --extended-regexp --only-matching "$1[0-9]+" || true; } \
    | { grep --extended-regexp --only-matching '[0-9]+$' || true; } \
    | tail -1
}

# GCP image names must be lowercase.
NETWORK="${NETWORK,,}"
COMMIT_SHORT="${SOURCE_SHA:0:7}"

# GCP image names cap at 63 chars; forks use r<repo-id> so they never write main images
# (must match the disk lookup workflow).
if [[ "${GITHUB_REPOSITORY}" == "ZcashFoundation/zebra" ]]; then
  SCOPE="${REF_POINT_SLUG_URL}"
else
  SCOPE="r${GITHUB_REPOSITORY_ID}"
fi
CACHE_SCOPE="${SCOPE:0:12}"
# Prefix branch slugs matching r<digits> so disk lookup does not treat them as fork scopes.
if [[ "${GITHUB_REPOSITORY}" == "ZcashFoundation/zebra" && "${CACHE_SCOPE}" =~ ^r[0-9]+$ ]]; then
  CACHE_SCOPE="b${CACHE_SCOPE:0:11}"
fi

UPDATE_SUFFIX=""
if [[ "${NEEDS_ZEBRA_STATE:-false}" == "true" ]] && [[ "${APP_NAME}" == "zebrad" ]]; then
  UPDATE_SUFFIX="-u"
fi
# TODO: find a better logic for the lwd-sync-full case
if [[ "${NEEDS_LWD_STATE:-false}" == "true" ]] && [[ "${APP_NAME}" == "lightwalletd" ]] && [[ "${TEST_ID}" != 'lwd-sync-full' ]]; then
  UPDATE_SUFFIX="-u"
fi

# Old images are reaped within days, so UTC time-of-day suffices for uniqueness.
TIME_SUFFIX=$(date '+%H%M%S' --utc)

# Check the first 1000 lines in case a cold cache triggers recompilation before DB logs.
echo "Fetching first 1000 log entries via SSH for instance ${INSTANCE_NAME} to find DB versions..."
if ! DOCKER_LOGS=$(instance_ssh "sudo docker logs ${CONTAINER_ID} | head -1000") || [[ -z "${DOCKER_LOGS}" ]]; then
  echo "Failed to retrieve logs via SSH."
  exit 1
fi

INITIAL_DISK_DB_VERSION=$( \
  { grep --extended-regexp --only-matching 'initial disk state version: [0-9a-z\.]+' <<< "${DOCKER_LOGS}" || true; } \
  | { grep --extended-regexp --only-matching '[0-9a-z\.]+$' || true; } \
  | tail -1)

if [[ -z "${INITIAL_DISK_DB_VERSION}" ]]; then
  if grep -q "creating.new.database" <<< "${DOCKER_LOGS}"; then
    INITIAL_DISK_DB_VERSION="new"
  else
    echo "Checked logs:"
    echo ""
    echo "${DOCKER_LOGS}"
    echo ""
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
  echo "Missing sync height in logs"
  exit 1
fi
echo "Found sync height in logs: ${SYNC_HEIGHT}"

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

# GCP label values allow only [a-z0-9_-] up to 63 chars (repo names can contain '.' and
# exceed 63 chars); invalid labels fail `images create` at the end of a long sync.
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

# Create a new uniquely named image instead of replacing in-place (which leaves a ~5m gap);
# --force is required because the disk remains attached to the instance.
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
