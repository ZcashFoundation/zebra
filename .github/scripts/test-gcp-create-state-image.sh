#!/usr/bin/env bash
# Regression tests for gcp-create-state-image.sh and gcp-create-instance.sh using a fake gcloud binary.

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
image_script="${repository_root}/.github/workflows/scripts/gcp-create-state-image.sh"
instance_script="${repository_root}/.github/workflows/scripts/gcp-create-instance.sh"

tmp_root="$(mktemp -d)"
trap 'rm -rf "${tmp_root}"' EXIT

valid_cid="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
failures=0

pass() { echo "ok: $1"; }
fail() {
  echo "FAILED: $1" >&2
  failures=$((failures + 1))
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

run_image_script() {
  local dir="$1"
  shift
  env PATH="${dir}/bin:${PATH}" \
    INSTANCE_NAME="sync-to-mandatory-checkpoint-205255683-1000000" \
    ZONE="us-east1-c" \
    CONTAINER_ID="${valid_cid}" \
    DISK_NAME="sync-to-mandatory-checkpoint-dsk-205255683-1000000" \
    NETWORK="Testnet" \
    DISK_PREFIX="zebrad-cache" \
    DISK_SUFFIX="checkpoint" \
    TEST_ID="sync-to-mandatory-checkpoint" \
    APP_NAME="zebrad" \
    NEEDS_ZEBRA_STATE="false" \
    NEEDS_LWD_STATE="false" \
    FORCE_SAVE_TO_DISK="false" \
    CACHED_DISK_NAME="" \
    STATE_VERSION="30" \
    HEIGHT_GREP_TEXT='flushing database to disk .*height.*=.*Height.*\(' \
    SOURCE_SHA="abcdef1234567890abcdef1234567890abcdef12" \
    REF_SLUG_URL="main" \
    REF_POINT_SLUG_URL="main" \
    GITHUB_REPOSITORY="ZcashFoundation/zebra" \
    GITHUB_REPOSITORY_ID="205255683" \
    IMAGE_NAME_FILE="${dir}/image_name" \
    "$@" \
    "${image_script}"
}

# 1. Fresh DB creates expected image name and labels.
t1="${tmp_root}/t1"
mkdir -p "${t1}"
make_fake_gcloud "${t1}" "
if [[ \"\$*\" == *'head -1000'* ]]; then
  echo 'creating new database'
  echo 'running state version: 30.0.0'
  exit 0
fi
if [[ \"\$*\" == *'--tail 200'* ]]; then
  echo 'flushing database to disk height=Height(1028499)'
  exit 0
fi
if [[ \"\$*\" == *'images create'* ]]; then
  printf '%s\n' \"\$*\" > '${t1}/create_args'
  exit 0
fi
exit 1
"
if run_image_script "${t1}" >/dev/null 2>&1; then
  img="$(cat "${t1}/image_name")"
  if [[ "${img}" =~ ^zebrad-cache-main-abcdef1-v30-testnet-checkpoint-[0-9]{6}$ ]] \
    && grep -q 'height=1028499' "${t1}/create_args" \
    && grep -q 'initial-state-disk-version=new' "${t1}/create_args" \
    && grep -q 'state-running-version=v30-0-0' "${t1}/create_args"; then
    pass "create-state-image names and labels fresh DB image accurately"
  else
    fail "create-state-image unexpected image '${img}' or args: $(cat "${t1}/create_args")"
  fi
else
  fail "create-state-image should succeed on valid fresh DB logs"
fi

# 2. Fork repository uses r<repo-id> cache scope instead of main.
t2="${tmp_root}/t2"
mkdir -p "${t2}"
cp -r "${t1}/bin" "${t2}/bin"
sed -i "s|${t1}|${t2}|g" "${t2}/bin/gcloud"
if run_image_script "${t2}" GITHUB_REPOSITORY="someone/zebra" GITHUB_REPOSITORY_ID="999888" >/dev/null 2>&1; then
  img="$(cat "${t2}/image_name")"
  if [[ "${img}" =~ ^zebrad-cache-r999888-abcdef1-v30-testnet-checkpoint-[0-9]{6}$ ]]; then
    pass "create-state-image scopes fork images to r<repo-id>"
  else
    fail "expected fork scope r999888, got '${img}'"
  fi
else
  fail "create-state-image should succeed for fork repository"
fi

# 3. Branch named r<digits> in ZcashFoundation/zebra gets prefixed with 'b'.
t3="${tmp_root}/t3"
mkdir -p "${t3}"
cp -r "${t1}/bin" "${t3}/bin"
sed -i "s|${t1}|${t3}|g" "${t3}/bin/gcloud"
if run_image_script "${t3}" REF_POINT_SLUG_URL="r12345" >/dev/null 2>&1; then
  img="$(cat "${t3}/image_name")"
  if [[ "${img}" =~ ^zebrad-cache-br12345-abcdef1-v30-testnet-checkpoint-[0-9]{6}$ ]]; then
    pass "create-state-image prefixes r<digits> branch slugs with 'b'"
  else
    fail "expected branch scope br12345, got '${img}'"
  fi
else
  fail "create-state-image should succeed for r<digits> branch slug"
fi

# 4. Update job skips image creation when block progress <= CACHED_STATE_UPDATE_LIMIT.
t4="${tmp_root}/t4"
mkdir -p "${t4}"
make_fake_gcloud "${t4}" "
if [[ \"\$*\" == *'head -1000'* ]]; then
  echo 'initial disk state version: 30.0.0'
  echo 'running state version: 30.0.0'
  exit 0
fi
if [[ \"\$*\" == *'--tail 200'* ]]; then
  echo 'current_height=Height(2000100)'
  exit 0
fi
if [[ \"\$*\" == *'images list'* ]]; then
  echo '2000000'
  exit 0
fi
if [[ \"\$*\" == *'images create'* ]]; then
  echo 'unexpected create' > '${t4}/created'
  exit 1
fi
exit 1
"
if run_image_script "${t4}" \
  NEEDS_ZEBRA_STATE="true" \
  DISK_SUFFIX="tip" \
  CACHED_DISK_NAME="zebrad-cache-main-1111111-v30-mainnet-tip-010203" \
  HEIGHT_GREP_TEXT='current_height.*=.*Height.*\(' >/dev/null 2>&1; then
  if [[ ! -e "${t4}/created" && ! -e "${t4}/image_name" ]]; then
    pass "create-state-image skips update image when progress is below limit"
  else
    fail "create-state-image should not create image below update limit"
  fi
else
  fail "create-state-image should exit 0 when skipping update image"
fi

# 5. Update job saves image on major version upgrade even when height delta is small.
t5="${tmp_root}/t5"
mkdir -p "${t5}"
make_fake_gcloud "${t5}" "
if [[ \"\$*\" == *'head -1000'* ]]; then
  echo 'initial disk state version: 29.0.0'
  echo 'running state version: 30.0.0'
  exit 0
fi
if [[ \"\$*\" == *'--tail 200'* ]]; then
  echo 'current_height=Height(2000050)'
  exit 0
fi
if [[ \"\$*\" == *'images list'* ]]; then
  echo '2000000'
  exit 0
fi
if [[ \"\$*\" == *'images create'* ]]; then
  printf '%s\n' \"\$*\" > '${t5}/create_args'
  exit 0
fi
exit 1
"
if run_image_script "${t5}" \
  NEEDS_ZEBRA_STATE="true" \
  DISK_SUFFIX="tip" \
  CACHED_DISK_NAME="zebrad-cache-main-1111111-v29-mainnet-tip-010203" \
  HEIGHT_GREP_TEXT='current_height.*=.*Height.*\(' >/dev/null 2>&1; then
  img="$(cat "${t5}/image_name")"
  if [[ "${img}" =~ -v30-testnet-tip-u-[0-9]{6}$ ]]; then
    pass "create-state-image forces save on major DB format upgrade"
  else
    fail "expected -u image on major DB upgrade, got '${img}'"
  fi
else
  fail "create-state-image should succeed on major DB format upgrade"
fi

# 6. Missing sync height fails cleanly.
t6="${tmp_root}/t6"
mkdir -p "${t6}"
make_fake_gcloud "${t6}" "
if [[ \"\$*\" == *'head -1000'* ]]; then
  echo 'creating new database'
  echo 'running state version: 30.0.0'
  exit 0
fi
if [[ \"\$*\" == *'--tail 200'* ]]; then
  echo 'no height line here'
  exit 0
fi
exit 1
"
if run_image_script "${t6}" >/dev/null 2>&1; then
  fail "create-state-image should fail when sync height is missing"
else
  pass "create-state-image fails when sync height is missing from logs"
fi

# 7. gcp-create-instance.sh fails over on stockout, cleans up partial zone, sets block-project-ssh-keys and max-run-duration.
t7="${tmp_root}/t7"
mkdir -p "${t7}"
make_fake_gcloud "${t7}" "
printf '%s\n' \"\$*\" >> '${t7}/gcloud_calls'
if [[ \"\$*\" == *'create-with-container'* && \"\$*\" == *'us-east1-b'* ]]; then
  echo 'ERROR: ZONE_RESOURCE_POOL_EXHAUSTED in us-east1-b' >&2
  exit 1
fi
exit 0
"
out="${t7}/output"
: > "${out}"
if PATH="${t7}/bin:${PATH}" \
  INSTANCE_NAME="sync-full-mainnet-205255683-1234567" \
  DISK_NAME="sync-full-mainnet-dsk-205255683-1234567" \
  PRIMARY_ZONE="us-east1-b" \
  FALLBACK_ZONES="us-east1-b us-east1-c" \
  RETRY_BACKOFF_SECONDS="0" \
  MACHINE_TYPE="n2-standard-8" \
  CONTAINER_IMAGE="us-east1-docker.pkg.dev/proj/repo/img:sha-abcdef1" \
  CONTAINER_ENV="ZEBRA_NETWORK__NETWORK=Mainnet" \
  ZEBRA_STATE_DIR="/home/zebra/.cache/zebra" \
  LWD_STATE_DIR="/home/zebra/.cache/lwd" \
  TEST_ID="sync-full-mainnet" \
  APP_NAME="zebrad" \
  WORKFLOW_ENVIRONMENT="stage" \
  NETWORK="mainnet" \
  GITHUB_REF_SLUG_URL="main" \
  GITHUB_SHA_SHORT="abcdef1" \
  GCP_SUBNETWORK="projects/net/regions/us-east1/subnetworks/dev" \
  GCP_DEPLOYMENTS_SA="ci@proj.iam.gserviceaccount.com" \
  IS_LONG_TEST="true" \
  MAX_RUN_DURATION="3d" \
  STARTUP_SCRIPT="${repository_root}/.github/workflows/scripts/gcp-vm-startup-script.sh" \
  GITHUB_OUTPUT="${out}" \
  "${instance_script}" >/dev/null 2>&1; then
  if [[ "$(cat "${out}")" == "instance_zone=us-east1-c" ]] \
    && grep -q 'block-project-ssh-keys=true' "${t7}/gcloud_calls" \
    && grep -q -- '--max-run-duration=3d --instance-termination-action=STOP' "${t7}/gcloud_calls" \
    && grep -q 'instances delete sync-full-mainnet-205255683-1234567 --zone=us-east1-b' "${t7}/gcloud_calls"; then
    pass "create-instance fails over on stockout with ephemeral SSH metadata and max-run-duration"
  else
    fail "create-instance output/calls mismatch: out='$(cat "${out}")' calls='$(cat "${t7}/gcloud_calls")'"
  fi
else
  fail "create-instance should succeed after failing over to us-east1-c"
fi

# 8. gcp-create-instance.sh stops immediately on non-capacity error without trying fallback zones.
t8="${tmp_root}/t8"
mkdir -p "${t8}"
make_fake_gcloud "${t8}" "
printf '%s\n' \"\$*\" >> '${t8}/gcloud_calls'
if [[ \"\$*\" == *'create-with-container'* ]]; then
  echo 'ERROR: INVALID_ARGUMENT: bad machine type' >&2
  exit 1
fi
exit 0
"
if PATH="${t8}/bin:${PATH}" \
  INSTANCE_NAME="sync-full-mainnet-205255683-1234567" \
  DISK_NAME="sync-full-mainnet-dsk-205255683-1234567" \
  PRIMARY_ZONE="us-east1-b" \
  FALLBACK_ZONES="us-east1-b us-east1-c" \
  RETRY_BACKOFF_SECONDS="0" \
  MACHINE_TYPE="bad-type" \
  CONTAINER_IMAGE="us-east1-docker.pkg.dev/proj/repo/img:sha-abcdef1" \
  CONTAINER_ENV="ZEBRA_NETWORK__NETWORK=Mainnet" \
  ZEBRA_STATE_DIR="/home/zebra/.cache/zebra" \
  LWD_STATE_DIR="/home/zebra/.cache/lwd" \
  TEST_ID="sync-full-mainnet" \
  APP_NAME="zebrad" \
  WORKFLOW_ENVIRONMENT="stage" \
  NETWORK="mainnet" \
  GITHUB_REF_SLUG_URL="main" \
  GITHUB_SHA_SHORT="abcdef1" \
  GCP_SUBNETWORK="projects/net/regions/us-east1/subnetworks/dev" \
  GCP_DEPLOYMENTS_SA="ci@proj.iam.gserviceaccount.com" \
  IS_LONG_TEST="false" \
  STARTUP_SCRIPT="${repository_root}/.github/workflows/scripts/gcp-vm-startup-script.sh" \
  "${instance_script}" >/dev/null 2>&1; then
  fail "create-instance should fail on non-capacity error"
else
  if ! grep -q 'us-east1-c' "${t8}/gcloud_calls"; then
    pass "create-instance aborts immediately on non-capacity error"
  else
    fail "create-instance should not try fallback zones on non-capacity error"
  fi
fi

if [[ "${failures}" -gt 0 ]]; then
  echo "${failures} test(s) failed" >&2
  exit 1
fi
echo "All gcp-create-state-image / gcp-create-instance tests passed."
