# LightLive-Next（轻播重构项目）

本仓库用于从零重构 **轻播（LightLive）**——面向 2–3 人熟人小圈子的轻量级桌面实时语音、屏幕共享与安全远程控制协作工具。

## 环境要求

- **Node.js**：`^22.19.0 || >=24.0.0`（信令 Worker 与 Vitest 池要求，见 [workers/signaling/README.md](workers/signaling/README.md)）
- **pnpm**：`12.30.1`（见 [package.json](package.json) `packageManager`）
- **Rust**：stable（含 `clippy`、`rustfmt`）
- **E2E / 解码测试**：Playwright Chrome（`pnpm --filter desktop exec playwright install chrome`）

## 目录结构

| 路径 | 说明 |
| --- | --- |
| `apps/desktop/` | React + Vite + TypeScript 桌面端前端 |
| `apps/desktop/src-tauri/` | Tauri v2 桌面壳（独立 Cargo `[workspace]`） |
| `crates/ll-*` | Rust 核心 workspace crates（协议、加密、房间状态机、音视频、采集、输入、更新、端到端冒烟） |
| `workers/signaling/` | Cloudflare Workers + Durable Objects 信令服务 |
| `probes/webrtc-annexb/` | Annex-B 原生探针（`publish = false`，独立版本号） |
| `vendor/webrtc-sys/` | 本地 patch 的 `webrtc-sys` C++/cxx-bridge（见 [vendor/webrtc-sys/AGENTS.md](vendor/webrtc-sys/AGENTS.md)） |
| `scripts/` | 版本升级与发布校验脚本（`bump-version.mjs`、`release-quality.mjs`） |

## 常用命令

安装依赖后在仓库根目录执行：

```bash
pnpm install --frozen-lockfile
```

| 分类 | 命令 | 说明 |
| --- | --- | --- |
| 开发 | `pnpm dev` | 启动 Tauri 桌面端开发环境 |
| 开发 | `pnpm dev:pilot` | 启用 `--features pilot` 启动桌面端（调试用） |
| 开发 | `pnpm dev:ui` | 仅启动 Vite 前端（端口 `1420`） |
| 开发 | `pnpm dev:signaling` | 启动本地信令 Worker（`wrangler dev`） |
| 构建 | `pnpm build` | 前端类型检查与 Vite 构建 |
| 构建 | `pnpm build:desktop` | 构建 Tauri 桌面安装包 |
| 检查 | `pnpm typecheck` | 运行所有子包 `typecheck` |
| 检查 | `pnpm clippy` | 对根 workspace 与 Tauri 壳执行 `-D warnings` 检查 |
| 检查 | `pnpm check` | 依次执行 `typecheck`、`test`、`test:release`、`clippy` |
| 测试 | `pnpm test` | 运行所有 JS 子包单元测试 |
| 测试 | `pnpm test:desktop` | 运行桌面前端 Vitest 测试 |
| 测试 | `pnpm test:signaling` | 运行信令 Worker Miniflare 测试 |
| 测试 | `pnpm test:e2e` | 运行 Playwright 浏览器 UI 测试 |
| 测试 | `pnpm test:decode` | 运行 Playwright WebCodecs 原生帧解码测试 |
| 测试 | `pnpm test:release` | 运行版本升级与发布校验脚本测试 |
| 测试 | `pnpm test:rust` | 运行根 Rust workspace 测试 |
| 测试 | `pnpm test:tauri` | 运行 Tauri 桌面壳 Rust 测试 |
| 测试 | `pnpm test:rtc` | 一键隔离 RTC 回归（双端真实协议、合成媒体、桌面指令和浏览器解码） |
| 版本 | `pnpm version:check` | 校验受跟踪版本清单与可选 tag 是否一致 |
| 版本 | `pnpm version:bump <spec>` | 升级版本并同步两份 `Cargo.lock`（支持 `--dry-run`、`--no-lock`） |

## 自动 RTC 回归

在 macOS 或 Windows 安装项目依赖及 Chrome（`pnpm --filter desktop exec playwright install chrome`）后，运行：

```bash
pnpm test:rtc
```

脚本串行运行原生媒体/采集/音频/输入测试、真实本地 Wrangler + WebRTC 双端冒烟（共享交接、远控授权/撤销、多观看者隔离、聊天和文件）、新鲜原生 H.264 帧解码、Tauri 原生壳、前端及浏览器交互检查。不加入生产房间，不模拟系统级按键注入，不打开物理麦克风或屏幕共享；合成媒体及 mock 输入不代表两台实体电脑上的性能。失败立即返回非零，报告在 `target/rtc-regression/report.json`，其中包含真实授权路径的 16 次本机 SCTP Ping/Pong 往返采样（P50/P95/P99 与丢包率），不是实体远控点击到屏幕回显延迟。每次原生 H.264 测试使用独立临时目录，防止上一次的帧被误当作本次通过证据。

每次推 main，现有 Windows CI 自动覆盖原生 workspace、Tauri 桌面壳与真实本地 RTC 冒烟；在 GitHub Actions 的 **RTC Regression (on demand)** 选择 Run workflow，可在 macOS ARM64 与 Windows 同时回归，不需朋友操作。按需触发避免每次小改动重复耗用 Mac runner 分钟数。实际 GPU 硬编码、OS 权限面板、扬声器回声与真实跨设备输入到回显延迟仍需物理设备验收。

## 版本升级与发布

```bash
pnpm version:bump patch --dry-run   # 预览补丁版本升级
pnpm version:bump patch             # 或 minor / major / 0.2.0-beta.1
pnpm version:check                  # 校验版本一致性与发布通道（stable / beta）
```

