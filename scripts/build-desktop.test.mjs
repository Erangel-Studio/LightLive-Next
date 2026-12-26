import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { macSigningEnvironment, macBuildOptions, localDevelopmentIdentity, localBuildEnvironment } from './build-desktop.mjs';

test('local macOS build defaults to explicit ad-hoc signing', () => {
  const input = { PATH: '/bin', APPLE_SIGNING_IDENTITY: '', APPLE_CERTIFICATE: '', APPLE_CERTIFICATE_PASSWORD: '' };
  const { env, signatureKind } = macSigningEnvironment(input);
  assert.equal(signatureKind, 'adhoc');
  assert.equal(env.APPLE_SIGNING_IDENTITY, '-');
  assert.ok(!('APPLE_CERTIFICATE' in env));
  assert.ok(!('APPLE_CERTIFICATE_PASSWORD' in env));
  assert.equal(input.APPLE_SIGNING_IDENTITY, '');
});

test('configured certificate or identity is never replaced by ad-hoc', () => {
  const certificate = macSigningEnvironment({ APPLE_CERTIFICATE: 'fixture', APPLE_CERTIFICATE_PASSWORD: 'fixture-pass' });
  assert.equal(certificate.signatureKind, 'certificate');
  assert.equal(certificate.env.APPLE_CERTIFICATE, 'fixture');
  assert.equal(certificate.env.APPLE_SIGNING_IDENTITY, undefined);
  const configured = macSigningEnvironment({ APPLE_SIGNING_IDENTITY: 'Developer ID Application: Fixture' });
  assert.equal(configured.signatureKind, 'certificate');
  assert.equal(configured.env.APPLE_SIGNING_IDENTITY, 'Developer ID Application: Fixture');
});

test('dedicated local identity is discovered exactly and does not override CI or explicit signing', () => {
  const id = 'A'.repeat(40);
  const unrelated = 'B'.repeat(40);
  assert.equal(localDevelopmentIdentity(`  1) ${unrelated} "Other Identity"\n  2) ${id} "LightLive Local Development Signing"\n  2 valid identities found`), id);
  assert.equal(localDevelopmentIdentity(`  1) ${unrelated} "Other Identity"`), undefined);
  assert.throws(() => localDevelopmentIdentity(`  1) ${id} "LightLive Local Development Signing"\n  2) ${unrelated} "LightLive Local Development Signing"`), /Multiple/);
  const local = macSigningEnvironment({}, id);
  assert.equal(local.localIdentity, id);
  assert.equal(local.signatureKind, 'certificate');
  assert.equal(macSigningEnvironment({ CI: 'true' }, id).localIdentity, undefined);
  assert.equal(macSigningEnvironment({ APPLE_SIGNING_IDENTITY: 'Developer ID' }, id).localIdentity, undefined);
  assert.equal(macSigningEnvironment({ APPLE_CERTIFICATE: 'fixture' }, id).localIdentity, undefined);
});

test('verified build selects a complete app and resolves explicit target and profile', () => {
  assert.deepEqual(macBuildOptions([]).args, ['--bundles', 'app']);
  const targeted = macBuildOptions(['--target', 'aarch64-apple-darwin', '--debug']);
  assert.equal(targeted.target, 'aarch64-apple-darwin');
  assert.equal(targeted.profile, 'debug');
  assert.deepEqual(targeted.args, ['--bundles', 'app', '--target', 'aarch64-apple-darwin', '--debug']);
  assert.throws(() => macBuildOptions(['--no-bundle']), /Unsupported/);
  assert.throws(() => macBuildOptions(['--bundles', 'dmg']), /complete app/);
  assert.throws(() => macBuildOptions(['--target', '../bad']), /Invalid/);
});


test('local fast macOS build keeps complete bundle and only overrides frontend publication', () => {
  const local = macBuildOptions(['--local-fast']);
  assert.equal(local.localFast, true);
  assert.equal(local.profile, 'release');
  assert.deepEqual(local.args.slice(0, 3), ['--bundles', 'app', '--config']);
  assert.deepEqual(JSON.parse(local.args[3]), { build: { beforeBuildCommand: 'pnpm build:stable' } });
  assert.deepEqual(macBuildOptions([]).args, ['--bundles', 'app']);
});

test('local fast configuration isolates Cargo artifacts, enables release incremental and caches C++', () => {
  const input = { PATH: '/bin' };
  const env = localBuildEnvironment(input, macBuildOptions(['--local-fast']), '/opt/homebrew/bin/sccache');
  assert.match(env.CARGO_TARGET_DIR, /target[\/]local-incremental$/);
  assert.equal(env.CARGO_PROFILE_RELEASE_INCREMENTAL, 'true');
  assert.equal(env.CXX, '/opt/homebrew/bin/sccache /usr/bin/clang++');
  assert.deepEqual(input, { PATH: '/bin' });
});

test('local fast honors explicit overrides and falls back without optional sccache', () => {
  const options = macBuildOptions(['--local-fast']);
  const input = { CARGO_TARGET_DIR: '/tmp/explicit', CARGO_PROFILE_RELEASE_INCREMENTAL: 'false', CXX: '/usr/bin/clang++' };
  assert.deepEqual(localBuildEnvironment(input, options, '/opt/homebrew/bin/sccache'), input);
  assert.equal(localBuildEnvironment({}, options).CXX, undefined);
  assert.equal(localBuildEnvironment({}, options, '/path with space/sccache').CXX, undefined);
  assert.equal(localBuildEnvironment({}, macBuildOptions(['--local-fast', '--debug'])).CARGO_PROFILE_RELEASE_INCREMENTAL, undefined);
  assert.throws(() => localBuildEnvironment({ CI: 'true' }, options), /not intended for CI/);
  assert.deepEqual(localBuildEnvironment({ CI: 'true' }, macBuildOptions([]), '/opt/homebrew/bin/sccache'), { CI: 'true' });
});
