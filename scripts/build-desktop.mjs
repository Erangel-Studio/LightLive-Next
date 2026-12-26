import { spawnSync } from 'node:child_process';
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const tauriDir = join(root, 'apps', 'desktop', 'src-tauri');
const webrtcCacheManifest = '.lightlive-webrtc-cache.json';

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

function lockedPackageVersion(lockText, pkgName) {
  const escaped = pkgName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const match = lockText.match(new RegExp(`\\[\\[package\\]\\]\\r?\\nname = "${escaped}"\\r?\\nversion = "([^"]+)"`));
  return match?.[1];
}

function readRegularFileIfPresent(filePath) {
  try {
    const st = lstatSync(filePath);
    if (!st.isFile() || st.size <= 0) return undefined;
    return st;
  } catch {
    return undefined;
  }
}

export function resolveWebrtcCacheSpec({
  target,
  env = {},
  cargoLockPath = join(tauriDir, 'Cargo.lock'),
  cargoHome = env.CARGO_HOME || join(homedir(), '.cargo'),
  platform = process.platform,
  arch = process.arch,
  cacheRoot = join(homedir(), 'Library', 'Caches', 'LightLive', 'webrtc'),
} = {}) {
  if (platform !== 'darwin' || target === 'universal-apple-darwin') return undefined;
  const cpu = target === 'aarch64-apple-darwin'
    ? 'arm64'
    : target === 'x86_64-apple-darwin'
      ? 'x64'
      : target
        ? undefined
        : arch === 'arm64'
          ? 'arm64'
          : arch === 'x64'
            ? 'x64'
            : undefined;
  if (!cpu) return undefined;
  if (!existsSync(cargoLockPath)) return undefined;
  const webrtcSysBuildVersion = lockedPackageVersion(readFileSync(cargoLockPath, 'utf8'), 'webrtc-sys-build');
  if (!webrtcSysBuildVersion) return undefined;

  const registrySrc = join(cargoHome, 'registry', 'src');
  if (!existsSync(registrySrc)) return undefined;
  const tags = new Set();
  for (const entry of readdirSync(registrySrc)) {
    const libRs = join(registrySrc, entry, `webrtc-sys-build-${webrtcSysBuildVersion}`, 'src', 'lib.rs');
    if (!existsSync(libRs)) continue;
    const match = readFileSync(libRs, 'utf8').match(/pub const WEBRTC_TAG:\s*&str\s*=\s*"([^"]+)";/);
    if (match?.[1]) tags.add(match[1]);
  }
  if (tags.size !== 1) return undefined;
  const [tag] = tags;
  const isDebug = env.LK_DEBUG_WEBRTC === 'true';
  const triple = `mac-${cpu}-${isDebug ? 'debug' : 'release'}`;
  return {
    triple,
    tag,
    webrtcSysBuildVersion,
    targetOs: 'mac',
    targetCpu: cpu,
    isDebug,
    dir: join(cacheRoot, `${triple}-${tag}`, triple),
  };
}

export function isValidPrebuiltWebrtc(dir, spec) {
  if (!dir || !spec) return false;
  try {
    if (!lstatSync(dir).isDirectory()) return false;
  } catch {
    return false;
  }
  const libStat = readRegularFileIfPresent(join(dir, 'lib', 'libwebrtc.a'));
  const webrtcNinja = readRegularFileIfPresent(join(dir, 'webrtc.ninja'));
  const desktopNinja = readRegularFileIfPresent(join(dir, 'desktop_capture.ninja'));
  const probeHeader = readRegularFileIfPresent(join(dir, 'include', 'api', 'peer_connection_interface.h'));
  const argsGnStat = readRegularFileIfPresent(join(dir, 'args.gn'));
  if (!libStat || !webrtcNinja || !desktopNinja || !probeHeader || !argsGnStat) return false;

  const argsGn = readFileSync(join(dir, 'args.gn'), 'utf8');
  if (!new RegExp(`^target_os = "${spec.targetOs}"$`, 'm').test(argsGn)) return false;
  if (!new RegExp(`^target_cpu = "${spec.targetCpu}"$`, 'm').test(argsGn)) return false;
  if (!new RegExp(`^is_debug = ${spec.isDebug}$`, 'm').test(argsGn)) return false;

  const manifestPath = join(dir, webrtcCacheManifest);
  if (existsSync(manifestPath)) {
    if (!readRegularFileIfPresent(manifestPath)) return false;
    try {
      const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'));
      if (manifest.webrtcTag !== spec.tag) return false;
      if (manifest.triple !== spec.triple) return false;
      if (manifest.webrtcSysBuildVersion !== spec.webrtcSysBuildVersion) return false;
      if (manifest.libwebrtcBytes !== libStat.size) return false;
    } catch {
      return false;
    }
  }
  return true;
}

