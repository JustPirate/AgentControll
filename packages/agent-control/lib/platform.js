'use strict';

const os = require('os');

/**
 * Supported release targets and their mapping to GitHub Release archives.
 */
const SUPPORTED_TARGETS = {
  'linux-x64': 'x86_64-unknown-linux-gnu',
  'darwin-x64': 'x86_64-apple-darwin',
  'darwin-arm64': 'aarch64-apple-darwin',
  'win32-x64': 'x86_64-pc-windows-msvc',
};

/**
 * Returns the active platform identifier (respecting AGENTCONTROL_PLATFORM override).
 */
function getEffectivePlatform() {
  return process.env.AGENTCONTROL_PLATFORM || os.platform();
}

/**
 * Returns true if the given target triple or platform is Windows.
 */
function isWindowsTarget(targetOrPlatform) {
  return (
    targetOrPlatform === 'win32' ||
    (typeof targetOrPlatform === 'string' && targetOrPlatform.includes('windows'))
  );
}

/**
 * Returns the executable file extension for the given platform ('.exe' on win32, '' otherwise).
 */
function getBinaryExtension(platform = getEffectivePlatform()) {
  return platform === 'win32' ? '.exe' : '';
}

/**
 * Returns the platform-appropriate binary filename (appending '.exe' on win32 if needed).
 */
function getBinaryFilename(binaryName, platform = getEffectivePlatform()) {
  const ext = getBinaryExtension(platform);
  if (!ext || binaryName.endsWith(ext)) {
    return binaryName;
  }
  return `${binaryName}${ext}`;
}

/**
 * Returns the target triple for the current system, or throws a helpful error.
 */
function getTargetTriple() {
  const platform = getEffectivePlatform();
  const arch = process.env.AGENTCONTROL_ARCH || os.arch();

  const key = `${platform}-${arch}`;
  const target = SUPPORTED_TARGETS[key];

  if (!target) {
    throw new Error(
      `Unsupported platform/architecture: ${platform}-${arch}.\n` +
      `AgentControll currently provides prebuilt binaries for:\n` +
      Object.keys(SUPPORTED_TARGETS).map(k => `  - ${k}`).join('\n') +
      `\nTo build from source on your platform, run: cargo build --release`
    );
  }

  return target;
}

/**
 * Returns the release archive name for a given version and target triple.
 */
function getArchiveName(version, target) {
  const ext = isWindowsTarget(target) ? 'zip' : 'tar.gz';
  return `agentcontroll-v${version}-${target}.${ext}`;
}


module.exports = {
  SUPPORTED_TARGETS,
  getEffectivePlatform,
  isWindowsTarget,
  getBinaryExtension,
  getBinaryFilename,
  getTargetTriple,
  getArchiveName,
};
