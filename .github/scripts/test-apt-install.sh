#!/usr/bin/env bash
# Tests which apt-get failures apt-install.sh tolerates, retries, or reports,
# using stand-ins for sudo, timeout, and apt-get.

set -euo pipefail

repository_root="$(git rev-parse --show-toplevel)"
install="${repository_root}/.github/scripts/apt-install.sh"
stubs="$(mktemp -d)"
trap 'rm -rf "$stubs"' EXIT

failures=0

cat >"${stubs}/sudo" <<'EOF'
#!/usr/bin/env bash
exec "$@"
EOF

# Stands in for `timeout --kill-after=10s <seconds>s <command>...` without
# waiting: an install that needs longer than its limit is killed.
cat >"${stubs}/timeout" <<'EOF'
#!/usr/bin/env bash
limit="${2%s}"
shift 2
case " $* " in
  *" --download-only "* | *" update "*) ;;
  *) [ "${INSTALL_SECONDS:-5}" -le "$limit" ] || { echo install >>"$CALLS"; exit 124; } ;;
esac
exec "$@"
EOF

cat >"${stubs}/apt-get" <<'EOF'
#!/usr/bin/env bash
case " $* " in
  *" update "*) step=update ;;
  *" --download-only "*) step=download ;;
  *) step=install ;;
esac
echo "$step" >>"$CALLS"
times_to_fail="FAIL_${step}"
[ "$(grep -cx "$step" "$CALLS")" -gt "${!times_to_fail:-0}" ]
EOF

chmod +x "${stubs}"/*

# expect <pass|fail> <apt-get steps run> <description> [VAR=value...]
expect() {
	local expected="$1" expected_calls="$2" description="$3" actual calls
	shift 3
	: >"${stubs}/calls"
	if env PATH="${stubs}:${PATH}" CALLS="${stubs}/calls" "$@" "$install" clang >/dev/null 2>&1; then
		actual=pass
	else
		actual=fail
	fi
	calls="$(paste -sd' ' "${stubs}/calls")"
	if [ "$actual" = "$expected" ] && [ "$calls" = "$expected_calls" ]; then
		echo "ok: ${description}"
	else
		echo "FAILED: ${description}: expected ${expected} (${expected_calls}), got ${actual} (${calls})" >&2
		failures=$((failures + 1))
	fi
}

expect pass "update download install" "install succeeds"
expect pass "update download install" "a failed index update is tolerated" FAIL_update=1
expect pass "update download download install" "a failed download is retried" FAIL_download=1
expect fail "update download download" "two failed downloads fail the job" FAIL_download=2
expect pass "update download install" "a slow install has time to finish" INSTALL_SECONDS=300
expect fail "update download install" "a hung install fails without a retry" INSTALL_SECONDS=999999
expect fail "update download install" "a failed install fails without a retry" FAIL_install=1

if [ "$failures" -ne 0 ]; then
	echo "${failures} apt-install.sh test(s) failed" >&2
	exit 1
fi
