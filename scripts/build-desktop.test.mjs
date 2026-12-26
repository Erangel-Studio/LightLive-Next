import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { cpSync, existsSync, mkdtempSync, mkdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import {
  isValidPrebuiltWebrtc,
  localBuildEnvironment,
  localDevelopmentIdentity,
  macBuildOptions,
  macSigningEnvironment,
  resolveWebrtcCacheSpec,
  seedPrebuiltWebrtcCache,
} from './build-desktop.mjs';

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
  assert.ok(env.CARGO_TARGET_DIR.endsWith(join('target', 'local-incremental')), env.CARGO_TARGET_DIR);
  assert.equal(env.CARGO_PROFILE_RELEASE_INCREMENTAL, 'true');
  assert.equal(env.CXX, '/opt/homebrew/bin/sccache /usr/bin/clang++');
  assert.equal(env.SCCACHE_BASEDIRS, env.CARGO_TARGET_DIR);
  assert.deepEqual(input, { PATH: '/bin' });
});

test('local fast honors explicit overrides and falls back without optional sccache', () => {
  const options = macBuildOptions(['--local-fast']);
  const explicitTarget = join(tmpdir(), 'explicit');
  const customBase = join(tmpdir(), 'custom-base');
  const customWebrtc = join(tmpdir(), 'custom-webrtc');
  const input = {
    CARGO_TARGET_DIR: explicitTarget,
    CARGO_PROFILE_RELEASE_INCREMENTAL: 'false',
    CXX: '/usr/bin/clang++',
    SCCACHE_BASEDIRS: customBase,
    LK_CUSTOM_WEBRTC: customWebrtc,
  };
  const local = localBuildEnvironment(input, options, '/opt/homebrew/bin/sccache');
  assert.deepEqual(local, { ...input, CARGO_TARGET_DIR: resolve(explicitTarget) });
  assert.equal(localBuildEnvironment({}, options).CXX, undefined);
  assert.equal(localBuildEnvironment({}, options).SCCACHE_BASEDIRS, undefined);
  assert.equal(localBuildEnvironment({}, options, '/path with space/sccache').CXX, undefined);
  assert.equal(localBuildEnvironment({}, macBuildOptions(['--local-fast', '--debug'])).CARGO_PROFILE_RELEASE_INCREMENTAL, undefined);
  assert.throws(() => localBuildEnvironment({ CI: 'true' }, options), /not intended for CI/);
  assert.deepEqual(localBuildEnvironment({ CI: 'true' }, macBuildOptions([]), '/opt/homebrew/bin/sccache'), { CI: 'true' });
});

function createWebrtcFixture(dir, { targetOs = 'mac', targetCpu = 'arm64', isDebug = false, bytes = 'webrtc-bytes' } = {}) {
  mkdirSync(join(dir, 'lib'), { recursive: true });
  mkdirSync(join(dir, 'include', 'api'), { recursive: true });
  writeFileSync(join(dir, 'lib', 'libwebrtc.a'), bytes);
  writeFileSync(join(dir, 'webrtc.ninja'), 'defines = -DNDEBUG\n');
  writeFileSync(join(dir, 'desktop_capture.ninja'), 'defines = -DNDEBUG\n');
  writeFileSync(join(dir, 'include', 'api', 'peer_connection_interface.h'), '// header\n');
  writeFileSync(join(dir, 'args.gn'), `target_os = "${targetOs}"\ntarget_cpu = "${targetCpu}"\nis_debug = ${isDebug}\n`);
}

