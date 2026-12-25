# 轻播（LightLive-Next）用户流程图

| 文档属性 | 内容 |
| --- | --- |
| **产品名称** | 轻播（LightLive-Next） |
| **文档阶段** | 用户流程图（上游依据：[docs/01-PRD.md](01-PRD.md)） |
| **下游衔接** | 页面原型、UI 设计稿、验收标准与测试用例 |
| **版本标注说明** | `[V1]` 核心闭环、`[V2]` 远程控制与主窗口低延迟、`[V3]` 场景深化 |

---

## 1. 全景图：房间底座与四层能力升降级流转 `[V1–V2]`

产品以**房间**为底座，进房即进入 **L1（常驻语音 + 右侧临时聊天）**；按需向上升级至 **L2（屏幕共享）** 或 **L3（房内安全远程控制）**，支持**逐级升级、跨级直达、逐级回退、跨级回退**，且语音层仅支持闭麦、不破坏底座连接。

```mermaid
flowchart TD
    Launch["启动应用 [V1]"] --> SingleCheck{"是否已有运行实例？"}
    SingleCheck -->|是| Wake["唤醒并聚焦已有窗口"]
    SingleCheck -->|否| Lobby["房间大厅（输入或生成密钥）[V1]"]

    Lobby -->|进入房间并建联成功| Base["建立/加入房间（房间底座生效）[V1]"]
    Base --> L1["L1：语音与右侧临时聊天（默认闭麦）[V1]"]

    L1 -->|开麦 / 闭麦切换（语音不可单独关闭）| L1
    L1 -->|右侧栏收发文字 / 图片（单次房间有效）| L1

    L1 -->|逐级升级：选档并共享屏幕 [V1]| L2["L2：房间屏幕共享（同房可见，语音与聊天持续）[V1]"]
    L1 -->|跨级直达：申请远控并获批整屏 [V2]| L3["L3：房内安全远程控制（共享画面 + 键鼠/手柄）[V2]"]

    L2 -->|逐级升级：成员申请或分享者主动授权 [V2]| L3
    L2 -->|停止共享 / 分享者断线 / 锁屏| L1

    L3 -->|逐级回退：仅结束控制 / 全局急停热键 / 控制方失联| L2
    L3 -->|跨级回退：结束控制并停止共享 / 被控方锁屏| L1

    L1 -->|退出房间| Exit["退出房间（释放全部能力并清空聊天）[V1]"]
    L2 -->|退出房间| Exit
    L3 -->|退出房间| Exit
    Exit --> Lobby
```

### 1.1 跨层级断网重连与异常恢复统一约定

| 当前所处层级 | 短时断网 / 闪断期间行为 | 网络恢复重连后的行为 |
| --- | --- | --- |
| **L1 语音** | 显示重连中状态；允许用户点击闭麦 | 自动恢复语音连接；重连期间若曾点过闭麦，恢复后强制保持闭麦 |
| **L1 右侧聊天** | 禁发新消息并提示重连中；单条发送失败支持重试/删除 | **保留本次房间已有消息不清空**，恢复可发送状态（仅主动退房或关窗才清空） |
| **L2 屏幕共享** | 观看端显示缓冲/重连状态；分享端超时则停止发送 | 观看者重连后自动恢复看到当前共享；分享者断网超时则自动释放共享位，其余成员回退 L1 |
| **L3 远程控制** | 任一方失联 ≥ 2 秒立即触发硬撤销并零卡键释放 | **绝不自动恢复远程控制权**；回退至 L2（或 L1），如需继续控制必须重新走授权流程 |

---

## 2. 进房、连接状态、密钥安全与退房流程（M1） `[V1]`

覆盖统一单入口建房/进房、连接中可取消、连接失败排障入口、单人等待好友引导态、密钥防泄露规则以及退房是否保留密钥。

