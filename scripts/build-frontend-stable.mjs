import { createHash } from 'node:crypto';
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const desktop = resolve(dirname(fileURLToPath(import.meta.url)), '../apps/desktop');
const selfPath = fileURLToPath(import.meta.url);
const stampVersion = 1;
const rootInputFiles = ['index.html', 'vite.config.ts', 'tsconfig.json', 'package.json'];
const extraConfigPattern = /^(?:\.env(?:\..+)?|tsconfig\..+\.json|(?:postcss|tailwind)\.config\..+)$/;

function sha256(data) {
  return createHash('sha256').update(data).digest('hex');
}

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

function hashFileEntry(entries, key, path) {
  let stat;
  try {
    stat = lstatSync(path);
  } catch (error) {
    if (error.code === 'ENOENT') {
      entries.push([key, 'missing']);
      return;
    }
    throw error;
  }
  if (!stat.isFile()) throw new Error(`Unexpected build input: ${path}`);
  entries.push([key, 'file', sha256(readFileSync(path))]);
}

function hashDirectoryEntries(entries, keyPrefix, root) {
  if (!directoryExists(root)) {
    entries.push([keyPrefix, 'missing']);
    return;
  }
  function walk(dir) {
    for (const name of readdirSync(dir).sort()) {
      const path = join(dir, name);
      const stat = lstatSync(path);
      const key = `${keyPrefix}/${relative(root, path)}`;
      if (stat.isDirectory()) {
        entries.push([key, 'directory']);
        walk(path);
      } else if (stat.isFile()) {
        entries.push([key, 'file', sha256(readFileSync(path))]);
      } else {
        throw new Error(`Unexpected build input: ${path}`);
      }
    }
  }
  entries.push([keyPrefix, 'directory']);
  walk(root);
}

// Hash every input that can affect `tsc --noEmit` or `vite build`.
// Returns undefined on unexpected entries (e.g. symlinks) so callers fail closed and rebuild.
export function frontendInputDigest(
  cwd = desktop,
  { env = process.env, workspaceRoot = resolve(cwd, '..', '..'), scriptPath = selfPath } = {},
) {
  try {
    const entries = [];
    const rootNames = new Set(rootInputFiles);
    if (directoryExists(cwd)) {
      for (const name of readdirSync(cwd)) {
        if (extraConfigPattern.test(name)) rootNames.add(name);
      }
    }
    for (const name of [...rootNames].sort()) {
      hashFileEntry(entries, `app:${name}`, join(cwd, name));
    }
    hashDirectoryEntries(entries, 'app:src', join(cwd, 'src'));
    hashDirectoryEntries(entries, 'app:public', join(cwd, 'public'));
    hashFileEntry(entries, 'workspace:package.json', join(workspaceRoot, 'package.json'));
    hashFileEntry(entries, 'workspace:pnpm-lock.yaml', join(workspaceRoot, 'pnpm-lock.yaml'));
    hashFileEntry(entries, 'script:build-frontend-stable.mjs', scriptPath);

    const relevantEnv = [];
    for (const key of ['NODE_ENV', 'MODE', 'TAURI_ENV_PLATFORM', 'TAURI_ENV_DEBUG']) {
      if (env[key] !== undefined) relevantEnv.push([key, env[key]]);
    }
    for (const key of Object.keys(env).sort()) {
      if (key.startsWith('VITE_') && env[key] !== undefined) relevantEnv.push([key, env[key]]);
    }
    entries.push(['runtime', { node: process.version, platform: process.platform, arch: process.arch, env: relevantEnv }]);
    return sha256(JSON.stringify(entries));
  } catch {
    return undefined;
  }
}

export function canSkipFrontendBuild({ dist, stampPath, inputDigest }) {
  if (!inputDigest) return false;
  try {
    if (!directoryExists(dist)) return false;
    const stampStat = lstatSync(stampPath);
    if (!stampStat.isFile()) return false;
    const stamp = JSON.parse(readFileSync(stampPath, 'utf8'));
    if (stamp?.version !== stampVersion) return false;
    if (stamp.inputDigest !== inputDigest) return false;
    if (typeof stamp.distManifestHash !== 'string' || !stamp.distManifestHash) return false;
    return stamp.distManifestHash === sha256(frontendManifest(dist));
  } catch {
    return false;
  }
}

function writeBuildStamp(stampPath, { inputDigest, distManifestHash }) {
  const parent = dirname(stampPath);
  const tmp = join(parent, `.build-stable-stamp.tmp-${process.pid}-${Date.now()}`);
  try {
    mkdirSync(parent, { recursive: true });
    writeFileSync(tmp, `${JSON.stringify({ version: stampVersion, inputDigest, distManifestHash })}\n`);
    renameSync(tmp, stampPath);
  } catch (error) {
    rmSync(tmp, { recursive: true, force: true });
    console.warn(`Warning: failed to write frontend build stamp (${stampPath}): ${error.message}`);
  }
}

function run(args, cwd, env = process.env) {
  const result = spawnSync('pnpm', args, { cwd, env, stdio: 'inherit', shell: process.platform === 'win32' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`pnpm ${args.join(' ')} failed`);
}

export function buildFrontend(
  cwd = desktop,
  {
    env = process.env,
    workspaceRoot = resolve(cwd, '..', '..'),
    scriptPath = selfPath,
    stampPath = join(cwd, '.vite', 'build-stable-stamp.json'),
    runCommand = run,
  } = {},
) {
  const dist = resolve(cwd, 'dist');
  const inputDigest = frontendInputDigest(cwd, { env, workspaceRoot, scriptPath });
  if (canSkipFrontendBuild({ dist, stampPath, inputDigest })) {
    console.log('Frontend inputs and dist unchanged; skipping tsc and vite build.');
    return false;
  }
  // Place staging on the same filesystem as dist so rename never exposes a
  // partially copied output. It is not referenced by the Tauri asset macro.
  const stage = mkdtempSync(join(cwd, '.dist-stage-'));
  const next = join(stage, 'next');
  const backup = join(stage, 'previous');
  let preserveStage = false;
  try {
    runCommand(['exec', 'tsc', '--noEmit'], cwd, env);
    runCommand(['exec', 'vite', 'build', '--outDir', next, '--emptyOutDir'], cwd, env);
    const changed = publishFrontend({ dist, next, backup });
    if (inputDigest) {
      writeBuildStamp(stampPath, { inputDigest, distManifestHash: sha256(frontendManifest(dist)) });
    }
    console.log(changed ? 'Frontend content changed; published complete dist.' : 'Frontend output unchanged; preserving existing dist and timestamps.');
    return true;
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
