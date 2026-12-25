# 轻播（LightLive-Next）AI 并发施工任务单与 RC 验收标准

| 文档属性 | 内容 |
| --- | --- |
| **文档阶段** | 阶段 8（收口文档）：合并原「开发任务清单 + 验收标准」；取消纯静态测试计划/测试用例文档，改为每个 Agent 随代码强制交付的自动化活测试 + 本文件 RC 真机打卡表 |
| **上游真相源** | [01-PRD.md](01-PRD.md) · [02-User-Flow.md](02-User-Flow.md) · [04-DESIGN.md](04-DESIGN.md) · [05-Architecture.md](05-Architecture.md) · [06-Detailed-Design.md](06-Detailed-Design.md) · [07-Iteration-Plan.md](07-Iteration-Plan.md) |
| **使用方式** | **前半部分（§ 1–3）**直接作为 AI 多 Agent 并发施工的派发 DAG 与验收命令；**后半部分（§ 4–5）**作为人工在 RC 节点集中真机验收的唯一打卡表与发版红线。 |

---

## 1. Wave 0 施工任务 DAG（先探针、再冻契约 · AI 全自动闭环）

```mermaid
flowchart LR
    W0_1["W0-1：双端 libwebrtc 编译<br/>+ 压缩 Annex-B 探针"] --> W0_2["W0-2：Monorepo 根清单<br/>+ 8 Crate 空桩 + ll-proto Trait"]
    W0_2 --> W0_3["W0-3：ll-crypto<br/>Argon2id/HKDF/dtlsProof/Ed25519"]
    W0_2 --> W0_4["W0-4：ll-room 终态内核<br/>状态机/RemoteGuard/ChatLRU/脱敏"]
    W0_3 --> W1_GO(["Wave 0 全绿 → 自动释放 Wave 1 六路并发"])
    W0_4 --> W1_GO
```

| Task ID | 归属 | 前置 | 独占写目录 / 文件 | 核心交付内容（对齐 `06-Detailed-Design.md`） | 强制自动化验绿命令（活测试） |
| --- | --- | --- | --- | --- | --- |
| **W0-1** | 探针 Agent | 无 | `probes/webrtc-annexb/`<br>`.github/workflows/probe.yml` | 验证预编译 `libwebrtc` 在本机 `macos-arm64` 与 CI `windows-x64` 链接通过；导出解码前压缩 Annex-B 帧（内联 SPS/PPS），并由无头浏览器验证 `WebCodecs VideoDecoder` 解析 `avc1.PPCCLL` 正常解码关键帧 | `cargo test --manifest-path probes/webrtc-annexb/Cargo.toml` + CI `probe.yml` Win/Mac 双绿 + Playwright 探针解码断言通过 |
| **W0-2** | 协调 Agent | `W0-1` | `Cargo.toml`, `package.json`, `crates/ll-proto/`, 各空桩 `lib.rs` | 预建 8 个 Crate 与统一 `[workspace.dependencies]`；按 `W0-1` 实测签名在 `ll-proto` 冻结 5 个跨模块 Trait（`AudioPipelinePort`、`VideoCapturePort`、`MediaEnginePort`、`InputInjectorPort`、`UpdaterPort`）、`u32` 纪元、`LL_E_*` 错误码、24B 视频帧头与 `ctrl-realtime` 二进制编解码 | `cargo test -p ll-proto` + `cargo check --workspace`（Win/Mac CI 双绿） |
| **W0-3** | Agent 0-A | `W0-2` | `crates/ll-crypto/` | 16 位随机密钥生成（80 bit）、`Argon2id`（64 MiB）+ `HKDF-SHA256` 派生 `roomId` / `room_auth_key`、`dtlsProof` HMAC 双向验签、`zeroize` 零化、更新清单 RFC 8785 JCS + `Ed25519` 验签 | `cargo test -p ll-crypto`（含确定性向量、错误签名拒接、零化断言） |
| **W0-4** | Agent 0-B | `W0-2` | `crates/ll-room/` | 零 OS/网络依赖确定性状态机（L1/L2/L3a/L3b/Paused、2 阶段 `swap_share`、重连锁定闭麦）；`RemoteGuard` 7 条硬不变量（含 5s→2s 两段式看门狗与 `ctrl_resume` 重置、Win `VIRTUALDESK` 与 Mac 逻辑点钳制、胶囊 `+4px` 拒点防孤立松键）；聊天 200 条/50 图/150 MiB LRU；白名单脱敏导出 + 敏感字段正则审计 | `cargo test -p ll-room`（全量状态跳转、7 条安全不变量、150 MiB 淘汰、脱敏防泄露断言 100% 通过） |

