#!/usr/bin/env node
// scripts/release.mjs
// One-command release build:
//   1. builds with Tauri, signing the updater archive with your private key
//   2. writes latest.json (the manifest the in-app updater reads)
//
// Usage: npm run app:build [-- --notes "What changed"] [-- <extra tauri build args>]
// Signing key: $TAURI_SIGNING_PRIVATE_KEY, or ~/.tauri/truongphoto.key (created by `tauri signer generate`).

import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { pickUpdatedArchive, releaseOptions, snapshotArchives } from './release-artifacts.mjs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const args = process.argv.slice(2);
const notesIdx = args.indexOf('--notes');
const notes = notesIdx >= 0 ? args.splice(notesIdx, 2)[1] : '';

const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
const { version, updater, endpoint, dirs, arch } = releaseOptions(root, args, conf, process.env);
const env = { ...process.env, TP_BUILD_VERSION: version };
// Resource fetchers and explicitly unsigned local builds have no use for updater credentials.
delete env.TAURI_SIGNING_PRIVATE_KEY;
delete env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD;

// 1b. Fetch bundled llama-server runtime before Tauri packages installers
const fetchLlama = spawnSync(process.execPath, [join(root, 'scripts', 'fetch-llama-runtime.mjs')], {
  cwd: root,
  env,
  stdio: 'inherit',
});
if (fetchLlama.status !== 0) process.exit(fetchLlama.status ?? 1);

// 1c. Fetch the bundled LGPL ffmpeg/ffprobe runtime (Windows download, macOS source build)
const fetchFfmpeg = spawnSync(
  process.execPath,
  [join(root, 'scripts', 'fetch-ffmpeg-runtime.mjs')],
  {
    cwd: root,
    env,
    stdio: 'inherit',
  },
);
if (fetchFfmpeg.status !== 0) process.exit(fetchFfmpeg.status ?? 1);

// 1d. Fetch the bundled offline world basemap for the Map view
const fetchBasemap = spawnSync(process.execPath, [join(root, 'scripts', 'fetch-basemap.mjs')], {
  cwd: root,
  env,
  stdio: 'inherit',
});
if (fetchBasemap.status !== 0) process.exit(fetchBasemap.status ?? 1);

if (updater) {
  const keyFile = join(homedir(), '.tauri', 'truongphoto.key');
  if (!process.env.TAURI_SIGNING_PRIVATE_KEY && !existsSync(keyFile)) {
    console.error(
      '[release] No updater signing key found. Use a local config with bundle.createUpdaterArtifacts set to false for an unsigned build.',
    );
    process.exit(1);
  }
  env.TAURI_SIGNING_PRIVATE_KEY =
    process.env.TAURI_SIGNING_PRIVATE_KEY || readFileSync(keyFile, 'utf8');
  env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD = process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ?? '';
}
const before = updater ? snapshotArchives(dirs) : null;

// Run the local Tauri CLI through Node: `npx` is `npx.cmd` on Windows, which spawnSync cannot
// start without a shell.
const tauriCli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
const build = spawnSync(process.execPath, [tauriCli, 'build', ...args], {
  cwd: root,
  env,
  stdio: 'inherit',
});
if (build.status !== 0) process.exit(build.status ?? 1);

// 2. latest.json — upload it plus the .tar.gz/.exe next to it to the GitHub release v<version>.
if (!updater) {
  console.log(`[release] Built local version ${version} without updater signing or a manifest.`);
  process.exit(0);
}
const platformKey = `${process.platform === 'darwin' ? 'darwin' : process.platform === 'win32' ? 'windows' : 'linux'}-${arch}`;
const downloadBase = endpoint.includes('/releases/latest/download/')
  ? endpoint.replace(/\/releases\/latest\/download\/.*$/, `/releases/download/v${version}/`)
  : '';

const pick = pickUpdatedArchive(before, snapshotArchives(dirs), version);
const { bundleDir } = pick;
const signature = readFileSync(pick.sigPath, 'utf8').trim();
if (!signature) throw new Error('Empty updater signature.');
const manifest = {
  version,
  notes: notes || `TruongPhoto ${version}`,
  pub_date: new Date().toISOString(),
  platforms: {
    [platformKey]: { signature, url: `${downloadBase}${encodeURIComponent(pick.file)}` },
  },
};
const out = join(bundleDir, 'latest.json');
writeFileSync(out, JSON.stringify(manifest, null, 2) + '\n');
console.log(`\n[release] ${pick.file} (+ .sig) and latest.json are in ${bundleDir}`);
console.log(`[release] Upload both to the GitHub release “v${version}”.`);