export function seedPrebuiltWebrtcCache(targetDir, options, spec, { clone = (src, dst) => spawnSync('/bin/cp', ['-cR', src, dst], { stdio: 'pipe' }) } = {}) {
  if (!spec || isValidPrebuiltWebrtc(spec.dir, spec)) return false;
  const scratchRoot = join(targetDir, ...(options.target ? [options.target] : []), options.profile, 'build', 'scratch');
  if (!existsSync(scratchRoot)) return false;
  let source;
  for (const hash of readdirSync(scratchRoot)) {
    const candidate = join(scratchRoot, hash, 'out', 'livekit_webrtc', 'livekit', `${spec.triple}-${spec.tag}`, spec.triple);
    if (isValidPrebuiltWebrtc(candidate, spec)) {
      source = candidate;
      break;
    }
  }
  if (!source) return false;

  const parent = dirname(spec.dir);
  const tmp = join(parent, `.${spec.triple}.tmp-${process.pid}-${Date.now()}`);
  try {
    mkdirSync(parent, { recursive: true });
    const result = clone(source, tmp);
    if (result.error || result.status !== 0) {
      throw result.error || new Error(`cp exited with status ${result.status}`);
    }
    if (!isValidPrebuiltWebrtc(tmp, spec)) {
      throw new Error('cloned libwebrtc cache failed verification');
    }
    const libwebrtcBytes = lstatSync(join(tmp, 'lib', 'libwebrtc.a')).size;
    writeFileSync(
      join(tmp, webrtcCacheManifest),
      `${JSON.stringify({ webrtcTag: spec.tag, triple: spec.triple, webrtcSysBuildVersion: spec.webrtcSysBuildVersion, libwebrtcBytes }, null, 2)}\n`,
    );
    renameSync(tmp, spec.dir);
    return true;
  } catch (error) {
    rmSync(tmp, { recursive: true, force: true });
    if (isValidPrebuiltWebrtc(spec.dir, spec)) return false;
    console.warn(`Warning: failed to seed shared libwebrtc cache (${spec.dir}): ${error.message}`);
    return false;
  }
}

// Keep the fast local artifacts separate from formal release builds. Explicit
// settings still take precedence, and a missing optional cache is harmless.
export function localBuildEnvironment(input, options, sccachePath, cacheSpec) {
  const env = { ...input };
  if (!options.localFast) return env;
  if (env.CI) throw new Error('Local fast build is not intended for CI or distribution');
  env.CARGO_TARGET_DIR = resolve(root, env.CARGO_TARGET_DIR || join(tauriDir, 'target', 'local-incremental'));
  if (options.profile === 'release') env.CARGO_PROFILE_RELEASE_INCREMENTAL ??= 'true';
  if (!env.CXX && sccachePath && !/\s/.test(sccachePath)) {
    env.CXX = `${sccachePath} /usr/bin/clang++`;
  }
  const usesSccache = Boolean(sccachePath) || /\bsccache\b/i.test(env.CXX || '');
  if (usesSccache && !env.SCCACHE_BASEDIRS) {
    env.SCCACHE_BASEDIRS = env.CARGO_TARGET_DIR;
  }
  if (!env.LK_CUSTOM_WEBRTC && cacheSpec && isValidPrebuiltWebrtc(cacheSpec.dir, cacheSpec)) {
    env.LK_CUSTOM_WEBRTC = cacheSpec.dir;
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
  const cacheSpec = options.localFast && !process.env.LK_CUSTOM_WEBRTC
    ? resolveWebrtcCacheSpec({ target: options.target, env: process.env })
    : undefined;
  const buildEnv = localBuildEnvironment(process.env, options, sccachePath, cacheSpec);
  const { env, signatureKind, localIdentity } = macSigningEnvironment(buildEnv, discoveredIdentity);
  const targetDir = resolve(root, env.CARGO_TARGET_DIR || join(tauriDir, 'target'));
  env.CARGO_TARGET_DIR = targetDir;
  if (options.localFast && !process.env.LK_CUSTOM_WEBRTC && env.LK_CUSTOM_WEBRTC) {
    console.log(`Reusing verified official libwebrtc cache: ${env.LK_CUSTOM_WEBRTC}`);
  }
  run('pnpm', ['--filter', 'desktop', 'tauri', 'build', ...options.args], env);
  if (options.localFast && !process.env.LK_CUSTOM_WEBRTC && !env.LK_CUSTOM_WEBRTC && cacheSpec) {
    if (seedPrebuiltWebrtcCache(targetDir, options, cacheSpec)) {
      console.log(`Seeded shared official libwebrtc cache: ${cacheSpec.dir}`);
    }
  }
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
