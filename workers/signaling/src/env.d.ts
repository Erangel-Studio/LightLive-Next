/// <reference types="@cloudflare/vitest-pool-workers/types" />

import type { Env as SignalingEnv } from "./index";

declare global {
  namespace Cloudflare {
    interface Env extends SignalingEnv {}
  }
}
