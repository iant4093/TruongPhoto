import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { join, resolve } from 'node:path';

// Read the same JSON overrides as the Tauri CLI, including a --config file.
// Only these fields are used by the release wrapper.
export function releaseOptions(root, args, conf, env) {
  let version = conf.version;
  let updater = conf.bundle?.createUpdaterArtifacts;
  let endpoint = conf.plugins?.updater?.endpoints?.[0] ?? '';
  let target;
  let targetDir = env.CARGO_TARGET_DIR;
  for (let i = 0; i < args.length; i++) {
    const [flag, ...inline] = args[i].split('=');
    const value = () => (inline.length ? inline.join('=') : args[++i]);
    if (flag === '--config' || flag === '-c') {
      const input = value();
      const override = JSON.parse(
        input.trimStart().startsWith('{')
          ? input
          : readFileSync(resolve(root, input), 'utf8').replace(/^\uFEFF/, ''),
      );
      version = override.version ?? version;
      updater = override.bundle?.createUpdaterArtifacts ?? updater;
      endpoint = override.plugins?.updater?.endpoints?.[0] ?? endpoint;
    } else if (flag === '--target' || flag === '-t') {
      target = value();
    } else if (flag === '--target-dir') {
      targetDir = value();
    }
  }
  const roots = targetDir
    ? [resolve(root, targetDir)]
    : [join(root, 'target'), join(root, 'src-tauri', 'target')];
  const dirs = roots.map((dir) =>
    join(dir, target ?? '', args.includes('--debug') ? 'debug' : 'release', 'bundle'),
  );
  const arch = target?.split('-')[0] ?? (process.arch === 'arm64' ? 'aarch64' : 'x86_64');
  return { version, updater, endpoint, dirs, arch };
}

function stamp(path) {
  const stat = statSync(path, { bigint: true, throwIfNoEntry: false });
  return stat?.isFile() && stat.size > 0n
    ? `${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}`
    : undefined;
}

// Never promote an old signature, an incomplete output, or a Windows MSI.
export function snapshotArchives(dirs, platform = process.platform) {
  const sub = platform === 'darwin' ? 'macos' : platform === 'win32' ? 'nsis' : 'appimage';
  const files = new Map();
  for (const bundleDir of dirs) {
    const dir = join(bundleDir, sub);
    if (!existsSync(dir)) continue;
    for (const file of readdirSync(dir)) {
      const path = join(dir, file);
      const key = stamp(path);
      if (key) files.set(path, { bundleDir, file, key });
    }
  }
  return files;
}

export function pickUpdatedArchive(before, after, version, platform = process.platform) {
  const matches = [];
  for (const [path, entry] of after) {
    const sigPath = `${path}.sig`;
    const signature = after.get(sigPath);
    if (
      !signature ||
      signature.key === before.get(sigPath)?.key ||
      entry.key === before.get(path)?.key
    )
      continue;
    if (
      platform === 'win32' &&
      (!entry.file.includes(`_${version}_`) || !entry.file.endsWith('-setup.exe'))
    )
      continue;
    if (platform === 'darwin' && !entry.file.endsWith('.app.tar.gz')) continue;
    if (platform === 'linux' && !/\.AppImage(?:\.tar\.gz)?$/i.test(entry.file)) continue;
    matches.push({ ...entry, sigPath });
  }
  if (matches.length !== 1)
    throw new Error(
      `Expected one freshly signed updater for ${version}, found ${matches.length}. Check the bundle directory and target.`,
    );
  return matches[0];
}
