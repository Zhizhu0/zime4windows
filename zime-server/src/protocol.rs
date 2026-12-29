use serde::{Deserialize, Serialize};
use zime_core::ChannelKind;
use zime_runtime::CandidateAction;

/// Custom Win32 message posted from zime-server to zime-tsf's hidden message window
/// when an async action (mouse click on candidate, soft keyboard tap/commit, LL modifier tap) updates composition.
pub const WM_ZIME_SYNC: u32 = 0x8000 + 0x412; // WM_APP + 0x412

/// Named pipe endpoint shared between zime-tsf.dll and zime-server.exe.
pub const PIPE_NAME: &str = r"\\.\pipe\ZimeImePipe";

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ClientRequest {
    FocusIn {
        session_id: u64,
        #[serde(default)]
        hwnd: u64,
        #[serde(default)]
        pid: u32,
    },
    FocusOut {
        session_id: u64,
    },
    TestKey {
        session_id: u64,
        vk: u32,
        #[serde(default)]
        ch: String,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default = "default_true")]
        down: bool,
        #[serde(default)]
        repeat: bool,
    },
    Key {
        session_id: u64,
        vk: u32,
        #[serde(default)]
        ch: String,
        #[serde(default)]
        shift: bool,
        #[serde(default)]
        ctrl: bool,
        #[serde(default)]
        alt: bool,
        #[serde(default = "default_true")]
        down: bool,
        #[serde(default)]
        repeat: bool,
        #[serde(default)]
        caret: Option<[i32; 4]>,
    },
    UpdateCaret {
        session_id: u64,
        caret: [i32; 4],
    },
    UpdateContext {
        session_id: u64,
        #[serde(default)]
        left: String,
        #[serde(default)]
        right: String,
    },
    PollPending {
        session_id: u64,
    },
    Reset {
        session_id: u64,
    },
    Menu {
        action: String,
    },
    TogglePassthrough {
        #[serde(default)]
        session_id: u64,
    },
    GetStatus {
        #[serde(default)]
        session_id: u64,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerResponse {
    pub eaten: bool,
    pub preedit: String,
    pub commit: Option<String>,
    pub composing: bool,
    pub passthrough: bool,
    pub wants_ctrl_alt_combos: bool,
}

impl ServerResponse {
    pub fn passthrough_unhandled(passthrough: bool) -> Self {
        Self {
            eaten: false,
            preedit: String::new(),
            commit: None,
            composing: false,
            passthrough,
            wants_ctrl_alt_combos: false,
        }
    }
}

/// Windows Direct2D UI snapshot adapted from `zime_runtime::CandidateViewState`.
#[derive(Debug, Clone, Serialize)]
pub struct UiCandidate {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_text: Option<String>,
    pub score: f64,
    pub segments: Vec<UiSegment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<CandidateAction>,
}

impl UiCandidate {
    pub fn display_str(&self) -> &str {
        self.display_text.as_deref().unwrap_or(&self.text)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UiSegment {
    pub raw: String,
    pub text: String,
    pub channel: ChannelKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct TouchInfo {
    pub x: f64,
    pub y: f64,
    pub soft_keys: Vec<(char, f64)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateViewState {
    pub visible: bool,
    pub committed_prefix: String,
    pub raw_display: String,
    pub preedit_text: String,
    pub single_char_only: bool,
    pub candidates: Vec<UiCandidate>,
    pub page: usize,
    pub page_size: usize,
    pub selected_in_page: usize,
    pub total_pages: usize,
    pub caret: [i32; 4],
    pub passthrough: bool,
    pub last_touch: Option<TouchInfo>,
    pub active_scheme: String,
    pub active_layout: String,
    pub ai_suggestion: Option<String>,
    pub expanded: bool,
    pub expanded_rows: Vec<Vec<UiCandidate>>,
    pub expanded_active_row: usize,
    pub expanded_start_page: usize,
}

impl Default for CandidateViewState {
    fn default() -> Self {
        Self {
            visible: false,
            committed_prefix: String::new(),
            raw_display: String::new(),
            preedit_text: String::new(),
            single_char_only: false,
            candidates: Vec::new(),
            page: 0,
            page_size: zime_runtime::PAGE_SIZE,
            selected_in_page: 0,
            total_pages: 0,
            caret: [400, 400, 2, 24],
            passthrough: false,
            last_touch: None,
            active_scheme: "小鹤".to_string(),
            active_layout: "qwerty".to_string(),
            ai_suggestion: None,
            expanded: false,
            expanded_rows: Vec::new(),
            expanded_active_row: 0,
            expanded_start_page: 0,
        }
    }
}

pub fn parse_channel_kind(name: &str) -> ChannelKind {
    match name {
        "Shuangpin" => ChannelKind::Shuangpin,
        "Quanpin" => ChannelKind::Quanpin,
        "Jianpin" => ChannelKind::Jianpin,
        "Number" => ChannelKind::Number,
        "English" => ChannelKind::English,
        "Symbol" => ChannelKind::Symbol,
        _ => ChannelKind::Raw,
    }
}
