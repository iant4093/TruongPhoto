// Upgrade coverage on disposable hosted desktop runners only. Use an actual
// signed release to create the source schema, then verify a curated profile
// survives the new installation and its next cold start.
import assert from 'node:assert/strict';
import { randomInt } from 'node:crypto';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import {
  closeSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  writeSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { verifyArtifactSignature } from './verify-minisign.mjs';
import { fileDigest } from '../../scripts/runtime-cache.mjs';
import { verifyWebApp } from '../../scripts/verify-package.mjs';

const windows = process.platform === 'win32';
const platform = windows ? 'windows-x86_64' : 'darwin-aarch64';
const installer = windows ? 'TruongPhoto-Windows-Setup.exe' : 'TruongPhoto-macOS.app.tar.gz';
// A legacy migration and a current-layout library. Keep the order so
// each Windows setup is a forward upgrade of the preceding installation.
const baselines = [
  {
    version: '1.0.234',
    schema: 18,
    digest: windows
      ? 'f006cf150d99e759c3e1c2eef413c197aa3377236acbcc74378a0fdc3da7c4e4'
      : '6a7ef464b86b13dc0d190ac26909abea9aaeccbeb6c5bc6083699a02691da99a',
  },
  {
    version: '1.0.309',
    schema: 21,
    digest: windows
      ? '03d1d6eb6d2ab06e5ba70650a832095e1151627a41b48c4c60f791aeeaf5716b'
      : 'a65f37922b631a5a3ecf2a4a9ba66c28fee7387d4cc461b9f4a6499b73c0fb23',
  },
];

export function macExecutable(app) {
  const plist = join(app, 'Contents', 'Info.plist');
  const binary = execFileSync('plutil', ['-extract', 'CFBundleExecutable', 'raw', plist], {
    encoding: 'utf8',
  }).trim();
  return join(app, 'Contents', 'MacOS', binary);
}

export function installWindows(setup, conf) {
  execFileSync(setup, ['/S'], { stdio: 'inherit', windowsHide: true, timeout: 180_000 });
  for (const root of [process.env.LOCALAPPDATA, process.env.ProgramFiles].filter(Boolean)) {
    const dir = join(root, conf.productName);
    if (!existsSync(dir)) continue;
    const exes = readdirSync(dir).filter(
      (file) => file.toLowerCase().endsWith('.exe') && !/^uninstall/i.test(file),
    );
    const main = conf.mainBinaryName
      ? `${conf.mainBinaryName}.exe`
      : (exes.find((f) => f.toLowerCase() === `${conf.productName.toLowerCase()}.exe`) ?? exes[0]);
    if (main && existsSync(join(dir, main))) return join(dir, main);
  }
  throw new Error('Windows setup did not install the desktop application');
}

async function launch(exe, root, port, settle, exercise) {
  const host = '127.0.0.1';
  const logPath = join(root, `launch-${port}.log`);
  const log = openSync(logPath, 'w');
  const child = spawn(exe, [], {
    env: {
      ...process.env,
      TP_BIND_HOST: host,
      TP_PORT: String(port),
      TP_DATA_DIR: join(root, 'profile'),
    },
    stdio: ['ignore', log, log],
    detached: !windows,
  });
  closeSync(log);
  let finished;
  const closed = new Promise((resolve) => {
    child.once('exit', (code, signal) => {
      finished = `exit ${code} or signal ${signal}`;
      resolve();
    });
    child.once('error', (error) => {
      finished = String(error);
      resolve();
    });
  });
  try {
    await Promise.race([closed, delay(settle * 1000, undefined, { ref: false })]);
    if (finished) throw new Error(`App failed at startup (${finished})`);
    const address = `http://${host}:${port}`;
    await verifyWebApp(address);
    if (exercise) await exercise(address);
    if (finished) throw new Error(`App exited during launch checks (${finished})`);
  } catch (error) {
    console.error(readFileSync(logPath, 'utf8').split('\n').slice(-24).join('\n'));
    throw error;
  } finally {
    if (!finished && child.pid) {
      if (windows)
        spawnSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], {
          stdio: 'ignore',
          windowsHide: true,
          timeout: 15000,
        });
      else {
        try {
          process.kill(-child.pid, 'SIGKILL');
        } catch {
          child.kill('SIGKILL');
        }
      }
      await Promise.race([closed, delay(15000, undefined, { ref: false })]);
      if (!finished)
        throw new Error('Could not stop the test instance before reopening its library');
    }
  }
}

