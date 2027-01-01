#!/usr/bin/env node
// CI launch check for a freshly built desktop installer.
// macOS: checks the built .app; Windows: silently installs the NSIS setup.
// Then confirms every bundled helper and resource folder from tauri.conf.json is present,
// starts the app and fails if it exits within the first seconds.
//
// Usage: node .github/scripts/smoke-installer.mjs <path/to/tauri.conf.json> <bundle dir>
import { installWindows, macExecutable, prepareLaunchCheck } from './upgrade-check.mjs';
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { verifyMacBundle, verifyResources } from '../../scripts/verify-package.mjs';

const [confPath, bundleDir] = process.argv.slice(2);
if (!confPath || !bundleDir) {
  console.error('usage: smoke-installer.mjs <tauri.conf.json> <bundle dir>');
  process.exit(2);
}
const conf = JSON.parse(readFileSync(confPath, 'utf8'));
const product = conf.productName;

const fail = (msg) => {
  console.error(`::error::${msg}`);
  process.exit(1);
};

const launchCheck = await prepareLaunchCheck(conf);
let exe, resourceRoot, binDir;
if (process.platform === 'darwin') {
  const app = join(bundleDir, 'macos', `${product}.app`);
  if (!existsSync(app)) fail(`Missing app bundle ${app}`);
  exe = macExecutable(app);
  verifyMacBundle(app, exe, conf.bundle.macOS.minimumSystemVersion);
  resourceRoot = join(app, 'Contents', 'Resources');
  binDir = join(app, 'Contents', 'MacOS');
} else if (process.platform === 'win32') {
  const setups = readdirSync(join(bundleDir, 'nsis')).filter((f) => f.endsWith('-setup.exe'));
  if (setups.length !== 1) fail(`Expected 1 NSIS installer, found ${setups.length}`);
  const setup = join(bundleDir, 'nsis', setups[0]);
  console.log(`Installing ${setup} silently`);
  exe = installWindows(setup, conf);
  resourceRoot = dirname(exe);
  binDir = resourceRoot;
} else {
  fail(`Unsupported platform ${process.platform}`);
}
console.log(`App executable: ${exe}`);
if (!existsSync(exe)) fail(`Missing app executable ${exe}`);

// Bundled helpers (externalBin) sit next to the main executable.
const missing = [];
for (const bin of conf.bundle?.externalBin ?? []) {
  const name = basename(bin) + (process.platform === 'win32' ? '.exe' : '');
  if (!existsSync(join(binDir, name))) missing.push(name);
}
// Resource folders and files from bundle.resources (map or list form).
const resources = conf.bundle?.resources;
const targets = Array.isArray(resources)
  ? resources.map((src) => src.replace(/\/?\*.*$/, ''))
  : Object.entries(resources ?? {}).map(([src, target]) =>
      target && target !== '.' ? target : src.replace(/\/?\*.*$/, ''),
    );
for (const t of targets) {
  const rel = t.replace(/\/+$/, '');
  if (!rel) continue;
  const p = join(resourceRoot, ...rel.split('/'));
  if (!existsSync(p)) {
    missing.push(rel);
    continue;
  }
  if (statSync(p).isDirectory() && readdirSync(p).length === 0) missing.push(`${rel} (empty)`);
}
if (missing.length) fail(`Installed app is missing bundled files: ${missing.join(', ')}`);
console.log(
  `Bundled helpers and resources present (${targets.length + (conf.bundle?.externalBin?.length ?? 0)} checked)`,
);

await verifyResources(join(dirname(confPath), 'resources'), resourceRoot);

await launchCheck(exe);
console.log('Installed application passed its launch checks.');
