#!/usr/bin/env node
// Downloads a pinned LGPL ffmpeg/ffprobe build (BtbN FFmpeg-Builds, win64 "lgpl-shared") into
// `src-tauri/resources/ffmpeg/` so Windows installers can make video thumbnails, keyframes and
// HLS streams without the user installing ffmpeg. Only the unmodified ffmpeg.exe, ffprobe.exe,
// their DLLs and the license are staged. Other platforms are skipped.

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const BUILD_TAG = 'autobuild-2026-11-29-12-41';
const ARCHIVE = 'ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1.zip';
const SHA256 = '5f152750d3d12fe64f80c370be7b20846f5fb1f623e5fd114f3529fd21b31361';
const URL = `https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/${BUILD_TAG}/${ARCHIVE}`;

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const destDir = join(root, 'src-tauri', 'resources', 'ffmpeg');

if (process.platform !== 'win32' || process.arch !== 'x64') {
  console.log(`[ffmpeg-runtime] Skipping bundled ffmpeg on ${process.platform}-${process.arch}`);
  process.exit(0);
}

mkdirSync(destDir, { recursive: true });
if (existsSync(join(destDir, 'ffmpeg.exe')) && existsSync(join(destDir, 'ffprobe.exe'))) {
  console.log(`[ffmpeg-runtime] Already present at ${destDir}`);
  process.exit(0);
}

const workDir = join(tmpdir(), `truongphoto-ffmpeg-${Date.now()}`);
mkdirSync(workDir, { recursive: true });
const archivePath = join(workDir, ARCHIVE);

try {
  console.log(`[ffmpeg-runtime] Downloading ${URL}...`);
  const dl = spawnSync('curl', ['-fSL', '--retry', '3', '-o', archivePath, URL], {
    stdio: 'inherit',
  });
  if (dl.status !== 0) throw new Error(`curl exited with status ${dl.status}`);

  const digest = createHash('sha256').update(readFileSync(archivePath)).digest('hex');
  if (digest !== SHA256) {
    throw new Error(`SHA-256 mismatch for ${ARCHIVE}: expected ${SHA256}, got ${digest}`);
  }

  const extractDir = join(workDir, 'extract');
  mkdirSync(extractDir, { recursive: true });
  const unzip = spawnSync(
    'powershell',
    [
      '-NoProfile',
      '-Command',
      `Expand-Archive -Path '${archivePath}' -DestinationPath '${extractDir}' -Force`,
    ],
    { stdio: 'inherit' },
  );
  if (unzip.status !== 0) throw new Error(`Expand-Archive exited with status ${unzip.status}`);

  const [topLevel] = readdirSync(extractDir);
  const buildDir = join(extractDir, topLevel);
  const binDir = join(buildDir, 'bin');

  let copied = 0;
  for (const name of readdirSync(binDir)) {
    const lower = name.toLowerCase();
    if (lower === 'ffmpeg.exe' || lower === 'ffprobe.exe' || lower.endsWith('.dll')) {
      copyFileSync(join(binDir, name), join(destDir, name));
      copied += 1;
    }
  }
  const license = join(buildDir, 'LICENSE.txt');
  if (existsSync(license)) {
    copyFileSync(license, join(destDir, 'LICENSE-ffmpeg.txt'));
  }
  if (!existsSync(join(destDir, 'ffmpeg.exe')) || !existsSync(join(destDir, 'ffprobe.exe'))) {
    throw new Error('ffmpeg.exe / ffprobe.exe missing from the archive');
  }
  console.log(`[ffmpeg-runtime] Staged ${copied} files (LGPL build ${BUILD_TAG}) into ${destDir}`);
} finally {
  rmSync(workDir, { recursive: true, force: true });
}