function download(root, origin, name) {
  const dest = join(root, name);
  execFileSync(
    'curl',
    ['-fsSL', '--retry', '3', '--max-time', '180', '-o', dest, `${origin}/${name}`],
    { stdio: 'inherit' },
  );
  return dest;
}

async function baselineApp(root, conf, { version, digest }) {
  const origin = `https://github.com/iant4093/TruongPhoto/releases/download/v${version}`;
  const manifest = JSON.parse(readFileSync(download(root, origin, 'latest.json'), 'utf8'));
  assert.equal(manifest.version, version);
  const entry = manifest.platforms[platform];
  assert.equal(entry.url, `${origin}/${installer}`);
  const archive = download(root, origin, installer);
  assert.equal(await fileDigest(archive), digest, `Unexpected ${version} installer`);
  await verifyArtifactSignature(archive, entry.signature, conf.plugins.updater.pubkey);
  console.log(`Verified ${version} ${platform} package`);
  if (windows) return installWindows(archive, conf);
  execFileSync('tar', ['-xzf', archive, '-C', root], { stdio: 'inherit' });
  return macExecutable(join(root, `${conf.productName}.app`));
}

// Use only a synthetic account and a single repository-owned PNG in the
// disposable runner. Reopen the same photo and conversation via the public
// API after each restart, independently of the database format checks.
function upgradeLibrary(root) {
  const serverPin = String(randomInt(100000, 1000000));
  const profilePin = String(randomInt(1000, 10000));
  const photos = join(root, 'sample');
  mkdirSync(photos);
  const photo = join(photos, 'sample.png');
  const source = join(process.cwd(), 'public', 'app-icon.png');
  copyFileSync(source, photo);
  let user, asset, conversation;
  const question = 'Show my favorites';

  return async (address, restoring = false) => {
    const first = !user;
    let cookie;
    const request = async (path, data, method = data ? 'POST' : 'GET') => {
      const headers = { origin: address };
      if (data) headers['content-type'] = 'application/json';
      if (cookie) headers.cookie = cookie;
      const response = await fetch(address + path, {
        headers,
        method,
        body: data ? JSON.stringify(data) : undefined,
        signal: AbortSignal.timeout(20000),
        redirect: 'error',
      });
      if (!response.ok) throw new Error(`${method} ${path} returned ${response.status}`);
      if (!cookie && method === 'POST') {
        cookie = response.headers
          .getSetCookie()
          .find((v) => v.startsWith('tp_session='))
          ?.split(';')[0];
        assert.ok(cookie, 'Missing test account session');
      }
      return response.json();
    };
    const setup = await request('/api/setup/status');
    assert.equal(setup.is_direct_loopback, true);
    assert.equal(setup.initialized, !first);
    if (first) {
      const created = await request('/api/setup/initialize', {
        admin_username: 'fixture',
        admin_display_name: 'Desktop fixture',
        admin_profile_pin: profilePin,
        server_pin: serverPin,
        managed_uploads_dir: join(root, 'uploads'),
        thumbnails_dir: join(root, 'thumbs'),
        cache_dir: join(root, 'cache'),
        backup_dir: join(root, 'backups'),
        initial_folder_path: photos,
        initial_folder_name: 'Samples',
      });
      user = created.user.id;
      assert.ok(user);
      await request('/api/admin/ai/chat-tier', { tier: 'tier0', vlm_rerank_enabled: false });
      const deadline = Date.now() + 60000;
      while (Date.now() < deadline) {
        const listing = await request('/api/assets');
        if (listing.items.length) {
          assert.equal(listing.total_count, 1);
          asset = listing.items[0].id;
          break;
        }
        await delay(1000);
      }
      assert.ok(asset, 'The previous desktop did not import the sample');
      await request(`/api/assets/${asset}/favorite`, { is_favorite: true }, 'PATCH');
      const thread = await request('/api/chat/sessions', { title: 'Saved conversation' });
      conversation = thread.session.id;
      assert.ok(conversation);
      const turn = await request(`/api/chat/sessions/${conversation}/messages`, {
        content: question,
      });
      assert.equal(turn.assistant_message.role, 'assistant');
    } else {
      const login = await request('/api/auth/login', {
        user_id: user,
        profile_pin: profilePin,
        server_pin: serverPin,
      });
      assert.equal(login.user.id, user);
      if (!restoring) {
        const runtime = await request('/api/chat/runtime?compact=true');
        assert.equal(runtime.active_chat_tier, 'tier0');
        assert.equal(runtime.chat_bytes, 0);
        const health = await request('/api/admin/ai/health');
        assert.equal(health.missing_face_vectors, 0, 'The saved face vector is missing');
        assert.equal(health.empty_people, 0, 'The saved face assignment is missing');
        assert.equal(
          existsSync(join(root, 'profile', 'vectors')),
          false,
          'A second vector store was created outside the library',
        );
        console.log(
          'Verified the saved face assignment and embedding in the original vector store',
        );
      }
    }
    const favorites = await request('/api/assets?favorite=true');
    assert.equal(favorites.total_count, 1);
    assert.equal(favorites.items[0].id, asset);
    assert.equal(favorites.items[0].is_favorite, true);
    const saved = await request(`/api/chat/sessions/${conversation}`);
    assert.equal(saved.messages.length, 2);
    assert.equal(saved.messages.find((m) => m.role === 'user')?.content, question);
    assert.equal(await fileDigest(photo), await fileDigest(source), 'Original photo was changed');
    console.log('Verified fixture account, favorite, original photo and Basic chat history');
  };
}

