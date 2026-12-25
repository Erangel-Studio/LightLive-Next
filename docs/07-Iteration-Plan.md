# 轻播（LightLive-Next）迭代计划（AI 并发波次 · 人工集中验收版）

| 文档属性 | 内容 |
| --- | --- |
| **文档阶段** | 阶段 7：迭代计划（AI 多 Agent 并发编排、零冲突所有权边界、真线缆自动冒烟与集中真机验收） |
| **上游基线** | [01-PRD.md](01-PRD.md) · [02-User-Flow.md](02-User-Flow.md) · [03-Prototype.md](03-Prototype.md) · [04-DESIGN.md](04-DESIGN.md) · [05-Architecture.md](05-Architecture.md) · [06-Detailed-Design.md](06-Detailed-Design.md) |
| **下游衔接** | 阶段 8 [08-Task-List.md](08-Task-List.md)（按本波次计划拆出每个并发 Agent 的原子任务 DAG、文件独占所有权与自动验收命令） |
| **核心研发模式** | **AI 多 Agent 均衡并发施工 + 全自动 CI & 真线缆 E2E 冒烟闭环 + 人工仅在大版本 RC 节点集中真机验收**；同一套终态架构一次到位（零过渡双栈），云端保持 ¥0/月。 |

---

## 1. AI 并发编排原则（为什么这样切）

1. **最大化 AI 并发，最小化人工打扰**：
   - 依托阶段 4（`tokens.css`）与阶段 6（`06-Detailed-Design.md`）冻结的强契约，**所有编码、编译、单测、Mock 集成、Playwright 界面校验、真线缆 2 客户端 E2E 冒烟、GitHub Actions 双端打包均由 AI 自动闭环**，波次中途零人工打扰；仅当 AI 撞到无法自动绕过的底层阻塞红线时才升级上报。
2. **文件独占所有权 + 根依赖预置（Zero Merge-Conflict Parallelism）**：
   - 每个并发 Agent 在独立 Git Worktree 中运行，严格按阶段 6 的 Crate / 目录划分**独占写权限**。
   - **Wave 0.2 一次性预建全部 8 个 Crate 空桩、冻结 `ll-proto` 跨模块 Rust Trait、锁定根 `Cargo.toml` `[workspace.dependencies]` 与前端核心 `package.json`**；Wave 1/2/3 各 Agent 严禁擅改根清单与共享 Trait，`Cargo.lock` 在合流阶段由集成 Agent 统一更新一次，彻底根除并发合并冲突。
3. **跨平台盲区自动兜底（Mac 本机开发 + Windows CI 验证）**：
   - `ll-audio`、`ll-capture`、`ll-input` 强制用跨平台 Trait 隔离 OS 实现并提供 `MockBackend` 供本地单测；合流前必须通过 GitHub Actions **`macos-14` (arm64) + `windows-latest` (x64)** 双端全量编译与单测，绝不把编不过的 Windows 包交给人工。
4. **为什么按大版本留 1 次集中真机验收（V1 → V2 → V3）**：
   - 防回声语音、国内跨网打洞、4K60 渲染观感、双屏混合 DPI 注入无法仅靠无头 CI 替代真机；V2 安全远控强依赖 V1 画面稳定与坐标精准。**每大版本最后集中人工验一次（RC 验收 → 按 Crate 并发修 Bug → `rc2` 应用内复验 → 正式版）**，既保证过程零打扰，又能把排障半径锁死在单层内。
5. **范围与成本对齐说明**：
   - 遵循阶段 5 拍板：小圈子自用暂不做收费 Windows EV 签名与 Apple Developer 公证（移入可选对外发布扩展轨，CI 留开关），应用内安全更新统一由 **`Ed25519` 清单签名 + `SHA-256`** 保障，macOS 配套内置权限向导。

---

## 2. 一次性 5 分钟前置凭据清单（仅配置 1 次，全项目复用）

AI 可在本地与 Miniflare 中完成 100% 编码与自动测试，但无法凭空生成真实云端与签名私钥。为避免 Wave 1-Merge 出 `1.0.0-rc1` 时卡在发布临门一脚，在启动 Wave 1 合流前只需一次性在 GitHub 仓库 Secrets 与 Cloudflare 配好以下 4 项：

