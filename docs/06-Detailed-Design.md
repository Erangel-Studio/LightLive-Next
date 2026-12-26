# 轻播（LightLive-Next）核心模块与协议详细设计（AI 编码契约）

| 文档属性 | 内容 |
| --- | --- |
| **文档阶段** | 阶段 6：核心模块与协议详细设计（面向研发与 AI 编码的唯一施工契约） |
| **上游基线** | [01-PRD.md](01-PRD.md) · [02-User-Flow.md](02-User-Flow.md) · [03-Prototype.md](03-Prototype.md) · [04-DESIGN.md](04-DESIGN.md) · [05-Architecture.md](05-Architecture.md) |
| **文档边界** | 本文档**不重复**阶段 5 的技术选型论证（ADR），专注于冻结可直接落地的 **Monorepo 目录与 Crate 边界、密码学派生、云端信令协议、WebRTC/SCTP 线缆格式、Tauri IPC 与二进制视频通路、全量状态机真值表、安全守卫不变量、错误码字典与本地配置 Schema**。后续 AI 或工程师编码严禁脱离本文档自行发明字段名与状态跳转。 |

---

## 1. 全局编码与协议约定

1. **命名与序列化规范**：
   - Rust 内部字段使用 `snake_case`；所有跨边界 JSON（Tauri IPC、WebSocket 信令、本地配置）统一使用 `#[serde(rename_all = "camelCase")]`。
   - 所有时间戳统一为 UTC 毫秒整数（`u64`，`*_ms`）；所有超时与间隔参数显式标注单位（`ms` / `sec`）。
   - 所有二进制线缆协议（Tauri 视频通道、`ctrl-realtime` SCTP 数据通道）统一采用 **Little-Endian（小端序）** 定长帧头 + 紧邻载荷，禁止在高频链路使用 JSON。
2. **单调纪元防串包（Monotonic Epochs，全栈统一 `u32`）**：
   - `stateEpoch: u32`：房间协调状态全局版本号（Durable Object 递增），每次房间级变更 +1。
   - `shareEpoch: u32`：每开启一次新共享或换人共享 +1，用于淘汰迟到的旧画面帧与旧画质指令（与 24 字节视频帧头位宽完全一致）。
   - `controlEpoch: u32`：每次授权生效、暂停、急停、撤销或抢占 +1，用于 `O(1)` 拦截在途旧远控包。
   - `mediaEpoch: u32`：每次 PeerConnection 重协商或 ICE Restart +1，用于隔离过期 SDP/ICE 候选。
3. **单一真相源原则（Single Source of Truth）**：
   - **Rust 原生核心**拥有全部业务状态真相；React + Zustand 仅作为投影视图（接收 `room_state_snapshot` 并发送意图 Command），绝不在前端维护独立的权威状态机。
   - **严禁界面泄露内部术语**：本文档中的 `L1/L2/L3/L3a/L3b`、`epoch`、`ICE` 等代号仅用于代码与协议；映射到前端 UI 的文案必须严格遵守 § 8.2 错误码与中文人话映射表及 [04-DESIGN.md](04-DESIGN.md) 红线。

---

## 2. Monorepo 目录结构与 Crate 依赖约束

### 2.1 仓库物理布局

```text
LightLive-Next/
├── Cargo.toml                      # Rust Workspace 根（统一依赖版本与 release profile）
├── package.json                    # pnpm Workspace 根（前端 + Worker 共用脚本）
├── docs/                           # 01–11 全阶段文档与 design/tokens.css
├── apps/
│   └── desktop/
│       ├── index.html
│       ├── package.json
│       ├── src/                    # React 19 + TS + Zustand + Radix + lucide-react
│       │   ├── styles/             # 直接引入 docs/design/tokens.css
│       │   ├── ipc/                # 强类型 Tauri invoke / Channel / Event 封装
│       │   ├── store/              # Zustand 只读投影 store + 4 级 Esc 栈
│       │   ├── renderer/           # WebCodecs VideoDecoder → <canvas> 与 2s 停滞监测
│       │   ├── views/              # Lobby / RoomWorkbench / FullscreenStage / MiniPill
│       │   └── components/         # 成员卡 / 聊天栏 / Popover / 模态弹窗
│       └── src-tauri/              # 极薄 Tauri v2 壳（窗口、单实例、防休眠、IPC 路由）
│           ├── Cargo.toml
│           ├── tauri.conf.json     # 主窗(1280×800, min 960×640) + 辅助迷你条窗(34px)
│           └── src/
│               ├── main.rs         # 单实例锁 + 窗口恢复 + 关窗全毁清理
│               ├── commands/       # 按领域拆分的 Tauri Command 处理器
│               └── protocols.rs    # 自定义 ll-img:// 内存图片读取协议（零磁盘、零 base64）
├── crates/
│   ├── ll-proto/                   # 纯协议类型、错误码、二进制编解码（零 OS/异步依赖）
│   ├── ll-crypto/                  # Argon2id+HKDF 密钥派生、HMAC 校验、Ed25519 更新验签
│   ├── ll-room/                    # 纯确定性房间状态机、RemoteGuard、聊天 LRU（100% 毫秒级单测）
│   ├── ll-audio/                   # Win WASAPI(排自身环回) / Mac CoreAudio+SCK15.2+、10ms 混音器
│   ├── ll-capture/                 # Win WGC/DXGI / Mac ScreenCaptureKit 采集、缩略图、防套娃检测
│   ├── ll-media/                   # 预编译 libwebrtc 封装、压缩帧旁路、SCTP 4 通道、遥测聚合
│   ├── ll-input/                   # ~400 行 SendInput/CGEventPost 薄封装、相对鼠标、锁屏监听、V3 手柄
│   └── ll-updater/                 # R2 清单拉取、Ed25519+SHA256 校验、流式下载与安装交接
└── workers/
    └── signaling/                  # 唯一云端服务：Cloudflare Workers + Durable Objects Hibernation
        ├── wrangler.toml
        └── src/
            ├── index.ts            # 入口路由、限流、Realtime TURN 短效凭据签发
            ├── room-do.ts          # RoomCoordinatorDO（WS Hibernation 单写协调器）
            └── protocol.ts         # 与 crates/ll-proto 严格镜像的 TS 协议校验
```

### 2.2 Crate 单向无环依赖图

```mermaid
flowchart BT
    proto["ll-proto（纯类型/编解码/错误码）"]
    crypto["ll-crypto（Argon2id/HKDF/Ed25519）"]
    room["ll-room（状态机/RemoteGuard/ChatLRU）"]
    audio["ll-audio（WASAPI/CoreAudio/SCK/混音）"]
    capture["ll-capture（WGC/SCK 采屏与缩略图）"]
    media["ll-media（libwebrtc/SCTP/压缩帧旁路）"]
    input["ll-input（SendInput/CGEvent/锁屏/手柄）"]
    updater["ll-updater（R2/Ed25519/下载安装）"]
    app["apps/desktop/src-tauri（组装中枢）"]

    crypto --> proto
    room --> proto
    audio --> proto
    capture --> proto
    media --> proto
    input --> proto
    updater --> proto
    updater --> crypto

    app --> room
    app --> crypto
    app --> audio
    app --> capture
    app --> media
    app --> input
    app --> updater
```

> **强制解耦红线**：`ll-room` **严禁**依赖 `tokio` 网络、`libwebrtc` 或任何 OS API；所有时间推进通过注入 `now_ms: u64` 与副作用指令 `Vec<RoomEffect>` 驱动，确保 30s 超时、60s 冷却、2s 失联、急停零卡键和 150 MB 聊天淘汰均可在 1 秒内跑完确定性单元测试。

---

## 3. 密码学派生与安全校验契约（`ll-crypto`）

### 3.1 房间密钥派生（原始密钥永不出本机）

