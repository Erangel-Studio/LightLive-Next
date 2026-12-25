# LightLive-Next 交接：0.1.1 缺陷修复与验收

**范围**：围绕 [#9](https://github.com/Erangel-Studio/LightLive-Next/issues/9)–[#12](https://github.com/Erangel-Studio/LightLive-Next/issues/12) 的首版修复。目标架构及验收定义见 `01-PRD.md`、`05-Architecture.md`、`06-Detailed-Design.md`、`08-Execution-and-Acceptance.md`。产品仍是 0.1.1 开发版，不能用早期 Wave 的组件测试通过替代 RC 真机验收。

## 现况与边界

- 房间进出、重复请求/取消、断网恢复、共享所有权/epoch、跨层错误反馈及权限是 V1 发布红线。以真实双客户端、隔离本地信令及合成数据测试为基础；真实系统屏幕、麦克风和外网需要额外授权与真机证据。
- macOS 音频/ScreenCaptureKit 与 Windows WGC/WASAPI 新增原生接线；Windows 交叉编译不等于真机通过。可用性的硬件及系统权限验收依旧需要真实对应环境。
- V2 远控必须满足整屏、用户明确授权、准确 owner/epoch、真实安全胶囊窗、急停及系统权限；未验证的相对鼠标和拖拽等模式明确受限。不能为避免失败提示而开启不安全路径。系统输入、混合 DPI、锁屏急停及本地输入隔离需真机验收，不能仅凭 50 轮合成测试宣布安全发布。
- 邀请码、文件互传、P2P 延迟探测必须由真实状态及双方同意驱动，拒绝伪造结果。崩溃信息只保存脱敏本地记录、同意后预览，未经部署和授权不上传。虚拟手柄需目标 Windows 驱动及真机验证，不伪报设备可用。
- 更新必须验签、检查所选发布渠道及新版本、校验长度与 SHA-256，安装前核对本实例下载收据，并限制文件位置；通话中安装须显式确认。

## 本地验证命令（运行后记录实际结果）

```sh
pnpm install --frozen-lockfile
pnpm --filter signaling typecheck
pnpm --filter signaling test
pnpm --filter desktop typecheck
pnpm --filter desktop test
pnpm --filter desktop build
pnpm --filter desktop test:e2e
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --nocapture
pnpm --filter desktop test:decode
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml
```

`test:e2e` 需要 Chrome，真实浏览器交互使用 mock IPC；`test:decode` 读取本轮 Rust W0-1 探针生成的真实 H.264 Annex-B 帧，用 Chrome WebCodecs 解码，不代表 macOS WKWebView 或 Windows 真机出画。不要在未生成本轮探针的情况下拿旧临时文件验收。真实 wire 测试使用本地 Wrangler/WebSocket、合成媒体与 SCTP；远控、手柄、权限、实际采播仍以专项验收为准。

## CI 与生产变更

- `wave0-ci.yml`：main/PR/集成分支的 Mac、Windows Rust（包括独立 Tauri manifest）、真实 Chrome decoder、前端/Worker typecheck、测试及 UI 浏览器门禁。
- `deploy-signaling.yml`：**生产 Worker 不再因 main push 直接部署**。新版 TURN 只向已认证入房成员发放中继凭据；旧客户使用公开 STUN 时可能不能中继。先发布兼容新客户端并明确迁移窗口，再由授权人员在 main 上显式确认生产 promotion；工作流验证此准确 SHA 的成功 CI，拒绝过期 SHA。
- `release-build.yml`：发布门禁包含双平台 Rust、JS、浏览器及解码测试。通过源代码 CI 不等于已出包、已签名、已上传 R2 或已完成发布；不得仅因修复分支通过而擅自打 tag/部署生产。
- 本地秘密、私钥、Token、用户隐私文件及房间密钥不进入版本库、测试日志或 Issue。

## 后续验收

以 [#12](https://github.com/Erangel-Studio/LightLive-Next/issues/12) 逐项记录修复提交与复验。请在新包上按 `docs/08-Execution-and-Acceptance.md` 完成机型、硬件和权限要求：V1 16 项、V2 12 项、V3 6 项。至少涵盖 Windows + macOS 混合设备、两种网络/NAT、真实音频与屏幕共享、单/双屏与锁屏、三人弱网、50 次零卡键、资源/延迟以及更新安全；缺失证据标为待验而不是通过。