```mermaid
flowchart TD
    Start["打开轻播进入大厅"] --> Input["输入房间密钥（选填）与昵称（选填）"]
    Input --> ClickEnter["点击「进入房间」或按回车"]

    ClickEnter --> EmptyKey{"密钥是否留空？"}
    EmptyKey -->|是| GenKey["自动生成高强度随机密钥"] --> Connecting["连接中（可点击取消返回大厅）"]
    EmptyKey -->|否| CheckLen{"密钥长度是否 ≥ 6 位？"}
    CheckLen -->|否| LenErr["输入框就近提示长度不足"] --> Input
    CheckLen -->|是| Connecting

    Connecting --> ConnResult{"建联结果"}
    ConnResult -->|用户取消| Input
    ConnResult -->|连接失败或超时| ConnErr["展示中文失败原因"]
    ConnErr -->|重试| Connecting
    ConnErr -->|重置缓存重连 / 导出诊断| Trouble["跳转异常排障流程（见图 7）"]
    ConnResult -->|成功（存在则加入，不存在则创建）| CheckPeers{"房内是否已有其他成员？"}

    CheckPeers -->|仅自己 1 人| SoloWait["L1 单人等待态（高亮一键复制密钥发给好友）"]
    SoloWait -->|好友加入| InRoom["L1 多人语音房（默认闭麦 + 右侧聊天就绪）"]
    CheckPeers -->|已有成员| InRoom

    subgraph KeySafe["房间内密钥安全操作"]
        InRoom --> KeyAct{"密钥操作"}
        KeyAct -->|查看明文| IsSharing{"当前是否正在共享或远控？"}
        IsSharing -->|是| DenyShow["禁止展开明文，提示共享中防泄露"]
        IsSharing -->|否| Show10s["展示明文，10 秒后自动重新隐藏"]
        KeyAct -->|复制密钥| ClipCheck{"剪贴板是否可用？"}
        ClipCheck -->|是| Copied["复制成功提示"]
        ClipCheck -->|否| ManualCopy["展示可选中文本供手动复制"]
    end

    InRoom --> ClickExit["点击「退出房间」"]
    SoloWait --> ClickExit
    ClickExit --> Cleanup["释放远控/共享/语音与防休眠，清空聊天消息"]
    Cleanup --> KeepCheck{"是否勾选「保留密钥」？"}
    KeepCheck -->|是| BackKeep["返回大厅并保留原密钥"]
    KeepCheck -->|否| BackClear["返回大厅并清空密钥"]
```

---

## 3. 常驻语音、音频治理与右侧临时聊天流程（M2 · L1） `[V1]`

覆盖默认闭麦按需授权、系统权限永久拒绝引导、输入/输出设备联动、右侧临时聊天超限与失败重试闭环，以及 `Esc` 浮层优先级。

