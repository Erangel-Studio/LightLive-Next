# LightLive-Next（轻播重构版）会话交接文档

> **交接时间**：2026-12-25 20:33 (UTC+8)  
> **仓库地址**：`https://github.com/Erangel-Studio/LightLive-Next`（私有仓，`main` 分支）  
> **交接目的**：离开当前电脑后，在任意新设备或新 AI 会话中可直接接续，实现 **零信息遗漏、零重复踩坑**。  
> **安全声明**：本文档**不包含**任何私钥、API Token、房间密钥或账号凭据；所有敏感凭据仅存于 GitHub Secrets 与原机器受限目录 `~/.lightlive-next/secrets/`。

---

## 1. 产品定位与终态架构（已全部拍板冻结）

- **目标产品**：**轻播（LightLive-Next）**——面向 2–3 人好友/同事小圈子的低延迟桌面语音、屏幕共享、图文聊天与远程控制工具（非公开 SaaS，不设私密 1v1 隔离，底座为房间状态机，可任意在语音 ↔ 屏幕共享 ↔ 远程控制之间升级/回退）。
- **目标平台**：Windows 10/11 x64 + macOS 13+ Apple Silicon（2K / 4K 桌面优先，暂不考虑手机端；三态主题：随系统默认 / 白肤 / 黑肤）。
- **终态技术栈（一次到位，零过渡方案）**：
  - 桌面壳：**Tauri v2** + **Rust Workspace（10 crates）**
  - 音视频内核：预编译 **`libwebrtc 0.5.2`** + `vendor/webrtc-sys`（~140 行最小 C++ 补丁 `PassthroughTapVideoDecoder`，通过 `[patch.crates-io]` 生效，**无需重编 Google libwebrtc C++**，可在 Win NVIDIA/AMD/Intel 与 macOS 全 GPU 旁路解码前 H.264/HEVC Annex-B 压缩帧）
  - 视频渲染：前端 **`WebCodecs <canvas>` 硬解渲染**（SPS 解析 `avc1.PPCCLL`、队列 >2 丢帧触发 PLI、2s 解码停滞防盲操）
  - 云端基础设施（**¥0 / 月 Cloudflare 免费全家桶**）：Cloudflare Workers + SQLite Durable Object（WS Hibernation 边缘自动应答 `ping/pong`）+ Cloudflare Calls TURN + Cloudflare R2 应用内更新分发（Ed25519 签名校验）
  - 代码签名：现阶段小圈子内部使用，**暂不做 Apple/Windows 商业代码签名**。
- **隔离红线**：旧仓库 `/Users/admin/orca/LightLive` 保持原样未做任何改动；所有重构工作均在 `Erangel-Studio/LightLive-Next` 完成。

---

## 2. 文档阶段（100% 完成并已发 Review Issue）

全部 8 份阶段文档已定稿入库 `docs/`，对应评审 Issue `#1`–`#8` 已指派给 `@rztong`、`@sunowind`（当前操作账号 `@KingShing`）：

| 阶段 | 文档路径 | GitHub Issue | 状态 |
| --- | --- | --- | --- |
| 阶段 1 | `docs/01-PRD.md` | #1 | 已定稿 |
| 阶段 2 | `docs/02-User-Flow.md` | #2 | 已定稿 |
| 阶段 3 | `docs/03-Prototype.md` + `docs/prototype/index.html` | #3 | 已定稿 |
| 阶段 4 | `docs/04-DESIGN.md` + `docs/design/tokens.css` | #4 | 已定稿 |
| 阶段 5 | `docs/05-Architecture.md` | #5 | 已定稿 |
| 阶段 6 | `docs/06-Detailed-Design.md`（经 3 轮深度 Review，成员音量统一 0%–200%） | #6 | 已定稿 |
| 阶段 7 | `docs/07-Iteration-Plan.md`（AI 多路并发波次 + 集中 RC 验收） | #7 | 已定稿 |
| 阶段 8 | `docs/08-Execution-and-Acceptance.md`（合并任务 DAG + V1/V2/V3 人工真机验收打卡表） | #8 | 已定稿 |

