#!/usr/bin/env bash

if ! [[ "${DELETE_INSTANCE_DAYS}" =~ ^[0-9]+$ ]]; then
    echo "ERROR: DELETE_INSTANCE_DAYS is not set or not a number"
    exit 1
fi
if ! [[ "${DELETE_LONG_TEST_INSTANCE_DAYS}" =~ ^[0-9]+$ ]]; then
    echo "ERROR: DELETE_LONG_TEST_INSTANCE_DAYS is not set or not a number"
    exit 1
fi

set -o pipefail

if ! command -v gcloud &> /dev/null; then
    echo "ERROR: gcloud command not found"
    exit 1
fi

delete_instances() {
    local filter="$1"
    local days="$2"
    local before instances
    before=$(date --date="${days} days ago" '+%Y%m%d')

    if ! instances=$(gcloud compute instances list --sort-by=creationTimestamp --filter="${filter} AND creationTimestamp < ${before}" --format='value(NAME,ZONE)'); then
        echo "Error fetching instances for filter: ${filter}"
        exit 1
    fi
    while IFS=$'\t' read -r NAME ZONE; do
        [[ -z "${NAME}" ]] && continue
        echo "Deleting instance: ${NAME} (--zone=${ZONE})"
        gcloud compute instances delete "${NAME}" --zone="${ZONE}" --delete-disks=all --quiet --verbosity=info \
            || echo "Failed to delete instance: ${NAME}"
    done <<< "${instances}"
}

# Instance suffixes can be decimal GitHub run IDs rather than commit hashes; keep [0-9a-f]
# so decimal suffixes still match. Long tests outlive the default retention, so they use a
# separate threshold; `NOT labels.long-test=true` also matches unlabelled instances.
delete_instances "name~-[0-9a-f]{7,}$ AND NOT labels.long-test=true" "${DELETE_INSTANCE_DAYS}"
delete_instances "name~-[0-9a-f]{7,}$ AND labels.long-test=true" "${DELETE_LONG_TEST_INSTANCE_DAYS}"
