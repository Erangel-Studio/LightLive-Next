import { mkdtempSync, readFileSync, rmSync, writeFileSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { runRtcRegression } from './rtc-regression.mjs';

function fixtureRun(t) {
  const root = mkdtempSync(join(tmpdir(), 'll-rtc-runner-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return { scratchRoot: root, reportPath: join(root, 'report.json') };
}

test('regression runs native probe before decode and removes its isolated files', (t) => {
  const paths = fixtureRun(t);
  let probeDir;
  const seen = [];
  const report = runRtcRegression({ ...paths, execute(command, args, env) {
    probeDir = env.LL_WEBRTC_PROBE_DIR;
    seen.push([command, args]);
    if (args.includes('ll-e2e-smoke')) writeFileSync(join(probeDir, 'll_control_loopback_rtt.json'), JSON.stringify({ attempted: 16, received: 16, p50Ms: 1, p95Ms: 2, p99Ms: 3, lossPct: 0 }));
    if (args.includes('webrtc-annexb-probe')) {
      writeFileSync(join(probeDir, 'll_w0_1_h264_keyframe.bin'), Buffer.from([1, 2, 3]));
      writeFileSync(join(probeDir, 'll_w0_1_codec.txt'), 'avc1.42001e');
    }
    if (args.includes('test:decode')) assert.ok(existsSync(join(probeDir, 'll_w0_1_h264_keyframe.bin')));
    return { status: 0 };
  }});
  assert.equal(report.outcome, 'passed');
  assert.equal(report.steps.length, 8);
  assert.equal(report.physicalHardwareLatencyVerified, false);
  assert.equal(report.controlLoopbackRtt.p95Ms, 2);
  assert.ok(seen.some(([, args]) => args.includes('ll-e2e-smoke')));
  assert.ok(!existsSync(probeDir));
  assert.equal(JSON.parse(readFileSync(paths.reportPath)).outcome, 'passed');
});

test('a zero-test probe or failed subprocess fails closed, never executes decode', (t) => {
  const paths = fixtureRun(t);
  let probeDir;
  const seen = [];
  assert.throws(() => runRtcRegression({ ...paths, execute(_, args, env) {
    probeDir = env.LL_WEBRTC_PROBE_DIR;
    seen.push(args);
    if (args.includes('ll-e2e-smoke')) writeFileSync(join(probeDir, 'll_control_loopback_rtt.json'), JSON.stringify({ attempted: 16, received: 16, p50Ms: 1, p95Ms: 2, p99Ms: 3, lossPct: 0 }));
    return { status: 0 };
  }}), /ll_w0_1_h264_keyframe/);
  assert.ok(!seen.some(args => args.includes('test:decode')));
  assert.equal(JSON.parse(readFileSync(paths.reportPath)).steps.at(-1).outcome, 'failed');
  assert.ok(!existsSync(probeDir));
  assert.throws(() => runRtcRegression({ ...paths, execute() { return { status: 1 }; } }), /exit 1/);
  const failed = JSON.parse(readFileSync(paths.reportPath));
  assert.equal(failed.steps.length, 1);
  assert.equal(failed.outcome, 'failed');
});
