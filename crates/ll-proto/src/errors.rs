use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorSeverity {
    Info,
    Warn,
    Error,
}

/// Standardized error codes frozen in docs/06-Detailed-Design.md § 8.2.
/// Every variant maps to human-friendly Chinese UI copy with ZERO internal jargon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    #[serde(rename = "LL_E_KEY_TOO_SHORT")]
    KeyTooShort,
    #[serde(rename = "LL_E_KEY_HIDDEN_IN_SHARE")]
    KeyHiddenInShare,
    #[serde(rename = "LL_E_ROOM_FULL")]
    RoomFull,
    #[serde(rename = "LL_E_SIGNALING_TIMEOUT")]
    SignalingTimeout,
    #[serde(rename = "LL_E_MIC_PERM_DENIED")]
    MicPermDenied,
    #[serde(rename = "LL_E_AUDIO_OUT_SWITCH_FAIL")]
    AudioOutSwitchFail,
    #[serde(rename = "LL_E_AUDIO_MAC_VER_LIMIT")]
    AudioMacVerLimit,
    #[serde(rename = "LL_E_AUDIO_SHARE_SOURCE_LOST")]
    AudioShareSourceLost,
    #[serde(rename = "LL_E_SCREEN_PERM_DENIED")]
    ScreenPermDenied,
    #[serde(rename = "LL_E_SHARE_COORD_LOCKED")]
    ShareCoordLocked,
    #[serde(rename = "LL_E_SHARE_START_TIMEOUT")]
    ShareStartTimeout,
    #[serde(rename = "LL_E_ENCODER_UNAVAILABLE")]
    EncoderUnavailable,
    #[serde(rename = "LL_E_PEER_DTLS_AUTH_FAIL")]
    PeerDtlsAuthFail,
    #[serde(rename = "LL_E_CTRL_CONFLICT_SHARER")]
    CtrlConflictSharer,
    #[serde(rename = "LL_E_CTRL_COOLDOWN")]
    CtrlCooldown,
    #[serde(rename = "LL_E_CTRL_BLOCKED_BY_HOST")]
    CtrlBlockedByHost,
    #[serde(rename = "LL_E_CTRL_REQUEST_TIMEOUT")]
    CtrlRequestTimeout,
    #[serde(rename = "LL_E_CTRL_WINDOW_ONLY_DENY")]
    CtrlWindowOnlyDeny,
    #[serde(rename = "LL_E_CTRL_HOTKEY_CONFLICT")]
    CtrlHotkeyConflict,
    #[serde(rename = "LL_E_CTRL_ACCESSIBILITY_DENIED")]
    CtrlAccessibilityDenied,
    #[serde(rename = "LL_E_CTRL_ELEVATED_WINDOW")]
    CtrlElevatedWindow,
    #[serde(rename = "LL_E_CTRL_HOST_ONLY")]
    CtrlHostOnly,
    #[serde(rename = "LL_E_CTRL_PRIVILEGE_ESCALATION")]
    CtrlPrivilegeEscalation,
    #[serde(rename = "LL_E_CHAT_TEXT_TOO_LONG")]
    ChatTextTooLong,
    #[serde(rename = "LL_E_CHAT_IMAGE_TOO_LARGE")]
    ChatImageTooLarge,
    #[serde(rename = "LL_E_CHAT_UNSUPPORTED_TYPE")]
    ChatUnsupportedType,
    #[serde(rename = "LL_E_UPDATE_UNCONFIGURED")]
    UpdateUnconfigured,
    #[serde(rename = "LL_E_UPDATE_VERIFY_FAIL")]
    UpdateVerifyFail,
    #[serde(rename = "LL_E_INVALID_STATE")]
    InvalidState,
    #[serde(rename = "LL_E_INTERNAL")]
    Internal,
}

