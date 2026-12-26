import { spawnSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const tauriDir = join(root, 'apps', 'desktop', 'src-tauri');

export function macSigningEnvironment(input) {
  const env = { ...input };
  if (!env.APPLE_CERTIFICATE?.trim()) {
    delete env.APPLE_CERTIFICATE;
    delete env.APPLE_CERTIFICATE_PASSWORD;
  }
  if (!env.APPLE_SIGNING_IDENTITY?.trim()) delete env.APPLE_SIGNING_IDENTITY;
  if (!env.APPLE_CERTIFICATE && !env.APPLE_SIGNING_IDENTITY) env.APPLE_SIGNING_IDENTITY = '-';
  const signatureKind = env.APPLE_SIGNING_IDENTITY === '-' && !env.APPLE_CERTIFICATE
    ? 'adhoc' : 'certificate';
  return { env, signatureKind };
}

export function macBuildOptions(args) {
  let target;
  let profile = 'release';
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === '--') continue;
    if (arg === '--debug') {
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
  return { target, profile, args: ['--bundles', 'app', ...(target ? ['--target', target] : []), ...(profile === 'debug' ? ['--debug'] : [])] };
}

function run(cmd, args, env = process.env) {
  const result = spawnSync(cmd, args, { cwd: root, env, stdio: 'inherit', shell: process.platform === 'win32' });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${cmd} exited with status ${result.status}`);
}

export function main(args = process.argv.slice(2)) {
  if (process.platform !== 'darwin') {
    run('pnpm', ['--filter', 'desktop', 'tauri', 'build', ...args]);
    return;
  }
  // Do not accept options that bypass or change the verified bundle output.
  const options = macBuildOptions(args);
  const { env, signatureKind } = macSigningEnvironment(process.env);
  const targetDir = resolve(root, env.CARGO_TARGET_DIR || join(tauriDir, 'target'));
  env.CARGO_TARGET_DIR = targetDir;
  run('pnpm', ['--filter', 'desktop', 'tauri', 'build', ...options.args], env);
  const version = JSON.parse(readFileSync(join(tauriDir, 'tauri.conf.json'), 'utf8')).version;
  const app = join(targetDir, ...(options.target ? [options.target] : []), options.profile, 'bundle', 'macos', 'LightLive.app');
  run('bash', [join(tauriDir, 'scripts', 'verify-macos-bundle.sh'), app, version, signatureKind], env);
  console.log(`Verified complete app bundle: ${app}`);
  if (signatureKind === 'adhoc') console.warn('Ad-hoc signatures change when code changes. macOS may require explicit reauthorization of the new app. Do not copy a new binary into an installed app.');
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { main(); } catch (error) {
    console.error(`Desktop build failed: ${error.message}`);
    process.exitCode = 1;
  }
}
