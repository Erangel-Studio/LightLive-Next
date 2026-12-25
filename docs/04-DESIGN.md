# 轻播（LightLive-Next）AI-Native UI 设计规范（DESIGN.md）

> **用途说明**：本文档是第四阶段「UI 设计稿」的唯一视觉真相源，专为 **AI 辅助研发与跨平台 UI 实现** 设计。配套机器可直接引用的令牌文件 [tokens.css](design/tokens.css) / [tokens.json](design/tokens.json) 与高保真视觉定妆标杆页 [northstar.html](design/northstar.html)，前端开发时严禁脱离本规范自由发挥。

| 属性 | 定义 |
| --- | --- |
| **设计模式** | **Operate（高精密桌面工具）**——界面退居任务之后，克制、低噪、高可扫读性 |
| **品牌视觉气质** | **青瓷雾白 & 曜石石板（Jade Mist & Slate Obsidian）**：沉静青绿品牌主色 + 微冷石板中性层阶 |
| **目标显示环境** | Windows 10/11 & macOS 13+，面向 **2K（2560×1440）与 4K（3840×2160）**（默认窗 `1280×800`，最小 `960×640` 半屏；不适配手机小屏） |
| **主题体系** | **随系统（默认） / 白肤（Light） / 黑肤（Dark）** 三态即时切换 |
| **对比度标准** | **WCAG 2.2 AA 全量实测 ≥ 4.5:1**（所有按钮/正文/次级文字配对均 ≥ 5.0:1） |

---

## 1. 色彩语义、前景配对与主题作用域

所有颜色均通过 [tokens.css](design/tokens.css) / [tokens.json](design/tokens.json) 声明，**组件层严禁硬编码任何 hex（包括 `#fff` / `#000`）**。

| 语义角色 | 白肤（Light） | 黑肤（Dark） | 配套前景 Token | 唯一允许用途 |
| --- | --- | --- | --- | --- |
| **画布底色** `--ll-bg-canvas` | `#F2F5F7` | `#0E1319` | `--ll-ink` | 应用主背景、工作台外围底布 |
| **主容器面** `--ll-bg-surface` | `#FFFFFF` | `#151C24` | `--ll-ink` | 顶栏、底栏、成员卡、聊天面板、大厅卡片、弹窗 |
| **次级微凹面** `--ll-bg-subtle` | `#EAF0F3` | `#1C2530` | `--ll-ink` / `--ll-ink-muted` | 密钥胶囊、输入框底、消息气泡、分段切换槽 |
| **视频画布** `--ll-bg-stage` | `#0B0F14` | `#080B0F` | `--ll-ink-stage` | **双主题恒定中性深底**：仅用于 16:9 视频播放画布与沉浸全屏底色 |
| **品牌青绿** `--ll-accent` | `#0B7A6F` | `#1FB8A6` | `--ll-accent-fg`（`#FFF` / `#091513`） | 主操作按钮（进入房间、共享屏幕、发送）、开麦激活态、说话边框、直连点 |
| **远控钴蓝** `--ll-control` | `#1D5FD6` | `#2563D8` | `--ll-control-fg`（`#FFF`） | **仅用于远程控制**：按钮填充（边框/图标高亮用 `--ll-control-accent`） |
| **暂停琥珀** `--ll-warn` | `#B45309` | `#B45309` | `--ll-warn-fg`（`#FFF`） | 暂停远程操作、网络重连提示、本地静音提示 |
| **非破坏停止** `--ll-stop-bg` | `#2C3B49` | `#364758` | `--ll-stop-fg`（`#FFF`） | **「停止共享」专用**：与红色「退出房间」视觉分离，防误点 |
| **警示绯红** `--ll-danger` | `#C82333` | `#C92C3C` | `--ll-danger-fg`（`#FFF`） | **仅限高危/破坏操作**：退出房间、急停防呆横幅、拒绝远控、校验报错 |

