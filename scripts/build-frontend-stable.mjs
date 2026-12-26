import { createHash } from 'node:crypto';
import { existsSync, lstatSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const desktop = resolve(dirname(fileURLToPath(import.meta.url)), '../apps/desktop');

function directoryExists(path) {
  try {
    if (!lstatSync(path).isDirectory()) throw new Error(`Not a regular build directory: ${path}`);
    return true;
  } catch (error) {
    if (error.code === 'ENOENT') return false;
    throw error;
  }
}

// Compare the entire tree, not timestamps, filenames alone, or a cache key.
// Symlinks and special files are unexpected generated output and fail closed.
export function frontendManifest(root) {
  if (!directoryExists(root)) throw new Error(`Missing build directory: ${root}`);
  const entries = [];
  function walk(dir) {
    for (const name of readdirSync(dir).sort()) {
      const path = join(dir, name);
      const stat = lstatSync(path);
      const key = relative(root, path);
      if (stat.isDirectory()) {
        entries.push([key, 'directory']);
        walk(path);
      } else if (stat.isFile()) {
        entries.push([key, 'file', createHash('sha256').update(readFileSync(path)).digest('hex')]);
      } else {
        throw new Error(`Unexpected build output: ${path}`);
      }
    }
  }
  walk(root);
  return JSON.stringify(entries);
}

export function publishFrontend({ dist, next, backup, rename = renameSync }) {
  const newManifest = frontendManifest(next);
  const hasOld = directoryExists(dist);
  if (hasOld && frontendManifest(dist) === newManifest) return false;
  if (existsSync(backup)) throw new Error(`Build backup already exists: ${backup}`);
  if (hasOld) rename(dist, backup);
  try {
    rename(next, dist);
  } catch (error) {
    if (hasOld) {
      try {
        rename(backup, dist);
      } catch (rollbackError) {
        const failure = new Error(`Frontend publication and rollback failed; original dist preserved at ${backup}`, { cause: rollbackError });
        failure.preserveStage = true;
        throw failure;
      }
    }
    throw error;
  }
  return true;
}

function run(args, cwd) {
  const result = spawnSync('pnpm', args, { cwd, stdio: 'inherit', shell: process.platform === 'win32' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`pnpm ${args.join(' ')} failed`);
}

export function buildFrontend(cwd = desktop) {
  const dist = resolve(cwd, 'dist');
  // Place staging on the same filesystem as dist so rename never exposes a
  // partially copied output. It is not referenced by the Tauri asset macro.
  const stage = mkdtempSync(join(cwd, '.dist-stage-'));
  const next = join(stage, 'next');
  const backup = join(stage, 'previous');
  let preserveStage = false;
  try {
    run(['exec', 'tsc', '--noEmit'], cwd);
    run(['exec', 'vite', 'build', '--outDir', next, '--emptyOutDir'], cwd);
    const changed = publishFrontend({ dist, next, backup });
    console.log(changed ? 'Frontend content changed; published complete dist.' : 'Frontend output unchanged; preserving existing dist and timestamps.');
  } catch (error) {
    preserveStage = error.preserveStage === true;
    throw error;
  } finally {
    if (!preserveStage) rmSync(stage, { recursive: true, force: true });
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { buildFrontend(); } catch (error) {
    console.error(`Frontend build failed: ${error.message}`);
    process.exitCode = 1;
  }
}
