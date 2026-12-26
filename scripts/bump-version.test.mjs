import { strict as assert } from 'node:assert';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { bumpVersionFiles, replaceJsonVersion, replaceTomlSectionVersion, resolveNextVersion } from './bump-version.mjs';
import { checkVersions } from './release-quality.mjs';

function makeFixtureRepo(version = '0.1.1') {
  const dir = mkdtempSync(join(tmpdir(), 'll-bump-fixture-'));
  mkdirSync(join(dir, 'apps/desktop/src-tauri'), { recursive: true });
  mkdirSync(join(dir, 'workers/signaling'), { recursive: true });
  writeFileSync(
    join(dir, 'Cargo.toml'),
    `[workspace]\nresolver = "2"\n\n[workspace.package]\nversion = "${version}" # keep comment\nedition = "2021"\n`,
  );
  writeFileSync(
    join(dir, 'apps/desktop/src-tauri/Cargo.toml'),
    `[workspace]\n\n[package]\nname = "lightlive-desktop"\nversion = "${version}"\nedition = "2021"\n\n[dependencies]\nserde = { version = "1.0" }\n`,
  );
  writeFileSync(
    join(dir, 'apps/desktop/src-tauri/tauri.conf.json'),
    `{\n  "productName": "LightLive",\n  "version": "${version}",\n  "nested": {\n    "version": "9.9.9"\n  }\n}\n`,
  );
  writeFileSync(
    join(dir, 'apps/desktop/package.json'),
    `{\n  "name": "desktop",\n  "version": "${version}",\n  "private": true\n}\n`,
  );
  writeFileSync(
    join(dir, 'workers/signaling/package.json'),
    `{\n  "name": "signaling",\n  "version": "${version}",\n  "private": true\n}\n`,
  );
  return dir;
}

test('resolveNextVersion handles patch, minor, major, explicit SemVer and rejects invalid or downgrades', () => {
  assert.equal(resolveNextVersion('0.1.1', 'patch'), '0.1.2');
  assert.equal(resolveNextVersion('0.1.1', 'minor'), '0.2.0');
  assert.equal(resolveNextVersion('0.1.1', 'major'), '1.0.0');
  assert.equal(resolveNextVersion('0.1.1', '0.2.0-beta.1'), '0.2.0-beta.1');
  assert.equal(resolveNextVersion('0.2.0-beta.1', '0.2.0-beta.2'), '0.2.0-beta.2');
  assert.equal(resolveNextVersion('0.2.0-beta.2', '0.2.0'), '0.2.0');
  assert.throws(() => resolveNextVersion('0.2.0-beta.1', 'patch'), /prerelease/);
  assert.throws(() => resolveNextVersion('0.1.1', '0.1.1'), /greater/);
  assert.throws(() => resolveNextVersion('0.1.1', '0.1.0'), /greater/);
  assert.throws(() => resolveNextVersion('0.1.1', '0.1.2+build'), /Invalid/);
});

test('TOML and JSON replacers only modify the targeted version field', () => {
  const toml = '[package]\nname = "a"\nversion = "0.1.1" # note\n[dependencies]\nversion = "9.9.9"\n';
  assert.equal(
    replaceTomlSectionVersion(toml, 'package', '0.1.2'),
    '[package]\nname = "a"\nversion = "0.1.2" # note\n[dependencies]\nversion = "9.9.9"\n',
  );
  const json = '{\n  "name": "app",\n  "version": "0.1.1",\n  "nested": {\n    "version": "9.9.9"\n  }\n}\n';
  assert.equal(
    replaceJsonVersion(json, '0.1.2'),
    '{\n  "name": "app",\n  "version": "0.1.2",\n  "nested": {\n    "version": "9.9.9"\n  }\n}\n',
  );
});

test('bumpVersionFiles updates all 5 manifests atomically and supports dry-run', () => {
  const dir = makeFixtureRepo('0.1.1');
  try {
    const preview = bumpVersionFiles(dir, 'patch', { dryRun: true });
    assert.equal(preview.from, '0.1.1');
    assert.equal(preview.to, '0.1.2');
    assert.equal(preview.files.length, 5);
    assert.equal(checkVersions(dir, '', '').version, '0.1.1');

    const applied = bumpVersionFiles(dir, 'minor');
    assert.equal(applied.to, '0.2.0');
    assert.deepEqual(checkVersions(dir, 'refs/tags/v0.2.0', 'stable'), { version: '0.2.0', channel: 'stable' });
    assert.equal(JSON.parse(readFileSync(join(dir, 'workers/signaling/package.json'), 'utf8')).version, '0.2.0');
    assert.equal(JSON.parse(readFileSync(join(dir, 'apps/desktop/src-tauri/tauri.conf.json'), 'utf8')).nested.version, '9.9.9');
    assert.match(readFileSync(join(dir, 'Cargo.toml'), 'utf8'), /version = "0\.2\.0" # keep comment/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
