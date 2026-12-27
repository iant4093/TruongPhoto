import { afterEach, describe, expect, it } from 'vitest';
import { mkdtempSync, realpathSync, rmSync, mkdirSync, writeFileSync } from 'node:fs';
import { runtimeCache } from '../scripts/runtime-cache.mjs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import {
  pickUpdatedArchive,
  releaseOptions,
  snapshotArchives,
} from '../scripts/release-artifacts.mjs';

const base = realpathSync(tmpdir());
const folders = [];
const temporaryRoot = () => {
  const root = realpathSync(mkdtempSync(join(base, 'truongphoto-release-')));
  folders.push(root);
  return root;
};
afterEach(() => {
  for (const root of folders.splice(0)) {
    if (dirname(root) !== base || !root.startsWith(join(base, 'truongphoto-release-')))
      throw new Error('Unexpected fixture directory');
    rmSync(root, { recursive: true });
  }
});

describe('Release outputs', () => {
  it('honors the JSON file, inline settings and custom target location used by a local build', () => {
    const root = temporaryRoot();
    writeFileSync(
      join(root, 'config.json'),
      JSON.stringify({ version: '1.0.235-rc.1', bundle: { createUpdaterArtifacts: false } }),
    );
    const result = releaseOptions(
      root,
      [
        '--config',
        'config.json',
        '--config={"plugins":{"updater":{"endpoints":["fixture"]}}}',
        '--target',
        'aarch64-pc-windows-msvc',
      ],
      { version: '1.0.0', bundle: { createUpdaterArtifacts: true } },
      { CARGO_TARGET_DIR: 'custom' },
    );
    expect(result).toMatchObject({
      version: '1.0.235-rc.1',
      updater: false,
      endpoint: 'fixture',
      arch: 'aarch64',
      dirs: [join(root, 'custom', 'aarch64-pc-windows-msvc', 'release', 'bundle')],
    });
  });

  it('rejects stale files, a missing signature, an old version, or an ambiguous Windows release', () => {
    const root = temporaryRoot();
    const dir = join(root, 'nsis');
    mkdirSync(dir);
    const make = (file, sign = true) => {
      writeFileSync(join(dir, file), 'archive');
      if (sign) writeFileSync(join(dir, file + '.sig'), 'test signature');
    };
    const current = 'TruongPhoto_1.2.3_x64-setup.exe';
    make('TruongPhoto_1.2.2_x64-setup.exe');
    make('TruongPhoto_1.2.3_arm64-setup.exe');
    const before = snapshotArchives([root], 'win32');
    const pick = () =>
      pickUpdatedArchive(before, snapshotArchives([root], 'win32'), '1.2.3', 'win32');
    make('TruongPhoto_1.2.1_x64-setup.exe');
    make(current, false);
    expect(pick).toThrow(/found 0/);
    writeFileSync(join(dir, current + '.sig'), 'test signature');
    expect(pick().file).toBe(current);
    make('Other_1.2.3_x64-setup.exe');
    expect(pick).toThrow(/found 2/);
  });

  it('requires the macOS archive and signature to be from the same build', () => {
    const root = temporaryRoot();
    const dir = join(root, 'macos');
    mkdirSync(dir);
    const app = join(dir, 'TruongPhoto.app.tar.gz');
    writeFileSync(app, 'previous');
    writeFileSync(app + '.sig', 'previous signature');
    const before = snapshotArchives([root], 'darwin');
    const pick = () =>
      pickUpdatedArchive(before, snapshotArchives([root], 'darwin'), '1.2.3', 'darwin');
    writeFileSync(app + '.sig', 'replacement signature');
    expect(pick).toThrow(/found 0/);
    writeFileSync(app, 'replacement archive');
    expect(pick().file).toBe('TruongPhoto.app.tar.gz');
  });
});

describe('Bundled runtime cache', () => {
  const files = ['server.exe', 'engine.dll'];
  const fill = (dir) => {
    for (const file of files) writeFileSync(join(dir, file), 'original');
  };

  it('checks the archive pin, helper dependencies and exact file contents', async () => {
    const root = temporaryRoot();
    const cache = runtimeCache(root, 'llama', 'first', files);
    mkdirSync(cache.dest, { recursive: true });
    writeFileSync(join(cache.dest, '.gitkeep'), '');
    fill(cache.dest);
    expect(await cache.ready()).toBe(false);
    await cache.stage('first.zip', fill);
    expect(await cache.ready()).toBe(true);
    expect(await runtimeCache(root, 'llama', 'second', files).ready()).toBe(false);
    writeFileSync(join(cache.dest, 'engine.dll'), 'modified');
    expect(await cache.ready()).toBe(false);
    fill(cache.dest);
    writeFileSync(join(cache.dest, 'obsolete.dll'), 'stale');
    expect(await cache.ready()).toBe(false);
    await cache.stage('first.zip', fill);
    expect(await cache.ready()).toBe(true);
    rmSync(join(cache.dest, 'engine.dll'));
    expect(await cache.ready()).toBe(false);
  });

  it('keeps the last complete runtime when a replacement fails', async () => {
    const root = temporaryRoot();
    const original = runtimeCache(root, 'ffmpeg', 'first', files);
    await original.stage('first.zip', fill);
    const next = runtimeCache(root, 'ffmpeg', 'second', files);
    await expect(
      next.stage('second.zip', (dir) => {
        writeFileSync(join(dir, 'server.exe'), 'second');
      }),
    ).rejects.toThrow(/Missing engine.dll/);
    expect(await original.ready()).toBe(true);
    await expect(
      next.stage('second.zip', () => {
        throw new Error('Copy interrupted');
      }),
    ).rejects.toThrow('Copy interrupted');
    expect(await original.ready()).toBe(true);
  });
});
