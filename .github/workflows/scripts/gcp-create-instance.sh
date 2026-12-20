#!/usr/bin/env bash
#
# Creates a GCE Container-Optimized OS instance for an end-to-end test, failing over
# sequentially across zones on capacity stockouts. Writes `instance_zone=<zone>` to
# GITHUB_OUTPUT when set.

set -euo pipefail

for var in INSTANCE_NAME DISK_NAME PRIMARY_ZONE MACHINE_TYPE GAR_BASE CI_IMAGE_NAME \
  TEST_VARIABLES ZEBRA_STATE_DIR LWD_STATE_DIR TEST_ID APP_NAME WORKFLOW_ENVIRONMENT \
  NETWORK GITHUB_REF_SLUG_URL GITHUB_SHA_SHORT GCP_SUBNETWORK GCP_DEPLOYMENTS_SA; do
  if [[ -z "${!var:-}" ]]; then
    echo "::error::${var} is not set"
    exit 1
  fi
done

CACHED_DISK_NAME="${CACHED_DISK_NAME:-}"
NEEDS_LWD_STATE="${NEEDS_LWD_STATE:-false}"
MAX_RUN_DURATION="${MAX_RUN_DURATION:-}"
FALLBACK_ZONES="${FALLBACK_ZONES:-us-east1-b us-east1-c us-east1-d}"
RETRY_BACKOFF_SECONDS="${RETRY_BACKOFF_SECONDS:-45}"
STARTUP_SCRIPT="${STARTUP_SCRIPT:-.github/workflows/scripts/gcp-vm-startup-script.sh}"

GAR_BASE_TRIMMED=$(echo "${GAR_BASE}" | xargs)
CONTAINER_IMAGE="${GAR_BASE_TRIMMED}/${CI_IMAGE_NAME}:sha-${GITHUB_SHA_SHORT}"
CONTAINER_ENV="${TEST_VARIABLES},RUST_LOG=${RUST_LOG:-},RUST_BACKTRACE=${RUST_BACKTRACE:-},RUST_LIB_BACKTRACE=${RUST_LIB_BACKTRACE:-},COLORBT_SHOW_HIDDEN=${COLORBT_SHOW_HIDDEN:-},CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-},SENTRY_DSN=${SENTRY_DSN:-},SENTRY_ENVIRONMENT=ci,GITHUB_ACTIONS=${GITHUB_ACTIONS:-},GITHUB_EVENT_NAME=${GITHUB_EVENT_NAME:-},GITHUB_REF_POINT_SLUG_URL=${GITHUB_REF_POINT_SLUG_URL:-},GITHUB_SHA=${GITHUB_SHA:-},GITHUB_RUN_ID=${GITHUB_RUN_ID:-},GITHUB_RUN_ATTEMPT=${GITHUB_RUN_ATTEMPT:-},GITHUB_WORKFLOW=${GITHUB_WORKFLOW:-},GITHUB_JOB=${GITHUB_JOB:-},CI_PR_NUMBER=${CI_PR_NUMBER:-},CI_TEST_ID=${TEST_ID}"

IS_LONG_TEST="false"
LONG_TEST_ARGS=()
if [[ -n "${MAX_RUN_DURATION}" ]]; then
  IS_LONG_TEST="true"
  LONG_TEST_ARGS+=(
    "--max-run-duration=${MAX_RUN_DURATION}"
    "--instance-termination-action=STOP"
  )
fi

CONTAINER_MOUNT_ARGS=(
  "--container-mount-disk=mount-path=${ZEBRA_STATE_DIR},name=${DISK_NAME},mode=rw"
)
# Mount the same persistent disk to the lightwalletd path when needed; Zebra and lightwalletd
# store their caches in separate subdirectories under the mounted volume.
if [[ "${NEEDS_LWD_STATE}" == "true" || "${TEST_ID}" == "lwd-sync-full" ]]; then
  CONTAINER_MOUNT_ARGS+=(
    "--container-mount-disk=mount-path=${LWD_STATE_DIR},name=${DISK_NAME},mode=rw"
  )
fi

ORDERED_ZONES=("${PRIMARY_ZONE}")
for z in ${FALLBACK_ZONES}; do
  if [[ "${z}" != "${PRIMARY_ZONE}" ]]; then
    ORDERED_ZONES+=("${z}")
  fi