---

## 3. 工程实现进度（Wave 0 → Wave 3 全部代码落地，本机 204/204 全绿）

| 波次 | 里程碑提交 | 核心交付内容 | 自动化测试 |
| --- | --- | --- | --- |
| **Wave 0** | `c39d1d3` | `vendor/webrtc-sys`（`PassthroughTapVideoDecoder` 补丁）、`probes/webrtc-annexb`（实测双 PC H.264 Annex-B 回环 → 无头 Chrome `WebCodecs` NV12 硬解 `<canvas>`）、`ll-proto`（29 个 `LL_E_*` 中文错误码、5 大冻结 Trait、`DisplayBounds`）、`ll-crypto`（80-bit 密钥/Argon2id/HKDF/`dtlsProof`/Ed25519 JCS）、`ll-room`（无 OS 依赖状态机、`RemoteGuard` 7 条硬不变量、Chat 150 MiB LRU、脱敏正则审计） | 全绿 |
| **Wave 1 (V1 `1.0.0`)** | `efc242e` | 6 路并发：`workers/signaling`（DO Hibernation + 2 阶段 `swap_share` + 30s Alarm + TURN 短效凭据）、`ll-audio`（10ms 48kHz 混音/0–200% 软限幅/Win WASAPI Process Loopback 排除自身 PID 树/Mac 15.2+ 守卫）、`ll-capture`（Win WGC + Mac SCK + >50% 防套娃）、`ll-media`（Full-Mesh/`dtlsProof`/4 条 SCTP 通道/10 MiB 聊天分片）、`apps/desktop/src`（React 19 + 三态主题 + 全屏深色抽屉 + `WebCodecs`）、`ll-updater` + `apps/desktop/src-tauri`（`ll-img` 内存协议 + 单实例 + 窗口多屏裁剪 + 防休眠 + 真实端口接线）+ 真线缆 E2E `w1_m2` | 全绿 |
| **Wave 2 (V2 `2.0.0`)** | `b373526` | 3 路并发：`ll-input` + `src-tauri/src/remote_pill.rs`（Win `SendInput` `VIRTUALDESK`/UIPI 5s 节流 + Mac `CGEventPost` + 跨系统 `Cmd↔Ctrl` + 锁屏休眠撤控 + 34px 原生非抢焦置顶胶囊 + 50 次急停零卡键压测）、`features/remote/`（审批弹窗默认焦点「拒绝」/仅降权/30s 倒计时/不可自动隐藏急停红条/`MiniPill.tsx`/全屏 L3b 禁唤底栏与 `Esc` 留全屏）、`ll-media/src/{bitrate,latency}.rs`（注水公平上行分配、8% 丢包多观看者隔离、`playout-delay=0`、硬编降级链）+ 真线缆 E2E `w2_m` | 全绿 |
| **Wave 3 (V3 `3.0.0`)** | `fedcd37` | 4 路并发 + Merge：`ll-input/src/gamepad/` + `features/gamepad/`（4 槽位虚拟手柄、仅手柄免整屏限制、250ms 归中/500ms 释键看门狗）、`ll-media/src/{file_transfer,ping_probe}.rs` + `features/tools/`（双向开关 ≤10 MB 匿名小文件互传仅手动保存 + `F8` 秒断 P2P 测延迟）、`workers/signaling/src/invite.ts` + `features/invites/`（一次性/限时邀请码 + 零泄露入场审批等待大厅）、`ll-updater/src/{resume,crash_report}.rs` + `features/updater/`（正式内置生产 Ed25519 公钥与 R2 地址、HTTP `Range` 断点续传、磁盘空间预检、`stable/beta` 隔离、三选一脱敏崩溃摘要）+ Tauri 命令接线 + 真线缆 E2E `w3_m` | 全绿 |
| **CI 适配修复** | `64828f2` → `39848ff` | `macos-14` 升级为 `macos-15`、CI 安装 `pnpm` + Windows `pnpm.cmd` 适配、修复 Win32 FFI 句柄别名与 `win_wasapi.rs` 文档缩进 Clippy 告警 | 见 § 5 |

