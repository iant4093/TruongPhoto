import { createHash } from 'node:crypto';
import {
  copyFileSync,
  createReadStream,
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  readlinkSync,
  realpathSync,
  renameSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join } from 'node:path';

export const basemap = {
  name: 'world-z0-z6.pmtiles',
  sha256: 'c3cfa55ab04da34648c8b32884ed0448b49c7406715cad9c9bebfa711c389265',
};

export async function fileDigest(path) {
  const hash = createHash('sha256');
  for await (const data of createReadStream(path, { highWaterMark: 1024 * 1024 }))
    hash.update(data);
  return hash.digest('hex');
}

const info = 'runtime-info.json';

// Cache only the exact set staged from a verified archive. A missing DLL, a
// changed pin, or leftovers from an older build all require a fresh staging.
async function inventory(dir) {
  const files = {};
  for (const name of readdirSync(dir).sort()) {
    if (name === '.gitkeep' || name === info) continue;
    const path = join(dir, name);
    const stat = lstatSync(path);
    if (stat.isSymbolicLink()) {
      if (dirname(realpathSync(path)) !== realpathSync(dir)) {
        throw new Error(`Expected a local library link in ${dir}: ${name}`);
      }
      files[name] = `link:${readlinkSync(path)}`;
      continue;
    }
    if (!stat.isFile() || !stat.size) throw new Error(`Invalid runtime file: ${path}`);
    files[name] = await fileDigest(path);
  }
  return files;
}

export function runtimeCache(root, name, pin, required) {
  if (!['llama', 'ffmpeg'].includes(name)) throw new Error('Unknown runtime');
  const project = realpathSync(root);
  const dest = join(project, 'src-tauri', 'resources', name);
  const complete = (files) => required.every((file) => Object.hasOwn(files, file));
  return {
    dest,
    async ready() {
      try {
        const record = JSON.parse(readFileSync(join(dest, info), 'utf8'));
        if (record.pin !== pin || !complete(record.files)) return false;
        return JSON.stringify(record.files) === JSON.stringify(await inventory(dest));
      } catch {
        return false;
      }
    },
    async stage(source, populate) {
      // Keep the last usable runtime until all files have been copied and checked.
      const target = join(project, 'target');
      mkdirSync(target, { recursive: true });
      mkdirSync(dest, { recursive: true });
      if (realpathSync(target) !== target || realpathSync(dest) !== dest) {
        throw new Error('Expected local project staging and runtime directories');
      }
      const work = mkdtempSync(join(target, `stage-${name}-`));
      const next = join(work, 'next');
      const previous = join(work, 'previous');
      mkdirSync(next);
      if (existsSync(join(dest, '.gitkeep')))
        copyFileSync(join(dest, '.gitkeep'), join(next, '.gitkeep'));
      await populate(next);
      const files = await inventory(next);
      if (!complete(files)) {
        throw new Error(
          `Incomplete ${name} runtime. Missing ${required.filter((file) => !Object.hasOwn(files, file)).join(', ')}`,
        );
      }
      writeFileSync(join(next, info), JSON.stringify({ pin, source, files }, null, 2) + '\n');
      renameSync(dest, previous);
      try {
        renameSync(next, dest);
      } catch (error) {
        renameSync(previous, dest);
        throw error;
      }
      console.log(
        `[${name}] Staged ${Object.keys(files).length} files. Previous cache: ${previous}`,
      );
    },
  };
}