impl ErrorCode {
    pub const fn severity(self) -> ErrorSeverity {
        use ErrorCode::*;
        use ErrorSeverity::*;
        match self {
            KeyHiddenInShare | AudioMacVerLimit | AudioShareSourceLost | CtrlCooldown
            | CtrlBlockedByHost | CtrlRequestTimeout | CtrlElevatedWindow | UpdateUnconfigured => {
                Info
            }

            KeyTooShort
            | MicPermDenied
            | AudioOutSwitchFail
            | ScreenPermDenied
            | CtrlConflictSharer
            | CtrlWindowOnlyDeny
            | CtrlAccessibilityDenied
            | CtrlHostOnly
            | ChatTextTooLong
            | ChatImageTooLarge
            | ChatUnsupportedType => Warn,

            RoomFull
            | SignalingTimeout
            | ShareCoordLocked
            | ShareStartTimeout
            | EncoderUnavailable
            | PeerDtlsAuthFail
            | CtrlHotkeyConflict
            | CtrlPrivilegeEscalation
            | UpdateVerifyFail
            | InvalidState
            | Internal => Error,
        }
    }

    pub const fn user_message_zh(self) -> &'static str {
        use ErrorCode::*;
        match self {
            KeyTooShort => "房间密钥至少需要 6 位字符",
            KeyHiddenInShare => "正在共享屏幕，为防止泄露已隐藏房间密钥",
            RoomFull => "该房间已满（最多支持 3 人同时在线）",
            SignalingTimeout => "连接房间超时，请检查网络后重试",
            MicPermDenied => "未获得麦克风权限，你仍可正常收听与看画面",
            AudioOutSwitchFail => "切换播放设备失败，已保留原播放设备",
            AudioMacVerLimit => "当前 macOS 低于 15.2，暂仅支持共享画面（不含共享声音）",
            AudioShareSourceLost => "所选应用已关闭，已暂停共享该应用声音（画面保持共享）",
            ScreenPermDenied => "需要开启系统「屏幕录制」权限才能共享画面",
            ShareCoordLocked => "上一路共享状态未确认结束，为避免画面冲突暂不可直接开启",
            ShareStartTimeout => "启动屏幕共享超时，已回到语音状态",
            EncoderUnavailable => "Windows hardware encoder unavailable; switch to software encoding",
            PeerDtlsAuthFail => "对端房间密钥校验未通过，已拒绝建立媒体连接",
            CtrlConflictSharer => "当前已有其他成员正在共享屏幕，请先停止或换你共享后再发起控制",
            CtrlCooldown => "对方刚刚拒绝了控制请求，请 60 秒后再试",
            CtrlBlockedByHost => "对方已设置本次房间不再接收远程控制申请",
            CtrlRequestTimeout => "远程控制申请已超时未回应",
            CtrlWindowOnlyDeny => "仅共享单个窗口时不支持键鼠控制，请改为共享完整显示器",
            CtrlHotkeyConflict => {
                "全局急停热键被其他软件占用，为保障安全已拒绝开启远程控制（仍可继续观看画面）"
            }
            CtrlAccessibilityDenied => "需要开启系统「辅助功能」权限才可允许他人远程操作键鼠",
            CtrlElevatedWindow => "当前窗口需要管理员权限，远程暂无法操作，请由机主本机处理",
            CtrlHostOnly => "远程操作已暂停，仅被控方本机可恢复",
            CtrlPrivilegeEscalation => "授权权限超出申请范围，已拒绝开启远程控制",
            ChatTextTooLong => "单条消息最多 2000 字",
            ChatImageTooLarge => "单张图片不能超过 10 MB",
            ChatUnsupportedType => "房内聊天仅支持发送纯文本与常见图片",
            UpdateUnconfigured => "当前安装包未配置更新服务地址，请手动获取新版本",
            UpdateVerifyFail => "更新包安全校验未通过，已取消安装以保护当前版本",
            InvalidState => "当前状态不支持该操作，请稍后重试",
            Internal => "发生内部异常，可导出脱敏诊断报告排查",
        }
    }
}

#[derive(Debug, Clone, Error, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[error("{code:?}: {message}")]
pub struct LlError {
    pub code: ErrorCode,
    pub severity: ErrorSeverity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl LlError {
    pub fn new(code: ErrorCode) -> Self {
        Self {
            code,
            severity: code.severity(),
            message: code.user_message_zh().to_owned(),
            detail: None,
        }
    }

    pub fn with_detail(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            severity: code.severity(),
            message: code.user_message_zh().to_owned(),
            detail: Some(detail.into()),
        }
    }
}
