'use strict';

const assert = require('assert');
const crypto = require('crypto');
const fs = require('fs');
const http = require('http');
const os = require('os');
const path = require('path');
const { execFileSync, spawnSync } = require('child_process');
const {
  SUPPORTED_TARGETS,
  getTargetTriple,
  getArchiveName,
  getBinaryExtension,
  getBinaryFilename,
  isWindowsTarget,
} = require('../lib/platform');
const { getCacheDir, ensureBinary, parseSha256Sums, downloadFile } = require('../lib/downloader');
const pkgVersion = require('../package.json').version;

function withEnv(vars, fn) {
  const saved = {};
  for (const k of Object.keys(vars)) {
    saved[k] = process.env[k];
    if (vars[k] === undefined) {
      delete process.env[k];
    } else {
      process.env[k] = vars[k];
    }
  }
  const restore = () => {
    for (const k of Object.keys(vars)) {
      if (saved[k] === undefined) {
        delete process.env[k];
      } else {
        process.env[k] = saved[k];
      }
    }
  };
  try {
    const res = fn();
    if (res && typeof res.then === 'function') {
      return res.finally(restore);
    }
    restore();
    return res;
  } catch (err) {
    restore();
    throw err;
  }
}

async function runTests() {
  console.log('Running npm package unit tests...');

  // Test 1: Supported targets mapping
  assert.strictEqual(SUPPORTED_TARGETS['linux-x64'], 'x86_64-unknown-linux-gnu');
  assert.strictEqual(SUPPORTED_TARGETS['darwin-x64'], 'x86_64-apple-darwin');
  assert.strictEqual(SUPPORTED_TARGETS['darwin-arm64'], 'aarch64-apple-darwin');
  assert.strictEqual(SUPPORTED_TARGETS['win32-x64'], 'x86_64-pc-windows-msvc');
  console.log('✓ Target triple mappings are valid');

  // Test 2: Archive name construction (Unix .tar.gz & Windows .zip)
  assert.strictEqual(
    getArchiveName('1.0.0', 'x86_64-unknown-linux-gnu'),
    'agentcontroll-v1.0.0-x86_64-unknown-linux-gnu.tar.gz'
  );
  assert.strictEqual(
    getArchiveName('1.0.13', 'x86_64-pc-windows-msvc'),
    'agentcontroll-v1.0.13-x86_64-pc-windows-msvc.zip'
  );
  assert.strictEqual(isWindowsTarget('x86_64-pc-windows-msvc'), true);
  assert.strictEqual(isWindowsTarget('x86_64-unknown-linux-gnu'), false);
  console.log('✓ Archive name formatting matches release contract for Unix and Windows');

  // Test 3: Windows target triple and .exe binary filename helpers
  withEnv({ AGENTCONTROL_PLATFORM: 'win32', AGENTCONTROL_ARCH: 'x64' }, () => {
    assert.strictEqual(getTargetTriple(), 'x86_64-pc-windows-msvc');
    assert.strictEqual(getBinaryExtension(), '.exe');
    assert.strictEqual(getBinaryFilename('agentcontroll'), 'agentcontroll.exe');
    assert.strictEqual(getBinaryFilename('agentcontroll.exe'), 'agentcontroll.exe');
  });
  assert.strictEqual(getBinaryExtension('linux'), '');
  assert.strictEqual(getBinaryFilename('agentcontroll', 'linux'), 'agentcontroll');
  console.log('✓ Windows target triple and .exe binary filename resolution are valid');

  // Test 4: Unsupported platform error handling
  withEnv({ AGENTCONTROL_PLATFORM: 'freebsd', AGENTCONTROL_ARCH: 'x64' }, () => {
    assert.throws(
      () => getTargetTriple(),
      /Unsupported platform\/architecture/
    );
  });
  console.log('✓ Unsupported platforms produce actionable error message');

  // Test 5: Cache dir structure on Unix and Windows
  withEnv({ AGENTCONTROL_PLATFORM: 'linux', XDG_CACHE_HOME: '/tmp/test-xdg-cache' }, () => {
    const unixCacheDir = getCacheDir('1.0.0');
    assert.strictEqual(
      unixCacheDir,
      path.join('/tmp/test-xdg-cache', 'agentcontrol', 'bin', 'v1.0.0')
    );
  });

  withEnv({ AGENTCONTROL_PLATFORM: 'win32', LOCALAPPDATA: 'C:\\Users\\Test\\AppData\\Local' }, () => {
    const winCacheDir = getCacheDir('1.0.13');
    assert.strictEqual(
      winCacheDir,
      path.join('C:\\Users\\Test\\AppData\\Local', 'agentcontrol', 'bin', 'v1.0.13')
    );
  });
  console.log('✓ Cache directory conforms to XDG (Unix) and LOCALAPPDATA (Windows) structure');

  // Test 6: ensureBinary resolves .exe suffix on win32 via AGENTCONTROL_BIN_DIR
  const tmpBinDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-win-test-'));
  try {
    const fakeExe = path.join(tmpBinDir, 'ac.exe');
    fs.writeFileSync(fakeExe, 'fake-pe-binary');
    await withEnv(
      { AGENTCONTROL_PLATFORM: 'win32', AGENTCONTROL_BIN_DIR: tmpBinDir },
      async () => {
        const resolved = await ensureBinary('ac');
        assert.strictEqual(resolved, fakeExe);
      }
    );
  } finally {
    fs.rmSync(tmpBinDir, { recursive: true, force: true });
  }
  console.log('✓ ensureBinary resolves .exe binary suffix on Windows');

  // Test 7: parseSha256Sums handles standard and binary (*) entries
  const sampleSums = [
    'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  other-file.tar.gz',
    'ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789 *agentcontroll-v1.1.0-x86_64-unknown-linux-gnu.tar.gz',
  ].join('\n');
  assert.strictEqual(
    parseSha256Sums(sampleSums, 'agentcontroll-v1.1.0-x86_64-unknown-linux-gnu.tar.gz'),
    'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789'
  );
  assert.strictEqual(parseSha256Sums(sampleSums, 'nonexistent.tar.gz'), null);
  console.log('✓ parseSha256Sums parses checksum entries strictly');

  // Test 8: Local HTTP server SHA256 verification & trailing-slash normalization
  const archiveStageDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-dl-stage-'));
  const targetTriple = 'x86_64-unknown-linux-gnu';
  const archiveName = getArchiveName(pkgVersion, targetTriple);
  const archivePath = path.join(archiveStageDir, archiveName);

  try {
    // Build a minimal valid .tar.gz containing the 4 dummy executables
    const payloadDir = path.join(archiveStageDir, 'payload');
    fs.mkdirSync(payloadDir, { recursive: true });
    for (const binName of ['agentcontroll', 'agent-control', 'agentcontrold', 'ac']) {
      const binFile = path.join(payloadDir, binName);
      fs.writeFileSync(binFile, `#!/bin/sh\necho ${binName}\n`, { mode: 0o755 });
    }
    execFileSync('tar', ['-czf', archivePath, '-C', payloadDir, 'agentcontroll', 'agent-control', 'agentcontrold', 'ac']);
    const archiveBytes = fs.readFileSync(archivePath);
    const validSha256 = crypto.createHash('sha256').update(archiveBytes).digest('hex');

    let shaMode = 'valid';
    const requestedUrls = [];
    const server = http.createServer((req, res) => {
      requestedUrls.push(req.url);
      if (req.url === `/releases/${archiveName}`) {
        res.writeHead(200, { 'Content-Type': 'application/gzip' });
        res.end(archiveBytes);
        return;
      }
      if (req.url === '/releases/SHA256SUMS') {
        if (shaMode === 'missing_file') {
          res.writeHead(404);
          res.end('Not Found');
          return;
        }
        res.writeHead(200, { 'Content-Type': 'text/plain' });
        if (shaMode === 'valid') {
          res.end(`${validSha256}  ${archiveName}\n`);
        } else if (shaMode === 'mismatch') {
          res.end(`${'0'.repeat(64)}  ${archiveName}\n`);
        } else if (shaMode === 'missing_entry') {
          res.end(`${validSha256}  unrelated-archive.tar.gz\n`);
        }
        return;
      }
      res.writeHead(404);
      res.end('Not Found');
    });

    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const port = server.address().port;
    // Deliberately include multiple trailing slashes to verify normalization
    const baseUrlWithSlashes = `http://127.0.0.1:${port}/releases///`;

    try {
      // 8a. Valid SHA256 + trailing slash normalization
      const cacheValid = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-cache-valid-'));
      try {
        await withEnv(
          {
            AGENTCONTROL_PLATFORM: 'linux',
            AGENTCONTROL_ARCH: 'x64',
            AGENTCONTROL_BIN_DIR: undefined,
            XDG_CACHE_HOME: cacheValid,
            AGENTCONTROL_DOWNLOAD_URL_BASE: baseUrlWithSlashes,
          },
          async () => {
            const resolved = await ensureBinary('agentcontroll');
            assert.strictEqual(
              resolved,
              path.join(cacheValid, 'agentcontrol', 'bin', `v${pkgVersion}`, 'agentcontroll')
            );
            assert.ok(fs.existsSync(resolved), 'Extracted binary must exist');
          }
        );
        assert.ok(
          requestedUrls.includes(`/releases/${archiveName}`),
          `Expected normalized URL /releases/${archiveName}, got ${JSON.stringify(requestedUrls)}`
        );
        assert.ok(
          requestedUrls.includes('/releases/SHA256SUMS'),
          `Expected normalized URL /releases/SHA256SUMS, got ${JSON.stringify(requestedUrls)}`
        );
      } finally {
        fs.rmSync(cacheValid, { recursive: true, force: true });
      }
      console.log('✓ ensureBinary normalizes AGENTCONTROL_DOWNLOAD_URL_BASE and verifies SHA256SUMS');

      // 8b. Checksum mismatch fails closed without extracting
      shaMode = 'mismatch';
      const cacheMismatch = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-cache-mismatch-'));
      try {
        await withEnv(
          {
            AGENTCONTROL_PLATFORM: 'linux',
            AGENTCONTROL_ARCH: 'x64',
            AGENTCONTROL_BIN_DIR: undefined,
            XDG_CACHE_HOME: cacheMismatch,
            AGENTCONTROL_DOWNLOAD_URL_BASE: baseUrlWithSlashes,
          },
          async () => {
            await assert.rejects(
              () => ensureBinary('agentcontroll'),
              /SHA256 checksum mismatch/
            );
            assert.strictEqual(
              fs.existsSync(path.join(cacheMismatch, 'agentcontrol', 'bin', `v${pkgVersion}`, 'agentcontroll')),
              false
            );
          }
        );
      } finally {
        fs.rmSync(cacheMismatch, { recursive: true, force: true });
      }
      console.log('✓ ensureBinary rejects mismatched SHA256 checksum without extracting');

      // 8c. Missing entry in SHA256SUMS fails closed without extracting
      shaMode = 'missing_entry';
      const cacheNoEntry = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-cache-noentry-'));
      try {
        await withEnv(
          {
            AGENTCONTROL_PLATFORM: 'linux',
            AGENTCONTROL_ARCH: 'x64',
            AGENTCONTROL_BIN_DIR: undefined,
            XDG_CACHE_HOME: cacheNoEntry,
            AGENTCONTROL_DOWNLOAD_URL_BASE: baseUrlWithSlashes,
          },
          async () => {
            await assert.rejects(
              () => ensureBinary('agentcontroll'),
              /No SHA256 checksum entry found/
            );
          }
        );
      } finally {
        fs.rmSync(cacheNoEntry, { recursive: true, force: true });
      }
      console.log('✓ ensureBinary fails closed when SHA256SUMS lacks archive entry');

      // 8d. Missing SHA256SUMS file fails closed without extracting
      shaMode = 'missing_file';
      const cacheNoSums = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-cache-nosums-'));
      try {
        await withEnv(
          {
            AGENTCONTROL_PLATFORM: 'linux',
            AGENTCONTROL_ARCH: 'x64',
            AGENTCONTROL_BIN_DIR: undefined,
            XDG_CACHE_HOME: cacheNoSums,
            AGENTCONTROL_DOWNLOAD_URL_BASE: baseUrlWithSlashes,
          },
          async () => {
            await assert.rejects(
              () => ensureBinary('agentcontroll'),
              /Failed to download SHA256SUMS/
            );
          }
        );
      } finally {
        fs.rmSync(cacheNoSums, { recursive: true, force: true });
      }
      console.log('✓ ensureBinary fails closed when SHA256SUMS download fails');

      // 8e. Concurrent ensureBinary downloads do not collide on temp files
      shaMode = 'valid';
      const cacheConcurrent = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-npm-cache-concurrent-'));
      try {
        await withEnv(
          {
            AGENTCONTROL_PLATFORM: 'linux',
            AGENTCONTROL_ARCH: 'x64',
            AGENTCONTROL_BIN_DIR: undefined,
            XDG_CACHE_HOME: cacheConcurrent,
            AGENTCONTROL_DOWNLOAD_URL_BASE: baseUrlWithSlashes,
          },
          async () => {
            const [p1, p2] = await Promise.all([
              ensureBinary('agentcontroll'),
              ensureBinary('agentcontroll'),
            ]);
            assert.strictEqual(p1, p2);
            assert.ok(fs.existsSync(p1));
            const leftTmp = fs.readdirSync(path.dirname(p1)).filter((f) => f.startsWith('.tmp-'));
            assert.strictEqual(leftTmp.length, 0, `stale temp files left behind: ${leftTmp}`);
          }
        );
      } finally {
        fs.rmSync(cacheConcurrent, { recursive: true, force: true });
      }
      console.log('✓ ensureBinary handles concurrent downloads without temp-file collision');

      // 8f. downloadFile times out stalled server and cleans temp destination file
      const stallServer = http.createServer((_req, res) => {
        res.writeHead(200, { 'Content-Type': 'application/octet-stream' });
      });
      await new Promise((resolve) => stallServer.listen(0, '127.0.0.1', resolve));
      const stallPort = stallServer.address().port;
      const stallDest = path.join(os.tmpdir(), `ac-stall-${Date.now()}.tmp`);
      try {
        await assert.rejects(
          () => downloadFile(`http://127.0.0.1:${stallPort}/hang`, stallDest, 0, 150),
          /timed out/i
        );
        assert.strictEqual(fs.existsSync(stallDest), false, 'timed out partial file should be unlinked');
      } finally {
        await new Promise((resolve) => stallServer.close(() => resolve()));
        try {
          fs.unlinkSync(stallDest);
        } catch {}
      }
      console.log('✓ downloadFile rejects on stalled stream timeout and cleans partial file');
    } finally {
      await new Promise((resolve) => server.close(resolve));
    }
  } finally {
    fs.rmSync(archiveStageDir, { recursive: true, force: true });
  }

  // Test 9: runner.js removes SIGINT/SIGTERM listeners and exits promptly when child dies by signal
  if (process.platform !== 'win32') {
    const tmpBinDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ac-runner-sig-'));
    try {
      const fakeBin = path.join(tmpBinDir, 'agentcontroll');
      fs.writeFileSync(fakeBin, '#!/bin/sh\nkill -TERM $$\n', { mode: 0o755 });
      const res = spawnSync(
        process.execPath,
        ['-e', "require('./lib/runner').runBinary('agentcontroll')"],
        {
          cwd: path.join(__dirname, '..'),
          env: { ...process.env, AGENTCONTROL_BIN_DIR: tmpBinDir },
          timeout: 3000,
        }
      );
      assert.strictEqual(res.error, undefined, `runner timed out or errored: ${res.error}`);
      assert.strictEqual(res.signal, 'SIGTERM');
    } finally {
      fs.rmSync(tmpBinDir, { recursive: true, force: true });
    }
    console.log('✓ runner.js exits promptly with child signal instead of hanging');
  }

  console.log('All npm package tests passed successfully!');
}

runTests().catch((err) => {
  console.error(err);
  process.exit(1);
});
