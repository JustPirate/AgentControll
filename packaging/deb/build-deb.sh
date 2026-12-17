#!/usr/bin/env bash
# Build a Debian (.deb) package for AgentControll (amd64 or arm64).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

VERSION="${1:-${VERSION:-$(grep -m 1 '^version = ' "${REPO_ROOT}/Cargo.toml" | awk -F '"' '{print $2}')}}"
VERSION="${VERSION#v}"

detect_deb_arch() {
  if command -v dpkg >/dev/null 2>&1; then
    dpkg --print-architecture
    return 0
  fi
  case "$(uname -m)" in
    x86_64|amd64) echo "amd64" ;;
    aarch64|arm64) echo "arm64" ;;
    *)
      echo "Unsupported architecture: $(uname -m)" >&2
      exit 1
      ;;
  esac
}

ARCH="${2:-${ARCH:-$(detect_deb_arch)}}"
DIST_DIR="${DIST_DIR:-${REPO_ROOT}/dist}"

if [ -n "${3:-}" ]; then
  BIN_DIR="$3"
elif [ -n "${BIN_DIR:-}" ]; then
  :
else
  TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
  case "${ARCH}" in
    amd64) RUST_TARGET="x86_64-unknown-linux-gnu" ;;
    arm64) RUST_TARGET="aarch64-unknown-linux-gnu" ;;
    *)
      echo "Unsupported Debian architecture '${ARCH}' (expected amd64 or arm64)." >&2
      exit 1
      ;;
  esac
  if [ -d "${TARGET_DIR}/${RUST_TARGET}/release" ]; then
    BIN_DIR="${TARGET_DIR}/${RUST_TARGET}/release"
  else
    BIN_DIR="${TARGET_DIR}/release"
  fi
fi

BINARIES=("agentcontroll" "agent-control" "ac" "agentcontrold")
for bin in "${BINARIES[@]}"; do
  if [ ! -f "${BIN_DIR}/${bin}" ]; then
    echo "Error: Binary '${BIN_DIR}/${bin}' not found. Build release binaries first or pass BIN_DIR." >&2
    exit 1
  fi
done

if ! command -v dpkg-deb >/dev/null 2>&1; then
  echo "Error: dpkg-deb is required to build .deb packages." >&2
  exit 1
fi

WORK_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

PKG_ROOT="${WORK_DIR}/agentcontroll_${VERSION}_${ARCH}"
mkdir -p "${PKG_ROOT}/DEBIAN" \
         "${PKG_ROOT}/usr/bin" \
         "${PKG_ROOT}/usr/share/doc/agentcontroll" \
         "${DIST_DIR}"

for bin in "${BINARIES[@]}"; do
  install -m 0755 "${BIN_DIR}/${bin}" "${PKG_ROOT}/usr/bin/${bin}"
done

if [ -f "${REPO_ROOT}/LICENSE" ]; then
  install -m 0644 "${REPO_ROOT}/LICENSE" "${PKG_ROOT}/usr/share/doc/agentcontroll/copyright"
fi
if [ -f "${REPO_ROOT}/README.md" ]; then
  install -m 0644 "${REPO_ROOT}/README.md" "${PKG_ROOT}/usr/share/doc/agentcontroll/README.md"
fi

INSTALLED_SIZE="$(du -sk "${PKG_ROOT}/usr" | awk '{print $1}')"

cat > "${PKG_ROOT}/DEBIAN/control" <<EOF
Package: agentcontroll
Version: ${VERSION}
Section: devel
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Maintainer: AgentControll contributors <https://github.com/JustPirate/AgentControll>
Homepage: https://github.com/JustPirate/AgentControll
Depends: libc6
Recommends: bubblewrap
Description: Local-first control plane for coding agents
 AgentControll is a local-first supervisor daemon, PTY terminal multiplexer,
 Web Companion, and control plane for AI coding agents including Antigravity,
 Claude Code, Codex, and Devin CLI.
EOF

chmod 0755 "${PKG_ROOT}/DEBIAN"
chmod 0644 "${PKG_ROOT}/DEBIAN/control"

OUT_DEB="${DIST_DIR}/agentcontroll_${VERSION}_${ARCH}.deb"
if dpkg-deb --help 2>&1 | grep -q -- '--root-owner-group'; then
  dpkg-deb --root-owner-group --build "${PKG_ROOT}" "${OUT_DEB}"
else
  dpkg-deb --build "${PKG_ROOT}" "${OUT_DEB}"
fi

echo "Built Debian package: ${OUT_DEB}"