> **Wave 0 唯一人工升级条件**：仅当 `W0-1` 实测所选 `libwebrtc` crate 无法导出解码前压缩帧时暂停上报 `webrtc-sys` 最小补丁方案；否则全绿静默进入 Wave 1。

---

## 2. Wave 1 施工任务 DAG（V1 `1.0.0` · 6 路零冲突均衡并发）

> **并发红线**：下列 6 路 Agent 在各自 Git Worktree 并行施工，严禁修改根 `Cargo.toml` 与其他 Agent 的独占目录；每项任务必须自带自动化测试并通过 `cargo clippy -D warnings` / `tsc --noEmit`。

| Agent | Task ID | 独占写目录 | 核心交付内容 | 强制自动化验绿命令（活测试） |
| --- | --- | --- | --- | --- |
| **Agent A**<br>云端信令 | **W1-A1** | `workers/signaling/src/index.ts`<br>`workers/signaling/wrangler.toml` | Worker 入口路由（`/v1/health`、`/v1/turn-credentials` 单 IP 限流 + `expiresAtMs`、`/v1/rooms/:roomId/ws` 校验） | `pnpm --filter signaling test`（Miniflare 路由与限流测） |
| | **W1-A2** | `workers/signaling/src/room-do.ts`<br>`workers/signaling/src/protocol.ts` | `RoomCoordinatorDO`（WS Hibernation + `ping/pong` 自动应答、`PeerAttachment` + `resumeToken`、3 人满房、`RoomCoordSnapshot`、2 阶段 `swap_share`、30s Alarm、`ctrl_*` 协议与 `hostBlockedRequesters`、全员离房 `deleteAll`） | `pnpm --filter signaling test`（Miniflare 全场景状态机 + Alarm + 重连踢旧测试全绿） |
| **Agent B**<br>音频防回声 | **W1-B1** | `crates/ll-audio/src/mixer.rs`<br>`crates/ll-audio/src/mock.rs` | 实现 `AudioPipelinePort` 公共混音引擎：10ms 实时混音器、成员 `0.0..=2.0` 增益/本地静音、发送/接收共享音独立分路增益、15 Hz RMS 电平节流、`MockBackend` | `cargo test -p ll-audio`（混音防削波、静音门控、电平节流单测） |
| | **W1-B2** | `crates/ll-audio/src/win_wasapi.rs`<br>`crates/ll-audio/src/mac_audio.rs` | Win WASAPI（Process Loopback 排除自身 PID 树）+ Mac CoreAudio / SCK 15.2+ 单应用音频（<15.2 返回 `LL_E_AUDIO_MAC_VER_LIMIT`、应用退出发 `LL_E_AUDIO_SHARE_SOURCE_LOST`）+ 热插拔监听与 `<20ms` 原子切输出 + External ADM 3A 桥接 | `cargo test -p ll-audio` + Win/Mac CI 双端编译零警告 |
| **Agent C1**<br>屏幕采集 | **W1-C1** | `crates/ll-capture/` | 实现 `VideoCapturePort`：Win WGC/DXGI & Mac ScreenCaptureKit 显示器/窗口枚举与缩略图、跨平台权威 `DisplayBounds`（Win `WinVirtualPx` / Mac `MacGlobalPt`）、整屏防“无限套娃”窗位检测、共享源关闭监听 + `MockBackend` | `cargo test -p ll-capture`（套娃判定与坐标单测）+ Win/Mac CI 双端编译 |
| **Agent C2**<br>媒体与聊天 | **W1-C2** | `crates/ll-media/src/peer.rs`<br>`crates/ll-media/src/video.rs` | 实现 `MediaEnginePort`：`libwebrtc` Full-Mesh（Polite Peer、`dtlsProof` 验签、TURN 提前 5 分钟自动续签）、6 档预设码控、`playout-delay=0`、24B Annex-B 压缩帧旁路与 PLI 响应、1 Hz 媒体指标采集 | `cargo test -p ll-media`（本地双 PC 回环建连、错误 `dtlsProof` 拒连、24B 帧头编解码）+ 双端 CI |
| | **W1-C3** | `crates/ll-media/src/chat_dc.rs` | `chat` SCTP 通道：纯文本 ≤2000 字、图片 ≤10 MiB 分片（16 KiB + RFC 9562 UUID 16B + SHA-256）、单队友 3 并发上限 + 30s 半包 GC、`msgId` 幂等去重与 `failedPeers` 子集重试 | `cargo test -p ll-media -- chat`（10 MB 分片重组、篡改校验拒收、断包 30s GC、重发去重单测） |
| **Agent D**<br>V1 纯前端 UI | **W1-D1** | `apps/desktop/src/styles/`<br>`apps/desktop/src/store/`<br>`apps/desktop/src/ipc/` | 引入 `docs/design/tokens.css`（三态主题随系统/白肤/黑肤 + 滚动条/选中态）；强类型 IPC 封装；Zustand `AppUiSnapshot` 只读投影（含共享开启立刻清明文密钥）+ 4 级 `Esc` 退栈管理器 + 单条不堆叠 Toast | `pnpm --filter desktop typecheck` + `vitest`（Esc 4 级栈、WCAG 2.2 AA 脚本、静态扫描零硬编码色值/零内部代号 `L1/L2/L3`） |
| | **W1-D2** | `apps/desktop/src/renderer/`<br>`apps/desktop/src/views/`<br>`apps/desktop/src/components/` | `WebCodecs <canvas>` 渲染器（SPS 解析 `avc1.PPCCLL`、分辨率/config 变化重配、队列 `>2` 丢帧触发 PLI、`frame.close()` 零泄漏）；大厅页、L1 单人等待/3 列语音网格、就地 0–200% 调音 Popover、右侧 320px 聊天栏（`imgBaseUrl` + 原图淘汰降级缩略图 + 大图预览保存）、L2 共享舞台与防套娃卡、沉浸全屏（`F`、2.5s HUD、320px 深色抽屉）、诊断/权限/更新弹窗 | `pnpm --filter desktop test:e2e`（Playwright Mock 驱动：全页面视觉布局、三态主题切换、全屏深色抽屉、聊天超限/重试、弹窗焦点捕获全绿） |
| **Agent E**<br>桌面壳/更新/CI | **W1-E1** | `crates/ll-updater/` | 实现 `UpdaterPort`：拉取 R2 `latest.json`、`Ed25519` JCS 验签 + `SHA-256` + 大小校验、流式下载进度与取消清理、`skip` / `24h snooze`、Win NSIS / Mac `.pkg` 安装交接 | `cargo test -p ll-updater`（验签通过/篡改阻断/HTTPS 降级拒接/取消清理临时文件单测） |
| | **W1-E2** | `apps/desktop/src-tauri/`<br>`.github/workflows/` | Tauri v2 壳（单实例唤醒、多屏 `clamp` 窗口记忆、开麦/共享防休眠、关窗全毁退出、`ll-img` 跨 WebView 协议与 `imgBaseUrl` 下发、基于 `ll-proto` Trait 的全量 Command 路由骨架）；`settings.json` 原子写盘；GitHub Actions 双端编译/单测/打包与 R2 发布流水线 | `cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml` + 双端 CI 产出 Win NSIS & Mac `.pkg` 产物 |

