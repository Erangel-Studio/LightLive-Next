// Controller-side timings are local monotonic durations. They do not measure
// remote injection or video presentation. No input payloads or peer IDs are exported.
const SAMPLE_LIMIT = 256;

class RecentDurations {
  private samples: number[] = [];
  private next = 0;
  count = 0;

  record(ms: number) {
    if (!Number.isFinite(ms) || ms < 0) return;
    this.samples[this.next] = ms;
    this.next = (this.next + 1) % SAMPLE_LIMIT;
    this.count += 1;
  }

  summary() {
    if (!this.samples.length) return null;
    const ordered = [...this.samples].sort((a, b) => a - b);
    const percentile = (fraction: number) => ordered[Math.ceil(ordered.length * fraction) - 1];
    const round = (n: number) => Math.round(n * 100) / 100;
    return {
      count: this.count,
      sampled: ordered.length,
      p50Ms: round(percentile(0.5)),
      p95Ms: round(percentile(0.95)),
      p99Ms: round(percentile(0.99)),
      maxMs: round(ordered[ordered.length - 1]),
    };
  }
}

class ControllerInputDiagnostics {
  active = true;
  enqueued = 0;
  ipcCompleted = 0;
  ipcFailed = 0;
  coalescedMotion = 0;
  staleMotionDropped = 0;
  staleReliableAborts = 0;
  queueOverflowAborts = 0;
  cancelledQueued = 0;
  queueDepth = 0;
  queueMaxDepth = 0;
  queueAge = new RecentDurations();
  ipcRoundtrip = new RecentDurations();

  setDepth(depth: number) {
    this.queueDepth = depth;
    this.queueMaxDepth = Math.max(this.queueMaxDepth, depth);
  }

  snapshot(isFocused: boolean) {
    return {
      active: this.active && isFocused,
      enqueued: this.enqueued,
      ipcCompleted: this.ipcCompleted,
      ipcFailed: this.ipcFailed,
      coalescedMotion: this.coalescedMotion,
      staleMotionDropped: this.staleMotionDropped,
      staleReliableAborts: this.staleReliableAborts,
      queueOverflowAborts: this.queueOverflowAborts,
      cancelledQueued: this.cancelledQueued,
      queueDepth: this.queueDepth,
      queueMaxDepth: this.queueMaxDepth,
      queueAgeMs: this.queueAge.summary(),
      ipcRoundtripMs: this.ipcRoundtrip.summary(),
    };
  }
}

let latest: {
  recorder: ControllerInputDiagnostics;
  isCurrentGrant: () => boolean;
  isCurrentFocus: () => boolean;
} | null = null;
export function beginControllerInputDiagnostics(isCurrentGrant: () => boolean, isCurrentFocus: () => boolean) {
  const recorder = new ControllerInputDiagnostics();
  latest = { recorder, isCurrentGrant, isCurrentFocus };
  return recorder;
}
export function getControllerInputDiagnostics() {
  // The most recent focus remains inspectable after Escape, but never across
  // grant revocation or a room/owner/epoch change. The next focus replaces it.
  if (!latest?.isCurrentGrant()) {
    latest = null;
    return null;
  }
  return latest.recorder.snapshot(latest.isCurrentFocus());
}
