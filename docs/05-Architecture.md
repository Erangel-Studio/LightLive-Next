# 轻播（LightLive-Next）技术选型与系统架构文档

| 文档属性 | 内容 |
| --- | --- |
| **文档阶段** | 阶段 5：技术选型与系统架构（**一次到位终态 · ¥0 免费云端 · 零过渡双栈**） |
| **适用范围** | 完整覆盖 PRD 终态目标（房间底座 · 3A 常驻语音 · 临时聊天 · 2K60/4K60 多观看者隔离共享 · 安全远控 · 手柄扩展），V1/V2/V3 在**同一套终态架构**上增量交付，绝不写过渡方案再推倒重来 |
| **上游基线** | [01-PRD.md](01-PRD.md) · [02-User-Flow.md](02-User-Flow.md) · [03-Prototype.md](03-Prototype.md) · [04-DESIGN.md](04-DESIGN.md) |
| **文档边界** | 本文档冻结**全栈技术选型（ADR）、系统进程骨架、统一音视频/渲染/远控管线、安全隐私边界、跨平台能力矩阵与前置 PoC 门禁**；具体的仓库目录、协议 JSON/Struct Schema、状态机真值表与错误码归入阶段 6 [06-Detailed-Design.md](06-Detailed-Design.md)，避免文档重叠与漂移。 |

---

## 1. 架构目标与选型原则

轻播面向 **2–3 人熟人 / 同事小圈子（国内网络为主）**，是一款 **2K / 4K 桌面端**实时协作工具。架构选型坚持四条务实原则：

1. **一次到位，绝不做过渡双栈**：从第一天起搭建终态单一核心，不做“前期浏览器 WebRTC 凑合、后期另起第二套底层”的返工设计。
2. **站在工业级引擎肩膀上，最省事且最稳**：不手搓弱网抗丢包与三家显卡驱动兼容，也不硬塞外部守护进程（Sunshine / Moonlight）；直接进程内嵌预编译原生 **`libwebrtc`**，窗口内渲染选用最省事的 **`WebCodecs` `<canvas>` 硬解**，把精力 100% 聚焦在轻播的核心体验。
3. **真正 ¥0 / 月零运维基础设施**：全量跑在 **Cloudflare 免费全家桶**（Workers + Durable Objects Hibernation + Realtime TURN 1 TB/月 + R2 10 GB）上，不买服务器、不维护两套信令代码；小圈子自用暂不做昂贵代码签名与企业级 GPL 合规阻塞，保留未来无痛接入扩展口。
4. **轻量化与关窗即毁**：拒绝捆绑 ~110 MB 独立 Chromium + Node.js；目标安装包 **25–35 MB**、空闲内存 **70–110 MB**、冷启动 **< 450 ms**，关闭窗口即彻底退出零驻留。

| 终态核心指标 | 目标基线 |
| --- | --- |
| **端到端延迟（国内 P2P 直连 RTT ≤ 30 ms）** | 办公键鼠远控 P95 ≤ 180 ms；游戏 2K60/4K60 远控 P95 ≤ 100 ms（调优目标 45–80 ms） |
| **安全急停与失联响应** | 急停 / 撤权释键 ≤ 100 ms（引擎目标 ≤ 20 ms）；失联 ≤ 2 s 自撤；手柄断连 ≤ 250 ms 归中 |
| **资源占用与成本** | 安装包 ~25–35 MB；空闲内存 ≤ 110 MB；2K60 发送端 CPU ≤ 15%；云端月成本 **¥0** |
| **目标平台** | Windows 10/11 (x64)、macOS 13+ (Apple Silicon)；2K/4K 100%–200% DPI 桌面优先 |

---

## 2. 全栈技术选型总览与关键决策（ADR）

### 全栈选型速查表