```mermaid
flowchart TD
    Entered["进入房间成功（L1 就绪）"] --> VoiceBranch["语音与音频控制"]
    Entered --> ChatBranch["右侧临时聊天面板"]

    subgraph VoiceFlow["语音与音频治理（随房间常驻，仅支持闭麦）"]
        VoiceBranch --> MutedState["默认闭麦（不预申请权限，可正常听他人）"]
        MutedState --> ClickMic["点击「开麦」或按 M（非远控聚焦态）"]
        ClickMic --> PermCheck{"麦克风权限状态"}
        PermCheck -->|首次拒绝| PermHint["提示权限说明，保持闭麦（听声/共享不受影响）"] --> MutedState
        PermCheck -->|此前已被系统永久拒绝| SysGuide["明确引导前往系统隐私设置开启麦克风"] --> MutedState
        PermCheck -->|已授权| OpenMic["开启麦克风（默认 3A 处理，不支持项降级提示）"]

        OpenMic --> Speaking["成员卡高亮说话，激活防休眠"]
        Speaking -->|点击闭麦或按 M| MutedState
        Speaking -->|网络闪断重连中| ReconnMute{"重连期间用户是否点击闭麦？"}
        ReconnMute -->|是| StayMuted["重连恢复后强制保持闭麦"] --> MutedState
        ReconnMute -->|否| ReconnOk["重连恢复通话"] --> Speaking

        MutedState --> AudioPanel["打开「音频设备 / 成员音量」面板"]
        OpenMic --> AudioPanel
        AudioPanel --> SwitchOut["切换输出设备（语音与共享声同步切换）"]
        SwitchOut --> OutOk{"切换是否成功？"}
        OutOk -->|否| KeepOldOut["保留原输出并提示中文原因"]
        OutOk -->|是| NewOut["生效新设备（热插拔自动刷新）"]
        AudioPanel --> MixCtrl["调节成员独立音量、麦克风与共享音分路音量、Mac 单应用音"]
    end

    subgraph ChatFlow["右侧临时文字与图片聊天（L1–L3 持续可用）"]
        ChatBranch --> LayoutCheck{"是否处于画面全屏或已手动收起右侧栏？"}
        LayoutCheck -->|否（2K/4K 桌面默认）| OpenPanel["右侧常驻展开消息列表（L2/L3 顶部收纳成员条）"]
        LayoutCheck -->|是| CollapsePanel["收起右侧栏（新消息显示未读角标）"]
        CollapsePanel -->|点击展开| OpenPanel

        OpenPanel --> NetCheck{"房间当前是否在线？"}
        NetCheck -->|断网重连中| BlockSend["禁发新消息并提示重连中（保留已有消息不清空）"]
        NetCheck -->|在线| ValidateInput{"校验输入类型与大小"}
        ValidateInput -->|非文字/非图片| RejectType["提示仅支持纯文本与图片"]
        ValidateInput -->|文字 >2000字 或 图片 >10MB| RejectSize["就近提示超出单条大小/字数上限"]
        ValidateInput -->|校验通过（文字或粘贴/选图/拖拽图片）| DoSend["发送消息至同房在线成员"]

        DoSend --> SendRes{"发送是否成功？"}
        SendRes -->|失败| RetryMsg["消息旁标红，支持单条「重试」或「删除」"]
        RetryMsg -->|重试| DoSend
        SendRes -->|成功| MsgList["按时间正序展示（昵称 + 时间 + 内容）"]

        MsgList -->|点击图片| ZoomImg["大图预览（支持手动保存；按 Esc 优先关闭预览）"]
        MsgList -->|点击链接| OpenLink["用系统默认浏览器打开"]
        MsgList -->|退出房间或关闭窗口| ClearMsg["立即清空本机消息（跨会话不保留，新成员不回溯）"]
    end
```

---

## 4. 房间屏幕共享、换源、轮流接手与画质回退流程（M3 & M5 · L2） `[V1–V2]`

覆盖共享启动前失败/超时回退、共享期间直接换源（含 L3 撤控保护）、轮流接手原子切换，以及创建者离房与协调异常恢复。

