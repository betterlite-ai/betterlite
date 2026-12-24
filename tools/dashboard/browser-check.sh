#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
browser="${root}/tools/dashboard/browser"
tests="${root}/tools/dashboard-browser/tests"
layout="${root}/target/dashboard/layout"

fail() {
  printf 'browser-check.sh: %s\n' "$1" >&2
  exit 1
}

test_args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --test)
      [[ $# -ge 2 ]] || fail '--test needs a test binary name'
      [[ -f "${tests}/$2.rs" ]] || fail "no test binary $2 in tools/dashboard-browser/tests"
      test_args=(--test "$2")
      shift 2
      ;;
    *) fail 'usage: browser-check.sh [--test <binary>]' ;;
  esac
done

# the browser tool and its Chromium are locked apart from the dashboard's own npm lock
export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-${root}/target/dashboard/browsers}"
(cd "${browser}" && npm ci --no-audit --no-fund)
playwright=("${browser}/node_modules/.bin/playwright")
uid="$(id -u)"
# as root, as in the CI container, Playwright installs the Chromium system libraries too
if [[ ${uid} == 0 ]]; then
  "${playwright[@]}" install --with-deps chromium
else
  "${playwright[@]}" install chromium
fi

# every spec in the package, later page specs included, passes the strict checks before any browser runs
(cd "${browser}" && node_modules/.bin/tsc --noEmit -p . && node_modules/.bin/eslint . && node_modules/.bin/prettier --check .)

# a fresh binary and bundle every run: an earlier task's target directory is never an input CI can assume
cargo build --locked -p betterlite --bin betterlite
bash "${root}/tools/dashboard/build.sh" build
rm -rf "${layout}"
mkdir -p "${layout}"
cp "${root}/target/debug/betterlite" "${layout}/betterlite"
node "${root}/tools/dashboard/install.mjs" --bundle "${root}/target/dashboard/dist" --bin "${layout}/betterlite"

export BETTERLITE_DASHBOARD_BIN="${layout}/betterlite"
cargo nextest run --locked -p betterlite-dashboard-browser --ignore-default-filter --no-tests=fail "${test_args[@]}"
