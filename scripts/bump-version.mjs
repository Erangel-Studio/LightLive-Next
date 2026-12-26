import { readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { checkVersions, compareVersions, parseVersion } from './release-quality.mjs';

const VERSION_TARGETS = [
  { path: 'Cargo.toml', kind: 'toml', section: 'workspace.package' },
  { path: 'apps/desktop/src-tauri/Cargo.toml', kind: 'toml', section: 'package' },
  { path: 'apps/desktop/src-tauri/tauri.conf.json', kind: 'json' },
  { path: 'apps/desktop/package.json', kind: 'json' },
  { path: 'workers/signaling/package.json', kind: 'json' },
];

export function resolveNextVersion(current, spec) {
  const parsedCurrent = parseVersion(current);
  if (spec === 'patch' || spec === 'minor' || spec === 'major') {
    if (parsedCurrent.pre.length) {
      throw new Error(`Cannot compute "${spec}" bump from prerelease version ${current}; pass an explicit SemVer`);
    }
    const [major, minor, patch] = parsedCurrent.core;
    if (spec === 'major') return `${major + 1n}.0.0`;
    if (spec === 'minor') return `${major}.${minor + 1n}.0`;
    return `${major}.${minor}.${patch + 1n}`;
  }
  parseVersion(spec);
  if (compareVersions(spec, current) <= 0) {
    throw new Error(`Target version ${spec} must be greater than current version ${current}`);
  }
  return spec;
}

export function replaceTomlSectionVersion(text, section, nextVersion) {
  const eol = text.includes('\r\n') ? '\r\n' : '\n';
  const lines = text.split(/\r?\n/);
  let inSection = false;
  let replaced = false;
  const updated = lines.map(line => {
    if (/^\s*\[/.test(line)) {
      inSection = line.trim() === `[${section}]`;
      return line;
    }
    if (inSection && !replaced) {
      const match = /^(\s*version\s*=\s*)"([^"]+)"(\s*(?:#.*)?)$/.exec(line);
      if (match) {
        replaced = true;
        return `${match[1]}"${nextVersion}"${match[3]}`;
      }
    }
    return line;
  });
  if (!replaced) {
    throw new Error(`Missing version field in [${section}]`);
  }
  return updated.join(eol);
}

export function replaceJsonVersion(text, nextVersion) {
  const parsed = JSON.parse(text);
  if (typeof parsed.version !== 'string') {
    throw new Error('Missing top-level string "version" field');
  }
  const match = /^(\s{2}"version"\s*:\s*)"[^"]*"/m.exec(text);
  if (!match) {
    throw new Error('Cannot locate formatted top-level "version" field');
  }
  const updated = text.replace(match[0], `${match[1]}"${nextVersion}"`);
  const reparsed = JSON.parse(updated);
  if (reparsed.version !== nextVersion) {
    throw new Error('Updated JSON version verification failed');
  }
  const expected = { ...parsed, version: nextVersion };
  if (JSON.stringify(reparsed) !== JSON.stringify(expected)) {
    throw new Error('Unexpected JSON mutation while updating version');
  }
  return updated;
}

export function bumpVersionFiles(root, spec, { dryRun = false } = {}) {
  const { version: current } = checkVersions(root, '', '');
  const next = resolveNextVersion(current, spec);
  const changes = [];
  for (const target of VERSION_TARGETS) {
    const absPath = join(root, target.path);
    const original = readFileSync(absPath, 'utf8');
    const updated =
      target.kind === 'toml'
        ? replaceTomlSectionVersion(original, target.section, next)
        : replaceJsonVersion(original, next);
    changes.push({ path: target.path, absPath, updated });
  }
  if (!dryRun) {
    for (const change of changes) {
      writeFileSync(change.absPath, change.updated, 'utf8');
    }
    checkVersions(root, '', '');
  }
  return { from: current, to: next, files: changes.map(c => c.path) };
}

function syncCargoLocks(root) {
  const commands = [
    ['update', '--workspace', '--offline'],
    ['update', '--manifest-path', 'apps/desktop/src-tauri/Cargo.toml', '--workspace', '--offline'],
  ];
  for (const args of commands) {
    const result = spawnSync('cargo', args, { cwd: root, stdio: 'inherit' });
    if (result.error) throw new Error(`Failed to run cargo: ${result.error.message}`);
    if (result.status !== 0) throw new Error(`cargo ${args.join(' ')} exited with status ${result.status}`);
  }
}

function parseArgs(argv) {
  let dryRun = false;
  let noLock = false;
  const positional = [];
  for (const arg of argv) {
    if (arg === '--dry-run') dryRun = true;
    else if (arg === '--no-lock') noLock = true;
    else if (arg.startsWith('-')) throw new Error(`Unknown option: ${arg}`);
    else positional.push(arg);
  }
  if (positional.length !== 1) {
    throw new Error('Usage: node scripts/bump-version.mjs <patch|minor|major|x.y.z[-prerelease]> [--dry-run] [--no-lock]');
  }
  return { spec: positional[0], dryRun, noLock };
}

function main() {
  const { spec, dryRun, noLock } = parseArgs(process.argv.slice(2));
  const root = process.cwd();
  const result = bumpVersionFiles(root, spec, { dryRun });
  if (dryRun) {
    console.log(`[dry-run] ${result.from} -> ${result.to}`);
    for (const file of result.files) console.log(`  would update ${file}`);
    if (!noLock) console.log('  would sync Cargo.lock and apps/desktop/src-tauri/Cargo.lock');
    return;
  }
  if (!noLock) syncCargoLocks(root);
  console.log(`Bumped version: ${result.from} -> ${result.to}`);
  for (const file of result.files) console.log(`  updated ${file}`);
  console.log(`Next step (when ready): git tag -a v${result.to} -m "LightLive v${result.to}"`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) {
  try {
    main();
  } catch (error) {
    console.error(`Version bump failed: ${error.message}`);
    process.exitCode = 1;
  }
}