| 项目 | 精确规格 |
| --- | --- |
| **原始密钥合法性** | 前端/Rust 均对首尾空白做 `trim()`；UTF-8 字符数 `6..=128`；严格**区分大小写**。留空点击进入房间时生成 `16` 位随机密钥（4 组 4 位：`XXXX-XXXX-XXXX-XXXX`，字符集 `ABCDEFGHJKLMNPQRSTUVWXYZ23456789` 去易混字符 `0/O/1/I`，熵值 `80 bit`）。 |
| **固定域盐值（Salt）** | `b"LightLive-Next:v1:room-kdf"`（同房成员需算出相同 `roomId`，因此采用固定协议域盐 + 高成本 Argon2id 抗离线爆破）。 |
| **主密钥计算（Argon2id）** | `Argon2id(password = raw_key_utf8, salt = DOMAIN_SALT, m_cost = 65536 KiB, t_cost = 3, p_cost = 1, out_len = 32)` → `master_key: [u8; 32]`（在 `spawn_blocking` 线程执行，耗时约 40–80 ms，不阻塞 UI）。 |
| **子密钥展开（HKDF-SHA256）** | 1. `room_id_bytes = HKDF-Expand(master_key, info = b"ll-v1-room-id", len = 32)` → `roomId = base64url_nopad(room_id_bytes)`（43 字符，唯一传给 Cloudflare 信令服务的房间标识）。<br>2. `room_auth_key = HKDF-Expand(master_key, info = b"ll-v1-room-auth", len = 32)`（仅留客户端内存，绝不发给服务端）。 |
| **防信令劫持双向绑定** | 每次 `PeerConnection` 交换 SDP 时，发送端附加 `dtlsProof = HMAC-SHA256(room_auth_key, roomId || selfPeerId || localDtlsFingerprint)`；接收端在执行 `setRemoteDescription` 前必须验签通过，彻底阻断“仅拿到 `roomId` 或信令中间人注入伪造队友 / 窃听媒体”的风险。 |
| **内存零化** | `raw_key`、`master_key`、`room_auth_key` 均使用 `zeroize::Zeroizing` 包装；退出房间或关闭窗口时立即清零内存，**严禁**写入 `settings.json` 或日志。 |

### 3.2 应用内更新 `Ed25519` 清单签名校验（免代码签名兜底防线）

- R2 托管 `https://<r2-domain>/<channel>/latest.json`（`channel ∈ { "stable", "beta" }`）：

```json
{
  "schemaVersion": 1,
  "channel": "stable",
  "version": "1.2.0",
  "publishedAtMs": 1766640000000,
  "notesMd": "### 新增功能\n- ...",
  "assets": {
    "windows-x64": {
      "fileName": "LightLive-1.2.0-Windows-x64-setup.exe",
      "url": "https://<r2-domain>/stable/1.2.0/LightLive-1.2.0-Windows-x64-setup.exe",
      "sizeBytes": 31457280,
      "sha256": "<64-hex-lowercase>"
    },
    "macos-aarch64": {
      "fileName": "LightLive-1.2.0-macOS-arm64.pkg",
      "url": "https://<r2-domain>/stable/1.2.0/LightLive-1.2.0-macOS-arm64.pkg",
      "sizeBytes": 29360128,
      "sha256": "<64-hex-lowercase>"
    }
  },
  "signatureEd25519": "<base64-64bytes>"
}
```

- **验签规则**：客户端内置公钥 `const UPDATE_PUBKEY: [u8; 32]`。验签时移除 `signatureEd25519` 字段，按 JSON 键字典序规范序列化（RFC 8785 JCS）后校验 `Ed25519`。下载完成后强制校验 `actualSize == sizeBytes` 且 `SHA-256(file) == sha256`；且仅允许 `https://`（禁止 HTTP 降级重定向）。

---

## 4. 云端信令与 Durable Object Hibernation 契约（`workers/signaling`）

### 4.1 HTTP 与 WebSocket 端点

| 端点 | 方法 / 协议 | 用途与限制 |
| --- | --- | --- |
| `/v1/health` | `GET` | 存活探测，返回 `{ "ok": true, "protoVersion": 1 }` |
| `/v1/turn-credentials` | `POST` | 请求体 `{ "roomId": "<43-char>" }`；单 IP 限流 10 次/分钟；调用 Cloudflare Realtime TURN API 签发 **TTL = 3600s** 短效 `iceServers` 与 `expiresAtMs`。<br>**长通话自动续签铁律**：客户端在新建 `PeerConnection` 或 ICE Restart 前检查 `now_ms >= expiresAtMs - 300_000`（提前 5 分钟），长挂房每 50 分钟后台静默续签，防止开黑 >1 小时后第 3 人进房或重连报 401。 |
| `/v1/rooms/:roomId/ws` | `GET` (Upgrade WS) | 校验 `roomId` 格式（43 位 base64url）后直转 `env.ROOM_DO.get(idFromName(roomId))` |

### 4.2 Durable Object Hibernation 持久化策略（$0 免费额度核心）

为了在 2–3 人挂机通话期间将 DO 计费压至近乎 0：
1. **自动心跳不唤醒 DO**：构造函数中注册 `ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"))`；客户端每 25s 发送纯文本 `"ping"`，Cloudflare 边缘节点直接回复 `"pong"`，**完全不唤醒 DO 实例**。
2. **每条连接的 Attachment 随连接休眠保存**（`ws.serializeAttachment(att)`）：
   ```ts
   interface PeerAttachment {
     peerId: string;           // 服务端分配的 12 位随机 ID
     resumeToken: string;      // 128-bit 随机令牌（仅存连接 Attachment 与本人内存，不广播给他人）
     avatarSlot: 0 | 1 | 2;    // 固定分配未占用槽位（对齐 04-DESIGN.md 3 组头像色）
     nickname: string;         // 展示名（空则分配「成员 A/B/C」，长度 ≤ 24 字符）
     platform: "windows" | "macos";
     capabilities: PeerCapabilities;
     voiceMuted: boolean;      // 默认 true
     joinedAtMs: number;
   }

   interface PeerCapabilities {
     canShareAudio: boolean;          // Win10 2004+ / macOS 15.2+
     canBeControlledKm: boolean;      // Win / Mac 辅助功能就绪
     canBeControlledGamepad: boolean; // V3: Win + ViGEmBus 就绪
     canDecodeHevc: boolean;
     appVersion: string;
   }
   ```
3. **房间协调权威快照存于 DO SQLite/KV**（键 `"room_state"`），每次变更原子写回；当 `ctx.getWebSockets().length === 0` 时调用 `ctx.storage.deleteAll()` 彻底清空零残留：
   ```ts
   interface RoomCoordSnapshot {
     protoVersion: 1;
     stateEpoch: number;              // 每次房间级状态变更 +1
     coordinatorPeerId: string;       // 最早在线成员；离房时自动顺延下一最早成员
     peers: PeerSummary[];            // 最多 3 人
     share: ShareCoordState;
     control: ControlCoordState;
   }

   interface ShareCoordState {
     status: "idle" | "active";
     shareEpoch: number;
     sharerPeerId: string | null;
     presetId: QualityPresetId;
     sourceKind: "display" | "window" | null;
     sourceDisplayId: string | null;  // 单屏锁定标识（整屏共享时必填）
     displayWidth: number;
     displayHeight: number;
     hasAudio: boolean;
     pendingSwap: {
       swapId: string;
       requesterPeerId: string;
       expiresAtMs: number;           // 30s TTL
       approved: boolean;             // true 表示等待新分享者完成选屏 commit
     } | null;
   }

   interface ControlCoordState {
     status: "none" | "pending" | "active" | "paused";
     controlEpoch: number;
     hostPeerId: string | null;
     controllerPeerId: string | null; // 键鼠互斥唯一控制者
     grantedScope: ControlScopeMask;  // bit0=KM, bit1=GAMEPAD(V3)
     gamepadSlots: Array<{ slot: 1 | 2 | 3 | 4; peerId: string }>; // V3
     pendingRequest: {
       requestId: string;
       requesterPeerId: string;
       targetPeerId: string;
       requestedScope: ControlScopeMask;
       expiresAtMs: number;           // 30s TTL
     } | null;
   }
   ```

### 4.3 信令消息统一信封与完整指令集

所有 JSON 文本帧均包装在 `WsEnvelope` 中：
```ts
type WsEnvelope = {
  v: 1;
  type: string;
  reqId?: string;        // 客户端请求追踪号，用于精准回执
  stateEpoch?: number;   // 写操作可携带期望版本做乐观锁检查
  payload: unknown;
};
```