| 配置项 | 用途 | 成本 |
| --- | --- | --- |
| `CLOUDFLARE_API_TOKEN` + `CLOUDFLARE_ACCOUNT_ID` | 部署 `workers/signaling`（Workers + DO Hibernation）与上传 R2 更新包 | ¥0（Free Tier） |
| `CF_TURN_TOKEN_ID` + `CF_TURN_API_TOKEN` | Cloudflare Realtime TURN 短效凭据签发（1,000 GB/月免费） | ¥0（Free Tier） |
| `R2_UPDATE_BUCKET` + `R2_PUBLIC_BASE_URL` | 托管 `latest.json` 与双平台安装包（10 GB 免费，保留最近 10 版） | ¥0（Free Tier） |
| `UPDATE_ED25519_PRIVATE_KEY`（公钥写死进 `ll-crypto`） | 对 R2 `latest.json` 做 `Ed25519` 签名，免代码签名下保安全防篡改 | ¥0（本地 `openssl`/脚本生成） |

---

## 3. AI 并发波次全景图

```mermaid
flowchart TB
    subgraph W0["Wave 0：先探针再冻契约（AI 无人值守 · 异常才上报）"]
        direction LR
        W0_1["Wave 0.1：双端 libwebrtc 链接<br/>+ 压缩 Annex-B 旁路 → WebCodecs 探针"]
        W0_2["Wave 0.2：按实测签名冻结 ll-proto Trait<br/>+ 预置 8 Crate & 根 Cargo.toml<br/>+ ll-crypto / ll-room 终态单测全绿"]
        W0_1 --> W0_2
    end

    subgraph W1["Wave 1：V1（1.0.0）6 路均衡 AI 并发施工（零人工打扰）"]
        direction LR
        A1["Agent A：云端信令<br/>workers/signaling"]
        A2["Agent B：音频防回声<br/>crates/ll-audio"]
        A3["Agent C1：屏幕采集<br/>crates/ll-capture"]
        A4["Agent C2：媒体与聊天<br/>crates/ll-media"]
        A5["Agent D：V1 纯前端<br/>apps/desktop/src"]
        A6["Agent E：桌面壳/更新/CI<br/>ll-updater + src-tauri + CI"]
    end

    M1["Wave 1-Merge：wiring.rs 真依赖接线 + 真线缆 2 客户端 E2E 冒烟 + 自动发 1.0.0-rc1"]
    H1(["人工集中验收 #1：V1 1.0.0-rc1（30–45 min）→ 按 Crate 并发修 Bug → rc2 复验 → 发 1.0.0"])

    subgraph W2["Wave 2：V2（2.0.0）3 路 AI 并发施工（零人工打扰）"]
        direction LR
        B1["Agent F：原生输入与 34px 胶囊窗<br/>crates/ll-input + remote_pill.rs"]
        B2["Agent G：V2 远控 UI 与聚焦<br/>features/remote（含 MiniPill.tsx）"]
        B3["Agent H：多观看者隔离与低延迟<br/>ll-media/bitrate + latency"]
    end

    M2["Wave 2-Merge：远控线缆 E2E 冒烟 + 双端 CI + 应用内推送 2.0.0-rc1"]
    H2(["人工集中验收 #2：V2 2.0.0-rc1（30–45 min）→ 按 Crate 并发修 Bug → rc2 复验 → 发 2.0.0"])

    subgraph W3["Wave 3：V3（3.0.0）4 路 AI 并发施工（全跑或按需点菜）"]
        direction LR
        C1["Agent I：手柄 4 路<br/>ll-input/gamepad"]
        C2["Agent J：小文件与 F8 测延迟<br/>ll-media/file+ping"]
        C3["Agent K：一次性邀请与审批<br/>workers/invite"]
        C4["Agent L：断点续传与崩溃摘要<br/>ll-updater/resume+crash"]
    end

    H3(["人工集中验收 #3：V3 3.0.0-rc1（~20 min）→ 发 3.0.0"])

    W0 ==>|"全绿自动流转"| W1 ==> M1 ==> H1 ==>|"1.0.0 稳定"| W2 ==> M2 ==> H2 ==>|"2.0.0 稳定"| W3 ==> H3
```

---

## 4. 各并发波次详细编排、合流冒烟与 RC 收敛规则

### 4.1 Wave 0：先探针、再冻契约（AI 无人值守）

- **Wave 0.1（底层硬件库探针前置）**：
  - AI 在本机 `macos-arm64` 与 GitHub Actions `windows-x64` 跑通预编译 `libwebrtc` 链接，验证解码前压缩 Annex-B 帧（内联 SPS/PPS）旁路产出，并通过无头浏览器验证 `WebCodecs VideoDecoder` 解析 `avc1.PPCCLL` 正常解码关键帧。
  - **唯一人工升级条件**：若预编译 `libwebrtc` 无法直接导出解码前压缩帧且无头自测失败，AI 立刻暂停并上报 `webrtc-sys` 最小补丁方案请你拍板；否则**静默自动进入 Wave 0.2**。
