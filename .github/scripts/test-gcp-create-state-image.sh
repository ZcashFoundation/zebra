#!/usr/bin/env bash
# Offline regression tests for gcp-create-state-image.sh using a single env-driven gcloud stub.

set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
image_script="${repo_root}/.github/workflows/scripts/gcp-create-state-image.sh"

tmp_root="$(mktemp -d)"
trap 'rm -rf "${tmp_root}"' EXIT

cid="0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
failures=0

mkdir -p "${tmp_root}/bin"
cat > "${tmp_root}/bin/gcloud" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$*" in
  *"head -1000"*)  printf '%b\n' "${FAKE_HEAD_LOGS}" ;;
  *"--tail 200"*)  printf '%b\n' "${FAKE_TAIL_LOGS}" ;;
  *"images list"*) printf '%s\n' "${FAKE_ORIG_HEIGHT:-0}" ;;
  *"images create"*)
    printf '%s\n' "$*" > "${FAKE_CREATE_ARGS}"
    ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${tmp_root}/bin/gcloud"

expect_image() {
  local expected_status="$1" expected_regex="$2" desc="$3"
  shift 3
  local out="${tmp_root}/out-${RANDOM}" args="${tmp_root}/args-${RANDOM}"
  : > "${out}"
  rm -f "${args}"
  if env PATH="${tmp_root}/bin:${PATH}" \
    INSTANCE_NAME="sync-to-mandatory-checkpoint-205255683-1000000" \
    ZONE="us-east1-c" CONTAINER_ID="${cid}" \
    DISK_NAME="sync-to-mandatory-checkpoint-dsk-205255683-1000000" \
    NETWORK="Testnet" DISK_PREFIX="zebrad-cache" DISK_SUFFIX="checkpoint" \
    TEST_ID="sync-to-mandatory-checkpoint" APP_NAME="zebrad" \
    NEEDS_ZEBRA_STATE="false" NEEDS_LWD_STATE="false" FORCE_SAVE_TO_DISK="false" \
    CACHED_DISK_NAME="" STATE_VERSION="30" \
    HEIGHT_GREP_TEXT='flushing database to disk .*height.*=.*Height.*\(' \
    GITHUB_SHA="abcdef1234567890abcdef1234567890abcdef12" \
    GITHUB_REF_SLUG_URL="main" GITHUB_REF_POINT_SLUG_URL="main" \
    GITHUB_REPOSITORY="ZcashFoundation/zebra" GITHUB_REPOSITORY_ID="205255683" \
    GITHUB_OUTPUT="${out}" FAKE_CREATE_ARGS="${args}" \
    FAKE_HEAD_LOGS='creating new database\nrunning state version: 30.0.0' \
    FAKE_TAIL_LOGS='flushing database to disk height=Height(1028499)' \
    "$@" "${image_script}" >/dev/null 2>&1; then
    actual=pass
  else
    actual=fail
  fi
  local got_out
  got_out="$(cat "${out}")"
  if [[ "${actual}" == "${expected_status}" ]] \
    && { [[ "${expected_regex}" == "NONE" && -z "${got_out}" && ! -e "${args}" ]] \
      || [[ "${expected_regex}" != "NONE" && "${got_out}" =~ ${expected_regex} ]]; }; then
    echo "ok: ${desc}"
  else
    echo "FAILED: ${desc}: status=${actual} (want ${expected_status}), out='${got_out}' (want /${expected_regex}/)" >&2
    failures=$((failures + 1))
  fi
}

expect_image pass '^image_name=zebrad-cache-main-abcdef1-v30-testnet-checkpoint-[0-9]{6}$' \
  "fresh DB creates named image and emits GITHUB_OUTPUT"

expect_image pass '^image_name=zebrad-cache-r999888-abcdef1-v30-testnet-checkpoint-[0-9]{6}$' \
  "fork repository uses r<repo-id> scope" \
  GITHUB_REPOSITORY="someone/zebra" GITHUB_REPOSITORY_ID="999888"

expect_image pass '^image_name=zebrad-cache-br12345-abcdef1-v30-testnet-checkpoint-[0-9]{6}$' \
  "r<digits> branch slug in upstream repo gets 'b' prefix" \
  GITHUB_REF_POINT_SLUG_URL="r12345"

expect_image pass NONE \
  "update job skips image creation below block update limit" \
  NEEDS_ZEBRA_STATE="true" DISK_SUFFIX="tip" \
  CACHED_DISK_NAME="zebrad-cache-main-1111111-v30-mainnet-tip-010203" \
  HEIGHT_GREP_TEXT='current_height.*=.*Height.*\(' \
  FAKE_HEAD_LOGS='initial disk state version: 30.0.0\nrunning state version: 30.0.0' \
  FAKE_TAIL_LOGS='current_height=Height(2000100)' FAKE_ORIG_HEIGHT="2000000"

expect_image pass '^image_name=zebrad-cache-main-abcdef1-v30-testnet-tip-u-[0-9]{6}$' \
  "update job forces save on major DB format upgrade" \
  NEEDS_ZEBRA_STATE="true" DISK_SUFFIX="tip" \
  CACHED_DISK_NAME="zebrad-cache-main-1111111-v29-mainnet-tip-010203" \
  HEIGHT_GREP_TEXT='current_height.*=.*Height.*\(' \
  FAKE_HEAD_LOGS='initial disk state version: 29.0.0\nrunning state version: 30.0.0' \
  FAKE_TAIL_LOGS='current_height=Height(2000050)' FAKE_ORIG_HEIGHT="2000000"

expect_image fail NONE \
  "missing sync height fails cleanly" \
  FAKE_TAIL_LOGS='no height line here'

if [[ "${failures}" -ne 0 ]]; then
  echo "${failures} test(s) failed" >&2
  exit 1
fi
