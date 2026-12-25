import { strict as assert } from 'node:assert';
import { createPrivateKey, createPublicKey, generateKeyPairSync } from 'node:crypto';
import { mkdtempSync, mkdirSync, writeFileSync, rmSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { artifactNames, checkVersions, compareVersions, createR2Reader, makeSigned, planR2, prepareArtifacts, signingKey, trackedPublicKey, turnSecrets, validateChannel, verifyManifest } from './release-quality.mjs';

const pair = generateKeyPairSync('ed25519');
const privatePem = pair.privateKey.export({format:'pem',type:'pkcs8'});
const publicKey = pair.publicKey;
const manifest = (version='1.2.0',time=100,channel='stable',hash='abc') => makeSigned({schemaVersion:1,version,channel,publishedAtMs:time,assets:{fixture:{sha256:hash}}},pair.privateKey);
const files = [{name:'installer.pkg',bytes:Buffer.from('synthetic file')},{name:'app.zip',bytes:Buffer.from('synthetic zip')},{name:'SHA256SUMS.txt',bytes:Buffer.from('synthetic sums')}];
const plan = (m,store) => planR2({manifest:m,files,publicKey,readObject:async key=>store.get(key)??null});
function apply(store, uploads) { for (const upload of uploads) store.set(upload.key,upload.bytes); }

test('all tracked versions and tag agree; mismatched tag and channel are refused', () => {
  const {version,channel} = checkVersions('.', '', '');
  assert.deepEqual(checkVersions('.',`refs/tags/v${version}`,channel),{version,channel});
  assert.throws(()=>checkVersions('.','refs/tags/v999.0.0','stable'),/Version mismatch/);
  assert.throws(()=>checkVersions('.','','invalid'),/channel/);
  const dir=mkdtempSync(join(tmpdir(),'release-fixture-'));
  try {
    mkdirSync(join(dir,'apps/desktop/src-tauri'),{recursive:true});
    writeFileSync(join(dir,'apps/desktop/src-tauri/tauri.conf.json'),JSON.stringify({version:'1.2.0'}));
    writeFileSync(join(dir,'apps/desktop/package.json'),JSON.stringify({version:'1.1.0'}));
    writeFileSync(join(dir,'Cargo.toml'),'[workspace.package]\nversion = "1.2.0"\n');
    writeFileSync(join(dir,'apps/desktop/src-tauri/Cargo.toml'),'[workspace]\n[package]\nversion = "1.2.0"\n');
    assert.throws(()=>checkVersions(dir,'refs/tags/v1.2.0','stable'),/frontend/);
    writeFileSync(join(dir,'apps/desktop/package.json'),JSON.stringify({version:'1.2.0'}));
    assert.deepEqual(checkVersions(dir,'refs/tags/v1.2.0','stable'),{version:'1.2.0',channel:'stable'});
    writeFileSync(join(dir,'Cargo.toml'),'[workspace.package]\nversion = "1.1.0"\n');
    assert.throws(()=>checkVersions(dir,'refs/tags/v1.2.0','stable'),/workspace/);
  } finally { rmSync(dir,{recursive:true,force:true}); }
});
test('SemVer numeric comparison, prerelease order and unsafe versions', () => {
  assert.equal(compareVersions('1.10.0','1.2.0'),1);
  assert.equal(compareVersions('1.2.0-beta.2','1.2.0-beta.10'),-1);
  assert.equal(compareVersions('1.2.0','1.2.0-beta.2'),1);
  assert.equal(compareVersions('1.2.0-beta','1.2.0-beta.1'),-1);
  assert.throws(()=>compareVersions('1.2.0-beta.01','1.2.0'),/Invalid/);
  assert.throws(()=>compareVersions('1.2.0+build','1.2.0'),/Invalid/);
  assert.throws(()=>validateChannel('1.0.0-beta.1','stable'),/channel/);
  assert.throws(()=>validateChannel('1.0.0','beta'),/channel/);
});
test('trusted key parsed from actual Rust bytes; mismatch cannot self-sign its way through',()=>{
  const source=readFileSync('crates/ll-updater/src/lib.rs','utf8');
  const embedded=trackedPublicKey(source);
  const fixtureRust=`pub const DEFAULT_UPDATE_PUBKEY: [u8; 32] = [${Array.from(publicKey.export({format:'der',type:'spki'}).subarray(-32),x=>`0x${x.toString(16).padStart(2,'0')}`).join(', ')}];`;
  const fixtureKey=trackedPublicKey(fixtureRust);
  assert.deepEqual(fixtureKey.export({format:'der',type:'spki'}),publicKey.export({format:'der',type:'spki'}));
  assert.equal(signingKey(privatePem, fixtureKey).asymmetricKeyType,'ed25519');
  assert.throws(()=>signingKey(privatePem, embedded),/embedded updater public key/);
  assert.throws(()=>signingKey('bad seed',embedded),/seed/);
  assert.throws(()=>verifyManifest({...manifest(),version:'1.3.0'},publicKey,'stable'),/invalid/);
});
test('new release publishes all immutable files before channel latest, identical rerun is a no-op',async()=>{
  const store=new Map();
  const uploads=await plan(manifest(),store);
  assert.deepEqual(uploads.map(x=>x.key),['stable/1.2.0/installer.pkg','stable/1.2.0/app.zip','stable/1.2.0/SHA256SUMS.txt','stable/1.2.0/manifest.json','stable/latest.json']);
  apply(store,uploads);
  assert.deepEqual(await plan(manifest('1.2.0',999),store),[]);
  assert.equal(JSON.parse(store.get('stable/latest.json')).publishedAtMs,100);
});
test('partial immutable upload can be resumed without rewriting existing objects',async()=>{
  const store=new Map(); const uploads=await plan(manifest(),store);
  apply(store,uploads.slice(0,-1));
  const resumed=await plan(manifest('1.2.0',999),store);
  assert.deepEqual(resumed.map(x=>x.key),['stable/latest.json']);
  assert.equal(JSON.parse(resumed[0].bytes).publishedAtMs,100);
});
test('older release, changed content, malformed/signature-invalid latest, cross-channel are refused',async()=>{
  const store=new Map(); apply(store,await plan(manifest(),store));
  await assert.rejects(plan(manifest('1.1.0'),store),/older version/);
  await assert.rejects(plan(manifest('1.2.0',200,'stable','changed'),store),/differs/);
  const zipKey='stable/1.2.0/app.zip';
  store.set(zipKey,Buffer.from('changed zip'));
  await assert.rejects(plan(manifest(),store),/Immutable asset differs/);
  store.set('stable/latest.json',Buffer.from(JSON.stringify(manifest('1.2.0-beta.1',1,'beta'))));
  await assert.rejects(plan(manifest(),store),/invalid/);
  store.set('stable/latest.json',Buffer.from('malformed'));
  await assert.rejects(plan(manifest(),store));
});
test('R2 reader cannot mistake auth/network errors or ambiguous listing for absence',async()=>{
  const account='0'.repeat(32), bucket='synthetic-bucket', token='fixture-not-a-secret';
  const json=object=>new Response(JSON.stringify(object));
  const reader=createR2Reader(account,bucket,token,async url=>{
    const parsed=new URL(url);
    assert.equal(parsed.hostname,'api.cloudflare.com');
    if (parsed.searchParams.has('prefix')) return json({success:true,result:[{key:'stable/latest.json'}]});
    assert.ok(parsed.pathname.endsWith('/objects/stable/latest.json'));
    return new Response('fixture');
  });
  assert.deepEqual(await reader('stable/latest.json'),Buffer.from('fixture'));
  const absent=createR2Reader(account,bucket,token,async()=>json({success:true,result:[]}));
  assert.equal(await absent('stable/latest.json'),null);
  const denied=createR2Reader(account,bucket,token,async()=>new Response('denied',{status:403}));
  await assert.rejects(denied('stable/latest.json'),/inspection failed/);
  const ambiguous=createR2Reader(account,bucket,token,async()=>json({success:true,result:[],result_info:{is_truncated:true}}));
  await assert.rejects(ambiguous('stable/latest.json'),/Cannot establish/);
});
test('TURN deployment requires both values and Cloudflare auth before producing secrets file',()=>{
  const fixture={CLOUDFLARE_ACCOUNT_ID:'account',CLOUDFLARE_API_TOKEN:'api',CF_TURN_TOKEN_ID:'id',CF_TURN_API_TOKEN:'turn'};
  assert.deepEqual(turnSecrets(fixture),{CF_TURN_TOKEN_ID:'id',CF_TURN_API_TOKEN:'turn'});
  for(const name of Object.keys(fixture)) assert.throws(()=>turnSecrets({...fixture,[name]:' '}),new RegExp(name));
});

test('full production-schema manifest matches the Rust canonical Ed25519 fixture', t => {
  // Synthetic deterministic test seed; never use this key to sign a release.
  const key=createPrivateKey({key:Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'),Buffer.alloc(32,42)]),format:'der',type:'pkcs8'});
  const pub=createPublicKey(key);
  const fixture=JSON.parse(readFileSync(new URL('./release-signature.fixture.json',import.meta.url),'utf8'));
  assert.equal(pub.export({format:'der',type:'spki'}).subarray(-32).toString('hex'),fixture.publicKeyHex);
  t.mock.method(Date,'now',()=>fixture.manifest.publishedAtMs);
  const dir=mkdtempSync(join(tmpdir(),'ll-full-schema-signature-'));
  try {
    const {version,channel}=fixture.manifest;
    for (const [i,name] of artifactNames(version).entries()) {
      const platform=join(dir,i===0?'lightlive-windows-x64':'lightlive-macos-aarch64');
      mkdirSync(platform,{recursive:true});
      writeFileSync(join(platform,name),Buffer.from('synthetic-installable-asset-'+i));
    }
    const {manifest}=prepareArtifacts(dir,version,channel,'https://updates.example.invalid/releases',key,pub);
    assert.deepEqual(manifest,fixture.manifest);
    verifyManifest(fixture.manifest,pub,channel);
    const tampered=structuredClone(fixture.manifest);
    tampered.assets['windows-x64'].sizeBytes++;
    assert.throws(()=>verifyManifest(tampered,pub,channel),/invalid/);
  } finally {rmSync(dir,{recursive:true,force:true});}
});
