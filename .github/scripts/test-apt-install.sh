#!/usr/bin/env bash
# Tests when apt-install.sh accepts an install that apt-get reported as failed,
# using stand-ins for sudo, apt-get, dpkg, and dpkg-query.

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

# Update and download succeed. The install fails when INSTALL_FAILS is set,
# as it does when the timeout kills apt-get.
cat >"${stubs}/apt-get" <<'EOF'
#!/usr/bin/env bash
case " $* " in
  *" --download-only "* | *" update "*) exit 0 ;;
esac
[ -z "${INSTALL_FAILS:-}" ]
EOF

cat >"${stubs}/dpkg" <<'EOF'
#!/usr/bin/env bash
printf '%s' "${AUDIT_OUTPUT:-}"
exit "${AUDIT_EXIT:-0}"
EOF

cat >"${stubs}/dpkg-query" <<'EOF'
#!/usr/bin/env bash
if [ "${!#}" = "${UNFINISHED_PACKAGE:-}" ]; then
  printf 'install ok unpacked'
else
  printf 'install ok installed'
fi
EOF

chmod +x "${stubs}"/*

expect() {
	local expected="$1" description="$2"
	shift 2
	if env PATH="${stubs}:${PATH}" "$@" "$install" clang protobuf-compiler >/dev/null 2>&1; then
		actual=pass
	else
		actual=fail
	fi
	if [ "$actual" = "$expected" ]; then
		echo "ok: ${description}"
	else
		echo "FAILED: ${description}: expected ${expected}, got ${actual}" >&2
		failures=$((failures + 1))
	fi
}

expect pass "install succeeds"
expect pass "install fails after every package is installed" INSTALL_FAILS=1
expect fail "install fails with a requested package unpacked" \
	INSTALL_FAILS=1 UNFINISHED_PACKAGE=clang
expect fail "install fails with a dependency half-configured" \
	INSTALL_FAILS=1 AUDIT_OUTPUT="libclang1-18 is only half configured"
expect fail "install fails with a trigger still pending" \
	INSTALL_FAILS=1 AUDIT_OUTPUT="libc-bin is awaiting trigger processing"
expect fail "install fails and dpkg --audit errors" INSTALL_FAILS=1 AUDIT_EXIT=2

if [ "$failures" -ne 0 ]; then
	echo "${failures} apt-install.sh test(s) failed" >&2
	exit 1
fi