### Wave 1 合流与真线缆冒烟（Wave 1-Merge · 集成 Agent）

| Task ID | 前置 | 独占改动点 | 核心交付与强制验绿门禁 |
| --- | --- | --- | --- |
| **W1-M1** | `W1-A*..E*` 全绿 | `apps/desktop/src-tauri/src/wiring.rs`<br>`Cargo.lock` | 将 `src-tauri` 内的 `Mock*Port` 切换为 `ll-audio` / `ll-capture` / `ll-media` / `ll-updater` 真实实现，统一锁定 `Cargo.lock` |
| **W1-M2** | `W1-M1` | `tests/e2e_wire.rs` | **真线缆 2 客户端无头 E2E 冒烟**：拉起本地 `wrangler dev` + 2 个真实 Rust 客户端走真实 WS + `libwebrtc` 回环，跑通进房/满房拒入/`dtlsProof`/语音静音/文字+图片分片聊天/开启共享/2 阶段换人/取消选屏零中断/脱敏诊断导出/退房内存清零 |
| **W1-M3** | `W1-M2` | Cloudflare Worker + R2 发布 | 自动部署 `workers/signaling`，触发双端 CI 构建签名发布 **`1.0.0-rc1`** 到 R2，交付人工按 § 5.1 打卡验收 |

---

## 3. Wave 2 / Wave 3 粗粒度任务包（V1 稳定后再细化文件行级）