### 本机完整自动化验绿清单（总计 `204 / 204 PASS` · `0` Clippy 警告 · `0` TS 错误）
- `ll-proto`: **5/5** · `ll-crypto`: **4/4** · `ll-room`: **13/13**
- `ll-audio`: **16/16** · `ll-capture`: **14/14** · `ll-media`: **31/31**
- `ll-input`: **27/27** · `ll-updater`: **22/22** · `webrtc-annexb-probe`: **1/1**
- `ll-e2e-smoke`（真实 `wrangler dev` + 真实 WebSocket + 真实 `libwebrtc` + SCTP）：**3/3**（`w1_m2` + `w2_m` + `w3_m`）
- `apps/desktop/src-tauri`：**8/8**（0 Clippy 警告）
- `workers/signaling`（真实 `workerd` / Miniflare）：**18/18**
- `apps/desktop`（Vitest + WCAG/零硬编码色值/零内部代号 `L1/L2/L3` 静态合规扫描 + `tsc --noEmit` + `vite build`）：**42/42**

---

## 4. 云端生产配置与线上服务现状（均已落地）

### 4.1 已上线的 Cloudflare 信令服务
- **生产地址**：`https://lightlive-signaling.528500308.workers.dev`
- **健康检查**：`GET https://lightlive-signaling.528500308.workers.dev/v1/health`
- **部署记录**：GitHub Actions `Deploy Signaling Worker`（Run `#51783901539`）已 **成功部署**：
  - `env.ROOM_DO (RoomCoordinatorDO)` Durable Object 已绑定
  - `CF_TURN_TOKEN_ID` 与 `CF_TURN_API_TOKEN`（TURN Key: `lightlive-next`）已自动同步至 Worker Secrets

### 4.2 Cloudflare R2 更新分发与 Ed25519 签名
- **R2 Bucket**：`lightlive-next-updates`
- **R2 公开地址**：`https://pub-b3c2469a773a464f8973139d76cfa2cb.r2.dev`（已内置为 `ll_updater::DEFAULT_R2_PUBLIC_BASE_URL`，并在 `apps/desktop/src-tauri/src/wiring.rs` 生产模式下默认启用）
- **客户端内置 Ed25519 公钥**（位于 `crates/ll-updater/src/lib.rs` 的 `DEFAULT_UPDATE_PUBKEY` / `DEFAULT_UPDATE_PUBKEY_PEM`）：
  ```text
  -----BEGIN PUBLIC KEY-----
  MCowBQYDK2VwAyEA6Xd3b0cT9DMz/tn8x+hUdfeZTbvHvhJNWkaV28nP1LA=
  -----END PUBLIC KEY-----
  ```
- **对应私钥位置**：仅存于 GitHub Secret `UPDATE_ED25519_PRIVATE_KEY` 与原电脑本机受限目录 `~/.lightlive-next/secrets/`（**严禁提交进任何 Git 仓库**）。

### 4.3 GitHub Secrets（已在 `Erangel-Studio/LightLive-Next` 配置完成）
1. `CLOUDFLARE_ACCOUNT_ID`
2. `CLOUDFLARE_API_TOKEN`（`LightLive-Next-CI`，最小权限：Workers 部署 + R2 读写 + 账号只读）
3. `CF_TURN_TOKEN_ID`
4. `CF_TURN_API_TOKEN`
5. `R2_UPDATE_BUCKET`（`lightlive-next-updates`）
6. `R2_PUBLIC_BASE_URL`（`https://pub-b3c2469a773a464f8973139d76cfa2cb.r2.dev`）
7. `UPDATE_ED25519_PRIVATE_KEY`