| 架构层次 | 终态选型 | 选型理由与工程收益 |
| --- | --- | --- |
| **1. 桌面应用壳** | **Tauri v2**（Rust 单核心 + 系统 WebView2 / WKWebView 纯 UI 壳） | 安装包 ~25–35 MB、冷启 < 450 ms、关窗全毁；WebView 不碰麦克风/录屏/指针锁，双端零核心能力分裂 |
| **2. 前端 UI 层** | **React 19 + TypeScript + Vite + Zustand + Radix UI Primitives + `lucide-react` + `tokens.css`** | 零损耗直连阶段 4 AI-Native 设计规范；Radix 无样式原语开箱实现 WCAG 2.2 AA 焦点与键盘导航 |
| **3. 音视频与 P2P 唯一内核** | **预编译原生 `libwebrtc`**（Rust `libwebrtc` crate，自动拉取 Win x64 / Mac arm64 静态库，纯 P2P 不绑第三方服务端） | 免本地编译 C++；开箱复用 Google 十年打磨的 3A、ICE/TURN 穿透、N/A/I/Apple 硬编硬解、GCC 拥塞控制与双观看者独立码控；配 `playout_delay=0` 实现游戏级低延迟；单连接承载全业务 |
| **4. 防回声音频采集与路由** | **Win WinMM 语音 I/O / WASAPI Process Loopback** + **Mac CoreAudio / SCK 单应用音** + Rust 10ms 混音 → 显式 `libwebrtc` APM（AEC3/NS/AGC2） | 硬件级排除轻播自身队友语音防回声；每成员 0–200% 独立调音、共享音分路控音、热插拔 `<20ms` 原子切输出 |
| **5. 屏幕采集与窗口内渲染** | **采集**：Win `WGC/DXGI` · Mac `ScreenCaptureKit`（含预览缩略图与多屏坐标）<br>**渲染**：**WebView 内 `WebCodecs VideoDecoder → <canvas>` 硬件解码**（Rust 仅传压缩后 H.264/HEVC 帧 ≤ 1.5 MB/s） | **最省事且最稳**：无需折腾透明窗与原生图形层，缩放/全屏/白黑肤/320px 抽屉/弹窗 100% DOM 严丝合缝零闪烁，4K60 硬解上屏仅 4–8 ms |
| **6. 安全远控与原生输入** | **急停热键**：复用 **`tauri-plugin-global-shortcut`**（Fail-Closed）<br>**控制端鼠标锁**：复用 **Tauri `set_cursor_grab`** + 原生 `dx/dy` 增量<br>**被控端键鼠注入**：**~400 行 Rust 薄封装直调 `SendInput` / `CGEventPost`**（借鉴 RustDesk 键码表与旧版实践，不用 `enigo` 黑盒）<br>**安全守卫**：移植旧版验证过的纯 Rust **`RemoteGuard`** + Tauri 34px 非抢焦置顶胶囊<br>**V3 手柄**：复用 **`gilrs`**（采集）+ **`vigem-client`**（Win 被控注入） | 标准件 100% 复用成熟 Rust crate，核心注入层保持 ~400 行透明可控，彻底规避黑盒库在双屏负坐标、游戏 Scancode 与零卡键追踪上的暗坑 |
| **7. 云端信令与 NAT 穿透** | **唯一 1 套 Cloudflare 免费全家桶**：Workers Free + **Durable Objects（WebSocket Hibernation）** + **Realtime TURN（1 TB/月免费）** | **¥0 / 月、零运维**；国内家用宽带 80%–90% 走国内 P2P 直连（15–40 ms），少数打洞失败由免费 1 TB TURN 兜底；客户端高级设置留自定义信令/TURN 扩展口 |
| **8. 打包与安全更新** | **Tauri Bundler + GitHub Actions + Cloudflare R2（10 GB 免费）**，清单强制 **`Ed25519` 签名 + `SHA-256`** 校验 | 现阶段小圈子自用**不做收费代码签名/公证**（首次多点两下放行，CI 保留签名开关）；应用内更新靠 `Ed25519 + SHA-256` 保证安全防篡改 |

---

### 核心决策深度说明

#### ADR-1：为什么淘汰 Sunshine/Moonlight、纯手搓 `str0m` 与 Electron？
- **淘汰 Sunshine + Moonlight**：① 原生不支持公网 NAT 穿透（47984–48010 端口跨网无法直连，需逼大家组网或手搓隧道）；② 天生 1 对 1 架构，与“2 人同看 + 弱网独立隔离 + 原子换人共享”拧巴；③ 外部独立守护进程，难做关窗即毁与语音/聊天单连接融合。
- **淘汰 `str0m` 纯手搓视频管线**：从零手搓三家显卡硬编驱动适配（NVENC/AMF/QSV）、HDR→SDR、Jitter Buffer 与弱网抗丢包码控周期不可控，3 人团队没必要重复造 Google 十年造好的轮子。
- **淘汰 Electron**：捆绑 ~110 MB Chromium + Node.js 三层运行时，与“轻播”轻量基因不符；改由 Rust 统一接管音视频和原生输入后，Tauri v2 已完全免疫 WKWebView 媒体短板。

