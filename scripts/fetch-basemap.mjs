#!/usr/bin/env node
// Downloads the pinned offline world basemap (zoom 0-6 Protomaps extract) into
// `src-tauri/resources/maps/` so installers ship a working offline Map view.
// Map data © OpenStreetMap contributors (ODbL) and Natural Earth (public domain).

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const FILE = 'world-z0-z6.pmtiles';
const URL = `https://github.com/iant4093/TruongPhoto/releases/download/basemap-20261129/${FILE}`;
const SHA256 = 'c3cfa55ab04da34648c8b32884ed0448b49c7406715cad9c9bebfa711c389265';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const destDir = join(root, 'src-tauri', 'resources', 'maps');
const dest = join(destDir, FILE);
mkdirSync(destDir, { recursive: true });

const sha256 = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');

if (existsSync(dest) && sha256(dest) === SHA256) {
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
const digest = sha256(partial);
if (digest !== SHA256) {
  rmSync(partial, { force: true });
  throw new Error(`SHA-256 mismatch for ${FILE}: expected ${SHA256}, got ${digest}`);
}
renameSync(partial, dest);
console.log(`[basemap] Staged ${FILE} into ${destDir}`);
