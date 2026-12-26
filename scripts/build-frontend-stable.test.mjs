import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, statSync, existsSync, renameSync, rmSync, symlinkSync, utimesSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { buildFrontend, canSkipFrontendBuild, frontendInputDigest, frontendManifest, publishFrontend } from './build-frontend-stable.mjs';

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'lightlive-front-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const dist = join(root, 'dist'), next = join(root, 'next'), backup = join(root, 'previous');
  for (const dir of [dist, next]) {
    mkdirSync(join(dir, 'assets'), { recursive: true });
    writeFileSync(join(dir, 'assets', 'main.css'), 'body{color:red}');
    writeFileSync(join(dir, 'index.html'), '<html>test</html>');
  }
  return { dist, next, backup };
}

test('bytes-equal output preserves old files and timestamps', t => {
  const f = fixture(t), file = join(f.dist, 'assets', 'main.css');
  utimesSync(file, 1000, 1000);
  const before = statSync(file);
  assert.equal(publishFrontend(f), false);
  assert.equal(statSync(file).mtimeMs, before.mtimeMs);
  assert.equal(statSync(file).ino, before.ino);
  assert.equal(frontendManifest(f.dist), frontendManifest(f.next));
  assert.equal(existsSync(f.backup), false);
});

test('changed output replaces the entire tree, including removal of stale assets', t => {
  const f = fixture(t);
  writeFileSync(join(f.dist, 'assets', 'stale.js'), 'old');
  writeFileSync(join(f.next, 'assets', 'main.css'), 'body{color:blue}');
  const wanted = frontendManifest(f.next);
  assert.equal(publishFrontend(f), true);
  assert.equal(frontendManifest(f.dist), wanted);
  assert.equal(existsSync(join(f.dist, 'assets', 'stale.js')), false);
  assert.equal(readFileSync(join(f.backup, 'assets', 'stale.js'), 'utf8'), 'old');
});

test('initial build publishes when dist is absent', t => {
  const f = fixture(t); rmSync(f.dist, { recursive: true });
  assert.equal(publishFrontend(f), true);
  assert.equal(existsSync(join(f.dist, 'index.html')), true);
  assert.equal(existsSync(f.backup), false);
});

test('a failed replacement restores old output', t => {
  const f = fixture(t); writeFileSync(join(f.next, 'index.html'), 'changed');
  const before = frontendManifest(f.dist);
  const rename = (from, to) => { if (from === f.next) throw new Error('injected publish failure'); renameSync(from, to); };
  assert.throws(() => publishFrontend({ ...f, rename }), /injected publish failure/);
  assert.equal(frontendManifest(f.dist), before);
  assert.equal(existsSync(f.backup), false);
});

test('a failed rollback retains backup with explicit recovery path', t => {
  const f = fixture(t); writeFileSync(join(f.next, 'index.html'), 'changed');
  const before = frontendManifest(f.dist);
  const rename = (from, to) => { if (to === f.dist) throw new Error('injected failure'); renameSync(from, to); };
  assert.throws(() => publishFrontend({ ...f, rename }), error => error.preserveStage === true && error.message.includes(f.backup));
  assert.equal(frontendManifest(f.backup), before);
});

test('unexpected symlinks are rejected without replacing the old tree', { skip: process.platform === 'win32' }, t => {
  const f = fixture(t), before = frontendManifest(f.dist);
  symlinkSync(join(f.next, 'index.html'), join(f.next, 'alias.html'));
  assert.throws(() => publishFrontend(f), /Unexpected build output/);
  assert.equal(frontendManifest(f.dist), before);
});

function appFixture(t) {
  const workspace = mkdtempSync(join(tmpdir(), 'lightlive-front-app-'));
  t.after(() => rmSync(workspace, { recursive: true, force: true }));
  const app = join(workspace, 'apps', 'desktop');
  mkdirSync(join(app, 'src'), { recursive: true });
  writeFileSync(join(workspace, 'package.json'), '{"name":"ws"}\n');
  writeFileSync(join(workspace, 'pnpm-lock.yaml'), 'lockfileVersion: 9.0\n');
  writeFileSync(join(app, 'package.json'), '{"name":"desktop"}\n');
  writeFileSync(join(app, 'index.html'), '<html></html>\n');
  writeFileSync(join(app, 'vite.config.ts'), 'export default {}\n');
  writeFileSync(join(app, 'tsconfig.json'), '{}\n');
  writeFileSync(join(app, 'src', 'main.tsx'), 'console.log(1)\n');
  const scriptPath = join(workspace, 'build-frontend-stable.mjs');
  writeFileSync(scriptPath, '// script v1\n');
  const runFake = (outContent = 'bundle-v1') => {
    const calls = [];
    const runCommand = (args) => {
      calls.push(args);
      if (args[1] === 'vite') {
        const outDir = args[args.indexOf('--outDir') + 1];
        mkdirSync(outDir, { recursive: true });
        writeFileSync(join(outDir, 'index.html'), outContent);
      }
    };
    return { calls, runCommand };
  };
  return { workspace, app, scriptPath, runFake };
}

