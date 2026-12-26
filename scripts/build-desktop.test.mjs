import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { macSigningEnvironment, macBuildOptions, localDevelopmentIdentity } from './build-desktop.mjs';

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
