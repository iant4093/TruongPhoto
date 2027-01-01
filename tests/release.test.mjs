import { afterEach, describe, expect, it } from 'vitest';
import { mkdtempSync, readFileSync, realpathSync, rmSync, mkdirSync, writeFileSync } from 'node:fs';
import {
  checkMacBinary,
  verifyHdrFilters,
  verifyMacChatLauncher,
  verifyRuntime,
  verifyToolVersion,
  verifyWebApp,
} from '../scripts/verify-package.mjs';
import { runtimeCache } from '../scripts/runtime-cache.mjs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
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

describe('Installed application', () => {
  it('runs bundled helpers from their own directory even when the bundle path is relative', () => {
    const dir = join('target', 'release', 'TruongPhoto.app', 'Contents', 'Resources', 'ffmpeg');
    verifyToolVersion(dir, 'ffmpeg', '-version', (exe, flags, options) => {
      expect(options.cwd).toBe(resolve(dir));
      expect(exe).toBe(resolve(dir, 'ffmpeg'));
      expect(flags).toEqual(['-version']);
      return { status: 0, stdout: 'ffmpeg version 1', stderr: '' };
    });
    expect(() =>
      verifyToolVersion(dir, 'ffprobe', '-version', () => ({
        status: 1,
        stdout: '',
        stderr: 'failed to start',
      })),
    ).toThrow(/failed to start/);
  });
  it('checks macOS deployment targets and external links in bundled tools', () => {
    const valid = '   minos 14.0\n     sdk 26.0\n';
    const links =
      'ffmpeg:\n\t/usr/lib/libc++.1.dylib\n\t/System/Library/Frameworks/CoreMedia.framework/CoreMedia\n\t@rpath/libllama.dylib';
    checkMacBinary('ffmpeg', '14.0', valid, links);
    checkMacBinary('llama-server', '14.0', ' minos 13.3.0', links);
    expect(() => checkMacBinary('ffprobe', '14.0', 'sdk 26.0', links)).toThrow(/Missing minimum/);
    expect(() => checkMacBinary('ffmpeg', '14.0', valid + ' minos 26.0\n', links)).toThrow(
      /requires macOS 26/,
    );
    expect(() => checkMacBinary('ffmpeg', '14.0', ' minos 14.0.1', links)).toThrow(
      /requires macOS/,
    );
    expect(() =>
      checkMacBinary('ffmpeg', '14.0', valid, links + '\n\t/opt/homebrew/lib/libzimg.dylib'),
    ).toThrow(/external library/);
  });

  it('requires the exact installed HDR filters for RAW and video', () => {
    const scale = ' .S zscale            V->V   Scale\n';
    const tone = ' .S tonemap           V->V   Tone map\n';
    verifyHdrFilters('ffmpeg', () => scale + tone);
    expect(() => verifyHdrFilters('ffmpeg', () => tone)).toThrow(/zscale/);
    expect(() =>
      verifyHdrFilters('ffmpeg', () => scale + tone.replace('tonemap ', 'tonemap_opencl ')),
    ).toThrow(/tonemap/);
  });

  it('checks Balanced runtime arguments without opening a model', () => {
    for (const tool of ['llama-server', 'llama-server.exe']) {
      verifyToolVersion('llama', tool, '--version', (_exe, flags) => {
        expect(flags).toEqual([
          '--cache-ram',
          '128',
          '--no-repack',
          '--image-max-tokens',
          '70',
          '-b',
          '512',
          '-ub',
          '256',
          '--no-warmup',
          '--poll',
          '0',
          '--poll-batch',
          '0',
          ...(tool === 'llama-server.exe' ? ['--load-mode', 'none'] : []),
          '--version',
        ]);
        return { status: 0, stdout: 'version 1', stderr: '' };
      });
    }
  });
  it('exercises the installed Mac launcher with version flags and no weights', async () => {
    const dir = join('TruongPhoto.app', 'Contents', 'Resources', 'llama');
    await verifyMacChatLauncher(dir, async (exe, flags, options) => {
      expect(exe).toBe(resolve(dir, 'tp-chat-launcher'));
      expect(options.cwd).toBe(resolve(dir));
      expect(options.env.LLAMA_SERVER_CHILD_ROLE).toBe('instance');
      expect(options.env.LLAMA_SERVER_ROUTER_PORT).toBe('0');
      expect(flags.at(-1)).toBe('--version');
      expect(flags).not.toContain('--model');
      return { stdout: '', stderr: 'version: b12596' };
    });
    await expect(
      verifyMacChatLauncher(dir, async () => ({ stdout: '', stderr: '' })),
    ).rejects.toThrow(/no version/);
  });
  it('rejects a missing or modified helper even if the directory and manifest are present', async () => {
    const root = temporaryRoot();
    const cache = runtimeCache(root, 'llama', 'pin', ['tool']);
    await cache.stage('tool.zip', (dir) => writeFileSync(join(dir, 'tool'), 'complete'));
    const installed = join(root, 'installed');
    mkdirSync(installed);
    const manifest = JSON.parse(readFileSync(join(cache.dest, 'runtime-info.json'), 'utf8'));
    writeFileSync(join(installed, 'runtime-info.json'), JSON.stringify(manifest));
    await expect(verifyRuntime(cache.dest, installed, true)).rejects.toThrow();
    writeFileSync(join(installed, 'tool'), 'damaged');
    await expect(verifyRuntime(cache.dest, installed, false)).rejects.toThrow(/bytes differ/);
    writeFileSync(join(installed, 'tool'), 'complete');
    expect(await verifyRuntime(cache.dest, installed, false)).toBe(1);
  });
  it('requires working setup JSON and the actual JS referenced by the packaged page', async () => {
    const origin = 'http://127.0.0.1:38420';
    const page = () =>
      new Response('<script type="module" crossorigin src="/assets/main-abc.js"></script>', {
        headers: { 'Content-Type': 'text/html', 'Cache-Control': 'no-cache' },
      });
    const site = (url) => {
      if (url.pathname === '/api/setup/status') return Response.json({ initialized: false });
      if (url.pathname === '/') return page();
      if (url.pathname === '/assets/main-abc.js')
        return new Response('export {};', { headers: { 'Content-Type': 'text/javascript' } });
      throw new Error('Unexpected URL');
    };
    await verifyWebApp(origin, site);
    await expect(
      verifyWebApp(origin, (url) => (url.pathname.endsWith('.js') ? page() : site(url))),
    ).rejects.toThrow();
    await expect(verifyWebApp(origin, () => Response.json({}))).rejects.toThrow();
  });
});