- **Wave 0.2（按实测签名冻结共享基座）**：
  - 一次性初始化 Monorepo、预建全部 8 个 Crate 空桩、锁定根 `Cargo.toml` `[workspace.dependencies]` 与前端基础 `package.json`；
  - 按 Wave 0.1 实测签名在 `crates/ll-proto` 冻结跨模块 Rust Trait（`AudioPipelinePort`、`VideoCapturePort`、`MediaEnginePort`、`InputInjectorPort`、`UpdaterPort`）与全量协议/错误码类型；
  - 完整交付 `crates/ll-crypto`（Argon2id+HKDF+`dtlsProof`+Ed25519）与 `crates/ll-room`（L1/L2/L3 完整状态机、`RemoteGuard` 7 条硬不变量、暂停恢复看门狗重置、聊天 200 条/50 图/150 MiB LRU、脱敏正则审计）——**全部 100% 确定性单测与双端 CI 全绿后自动启动 Wave 1**。

---

### 4.2 Wave 1：V1（`1.0.0`）6 路均衡并发 → 真线缆冒烟 → 集中验收 #1

每个 Agent 严格 ~600–1,200 行规模、目录 100% 互斥、全部基于 `ll-proto` Trait 独立开发自测：

| 并发 Agent | 独占写目录 | 核心交付范围（严格对齐 `06-Detailed-Design.md`） | 本路 AI 自验门禁 |
| --- | --- | --- | --- |
| **Agent A（云端信令）** | `workers/signaling/` | Workers + Durable Objects（WS Hibernation + `ping/pong` 自动应答不唤醒）+ `/v1/turn-credentials`（含 50 分钟续签）+ `RoomCoordSnapshot` + 2 阶段原子 `swap_share` + `resumeToken` + 30s Alarm | Miniflare 全场景集成测（3 人满房、换人取消零中断、超时清理、重连验 Token 踢旧）全绿 |
| **Agent B（音频防回声）** | `crates/ll-audio/` | 实现 `AudioPipelinePort`：Win WASAPI（排自身 Process Loopback）+ Mac CoreAudio / SCK 15.2+ 单应用音（<15.2 诚实提示）+ 10ms 混音器 + External ADM 3A 桥接 + 成员 `0%–200%` / 共享分路调音 + 热插拔 + 15 Hz RMS 节流 | `MockBackend` 混音/静音/增益单测 + 双端 CI 编译通过 |
| **Agent C1（屏幕采集）** | `crates/ll-capture/` | 实现 `VideoCapturePort`：Win WGC/DXGI + Mac ScreenCaptureKit 选屏/选窗枚举与缩略图、精确跨平台 `DisplayBounds`（Win 虚拟物理像素 / Mac 全局逻辑点）、单屏整屏防“无限套娃”本机窗位置检测、共享源关闭事件监听 | `MockBackend` 坐标/套娃判定单测 + 双端 CI 编译通过 |
| **Agent C2（媒体与聊天）** | `crates/ll-media/` | 实现 `MediaEnginePort`：`libwebrtc` Full-Mesh（Polite Peer + `dtlsProof` 双向验签 + 6 档画质自适应 + 24B Annex-B 压缩帧旁路）；`chat` SCTP 通道（16 KiB 分片/SHA256/30s 半包 GC/单人 3 并发上限/`msgId` 幂等去重/失败子集重试） | 本地双 PeerConnection 回环媒体与 10 MB 大图分片重组测试 + 双端 CI 编译通过 |
| **Agent D（V1 纯前端 UI）** | `apps/desktop/src/` | React 19 + `tokens.css` 三态主题（随系统/白肤/黑肤）；V1 全部界面（大厅、单人等待态、L1 语音网格、就地 0–200% 调音气泡、右侧 320px 聊天栏与 `imgBaseUrl` 零 404 / 原图淘汰回退缩略图、L2 共享舞台、沉浸全屏 2.5s HUD + 320px 深色抽屉 + 4 级 `Esc`、`WebCodecs <canvas>` 渲染器含 SPS 解析与队列 `>2` 丢帧、脱敏诊断/权限向导/更新弹窗） | `tsc --noEmit` + Vitest + Playwright 无头测（全页面/主题/WCAG 2.2 AA/4 级 Esc/禁硬编码色值与内部代号）全绿 |
| **Agent E（桌面壳/更新/CI）** | `crates/ll-updater/`<br>`apps/desktop/src-tauri/`<br>`.github/workflows/` | 实现 `UpdaterPort`（R2 `Ed25519` JCS 验签 + `SHA-256` 校验 + 流式下载取消清理 + 跳过/24h 提醒）；Tauri 壳（单实例锁、多屏 `clamp` 窗口记忆、开麦/共享防休眠、`ll-img` 跨 WebView 协议、对接 Trait 的 Command 路由骨架）；GitHub Actions Win NSIS + Mac `.pkg` 双端全自动构建与签名发包 | 验签正反例/篡改阻断单测 + 空壳 CI 双端成功产出安装包与签名 `latest.json` |