### 1.1 3 人克制区分头像色（高扫视辨识度）
房间固定面向 2–3 人，为成员头像分配 3 组低饱和克制语义色（对比度均 ≥ 6.4:1），方便在右侧成员条与聊天列表中瞬间分辨说话人：
- **本机**：`--ll-avatar-self-bg / -ink / -border`（青瓷浅底）
- **成员位 A**：`--ll-avatar-b-bg / -ink / -border`（雾蓝浅底）
- **成员位 B**：`--ll-avatar-c-bg / -ink / -border`（暖沙浅底）

### 1.2 全屏暗色局部作用域（防止白肤下抽屉令牌错乱）
- **硬规则**：**画面沉浸全屏根容器（含底部 HUD 与右侧滑出聊天抽屉）必须局部挂载 `data-theme="dark"`**。这样无论用户全局处于白肤还是黑肤，同一套聊天组件和按钮进入全屏抽屉时自动继承 100% 验算通过的暗色令牌，零内联覆盖 hack。
- **降低透明度降级**：`--ll-bg-hud`（`0.92`）与 `--ll-bg-drawer`（`0.95`）具备高不透明度；在系统开启 `prefers-reduced-transparency: reduce` 或关闭毛玻璃降级时，自动切为纯不透明深底，对比度保持 ≥ 7:1。

### 1.3 原生界面细节着色
- 必须统一主题化文本选中态（`::selection` → `--ll-selection-bg`）、自定义细滚动条滑块（`--ll-scrollbar-thumb` / `-hover`，避免黑肤下 Windows 出现刺眼白底滚动条）与键盘焦点环（`2px solid var(--ll-focus-ring)` + `3px` `--ll-focus-halo`）。

---

## 2. 排版、跨平台字重与溢出保护

### 2.1 字体与跨平台安全字重（拒绝 `550 / 650`）
- **无衬线字体栈**：`-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Hiragino Sans GB", "Microsoft YaHei", sans-serif`。
- **等宽字体栈**：`ui-monospace, "SFMono-Regular", "Cascadia Code", Consolas, monospace`（仅用于房间密钥、FPS/码率/RTT 指标与倒计时）。
- **数字对齐**：全部实时数字（延迟、帧率、码率、倒计时、音量%）必须开启 `font-variant-numeric: tabular-nums`。
- **仅允许 3 档跨平台安全字重**（兼容 Windows 微软雅黑仅含 400/700 物理字重的现实）：
  - `400`（`--ll-weight-regular`）：正文、说明、时间戳
  - `500`（`--ll-weight-medium`）：常规按钮、次级标签
  - `600`（`--ll-weight-semibold`）：标题、主操作按钮、成员昵称、重要状态强调

### 2.2 固定字号阶梯（不使用 `clamp()` 流体字号）

| 层级 | Token | 字号 | 字重 | 行高 | 用途 |
| --- | --- | --- | --- | --- | --- |
| 大厅主标题 | `--ll-text-xl` | `24px` | `600` | `1.3` | 大厅欢迎语（字距 `-0.02em`） |
| 页面/品牌标题 | `--ll-text-lg` | `18px` | `600` | `1.35` | 品牌名、空态主标题 |
| 弹窗/分区标题 | `--ll-text-md` | `15px` | `600` | `1.4` | 弹窗标题、卡片分区标题 |
| 正文与控件 | `--ll-text-base` | `13.5px` | `400 / 500` | `1.5` | 按钮、输入框、聊天消息、成员名 |
| 辅助信息 | `--ll-text-sm` | `12px` | `400 / 500` | `1.45` | 成员子状态、时间、提示语、指标标签 |
| 微标与快捷键 | `--ll-text-xs` | `11px` | `500` | `1.3` | 徽标、键盘提示、未读角标 |

### 2.3 极端内容防撑破规则
- **超长昵称**：单行 `overflow: hidden; text-overflow: ellipsis; white-space: nowrap`，悬停 Tooltip 展示全称。
- **聊天长链接 / 无空格报错串**：强制 `overflow-wrap: anywhere; word-break: break-word`，右侧 `320px` 栏严禁出现横向滚动条。
- **聊天图片缩略图**：限定 `max-height: 180px`（`--ll-chat-img-max-h`）并使用固定比例柔和加载占位框，防超长竖图霸屏与异步加载引起列表跳动。