| 方向 | `type` | 关键 `payload` 字段 | 服务端权威规则 |
| --- | --- | --- | --- |
| C→S | `hello` | `{ nickname, platform, capabilities, resumePeerId?, resumeToken? }` | 人数已达 3 人拒发 `LL_E_ROOM_FULL`；重连携带 `{ resumePeerId, resumeToken }` 且令牌匹配时原地复用槽位并踢掉旧僵死连接；否则分配新 `peerId`、128-bit `resumeToken` 与空闲 `avatarSlot` |
| S→C | `welcome` | `{ selfPeerId, resumeToken, snapshot: RoomCoordSnapshot }` | 立即向新成员下发权威快照与重连令牌，并向其余成员广播 `state_sync` |
| S→C | `state_sync` | `{ snapshot: RoomCoordSnapshot, reason: string }` | 任何成员进出、语音态、共享/换人、远控授权/撤销均递增 `stateEpoch` 并全房广播 |
| C↔S | `rtc_signal` | `{ toPeerId, fromPeerId, mediaEpoch, kind: "offer"\|"answer"\|"ice", data, dtlsProof? }` | 仅点对点转发，服务端不解析内容；`offer`/`answer` 必带 § 3.1 `dtlsProof`，接收端验签不通过立即丢弃 |
| C→S | `voice_state` | `{ muted: boolean, processingDegraded?: string[] }` | 更新发送者 `PeerAttachment.voiceMuted` 并广播 `state_sync` |
| C→S | `share_start` | `{ presetId, sourceKind, sourceDisplayId?, displayWidth, displayHeight, hasAudio }` | 仅 `share.status === "idle"` 时允许；递增 `shareEpoch` 并置 `active` |
| C→S | `share_source_change` | `{ sourceKind, sourceDisplayId?, displayWidth, displayHeight, hasAudio }` | 仅当前 `sharerPeerId` 可调；若存在活跃远控，服务端先原子置 `control.status="none"`、`controlEpoch++` |
| C→S | `share_stop` | `{ shareEpoch, reason: "user"\|"source_closed"\|"host_lock_sleep" }` | 若存在活跃远控先原子撤销（`controlEpoch++`），随后置 `share.status="idle"` |
| C→S | `share_swap_req` | `{ targetShareEpoch }` | 仅在 `share.status === "active"` 且无 `pendingSwap` 时生效；设置 `expiresAtMs = now + 30_000` 并通知当前分享者 |
| C→S | `share_swap_decide` | `{ swapId, decision: "approve"\|"reject" }` | 仅当前分享者可调；`approve` 标记 `pendingSwap.approved = true` 通知申请人选屏（**旧共享暂不断**） |
| C→S | `share_swap_commit` | `{ swapId, presetId, sourceKind, sourceDisplayId?, displayWidth, displayHeight, hasAudio }` | 新分享者选屏确认后调用：原子撤销旧远控（若有）+ 切出新 `sharerPeerId` + `shareEpoch++` |
| C→S | `share_swap_cancel` | `{ swapId }` | 申请人取消选屏时调用：清除 `pendingSwap`，原分享者与原画面 **0 中断** |
| C→S | `share_takeover_coord` | `{ reason: "orphan_recovery" }` | 当检测到 `sharerPeerId` 已离线或超时僵死时，允许在线成员强制清理旧共享位回退 `idle` |
| C→S | `ctrl_req` | `{ targetPeerId, requestedScope }` | 校验：`share.status==="active"` 时 `targetPeerId` 必须等于 `sharerPeerId`（防 3 人冲突）、校验目标未在 `hostBlockedRequesters` 中且不在 60s 冷却内；设 30s TTL |
| C→S | `ctrl_cancel` | `{ requestId }` | 仅 `requesterPeerId` 可调；立即清除 `pendingRequest` 并通知目标关闭审批弹窗 |
| C→S | `ctrl_decide` | `{ requestId, decision: "approve"\|"downgrade_share_only"\|"reject", grantedScope, sharePayload?, blockFuture? }` | **服务端硬校验** `(grantedScope & ~requestedScope) === 0`（严禁提权）；若 `blockFuture=true` 将申请人写入本场 DO `hostBlockedRequesters`（后续直接拒发 `LL_E_CTRL_BLOCKED_BY_HOST`，离房自动销毁）；若为 L1→L3 直达且 `approve`/`downgrade_share_only`，必须同时携带 `sharePayload` 原子激活共享；键鼠含新控制者时自动抢占旧控制者并 `controlEpoch++` |
| C→S | `ctrl_grant_direct` | `{ controllerPeerId, grantedScope }` | 仅当前 `sharerPeerId`（L2）可调；整屏校验通过后直接生效 `controlEpoch++` |
| C→S | `ctrl_pause` / `ctrl_resume` | `{ controlEpoch }` | **仅 `hostPeerId` 可调用**；控制方调用直接拒绝 `LL_E_CTRL_HOST_ONLY` |
| C→S | `ctrl_revoke` | `{ controlEpoch, reason, nextLevel: "L2"\|"L1" }` | 双方均可发起撤销（仅被控方或共享结束可置 `nextLevel="L1"`）；原子 `controlEpoch++` |

> **DO 定时器与断网僵死连接兜底**：
> 1. 每次写入 `pendingSwap` 或 `pendingRequest` 时同步调用 `ctx.storage.setAlarm(expiresAtMs)`；DO 即使休眠也会在 30 秒到期时被精准唤醒并清理过期申请、广播 `state_sync`。
> 2. 若分享者因 Wi-Fi 骤断未发出 TCP FIN（导致 DO 尚未收到 `webSocketClose`）：当该成员重连并携带合法 `{ resumePeerId, resumeToken }` 时，DO 验明正身后立即踢掉其旧僵死 WebSocket；若该成员彻底失联，观看端通过 `libwebrtc` ICE 断开监测（约 5s）发现失联后，可触发 `share_takeover_coord` 唤醒 DO 核查并清理幽灵共享位。

---

## 5. `libwebrtc` 媒体轨道与 SCTP 数据通道协议（`ll-media` + `ll-proto`）

### 5.1 Full-Mesh 建连与 Glare 仲裁

- 房间内最多 3 人（每人维护 **1–2 条** `PeerConnection`）。
- **Polite Peer 规则**：每对成员按字典序比较 `peerId`；`selfPeerId < remotePeerId` 的一方作为 **Offerer / Impolite** 发起初次 Offer，另一方作为 **Polite** 处理冲突回滚（完美协商 Perfect Negotiation，零 Offer 碰撞死锁）。

### 5.2 6 档画质预设与轨道精确参数

| `presetId` | UI 显示名 | 目标分辨率 | 目标帧率 | `maxBitrateKbps` | `minBitrateKbps` | `degradationPreference` |
| --- | --- | --- | --- | --- | --- | --- |
| `office_1080p30` | 普通屏幕 · 1080p30（默认） | `1920×1080` | `30` | `6000` | `800` | `MaintainResolution` |
| `game_720p60` | 游戏流畅 · 720p60 | `1280×720` | `60` | `4500` | `1000` | `MaintainFramerate` |
| `game_1080p60` | 游戏低延迟 · 1080p60 | `1920×1080` | `60` | `8000` | `1500` | `MaintainFramerate` |
| `high_1440p60` | 高画质 · 1440p60 | `2560×1440` | `60` | `10000` | `2000` | `MaintainFramerate` |
| `ultra_4k60` | 超清 · 4K60 | `3840×2160` | `60` | `12000` | `2500` | `MaintainFramerateAndResolution` |
| `saver_720p30` | 弱网省流 · 720p30 | `1280×720` | `30` | `1200` | `350` | `Balanced` |

- **macOS / Windows 的超清原生尺寸**：`ultra_4k60` 保持屏幕原始宽高比，若实际 backing pixels 总数不超过 `3840×2160`、单轴不超过 `3840` 且编码尺寸向下对齐为偶数，则保留原生尺寸（例如 `3456×2234`）。超过任一上限仍按标准 4K 框等比缩小，不会上采样，也不是 5K/6K 预设。其他采集预设维持标准尺寸框；实际发送画质仍受接收者预设以及网络/编码器限制。 超清档优先保留原生尺寸和 60 FPS 目标：仍遵守码率上限及 WebRTC 拥塞控制，网络或编码器不足时可能丢帧或提高压缩率，不保证始终满帧或清晰无损；接收端更低的预设和明确的带宽限制优先。

