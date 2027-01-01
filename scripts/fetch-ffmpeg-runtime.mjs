#!/usr/bin/env node
// Stages an unmodified LGPL ffmpeg/ffprobe into `src-tauri/resources/ffmpeg/` so installers can
// make video thumbnails, keyframes and HLS streams without the user installing anything.
//
// - Windows x64: pinned BtbN FFmpeg-Builds "lgpl-shared" release (ffmpeg.exe, ffprobe.exe, DLLs).
//   Its daily autobuilds are deleted after a few weeks, so CI caches the staged files; when a
//   download fails with 404, pin a newer autobuild here (and its SHA-256 from checksums.sha256).
// - macOS arm64: builds the pinned FFmpeg source release as a static LGPL binary with
//   VideoToolbox/AudioToolbox and static zimg for HDR color conversion. A cold build also needs
//   Xcode command line tools, autoconf, automake, libtool and pkg-config. CI caches the result.
// Other platforms are skipped (ffmpeg is then used from PATH).

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { cpus, tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { runtimeCache } from './runtime-cache.mjs';

const WIN_BUILD_TAG = 'autobuild-2026-12-18-12-47';
const WIN_ARCHIVE = 'ffmpeg-n9.1-55-g7b14643730-win64-lgpl-shared-9.1.zip';
const WIN_SHA256 = 'df8dc661e5fcfe83ded255c2bd48114db3491e12c10553f54761ea18eebcbc6f';
const WIN_URL = `https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/${WIN_BUILD_TAG}/${WIN_ARCHIVE}`;
// FFmpeg-Builds deletes dated autobuilds after a few weeks. When the pinned one is gone, use the
// same 9.1 LGPL build from its rolling `latest` release, checked against that release's own
// checksums file, so Windows builds keep working until the pin is moved.
const WIN_LATEST_BASE = 'https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest';
const WIN_LATEST_ARCHIVE = 'ffmpeg-n9.1-latest-win64-lgpl-shared-9.1.zip';

const SRC_VERSION = '9.1';
const SRC_ARCHIVE = `ffmpeg-${SRC_VERSION}.tar.xz`;
const SRC_SHA256 = '1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433';
const SRC_URL = `https://ffmpeg.org/releases/${SRC_ARCHIVE}`;
// The camera and video HDR filters both require zscale. Link our pinned zimg
// statically so the installed tools also work on Macs without Homebrew.
const ZIMG_VERSION = '3.0.6';
const ZIMG_SHA256 = 'be89390f13a5c9b2388ce0f44a5e89364a20c1c57ce46d382b1fcc3967057577';
const ZIMG_URL = `https://github.com/sekrit-twc/zimg/archive/refs/tags/release-${ZIMG_VERSION}.tar.gz`;
const MAC_MIN = '14.0';
const ZIMG_FLAGS = ['--enable-static', '--disable-shared', '--disable-dependency-tracking'];
const MAC_CONFIGURE_FLAGS = [
  '--disable-debug',
  '--disable-doc',
  '--disable-ffplay',
  '--disable-shared',
  '--enable-static',
  '--enable-libzimg',
  '--pkg-config-flags=--static',
  '--extra-libs=-lc++',
  '--enable-pthreads',
  '--enable-videotoolbox',
  '--enable-audiotoolbox',
  '--disable-sdl2',
  '--disable-xlib',
  '--disable-libxcb',
  '--cc=clang',
];

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const isWin = process.platform === 'win32' && process.arch === 'x64';
const isMac = process.platform === 'darwin' && process.arch === 'arm64';

if (!isWin && !isMac) {
  console.log(`[ffmpeg-runtime] Skipping bundled ffmpeg on ${process.platform}-${process.arch}`);
  process.exit(0);
}

const runtime = runtimeCache(
  root,
  'ffmpeg',
  isWin
    ? WIN_SHA256
    : [MAC_MIN, SRC_SHA256, ZIMG_SHA256, ...ZIMG_FLAGS, ...MAC_CONFIGURE_FLAGS].join(' '),
  isWin
    ? [
        'ffmpeg.exe',
        'ffprobe.exe',
        'LICENSE-ffmpeg.txt',
        'avcodec-63.dll',
        'avformat-63.dll',
        'avutil-61.dll',
        'avfilter-12.dll',
        'avdevice-63.dll',
        'swscale-10.dll',
        'swresample-7.dll',
      ]
    : ['ffmpeg', 'ffprobe', 'LICENSE-ffmpeg.txt', 'LICENSE-zimg.txt', 'BUILD-INFO.txt'],
);
if (await runtime.ready()) {
  console.log(`[ffmpeg-runtime] Verified staged files at ${runtime.dest}`);
  process.exit(0);
}

const run = (cmd, args, opts = {}) => {
  const res = spawnSync(cmd, args, { stdio: 'inherit', ...opts });
  if (res.status !== 0) throw new Error(`${cmd} ${args[0] ?? ''} exited with status ${res.status}`);
};

const download = (url, dest, sha256) => {
  console.log(`[ffmpeg-runtime] Downloading ${url}...`);
  const result = spawnSync(
    'curl',
    ['-fSL', '--retry', '3', '-w', '%{http_code}', '-o', dest, url],
    {
      stdio: ['ignore', 'pipe', 'inherit'],
      encoding: 'utf8',
    },
  );
  if (result.error) throw result.error;
  if (result.status !== 0) {
    const error = new Error(
      `curl failed for ${url} (HTTP ${result.stdout}, exit ${result.status})`,
    );
    error.httpStatus = result.stdout?.trim();
    throw error;
  }
  const digest = createHash('sha256').update(readFileSync(dest)).digest('hex');
  if (digest !== sha256) {
    throw new Error(`SHA-256 mismatch for ${url}: expected ${sha256}, got ${digest}`);
  }
};

/** The pinned Windows build, or the rolling `latest` one once the pinned build is deleted. */
const downloadWindowsBuild = (dest) => {
  try {
    download(WIN_URL, dest, WIN_SHA256);
    return WIN_ARCHIVE;
  } catch (err) {
    // Only switch builds if the provider has removed the dated release.
    if (!['404', '410'].includes(err.httpStatus)) throw err;
    console.warn(
      `[ffmpeg-runtime] Pinned build unavailable (${err.message}); using ${WIN_LATEST_ARCHIVE}`,
    );
  }
  const sums = join(workDir, 'checksums.sha256');
  run('curl', ['-fSL', '--retry', '3', '-o', sums, `${WIN_LATEST_BASE}/checksums.sha256`]);
  const line = readFileSync(sums, 'utf8')
    .split('\n')
    .map((l) => l.trim().split(/\s+/))
    .find((parts) => parts[1]?.replace(/^\*/, '') === WIN_LATEST_ARCHIVE);
  if (!line || !/^[0-9a-f]{64}$/.test(line[0])) {
    throw new Error(`No checksum for ${WIN_LATEST_ARCHIVE}`);
  }
  download(`${WIN_LATEST_BASE}/${WIN_LATEST_ARCHIVE}`, dest, line[0]);
  return `${WIN_LATEST_ARCHIVE} (${line[0]})`;
};

const workDir = join(tmpdir(), `truongphoto-ffmpeg-${Date.now()}`);
mkdirSync(workDir, { recursive: true });

try {
  if (isWin) {
    const archivePath = join(workDir, WIN_ARCHIVE);
    const source = downloadWindowsBuild(archivePath);
    const extractDir = join(workDir, 'extract');
    mkdirSync(extractDir, { recursive: true });
    const tar = join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'tar.exe');
    run(tar, ['-xf', archivePath, '-C', extractDir]);
    const [topLevel] = readdirSync(extractDir);
    const buildDir = join(extractDir, topLevel);
    const binDir = join(buildDir, 'bin');
    await runtime.stage(source, (destDir) => {
      for (const name of readdirSync(binDir)) {
        const lower = name.toLowerCase();
        if (lower === 'ffmpeg.exe' || lower === 'ffprobe.exe' || lower.endsWith('.dll')) {
          copyFileSync(join(binDir, name), join(destDir, name));
        }
      }
      const license = join(buildDir, 'LICENSE.txt');
      if (existsSync(license)) copyFileSync(license, join(destDir, 'LICENSE-ffmpeg.txt'));
    });
  } else {
    const archivePath = join(workDir, SRC_ARCHIVE);
    download(SRC_URL, archivePath, SRC_SHA256);
    run('tar', ['-xJf', archivePath, '-C', workDir]);
    const srcDir = join(workDir, `ffmpeg-${SRC_VERSION}`);
    const prefix = join(workDir, 'prefix');
    const jobs = `-j${Math.max(2, cpus().length)}`;
    // Clang otherwise targets the build runner's OS, which may be much newer
    // than the minimum supported version on a photographer's Mac.
    const env = { ...process.env, MACOSX_DEPLOYMENT_TARGET: MAC_MIN };
    const zimgArchive = join(workDir, 'zimg.tar.gz');
    const zimgDir = join(workDir, `zimg-release-${ZIMG_VERSION}`);
    download(ZIMG_URL, zimgArchive, ZIMG_SHA256);
    run('tar', ['-xzf', zimgArchive, '-C', workDir]);
    const zimg = { cwd: zimgDir, env };
    run('autoreconf', ['-fi'], zimg);
    run('./configure', [`--prefix=${prefix}`, ...ZIMG_FLAGS], zimg);
    run('make', [jobs, 'install'], zimg);

    console.log('[ffmpeg-runtime] Building LGPL ffmpeg for macOS arm64 (a few minutes)...');
    const pkgDir = join(prefix, 'lib', 'pkgconfig');
    const build = {
      cwd: srcDir,
      env: { ...env, PKG_CONFIG_PATH: pkgDir, PKG_CONFIG_LIBDIR: pkgDir },
    };
    run('./configure', [`--prefix=${prefix}`, ...MAC_CONFIGURE_FLAGS], build);
    run('make', [jobs], build);
    await runtime.stage(SRC_ARCHIVE, (destDir) => {
      for (const bin of ['ffmpeg', 'ffprobe']) {
        copyFileSync(join(srcDir, bin), join(destDir, bin));
        chmodSync(join(destDir, bin), 0o755);
      }
      copyFileSync(join(srcDir, 'COPYING.LGPLv2.1'), join(destDir, 'LICENSE-ffmpeg.txt'));
      copyFileSync(join(zimgDir, 'COPYING'), join(destDir, 'LICENSE-zimg.txt'));
      writeFileSync(
        join(destDir, 'BUILD-INFO.txt'),
        [
          `FFmpeg ${SRC_VERSION}, built unmodified from ${SRC_URL}`,
          `(SHA-256 ${SRC_SHA256}) under the GNU LGPL 2.1 or later.`,
          `MACOSX_DEPLOYMENT_TARGET=${MAC_MIN}`,
          `configure ${MAC_CONFIGURE_FLAGS.join(' ')}`,
          `zimg ${ZIMG_VERSION}, built unmodified from ${ZIMG_URL}`,
          `(SHA-256 ${ZIMG_SHA256}) under the WTFPL v2.`,
          `configure ${ZIMG_FLAGS.join(' ')}`,
          '',
        ].join('\n'),
      );
    });
  }
} finally {
  rmSync(workDir, { recursive: true, force: true });
}