// Check just the header and first component, regardless of preallocation.
function checkFixtureVector(root, seed) {
  const path = join(root, 'profile', 'data', 'vectors', 'faces.f16');
  const file = openSync(path, seed ? 'r+' : 'r');
  try {
    const prefix = Buffer.alloc(34);
    assert.equal(readSync(file, prefix, 0, prefix.length, 0), prefix.length);
    assert.equal(prefix.toString('ascii', 0, 8), 'TPVEC16\0');
    assert.equal(prefix.readUInt32LE(8), 512);
    if (seed) {
      assert.equal(prefix.readBigUInt64LE(16), 0n);
      prefix.writeBigUInt64LE(1n, 16);
      prefix.writeUInt16LE(0x3c00, 32); // 1.0 in half precision
      assert.equal(writeSync(file, prefix, 0, prefix.length, 0), prefix.length);
    } else {
      assert.equal(prefix.readBigUInt64LE(16), 1n);
      assert.equal(prefix.readUInt16LE(32), 0x3c00);
    }
  } finally {
    closeSync(file);
  }
}

async function checkProfile(root, stage, schema) {
  const { DatabaseSync } = await import('node:sqlite');
  const path = join(root, 'profile', 'data', 'library.db');
  assert.ok(existsSync(path), 'The desktop app did not create its isolated library');
  const db = new DatabaseSync(path);
  try {
    db.exec('PRAGMA busy_timeout=5000');
    const version = db
      .prepare('SELECT MAX(version) AS current FROM schema_migrations')
      .get().current;
    if (stage === 'seed') {
      assert.equal(version, schema);
      // The previous app created an empty preallocated face store. Give
      // the placeholder face a synthetic 512-dimensional unit vector.
      checkFixtureVector(root, true);
      db.exec(`
        INSERT INTO people(id,name,is_pinned,created_at_ms,updated_at_ms)
          VALUES ('upgrade-fixture','Test profile',1,1,1);
        INSERT INTO faces(id,asset_id,person_id,bbox_x,bbox_y,bbox_w,bbox_h,det_score,
                          vector_id,assigned_by,created_at_ms,updated_at_ms)
          VALUES ('upgrade-face',(SELECT id FROM assets LIMIT 1),'upgrade-fixture',
                  0.1,0.1,0.4,0.4,0.99,0,'manual',1,1);
        INSERT INTO face_embeddings(vector_id,face_id,created_at_ms) VALUES (0,'upgrade-face',1);
      `);
    } else {
      if (stage === 'restore') {
        assert.equal(
          version,
          schema,
          'The original executable did not open the pre-upgrade database',
        );
      } else {
        assert.equal(stage, 'upgrade');
        assert.ok(version >= 23, `The new desktop app left the library at schema ${version}`);
        const usage = db.prepare(
          'SELECT total_bytes, (SELECT COALESCE(SUM(size_bytes), 0) FROM lru_cache_entries) AS measured FROM cache_usage WHERE id=1',
        ).get();
        assert.equal(usage.total_bytes, usage.measured);
      }
      checkFixtureVector(root, false);
      const person = db
        .prepare("SELECT name,is_pinned FROM people WHERE id='upgrade-fixture'")
        .get();
      assert.equal(person?.name, 'Test profile');
      assert.equal(person?.is_pinned, 1);
      const face = db
        .prepare("SELECT person_id, vector_id FROM faces WHERE id='upgrade-face'")
        .get();
      assert.equal(face?.person_id, 'upgrade-fixture');
      assert.equal(face?.vector_id, 0);
    }
    assert.equal(db.prepare('PRAGMA quick_check').get().quick_check, 'ok');
    assert.equal(db.prepare('PRAGMA foreign_key_check').all().length, 0);
    console.log(`Verified library schema ${version}, database integrity and upgrade fixture`);
  } finally {
    db.close();
  }
}

