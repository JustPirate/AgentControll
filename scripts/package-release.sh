#!/usr/bin/env bash
# Package AgentControll release binaries into archives (.tar.gz / .zip) with SHA256 checksums
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

VERSION="${1:-$(grep -m 1 '^version = ' "${REPO_ROOT}/Cargo.toml" | awk -F '"' '{print $2}')}"
TARGET="${2:-$(rustc -vV | sed -n 's|host: ||p')}"
DIST_DIR="${DIST_DIR:-${REPO_ROOT}/dist}"


echo "=========================================================="
echo "Packaging AgentControll v${VERSION} for target ${TARGET}"
echo "=========================================================="

mkdir -p "${DIST_DIR}"

CARGO_TARGET_FLAG=""
TARGET_DIR="${REPO_ROOT}/target"
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  TARGET_DIR="${CARGO_TARGET_DIR}"
fi

HOST_TARGET="$(rustc -vV | sed -n 's|host: ||p')"
BIN_DIR="${TARGET_DIR}/release"
if [ "${TARGET}" != "${HOST_TARGET}" ]; then
  CARGO_TARGET_FLAG="--target ${TARGET}"
  BIN_DIR="${TARGET_DIR}/${TARGET}/release"
fi

echo "Building release binaries..."
# Build without incremental compilation to save disk space
CARGO_INCREMENTAL=0 cargo build --release --workspace ${CARGO_TARGET_FLAG}

IS_WINDOWS=0
BIN_EXT=""
case "${TARGET}" in
  *-windows-*)
    IS_WINDOWS=1
    BIN_EXT=".exe"
    ;;
esac

BASE_BINARIES=("agentcontroll" "agent-control" "ac" "agentcontrold")
BINARIES=()
for bin in "${BASE_BINARIES[@]}"; do
  BIN_FILE="${bin}${BIN_EXT}"
  if [ ! -f "${BIN_DIR}/${BIN_FILE}" ]; then
    echo "Error: Binary '${BIN_DIR}/${BIN_FILE}' not found." >&2
    exit 1
  fi
  BINARIES+=("${BIN_FILE}")
done

if [ "${IS_WINDOWS}" -eq 1 ]; then
  ARCHIVE_NAME="agentcontroll-v${VERSION}-${TARGET}.zip"
  ARCHIVE_PATH="${DIST_DIR}/${ARCHIVE_NAME}"
  rm -f "${ARCHIVE_PATH}"

  echo "Creating zip archive: ${ARCHIVE_PATH}"
  if command -v zip >/dev/null 2>&1; then
    (cd "${BIN_DIR}" && zip -q "${ARCHIVE_PATH}" "${BINARIES[@]}")
  elif command -v 7z >/dev/null 2>&1; then
    (cd "${BIN_DIR}" && 7z a -tzip "${ARCHIVE_PATH}" "${BINARIES[@]}" >/dev/null)
  elif command -v powershell.exe >/dev/null 2>&1; then
    WIN_ARCHIVE="${ARCHIVE_PATH}"
    WIN_BIN_DIR="${BIN_DIR}"
    if command -v cygpath >/dev/null 2>&1; then
      WIN_ARCHIVE="$(cygpath -w "${ARCHIVE_PATH}")"
      WIN_BIN_DIR="$(cygpath -w "${BIN_DIR}")"
    fi
    FILES_LIST=""
    for bin_file in "${BINARIES[@]}"; do
      if [ -n "${FILES_LIST}" ]; then
        FILES_LIST="${FILES_LIST}, "
      fi
      FILES_LIST="${FILES_LIST}'${WIN_BIN_DIR}\\${bin_file}'"
    done
    powershell.exe -NoProfile -NonInteractive -Command "Compress-Archive -Path ${FILES_LIST} -DestinationPath '${WIN_ARCHIVE}' -Force"
  elif command -v python3 >/dev/null 2>&1; then
    (cd "${BIN_DIR}" && python3 -m zipfile -c "${ARCHIVE_PATH}" "${BINARIES[@]}")
  else
    echo "Error: No zip tool (zip, 7z, powershell.exe, python3) found to create ${ARCHIVE_NAME}." >&2
    exit 1
  fi
else
  ARCHIVE_NAME="agentcontroll-v${VERSION}-${TARGET}.tar.gz"
  ARCHIVE_PATH="${DIST_DIR}/${ARCHIVE_NAME}"

  echo "Creating tarball: ${ARCHIVE_PATH}"
  tar -czf "${ARCHIVE_PATH}" -C "${BIN_DIR}" "${BINARIES[@]}"
fi

echo "Generating SHA256 checksum..."
cd "${DIST_DIR}"
CHECKSUM_LINE=""
if command -v sha256sum >/dev/null 2>&1; then
  CHECKSUM_LINE="$(sha256sum "${ARCHIVE_NAME}")"
elif command -v shasum >/dev/null 2>&1; then
  CHECKSUM_LINE="$(shasum -a 256 "${ARCHIVE_NAME}")"
elif command -v powershell.exe >/dev/null 2>&1; then
  HASH="$(powershell.exe -NoProfile -NonInteractive -Command "(Get-FileHash -Algorithm SHA256 '${ARCHIVE_NAME}').Hash.ToLower()" | tr -d '\r')"
  CHECKSUM_LINE="${HASH}  ${ARCHIVE_NAME}"
fi
if [ -n "${CHECKSUM_LINE}" ]; then
  TMP_SUMS="${DIST_DIR}/SHA256SUMS.tmp.$$"
  : > "${TMP_SUMS}"
  if [ -f SHA256SUMS ]; then
    while IFS= read -r line || [ -n "$line" ]; do
      [ -z "$line" ] && continue
      cand_hash="${line%%[[:space:]]*}"
      cand_rest="${line#"$cand_hash"}"
      cand_rest="${cand_rest#"${cand_rest%%[![:space:]]*}"}"
      cand_file="${cand_rest#\*}"
      if [ "$cand_file" != "$ARCHIVE_NAME" ]; then
        printf '%s\n' "$line" >> "${TMP_SUMS}"
      fi
    done < SHA256SUMS
  fi
  printf '%s\n' "${CHECKSUM_LINE}" >> "${TMP_SUMS}"
  mv -f "${TMP_SUMS}" SHA256SUMS
fi

echo "Release package created successfully:"
ls -lh "${ARCHIVE_PATH}"
echo "Checksum recorded in ${DIST_DIR}/SHA256SUMS"
