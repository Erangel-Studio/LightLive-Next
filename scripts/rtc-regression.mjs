// Isolated repeatable RTC regression. No deployed Worker, real room, desktop
// input injection or physical microphone/desktop capture is needed.
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const REPORT = join(ROOT, 'target', 'rtc-regression', 'report.json');
const STEPS = [
  ['native-media-capture-audio-input', 'cargo', ['test', '--locked', '-p', 'll-media', '-p', 'll-capture', '-p', 'll-audio', '-p', 'll-input', '--lib']],
  ['two-peer-real-wire', 'cargo', ['test', '--locked', '-p', 'll-e2e-smoke', '--lib', '--', '--test-threads=1']],
  ['fresh-native-h264-probe', 'cargo', ['test', '--locked', '-p', 'webrtc-annexb-probe', '--lib', 'tests::w0_1_libwebrtc_h264_annexb_passthrough_loopback', '--', '--exact']],
  ['frontend-build', 'pnpm', ['--filter', 'desktop', 'build']],
  ['tauri-shell', 'cargo', ['test', '--locked', '--manifest-path', 'apps/desktop/src-tauri/Cargo.toml', '--lib']],
  ['frontend-regression', 'pnpm', ['--filter', 'desktop', 'test']],
  ['native-frame-browser-decode', 'pnpm', ['--filter', 'desktop', 'test:decode']],
  ['browser-interaction', 'pnpm', ['--filter', 'desktop', 'test:e2e']],
];

function runCommand(command, args, env) {
  // pnpm scripts provide the absolute JS entrypoint on supported installs.
  // Avoid shell quoting for Windows .cmd launchers where possible.
  if (command === 'pnpm' && process.env.npm_execpath && /\.(?:c?js|mjs)$/.test(process.env.npm_execpath)) {
    return spawnSync(process.execPath, [process.env.npm_execpath, ...args], { cwd: ROOT, env, stdio: 'inherit' });
  }
  return spawnSync(command, args, { cwd: ROOT, env, stdio: 'inherit', shell: command === 'pnpm' && process.platform === 'win32' });
}

export function runRtcRegression({ execute = runCommand, scratchRoot = tmpdir(), reportPath = REPORT } = {}) {
  const probeDir = mkdtempSync(join(scratchRoot, 'lightlive-rtc-probe-'));
  const env = { ...process.env, LL_WEBRTC_PROBE_DIR: probeDir };
  const report = {
    startedAt: new Date().toISOString(), platform: process.platform, arch: process.arch,
    scope: 'isolated local Wrangler, native WebRTC and synthetic media / mock OS input; browser UI',
    physicalHardwareLatencyVerified: false,
    outcome: 'failed', steps: [],
  };
  try {
    for (const [name, command, args] of STEPS) {
      const started = Date.now();
      console.log(`\n=== RTC regression: ${name} ===`);
      let passed = false;
      try {
        const result = execute(command, args, env);
        if (result.error || result.status !== 0) throw new Error(`${name}: ${result.error?.message ?? result.signal ?? `exit ${result.status}`}`);
        if (name === 'two-peer-real-wire') {
          const metrics = JSON.parse(readFileSync(join(probeDir, 'll_control_loopback_rtt.json'), 'utf8'));
          if (metrics.attempted !== 16 || !Number.isInteger(metrics.received) || metrics.received < 12 || metrics.received > 16 || ![metrics.p50Ms, metrics.p95Ms, metrics.p99Ms, metrics.lossPct].every(n => Number.isFinite(n) && n >= 0)) throw new Error('missing or invalid fresh control-channel RTT measurements');
          report.controlLoopbackRtt = {
            scope: 'same-machine native SCTP + RemoteGuard roundtrip; no physical input or video feedback',
            attempted: metrics.attempted, received: metrics.received, lossPct: metrics.lossPct,
            p50Ms: metrics.p50Ms, p95Ms: metrics.p95Ms, p99Ms: metrics.p99Ms,
          };
        }
        if (name === 'fresh-native-h264-probe') {
          // A successful cargo invocation with zero selected tests is not a pass.
          // This directory did not exist before this run, so no stale fixture can
          // satisfy the browser's subsequent decode gate.
          const bytes = readFileSync(join(probeDir, 'll_w0_1_h264_keyframe.bin'));
          const codec = readFileSync(join(probeDir, 'll_w0_1_codec.txt'), 'utf8').trim();
          if (bytes.length === 0 || !/^avc1\.[0-9a-f]{6}$/i.test(codec)) throw new Error('native H.264 probe did not create valid fresh fixtures');
        }
        passed = true;
      } finally {
        report.steps.push({ name, outcome: passed ? 'passed' : 'failed', elapsedMs: Date.now() - started });
      }
    }
    report.outcome = 'passed';
    return report;
  } finally {
    report.finishedAt = new Date().toISOString();
    rmSync(probeDir, { recursive: true, force: true });
    mkdirSync(dirname(reportPath), { recursive: true });
    writeFileSync(reportPath, `${JSON.stringify(report, null, 2)}\n`);
    console.log(`\nRTC regression ${report.outcome}; report: ${reportPath}`);
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { runRtcRegression(); }
  catch (error) { console.error(error instanceof Error ? error.message : error); process.exitCode = 1; }
}