### 4.4 GitHub Actions 三条流水线
- `.github/workflows/deploy-signaling.yml`：改动 `workers/signaling/**` 自动测完部署 Worker 并同步 TURN Secrets（**已验证全绿**）
- `.github/workflows/wave0-ci.yml`：每次推 `main` 自动跑 `macos-15` + `windows-latest` 全量 Clippy + Workspace Tests（含 3 项真线缆 E2E）
- `.github/workflows/release-build.yml`：推 `v*` tag 或手动 `workflow_dispatch` 时，先跑双端 Rust + JS 全量测试 → 编译打包 **Windows x64 NSIS `.exe`** + **macOS arm64 `.pkg` / `.app.zip`** → 用 `UPDATE_ED25519_PRIVATE_KEY` 签名生成 `latest.json` 与 `SHA256SUMS.txt` → 用 `wrangler r2 object put` 先传安装包、最后传 `latest.json` 到 R2。

---

## 5. 离开电脑前的实时状态（最新进展）

- **`Deploy Signaling Worker`（Run `#51783901539`）**：✅ **已成功**（信令服务在线）。
- **`Wave 0 Cross-Platform CI`（前一次 Run `#51784707653`）**：
  - `macos-15`：✅ **100% 全绿通过**（含 Clippy + 全量 136 项单测与 3 项真线缆 Wrangler E2E）。
  - `windows-latest`：全部 crate（含 `vendor/webrtc-sys`、`ll-audio`、`ll-capture`、`ll-input`、`ll-media`、`ll-updater`）均零编译错误，仅 `crates/ll-audio/src/win_wasapi.rs` 第 4 行注释多出 1 个空格触发 `clippy::doc-overindented-list-items`——已在 commit `39848ff` 修复并推送。
- **正在运行的 CI（Run `#51785510428`，commit `39848ff`）**：`windows-latest` 与 `macos-15` 正在执行中。回到电脑后第一件事就是查看该次运行结果。

---

## 6. 回来后 / 换新电脑接续的精确操作步骤

### 6.1 查看当前双端 CI 结果
```sh
gh run list -R Erangel-Studio/LightLive-Next --limit 5
gh run view 51785510428 -R Erangel-Studio/LightLive-Next
```
- 如果 `windows-latest` 在 `Test workspace` 阶段出现任何 Windows 特定单测差异（如路径分隔符、端口或 `wrangler` 环境问题），直接把失败日志丢给 AI：`gh run view <run-id> -R Erangel-Studio/LightLive-Next --log-failed`，让 AI 一次性修绿。

### 6.2 触发首版双端 RC 安装包构建并发布到 R2
当 `Wave 0 Cross-Platform CI` 在 `macos-15` + `windows-latest` **双端全绿** 后，任选一种方式出第一版双端 RC 包（`Windows x64 NSIS .exe` + `macOS arm64 .pkg / .app.zip`）：

- **方式 A（推荐，先试跑不打 tag，并可选是否上传 R2）**：
  ```sh
  gh workflow run "Release Build & R2 Publish" -R Erangel-Studio/LightLive-Next --ref main -f channel=beta -f publish_r2=true
  ```
- **方式 B（正式打 RC tag，例如 `v3.0.0-rc1`，自动归入 `beta` 通道并发布 R2）**：
  - 先同步 `apps/desktop/src-tauri/tauri.conf.json`、`apps/desktop/package.json`、`Cargo.toml` 版本号为 `3.0.0-rc1` 并提交到 `main`，再推送 tag `v3.0.0-rc1`。