#### ADR-2：`libwebrtc` + `WebCodecs <canvas>` 渲染的关键工程约束（防坑铁律）
1. **严禁向 WebView 传输未压缩像素帧**：4K60 未压缩 `I420/RGBA` 带宽高达 **~700 MB/s**，跨 IPC 会瞬间拖垮渲染进程。Rust 侧必须在解码前旁路出**压缩后的 H.264 / HEVC 帧**（4K60 满码率仅 **≤ 1.5 MB/s**），经 Tauri v2 二进制 `Channel` 推入 WebView，交给系统原生 **`WebCodecs VideoDecoder`（`optimizeForLatency: true`）** 直接硬件解码画到 `<canvas>`。
2. **游戏级低延迟调优**：开启 `playout-delay` RTP 扩展 `min=0, max=0` 关闭默认缓冲、关闭 B 帧重排、按档位配置 `degradation_preference`（办公保分辨率 `detail`，游戏保帧率 `motion`），局域网/国内直连端到端延迟控制在 **45–80 ms**。
3. **双观看者避免无谓双倍编码**：房间最多 2 位观看者。当两位观看者画质档位一致且均无弱网丢包时，优先验证通过 `NativeVideoSource::new_encoded` 共享单路硬编结果扇出（或在 PoC-1 实测双 `PeerConnection` 并行硬编的 GPU 负载）；仅当某位观看者弱网或主动选低档时独立编码降级，实现真正的弱网隔离且不白烧显卡。
4. **PoC-2 退路预案**：若 PoC-2 实测所选 `libwebrtc` 版本在不改 C++ 的前提下难以直接取出解码前压缩帧，则明确记录备选渲染路径（小改 `webrtc-sys` 暴露编码帧旁路，或评估本地零拷贝上屏方案），避免编码中途返工。

#### ADR-3：为什么只保留 1 套 Cloudflare 免费全家桶，且国内体验依然靠谱？
- **理解清楚“信令延迟”与“媒体延迟”的区别**：
  - 80%–90% 的国内家用宽带场景下，Cloudflare Workers + Durable Objects **只在进房握手和状态切换那一下参与**；建连后语音、4K60 画面、聊天、远控全部走**国内运营商 P2P 点对点直连（15–40 ms）**，完全不绕海外！
  - 仅在 10%–20% 的双对称 NAT / 严格企业防火墙打洞失败时，才自动降级走 **Cloudflare Realtime TURN（每月免费 1 TB 流量）** 兜底保连通；客户端高级设置预留自定义 TURN 地址，未来如有朋友在严格内网需要极低中继延迟，可随时挂载自备中继节点，平时零成本、零维护两套服务端代码。
- **免费额度保鲜关键设计**：Durable Object 必须启用 Cloudflare **WebSocket Hibernation API**——房间静默/挂机期间自动休眠，仅在有信令消息到达时唤醒几毫秒，将月度 `GB-seconds` 消耗压到近乎为零，确保 2–3 人小圈子长期稳稳停留在免费额度内。

#### ADR-4：现阶段免代码签名下的实用工程应对
- **Windows**：不买昂贵 EV/OV 证书，小圈子首次运行点击 SmartScreen「更多信息 → 仍要运行」；应用内自动更新由我们自己的 **`Ed25519` 非对称清单签名 + `SHA-256` + 大小校验**确保安全不被篡改。
- **macOS**：暂不办 $99/年公证，首次安装按提示在“隐私与安全性”点击「仍要打开」。针对**无公证签名下升级覆盖后 macOS“屏幕录制/辅助功能”权限易失效**的已知痛点：
  - 构建统一固定 `Bundle ID` 并采用一致的团队本地自签标识减少哈希变动；
  - 应用内置“权限向导”启动即检测权限状态，失效时给出一步直达系统设置页的清晰引导。

#### ADR-5：远控与输入的“复用 vs 自研”最佳边界
- **直接复用的成熟标准件（不重复造轮子）**：
  - **全局急停热键**：`tauri-plugin-global-shortcut`（Tauri 官方插件，底层 `global-hotkey`，注册冲突即返错，天然支持 Fail-Closed）；
  - **控制端游戏鼠标锁**：复用 Tauri 窗口原生 `set_cursor_grab` / `set_cursor_visible` 配合轻量原生 `dx/dy` 增量事件，彻底绕开 `WKWebView` 指针锁限制与浏览器提示横幅；
  - **V3 游戏手柄**：控制端复用 `gilrs`（Win/Mac 跨平台读取）+ Windows 被控端复用 `vigem-client`（虚拟最多 4 路 Xbox 360 / DS4 手柄）；
  - **安全守卫状态机**：直接将旧版轻播经过完整单测验证的 `remote_guard` 状态机逻辑（30s TTL、2s 租约、降权不可提权、急停 `epoch++`、零卡键 `PressedStateTracker`）移植为纯 Rust 无 OS 依赖模块。