test('buildFrontend skips tsc and vite when inputs and dist are unchanged', t => {
  const f = appFixture(t);
  const first = f.runFake('v1');
  assert.equal(buildFrontend(f.app, { env: {}, workspaceRoot: f.workspace, scriptPath: f.scriptPath, runCommand: first.runCommand }), true);
  assert.equal(first.calls.length, 2);

  const second = f.runFake('v1');
  assert.equal(buildFrontend(f.app, { env: {}, workspaceRoot: f.workspace, scriptPath: f.scriptPath, runCommand: second.runCommand }), false);
  assert.equal(second.calls.length, 0);
});

test('buildFrontend rebuilds on source, lockfile, env, .env, script, or dist tampering', t => {
  const f = appFixture(t);
  const stampPath = join(f.app, '.vite', 'build-stable-stamp.json');
  const opts = (env = {}, runCommand = f.runFake('v1').runCommand) => ({
    env,
    workspaceRoot: f.workspace,
    scriptPath: f.scriptPath,
    stampPath,
    runCommand,
  });

  // Initial build
  assert.equal(buildFrontend(f.app, opts()), true);

  // Source change
  writeFileSync(join(f.app, 'src', 'main.tsx'), 'console.log(2)\n');
  assert.equal(buildFrontend(f.app, opts()), true);
  assert.equal(buildFrontend(f.app, opts()), false);

  // Lockfile change
  writeFileSync(join(f.workspace, 'pnpm-lock.yaml'), 'lockfileVersion: 9.1\n');
  assert.equal(buildFrontend(f.app, opts()), true);

  // VITE_* env change
  assert.equal(buildFrontend(f.app, opts({ VITE_API_URL: 'https://example.test' })), true);
  assert.equal(buildFrontend(f.app, opts({ VITE_API_URL: 'https://example.test' })), false);

  // Added .env.production file
  writeFileSync(join(f.app, '.env.production'), 'VITE_FLAG=1\n');
  assert.equal(buildFrontend(f.app, opts({ VITE_API_URL: 'https://example.test' })), true);

  // Script change
  writeFileSync(f.scriptPath, '// script v2\n');
  assert.equal(buildFrontend(f.app, opts({ VITE_API_URL: 'https://example.test' })), true);

  // Tampered dist
  writeFileSync(join(f.app, 'dist', 'index.html'), 'tampered');
  assert.equal(buildFrontend(f.app, opts({ VITE_API_URL: 'https://example.test' })), true);
  assert.equal(readFileSync(join(f.app, 'dist', 'index.html'), 'utf8'), 'v1');
});

test('buildFrontend fails closed when inputs contain symlinks or stamp is invalid', { skip: process.platform === 'win32' }, t => {
  const f = appFixture(t);
  const stampPath = join(f.app, '.vite', 'build-stable-stamp.json');
  const dist = join(f.app, 'dist');
  const opts = { env: {}, workspaceRoot: f.workspace, scriptPath: f.scriptPath, stampPath, runCommand: f.runFake('v1').runCommand };

  assert.equal(buildFrontend(f.app, opts), true);

  writeFileSync(stampPath, '{corrupt');
  assert.equal(canSkipFrontendBuild({ dist, stampPath, inputDigest: frontendInputDigest(f.app, opts) }), false);
  assert.equal(buildFrontend(f.app, opts), true);

  symlinkSync(join(f.app, 'src', 'main.tsx'), join(f.app, 'src', 'link.tsx'));
  assert.equal(frontendInputDigest(f.app, opts), undefined);
  assert.equal(buildFrontend(f.app, opts), true);
});
