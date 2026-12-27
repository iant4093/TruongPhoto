// Upgrade coverage on disposable hosted desktop runners only. Use an actual
// signed release to create the source schema, then verify a curated profile
// survives the new installation and its next cold start.
import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { closeSync, existsSync, mkdtempSync, openSync, readFileSync, readdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { verifyArtifactSignature } from './verify-minisign.mjs';
import { fileDigest } from '../../scripts/runtime-cache.mjs';
import { verifyWebApp } from '../../scripts/verify-package.mjs';

const windows = process.platform === 'win32';
const origin = 'https://github.com/iant4093/TruongPhoto/releases/download/v1.0.234';
const baseline = windows
  ? {
      platform: 'windows-x86_64',
      file: 'TruongPhoto-Windows-Setup.exe',
      digest: 'f006cf150d99e759c3e1c2eef413c197aa3377236acbcc74378a0fdc3da7c4e4',
    }
  : {
      platform: 'darwin-aarch64',
      file: 'TruongPhoto-macOS.app.tar.gz',
      digest: '6a7ef464b86b13dc0d190ac26909abea9aaeccbeb6c5bc6083699a02691da99a',
    };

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

async function launch(exe, root, port, settle) {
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
    await verifyWebApp(`http://${host}:${port}`);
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

function download(root, name) {
  const dest = join(root, name);
  execFileSync(
    'curl',
    ['-fsSL', '--retry', '3', '--max-time', '180', '-o', dest, `${origin}/${name}`],
    { stdio: 'inherit' },
  );
  return dest;
}

async function baselineApp(root, conf) {
  const manifest = JSON.parse(readFileSync(download(root, 'latest.json'), 'utf8'));
  assert.equal(manifest.version, '1.0.234');
  const entry = manifest.platforms[baseline.platform];
  assert.equal(entry.url, `${origin}/${baseline.file}`);
  const archive = download(root, baseline.file);
  assert.equal(await fileDigest(archive), baseline.digest, 'Unexpected 1.0.234 installer');
  await verifyArtifactSignature(archive, entry.signature, conf.plugins.updater.pubkey);
  console.log(`Verified baseline ${baseline.platform} package`);
  if (windows) return installWindows(archive, conf);
  execFileSync('tar', ['-xzf', archive, '-C', root], { stdio: 'inherit' });
  return macExecutable(join(root, `${conf.productName}.app`));
}

async function checkProfile(root, seed) {
  const { DatabaseSync } = await import('node:sqlite');
  const path = join(root, 'profile', 'data', 'library.db');
  assert.ok(existsSync(path), 'The desktop app did not create its isolated library');
  const db = new DatabaseSync(path);
  try {
    db.exec('PRAGMA busy_timeout=5000');
    const version = db
      .prepare('SELECT MAX(version) AS current FROM schema_migrations')
      .get().current;
    if (seed) {
      assert.equal(version, 18);
      db.exec(
        "INSERT INTO people(id,name,is_pinned,created_at_ms,updated_at_ms) VALUES ('upgrade-fixture','Test profile',1,1,1)",
      );
    } else {
      assert.ok(version >= 21, `The new desktop app left the library at schema ${version}`);
      const person = db
        .prepare("SELECT name,is_pinned FROM people WHERE id='upgrade-fixture'")
        .get();
      assert.equal(person?.name, 'Test profile');
      assert.equal(person?.is_pinned, 1);
    }
    assert.equal(db.prepare('PRAGMA quick_check').get().quick_check, 'ok');
    assert.equal(db.prepare('PRAGMA foreign_key_check').all().length, 0);
    console.log(`Verified library schema ${version}, database integrity and upgrade fixture`);
  } finally {
    db.close();
  }
}

export async function prepareLaunchCheck(conf) {
  const root = mkdtempSync(join(tmpdir(), 'truongphoto-desktop-check-'));
  const upgrade =
    process.env.GITHUB_ACTIONS === 'true' &&
    process.env.GITHUB_REPOSITORY === 'iant4093/TruongPhoto' &&
    process.env.RUNNER_ENVIRONMENT === 'github-hosted' &&
    ['push', 'workflow_dispatch'].includes(process.env.GITHUB_EVENT_NAME);
  const settle = Number(process.env.SMOKE_SECONDS || 20);
  if (upgrade) {
    const previous = await baselineApp(root, conf);
    await launch(previous, root, 38421, settle);
    await checkProfile(root, true);
  }
  return async (exe) => {
    await launch(exe, root, 38420, settle);
    if (upgrade) {
      await checkProfile(root, false);
      await launch(exe, root, 38422, settle);
      await checkProfile(root, false);
      console.log('1.0.234 upgrade and second launch passed');
    }
  };
}