- **为什么键鼠注入采用 ~400 行原生薄封装而不直接套 `enigo`？**
  - 本项目仅覆盖 Win + Mac（无需背 Linux X11/Wayland 历史包袱），直接用 `windows-rs` (`SendInput`) + `core-graphics` (`CGEventPost`) 总代码量仅 ~400 行（Web 键码映射直接借鉴 RustDesk），却能 100% 透明精准控制**多屏负坐标与单屏物理钳制**、**34px 胶囊区域防点击过滤**、**游戏硬件 Scancode 与原始相对增量**以及**与 `PressedStateTracker` 的零卡键协同**，排错比绕过 `enigo` 黑盒内部状态更省心、更稳。

---

## 3. 系统总体架构与进程模型

轻播在每台桌面设备上运行为 **“单一 Rust 原生核心进程 + 极薄声明式 WebView UI”**，关窗即按序彻底销毁，零托盘驻留、零后台守护进程：

```mermaid
flowchart TB
    subgraph LocalApp["LightLive-Next 桌面应用（Tauri v2 · 单一 Rust 进程 · 关窗即全毁）"]
        direction TB
        subgraph UILayer["WebView 纯 UI 与渲染层（React 19 + TS + tokens.css + Radix + Lucide）"]
            MainUI["主窗口 UI（大厅 / 房间工作台 / 聊天栏 / 弹窗 / 全屏 HUD）"]
            CanvasDec["WebCodecs VideoDecoder → <canvas><br/>（原生硬件解码 · 与 DOM/主题/抽屉 100% 严丝合缝）"]
            MiniPill["独立辅助窗（仅 L3 后台按需唤起）<br/>34px 系统置顶非抢焦迷你控制条（实时上报 PillRect）"]
        end

        subgraph NativeCore["Rust 统一原生核心（Single Source of Truth）"]
            AppMgr["应用与窗口中枢<br/>单实例锁 / 2K4K DPI 窗口记忆 / 防休眠 / 三态主题 / Ed25519 安全更新"]
            RoomCtrl["房间状态机与安全底座<br/>Argon2id+HKDF 密钥派生 / WSS 信令客户端 / 聊天内存管控 / 脱敏诊断"]
            AudioIO["原生音频与防回声路由<br/>Win WASAPI(排自身环回) · Mac CoreAudio/SCK 15.2+ 单应用音 / 10ms 混音 / 电平环"]
            ScreenCap["屏幕 / 窗口采集器<br/>Win WGC/DXGI · Mac ScreenCaptureKit（缩略图预览 / 单屏坐标 / 防套娃检测）"]
            WebRTC["预编译原生 libwebrtc 引擎（进程内统一媒体与传输栈）<br/>显式 WebRTC APM 3A · Opus · 硬编硬解 · GCC/NACK/FEC · playout_delay=0<br/>每队友唯一 P2P 连接：语音 RTP + 共享音 RTP + 视频 RTP + 聊天/远控/文件 SCTP"]
            RemoteGuard["RemoteGuard 安全守卫与原生输入<br/>原生 Raw Input 相对鼠标 / 急停 Fail-Closed / 2s 看门狗 / 锁屏监听 / 单屏钳制 / 零卡键注入"]
        end

        MainUI <-->|"Tauri Typed IPC"| AppMgr
        MainUI <-->|"状态快照 / 交互意图"| RoomCtrl
        WebRTC -->|"Tauri 二进制 Channel（仅压缩 H.264/HEVC 帧 ≤1.5MB/s）"| CanvasDec
        MiniPill <-->|"暂停 / 急停 / PillRect"| RemoteGuard

        RoomCtrl <--> AudioIO
        RoomCtrl <--> ScreenCap
        RoomCtrl <--> WebRTC
        RoomCtrl <--> RemoteGuard
        AudioIO <--> WebRTC
        ScreenCap --> WebRTC
        RemoteGuard <--> WebRTC
    end

    subgraph CloudInfra["Cloudflare 免费全家桶（¥0 / 月 · 零数据库 · 零运维）"]
        Workers["Cloudflare Workers Free<br/>入口限流 + 动态签发短效 TURN 凭据"]
        DO["Durable Objects（SQLite Free + WS Hibernation）<br/>每房独立内存协调器（全员离房自动休眠销毁）"]
        TURN["Cloudflare Realtime TURN<br/>（1,000 GB/月免费 · 仅对称 NAT 兜底中继）"]
        R2["Cloudflare R2<br/>（10 GB 免费 · Ed25519 签名 latest.json + 安装包）"]
    end

    subgraph Peers["同房其他成员（1–2 人 · Full-Mesh P2P）"]
        PeerB["成员 B"]
        PeerC["成员 C"]
    end

    RoomCtrl <-->|"WSS（仅 room_id / SDP / ICE / 状态 epoch）"| Workers --> DO
    AppMgr -.->|"HTTPS 只读检查与下载更新"| R2
    WebRTC <==>|"唯一 DTLS-SRTP + SCTP 加密 P2P 隧道（80%–90% 走国内直连）"| Peers
    WebRTC -.->|"仅 10%–20% 双对称 NAT 密文中继"| TURN
```

