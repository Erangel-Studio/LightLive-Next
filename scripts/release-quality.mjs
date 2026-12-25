import { createHash, createPrivateKey, createPublicKey, sign, verify } from 'node:crypto';
import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { resolve, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';

// Release paths disallow build metadata (which SemVer ignores for ordering), path
// syntax, leading-zero identifiers, and ambiguous stable/pre-release channels.
export function parseVersion(raw) {
  const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/.exec(raw);
  if (!match) throw new Error('Invalid release SemVer');
  const pre = match[4]?.split('.') ?? [];
  if (pre.some(x => /^\d+$/.test(x) && x.length > 1 && x.startsWith('0'))) throw new Error('Invalid numeric prerelease identifier');
  return { core: match.slice(1, 4).map(BigInt), pre };
}
export function compareVersions(a, b) {
  const x = parseVersion(a), y = parseVersion(b);
  for (let i = 0; i < 3; i++) if (x.core[i] !== y.core[i]) return x.core[i] < y.core[i] ? -1 : 1;
  if (!x.pre.length || !y.pre.length) return Number(!x.pre.length) - Number(!y.pre.length);
  for (let i = 0; i < Math.min(x.pre.length, y.pre.length); i++) {
    const p = x.pre[i], q = y.pre[i];
    if (p === q) continue;
    const pn = /^\d+$/.test(p), qn = /^\d+$/.test(q);
    if (pn && qn) return BigInt(p) < BigInt(q) ? -1 : 1;
    if (pn !== qn) return pn ? -1 : 1;
    return p < q ? -1 : 1;
  }
  return Math.sign(x.pre.length - y.pre.length);
}
export function validateChannel(version, channel) {
  if (channel !== (parseVersion(version).pre.length ? 'beta' : 'stable')) throw new Error('Release version does not match channel');
}
function cargoVersion(text, section) {
  const block = text.split(/\r?\n/);
  let inSection = false;
  for (const line of block) {
    if (/^\s*\[/.test(line)) inSection = line.trim() === `[${section}]`;
    if (inSection) {
      const m = /^\s*version\s*=\s*"([^"]+)"\s*(?:#.*)?$/.exec(line);
      if (m) return m[1];
    }
  }
  throw new Error(`Missing version in Cargo ${section}`);
}
export function checkVersions(root, ref, requestedChannel) {
  const read = path => readFileSync(join(root, path), 'utf8');
  const version = JSON.parse(read('apps/desktop/src-tauri/tauri.conf.json')).version;
  const versions = {
    frontend: JSON.parse(read('apps/desktop/package.json')).version,
    workspace: cargoVersion(read('Cargo.toml'), 'workspace.package'),
    desktop: cargoVersion(read('apps/desktop/src-tauri/Cargo.toml'), 'package'),
  };
  if (ref.startsWith('refs/tags/')) versions.tag = ref.startsWith('refs/tags/v') ? ref.slice(11) : '';
  for (const [source, value] of Object.entries(versions)) {
    if (value !== version) throw new Error(`Version mismatch: ${source} != Tauri`);
  }
  const channel = requestedChannel || (parseVersion(version).pre.length ? 'beta' : 'stable');
  validateChannel(version, channel);
  return { version, channel };
}