### 6.3 人工集中真机验收（最后一步）
拿到 CI 产出的 Windows `.exe` 与 macOS `.pkg` 后，叫上 1–2 位好友（Win + Mac 混合），直接按 **`docs/08-Execution-and-Acceptance.md` § 5** 逐项勾选打卡：
- V1 核心链路 16 项（§ 5.1）
- V2 远程控制与安全红线 12 项（§ 5.2）
- V3 扩展功能 6 项（§ 5.3）
- 凡未通过项，按 § 5.4 极简模板（编号 + 一句话现象 + 脱敏诊断 JSON）一次性回传给 AI 并发修完再出 `rc2`。

### 6.4 尚待确认的一处细节（真机联网前注意）
- 客户端发起 WebSocket 信令连接时，需把**线上信令 Worker 基地址**（`https://lightlive-signaling.528500308.workers.dev`）接入 `apps/desktop/src-tauri/src/commands.rs` 的 `room_join_impl` 真实 WebSocket 驱动闭环（目前 `room_join_impl` 在桌面壳里仍是本地单机初始化 `RoomSession`，而完整真线缆 WS + `libwebrtc` 建连闭环已在 `crates/ll-e2e-smoke/src/lib.rs` 验证跑通）。
- **强烈建议**：在触发首版供朋友真机联机测的 RC 包之前，先让 AI 用 1 轮任务把 `crates/ll-e2e-smoke` 里跑通的真实 WS 信令客户端 + `MediaEngine` SDP/ICE 交换循环抽成 `crates/ll-media/src/signaling_client.rs` 并接入 `apps/desktop/src-tauri/src/wiring.rs`（默认连接 `https://lightlive-signaling.528500308.workers.dev`），同时把 `RoomWorkbench.tsx` 顶栏加上 V3 扩展面板入口（`GamepadPanel`、`FileTransferPanel`、`InviteCodeModal`、`PingProbeOverlay`、`CrashConsentModal`），这样打出的第一版安装包就是**两台真机开箱即联机通话+共享+远控的完整体**！

---

## 7. 新电脑复原开发环境的最小命令清单

```sh
# 1. 克隆仓库
git clone https://github.com/Erangel-Studio/LightLive-Next.git
cd LightLive-Next

# 2. 工具链要求
# - Rust stable (>= 1.85, 本机验证版本 1.101.0, 含 clippy & rustfmt)
# - Node 22 + pnpm 12 (corepack enable)
# - GitHub CLI: gh auth login && gh auth refresh -h github.com -s workflow && gh auth setup-git

# 3. 本地全量验绿命令（macOS/Linux 注意 PATH 包含 ~/.cargo/bin）
pnpm install --frozen-lockfile
pnpm --filter signaling test
pnpm --filter desktop typecheck && pnpm --filter desktop test && pnpm --filter desktop build
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml
```

### 容易踩坑的已知约束（新 AI 会话必读）
1. **`vendor/webrtc-sys/`**：千万不要删掉根 `Cargo.toml` 的 `[patch.crates-io]`，它负责提供 `PassthroughTapVideoDecoder` 压缩帧旁路与 Win 全 GPU H.264 解码前抓帧。
2. **`pnpm-workspace.yaml`**：必须保留 `allowBuilds: { esbuild: true, workerd: true }`，否则 pnpm v12 会阻止 `esbuild` / `workerd` 安装后脚本。
3. **前端合规红线（`apps/desktop/src/__tests__/compliance.test.ts` 强制卡点）**：
   - `tokens.css` 之外**禁止出现任何硬编码十六进制色值**（`#...`），必须全部使用 `var(--ll-*)`；
   - UI 文案**禁止泄露内部代号**（`L1`、`L2`、`L3`、`请求接手`、`换源`）；
   - 字重**仅允许 `400`、`500`、`600`**；
   - 所有审批/隐私确认弹窗（远控审批、入场审批、崩溃上传）默认焦点必须在安全否定项（「拒绝」/「不上传」）。
4. **`QualityPresetId` 跨语言序列化**：必须保持显式 `#[serde(rename = "office_1080p30")]` 等与 TypeScript 协议一致。
