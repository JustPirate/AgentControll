'use strict';

const fs = require('fs');
const path = require('path');
const os = require('os');
const https = require('https');
const http = require('http');
const crypto = require('crypto');
const { execFileSync } = require('child_process');
const {
  getEffectivePlatform,
  getBinaryFilename,
  getTargetTriple,
  getArchiveName,
} = require('./platform');

const VERSION = require('../package.json').version;
const GITHUB_REPO = 'JustPirate/AgentControll';

/**
 * Returns the directory where AgentControll binaries are cached.
 */
function getCacheDir(version = VERSION) {
  const platform = getEffectivePlatform();
  if (platform === 'win32') {
    const baseCache = process.env.LOCALAPPDATA || path.join(os.homedir(), 'AppData', 'Local');
    return path.join(baseCache, 'agentcontrol', 'bin', `v${version}`);
  }
  const baseCache = process.env.XDG_CACHE_HOME || path.join(os.homedir(), '.cache');
  return path.join(baseCache, 'agentcontrol', 'bin', `v${version}`);
}

/**
 * HTTP GET request helper that follows redirects, enforces a socket inactivity timeout,
 * and cleans up partial destination files on response/stream errors or aborts.
 */
function downloadFile(url, destPath, maxRedirects = 5, timeoutMs = 30000) {
  return new Promise((resolve, reject) => {
    if (maxRedirects < 0) {
      return reject(new Error(`Too many redirects when downloading ${url}`));
    }

    let settled = false;
    let fileStream = null;
    let req = null;

    const cleanupFile = () => {
      try {
        if (fileStream) fileStream.destroy();
      } catch {}
      fs.unlink(destPath, () => {});
    };

    const fail = (err) => {
      if (settled) return;
      settled = true;
      cleanupFile();
      reject(err);
    };

    const client = url.startsWith('https:') ? https : http;
    req = client.get(url, (res) => {
      if (settled) {
        res.resume();
        return;
      }

      if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
        settled = true;
        const redirectUrl = new URL(res.headers.location, url).toString();
        res.resume();
        return resolve(downloadFile(redirectUrl, destPath, maxRedirects - 1, timeoutMs));
      }

      if (res.statusCode !== 200) {
        res.resume();
        return fail(new Error(`Download failed with HTTP status ${res.statusCode} from ${url}`));
      }

      res.on('error', fail);
      res.on('aborted', () => fail(new Error(`Response aborted while downloading ${url}`)));

      fileStream = fs.createWriteStream(destPath);
      fileStream.on('error', fail);
      fileStream.on('finish', () => {
        if (settled) return;
        settled = true;
        fileStream.close((closeErr) => {
          if (closeErr) {
            fs.unlink(destPath, () => {});
            reject(closeErr);
          } else {
            resolve();
          }
        });
      });

      res.pipe(fileStream);
    });

    req.setTimeout(timeoutMs, () => {
      const err = new Error(`Download timed out after ${timeoutMs}ms from ${url}`);
      req.destroy(err);
      fail(err);
    });

    req.on('error', fail);
  });
}

/**
 * Calculates SHA256 checksum of a file.
 */
function getFileSha256(filePath) {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256');
    const stream = fs.createReadStream(filePath);
    stream.on('data', (data) => hash.update(data));
    stream.on('end', () => resolve(hash.digest('hex')));
    stream.on('error', reject);
  });
}

/**
 * Extracts a downloaded release archive into destDir.
 * Uses PowerShell Expand-Archive for .zip on win32, and tar for .tar.gz.
 */