- **固定媒体轨道 `mid` 规划**：
  - `voice`：Opus 48kHz 单声道，目标参考 `48 kbps`（实际 Opus VBR 按内容和网络变化，不强制固定码率），协商 `inbandfec=1`。显式 WebRTC APM 在本机每个麦克风 10ms PCM 帧处理 AEC3 / NS / AGC2，并以实际原生播放混音作为 reverse reference；在设备真实声学延迟未测得时使用 AEC3 内部估计，不以 RTT 代替。共享声音独立轨道不经过麦克风 APM，设备切换/静音/离房重置处理状态。Mac 本机语音 I/O 走 AVAudioEngine，Windows 走 WinMM waveIn/waveOut；WASAPI Process Loopback 用于共享声音。
  - `share-audio`：Opus 48kHz 立体声、`128 kbps`、关闭 DTX、禁用语音侧 AGC/NS（保游戏/音乐原声保真）。
  - `screen`：优先硬件 H.264（Constrained Baseline / High 无 B 帧），双方均 `canDecodeHevc=true` 且选择 `high_1440p60` / `ultra_4k60` 时允许协商 HEVC；SDP 强制注入 RTP 扩展 `http://www.webrtc.org/experiments/rtp-hdrext/playout-delay` 且每帧附带 `min=0, max=0`。
- **多观看者独立画质与公平预算（M5）**：
  - 观看者通过 `ctrl-reliable` 发送 `{ t: "viewerQualityPref", shareEpoch, maxPresetId }`；分享者仅调整对应观看者 `PeerConnection` 的 `RtpSender` 编码参数（`maxBitrate`、`maxFramerate`、`scaleResolutionDownBy`）。
  - 当 2 位观看者总请求码率超过估算可用上行时，按各路 `minBitrateKbps` 兜底后再均分剩余上行带宽（与加入顺序无关）。

### 5.3 4 条 SCTP DataChannel 线缆规范

所有通道均由 `selfPeerId < remotePeerId` 一方预创建（或按需 `negotiated: true` 固定 `id` 零握手延迟）：

| `id` | `label` | `ordered` | `maxRetransmits` | 用途与单包上限 |
| --- | --- | --- | --- | --- |
| `0` | `chat` | `true` | `None`（可靠） | 房间临时文字与图片分片；单分片 ≤ `16 KiB` |
| `1` | `ctrl-reliable` | `true` | `None`（可靠） | 远控按键/点击/滚轮/IME、聚焦状态、观看端画质偏好、延迟探测控制 |
| `2` | `ctrl-realtime` | `false` | `Some(0)`（不可靠） | 120–250Hz 绝对/相对鼠标移动、250ms 远控心跳、`V3` 手柄摇杆（纯二进制 ≤ 32B） |
| `3` | `file` | `true` | `None`（可靠） | `[V3]` 双方显式开启后的非图片小文件互传（≤ 10 MiB，16 KiB 分片） |

#### 5.3.1 `chat` 通道消息协议（文字 + 分片图片 + 送达确认）

- **文本消息（JSON）**：
  ```json
  { "t": "text", "msgId": "uuid-v7", "sentAtMs": 1766640001234, "body": "文本≤2000字符" }
  ```
- **图片分片传输（最大 `10,485,760` 字节，仅允许 `image/png | image/jpeg | image/webp | image/gif`）**：
  1. `img_meta`（JSON）：`{ "t": "imgMeta", "msgId": "uuid-v7", "sentAtMs": ..., "mime": "image/png", "byteLen": 812345, "width": 1920, "height": 1080, "chunkCount": 50, "sha256": "<hex>" }`
  2. `img_chunk`（二进制帧）：`[0x49u8 ('I')] [msgId_16B] [chunkIdx: u16 LE] [chunkBytes...]`（`msgId_16B` 为 RFC 9562 Big-Endian 16 字节原始 UUID v7；每片 ≤ 16 KiB）
  3. **防残留泄漏与优雅降级**：接收端单队友最多允许 **3 张并发在途重组**，超过 **30s** 未收齐自动丢弃回收；收齐 `chunkCount` 片后核对 `byteLen` 与 `sha256`，校验通过生成最大边 `480px` 缩略图并写入内存 `ChatStore`。当总原图+缩略图内存超 `150 MiB` 时，按最旧消息淘汰原图并将 `ChatMsgMeta.fullAvailable` 置为 `false`；用户点击已淘汰原图消息的大图预览时，`/full` 端点自动回退返回 `/thumb` 并轻提示「原图已为节省内存自动释放，当前展示缩略图」，绝不 404 裂图。
- **送达回执、幂等去重与单人态规则**：
  - 接收端收到 `text` 或 `imgMeta` 后，必须按 `msgId` 做**幂等去重**（已存在直接回 `ack` 不重复入列表），完成后返回 `{ "t": "ack", "msgId": "uuid-v7", "ok": true }`。
  - 发送端为每条消息维护 `pendingPeers: HashSet<PeerId>`；5s 内未收到全部目标成员 `ack` 时，将未确认子集记为 `failedPeers` 并在消息旁标红，点击「重试」仅向 `failedPeers` 补发。
  - 房内仅自己 1 人（单人等待态）时，聊天输入区保持只读提示「等待好友加入后即可发消息」，避免用户误以为消息会留给晚入成员（符合 PRD 中途入房不回溯历史规则）。

#### 5.3.2 `ctrl-reliable` 通道消息协议（JSON）

所有远控输入消息均携带 `controlEpoch: number` 与递增 `seq: number`：
```ts
type CtrlReliableMsg =
  | { t: "key"; controlEpoch: number; seq: number; down: boolean; code: string; repeat: boolean; smartCrossOsMap: boolean }
  | { t: "mouseBtn"; controlEpoch: number; seq: number; down: boolean; button: "left"|"right"|"middle"|"x1"|"x2"; xNorm: number; yNorm: number }
  | { t: "wheel"; controlEpoch: number; seq: number; dx: number; dy: number; xNorm: number; yNorm: number }
  | { t: "imeCommit"; controlEpoch: number; seq: number; text: string } // 限 ≤ 512 字节 UTF-8
  | { t: "focusState"; controlEpoch: number; focused: boolean; relativeMouse: boolean }
  | { t: "viewerQualityPref"; shareEpoch: number; maxPresetId: QualityPresetId };
```
- **点击/滚轮原子移位规则**：被控端收到 `mouseBtn` 或 `wheel` 时，**必须先将 `(xNorm, yNorm)` 钳制并移位至目标坐标**（防止 `ctrl-realtime` 上最近一次 `ABS_MOVE` 丢包导致点偏），再执行按键/滚轮注入。
- **Win ↔ Mac 跨系统修饰键规则**：当控制端与被控端操作系统不同时，**办公绝对鼠标模式**默认 `smartCrossOsMap = true`（将 Mac `MetaLeft/Right` 映射为 Win `ControlLeft/Right`，反向同理，避免按 `Cmd+C` 弹出 Windows 开始菜单，控制栏允许用户手动关闭）；切入**游戏相对鼠标锁**时强制 `smartCrossOsMap = false`（原始物理 Scancode 直通）。

#### 5.3.3 `ctrl-realtime` 通道二进制协议（Little-Endian，零分配）

通用 10 字节帧头：
```text
Offset  Size  Type   Field
0       1     u8     msg_type   (0x01=AbsMove, 0x02=RelDelta, 0x03=Ping, 0x04=Pong, 0x05=Gamepad[V3])
1       1     u8     flags      (bit0=relative_active)
2       4     u32    control_epoch
6       4     u32    seq        (按 msg_type、手柄按 slot 独立递增，初始 last_seq=None；严禁跨类型共用 seq)
```

