import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { macSigningEnvironment } from './build-desktop.mjs';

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