test('resolveWebrtcCacheSpec derives exact triple and tag from Cargo.lock and registry and fails closed', t => {
  const root = mkdtempSync(join(tmpdir(), 'lightlive-wrtc-spec-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const cargoLockPath = join(root, 'Cargo.lock');
  const cargoHome = join(root, 'cargo');
  const crateSrc = join(cargoHome, 'registry', 'src', 'index-a', 'webrtc-sys-build-0.3.22', 'src');
  mkdirSync(crateSrc, { recursive: true });
  writeFileSync(cargoLockPath, '[[package]]\nname = "webrtc-sys-build"\nversion = "0.3.22"\n');
  writeFileSync(join(crateSrc, 'lib.rs'), 'pub const WEBRTC_TAG: &str = "webrtc-a6e4448";\n');

  const spec = resolveWebrtcCacheSpec({
    target: 'aarch64-apple-darwin',
    cargoLockPath,
    cargoHome,
    platform: 'darwin',
    cacheRoot: join(root, 'cache'),
  });
  assert.equal(spec.triple, 'mac-arm64-release');
  assert.equal(spec.tag, 'webrtc-a6e4448');
  assert.equal(spec.dir, join(root, 'cache', 'mac-arm64-release-webrtc-a6e4448', 'mac-arm64-release'));
  assert.equal(resolveWebrtcCacheSpec({ target: 'universal-apple-darwin', cargoLockPath, cargoHome, platform: 'darwin' }), undefined);
  assert.equal(resolveWebrtcCacheSpec({ target: 'aarch64-apple-darwin', cargoLockPath, cargoHome, platform: 'win32' }), undefined);

  const debugSpec = resolveWebrtcCacheSpec({
    target: 'x86_64-apple-darwin',
    env: { LK_DEBUG_WEBRTC: 'true' },
    cargoLockPath,
    cargoHome,
    platform: 'darwin',
    cacheRoot: join(root, 'cache'),
  });
  assert.equal(debugSpec.triple, 'mac-x64-debug');
  assert.equal(debugSpec.isDebug, true);

  // Ambiguous WEBRTC_TAG across registry indices fails closed.
  const otherSrc = join(cargoHome, 'registry', 'src', 'index-b', 'webrtc-sys-build-0.3.22', 'src');
  mkdirSync(otherSrc, { recursive: true });
  writeFileSync(join(otherSrc, 'lib.rs'), 'pub const WEBRTC_TAG: &str = "webrtc-different";\n');
  assert.equal(resolveWebrtcCacheSpec({ target: 'aarch64-apple-darwin', cargoLockPath, cargoHome, platform: 'darwin' }), undefined);
});

test('isValidPrebuiltWebrtc and seedPrebuiltWebrtcCache reject mismatched, corrupt or symlinked caches', t => {
  const root = mkdtempSync(join(tmpdir(), 'lightlive-wrtc-cache-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const spec = {
    triple: 'mac-arm64-release',
    tag: 'webrtc-a6e4448',
    webrtcSysBuildVersion: '0.3.22',
    targetOs: 'mac',
    targetCpu: 'arm64',
    isDebug: false,
    dir: join(root, 'cache', 'mac-arm64-release-webrtc-a6e4448', 'mac-arm64-release'),
  };
  const targetDir = join(root, 'target');
  const scratchDir = join(targetDir, 'release', 'build', 'scratch', 'abc123', 'out', 'livekit_webrtc', 'livekit', `${spec.triple}-${spec.tag}`, spec.triple);
  createWebrtcFixture(scratchDir);

  const options = macBuildOptions(['--local-fast']);
  const beforeEnv = localBuildEnvironment({}, options, undefined, spec);
  assert.equal(beforeEnv.LK_CUSTOM_WEBRTC, undefined);

  const seeded = seedPrebuiltWebrtcCache(targetDir, options, spec, {
    clone: (src, dst) => { cpSync(src, dst, { recursive: true }); return { status: 0 }; },
  });
  assert.equal(seeded, true);
  assert.equal(isValidPrebuiltWebrtc(spec.dir, spec), true);
  assert.equal(existsSync(scratchDir), true);

  const afterEnv = localBuildEnvironment({}, options, '/opt/homebrew/bin/sccache', spec);
  assert.equal(afterEnv.LK_CUSTOM_WEBRTC, spec.dir);
  const explicitEnv = localBuildEnvironment({ LK_CUSTOM_WEBRTC: '/explicit' }, options, '/opt/homebrew/bin/sccache', spec);
  assert.equal(explicitEnv.LK_CUSTOM_WEBRTC, '/explicit');

  assert.equal(isValidPrebuiltWebrtc(spec.dir, { ...spec, targetCpu: 'x64' }), false);
  assert.equal(isValidPrebuiltWebrtc(spec.dir, { ...spec, isDebug: true }), false);
  assert.equal(isValidPrebuiltWebrtc(spec.dir, { ...spec, tag: 'webrtc-other' }), false);

  // Tampering libwebrtc.a size breaks the manifest check.
  writeFileSync(join(spec.dir, 'lib', 'libwebrtc.a'), 'changed-size-bytes!');
  assert.equal(isValidPrebuiltWebrtc(spec.dir, spec), false);

  // Replacing libwebrtc.a with a symlink fails closed.
  rmSync(join(spec.dir, 'lib', 'libwebrtc.a'));
  symlinkSync(join(scratchDir, 'lib', 'libwebrtc.a'), join(spec.dir, 'lib', 'libwebrtc.a'));
  assert.equal(isValidPrebuiltWebrtc(spec.dir, spec), false);
});