---

## 3. 统一图标体系（Lucide 几何规范 · MIT 许可）

全部功能图标严格对齐 **Lucide Icons** 几何标准：**`viewBox="0 0 24 24"`、`stroke-width="1.75"`、`stroke-linecap="round"`、`stroke-linejoin="round"`、`fill="none"`**。尺寸：按钮图标 `16×16`、顶栏/胶囊 `15×15`、空态/防套娃提示 `28×28`。

| 业务语义 | 标准图标名 | 业务语义 | 标准图标名 |
| --- | --- | --- | --- |
| 开麦 / 闭麦 | `mic` / `mic-off` | 房间密钥 / 复制 | `key-round` / `copy` |
| 共享屏幕 / 停共享 | `monitor` / `monitor-off` | 显示 / 隐藏密钥 | `eye` / `eye-off` |
| 右侧临时聊天 | `message-square` | 暂停 / 恢复控制 | `pause` / `play` |
| 发送图片 / 预览 | `image` | 安全 / 急停提醒 | `shield-alert` |
| 进入 / 退出全屏 | `maximize-2` / `minimize-2` | 退出房间 | `log-out` |
| 键鼠远程控制 | `mouse-pointer-2` | 白肤 / 黑肤 / 随系统 | `sun` / `moon` / `laptop` |
| 游戏手柄控制 | `gamepad-2` | 帮助 / 刷新重连 | `help-circle` / `refresh-cw` |
| 音频设备与设置 | `sliders-horizontal` | 音量 / 本地静音 | `volume-2` / `volume-x` |

---

## 4. 平台原生边界、空间网格与交互状态

### 4.1 Windows vs macOS 原生差异与热区
- **尊重系统窗口 chrome**：按各自操作系统原生规范呈现标题栏与窗口控制按钮（macOS 交通灯在左上、Windows 最小化/最大化/关闭在右上），**严禁把 macOS 交通灯绘制到 Windows 窗口**。
- **最小点击热区**：2K/4K 屏下所有可点击按钮/图标热区 **≥ `28×28px`**（底栏高频按钮高 `36px`）；**所有纯图标按钮必须同时配备 `aria-label` 与悬停 Tooltip**。
- **单一海拔声明**：平面容器（顶栏、底栏、成员卡、聊天面板、大厅卡）**仅用 `1px solid var(--ll-border)`**；仅浮动层（Popover / HUD / Modal）使用 `--ll-shadow-*`。对可输入或可操作控件使用独立边框 `--ll-border-interactive`，白肤 `#788994`、黑肤 `#667e94`，与相邻表面均 ≥ 3:1；不加重平面容器边框。

### 4.2 加载态、Toast 与紧急通知边界
- **加载态**：建联中、画面缓冲使用轻量细脉冲 + 中文状态文案，禁止遮屏粗糙大转圈。
- **Toast 轻提示**：底部居中悬浮（底栏上方 `16px`，`z-index: --ll-z-toast`），**同时最多仅展示 1 条**（新提示顶替旧提示，绝不堆叠），`3000ms` 自动消失。
- **安全提示禁令**：**急停防呆提醒、权限永久拒绝引导、远控审批绝不可用自动消失的 Toast**，必须使用持久化顶部横幅（`--ll-z-emergency`）或模态弹窗。

### 4.3 核心组件 → Token 速查映射表（AI 编码直接照表引用）

