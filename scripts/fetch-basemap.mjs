#!/usr/bin/env node
// Downloads the pinned offline world basemap (zoom 0-6 Protomaps extract) into
// `src-tauri/resources/maps/` so installers ship a working offline Map view.
// Map data © OpenStreetMap contributors (ODbL) and Natural Earth (public domain).

import { spawnSync } from 'node:child_process';
import { basemap, fileDigest } from './runtime-cache.mjs';
import { existsSync, mkdirSync, renameSync, rmSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const { name: FILE, sha256: SHA256 } = basemap;
const URL = `https://github.com/iant4093/TruongPhoto/releases/download/basemap-20261129/${FILE}`;

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const destDir = join(root, 'src-tauri', 'resources', 'maps');
const dest = join(destDir, FILE);
mkdirSync(destDir, { recursive: true });

if (existsSync(dest) && (await fileDigest(dest)) === SHA256) {
  console.log(`[basemap] Already present at ${dest}`);
  process.exit(0);
}

const partial = `${dest}.part`;
console.log(`[basemap] Downloading ${URL}...`);
const dl = spawnSync('curl', ['-fSL', '--retry', '3', '-o', partial, URL], { stdio: 'inherit' });
if (dl.status !== 0) {
  rmSync(partial, { force: true });
  throw new Error(`curl exited with status ${dl.status}`);
}
const digest = await fileDigest(partial);
if (digest !== SHA256) {
  rmSync(partial, { force: true });
  throw new Error(`SHA-256 mismatch for ${FILE}: expected ${SHA256}, got ${digest}`);
}
renameSync(partial, dest);
console.log(`[basemap] Staged ${FILE} into ${destDir}`);
