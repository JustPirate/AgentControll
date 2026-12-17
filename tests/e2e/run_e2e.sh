#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

BUILD_MODE="auto"
SELF_TEST=0
TIER="all"
VERBOSE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --build)
      BUILD_MODE="force"
      shift
      ;;
    --no-build)
      BUILD_MODE="never"
      shift
      ;;
    --self-test)
      SELF_TEST=1
      shift
      ;;
    --tier)
      if [[ $# -lt 2 ]]; then
        echo "ERROR: --tier requires an argument: {1,2,3,4,all}" >&2
        exit 2
      fi
      TIER="$2"
      shift 2
      ;;
    -v|--verbose)
      VERBOSE="-v"
      shift
      ;;
    -h|--help)
      cat <<'USAGE'
Usage: tests/e2e/run_e2e.sh [OPTIONS]

Options:
  --build         Build workspace binaries (ac, agentcontrold) before running
  --no-build      Never auto-build; fail if binaries are not found
  --self-test     Run harness self-tests and baseline smoke tests (test_harness_self.py)
  --tier <T>      Run specific tier: 1, 2, 3, 4, or all (default: all)
  -v, --verbose   Verbose unittest output
  -h, --help      Show this help message
USAGE
      exit 0
      ;;
    *)
      echo "ERROR: Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

find_bin() {
  local name="$1"
  local env_val="${2:-}"
  if [[ -n "$env_val" ]]; then
    if [[ -f "$env_val" && -x "$env_val" ]]; then
      echo "$env_val"
      return 0
    fi
    echo "ERROR: Explicit binary override for ${name} does not exist or is not executable: ${env_val}" >&2
    return 2
  fi
  local candidates=()
  if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
    candidates+=("${CARGO_TARGET_DIR}/debug/${name}")
  fi
  candidates+=("$HOME/.cache/ac-target/debug/${name}")
  candidates+=("${REPO_ROOT}/target/debug/${name}")

  for c in "${candidates[@]}"; do
    if [[ -f "$c" && -x "$c" ]]; then
      echo "$c"
      return 0
    fi
  done
  return 1
}

build_bins() {
  local target_dir="${CARGO_TARGET_DIR:-$HOME/.cache/ac-target}"
  echo "[run_e2e] Building workspace binaries with CARGO_TARGET_DIR=${target_dir}..." >&2
  CARGO_TARGET_DIR="$target_dir" CARGO_INCREMENTAL=0 cargo build --workspace --bins --manifest-path "${REPO_ROOT}/Cargo.toml"
}

if [[ -n "${AC_BIN:-}" && ( ! -f "$AC_BIN" || ! -x "$AC_BIN" ) ]]; then
  echo "ERROR: AC_BIN=${AC_BIN} does not exist or is not executable" >&2
  exit 1
fi
if [[ -n "${AGENTCONTROLD_BIN:-}" && ( ! -f "$AGENTCONTROLD_BIN" || ! -x "$AGENTCONTROLD_BIN" ) ]]; then
  echo "ERROR: AGENTCONTROLD_BIN=${AGENTCONTROLD_BIN} does not exist or is not executable" >&2
  exit 1
fi

if [[ "$BUILD_MODE" == "force" ]]; then
  build_bins
fi

FOUND_AC="$(find_bin ac "${AC_BIN:-}" || true)"
FOUND_DAEMON="$(find_bin agentcontrold "${AGENTCONTROLD_BIN:-}" || true)"

if [[ -z "$FOUND_AC" || -z "$FOUND_DAEMON" ]]; then
  if [[ "$BUILD_MODE" == "never" ]]; then
    echo "ERROR: Could not locate ac ($FOUND_AC) or agentcontrold ($FOUND_DAEMON) and --no-build was set." >&2
    exit 1
  fi
  build_bins
  FOUND_AC="$(find_bin ac "${AC_BIN:-}" || true)"
  FOUND_DAEMON="$(find_bin agentcontrold "${AGENTCONTROLD_BIN:-}" || true)"
  if [[ -z "$FOUND_AC" || -z "$FOUND_DAEMON" ]]; then
    echo "ERROR: Binaries still missing after build: ac='${FOUND_AC}' agentcontrold='${FOUND_DAEMON}'" >&2
    exit 1
  fi
fi

export AC_BIN="$FOUND_AC"
export AGENTCONTROLD_BIN="$FOUND_DAEMON"
export PYTHONPATH="${SCRIPT_DIR}${PYTHONPATH:+:${PYTHONPATH}}"
export PYTHONDONTWRITEBYTECODE=1

echo "[run_e2e] Using AC_BIN=${AC_BIN}"
echo "[run_e2e] Using AGENTCONTROLD_BIN=${AGENTCONTROLD_BIN}"

TEST_MODULES=()
if [[ "$SELF_TEST" -eq 1 ]]; then
  TEST_MODULES+=("test_harness_self")
else
  case "$TIER" in
    1) TEST_MODULES=("test_tier1_features") ;;
    2) TEST_MODULES=("test_tier2_boundaries") ;;
    3) TEST_MODULES=("test_tier3_pairwise") ;;
    4) TEST_MODULES=("test_tier4_scenarios") ;;
    all)
      TEST_MODULES=(
        "test_tier1_features"
        "test_tier2_boundaries"
        "test_tier3_pairwise"
        "test_tier4_scenarios"
      )
      ;;
    *)
      echo "ERROR: Invalid --tier '${TIER}' (expected 1, 2, 3, 4, or all)" >&2
      exit 2
      ;;
  esac
fi

cd "$SCRIPT_DIR"
exec python3 -m unittest ${VERBOSE} "${TEST_MODULES[@]}"