```mermaid
flowchart TD
    WantShare["成员点击共享入口"] --> CoordCheck{"共享协调状态是否正常？"}
    CoordCheck -->|异常锁定（无法确认旧共享已停）| CoordLock["禁止强开双路，引导「接管共享 / 重入 / 新密钥」"]
    CoordCheck -->|正常| CheckActive{"当前是否已有成员正在共享？"}

    CheckActive -->|无人共享| PickQuality["选择画质档位（默认 1080p30）"]
    PickQuality --> ClickStart["点击「共享屏幕」"]
    ClickStart --> SysPicker1["系统选屏/选窗（可选共享声音）并预览"]
    SysPicker1 --> Confirm1{"是否确认开始？"}
    Confirm1 -->|取消| StayL1["保持语音态（L1）"]
    Confirm1 -->|确认| StartPipeline["启动共享采集与传输（含原生低延迟通道 [V2]）"]

    StartPipeline --> StartRes{"启动是否成功？"}
    StartRes -->|失败或超时 [V2]| StartFail["清理状态留在 L1，中文提示原因，提供手动切换备选共享按钮"]
    StartRes -->|成功| SharingStage["进入 L2：主舞台 16:9 画面 + 侧栏成员 + 防休眠 + 自适应画质"]

    CheckActive -->|有人共享| ClickTakeover["点击「换我共享屏幕」"]
    ClickTakeover --> NotifySharer["通知当前分享者（若在画面全屏则自动退出）"]
    NotifySharer --> SharerDecide{"当前分享者倒计时内决策"}
    SharerDecide -->|继续我来共享或超时| KeepOld["提示未切换/超时，保留原画面不中断"]
    SharerDecide -->|同意换他共享| SysPicker2["申请人选屏/选窗并预览"]
    SysPicker2 --> Confirm2{"申请人是否确认？"}
    Confirm2 -->|取消| KeepOld
    Confirm2 -->|确认| RevokeOldL3["若原共享存在远程控制，先撤销控制并释键"]
    RevokeOldL3 --> StartPipeline

    SharingStage --> ShareEvent{"共享期间操作与事件"}
    ShareEvent -->|切换共享内容（切换画面）| SwitchSource["重选屏幕/窗口（若当前在 L3 先自动撤销控制）；取消则保留原画面"]
    ShareEvent -->|进入画面沉浸全屏（F）| FullMode["等比铺满当前显示器（不占副屏）；支持滑出聊天抽屉、快捷画面声、L3b 顶边热区防遮挡"]
    ShareEvent -->|查看画质详情| QualityInfo["查看画面方式、分辨率/FPS/码率/RTT/丢包/直连或中继"]
    ShareEvent -->|多观看者画质隔离 [V2]| MultiViewer["各观看者独立选档，单路弱网降级不拖累他人"]
    ShareEvent -->|创建者离开（非分享者）| SeamlessTransfer["剩余成员无感续用共享与协调权"]
    ShareEvent -->|分享者点击停止共享| StopToL1["关闭画面与共享声（观看端若在全屏自动退出），平滑回退语音态（L1）"]
    ShareEvent -->|共享源窗口关闭| SourceLost["提示切换画面或停止共享退回 L1（不退房）"]
    ShareEvent -->|分享者断网 / 离房 / 锁屏| AutoStopL1["自动结束共享释放位置（观看端自动退全屏），其余成员回退 L1"]
```

---

## 5. 房内安全远程控制流程（M4 · L3） `[V2–V3]`

完整覆盖：
- **3 人单路互斥冲突校验**（有人共享时仅可向当前分享者请求控制）；
- **双入口发起**（成员申请 + 分享者 L2 主动授权）；
- **键鼠整屏校验 vs 仅手柄无坐标限制区分**；
- **L3a（已授权待聚焦）↔ L3b（正在控制）两级子态** + 聚焦态按键透传与 `Esc` 层级优先级；
- **全局急停热键 = 仅撤销控制并释键回退 L2，同时强提示“仍在共享画面”并提供一键停共享按钮**；
- **锁屏/休眠 = 撤控并同步停止共享回退 L1**。

