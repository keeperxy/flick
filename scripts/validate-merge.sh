#!/usr/bin/env bash
# Validate a merge once: cheap checks first, then every test, then a check of
# release-only code. Logs are kept, so a result never needs a second run, and
# sources that already passed on this machine are not built and tested again.
#
# Written for macOS's /bin/bash 3.2.
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: scripts/validate-merge.sh [--force]

Runs, in this order, stopping at the first failure:
  1. conflict markers, whitespace errors, formatting, and on macOS the Metal
     toolchain, which take seconds
  2. every test, which also builds and links the app: cargo test --all-targets
  3. release-only code: cargo check --release --package flick

It does not make a release build. scripts/package-macos.sh does that when the
merge is packaged.

Logs go to target/validation/. If the same sources already passed on this
machine, it says so and stops; --force runs everything again.

Tests run with FLICK_AUDIO=null. Extra Cargo settings, such as
CARGO_BUILD_JOBS, are passed through the environment.
USAGE
}

force=false
case ${1:-} in
  '') ;;
  --force) force=true ;;
  -h|--help) usage; exit 0 ;;
  *) usage >&2; exit 2 ;;
esac

cd "$(dirname "${BASH_SOURCE[0]}")/.."
export FLICK_AUDIO=${FLICK_AUDIO:-null}
logs=${CARGO_TARGET_DIR:-target}/validation
mkdir -p "$logs"

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

# ------------------------------------------------------------ cheap checks

if [[ -n $(git ls-files --unmerged) ]]; then die 'The merge still has conflicts.'; fi
if git grep -nE '^(<<<<<<<|>>>>>>>) ' -- '*.rs' '*.toml' '*.lock' '*.yml'; then
  die 'Conflict markers are left in the files above.'
fi
git diff --check HEAD -- '*.rs' '*.toml' || die 'Fix the whitespace errors above.'
cargo fmt --all -- --check > "$logs/fmt.log" 2>&1 \
  || die "Formatting differs; run cargo fmt --all. See $logs/fmt.log"
if [[ $(uname -s) == Darwin ]]; then
  # xcrun --find succeeds even when the toolchain itself is not downloaded.
  xcrun metal --version > /dev/null 2>&1 \
    || die 'The Metal toolchain is missing; run xcodebuild -downloadComponent MetalToolchain'
fi

# --------------------------------------------- what the tests and check read

# The tree of everything that goes into the build, uncommitted and untracked
# files included, without touching the real index. Documentation is left out,
# so recording the result does not ask for another run.
index=$(mktemp "${TMPDIR:-/tmp}/flick-validate.XXXXXX")
trap 'rm -f "$index"' EXIT
cp "$(git rev-parse --git-path index)" "$index"
GIT_INDEX_FILE=$index git add --all
sources=$(GIT_INDEX_FILE=$index git ls-files --stage -- \
  apps/desktop apps/serve apps/website/src/player crates packages vendor \
  scripts .cargo Cargo.toml Cargo.lock rust-toolchain.toml | git hash-object --stdin)
passed=$logs/passed-$sources

if [[ $force == false && -f $passed ]]; then
  printf 'These sources already passed on this machine:\n'
  cat "$passed"
  printf 'Use --force to run again.\n'
  exit 0
fi

# ----------------------------------------------------------- tests and check

started=$(date '+%Y-%m-%d %H:%M:%S')
test_command='cargo test --locked --all-targets --no-fail-fast'
check_command='cargo check --locked --release --package flick'

printf '==> %s\n    log: %s\n' "$test_command" "$logs/test.log"
if ! $test_command > "$logs/test.log" 2>&1; then
  grep -E '^error|FAILED|panicked at' "$logs/test.log" | sort -u | head -40 >&2 || true
  printf '\nRepeat only what failed while fixing it, for example:\n' >&2
  printf '  cargo test --locked --package flick --bin flick NAME\n' >&2
  die "The tests failed or did not build. The full output is in $logs/test.log"
fi
printf '==> %s\n    log: %s\n' "$check_command" "$logs/check.log"
if ! $check_command > "$logs/check.log" 2>&1; then
  tail -n 40 "$logs/check.log" >&2
  die "The release check failed. The full output is in $logs/check.log"
fi

totals=$(awk '
  /^test result:/ { passed += $4; failed += $6; ignored += $8 }
  END { print passed " passed, " failed " failed, " ignored " ignored" }
' "$logs/test.log")
{
  printf '  started:  %s\n  commit:   %s\n' "$started" "$(git describe --always --dirty)"
  printf '  sources:  %s\n' "$sources"
  printf '  tests:    %s\n            %s\n' "$test_command" "$totals"
  printf '  check:    %s\n' "$check_command"
} > "$passed"
printf 'Passed:\n'
cat "$passed"