done

create_in_zone() {
  local zone="$1"
  local disk_attach_arg

  if [[ -n "${CACHED_DISK_NAME}" ]]; then
    if gcloud compute disks describe "${DISK_NAME}" --zone="${zone}" &>/dev/null; then
      echo "Disk ${DISK_NAME} already exists in ${zone}, reusing it"
    elif ! gcloud compute disks create "${DISK_NAME}" \
      --size=400GB \
      --type=pd-balanced \
      --image="${CACHED_DISK_NAME}" \
      --zone="${zone}"; then
      return 1
    fi
    disk_attach_arg="--disk=name=${DISK_NAME},device-name=${DISK_NAME}"
  else
    disk_attach_arg="--create-disk=size=400GB,type=pd-balanced,name=${DISK_NAME},device-name=${DISK_NAME}"
  fi

  # `block-project-ssh-keys=true` scopes per-job SSH keys to instance metadata, avoiding
  # project-metadata races across concurrent runs.
  gcloud compute instances create-with-container "${INSTANCE_NAME}" \
    --machine-type "${MACHINE_TYPE}" \
    --boot-disk-size=50GB \
    --boot-disk-type=pd-ssd \
    --image-project=cos-cloud \
    --image-family=cos-stable \
    "${disk_attach_arg}" \
    "${CONTAINER_MOUNT_ARGS[@]}" \
    --container-stdin \
    --container-tty \
    --container-image="${CONTAINER_IMAGE}" \
    --container-env="${CONTAINER_ENV}" \
    --container-restart-policy=never \
    --subnet="${GCP_SUBNETWORK}" \
    --scopes cloud-platform \
    --service-account="${GCP_DEPLOYMENTS_SA}" \
    "${LONG_TEST_ARGS[@]}" \
    --metadata=google-logging-enabled=true,google-logging-use-fluentbit=true,google-monitoring-enabled=true,block-project-ssh-keys=true \
    --metadata-from-file="startup-script=${STARTUP_SCRIPT}" \
    --labels="app=${APP_NAME},environment=${WORKFLOW_ENVIRONMENT},network=${NETWORK},github_ref=${GITHUB_REF_SLUG_URL},test=${TEST_ID},commit=${GITHUB_SHA_SHORT},long-test=${IS_LONG_TEST}" \
    --tags "${APP_NAME}" \
    --zone "${zone}"
}

# One pass over the zones, then a single short backoff sweep, then give up.
for sweep in 1 2; do
  for zone in "${ORDERED_ZONES[@]}"; do
    echo "::group::Creating instance in ${zone} (sweep ${sweep})"
    if OUTPUT=$(create_in_zone "${zone}" 2>&1); then
      echo "${OUTPUT}"
      echo "::endgroup::"
      echo "Created ${INSTANCE_NAME} in ${zone}"
      if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "instance_zone=${zone}" >> "${GITHUB_OUTPUT}"
      fi
      exit 0
    fi
    echo "${OUTPUT}"
    echo "::endgroup::"
    # Remove any partial instance or disk before trying the next zone: the
    # disk-reuse check is zone-scoped and would otherwise mask an orphan.
    gcloud compute instances delete "${INSTANCE_NAME}" --zone="${zone}" --delete-disks=all --quiet &>/dev/null || true
    gcloud compute disks delete "${DISK_NAME}" --zone="${zone}" --quiet &>/dev/null || true
    if echo "${OUTPUT}" | grep -qiE 'ZONE_RESOURCE_POOL_EXHAUSTED|does not have enough resources|stockout'; then
      echo "::warning::Zone ${zone} is out of capacity; trying the next zone"
      continue
    fi
    echo "::error::Instance creation in ${zone} failed for a non-capacity reason"
    exit 1
  done
  if [[ "${sweep}" -eq 1 ]]; then
    echo "All candidate zones are out of capacity; backing off ${RETRY_BACKOFF_SECONDS}s before a final sweep"
    sleep "${RETRY_BACKOFF_SECONDS}"
  fi
done

echo "::error::All candidate zones (${ORDERED_ZONES[*]}) remain out of capacity after 2 sweeps"
exit 1