- **Wave 2（V2 `2.0.0` · 3 路并发）**：
  - `W2-F`（`crates/ll-input/` + `src-tauri/src/remote_pill.rs`）：Win `SendInput`（`VIRTUALDESK`/`EXTENDEDKEY`/UIPI 提示）+ Mac `CGEventPost`（全局逻辑点）+ 跨系统 `Cmd↔Ctrl` + 中文 IME + 全局急停热键（Fail-Closed）+ 34px 原生非抢焦置顶窗 + 锁屏休眠监听。
  - `W2-G`（`apps/desktop/src/features/remote/`）：审批弹窗（默认拒绝/仅降权/免打扰/30s 取消）、主动授权、被控常驻条、`MiniPill.tsx`、急停不可隐藏红条（含 `ctrl_dismiss_emergency_banner`）、L3a↔L3b 聚焦与原生相对鼠标锁、L3b 全屏 HUD 防误唤、2s 解码停滞防盲操。
  - `W2-H`（`crates/ll-media/src/{bitrate,latency}/`）：`viewerQualityPref` 独立选档 + 公平上行预算 + `playout_delay=0` 低延迟调优 + 硬编受限优雅降级提示。
  - `W2-M`（合流）：扩展 `tests/e2e_wire.rs` 覆盖远控信令/原子移位/独立 `seq`/两段式看门狗 → 通过应用内更新推送 **`2.0.0-rc1`**。
- **Wave 3（V3 `3.0.0` · 4 路解耦点菜包）**：
  - `W3-I`（手柄 4 路：`gilrs` + `vigem-client`）、`W3-J`（小文件 ≤10 MB + `F8` 测延迟）、`W3-K`（一次性/有效期邀请码与入场审批）、`W3-L`（更新 Range 断点续传/磁盘预检/多渠道/三选一脱敏崩溃摘要）。

---

## 4. 量化发版硬红线（自动化 + 真机双校验）

| 维度 | 强制达标红线 | 适用版本 | 校验手段 |
| --- | --- | --- | --- |
| **安装包与冷启** | Win NSIS / Mac `.pkg` ≤ 35 MB；空闲内存 ≤ 110 MB；冷启动 < 450 ms | V1+ | CI 产物体积检查 + 真机启动计时 |
| **国内 P2P 端到端延迟** | 办公键鼠远控 P95 ≤ 180 ms；游戏 2K60/4K60 远控 P95 ≤ 100 ms（目标 45–80 ms） | V2+ | 局域网/国内宽带（RTT ≤ 30 ms）实测录屏计帧 |
| **安全急停与零卡键** | 急停/撤权释键 ≤ 100 ms（引擎目标 ≤ 20 ms）；50 次按住键鼠急停/断网 **0 卡键**；失联 2s 自撤；手柄 250 ms 归中 | V2 / V3 | `ll-room` 单测 + 真机 50 次压测 |
| **多观看者弱网隔离** | 观看者 B 8% 丢包 / 2 Mbps 限速时，观看者 A 保持 2K60 帧率抖动 < 5%，发送端 CPU ≤ 15% | V2+ | 3 人真机限速压测 |
| **隐私与合规零泄露** | 脱敏诊断正则扫描 **0 命中**（密钥/昵称/聊天/IP/路径/凭据）；WCAG 2.2 AA **32/32 色彩对 ≥ 4.5:1** | V1+ | CI 强制单测 + 真机肉眼抽检导出文件 |
| **云端免费额度** | 挂机语音 1 小时 Cloudflare DO 计费几乎为 0（WS Hibernation 自动应答生效）；月总成本 **¥0** | V1+ | Cloudflare Dashboard 后台抽查 |

---

## 5. 人工集中验收打卡清单（RC Acceptance Checklists）

> **验收流程**：每个大版本 RC 出包后，你与 1–2 位朋友（Win + Mac 混合）只需照表打勾一次；凡未通过项，直接按 **「编号 + 一句话现象 + 脱敏诊断包」** 丢回给 AI 并发修复，推 `rc2` 复验至 **P0 归零**即可发正式版。

### 5.1 V1 `1.0.0-rc1` 真机打卡表（16 项 · 约 30–45 分钟）

