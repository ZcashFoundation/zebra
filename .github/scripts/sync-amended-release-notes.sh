#!/usr/bin/env bash
# Checks whether `main` holds an amended post-release `zebrad` release record
# newer than `target_sha`, strictly validates and renders it, and writes the
# stripped release body so `release.yml` (`operation=resume`) keeps amendments.

set -euo pipefail

if [[ $# -ne 5 ]]; then
  echo "Usage: $0 <release-source-dir> <main-source-dir> <target-sha> <version> <out-body-file>" >&2
  exit 2
fi

release_dir="$1"
main_dir="$2"
target_sha="$3"
version="$4"
out_body_file="$5"

if [[ ! "${version}" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.]+)?$ ]]; then
  echo "::error::Invalid zebrad version '${version}'." >&2
  exit 1
fi

emit_output() {
  local key="$1"
  local val="$2"
  printf '%s=%s\n' "${key}" "${val}"
  if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    printf '%s=%s\n' "${key}" "${val}" >> "${GITHUB_OUTPUT}"
  fi
}

if ! git -C "${main_dir}" merge-base --is-ancestor "${target_sha}" HEAD >/dev/null 2>&1; then
  echo "::error::Target commit ${target_sha} is not an ancestor of main HEAD; refusing to override release notes." >&2
  exit 1
fi

main_record="${main_dir}/.github/release-notes/zebrad/v${version}.json"
if [[ ! -f "${main_record}" ]]; then
  echo "No release record at ${main_record}; keeping target release notes."
  emit_output "amended" "false"
  exit 0
fi

rel_record="${release_dir}/.github/release-notes/zebrad/v${version}.json"
if [[ -f "${rel_record}" ]] && cmp -s "${rel_record}" "${main_record}"; then
  echo "Main release record matches target commit ${target_sha}; no amendment to reapply."
  emit_output "amended" "false"
  exit 0
fi

workdir="$(mktemp -d)"
trap 'rm -rf "${workdir}"' EXIT

rendered="${workdir}/zebrad.md"
candidate_body="${workdir}/release-body.md"
renderer="${main_dir}/.github/scripts/render-release-notes.py"

python3 "${renderer}" \
  --record "${main_record}" \
  --expected-version "${version}" \
  --github-out "${rendered}"
python3 "${renderer}" \
  --record "${main_record}" \
  --expected-version "${version}" \
  --github-out "${rendered}" \
  --check \
  --strict \
  --print-metrics

if [[ "$(head -n 1 "${rendered}")" != "# Zebra ${version}" ]]; then
  echo "::error::Expected line 1 of rendered release notes to be '# Zebra ${version}'." >&2
  exit 1
fi

# Match cargo-release notesHeadingTemplate (`# Zebra {version}`), which strips lines 1-2.
sed -n '3,$p' "${rendered}" > "${candidate_body}"

rel_notes="${release_dir}/.github/release-notes/zebrad.md"
if [[ -f "${rel_notes}" ]] && [[ "$(head -n 1 "${rel_notes}")" == "# Zebra ${version}" ]]; then
  rel_body="${workdir}/target-body.md"
  sed -n '3,$p' "${rel_notes}" > "${rel_body}"
  if cmp -s "${rel_body}" "${candidate_body}"; then
    echo "Rendered release body matches target commit ${target_sha}; no amendment needed."
    emit_output "amended" "false"
    exit 0
  fi
fi

mkdir -p "$(dirname "${out_body_file}")"
cp "${candidate_body}" "${out_body_file}"
emit_output "amended" "true"
emit_output "body_path" "${out_body_file}"