---

## 4. 核心子系统管线架构

### 4.1 音频治理与防回声管线（L1 常驻 · 全双端一致）

```mermaid
flowchart LR
    Mic["本机麦克风<br/>WASAPI / CoreAudio"] --> APM["libwebrtc APM（External ADM 模式）<br/>AEC3 + NS + AGC2"]
    MixRef["本机最终混合输出参考帧<br/>（含时钟漂移重采样对齐）"] -.-> APM
    APM --> MicCtrl["麦克风增益 + 闭麦门控 + RMS 电平（节流推送 UI）"]
    MicCtrl --> VoiceTrack["Voice Track (Opus 48kHz)"]

    ShareAudio["共享声音采集<br/>Win: WASAPI 排自身进程环回<br/>Mac 15.2+: SCK 单应用 PCM"] --> ShareGain["发送端共享音增益 (0%–100%)"]
    ShareGain --> ShareTrack["ShareAudio Track (Opus 48kHz)<br/>NativeAudioSource(queue=0)"]

    VoiceTrack --> P2POut["libwebrtc P2P 发送"]
    ShareTrack --> P2POut

    P2PIn["libwebrtc P2P 接收"] --> PeerPCM["队友语音流 × (1–2)"]
    P2PIn --> SharePCM["远程共享声音流"]

    PeerPCM --> PeerVol["每成员独立增益 (0%–200% / 本地静音)"]
    SharePCM --> RecvShareVol["本机共享音独立增益"]

    PeerVol --> MasterMixer["Rust 10ms 实时混音器"]
    RecvShareVol --> MasterMixer
    MasterMixer --> MixRef
    MasterMixer --> OutDev["选定扬声器 / 耳机<br/>（热插拔监听 + <20ms 原子切换）"]
```

- **闭麦断网安全铁律**：网络闪断重连期间允许点击闭麦，重连恢复后强制维持闭麦，绝不自动开麦；未主动点击开麦前绝不触发系统麦克风权限弹窗。

---

### 4.2 2K60 / 4K60 屏幕共享与双观看者隔离渲染管线（L2 / M5）

```mermaid
flowchart TB
    subgraph Host["分享者（Host）"]
        Cap["OS 原生采集<br/>Win: WGC/DXGI · Mac: ScreenCaptureKit<br/>（缩略图预览 + 单屏整屏防套娃检测）"]
        Source["libwebrtc NativeVideoSource<br/>6 档预设（1080p30 默认 → 4K60 12Mbps）"]
        Cap --> Source

        subgraph PC_A["PeerConnection → 观看者 A"]
            EncA["独立 GCC/TWCC + 硬件编码<br/>playout_delay=0 · 保持 2K60 / 4K60"]
        end
        subgraph PC_B["PeerConnection → 观看者 B"]
            EncB["独立 GCC/TWCC + 硬件编码<br/>弱网丢包时仅本路独立降档保流畅"]
        end

        Source --> EncA
        Source --> EncB
    end

    subgraph Viewers["同房观看者（最多 2 人 · 主窗口内 <canvas> 渲染）"]
        VA["观看者 A<br/>压缩帧(≤1.5MB/s) → Tauri Channel → WebCodecs 硬解 → <canvas><br/>（满帧高清不受 B 弱网影响）"]
        VB["观看者 B<br/>压缩帧(≤1.5MB/s) → Tauri Channel → WebCodecs 硬解 → <canvas><br/>（弱网自适应降级，恢复自动回升）"]
    end

    EncA ==>|"SRTP 加密流 A"| VA
    EncB -.->|"SRTP 加密流 B"| VB
```