| 组件 | 高度 / 宽度 / 圆角 | 背景 / 边框 / 阴影 | 文字与状态 Token |
| --- | --- | --- | --- |
| **顶部状态栏** | `h: 52px`, `r: 0` | `bg: --ll-bg-surface`, `border-b: 1px --ll-border` | 主状态 `--ll-ink` (`600`), 延迟胶囊 `--ll-accent-soft` + `--ll-accent-ink` |
| **底部固定控栏** | `h: 60px`, 三段 `1fr auto 1fr` | `bg: --ll-bg-surface`, `border-t: 1px --ll-border` | 主按钮 `--ll-accent`/`--ll-accent-fg`, 停共享 `--ll-stop-bg`/`--ll-stop-fg`, 退房 `--ll-danger`/`--ll-danger-fg` |
| **成员卡片（语音态）** | `r: 12px`, `p: 20px 16px` | `bg: --ll-bg-surface`, `border: 1px --ll-border` | 说话态 `border: 1.5px --ll-accent`; 本机开麦头像加 `--ll-accent` 收音脉冲环 |
| **右侧协作栏** | `w: 320px`, `gap: 12px` | 共享态顶部收纳紧凑成员卡，下方全高聊天面板 | 聊天他人气泡 `--ll-bg-subtle`, 自己气泡 `--ll-accent-soft` + `--ll-accent-soft-border` |
| **就地调音气泡** | `w: 228px`, `r: 10px`, `z: 20` | `bg: --ll-bg-surface`, `border: 1px --ll-border`, `--ll-shadow-popover` | 0%–200% 滑块 + 本地静音（静音态 `--ll-warn-soft` + `--ll-warn-ink`） |
| **被控端控制横幅** | `p: 9px 18px` | 控中 `--ll-control-soft`/`--ll-control-border`; 暂停 `--ll-warn-soft`/`--ll-warn-border` | 控中字 `--ll-control-ink`; 暂停字 `--ll-warn-ink`; 结束控制按钮 `--ll-control`/`--ll-control-fg` |
| **后台置顶迷你条** | `h: 34px`, `r: 999px`, 顶部居中 | 局部 `data-theme="dark"`, `bg: --ll-bg-surface`, `border: 1.5px --ll-control-accent` | 拒绝响应远端点击；含操作者 + 暂停 + 结束控制 + 急停热键 |
| **急停防呆红条** | `p: 10px 18px`, `z: 70` | `bg: --ll-danger-soft`（全屏用深红实底）, `border-b: 1px --ll-danger-border` | 文字 `--ll-danger-ink` + 一键 `--ll-danger`「立即停止共享」按钮，不可自动隐藏 |
| **沉浸全屏容器** | 铺满当前显示器（`data-theme="dark"`） | `bg: --ll-bg-stage`, HUD `--ll-bg-hud`, 抽屉 `w: 320px` `--ll-bg-drawer` | L2 静止 `2500ms` 淡出 HUD；L3b 聚焦屏蔽普通移鼠唤出底条，仅顶边 `6px` 热区或 `Esc` 唤出 |

---

## 5. AI 编码红线禁令（Anti-Patterns）

后续任何 AI 代理编写前端代码时，**严禁违反以下 10 条红线**：
1. **禁止硬编码任何色值**：包括 `#fff` / `#000` / `#333`，必须 100% 引用 `--ll-*` 令牌。
2. **禁止暴露内部工程代号**：真实界面严禁出现 `L1 / L2 / L3 / L3a / L3b`、`请求接手`、`换源` 等非自然中文术语。
3. **禁止用 Emoji 充当功能图标**：统一采用 Lucide `1.75px` 线性 SVG；纯图标按钮必配 `aria-label` 与 Tooltip。
4. **禁止卡片套卡片与单侧彩条装饰**：拒绝多层嵌套边框，拒绝“左侧 4px 彩色竖条”装饰。
5. **禁止紫色霓虹、渐变文字与平面重阴影**：坚守“青瓷绿 + 石板灰”克制工具美学；平面仅细边，浮层才用阴影。
6. **禁止用模态弹窗打断轻量操作**：成员调音走就地 Popover，画质切档走分体菜单。
7. **禁止把非标准字重 `550 / 650` 写入样式**：严格使用 `400 / 500 / 600`。
8. **禁止把 macOS 交通灯画到 Windows 窗口**，尊重各自 OS 原生窗口规范。
9. **禁止把远控审批默认焦点放到“批准”**（必须默认聚焦「拒绝」），禁止用 3 秒自动消失 Toast 替代急停防呆红条。
10. **禁止在共享/远控期间展开房间密钥明文**，禁止在全屏抽屉漏挂 `data-theme="dark"` 局部作用域。