- [ ] **V1-01 进房与密钥安全**：留空点「进入房间」自动生成 16 位密钥进单人等待态；输入 <6 位报错；展开密钥 10 秒自动隐藏；**开启共享后禁止展开密钥明文（已展开立即消失）**。
- [ ] **V1-02 默认闭麦与按需权限**：进房默认闭麦且不弹麦克风权限窗，能直接听见好友说话；首次点开麦（或按 `M`）才申请权限；本机开麦头像与底栏出现收音脉冲环。
- [ ] **V1-03 防回声 3A 与设备热插拔**：外放说话无明显回声；切输出设备时语音与共享声同步切换；通话中拔插蓝牙/USB 耳机后自动恢复出声不死锁。
- [ ] **V1-04 独立控音与本场习惯**：对好友单独调音 `0%–200%` 及本地静音仅影响自己；分享端把共享音拉到 `0%` 不影响说话；换源/重开共享保留本场音量，退房重进重置默认。
- [ ] **V1-05 断网重连闭麦锁定**：开麦状态断 Wi-Fi，重连期间点闭麦，网络恢复后**强制保持闭麦**不自动开麦；已有聊天记录不清空。
- [ ] **V1-06 右侧 320px 临时图文聊天**：粘贴截图 + 拖拽发图（≤10 MB）+ 文字（含 `https://` 链接悬停显域名）双端正常展示；超 2000 字或 >10 MB 就近报错；点击图片大图预览可手动保存；退房（即便勾选保留密钥再进）聊天彻底清空。
- [ ] **V1-07 单路共享与防套娃**：选整屏共享时主舞台默认隐藏本机镜像防套娃（可手动展开）；6 档画质可切；Windows 共享游戏/音乐声无队友语音回声；macOS 15.2+ 可选单应用音（<15.2 清晰提示）。
- [ ] **V1-08 共享中切换画面**：共享中点「切换画面」重选另一窗口无缝切换；选屏弹窗点取消保持原画面 0 中断。
- [ ] **V1-09 2 阶段原子换人共享**：观看者点「换我共享屏幕」，分享者收到 30s 倒计时审批条；同意后申请人取消选屏原画面 0 中断，确认选屏则无缝切入新画面。
- [ ] **V1-10 沉浸全屏与深色聊天抽屉**：按 `F` 等比铺满轻播所在当前显示器（双屏不占副屏）；鼠标静止 2.5s 自动隐藏 HUD；点「聊天」滑出 320px 深色抽屉（白肤模式下亦清晰可读）；按 `Esc` 逐层退出（关预览/抽屉 → 退全屏）。
- [ ] **V1-11 退回语音不断麦**：停止共享或分享者直接关窗断网，观看者自动退出全屏平滑回到语音态，剩余两人语音不断且可立即继续共享。
- [ ] **V1-12 三态主题与窗口体验**：随系统 / 白肤 / 黑肤切换即时生效不中断通话；重复双击图标唤醒已有窗口（单实例）；关闭窗口彻底退出无后台残留；拔除副屏重启自动裁剪居中。
- [ ] **V1-13 防休眠与长通话续签**：开麦/共享期间电脑不自动息屏；挂机超过 1 小时后第 3 位朋友进房正常连通（验证 TURN 自动续签）。
- [ ] **V1-14 脱敏诊断与重置重连**：一键「重置网络并重连」后自动回到语音闭麦态；导出脱敏诊断文本肉眼抽查确认**不含**房间密钥、昵称、聊天内容、公网 IP 与用户名路径。
- [ ] **V1-15 应用内 `Ed25519` 安全更新**：从 `1.0.0-rc1` 点击检查更新，展示版本说明与大小，一键下载并重启成功升至 `1.0.0-rc2`（通话中点安装有二次确认）；macOS 权限向导可直达系统隐私页。
- [ ] **V1-16 资源与云端免费验证**：双端包体积、内存、冷启达 § 4 红线；Cloudflare 后台确认挂机 1 小时 DO 计费近乎为 0。

### 5.2 V2 `2.0.0-rc1` 真机打卡表（12 项 · 约 30–45 分钟）