- **窗口内等比适配与全屏体验**：`<canvas>` 严格执行 `object-fit: contain` 等比缩放（绝不裁剪），天然融入 React DOM 层级；进入画面全屏（`F`）时仅铺满轻播所在当前显示器（双屏不占副屏），顶部悬浮微标、底部 HUD 与 320px 深色聊天抽屉原生叠加零错位。

---

### 4.3 安全远程控制纵深防线（L3）

```mermaid
sequenceDiagram
    participant CUI as 协助方 UI（WebView）
    participant CRust as 协助方 Rust 输入采集
    participant DO as 房间协调器（DO）
    participant HRust as 被控方 Rust RemoteGuard
    participant HOS as 被控方 OS（Win32 / macOS）

    Note over CUI,HOS: 1. 授权（支持 L2→L3 升级 / L1→L3 直达）与 Fail-Closed 门禁
    CUI->>DO: 发起远控申请（scope, 30s TTL）
    DO->>HRust: 转发申请 → 弹窗（默认焦点：拒绝，不可提权）
    HRust->>HOS: 被控方确认单屏整屏预览并同意 → 注册全局急停热键 + 订阅锁屏/休眠
    alt 热键注册失败
        HOS-->>HRust: Failed
        HRust-->>DO: Fail-Closed 拒绝开启远程输入（保留画面共享仅观看）
    else 注册成功
        HRust->>HRust: control_epoch++ · 启 2s 看门狗 · 锁定单屏 DisplayRect
        HRust-->>DO: 授权生效（主窗退后台自动浮现 34px 非抢焦置顶胶囊）
        DO-->>CUI: 进入 L3a（已授权 · 待聚焦）
    end

    Note over CUI,HOS: 2. 双通道低延迟控制（点击聚焦进入 L3b）
    CUI->>CRust: 聚焦画面（游戏模式启原生 Raw Input / CGAssociateMouse 相对鼠标）
    CRust->>HRust: libwebrtc SCTP 可靠通道（按键 / 点击 / 滚轮 / IME 文本）
    CRust->>HRust: libwebrtc SCTP 不可靠通道（高频绝对移动 / 相对增量 / 手柄摇杆）
    HRust->>HRust: 校验 epoch + scope + 2s 租约 + 非暂停
    HRust->>HRust: 拦截命中胶囊 PillRect(+4px) 的远端点击 · 严格钳制坐标到单屏 DisplayRect
    HRust->>HRust: PressedStateTracker 仅记录本会话远端按下键位
    HRust->>HOS: SendInput / CGEventPost 原生注入

    Note over CUI,HOS: 3. 急停 / 失联 / 锁屏 原子切断（目标 ≤20ms）
    HOS->>HRust: 按下全局急停热键（Ctrl+Alt/Opt+Shift+F10）
    HRust->>HRust: 原子置 revoked=true & epoch++（立即丢弃在途旧包）
    HRust->>HOS: 遍历 PressedStateTracker 精准补发 KeyUp / MouseUp（零卡键）
    HRust-->>DO: 广播回退 L2（保留画面与语音，顶部强制警示“当前仍在共享屏幕”）
```

- **两级回退与锁屏铁律**：
  - 急停 / 收回控制 / 协助方失联 ≥ 2s → **回退 L2（保留共享与语音）**，且断网重连绝不自动恢复控制权；
  - 停止共享 / 切换非整屏共享源 / 被控端锁屏或休眠 → 先撤权释键再停共享，**一步回退 L1（仅保留语音）**。

---

## 5. 安全、隐私与内存生命周期边界

| 数据资产 | 生命周期与内存上限 | 传输保护 | 严禁出现的位置 |
| --- | --- | --- | --- |
| **房间原始密钥** | 仅内存（不写入明文配置） | **永不出本机**；本地 `Argon2id + HKDF-SHA256` 派生 `room_id`（路由）与 `room_auth_key`（敏感控制签名） | 日志、诊断包、崩溃摘要、信令服务端、共享期明文显示 |
| **实时音视频流** | 纯内存帧池 | `libwebrtc` DTLS-SRTP 端到端加密 | 云端存储、本地录像、诊断报告 |
| **临时聊天（文字 / 图片）** | 纯内存 LRU：上限 **200 条 / 50 图**，总图片内存硬封顶 **≤ 150 MB**（缩略图常驻 + 原图按上限淘汰并主动 `revokeObjectURL`），退房全量清空 | `libwebrtc` DTLS-SCTP 加密（图片 ≤ 10 MB 分片校验） | 数据库、本地历史文件、日志、脱敏诊断包 |
| **远程输入事件** | 仅当前活跃按键位图 | `libwebrtc` DTLS-SCTP + `control_epoch` 防重放 | 严禁任何形式的按键内容日志 |
| **更新包与清单** | R2 + 系统临时目录（取消/完成清理） | HTTPS + **`Ed25519` 清单签名 + `SHA-256` + 大小校验** | 禁止 HTTP 降级重定向 |

