# AGENTS.md

LightLive-Next（轻播）是面向 2–3 人熟人小圈子的桌面实时语音、屏幕共享与安全远程控制协作工具。修改代码前先阅读本文件；涉及对应子目录时同时遵守下方的嵌套文档。

## 嵌套指南与局部规范

- **C++ / cxx-bridge 原生层**：[vendor/webrtc-sys/AGENTS.md](vendor/webrtc-sys/AGENTS.md)（`shared_ptr`/`weak_ptr` 生命周期、确定性 teardown、`BridgeException` 错误传递规则）。
- **信令 Worker 契约**：[workers/signaling/README.md](workers/signaling/README.md)（TURN 认证、断线码 `4006`/`4000` 与身份保留、队列/载荷上限、Node 运行时要求）。
- **仓库内置技能**：`.agents/skills/`（Rust、Tauri v2、`unsafe` 检查相关规范，按需查阅）。

## 仓库结构

- `apps/desktop/`：React 19 + Vite + TypeScript 桌面端前端（Vitest 单测 + Playwright E2E/解码测试）。
- `apps/desktop/src-tauri/`：Tauri v2 桌面壳。**注意它是独立的 Cargo `[workspace]`**，不隶属根 `Cargo.toml`，检查和测试必须带 `--manifest-path apps/desktop/src-tauri/Cargo.toml`。
- `crates/`（根 Cargo workspace，成员版本统一继承 `version.workspace = true`）：
  - `ll-proto`：纯协议类型、错误码、二进制编解码与跨 crate Trait 端口；**严禁引入 OS 或网络运行时依赖**。
  - `ll-room`：确定性房间状态机、远程控制守卫、临时聊天 LRU 存储与脱敏诊断；**严禁引入 OS、网络或异步运行时依赖**。
  - `ll-crypto`：Argon2id + HKDF 密钥派生（Drop 清零）与 DTLS 指纹绑定。
  - `ll-audio`：无回声音频采集、10ms 混音与 3A 桥接。
  - `ll-capture`：屏幕/窗口采集（Win WGC / Mac SCK）与防镜像检测。
  - `ll-media`：基于 `libwebrtc 0.5.2` 的 WebRTC 媒体与 SCTP DataChannel 引擎。
  - `ll-input`：原生远程键鼠/手柄注入、节流、锁屏/休眠保护与迷你控制胶囊几何换算。
  - `ll-updater`：基于 Ed25519 校验、仅 HTTPS 的 R2 应用内更新器。
  - `ll-e2e-smoke`：拉起真实 `wrangler dev` 的双端无头 E2E 冒烟测试。
- `probes/webrtc-annexb/`：Annex-B 原生探针（`publish = false`，独立版本号 `0.1.0`）。
- `workers/signaling/`：Cloudflare Workers + Durable Objects 信令服务。
- `scripts/`：版本升级（`bump-version.mjs`）与发布校验/R2 发布（`release-quality.mjs`）。
- `docs/`：PRD、流程图、原型、设计规范、架构与详细设计文档（`docs/01-*` 至 `docs/08-*`）。

## 常用命令

优先使用根目录 [package.json](package.json) 脚本：

```bash
# 开发
pnpm dev                 # Tauri 桌面端
pnpm dev:pilot           # Tauri 桌面端（--features pilot，仅 debug 启用）
pnpm dev:ui              # 仅 Vite 前端（1420）
pnpm dev:signaling       # 本地信令 Worker（wrangler dev）

# 检查与测试
pnpm typecheck           # 全部 JS 子包 tsc --noEmit
pnpm test                # 全部 JS 子包单测
pnpm test:release        # scripts/*.test.mjs（node --test）
pnpm test:e2e            # Playwright 浏览器 UI 测试（需先安装 Chrome）
pnpm test:decode         # Playwright WebCodecs 解码门禁（需先安装 Chrome）
pnpm test:rust           # cargo test --workspace
pnpm test:tauri          # cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml
pnpm clippy              # 根 workspace + Tauri 壳（均启用 -D warnings）
pnpm check               # typecheck + test + test:release + clippy

# 版本与构建
pnpm version:check       # 校验版本一致性与发布通道
pnpm version:bump patch  # 或 minor / major / x.y.z[-prerelease]（支持 --dry-run / --no-lock）
pnpm build               # 前端类型检查与构建
pnpm build:desktop       # Tauri 桌面打包
```

- Windows 下排查信令 Worker WebSocket 集成时，运行 `pnpm --filter signaling exec vitest run --configLoader runner`（见 [wave0-ci.yml](.github/workflows/wave0-ci.yml)）。
- Windows MSVC 链接静态 `libwebrtc.lib` 需要 `+crt-static`，已在 [.cargo/config.toml](.cargo/config.toml) 配置，勿随意移除。

## 编码与安全约束

- **最小改动**：只改任务直接相关的代码，不做无关重构或顺手格式化。
- **零警告与防削弱**：Rust 代码须通过 `clippy --all-targets -- -D warnings`；禁止通过删/跳测试、`@ts-ignore`、`#[allow(...)]` 掩盖真实问题。
- **分层边界**：保持 `ll-proto`、`ll-room` 的纯核心属性，平台 API 与异步 I/O 放在对应实现 crate 或 `apps/desktop/src-tauri`。
- **并发与生命周期**：跨房间/代际（generation/epoch）的异步回调、媒体管线、重连与控制授权必须做好 fencing 与确定性清理；改动 `vendor/webrtc-sys` 时严格遵守其 `AGENTS.md`。
- **安全 fail-closed**：
  - 不得绕过签名校验（`crates/ll-updater` 中 `DEFAULT_UPDATE_PUBKEY` 是唯一信任根）、权限检查或速率/载荷上限。
  - 禁止将 `resumeToken`、TURN 凭证、签名私钥或 `Authorization` header 写入日志或交给无关工具。
  - macOS 打包改动必须通过 `apps/desktop/src-tauri/scripts/verify-macos-bundle.sh` 对 `Info.plist`、hardened runtime 与麦克风 entitlement 的校验。

## 版本、发布与验证约定

- **版本同步**：使用 `pnpm version:bump` 同步 5 份清单（根 `Cargo.toml`、`apps/desktop/src-tauri/Cargo.toml`、`apps/desktop/src-tauri/tauri.conf.json`、`apps/desktop/package.json`、`workers/signaling/package.json`）及两份 `Cargo.lock`；[release-quality.mjs](scripts/release-quality.mjs) 的 `checkVersions` 在 CI 中校验 `frontend` / `workspace` / `desktop` 与 tag 一致性及通道匹配（预发布 → `beta`，正式版 → `stable`）。
- **验证证据**：改动后运行受影响的检查并汇报真实结果；无法执行的平台/真机/浏览器门禁须明确标注未验证原因，不得视为通过。
- **Git 与发布**：默认停留在本地改动；除非用户明确要求，不要执行 `git push`、创建/推送发布 tag、修改远程 R2 或触发信令 Worker 部署。