| `msg_type` | 载荷布局（紧接偏移 10） | 总长度 | 业务规则 |
| --- | --- | --- | --- |
| `0x01` `ABS_MOVE` | `x_u16: u16` (`0..=65535`), `y_u16: u16` (`0..=65535`) | `14 B` | 映射到锁定显示器 `DisplayBounds`，黑边越界坐标在发送端即拒发；独立 `last_seq` 过滤乱序旧包 |
| `0x02` `REL_DELTA` | `dx: i16`, `dy: i16` | `14 B` | 仅游戏鼠标锁激活时发送，原样注入相对位移（不含系统加速）；独立 `last_seq` |
| `0x03` `PING` / `0x04` `PONG` | `sent_ts_ms: u32` | `14 B` | 独立 `last_seq` 绝不被高频鼠标包误丢；L3a/L3b 期间每 **250 ms** 发一次 `PING`。**看门狗喂狗规则**：任意通过 `control_epoch` 校验的有效输入包（移动/点击/按键/手柄/`PING`）均刷新 `last_heartbeat_ms`，连续 ≥ 2,000 ms 无任何有效活跃包立即撤权释键 |
| `0x05` `GAMEPAD` `[V3]` | `slot: u8`, `buttons: u16`, `lx: i16`, `ly: i16`, `rx: i16`, `ry: i16`, `lt: u8`, `rt: u8` | `21 B` | 按 `slot` 维护独立 `last_seq`；含发送端死区过滤；250 ms 未收新帧自动摇杆/扳机归中，500 ms 释放按键 |

---

## 6. Tauri v2 IPC 与二进制视频渲染通路契约

### 6.1 推送频率、单向状态快照与 `AppUiSnapshot` 精确契约

- **状态快照事件（低频事件驱动）**：Rust 每次状态机变迁后发射 `event: "ll://state_snapshot"`，载荷为完整序列化 `AppUiSnapshot`（体积 < 4 KB），Zustand 原子替换，彻底消除多事件竞态错乱：
  ```ts
  interface AppUiSnapshot {
    phase: "lobby" | "connecting" | "active" | "reconnecting";
    selfPeerId: string | null;
    roomKeyMasked: string | null;       // 如 "••••-••••"；永不含明文
    canRevealKey: boolean;              // 共享/远控期间恒为 false；变为 false 时前端须立刻清空已展开明文
    imgBaseUrl: string | null;          // 平台适配根路径：Win "http://ll-img.localhost/<nonce>" / Mac "ll-img://localhost/<nonce>"
    coord: RoomCoordSnapshot | null;    // 权威房间协调态
    localVoice: {
      muted: boolean;
      micPerm: "unknown" | "granted" | "denied" | "permanently_denied";
      processingDegraded: string[];
      peerVolumes: Record<string, number>;   // 0.0–2.0（单次房间内存态，退房重置 1.0）
      peerMuted: Record<string, boolean>;
      sendShareGain: number;                 // 0.0–1.0（本场换源/重开保留，退房重置 1.0）
      recvShareGain: number;                 // 0.0–1.0
    };
    localShare: {
      hideLocalMirror: boolean;
      viewerMaxPreset: QualityPresetId | null;
      coordAnomaly: boolean;
    };
    localControl: {
      viewMode: "none" | "requesting" | "incoming_approval" | "l3a_standby" | "l3b_active" | "host_active" | "host_paused";
      relativeMouseLocked: boolean;
      smartCrossOsMap: boolean;
      emergencyStillSharingBanner: boolean;  // 急停后强制展示红色防呆横幅，不可自动隐藏
      miniPillVisible: boolean;
    };
    chat: {
      canSend: boolean;                      // 在线且 peerCount >= 2 时为 true
      messages: Array<{
        msgId: string;
        senderPeerId: string;
        sentAtMs: number;
        kind: "text" | "image";
        text?: string;
        image?: { width: number; height: number; fullAvailable: boolean }; // 引用 `${imgBaseUrl}/${msgId}/thumb|full`
        status: "sending" | "sent" | "failed";
      }>;                                    // 仅元数据（≤200 条）
    };
    updater: {
      status: "idle" | "unconfigured" | "checking" | "available" | "downloading" | "ready" | "error";
      latestVersion?: string;
      downloadPct?: number;
      errorCode?: string;
    };
  }
  ```
- **高频节流事件**：
  - `event: "ll://audio_levels"`：**≤ 15 Hz**（每 66 ms），仅含 `{ selfRms: number, selfSpeaking: boolean, peerSpeaking: Record<PeerId, boolean> }`，驱动头像说话环与本人麦克风收音脉冲环。
  - `event: "ll://media_stats"`：**1 Hz**，仅在共享态或诊断弹窗打开时推送 `{ connectionType: "direct"|"relay", rttMs, lossPct, width, height, fps, bitrateKbps, qualityState: "stable"|"degraded"|"recovered" }`。
- **内存图片读取协议（零 Base64、零写盘、跨 WebView 零 404）**：
  - Tauri 注册自定义协议 `ll-img`；每次进房随机生成 128-bit `<session_nonce>`，退房立即轮换失效，彻底阻断跨会话引用；
  - **禁止前端硬编码 `ll-img://localhost/...`**（Windows WebView2 默认将自定义协议映射到 `http://ll-img.localhost/...`），必须严格拼接 Rust 下发的 `snapshot.imgBaseUrl`：`src={`${imgBaseUrl}/${msgId}/thumb`}` 与大图 `/full`。

### 6.2 压缩视频帧二进制 Channel 契约（WebCodecs `<canvas>` 硬解）

前端挂载 `<canvas>` 后调用 `video_attach_channel(onFrame: Channel<Uint8Array>)`，Rust 侧从 `libwebrtc` 解码前旁路拿到压缩帧（4K60 满码率 **≤ 1.5 MB/s**）并组装 **24 字节小端序帧头 + 原始 NAL 载荷** 推送：

```text
Offset  Size  Type   Field
0       2     u16    magic         (固定 0x4C4C "LL")
2       1     u8     codec         (1 = H.264 Annex-B, 2 = HEVC Annex-B)
3       1     u8     flags         (bit0 = is_keyframe, bit1 = config_reset)
4       4     u32    share_epoch   (帧所属共享纪元，旧纪元帧前端直接丢弃)
8       2     u16    width         (画面物理宽)
10      2     u16    height        (画面物理高)
12      8     u64    timestamp_us  (单调微秒时间戳)
20      4     u32    payload_len   (压缩字节长度)
24      N     u8[]   payload       (Annex-B 字节流，每个关键帧前必须内联 SPS/PPS/VPS)
```

**WebView `WebCodecs VideoDecoder` 渲染铁律**：
1. **统一 Annex-B + 动态解析 RFC 6381 `codec` 字符串（规避 4K 报错与中途黑屏）**：
   - Rust 侧统一输出 **Annex-B（`00 00 00 01` 起始码，且每个 IDR 关键帧前必带内联 SPS/PPS/VPS）**，前端 `VideoDecoder.configure()` **不传 `description` 字段**，确保 Windows `WebView2` 与 macOS `WKWebView` 行为一致；同时开启 `hardwareAcceleration: "prefer-hardware"` 与 `optimizeForLatency: true`。
   - 前端收到关键帧时，从 Annex-B 的 SPS NAL 前 3 字节解析精确 `avc1.PPCCLL`（如 4K60 High L5.1 → `avc1.640033`；HEVC 解析 profile/tier/level 为 `hvc1.*`）；每当 `flags.config_reset == 1`、`(width, height)` 变化或解析出的 `codec` 字符串变化时，**先重新调用 `decoder.configure(...)` 并同步调整 `<canvas>` 分辨率，再喂入该关键帧**。
2. 初始化或 `share_epoch` 变更时，处于 `awaitingKeyframe = true`，丢弃一切非关键帧直到收到首个 `is_keyframe = 1`。
3. **背压防累积延迟**：若 `decoder.decodeQueueSize > 2`，立即丢弃队列外非关键帧并调用 `video_request_keyframe(shareEpoch)` 触发发送端 PLI/FIR 关键帧，绝不允许解码队列积压抬高延迟。
4. **零泄漏上屏**：`output(frame)` 回调中通过 `ctx.drawImage(frame, 0, 0)` 绘制到匹配分辨率的 `<canvas>` 后，必须在 `finally` 块中立刻调用 `frame.close()` 归还 GPU 纹理。
5. **2 秒防盲操停滞检测**：渲染器维护 `lastDecodedFrameAtMs`；处于 L3b 聚焦控制态时，若连续 **2,000 ms** 无新帧上屏，立即调用 `ctrl_report_decoder_stall()`，强制退回 L3a（释放聚焦与鼠标锁）并给出提示，画面恢复后**绝不自动接管**。