async function prepareBaseline(conf, baseline, settle) {
  const { version, schema } = baseline;
  const root = mkdtempSync(join(tmpdir(), `truongphoto-upgrade-${version}-`));
  const exercise = upgradeLibrary(root);
  const restore = join(root, 'restore');
  const previous = await baselineApp(root, conf, baseline);
  mkdirSync(restore);
  let previousExe = previous;
  // The next Windows installer will replace this installation. Preserve
  // the verified application alongside its own untouched data snapshot.
  if (windows) {
    const oldApp = join(restore, 'app');
    cpSync(dirname(previous), oldApp, { recursive: true, errorOnExist: true, force: false });
    previousExe = join(oldApp, basename(previous));
    assert.equal(await fileDigest(previousExe), await fileDigest(previous));
  }
  await launch(previous, root, 38421, settle, exercise);
  await checkProfile(root, 'seed', schema);
  cpSync(join(root, 'profile'), join(restore, 'profile'), {
    recursive: true,
    errorOnExist: true,
    force: false,
  });
  return async (exe) => {
    await launch(exe, root, 38420, settle, exercise);
    await checkProfile(root, 'upgrade', schema);
    await launch(exe, root, 38422, settle, exercise);
    await checkProfile(root, 'upgrade', schema);
    console.log(`${version} upgrade and second launch passed`);
    // Never open an upgraded database with an older binary.
    await launch(previousExe, restore, 38423, settle, (address) => exercise(address, true));
    await checkProfile(restore, 'restore', schema);
    await checkProfile(root, 'upgrade', schema);
    console.log(`${version} rollback with matching pre-upgrade data passed`);
  };
}

export async function prepareLaunchCheck(conf) {
  const upgrade =
    process.env.GITHUB_ACTIONS === 'true' &&
    process.env.GITHUB_REPOSITORY === 'iant4093/TruongPhoto' &&
    process.env.RUNNER_ENVIRONMENT === 'github-hosted' &&
    ['push', 'workflow_dispatch'].includes(process.env.GITHUB_EVENT_NAME);
  const settle = Number(process.env.SMOKE_SECONDS || 20);
  if (!upgrade) {
    const root = mkdtempSync(join(tmpdir(), 'truongphoto-desktop-check-'));
    return (exe) => launch(exe, root, 38420, settle);
  }
  const checks = [];
  for (const baseline of baselines) checks.push(await prepareBaseline(conf, baseline, settle));
  return async (exe) => {
    for (const check of checks) await check(exe);
  };
}