```mermaid
flowchart TD
    TriggerMode{"远程控制发起方式"} -->|路径 A：成员向目标发起申请| CheckConflict{"房间是否正由他人共享？"}
    TriggerMode -->|路径 B：当前分享者（L2）主动授权给指定成员| HostCheckTarget{"目标成员能力是否支持？"}

    HostCheckTarget -->|不支持| HostTargetErr["展示不支持的中文原因"]
    HostCheckTarget -->|支持| HostPickScope["分享者选择授予权限：键鼠 / 仅手柄 [V3] / 两者 [V3]"]

    CheckConflict -->|是（目标非当前分享者）| ConflictErr["提示当前已有他人共享，请先停止或接手共享"]
    CheckConflict -->|否（无人共享或目标即当前分享者）| PreCheck{"检查对方能力、60s冷却、免打扰"}
    PreCheck -->|不满足| ShowWhy["弹窗说明中文原因，终止申请"]
    PreCheck -->|满足| ReqPickScope["申请人选权限（键鼠 / 仅手柄 [V3] / 两者）并等待审批（30s 超时可取消）"]

    ReqPickScope --> TargetModal["被控方审批弹窗（申请人/权限/风险提醒，默认焦点拒绝）"]
    TargetModal --> TargetDecide{"被控方决策"}
    TargetDecide -->|拒绝或超时| Cooldown["触发同人 60s 冷却，保持原状态（L1 或 L2）"]
    TargetDecide -->|降权为仅共享观看| ViewOnly["确认选屏预览后进入 L2（无输入权限）"]
    TargetDecide -->|同意请求权限或子集| ScopeKind{"授权是否包含键鼠？"}

    HostPickScope --> ScopeKind

    ScopeKind -->|仅手柄 [V3]（无坐标映射限制）| PreviewCheck{"当前是否已有确认共享画面？"}
    PreviewCheck -->|否| PickAnyScreen["选屏/选窗预览确认后开启共享"] --> HotkeyCheck
    PreviewCheck -->|是| HotkeyCheck

    ScopeKind -->|含键鼠| MonitorCheck{"当前是否已选定并确认 1 块完整显示器？"}
    MonitorCheck -->|否（L1 直达或当前仅享窗口）| PickMonitor["选定 1 块完整显示器（支持双屏锁定单屏边界）并完成预览"]
    PickMonitor --> MonitorOk{"是否已确认完整显示器边界？"}
    MonitorOk -->|取消| CancelKeep["取消本次授权，保持原状态（不中断原共享）"]
    MonitorOk -->|仅选应用窗口（非完整显示器）| DowngradeL2["禁止键鼠输入，降级保留 L2 仅观看并提示原因"]
    MonitorOk -->|确认完整显示器| HotkeyCheck{"系统全局急停热键注册是否成功？"}
    MonitorCheck -->|是| HotkeyCheck

    HotkeyCheck -->|失败（热键冲突）| FailClosed["失败关闭：拒绝开放输入，保留 L2 仅观看并提示"]
    HotkeyCheck -->|成功| PreemptCheck{"含键鼠且已有其他键鼠控制者？"}

    PreemptCheck -->|是| PreemptOld["自动收回原控制者键鼠并通知其退回观看态"] --> L3Standby
    PreemptCheck -->|否（手柄独立分配槽位 1-4 [V3]）| L3Standby["L3a 已授权·待聚焦（主窗与后台置顶迷你条就绪，暂不发输入）"]

    L3Standby -->|控制方主动点击画面聚焦| L3Active["L3b 正在控制（按键与粘贴透传被控端，屏蔽本机 M/F，保留 Esc 逃生）"]
    L3Standby -->|控制方点击「放弃控制权」| BackL2
    L3Active -->|控制方失焦 / 按 Esc 释焦 / 画面冻结 ≥ 2s| SoftBack["防盲操：释放键鼠回退 L3a 待聚焦（手柄则停止），不自动接管"] --> L3Standby

    L3Standby --> GuardBranch{"安全事件与回退操作"}
    L3Active --> GuardBranch

    GuardBranch -->|被控方点击「暂停操作」| Paused["立即屏蔽输入并释键（画面仍在共享），仅被控方可点击恢复"]
    Paused -->|被控方点击「恢复操作」| L3Standby

    GuardBranch -->|被控方按下全局急停热键| HotkeyRevoke["≤100ms 撤销控制并零卡键释放，回退 L2 并强提示「仍在共享画面」+ 一键停共享"]
    HotkeyRevoke -->|用户顺手点击「立即停止共享」| BackL1
    HotkeyRevoke -->|保持画面给同房看| BackL2

    GuardBranch -->|仅结束控制 / 收回控制权 / 控制方失联 ≥ 2s| BackL2["撤销控制并零卡键释放，平滑回退 L2（画面继续共享）"]
    GuardBranch -->|点击「结束控制并停止共享」或被控方锁屏/休眠| BackL1["先撤销控制并释键，再停止共享画面，一步回退 L1（语音不断）"]
    GuardBranch -->|被控方断网 / 关闭窗口| FatalEnd["立即释键并终止会话（关窗退出 / 其余人回退 L1）"]
```