### 6.3 完整 Tauri Command 清单

| 领域 | Command 名称 | 入参（camelCase） | 返回值 / 说明 |
| --- | --- | --- | --- |
| **引导与设置** | `app_get_bootstrap` | 无 | `{ version, platform, osVersion, settings, permissions, uiSnapshot }` |
| | `settings_update` | `Partial<LocalSettings>` | 校验并原子写回 `settings.json`（先写 `.tmp` 再 rename） |
| | `window_set_fullscreen` | `{ enabled: boolean }` | 仅铺满轻播所在当前显示器（双屏不占副屏） |
| **房间与密钥** | `room_generate_key` | 无 | `string`（16 位随机密钥 `XXXX-XXXX-XXXX-XXXX`） |
| | `room_join` | `{ rawKey, nickname? }` | 校验长度 ≥ 6 → Argon2id 派生 → 拉 TURN → 连 WSS |
| | `room_cancel_join` | 无 | 取消连接中状态，清零临时密钥并返回大厅 |
| | `room_leave` | `{ keepKey: boolean }` | 先撤远控释键 → 停共享 → 断语音 → 清聊天 → 释防休眠；`keepKey=true` 仅回传大厅表单内存态 |
| | `room_reset_reconnect` | 无 | 清异常媒体/ICE 缓存并用原内存密钥重连（强制闭麦、不恢复共享/远控） |
| | `room_reveal_key` | 无 | 共享/远控态返回 `LL_E_KEY_HIDDEN_IN_SHARE`；否则返回明文并启 10s 自动隐藏（10s 内若开启共享或批准远控，`canRevealKey` 置 `false` 前端立即清空明文） |
| **音频控制** | `audio_set_muted` | `{ muted: boolean }` | 首次开麦触发权限检查；断网重连期间置 `true` 持久化锁定闭麦 |
| | `audio_list_devices` | 无 | `{ inputs, outputs, macApps?, permState }` |
| | `audio_set_devices` | `{ inputId?, outputId?, macAppPid? }` | 输出切换失败保留原设备并返回错误码 |
| | `audio_set_gains` | `{ peerVolumes?, peerMuted?, sendShareGain?, recvShareGain? }` | 成员音量 `0.0..=2.0`（0%–200%）、共享音量 `0.0..=1.0`；**仅存单次房间内存态**（本场换源/重开共享保留，退出房间重置 1.0，不写入 `settings.json`） |
| **临时聊天** | `chat_send_text` | `{ text: string }` | 校验 `1..=2000` 字符与在线态，返回 `msgId` |
| | `chat_send_image` | `{ filePath?: string, bytes?: Uint8Array, mime: string }` | 校验 ≤ 10 MiB 及合法 MIME，异步分片发送 |
| | `chat_retry_or_delete` | `{ msgId: string, action: "retry"\|"delete" }` | 仅允许操作本机发送失败消息 |
| | `chat_save_image` | `{ msgId: string }` | 弹系统原生保存框写入用户选定路径 |
| **屏幕共享** | `share_list_sources` | 无 | 返回显示器列表（含 `displayId`, `isPrimary`, `rect`, `scaleFactor`, `thumbDataUrl`）与窗口列表 |
| | `share_start` | `{ presetId, sourceKind, sourceId, withAudio, macAppPid? }` | 开启采集 + 共享；若整屏且本机窗在该屏上自动标记 `hideLocalMirror = true` |
| | `share_switch_source` | `{ sourceKind, sourceId, withAudio }` | 若在 L3 先同步撤销远控并释键；取消选屏不影响原流 |
| | `share_stop` | 无 | 若在 L3 先撤远控释键，随后停采集退回 L1 |
| | `share_swap_request` / `share_swap_decide` / `share_swap_commit` / `share_swap_cancel` | 对应信令参数 | 原子换人共享 2 阶段闭环 |
| | `share_takeover_coord` | 无 | 协调异常时恢复空闲共享位 |
| | `share_set_viewer_preset` | `{ maxPresetId }` | 通知分享者仅调低/恢复本观看者一路码率 |
| | `video_attach_channel` / `video_request_keyframe` | `Channel` / `{ shareEpoch }` | 绑定压缩帧通道与 PLI 关键帧请求 |
| **安全远控** | `ctrl_request` / `ctrl_cancel` | `{ targetPeerId, requestedScope }` / `{ requestId }` | 发起申请（校验 60s 冷却、免打扰、3 人单路冲突、平台能力）或在 30s 等待内主动取消 |
| | `ctrl_decide` | `{ requestId, decision, grantedScope, displayId?, blockFuture? }` | 含键鼠时强制校验整屏 + 全局急停热键注册（Fail-Closed） |
| | `ctrl_grant_direct` | `{ controllerPeerId, grantedScope, displayId? }` | 分享者 L2 主动授权 |
| | `ctrl_set_focus` | `{ focused: boolean, relativeMouse: boolean, smartCrossOsMap?: boolean }` | 切换 L3a ↔ L3b；`relativeMouse=true` 调用原生 `set_cursor_grab` + Raw Delta 并强制关闭修饰键改写 |
| | `ctrl_pause` / `ctrl_resume` | 无 | 仅被控方有效；暂停立刻释键并拒收输入 |
| | `ctrl_revoke_only` | 无 | 双方可调：仅撤控释键回退 L2（保留画面） |
| | `ctrl_stop_all` | 无 | 被控方可调：撤控释键 + 停共享一步回退 L1 |
| | `ctrl_dismiss_emergency_banner` | 无 | 用户在急停防呆红条主动点击「保持共享画面」后清零 `emergencyStillSharingBanner`（严禁前端定时自动隐藏） |
| | `ctrl_report_decoder_stall` | `{ stalledMs: number }` | 连续 2s 解码停滞自动退回 L3a（注：34px 胶囊 `pill_rect` 由 `src-tauri` 原生窗口事件直报 `RemoteGuard`，不走前端 IPC） |
| **排障与更新** | `diag_export_sanitized` | `{ mode: "clipboard"\|"saveFile" }` | 生成强脱敏 JSON 报告 |
| | `perm_check_all` / `perm_open_settings` | `{ kind: "mic"\|"screen"\|"accessibility" }` | 权限状态自检与一键直达系统隐私页 |
| | `perm_request_screen` | 无 | macOS 仅用户主动点击时申请系统录屏权限；返回当前进程重新检测的结果，不开始采集或共享；已授权不重复请求 |
| | `updater_check` / `updater_download` / `updater_cancel` / `updater_install` | 渠道 / 版本参数 | 执行 `Ed25519 + SHA-256` 校验与安全升级（`skip`/`snooze` 写入 `settings_update`） |

---

## 7. 核心状态机真值表与 `RemoteGuard` 不变量（`ll-room`）

### 7.1 房间与能力分层核心跳转真值表

