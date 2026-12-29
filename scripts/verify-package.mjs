// Run against the installed resources on the desktop build runner. All
// helper commands stop at version output. No model or photo is needed.
import assert from 'node:assert/strict';
import { execFile, spawnSync } from 'node:child_process';
import { promisify } from 'node:util';
import { readFileSync, statSync } from 'node:fs';
import { basename, join, resolve } from 'node:path';
import { basemap, fileDigest } from './runtime-cache.mjs';

export async function verifyRuntime(source, installed, signedMac) {
  const manifest = (dir) => JSON.parse(readFileSync(join(dir, 'runtime-info.json'), 'utf8'));
  const expected = manifest(source);
  assert.deepEqual(
    manifest(installed),
    expected,
    'Installed runtime manifest differs from the staged manifest',
  );
  const entries = Object.entries(expected.files);
  assert.ok(entries.length, 'Runtime manifest was empty');
  for (const [file, hash] of entries) {
    assert.equal(basename(file), file);
    const path = join(installed, file);
    const stat = statSync(path);
    assert.ok(stat.isFile() && stat.size > 0, `Incomplete packaged file ${file}`);
    // macOS signs nested binaries and can expand local library links at bundle time.
    if (!signedMac) assert.equal(await fileDigest(path), hash, `Packaged bytes differ for ${file}`);
  }
  return entries.length;
}

const balancedFlags = [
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
];

// The desktop uses the launcher on macOS. Probe that signed path too. execFile
// keeps stdin open while --version runs, unlike a synchronous spawn with EOF.
export async function verifyMacChatLauncher(installed, run = promisify(execFile)) {
  const cwd = resolve(installed);
  const { stdout, stderr } = await run(
    join(cwd, 'tp-chat-launcher'),
    [...balancedFlags, '--version'],
    {
      cwd,
      timeout: 30_000,
      killSignal: 'SIGKILL',
      env: { ...process.env, LLAMA_SERVER_ROUTER_PORT: '0', LLAMA_SERVER_CHILD_ROLE: 'instance' },
    },
  );
  assert.match(
    `${stdout}\n${stderr}`,
    /version/i,
    'Packaged Mac chat launcher returned no version',
  );
}

export function verifyToolVersion(installed, tool, flag, run = spawnSync) {
  // The workflow passes a relative macOS bundle path. Resolve it before
  // switching to the helper directory for its adjacent dynamic libraries.
  const cwd = resolve(installed);
  // Place the current Balanced arguments before --version so an incompatible
  // bundled CLI can reject unknown options before we ship a new runtime.
  const flags =
    tool === 'llama-server.exe'
      ? [...balancedFlags, '--load-mode', 'none', flag]
      : tool === 'llama-server'
        ? [...balancedFlags, flag]
        : [flag];
  const probe = run(join(cwd, tool), flags, {
    cwd,
    timeout: 30_000,
    encoding: 'utf8',
    windowsHide: true,
  });
  if (probe.error) throw probe.error;
  const output = `${probe.stdout}\n${probe.stderr}`.trim();
  assert.equal(
    probe.status,
    0,
    `${tool} version check failed (${probe.status}) ${output.slice(-500)}`,
  );
  assert.match(output, /version/i, `${tool} returned no version`);
}

export async function verifyResources(stagedRoot, resourceRoot) {
  const mac = process.platform === 'darwin';
  for (const name of ['ffmpeg', 'llama']) {
    const installed = join(resourceRoot, name);
    const count = await verifyRuntime(join(stagedRoot, name), installed, mac);
    for (const tool of name === 'llama' ? ['llama-server'] : ['ffmpeg', 'ffprobe']) {
      verifyToolVersion(
        installed,
        mac ? tool : `${tool}.exe`,
        name === 'llama' ? '--version' : '-version',
      );
    }
    if (mac && name === 'llama') await verifyMacChatLauncher(installed);
    console.log(`Validated ${count} installed ${name} files and version output`);
  }
  assert.equal(
    await fileDigest(join(resourceRoot, 'maps', basemap.name)),
    basemap.sha256,
    'Offline map does not match the pinned file',
  );
}

export async function verifyWebApp(origin, request = fetch) {
  const get = async (path, mime) => {
    const url = new URL(path, origin);
    assert.equal(url.origin, origin);
    const response = await request(url, { signal: AbortSignal.timeout(10_000), redirect: 'error' });
    assert.equal(response.status, 200, `Packaged app failed to serve ${path}`);
    assert.match(response.headers.get('content-type') ?? '', mime);
    return response;
  };
  const setup = await (await get('/api/setup/status', /application\/json/)).json();
  assert.equal(typeof setup.initialized, 'boolean');
  const entry = await get('/', /text\/html/);
  assert.match(entry.headers.get('cache-control') ?? '', /no-cache|no-store/);
  const html = await entry.text();
  const script = html.match(/<script\b[^>]*\bsrc=["']([^"']+\.js)["']/i)?.[1];
  assert.ok(script, 'The embedded page has no bundled script');
  const bundle = await get(script, /javascript/);
  assert.ok((await bundle.arrayBuffer()).byteLength > 0, 'The embedded script is empty');
  console.log('Embedded server, web page and application script passed');
}