function extractArchive(archivePath, destDir, platform = process.platform) {
  if (archivePath.endsWith('.zip')) {
    if (platform === 'win32') {
      const escapedArchive = archivePath.replace(/'/g, "''");
      const escapedDest = destDir.replace(/'/g, "''");
      execFileSync('powershell.exe', [
        '-NoProfile',
        '-NonInteractive',
        '-Command',
        `Expand-Archive -Path '${escapedArchive}' -DestinationPath '${escapedDest}' -Force`,
      ]);
    } else {
      execFileSync('unzip', ['-o', '-q', archivePath, '-d', destDir]);
    }
  } else {
    execFileSync('tar', ['-xzf', archivePath, '-C', destDir]);
  }
}

/**
 * Ensures the binary exists and is executable.
 * Downloads from GitHub releases if not already cached.
 *
 * @param {string} binaryName Name of the binary (e.g. 'agentcontroll', 'agent-control', 'agentcontrold', 'ac')
 * @returns {Promise<string>} Absolute path to the executable binary
 */
async function ensureBinary(binaryName = 'agentcontroll') {
  const platform = getEffectivePlatform();
  const resolvedBinaryName = getBinaryFilename(binaryName, platform);
  const isWin = platform === 'win32';

  // 1. Check AGENTCONTROL_BIN_DIR override (useful for dev or custom installations)
  if (process.env.AGENTCONTROL_BIN_DIR) {
    const overridePath = path.join(process.env.AGENTCONTROL_BIN_DIR, resolvedBinaryName);
    if (fs.existsSync(overridePath)) {
      return overridePath;
    }
  }

  // 2. Check local cache directory
  const cacheDir = getCacheDir(VERSION);
  const binaryPath = path.join(cacheDir, resolvedBinaryName);

  if (fs.existsSync(binaryPath)) {
    if (isWin) {
      return binaryPath;
    }
    try {
      fs.accessSync(binaryPath, fs.constants.X_OK);
      return binaryPath;
    } catch {
      // If not executable, make it executable
      fs.chmodSync(binaryPath, 0o755);
      return binaryPath;
    }
  }

  // 3. Check local workspace build directory if developing or testing within repo
  //    (skipped when AGENTCONTROL_DOWNLOAD_URL_BASE is explicitly set)
  if (!process.env.AGENTCONTROL_DOWNLOAD_URL_BASE) {
    const localCandidates = [
      path.resolve(__dirname, '../../target/release', resolvedBinaryName),
      path.resolve(__dirname, '../../target/debug', resolvedBinaryName),
      path.resolve(__dirname, '../../../target/release', resolvedBinaryName),
      path.resolve(__dirname, '../../../target/debug', resolvedBinaryName),
    ];
    for (const candidate of localCandidates) {
      if (fs.existsSync(candidate)) {
        if (isWin) {
          return candidate;
        }
        try {
          fs.accessSync(candidate, fs.constants.X_OK);
          return candidate;
        } catch {
          try {
            fs.chmodSync(candidate, 0o755);
            return candidate;
          } catch {}
        }
      }
    }
  }

  // 4. Need to download archive and verify SHA256SUMS
  const targetTriple = getTargetTriple();
  const archiveName = getArchiveName(VERSION, targetTriple);
  const rawBaseUrl = process.env.AGENTCONTROL_DOWNLOAD_URL_BASE ||
    `https://github.com/${GITHUB_REPO}/releases/download/v${VERSION}`;
  const baseUrl = rawBaseUrl.replace(/\/+$/, '');
  const archiveUrl = `${baseUrl}/${archiveName}`;
  const checksumsUrl = `${baseUrl}/SHA256SUMS`;

  fs.mkdirSync(cacheDir, { recursive: true });
  const uniqueTag = `${process.pid}-${crypto.randomBytes(4).toString('hex')}`;
  // Keep original extension (.zip / .tar.gz) so PowerShell Expand-Archive accepts it
  const tempArchive = path.join(cacheDir, `.tmp-${uniqueTag}-${archiveName}`);
  const tempChecksums = path.join(cacheDir, `.tmp-${uniqueTag}-SHA256SUMS`);
  const extractStageDir = path.join(cacheDir, `.tmp-extract-${uniqueTag}`);

  process.stderr.write(`[agentcontroll] Downloading AgentControll v${VERSION} for ${targetTriple}...\n`);

  let checksumFailure = false;
  try {
    await downloadFile(archiveUrl, tempArchive);

    process.stderr.write(`[agentcontroll] Verifying SHA256 checksum...\n`);
    try {
      await downloadFile(checksumsUrl, tempChecksums);
    } catch (dlErr) {
      checksumFailure = true;
      throw new Error(`Failed to download SHA256SUMS from ${checksumsUrl}: ${dlErr.message}`);
    }

    const checksumsContent = fs.readFileSync(tempChecksums, 'utf8');
    const expectedHash = parseSha256Sums(checksumsContent, archiveName);
    if (!expectedHash) {
      checksumFailure = true;
      throw new Error(`No SHA256 checksum entry found for ${archiveName} in SHA256SUMS. Refusing to extract unverified archive.`);
    }

    const actualHash = (await getFileSha256(tempArchive)).toLowerCase();
    if (actualHash !== expectedHash) {
      checksumFailure = true;
      throw new Error(`SHA256 checksum mismatch for ${archiveName}: expected ${expectedHash}, got ${actualHash}.`);
    }

    process.stderr.write(`[agentcontroll] Extracting binary archive...\n`);
    fs.mkdirSync(extractStageDir, { recursive: true });
    extractArchive(tempArchive, extractStageDir, process.platform);

    const binaries = ['agentcontroll', 'agent-control', 'agentcontrold', 'ac']
      .map((b) => getBinaryFilename(b, platform));
    for (const bin of binaries) {
      const stagedBin = path.join(extractStageDir, bin);
      if (fs.existsSync(stagedBin)) {
        if (!isWin) {
          fs.chmodSync(stagedBin, 0o755);
        }
        const finalBin = path.join(cacheDir, bin);
        const stageAtomic = path.join(cacheDir, `.tmp-bin-${uniqueTag}-${bin}`);
        fs.renameSync(stagedBin, stageAtomic);
        fs.renameSync(stageAtomic, finalBin);
      }
    }

    // Clean up temporary files
    try {
      fs.unlinkSync(tempArchive);
    } catch {}
    try {
      fs.unlinkSync(tempChecksums);
    } catch {}
    try {
      fs.rmSync(extractStageDir, { recursive: true, force: true });
    } catch {}

    if (!fs.existsSync(binaryPath)) {
      throw new Error(`Expected binary '${resolvedBinaryName}' was not found in downloaded release archive.`);
    }

    process.stderr.write(`[agentcontroll] Ready.\n`);
    return binaryPath;
  } catch (err) {
    try {
      if (fs.existsSync(tempArchive)) fs.unlinkSync(tempArchive);
    } catch {}
    try {
      if (fs.existsSync(tempChecksums)) fs.unlinkSync(tempChecksums);
    } catch {}
    try {
      fs.rmSync(extractStageDir, { recursive: true, force: true });
    } catch {}

    if (!checksumFailure) {
      // 5. Fallback: check if any other cached version exists before giving up
      const baseBinDir = path.dirname(cacheDir);
      if (fs.existsSync(baseBinDir)) {
        try {
          const versions = fs.readdirSync(baseBinDir)
            .filter((v) => v.startsWith('v') && fs.existsSync(path.join(baseBinDir, v, resolvedBinaryName)))
            .sort()
            .reverse();
          if (versions.length > 0) {
            const fallbackVersion = versions[0];
            const fallbackPath = path.join(baseBinDir, fallbackVersion, resolvedBinaryName);
            process.stderr.write(`[agentcontroll] Warning: Could not download v${VERSION} (${err.message}). Using cached ${fallbackVersion} binary.\n`);
            return fallbackPath;
          }
        } catch {}
      }
    }

    throw new Error(
      `Failed to download prebuilt AgentControll binary from ${archiveUrl}:\n${err.message}\n` +
      `You can build from source using 'cargo build --release' or set AGENTCONTROL_BIN_DIR.`
    );
  }
}

/**
 * Parses a SHA256SUMS file and returns the expected lowercase hex digest for archiveName, or null.
 */
function parseSha256Sums(content, archiveName) {
  const lines = String(content).split(/\r?\n/);
  for (const line of lines) {
    const match = line.match(/^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$/);
    if (match) {
      const candidateHash = match[1].toLowerCase();
      const fileName = match[2].trim();
      if (fileName === archiveName) {
        return candidateHash;
      }
    }
  }
  return null;
}

module.exports = {
  getCacheDir,
  downloadFile,
  getFileSha256,
  parseSha256Sums,
  extractArchive,
  ensureBinary,
};