`version:bump` 会同步以下清单与锁文件（`probes/webrtc-annexb/Cargo.toml` 独立维护，不随主版本联动）：

- `Cargo.toml`（`[workspace.package].version`）与 `Cargo.lock`
- `apps/desktop/src-tauri/Cargo.toml` 与 `apps/desktop/src-tauri/Cargo.lock`
- `apps/desktop/src-tauri/tauri.conf.json`
- `apps/desktop/package.json`
- `workers/signaling/package.json`

准备发版时手动创建并推送 tag（例如 `git tag -a v0.1.2 -m "LightLive v0.1.2"`），由 [.github/workflows/release-build.yml](.github/workflows/release-build.yml) 执行多平台构建、签名校验与发布。CI 与信令部署详见 [.github/workflows/wave0-ci.yml](.github/workflows/wave0-ci.yml) 和 [.github/workflows/deploy-signaling.yml](.github/workflows/deploy-signaling.yml)。

AI 编码代理协作规范见 [AGENTS.md](AGENTS.md)。

## 项目推进流程与文档目录

本项目按标准软件工程流程分阶段产出并评审：

1. **PRD（产品需求文档）**：[docs/01-PRD.md](docs/01-PRD.md)
2. **用户流程图**：[docs/02-User-Flow.md](docs/02-User-Flow.md)
3. **页面原型**：[docs/03-Prototype.md](docs/03-Prototype.md) · [在线/离线交互原型](docs/prototype/index.html)
4. **UI 设计稿（AI-Native 三件套）**：[docs/04-DESIGN.md](docs/04-DESIGN.md) · [tokens.css](docs/design/tokens.css) · [tokens.json](docs/design/tokens.json) · [高保真定妆标杆](docs/design/northstar.html)
5. **技术选型与系统架构**：[docs/05-Architecture.md](docs/05-Architecture.md)
   - *门禁：核心底层风险 PoC 验证（4 项真机探针，详见架构文档 § 8）*
6. **核心模块与协议详细设计（AI 编码契约）**：[docs/06-Detailed-Design.md](docs/06-Detailed-Design.md)
7. **迭代计划（AI 并发波次版）**：[docs/07-Iteration-Plan.md](docs/07-Iteration-Plan.md)
8. **AI 并发施工任务单与 RC 验收标准**：[docs/08-Execution-and-Acceptance.md](docs/08-Execution-and-Acceptance.md)（合并原开发任务清单与验收标准，原静态测试计划/测试用例改为各 Agent 随代码强制交付的自动化活测试 + RC 真机打卡表）

### macOS 本地打包与录屏权限

本地快速迭代使用：

```bash
pnpm build:desktop:local
```

这条命令统一启用三层优化：

- 前端：仍运行 TypeScript 检查与 Vite 构建；仅在文件路径或内容变化时替换 `dist`，避免 Tauri 因时间戳变化而无效重编。
- Rust：默认使用独立持久目录 `apps/desktop/src-tauri/target/local-incremental`，启用 release 增量编译，以缩短反复修改代码后的打包时间。
- WebRTC C++：若本机已安装 `sccache`（macOS 可用 `brew install sccache`），自动使用它缓存 clang++ 编译的桥接单元并设置 `SCCACHE_BASEDIRS`（默认为当前 `CARGO_TARGET_DIR`），使跨 target 目录也能命中缓存；没有缓存工具则正常编译。
- 官方 `libwebrtc` 预编译包：按 `triple + WEBRTC_TAG`（读取自 `Cargo.lock` 锁定的 `webrtc-sys-build`）复用 `~/Library/Caches/LightLive/webrtc/` 下已校验完整的官方静态库与头文件（通过既有的 `LK_CUSTOM_WEBRTC`），避免新 `CARGO_TARGET_DIR` 或切换 profile 时重复下载/解压；首次缺失时仍走 `webrtc-sys-build` 原有下载，成功后克隆一份写入共享缓存。

首次使用会建立独立缓存，可能需要完整编译。后续无需重复配置；显式设置的 `CARGO_TARGET_DIR`、`CARGO_PROFILE_RELEASE_INCREMENTAL`、`CXX`、`SCCACHE_BASEDIRS` 和 `LK_CUSTOM_WEBRTC` 仍优先。可用 `CXX=/usr/bin/clang++ pnpm build:desktop:local` 禁用新增 C++ 缓存。切换编译设置可能触发一次重编。

快速模式仅用于 macOS 本地功能测试，仍进行完整应用签名验证；正式发布和性能验收使用正常 release（`pnpm build:desktop`），CI 与默认 Rust 工具链保持不变。

请使用 `pnpm build:desktop` 构建并校验完整 macOS `.app`。如果没有配置
Developer ID 证书/签名身份，本地构建会优先识别本机钥匙串中名为 `LightLive Local Development Signing` 的专用代码签名身份，若没有才使用 ad-hoc 签名。它仅适用于本地开发，私钥留在本机，不能用于分发或公证；CI 与显式 Apple 签名设置不受影响。固定签名身份后需首次手动授权，后续构建保持相同应用身份。
必须将完整、通过签名校验的 `LightLive.app` 替换安装包，不要单独覆盖
`Contents/MacOS/lightlive-desktop`（否则 Bundle 签名失效，macOS TCC 可能拒绝录屏，
即使系统设置中仍显示旧记录已开启）。

ad-hoc 签名的代码需求会随构建变化。若新版本无法录屏，先退出 LightLive，检查
「系统设置 → 隐私与安全性 → 录屏与系统录音」中的实际应用记录，必要时由用户移除旧记录、
添加新安装的 `/Applications/LightLive.app` 并授权，重开应用后再次验证。
正式长期分发应使用稳定的 Developer ID 签名及公证；不要绕过 TCC。