> **开源许可务实说明**：本项目面向熟人/同事小圈子内部使用，不设立阻断研发的企业级 GPL 扫描门禁；主干选型本身天然基于 MIT / Apache-2.0 / BSD 与系统原生框架（架构干净无外部守护进程），若未来对外公开发布或商业化，再补充正式许可清单即可。

---

## 6. 跨平台 OS 能力与诚实边界矩阵

| 能力项 | Windows 10 / 11 (x64) | macOS 13+ (Apple Silicon) | 明确不支持 / 诚实提示边界 |
| --- | --- | --- | --- |
| **屏幕 / 窗口采集** | `Windows.Graphics.Capture (WGC)` / `DXGI` | `ScreenCaptureKit`（按需引导“屏幕录制”权限） | DRM 保护窗口黑屏属 OS 限制，诚实提示 |
| **无回声共享声音** | WASAPI Process Loopback（Win10 2004+ 排自身） | **macOS 15.2+** `ScreenCaptureKit` 单应用音频 | macOS 13.0–15.1 提示暂仅支持画面共享；蓝牙耳机开自带麦触发 HFP 降音质属蓝牙协议限制 |
| **编码与窗口渲染** | 当前 `libwebrtc` OpenH264 软件编码；计划接入硬件 H.264 + `WebView2 WebCodecs <canvas>` | `libwebrtc` (VideoToolbox) + `WKWebView WebCodecs <canvas>` | 仅铺满轻播所在当前显示器，双屏不占副屏 |
| **键鼠注入与相对鼠标** | ~200 行 `windows-rs` `SendInput` + Tauri `set_cursor_grab` / `WM_INPUT` | ~200 行 `core-graphics` `CGEventPost` + Tauri `set_cursor_grab` / `CGAssociateMouse` | **不承诺操控 UAC 管理员提权窗、安全桌面及反作弊内核拦截游戏**；多屏混合 DPI（含负坐标）须在 PoC-4 实测校准 |
| **全局急停热键** | `tauri-plugin-global-shortcut` (`Ctrl+Alt+Shift+F10`) | `tauri-plugin-global-shortcut` (`Ctrl+Opt+Shift+F10`) | 注册冲突则 Fail-Closed 拒绝开启远控，保留仅观看 |
| **锁屏 / 休眠防护** | `WTSRegisterSessionNotification` + `WM_POWERBROADCAST` | `NSWorkspace` 锁屏与休眠事件 | 触发即同步撤销远控并停止共享，退回 L1 |
| **后台 34px 置顶胶囊** | `WS_EX_TOPMOST \| WS_EX_NOACTIVATE \| WS_EX_TOOLWINDOW` | 非抢焦置顶 `NSPanel`（全屏空间可见） | DirectX 独占全屏游戏可能遮挡系统浮窗，提示切无边框窗口 |
| **虚拟手柄（V3）** | `gilrs`（发起）+ `vigem-client`（被控，按需独立装 ViGEmBus 驱动，≤4 路） | 仅支持 `gilrs` 作**控制发起方**（接手柄控 Windows）；不支持被控端虚拟注入 | macOS 无免特权虚拟手柄 API，诚实提示 |
| **安装包放行（免签名）** | SmartScreen 首次点「更多信息 → 仍要运行」 | 系统设置「隐私与安全性」首次点「仍要打开」 | macOS 升级覆盖若遇权限哈希变更，应用内权限向导一步直达重勾 |

---

## 7. 云端部署、CI/CD 与应用内更新架构

- **唯一云端拓扑（Cloudflare 免费全家桶，¥0 / 月）**：
  - **信令与协调**：Cloudflare Workers Free + Durable Objects SQLite Free（开启 **WebSocket Hibernation** 保免费额度）。
  - **NAT 穿透**：Cloudflare Realtime TURN（免费 1 TB/月，由 Worker 在进房时动态签发 1 小时短效凭据，客户端零硬编码密码）。
  - **更新托管**：Cloudflare R2（免费 10 GB，保留最近 10 版，支持 `stable` / `beta` 渠道隔离，托管 `Ed25519` 签名 `latest.json` 与双平台安装包）。
  - **未来扩展口**：客户端高级设置保留“自定义信令 / TURN 地址”，不维护第二套服务端代码。