- [ ] **V2-01 两条升级与主动授权**：验证 `L2→L3` 成员申请、`L2` 分享者主动授权、`L1→L3` 语音态跨级直达（被控方确认整屏一次性开启共享+控制）；审批弹窗默认焦点在「拒绝」，勾选降权仅观看生效且无法提权。
- [ ] **V2-02 3 人冲突、冷却与免打扰**：他人共享时向第 3 人发起远控被明确拒止；申请 30s 内可主动取消立刻关闭对方弹窗；被拒后 60s 内冷却；勾选「本次不再接收」后不再打扰被控方。
- [ ] **V2-03 单屏整屏硬边界**：仅共享单窗口时拒绝键鼠控制并提示改选整屏；双屏混合 DPI（含左侧负坐标副屏 / macOS Retina 2x）远程鼠标严格钳制在选定单屏，**0 次越界点击副屏**。
- [ ] **V2-04 两级回退精准区分**：「结束控制」退回屏幕共享（画面+语音不断）；「停止共享」一步退回语音（语音不断）。
- [ ] **V2-05 全局急停与防呆红条**：任意前台软件/全屏游戏中按下 `Ctrl+Alt/Opt+Shift+F10`，≤ 20 ms 释放控制退回共享，顶部弹出**不可自动隐藏的红色防呆条**（含「立即停止共享」与「保持共享画面」）。
- [ ] **V2-06 34px 后台置顶胶囊防远端点击**：被控方主窗退居后台后顶部浮现 34px 置顶胶囊；协助方尝试狂点/拖拽胶囊区域 **100% 被拦截无效**；被控方点「暂停」后仅本机可点「恢复」（暂停 10 秒再点恢复不被看门狗误踢）。
- [ ] **V2-07 锁屏/休眠与失联永不自愈**：被控端锁屏瞬间撤控并停共享退回语音态；拔断控制端网络 ≤ 2 秒自动撤控退回共享；任一方重连后**绝不自动恢复控制权**。
- [ ] **V2-08 50 次高速压测零卡键**：按住 `W/A/S/D` + 鼠标左键拖拽时随机触发急停/暂停/断网 50 次，被控端无任何卡键或卡拖拽，且不误释放被控方本地按住的按键。
- [ ] **V2-09 跨系统键盘、IME 与 UAC 提示**：Mac 控 Win 办公按 `Cmd+C/V` 正常复制粘贴且不弹开始菜单；中文输入法打字上屏正常；切到管理员权限窗时双方看到中文轻提示而非静默无响应。
- [ ] **V2-10 聚焦态、相对鼠标锁与全屏防误唤**：L3b 聚焦时按 `M`/`F` 透传被控端不误闭麦；全屏 L3b 移动鼠标至底边**绝不唤出底部控条**，按 `Esc` 仅释放聚焦留在全屏；游戏相对鼠标锁视角旋转跟手；画面冻结 ≥ 2 秒自动释焦防盲操。
- [ ] **V2-11 多观看者弱网独立隔离**：3 人同房观看 2K60，对观看者 B 限速 2 Mbps + 8% 丢包，B 自动降档流畅可看，A 保持 2K60 满帧不受拖累；观看端手动选低档仅影响自己。
- [ ] **V2-12 端到端低延迟与 CPU 基线**：国内直连实测办公键鼠 P95 ≤ 180 ms、游戏 2K60/4K60 P95 ≤ 100 ms、发送端 CPU ≤ 15%。

### 5.3 V3 `3.0.0-rc1` 真机打卡表（6 项 · 按需勾选）

- [ ] **V3-01 仅手柄控制**：Mac/Win 接手柄控 Windows 游戏（免整屏限制），被控方保留本机键鼠不抢操作；最多 4 路槽位互不串位。
- [ ] **V3-02 手柄断连防飘移**：手柄拔出或窗口失焦 ≤ 250 ms 摇杆/扳机归中、≤ 500 ms 释放按键。
- [ ] **V3-03 指定成员小文件互传**：双方主动开启后可互传 ≤ 10 MB 非图片文件，隐藏发件人本机路径，接收方须手动保存且不自动运行。
- [ ] **V3-04 延迟探测工具**：双方同意后实时显示点对点 RTT，点击或按 `F8` 立即断开。
- [ ] **V3-05 一次性邀请与入场审批**：过期或撤销的邀请码无法入房；审批等待大厅不泄露任何房内音视频。
- [ ] **V3-06 更新与崩溃增强**：下载中断后断点续传成功；`stable/beta` 渠道隔离不串包；崩溃摘要默认仅存本地，首次征得三选一同意才上报。

### 5.4 人工向 AI 回传 Bug 的极简模板

```text
版本：1.0.0-rc1（Win11 + macOS 15.2）
未通过项：
- [V1-03] 拔掉 AirPods 切回扬声器后，队友语音恢复了但共享游戏声没声音
- [V1-10] 白肤下进全屏开聊天抽屉，输入框边框偏暗
附件：已附 2 份脱敏诊断 JSON
```
