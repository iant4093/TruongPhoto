#!/usr/bin/env node
// Downloads the minimal official llama.cpp `llama-server` runtime (Metal on macOS arm64,
// Vulkan on Windows x64) into `src-tauri/resources/llama/` for bundling inside installers.

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  rmSync,
  symlinkSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { runtimeCache } from './runtime-cache.mjs';

const LLAMA_TAG = 'b12596';
// SHA-256 of each pinned release archive; update together with LLAMA_TAG.
const ARCHIVE_SHA256 = {
  [`llama-${LLAMA_TAG}-bin-macos-arm64.tar.gz`]:
    'fb051ccc7fac9c0b2c2b1006848eaebc60aeed94cdc097ec8ff99cf35af6b066',
  [`llama-${LLAMA_TAG}-bin-win-vulkan-x64.zip`]:
    '355a1d3d7b3ec95ba1d9c5c1061461d35eb3e16df667ff09ee16840829fcd8c8',
};
const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const isMac = process.platform === 'darwin';
const isWin = process.platform === 'win32';
const serverBin = isWin ? 'llama-server.exe' : 'llama-server';

let url;
let archiveName;
if (isMac && process.arch === 'arm64') {
  archiveName = `llama-${LLAMA_TAG}-bin-macos-arm64.tar.gz`;
  url = `https://github.com/ggml-org/llama.cpp/releases/download/${LLAMA_TAG}/${archiveName}`;
} else if (isWin && process.arch === 'x64') {
  archiveName = `llama-${LLAMA_TAG}-bin-win-vulkan-x64.zip`;
  url = `https://github.com/ggml-org/llama.cpp/releases/download/${LLAMA_TAG}/${archiveName}`;
} else {
  console.log(`[llama-runtime] Skipping prebuilt download on ${process.platform}-${process.arch}`);
  process.exit(0);
}

// Build the Mac lifetime watcher with the same local toolchain as the
// desktop app. Include its source in the cache key alongside the archive.
const launcher = 'tp-chat-launcher';
const launcherSource = join(root, 'scripts', 'mac-chat-launcher.c');
const pin = isMac
  ? createHash('sha256')
      .update(ARCHIVE_SHA256[archiveName])
      .update(readFileSync(launcherSource))
      .digest('hex')
  : ARCHIVE_SHA256[archiveName];
const runtime = runtimeCache(
  root,
  'llama',
  pin,
  isWin
    ? [serverBin, 'llama-server-impl.dll', 'llama.dll', 'ggml.dll', 'ggml-vulkan.dll', 'mtmd.dll']
    : [serverBin, launcher],
);
if (await runtime.ready()) {
  console.log(`[llama-runtime] Verified ${archiveName} at ${runtime.dest}`);
  process.exit(0);
}

const workDir = join(tmpdir(), `truongphoto-llama-${LLAMA_TAG}-${Date.now()}`);
mkdirSync(workDir, { recursive: true });
const archivePath = join(workDir, archiveName);

try {
  console.log(`[llama-runtime] Downloading ${url}...`);
  const dl = spawnSync('curl', ['-fSL', '--retry', '3', '-o', archivePath, url], {
    stdio: 'inherit',
  });
  if (dl.status !== 0) {
    throw new Error(`curl exited with status ${dl.status}`);
  }
  const digest = createHash('sha256').update(readFileSync(archivePath)).digest('hex');
  if (digest !== ARCHIVE_SHA256[archiveName]) {
    throw new Error(
      `SHA-256 mismatch for ${url}: expected ${ARCHIVE_SHA256[archiveName]}, got ${digest}`,
    );
  }

  const extractDir = join(workDir, 'extract');
  mkdirSync(extractDir, { recursive: true });

  if (archiveName.endsWith('.tar.gz')) {
    const untar = spawnSync('tar', ['-xzf', archivePath, '-C', extractDir], { stdio: 'inherit' });
    if (untar.status !== 0) throw new Error(`tar exited with status ${untar.status}`);
  } else {
    // Windows ships bsdtar, which handles ZIPs without a PowerShell module dependency.
    const tar = join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'tar.exe');
    const unzip = spawnSync(tar, ['-xf', archivePath, '-C', extractDir], { stdio: 'inherit' });
    if (unzip.error) throw unzip.error;
    if (unzip.status !== 0) throw new Error(`tar exited with status ${unzip.status}`);
  }

  // Locate directory containing llama-server
  const findBinDir = (dir) => {
    if (existsSync(join(dir, serverBin))) return dir;
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      if (entry.isDirectory()) {
        const found = findBinDir(join(dir, entry.name));
        if (found) return found;
      }
    }
    return null;
  };

  const binDir = findBinDir(extractDir);
  if (!binDir) {
    throw new Error(`Could not find ${serverBin} inside extracted archive`);
  }

  // Copy llama-server and required shared libraries only
  const keepFile = (name) => {
    if (name === serverBin) return true;
    if (isMac) {
      return (
        name.endsWith('.dylib') &&
        (name.startsWith('libllama') || name.startsWith('libggml') || name.startsWith('libmtmd'))
      );
    }
    if (isWin) {
      return name.toLowerCase().endsWith('.dll');
    }
    return false;
  };

  await runtime.stage(archiveName, (destDir) => {
    if (isMac) {
      const output = join(destDir, launcher);
      const build = spawnSync(
        '/usr/bin/clang',
        [
          '-std=c11',
          '-D_DARWIN_C_SOURCE',
          '-arch',
          'arm64',
          '-mmacosx-version-min=11.0',
          '-Os',
          '-Wall',
          '-Wextra',
          '-Werror',
          launcherSource,
          '-o',
          output,
        ],
        { stdio: 'inherit' },
      );
      if (build.error) throw build.error;
      if (build.status !== 0) throw new Error('Failed to build the Mac chat launcher');
      chmodSync(output, 0o755);
    }
    for (const name of readdirSync(binDir)) {
      if (!keepFile(name)) continue;
      const src = join(binDir, name);
      const dst = join(destDir, name);

      const stat = lstatSync(src);
      if (stat.isSymbolicLink()) {
        symlinkSync(readlinkSync(src), dst);
      } else {
        copyFileSync(src, dst);
        if (isMac && name === serverBin) {
          chmodSync(dst, 0o755);
        }
      }
    }
  });
} finally {
  rmSync(workDir, { recursive: true, force: true });
}