---

## 6. 应用内检查与安全更新流程（M7） `[V1–V3]`

区分 `[V1]` 基础更新链路、`[V2]` 签名公证与标准安装体验、`[V3]` 磁盘预检与断点续传，并覆盖“更新服务未配置”分支。

```mermaid
flowchart TD
    Trigger["启动后静默检查 / 点击「检查更新」[V1]"] --> ServiceCheck{"更新服务是否可用？"}
    ServiceCheck -->|未配置| Unconfigured["版本更新页明确提示服务未配置"]
    ServiceCheck -->|可用| Fetch{"拉取版本清单"}

    Fetch -->|已是最新| LatestMsg["提示当前已是最新版本"]
    Fetch -->|网络异常或超时| NetErr["提示具体原因并允许重试"]
    Fetch -->|发现新版本| Badge["顶栏显示温和更新徽标（不弹窗打断通话）"]

    Badge --> OpenUpdate["用户打开「版本更新」弹窗"]
    OpenUpdate --> ShowMeta["展示版本号、发布说明、时间、大小与重启提示"]
    ShowMeta --> UserChoice{"用户选择"}
    UserChoice -->|稍后提醒| Snooze["24 小时后再提醒 [V1]"]
    UserChoice -->|跳过此版本| SkipVer["忽略本版，待更高版本再提示 [V1]"]
    UserChoice -->|立即下载安装| PreFlight["检查网络与磁盘可用空间 [V3]"]

    PreFlight -->|空间不足| SpaceErr["提示清理空间后重试"]
    PreFlight -->|通过| Downloading["下载安装包（实时进度，支持取消清理与断点续传 [V3]）"]
    Downloading -->|用户取消| CleanPart["清理临时文件，保持当前版本"]
    Downloading -->|下载完成| Verify{"校验文件大小与完整性 [V1]"}
    Verify -->|校验失败| VerifyFail["阻断安装并提示重试，当前版本继续运行"]
    Verify -->|校验通过| InRoomCheck{"当前是否处于房间通话/共享/远控中？"}

    InRoomCheck -->|是| ConfirmInt["二次确认：安装将重启轻播并退出当前房间"]
    ConfirmInt -->|取消| DeferInstall["暂不安装（保留缓存待稍后安装 [V3]）"]
    ConfirmInt -->|确认| RunInstall["启动安装程序（Win 自动替换 / Mac 标准安装器 [V2]）"]
    InRoomCheck -->|否| RunInstall

    RunInstall --> InstallRes{"安装是否成功？"}
    InstallRes -->|失败| Rollback["自动回滚保留旧版可用（Win）或提示重试"]
    InstallRes -->|成功| RestartNew["重启进入新版本轻播"]
```

---

## 7. 异常排障与房内辅助工具流程（M6） `[V1 & V3]`

覆盖遇到黑屏、无声、卡顿或连接异常时的自助排障闭环，以及 V3 辅助工具路径。