- **Wave 1-Merge（集成 Agent 自动合流 + 真线缆 E2E 冒烟）**：
  1. 合并 A/B/C1/C2/D/E，仅在 `apps/desktop/src-tauri/src/wiring.rs` 将 Mock 端口切换为真实实现并统一生成一次 `Cargo.lock`；
  2. **强制通过「真线缆 2 客户端无头冒烟测试（`tests/e2e_wire.rs`）」**：拉起本地 `wrangler dev` + 2 个真实 Rust 客户端，跑通真实 WebSocket `hello/welcome` → `dtlsProof` 验签建连 → `voice_state` → `chat` 文字与分片图片收发 → `share_start` + 2 阶段 `swap_share` → `room_leave` 内存清零；
  3. 自动部署 `workers/signaling` 并推送 **`1.0.0-rc1`** 双端安装包到 R2（同时自动生成一份 15 项勾选项真机打卡清单）。
- **👉 人工集中验收点 #1（约 30–45 分钟）**：
  - 3 人安装 `1.0.0-rc1`（Win + Mac 混合），一次性集中测完：进退房与密钥防泄露、3A 语音与热插拔、0–200% 调音、图文聊天、共享防套娃与防回声共享音、2 阶段换人与沉浸全屏抽屉、脱敏诊断、以及从 `1.0.0-rc1` 一键自更新到 `1.0.0-rc2`；
  - 问题清单按 Crate 派回对应 Agent 并发修复 → 重跑 CI 与真线缆冒烟 → 发 `rc2` 复验，**P0 归零即发 `V1 · 1.0.0` 正式版**。

---

### 4.3 Wave 2：V2（`2.0.0`）3 路并发 → 远控冒烟 → 集中验收 #2

- **3 路并发 Agent 与独占写目录**：

| 并发 Agent | 独占写目录 | 核心交付范围 | 本路 AI 自验门禁 |
| --- | --- | --- | --- |
| **Agent F（原生输入与 34px 胶囊窗）** | `crates/ll-input/`<br>`apps/desktop/src-tauri/src/remote_pill.rs` | 实现 `InputInjectorPort`：Win `SendInput`（`VIRTUALDESK` 负坐标 + `EXTENDEDKEY` + UIPI `LL_E_CTRL_ELEVATED_WINDOW` 节流提示）+ Mac `CGEventPost`（`CGDisplayBounds` 全局逻辑点）；跨系统 `Cmd↔Ctrl` 智能映射与游戏原码直通；中文 IME；`tauri-plugin-global-shortcut`（Fail-Closed）；34px 非抢焦置顶窗（原生同坐标系直报 `pill_rect`）；Win `WTS` / Mac `NSWorkspace` 锁屏休眠监听 | `MockInjector` 覆盖 `RemoteGuard` 7 条硬不变量 + 负坐标/逻辑点公式 + 暂停恢复重置看门狗单测 + 双端 CI 编译 |
| **Agent G（V2 远控 UI 与聚焦）** | `apps/desktop/src/features/remote/` | 审批弹窗（默认焦点拒绝/仅降权/免打扰/30s 倒计时与取消）、主动授权弹窗、被控常驻条、34px 迷你条前端视图 `MiniPill.tsx`、急停不可自动隐藏红色防呆条（含 `ctrl_dismiss_emergency_banner`）、L3a↔L3b 显式聚焦与原生相对鼠标锁（`set_cursor_grab` + Raw Delta）、L3b 全屏底条移鼠屏蔽、2s 解码停滞防盲操 | Playwright 焦点陷阱/默认拒绝/4 级 Esc（L3b 留全屏）/急停红条持久性测试全绿 |
| **Agent H（多观看者隔离与低延迟）** | `crates/ll-media/src/bitrate/`<br>`crates/ll-media/src/latency/` | `viewerQualityPref` 观看端独立选档 + 分享端 `minBitrateKbps` 兜底公平上行预算 + `playout_delay=0` 零 B 帧调优 + 硬件编码受限优雅降级（HEVC→H.264 / 硬编降软编）中文提示 | 合成丢包与公平预算算法单测 + 双端 CI 编译 |

