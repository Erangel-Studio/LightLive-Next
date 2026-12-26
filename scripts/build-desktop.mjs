import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const tauriDir = join(root, 'apps', 'desktop', 'src-tauri');

const localDevelopmentName = 'LightLive Local Development Signing';

// Only discover the specifically approved local identity. Never choose an
// unrelated signing key from the user's keychain or change CI signing.
export function localDevelopmentIdentity(identityList) {
  const identities = [...identityList.matchAll(/^\s*\d+\) ([0-9A-Fa-f]{40}) "LightLive Local Development Signing"\s*$/gm)];
  if (identities.length > 1) throw new Error('Multiple LightLive local signing identities; specify APPLE_SIGNING_IDENTITY explicitly.');
  return identities[0]?.[1];
}

export function macSigningEnvironment(input, discoveredIdentity) {
  const env = { ...input };
  if (!env.APPLE_CERTIFICATE?.trim()) {
    delete env.APPLE_CERTIFICATE;
    delete env.APPLE_CERTIFICATE_PASSWORD;
  }
  if (!env.APPLE_SIGNING_IDENTITY?.trim()) delete env.APPLE_SIGNING_IDENTITY;
  const localIdentity = !env.CI && !env.APPLE_CERTIFICATE && !env.APPLE_SIGNING_IDENTITY
    ? discoveredIdentity : undefined;
  if (!env.APPLE_CERTIFICATE && !env.APPLE_SIGNING_IDENTITY) env.APPLE_SIGNING_IDENTITY = '-';
  const signatureKind = env.APPLE_SIGNING_IDENTITY === '-' && !env.APPLE_CERTIFICATE && !localIdentity
    ? 'adhoc' : 'certificate';
  return { env, signatureKind, localIdentity };
}

export function macBuildOptions(args) {
  let target;
  let profile = 'release';
  let localFast = false;
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === '--') continue;
    if (arg === '--local-fast') {
      localFast = true;
    } else if (arg === '--debug') {
      profile = 'debug';
    } else if (arg === '--target' || arg === '-t' || arg.startsWith('--target=')) {
      if (target) throw new Error('Specify at most one macOS target');
      target = arg.startsWith('--target=') ? arg.slice('--target='.length) : args[++i];
      if (!['aarch64-apple-darwin', 'x86_64-apple-darwin', 'universal-apple-darwin'].includes(target)) {
        throw new Error('Invalid macOS target');
      }
    } else if (arg === '--bundles' || arg === '-b' || arg.startsWith('--bundles=')) {
      const bundles = arg.startsWith('--bundles=') ? arg.slice('--bundles='.length) : args[++i];
      if (bundles !== 'app') throw new Error('Verified macOS build requires the complete app bundle');
    } else {
      throw new Error('Unsupported option for verified macOS build: ' + arg);
    }
  }
  const config = localFast ? ['--config', JSON.stringify({ build: { beforeBuildCommand: 'pnpm build:stable' } })] : [];
  return { target, profile, localFast, args: ['--bundles', 'app', ...(target ? ['--target', target] : []), ...(profile === 'debug' ? ['--debug'] : []), ...config] };
}

// Keep the fast local artifacts separate from formal release builds. Explicit
// settings still take precedence, and a missing optional cache is harmless.
export function localBuildEnvironment(input, options, sccachePath) {
  const env = { ...input };
  if (!options.localFast) return env;
  if (env.CI) throw new Error('Local fast build is not intended for CI or distribution');
  env.CARGO_TARGET_DIR ||= join(tauriDir, 'target', 'local-incremental');
  if (options.profile === 'release') env.CARGO_PROFILE_RELEASE_INCREMENTAL ??= 'true';
  if (!env.CXX && sccachePath && !/\s/.test(sccachePath)) {
    env.CXX = `${sccachePath} /usr/bin/clang++`;
  }
  return env;
}

function run(cmd, args, env = process.env) {
  const result = spawnSync(cmd, args, { cwd: root, env, stdio: 'inherit', shell: process.platform === 'win32' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${cmd} exited with status ${result.status}`);
}

export function main(args = process.argv.slice(2)) {
  if (process.platform !== 'darwin') {
    if (args.includes('--local-fast')) throw new Error('Local fast signed build is currently verified only on macOS');
    run('pnpm', ['--filter', 'desktop', 'tauri', 'build', ...args]);
    return;
  }
  // Do not accept options that bypass or change the verified bundle output.
  const options = macBuildOptions(args);
  if (options.localFast && process.env.CI) throw new Error('Local fast build is not intended for CI or distribution');
  let discoveredIdentity;
  if (!process.env.CI && !process.env.APPLE_SIGNING_IDENTITY?.trim() && !process.env.APPLE_CERTIFICATE?.trim()) {
    const result = spawnSync('/usr/bin/security', ['find-identity', '-v', '-p', 'codesigning'], { encoding: 'utf8' });
    if (result.status === 0) discoveredIdentity = localDevelopmentIdentity(result.stdout);
  }
  let sccachePath;
  if (options.localFast && !process.env.CXX) {
    const result = spawnSync('/usr/bin/which', ['sccache'], { encoding: 'utf8' });
    if (result.status === 0) sccachePath = result.stdout.trim();
  }
  const buildEnv = localBuildEnvironment(process.env, options, sccachePath);
  const { env, signatureKind, localIdentity } = macSigningEnvironment(buildEnv, discoveredIdentity);
  const targetDir = resolve(root, env.CARGO_TARGET_DIR || join(tauriDir, 'target'));
  env.CARGO_TARGET_DIR = targetDir;
  run('pnpm', ['--filter', 'desktop', 'tauri', 'build', ...options.args], env);
  const version = JSON.parse(readFileSync(join(tauriDir, 'tauri.conf.json'), 'utf8')).version;
  const app = join(targetDir, ...(options.target ? [options.target] : []), options.profile, 'bundle', 'macos', 'LightLive.app');
  const verifier = join(tauriDir, 'scripts', 'verify-macos-bundle.sh');
  if (localIdentity) {
    // Tauri creates a complete sealed bundle first. Our dedicated local-only
    // identity then replaces the outer signature without remote timestamping
    // or notarization. Nothing here changes TCC or Keychain trust.
    run('bash', [verifier, app, version, 'adhoc'], env);
    run('/usr/bin/codesign', ['--force', '--sign', localIdentity, '--options', 'runtime', '--timestamp=none',
      '--entitlements', join(tauriDir, 'Entitlements.plist'), app], env);
    console.log(`Signed with ${localDevelopmentName} (local development only; not notarized).`);
  }
  run('bash', [verifier, app, version, signatureKind], env);
  console.log(`Verified complete app bundle: ${app}`);
  if (signatureKind === 'adhoc') console.warn('Ad-hoc signatures change when code changes. macOS may require explicit reauthorization of the new app. Do not copy a new binary into an installed app.');
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { main(); } catch (error) {
    console.error(`Desktop build failed: ${error.message}`);
    process.exitCode = 1;
  }
}