| 当前主态 | 触发事件 | 前置条件 | 原子副作用（顺序不可颠倒） | 目标状态 |
| --- | --- | --- | --- | --- |
| `Lobby` | 点击「进入房间」 | `len(key) == 0 \|\| len(key) >= 6` | 生成/派生密钥 → 拉 TURN → 连 WSS | `Connecting` |
| `Connecting` | 收到 `welcome` | — | 启语音接收（默认闭麦）、开聊天通道、1 人显等待引导 | `Active(L1)` |
| `Active(L1)` | 开麦 / 闭麦（`M`） | 非远控 L3b 聚焦态 | 开麦按需申权限；激活/释放防休眠 | `Active(L1)` |
| `Active(L1)` | 分享者确认选屏 | `share == idle` | 启动采屏与视频轨、激活防休眠、禁止展开密钥明文 | `Active(L2)` |
| `Active(L1)` | 成员申请远控并获被控方批准（整屏） | 热键注册成功 & 整屏确认 | 原子启动共享 + `controlEpoch++` + 启两段式看门狗（5s 宽限→2s 硬看门狗）+ 锁单屏 | `Active(L3a)` |
| `Active(L1)` | 成员申请远控，被控方降权为仅观看 | 选屏确认 | 仅启动共享，不开启输入权限 | `Active(L2)` |
| `Active(L2)` | 分享者主动授权 / 批准远控申请 | 热键注册成功 & 整屏确认（仅手柄免整屏） | `controlEpoch++` + 启两段式看门狗（5s 宽限→2s 硬看门狗）+ 锁单屏（若含键鼠） | `Active(L3a)` |
| `Active(L2)` | 分享者切换共享画面 | 用户确认新源 | 无缝替换采集源；取消选屏则保持原流不变 | `Active(L2)` |
| `Active(L2)` | 批准「换我共享屏幕」且新人确认选屏 | `pendingSwap.approved` | 停旧流 → 启新流（观看者全屏内无缝过渡不踢出） | `Active(L2)` |
| `Active(L2)` | 分享者点「停止共享」/ 断网 / 锁屏 | — | 停采集 → 释放防休眠 → 观看者自动退出沉浸全屏 | `Active(L1)` |
| `Active(L3a)` | 控制方主动点击视频画面 | 未处于暂停态 | 屏蔽本机 `M`/`F`、按需锁相对鼠标、屏蔽全屏底条移鼠唤出 | `Active(L3b)` |
| `Active(L3b)` | 控制方窗口失焦 / 按 `Esc` / 2s 解码停滞 | — | 释放相对鼠标、通知被控端释键、恢复本机快捷键（全屏下留全屏） | `Active(L3a)` |
| `Active(L3a/b)` | 被控方点击「暂停操作」 | 仅被控方本机 | `controlEpoch++` → 精准释放 `PressedStateTracker` → 丢弃后续输入 | `Active(L3Paused)` |
| `Active(L3Paused)` | 被控方点击「恢复操作」 | 仅被控方本机 | `controlEpoch++` → 重置看门狗（`activated_at_ms = now_ms`, `first_heartbeat_seen = false`, `last_heartbeat_ms = now_ms`）→ 通知控制方回到待聚焦（不自动恢复聚焦） | `Active(L3a)` |
| `Active(L3*)` | **全局急停热键**（`Ctrl+Alt/Opt+Shift+F10`） | 任何窗口/全屏前台 | `controlEpoch++` → **≤20ms 释键** → 隐藏 34px 胶囊 → **显示不可自动隐藏的红色防呆条“当前仍在共享屏幕”+ 一键停共享** | `Active(L2)` |
| `Active(L3*)` | 仅结束控制 / 收回控制权 / **控制方失联 ≥ 2s** | — | `controlEpoch++` → 零卡键释放 → 隐藏胶囊 → 保留画面与语音 | `Active(L2)` |
| `Active(L3*)` | 分享者切换画面 / 同意换他人共享 | 选新源前或 commit 前 | 先 `controlEpoch++` 撤控释键 → 再执行换源或换人 | `Active(L2)` |
| `Active(L3*)` | 点「停止共享」/ **被控端锁屏或休眠** | — | 先 `controlEpoch++` 撤控释键 → 立即停共享画面与共享音 | `Active(L1)` |
| `Active(*)` | 短时断网进入重连 | — | 保留聊天内存不清空、禁发新消息；记录重连期手动闭麦；若在 L3 立刻硬撤控 | `Reconnecting` → `Active(L1/L2)`（**永不自动恢复 L3**） |
| `Active(*)` | 点击「退出房间」或关闭窗口 | — | 撤远控释键 → 停共享 → 断连接 → 清空聊天与密钥内存 → 释防休眠 → 退出 | `Lobby` / 进程终止 |

### 7.2 `RemoteGuard` 7 条硬安全不变量（单测必过）

```rust
pub struct RemoteGuardState {
    pub control_epoch: u32,
    pub host_hotkey_registered: bool,
    pub status: GuardStatus,             // Idle | Active | Paused
    pub granted_scope: ControlScopeMask, // bit0: KM, bit1: Gamepad
    pub locked_display: Option<DisplayBounds>, // Win: WinVirtualPx | Mac: MacGlobalPt
    pub pill_rect: Option<DisplayBounds>,      // 由 src-tauri 辅助窗原生事件直接写入（同坐标系，不经 WebView）
    pub activated_at_ms: u64,                  // 本纪元进入 Active 时刻（首包前享 5,000 ms 建联宽限）
    pub first_heartbeat_seen: bool,            // 收到首包后切为严格 2,000 ms 硬看门狗
    pub last_heartbeat_ms: u64,                // 任意有效输入包均可刷新
    pub pressed: PressedStateTracker,          // 仅追踪远端按下的物理键位与鼠标键
    pub cooldowns: HashMap<PeerId, u64>,       // 拒绝后 60,000 ms 同人冷却
    pub blocked_peers: HashSet<PeerId>,        // 「本次入房不再接收申请」
}
```

1. **Fail-Closed**：`host_hotkey_registered == false` 时，任何进入 `Active` 的转换必须返回 `LL_E_CTRL_HOTKEY_CONFLICT`。
2. **绝不提权**：`granted_scope & !requested_scope == 0`；含键鼠时 `locked_display.is_some()` 必为真。
3. **纪元栅栏**：任何注入事件 `event.control_epoch != state.control_epoch` 或 `state.status != Active` 时 `O(1)` 静默丢弃。
4. **单屏跨平台坐标钳制（严防多屏负坐标与 macOS Retina 2x 偏移）**：
   - `locked_display` 按平台保存权威坐标系（`DisplayBounds { x, y, width, height, coord_space }`）：
     - **Windows（`win_virtual_px` 物理像素）**：先钳制到目标显示器 `[left, right - 1] × [top, bottom - 1]`，再按整个虚拟桌面包围盒 `(SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN)` 归一化为 `0..=65535` 传给 `SendInput(MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)`，正确支持左侧/上方负坐标副屏与混合 DPI。
     - **macOS（`mac_global_pt` 全局逻辑点）**：直接按 `CGDisplayBounds(displayId)` 的全局逻辑点边界线性映射并钳制后传给 `CGEventCreateMouseEvent`（绝不使用 2x Retina 物理像素），彻底避免双屏坐标飘移与越界点击副屏。
5. **34px 置顶胶囊免疫远端点击与防孤立松键**：`pill_rect` 由 `src-tauri` 原生窗口事件按与 `locked_display` 完全一致的坐标系直接写入；当 `pill_rect` 存在时，取向外扩边 `4px` 的防护矩形 `guard_pill = pill_rect.inflate(4)`。若映射后的坐标落入 `guard_pill`，**强制拒绝一切 `MouseDown / MouseUp / Wheel` 注入**，杜绝协助方误点/强点被控方的“暂停 / 恢复 / 结束控制”。同时，若某鼠标按键或键盘键位不在 `PressedStateTracker` 记录中，收到对应 `Up` 事件直接丢弃，防止胶囊区被拒后拖出产生孤立松键。
6. **零卡键精准清理与 Win 扩展键 / UIPI 诚实提示**：
   - `PressedStateTracker` 仅记录经本会话实际注入成功的 `KeyDown` 扫描码与 `MouseDown` 掩码；在暂停、急停、撤权、失联或退出时，仅对集合内的元素补发 `KeyUp` / `MouseUp` 并清空集合（不误触被控方本地按住的按键）。
   - Windows `SendInput` 注入方向键、`Home/End/PageUp/PageDown/Insert/Delete`、右 `Ctrl/Alt`、`Meta`、小键盘 `/` 与 `Enter` 时，**必须**附加 `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY`；若因 Windows UIPI（前台为管理员权限窗 / UAC 桌面）导致注入返回 0，立即向双方发送节流轻提示 `LL_E_CTRL_ELEVATED_WINDOW`（每 5s 最多一次），绝不静默失效。
7. **两段式看门狗与失联永不自愈**：
   - 刚授权进入 `L3a` 且 `first_heartbeat_seen == false` 时，给予 **`5,000 ms` 建联宽限期**（避免 TURN 中继建链稍慢被误杀）；
   - 一旦收到首个有效 `PING`（`first_heartbeat_seen = true`，且控制方须收到画面且通道就绪才允许进入 `L3b`），严格执行 **`now_ms - last_heartbeat_ms >= 2,000 ms` 触发 `Revoke(HeartbeatTimeout)`**；任何断网、锁屏、休眠、暂停后的状态，绝不因网络恢复自动重新开放输入。