- **Wave 2-Merge（远控真线缆冒烟 + 自动推 `2.0.0-rc1`）**：合流接线 → 扩展 `e2e_wire.rs` 验证 `ctrl_req/cancel/decide(L1→L3 & L2→L3)`、`ctrl-reliable` 原子移位、`ctrl-realtime` 独立 `seq` 与两段式看门狗撤权 → 双端 CI 跑绿 → 经 R2 推送 **`2.0.0-rc1`**。
- **👉 人工集中验收点 #2（约 30–45 分钟）**：
  - 3 人直接通过 V1 应用内更新升 `2.0.0-rc1`，集中验证 Win↔Win / Mac↔Win 跨系统远控（升级/直达/两级回退/双屏负坐标钳制/34px 胶囊防点/50 次急停零卡键/锁屏退 L1）+ 3 人弱网画质隔离 + 端到端延迟指标 → 按 Crate 并发修 Bug → `rc2` 复验 → 发 **`V2 · 2.0.0`**。

---

### 4.4 Wave 3：V3（`3.0.0`）4 路并发（全跑或按需点菜）→ 集中验收 #3

4 个完全解耦目录，支持 4 路一次全并发或按需单选：
- **Agent I（手柄 4 路远控）**：`crates/ll-input/src/gamepad/` + `apps/desktop/src/features/gamepad/`（`gilrs` 跨平台采集 + `vigem-client` Win 虚拟手柄，250 ms 归中 / 500 ms 释键，仅手柄免整屏）。
- **Agent J（房内工具）**：`crates/ll-media/src/file_transfer/` + `apps/desktop/src/features/tools/`（`file` SCTP 通道 ≤10 MB 小文件互传隐藏路径手动保存 + `F8` 点对点延迟探测）。
- **Agent K（精细邀请）**：`workers/signaling/src/invite.ts` + 大厅审批态（一次性 / 有效期可撤销邀请码 + 等待大厅入场审批）。
- **Agent L（更新与反馈增强）**：`crates/ll-updater/src/resume.rs` + `crash_report.rs`（HTTP Range 断点续传、磁盘预检、`stable/beta` 渠道切换、本地脱敏崩溃摘要三选一授权上报）。
- **👉 人工集中验收点 #3（约 20 分钟）**：应用内更新到 `3.0.0-rc1` 一次验完 → 修 Bug → 发 **`V3 · 3.0.0`**。

---

## 5. AI 并发施工与 RC 收敛硬纪律

1. **禁止“跨目录顺手改”**：任何并发 Agent 严禁修改其他 Agent 的独占目录或根 `Cargo.toml`；若发现 `ll-proto` 契约确需变更，必须退回主协调者统一修订后再同步各 Worktree。
2. **所有自动化门禁全绿才准打 RC 包**：

| 自动化门禁 | 校验内容 | 失败动作 |
| --- | --- | --- |
| **双端 Rust 编译与单测** | `macos-14` + `windows-latest` 全量 `cargo test` & `clippy -D warnings`（含 `RemoteGuard` 7 不变量、脱敏正则审计） | 阻断合流，原 Agent 自修 |
| **Worker 协议集成测** | `workers/signaling` Miniflare 全场景测试 | 阻断合流，Agent A 自修 |
| **前端类型、UI 与规范红线** | `tsc --noEmit` + Vitest + Playwright + WCAG 2.2 AA 脚本 + 禁止硬编码色值/内部代号扫描 | 阻断合流，Agent D/G 自修 |
| **真线缆 2 客户端 E2E 冒烟** | 本地 `wrangler dev` + 2 个真实 Rust 客户端走真实 WS + `libwebrtc` 回环 + SCTP 通道 | 阻断发 RC 包，集成 Agent 定位分派 |
| **双端打包与 `Ed25519` 验签** | Win NSIS + Mac `.pkg` + 签名 `latest.json` 生成与验签自测 | 阻断发布，Agent E 自修 |

3. **RC 验收收敛标准**：每次人工集中验收仅需回传「未通过勾选项 + 脱敏诊断包」；AI 按 Crate 归属并发修复后推 `rc2` 复验，**P0 崩溃 / 安全 / 断链 Bug = 0 且核心打卡清单全过**即打正式版标签并推进下一 Wave。