```mermaid
flowchart TD
    Issue["用户遇到黑屏 / 无声 / 卡顿 / 连接异常 [V1]"] --> OpenTools["打开「帮助与诊断」或「房内工具」面板"]

    OpenTools --> DiagAction{"选择操作"}
    DiagAction -->|查看画面与线路状态 [V1]| ViewMetrics["查看采集/网络/播放状态，区分权限、采集或网络问题"]
    DiagAction -->|导出脱敏诊断 [V1]| ExportDiag["一键复制或下载脱敏诊断（不含密钥/昵称/聊天/IP/画面）"]
    DiagAction -->|重置网络缓存并重连 [V1]| ResetNet["清除异常网络缓存并用原密钥重进房间（自动闭麦且不恢复共享/远控）"]
    DiagAction -->|点对点延迟探测 [V3]| PingTool["双方同意后开启延迟探测，随时点击或按 F8 断开"]
    DiagAction -->|指定成员小文件互传 [V3]| FileTool["双方开启开关后发送非图片小文件（≤10MB），接收方手动保存"]
```

---

## 8. 附录：流程映射的核心界面与交互层级清单（衔接「页面原型」）

### 8.1 页面、面板与弹窗总表

| 类别 | 界面 / 组件 | 涉及流程 | 所属版本 |
| --- | --- | --- | --- |
| **主视图（2 个）** | 1. 房间大厅页（单入口密钥 + 昵称 + 校验/连接态 + 顶部工具栏） | 图 2、图 6 | V1 |
| | 2. 房间工作台页（单人等待态 / 多人语音网格 / 16:9 共享舞台 + 底部固定控制栏） | 图 1–5 | V1 |
| **侧栏 / 浮层面板（4 个）** | 1. 右侧临时聊天栏（消息列表、文字/图片输入、超限/重试态、折叠与未读角标） | 图 3 | V1 |
| | 2. 音频设备与成员音量面板（输入/输出、成员独立滑块、共享音分路、Mac 单应用音） | 图 3 | V1 |
| | 3. 共享画面详情与画质面板（实时指标 + 换源入口 + 原生/标准模式状态） | 图 4、图 7 | V1 / V2 |
| | 4. 房内排障与工具面板（重置缓存重连、延迟探测 `[V3]`、小文件互传 `[V3]`） | 图 7 | V1 / V3 |
| **弹窗与悬浮条（8 个）** | 1. 接手共享审批条 / 弹窗（含倒计时） | 图 4 | V1 |
| | 2. 远程控制申请与审批弹窗（权限选择、仅降权勾选、默认焦点拒绝、整屏预览） | 图 5 | V2 |
| | 3. 分享者主动授权控制弹窗（选择成员与可用权限） | 图 5 | V2 |
| | 4. 被控端常驻控制栏（暂停/恢复、仅结束控制、结束控制并停止共享、急停提示） | 图 5 | V2 |
| | 5. 急停回退 L2 防呆强提示条（“已紧急停止远控，仍在共享画面” + 一键停止共享） | 图 5 | V2 |
| | 6. 聊天图片大图预览弹窗（支持手动保存） | 图 3 | V1 |
| | 7. 帮助、脱敏诊断与版本更新多标签弹窗 | 图 6、图 7 | V1 |
| | 8. 退出房间确认（含「保留密钥」）与通话中更新二次确认弹窗 | 图 2、图 6 | V1 |

### 8.2 全局 `Esc` 与快捷键优先级约定
1. **处于 L3b 远控聚焦态时**：常规字符、功能键与粘贴（含 `M`、`F`、`Ctrl+V`）透传给被控端，屏蔽轻播本机单键快捷键。
2. **`Esc` 按键逐级响应顺序**（永远优先关闭最上层浮层）：
   - 第 1 优先级：关闭最顶层浮层（图片大图预览 / 迷你指标浮层 / 全屏右侧滑出式聊天抽屉 / 确认弹窗）；
   - 第 2 优先级：退出游戏视角锁鼠标（相对鼠标）并释放远控画面聚焦（L3b → L3a，**全屏态下留在全屏不闪退**）；
   - 第 3 优先级：退出画面沉浸全屏，回到标准桌面工作台；
   - 第 4 优先级：关闭气泡菜单（成员音量气泡 / 画质分体菜单）。