- **CI/CD 双平台交付（GitHub Actions）**：
  - 自动执行前端类型/单测/Token 对比度校验 + Rust `cargo test` & `clippy`；
  - Windows x64 构建 NSIS 安装包（支持失败自动回滚保留旧版，暂免代码签名）；
  - macOS Apple Silicon 构建 `.pkg` / `.app.zip`（固定 Bundle ID，暂免 Apple 公证）；
  - 使用仓库保密 `Ed25519` 私钥生成签名版 `latest.json` 上传至 R2，完成免登录应用内安全升级。

---

## 8. 架构前置 PoC 验证门禁（2–3 天真机探针）

在进入阶段 6 详细设计与大规模编码前，必须先跑通 **4 项真机最小 PoC**，用实测数据锁死整套架构的最高风险点：

| 编号 | PoC 探针项 | 真机验证重点 | 量化通过线 | 异常应对策略 |
| --- | --- | --- | --- | --- |
| **PoC-1** | **预编译 `libwebrtc` 低延迟 + 双观看者隔离** | Win x64 & Mac arm64 `cargo build` 链接预编译 `libwebrtc`；配 `playout_delay=0` 跑 2K60 串流；测试双观看者同画质 GPU 负载及 B 路 8% 丢包隔离 | 双平台编译顺畅；2K60 局域网延迟 P95 ≤ 80 ms；B 弱网降档时 A 帧率抖动 < 5%；发送端 CPU ≤ 15% | 验证是否需通过 `NativeVideoSource::new_encoded` 共享单路硬编；微调码控参数 |
| **PoC-2** | **压缩帧旁路 → `WebCodecs <canvas>` 4K60 渲染** | 验证 Rust `libwebrtc` 旁路压缩 H.264/HEVC 帧（≤1.5 MB/s）经 Tauri 二进制 Channel 喂给 Win `WebView2` & Mac `WKWebView` 的 `WebCodecs VideoDecoder → <canvas>` | 4K60 连续 30 分钟稳定无丢帧、解码上屏 ≤ 8 ms、窗口拖拽缩放/全屏抽屉零错位闪烁 | 若当前 crate 版本未直接暴露压缩帧旁路接口，评估极小范围扩展 `webrtc-sys` 回调（优于折腾透明窗原生渲染） |
| **PoC-3** | **无回声共享音频 + External ADM 3A 闭环** | Win WASAPI 排自身环回 + Mac 15.2+ SCK 单应用音 + `libwebrtc` External ADM 3A 外放语音实测 + 蓝牙/USB 耳机热插拔切换输出 | 连续 30 分钟无爆音与时钟漂移、外放队友零回声、热插拔切输出 ≤ 50 ms 恢复双轨出声 | 加入自适应环形缓冲重采样器对齐采放频偏 |
| **PoC-4** | **Rust `RemoteGuard` + 原生相对鼠标锁** | 双屏混合 DPI（如 4K 150% + 左侧负坐标 2K 100%）单屏物理钳制、全局急停热键 Fail-Closed、34px 非抢焦胶囊拦截远端点击、游戏 `WM_INPUT` / `CGAssociateMouse` 视角旋转 | 急停释键 ≤ 20 ms、副屏零越界点击、胶囊区域远端点击 100% 拦截、断网压测零卡键 | 补齐高 DPI 偏移校准公式与中文 IME Unicode 注入兼容测试 |

### Windows 硬件编码实现状态

当前 vendored `webrtc-sys/build.rs` 的 Windows 分支未编入 NVENC / VAAPI / Media Foundation 编码器；不能仅靠 WebRTC 参数或画质预设保证硬编或 4K60。建议下一阶段：
1. 接入 Media Foundation H.264 硬件 MFT（运行时枚举、验证 D3D11-aware、反馈码率与关键帧请求；硬件缺失或初始化失败时回退 OpenH264），并仅在协商到兼容 H.264 profile/packetization 时选择硬件。
2. 将 WGC D3D11 纹理优先通过 GPU 转换成 NV12 并直接送硬件编码，避免高分辨率 GPU→CPU→I420 往返；保留当前兼容路径，不替换被选中的捕获源。
3. 在物理 Windows NVIDIA / AMD / Intel GPU 上验证动态屏幕 4K60、1440p60、画质切换、端到端延迟、丢帧及热插拔，并记录真实 encoderImplementation / powerEfficientEncoder。GitHub hosted Windows 编译与软件解码测试不能代替物理 GPU 验收。