export function trackedPublicKey(source) {
  const hex = /pub const DEFAULT_UPDATE_PUBKEY: \[u8; 32\] = \[([\s\S]*?)\];/.exec(source)?.[1];
  const numbers = hex?.match(/0x[0-9a-f]{2}\b/gi);
  if (numbers?.length !== 32) throw new Error('Cannot read tracked production public key');
  // Read actual binary trust-root bytes, not a separately maintained PEM copy.
  return createPublicKey({ key: Buffer.concat([Buffer.from('302a300506032b6570032100', 'hex'), Buffer.from(numbers.map(x => Number(x)))]), format: 'der', type: 'spki' });
}
export function signingKey(raw, publicKey) {
  if (!raw?.trim()) throw new Error('Missing update signing key');
  const text = raw.trim();
  const seed = text.includes('BEGIN PRIVATE KEY') ? null : Buffer.from(text, 'base64');
  if (seed && seed.length !== 32) throw new Error('Invalid Ed25519 seed length');
  const key = seed ? createPrivateKey({ key: Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'), seed]), format:'der', type:'pkcs8' }) : createPrivateKey(text);
  if (key.asymmetricKeyType !== 'ed25519' || !createPublicKey(key).export({format:'der',type:'spki'}).equals(publicKey.export({format:'der',type:'spki'}))) throw new Error('Signing key does not match embedded updater public key');
  return key;
}
function canonicalize(value) {
  if (Array.isArray(value)) return value.map(canonicalize);
  if (value && typeof value === 'object') return Object.fromEntries(Object.keys(value).sort().map(key => [key, canonicalize(value[key])]));
  return value;
}
const canonical = value => JSON.stringify(canonicalize(value));
const sha256 = bytes => createHash('sha256').update(bytes).digest('hex');
export const makeSigned = (manifest, key) => ({...manifest, signatureEd25519:sign(null, Buffer.from(canonical(manifest)), key).toString('base64')});
export function verifyManifest(manifest, publicKey, channel) {
  const { signatureEd25519, ...payload } = manifest;
  if (payload.schemaVersion !== 1 || payload.channel !== channel || !Number.isSafeInteger(payload.publishedAtMs) || !signatureEd25519 || !verify(null, Buffer.from(canonical(payload)), publicKey, Buffer.from(signatureEd25519,'base64'))) throw new Error('Existing manifest signature, channel, or schema is invalid');
  validateChannel(payload.version, channel);
  return manifest;
}
const manifestIdentity = manifest => {
  const { publishedAtMs: _time, signatureEd25519: _sig, ...payload } = manifest;
  return canonical(payload);
};
export function chooseManifest(candidate, latest, versionManifest, publicKey) {
  const channel = candidate.channel;
  for (const existing of [latest, versionManifest].filter(Boolean)) verifyManifest(existing, publicKey, channel);
  if (latest && compareVersions(candidate.version, latest.version) < 0) throw new Error('Refusing to publish an older version');
  let selected = candidate;
  for (const existing of [latest, versionManifest].filter(Boolean)) {
    if (existing === versionManifest && existing.version !== candidate.version) throw new Error('Wrong immutable version manifest');
    if (existing.version === candidate.version) {
      if (manifestIdentity(existing) !== manifestIdentity(candidate)) throw new Error('Existing version manifest differs');
      if (selected !== candidate && canonical(selected) !== canonical(existing)) throw new Error('Existing latest/version metadata conflict');
      selected = existing;
    }
  }
  return { selected, advanceLatest: !latest || compareVersions(candidate.version, latest.version) > 0 };
}
export function artifactNames(version) {
  return [`LightLive-${version}-Windows-x64-setup.exe`, `LightLive-${version}-macOS-arm64.pkg`, `LightLive-${version}-macOS-arm64.app.zip`];
}
export function prepareArtifacts(dir, version, channel, baseUrl, key, publicKey) {
  const base = new URL(baseUrl);
  if (base.protocol !== 'https:' || base.username || base.password || base.search || base.hash) throw new Error('Invalid HTTPS update base URL');
  const url = base.href.replace(/\/+$/, '');
  const names = artifactNames(version);
  const files = names.map((name, i) => ({ name, bytes: readFileSync(join(dir, `lightlive-${i === 0 ? 'windows-x64':'macos-aarch64'}`, name)) }));
  for (const file of files) if (!file.bytes.length) throw new Error('Empty release artifact');
  const assets = Object.fromEntries(files.slice(0,2).map((file,i)=> [i===0?'windows-x64':'macos-aarch64', {fileName:file.name,url:`${url}/${channel}/${version}/${file.name}`,sizeBytes:file.bytes.length,sha256:sha256(file.bytes)}]));
  const manifest = makeSigned({ schemaVersion:1, channel, version, publishedAtMs: Date.now(), notesMd:`LightLive ${version}`, assets },key);
  verifyManifest(manifest, publicKey, channel);
  files.push({name:'SHA256SUMS.txt',bytes:Buffer.from(files.map(file=>`${sha256(file.bytes)}  ${file.name}\n`).join(''))});
  return {manifest,files};
}

// Read from authenticated, strongly-consistent storage API, not public CDN cache.
// A successful list is required to prove absence; permission/network failures are
// never interpreted as an absent object. All writes remain in locked Wrangler.
export function createR2Reader(account, bucket, token, fetcher = fetch) {
  if (!/^[a-f0-9]{32}$/i.test(account || '') || !/^[a-z0-9][a-z0-9-]{1,61}[a-z0-9]$/.test(bucket || '') || !token?.trim()) throw new Error('Missing/invalid R2 configuration');
  const root = `https://api.cloudflare.com/client/v4/accounts/${account}/r2/buckets/${bucket}/objects`;
  const request = async url => {
    const response = await fetcher(url, {headers:{Authorization:`Bearer ${token}`},redirect:'error',signal:AbortSignal.timeout(60000)});
    if (!response.ok) throw new Error(`R2 inspection failed (${response.status})`);
    return response;
  };
  return async key => {
    const url = new URL(root);
    url.searchParams.set('prefix', key);
    url.searchParams.set('per_page', '1000');
    const list = await (await request(url)).json();
    if (list.success !== true || !Array.isArray(list.result) || list.result_info?.is_truncated || list.result_info?.cursor) throw new Error('Cannot establish R2 object existence');
    if (!list.result.some(item => item.key === key)) return null;
    const value = await request(`${root}/${key.split('/').map(encodeURIComponent).join('/')}`);
    return Buffer.from(await value.arrayBuffer());
  };
}
export async function planR2({manifest, files, publicKey, readObject}) {
  const prefix = `${manifest.channel}/${manifest.version}/`;
  const latestKey = `${manifest.channel}/latest.json`;
  const versionKey = `${prefix}manifest.json`;
  const latestRaw = await readObject(latestKey), versionRaw = await readObject(versionKey);
  const existingLatest = latestRaw ? JSON.parse(latestRaw) : null;
  const existingVersion = versionRaw ? JSON.parse(versionRaw) : null;
  const {selected, advanceLatest} = chooseManifest(manifest, existingLatest, existingVersion, publicKey);
  const metadata = Buffer.from(JSON.stringify(selected,null,2)+'\n');
  const immutable = [...files.map(file => ({...file,key:prefix+file.name})),{name:'manifest.json',key:versionKey,bytes:versionRaw ?? metadata}];
  const uploads = [];
  // Verify ALL existing objects before writing anything, including zip/checksums.
  for (const file of immutable) {
    const existing = file.key === versionKey ? versionRaw : await readObject(file.key);
    if (existing && !existing.equals(file.bytes)) throw new Error(`Immutable asset differs: ${file.name}`);
    if (!existing) uploads.push(file);
  }
  if (advanceLatest) uploads.push({name:'latest.json',key:latestKey,bytes:versionRaw ?? metadata,latest:true});
  return uploads;
}

function requireEnv(env, names) {
  for (const name of names) if (!env[name]?.trim()) throw new Error(`Missing required configuration: ${name}`);
}
export function turnSecrets(env) {
  requireEnv(env, ['CLOUDFLARE_ACCOUNT_ID','CLOUDFLARE_API_TOKEN','CF_TURN_TOKEN_ID','CF_TURN_API_TOKEN']);
  return {CF_TURN_TOKEN_ID:env.CF_TURN_TOKEN_ID,CF_TURN_API_TOKEN:env.CF_TURN_API_TOKEN};
}
async function main() {
  const mode = process.argv[2];
  if (mode === 'turn-secrets') {
    // Created with restrictive permissions before deploy and removed by shell trap.
    writeFileSync(process.argv[3], JSON.stringify(turnSecrets(process.env)), {mode:0o600});
    return;
  }
  const root = process.cwd();
  const {version,channel} = checkVersions(root,process.env.GITHUB_REF || '',process.env.RELEASE_CHANNEL);
  if (mode === 'check') {
    const output = `version=${version}\nchannel=${channel}\n`;
    if (process.env.GITHUB_OUTPUT) writeFileSync(process.env.GITHUB_OUTPUT,output,{flag:'a'});
    else process.stdout.write(output);
    return;
  }
  if (mode !== 'publish-r2') throw new Error('Unknown release command');
  const env = process.env;
  requireEnv(env,['CLOUDFLARE_ACCOUNT_ID','CLOUDFLARE_API_TOKEN','R2_UPDATE_BUCKET','R2_PUBLIC_BASE_URL','UPDATE_ED25519_PRIVATE_KEY']);
  const publicKey = trackedPublicKey(readFileSync(join(root,'crates/ll-updater/src/lib.rs'),'utf8'));
  const key = signingKey(env.UPDATE_ED25519_PRIVATE_KEY,publicKey);
  const release = prepareArtifacts('release-artifacts',version,channel,env.R2_PUBLIC_BASE_URL,key,publicKey);
  const readObject = createR2Reader(env.CLOUDFLARE_ACCOUNT_ID,env.R2_UPDATE_BUCKET,env.CLOUDFLARE_API_TOKEN);
  const uploads = await planR2({...release,publicKey,readObject});
  mkdirSync('release-artifacts/publish',{recursive:true});
  for (const file of uploads) {
    const path = resolve('release-artifacts/publish',file.name);
    writeFileSync(path,file.bytes);
    const contentType = file.name.endsWith('.json') ? 'application/json; charset=utf-8' : file.name.endsWith('.txt') ? 'text/plain; charset=utf-8' : 'application/octet-stream';
    // Do not hand the signing key to third-party upload tooling.
    const childEnv = {...env}; delete childEnv.UPDATE_ED25519_PRIVATE_KEY;
    const result = spawnSync('pnpm',['--filter','signaling','exec','wrangler','r2','object','put',`${env.R2_UPDATE_BUCKET}/${file.key}`,'--file',path,'--remote','--cache-control',file.latest?'public, max-age=60':'public, max-age=31536000, immutable','--content-type',contentType],{stdio:'inherit',env:childEnv});
    if (result.status !== 0) throw new Error(`R2 upload failed: ${file.name}`);
    const uploaded = await readObject(file.key);
    if (!uploaded?.equals(file.bytes)) throw new Error(`R2 uploaded object verification failed: ${file.name}`);
  }
  console.log(`Release ${channel}/${version}: ${uploads.length} object(s) published; existing identical objects retained`);
}
if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) main().catch(error => {console.error(`Release gate failed: ${error.message}`);process.exitCode=1;});