### 7.3 前端 4 级 `Esc` 退栈优先级表

前端全局 `keydown(Escape)` 监听器严格按以下顺序消费（命中即 `preventDefault()` 并停止向下穿透）：
1. **L1 栈顶模态/浮层**：图片大图预览弹窗 → 确认/审批/设置弹窗 → 全屏右侧 320px 滑出聊天抽屉 → 全屏迷你画质指标浮层；
2. **L2 远控聚焦逃生**：若处于 `L3b（正在控制）` → 立即退出相对鼠标锁定并调用 `ctrl_set_focus({ focused: false, relativeMouse: false })` 回退 `L3a`（**处于全屏时留在全屏，绝不顺带退出全屏**）；
3. **L3 画面沉浸全屏**：若处于沉浸全屏 → 调用 `window_set_fullscreen({ enabled: false })` 回到桌面工作台；
4. **L4 轻量气泡菜单**：关闭成员调音 Popover / 底部画质分体菜单。

---

## 8. 本地配置、错误码字典与脱敏诊断契约

### 8.1 本地持久化配置 Schema（`settings.json`）

存放于 Tauri `app_config_dir()/settings.json`（原子写盘），**严禁存储任何房间密钥、聊天记录或他人昵称**：

```json
{
  "schemaVersion": 1,
  "theme": "system",
  "selfNickname": "",
  "windowBounds": {
    "x": 160,
    "y": 90,
    "width": 1280,
    "height": 800,
    "monitorName": "DISPLAY1"
  },
  "audio": {
    "preferredInputId": null,
    "preferredOutputId": null,
    "defaultSharePreset": "office_1080p30"
  },
  "advanced": {
    "customSignalingUrl": null,
    "customTurnUrls": []
  },
  "updater": {
    "channel": "stable",
    "skippedVersion": null,
    "snoozeUntilMs": 0
  }
}
```
- **窗口恢复裁剪规则**：启动读取 `windowBounds` 后，校验其中心点是否落入当前在线任意显示器的工作区；若外接显示器已拔除或超界，按 `clamp(savedSize, min = 960×640, max = workArea)` 裁剪尺寸（若 `workArea` 本身小于 `960×640` 则取 `workArea`）并居中显示；最小化/最大化/全屏态退出时不覆盖 `windowBounds`。

### 8.2 标准化错误码与人话中文映射表（摘录核心全集）

| 错误码 | 级别 | 界面展示的直白中文文案（严禁暴露内部代号） | 下一步动作 |
| --- | --- | --- | --- |
| `LL_E_KEY_TOO_SHORT` | Warn | 房间密钥至少需要 6 位字符 | 聚焦密钥框 |
| `LL_E_KEY_HIDDEN_IN_SHARE` | Info | 正在共享屏幕，为防止泄露已隐藏房间密钥 | 无 |
| `LL_E_ROOM_FULL` | Error | 该房间已满（最多支持 3 人同时在线） | 返回大厅 |
| `LL_E_SIGNALING_TIMEOUT` | Error | 连接房间超时，请检查网络后重试 | 重试 / 诊断 |
| `LL_E_MIC_PERM_DENIED` | Warn | 未获得麦克风权限，你仍可正常收听与看画面 | 前往系统设置 |
| `LL_E_AUDIO_OUT_SWITCH_FAIL` | Warn | 切换播放设备失败，已保留原播放设备 | 一键切回默认 |
| `LL_E_AUDIO_MAC_VER_LIMIT` | Info | 当前 macOS 低于 15.2，暂仅支持共享画面（不含共享声音） | 继续共享画面 |
| `LL_E_AUDIO_SHARE_SOURCE_LOST` | Info | 所选应用已关闭，已暂停共享该应用声音（画面保持共享） | 重选音频源 |
| `LL_E_SCREEN_PERM_DENIED` | Warn | 需要开启系统「屏幕录制」权限才能共享画面 | 前往系统设置 |
| `LL_E_SHARE_COORD_LOCKED` | Error | 上一路共享状态未确认结束，为避免画面冲突暂不可直接开启 | 接管共享 / 重连 |
| `LL_E_SHARE_START_TIMEOUT` | Error | 启动屏幕共享超时，已回到语音状态 | 重试 / 切备选方式 |
| `LL_E_PEER_DTLS_AUTH_FAIL` | Error | 对端房间密钥校验未通过，已拒绝建立媒体连接 | 核对房间密钥 |
| `LL_E_CTRL_CONFLICT_SHARER` | Warn | 当前已有其他成员正在共享屏幕，请先停止或换你共享后再发起控制 | 无 |
| `LL_E_CTRL_COOLDOWN` | Info | 对方刚刚拒绝了控制请求，请 60 秒后再试 | 无 |
| `LL_E_CTRL_BLOCKED_BY_HOST` | Info | 对方已设置本次房间不再接收远程控制申请 | 无 |
| `LL_E_CTRL_REQUEST_TIMEOUT` | Info | 远程控制申请已超时未回应 | 按需重试 |
| `LL_E_CTRL_WINDOW_ONLY_DENY` | Warn | 仅共享单个窗口时不支持键鼠控制，请改为共享完整显示器 | 重选完整屏幕 |
| `LL_E_CTRL_HOTKEY_CONFLICT` | Error | 全局急停热键被其他软件占用，为保障安全已拒绝开启远程控制（仍可继续观看画面） | 保持共享观看 |
| `LL_E_CTRL_ACCESSIBILITY_DENIED` | Warn | 需要开启系统「辅助功能」权限才可允许他人远程操作键鼠 | 前往系统设置 |
| `LL_E_CTRL_ELEVATED_WINDOW` | Info | 当前窗口需要管理员权限，远程暂无法操作，请由机主本机处理 | 机主本机操作 |
| `LL_E_CTRL_HOST_ONLY` | Warn | 远程操作已暂停，仅被控方本机可恢复 | 无 |
| `LL_E_CHAT_TEXT_TOO_LONG` | Warn | 单条消息最多 2000 字 | 就近提示 |
| `LL_E_CHAT_IMAGE_TOO_LARGE` | Warn | 单张图片不能超过 10 MB | 就近提示 |
| `LL_E_CHAT_UNSUPPORTED_TYPE` | Warn | 房内聊天仅支持发送纯文本与常见图片 | 就近提示 |
| `LL_E_UPDATE_UNCONFIGURED` | Info | 当前安装包未配置更新服务地址，请手动获取新版本 | 无 |
| `LL_E_UPDATE_VERIFY_FAIL` | Error | 更新包安全校验未通过，已取消安装以保护当前版本 | 重试下载 |

### 8.3 脱敏诊断报告 Schema 与防泄露硬门禁

导出结构采用**严格白名单构造**（绝不转储原始状态对象）：
```json
{
  "schemaVersion": 1,
  "generatedAtUtc": "2026-12-25T10:30:00Z",
  "app": { "version": "1.0.0", "os": "macos", "osVersion": "15.2", "arch": "aarch64" },
  "room": { "inRoom": true, "peerCount": 3, "role": "viewer", "shareActive": true, "controlActive": false },
  "audio": { "muted": false, "micPerm": "granted", "aecActive": true, "nsActive": true, "agcActive": true, "outputSwitchedCount": 1 },
  "media": { "preset": "high_1440p60", "connectionType": "direct", "width": 2560, "height": 1440, "fps": 60, "bitrateKbps": 8420, "rttMs": 22, "lossPct": 0.1, "qualityState": "stable" },
  "timeline": [
    { "tsOffsetMs": 0, "level": "info", "event": "room.joined", "code": null },
    { "tsOffsetMs": 12450, "level": "info", "event": "share.started", "code": null }
  ]
}
```
- **导出前双层审计**：`ll-room::diag::export_sanitized` 在序列化后执行正则断言扫描，凡命中 `rawKey`、本地任何成员真实 `nickname`、聊天文本片段、IPv4/IPv6 地址、系统用户名路径（`/Users/<name>`、`C:\Users\<name>`）或 `sdp/turn` 凭据字样，测试立即失败且运行时强制替换为 `[REDACTED]`。
