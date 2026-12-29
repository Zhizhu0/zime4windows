use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
    GUITHREADINFO,
};

use zime_core::{InputToken, KeyboardLayout, ZimeEngine};
use zime_runtime::{
    logger::log_line, ContextManager, KeyCode, KeyOutcome, Modifiers, PreloadedRuntime,
    RuntimeEvent, RuntimeTouch, SharedRuntime, ZimeRuntime,
};

use crate::input_inject;
use crate::protocol::{
    parse_channel_kind, CandidateViewState, ClientRequest, ServerResponse, TouchInfo, UiCandidate,
    UiSegment,
};

/// Events posted from background threads to the Win32 UI message pump.
#[derive(Debug, Clone)]
pub enum UiEvent {
    CandidateChanged(CandidateViewState),
    RefreshCandidate,
    OpenSettings,
    OpenToolbox { tab: String, pinned: bool },
    ToggleSoftKeyboard,
    ShowContextMenu,
    ConfigChanged,
}

#[derive(Debug, Clone)]
struct PendingTsfSync {
    commit: Option<String>,
    preedit: String,
    composing: bool,
}

/// Thin Windows TSF frontend adapter wrapping cross-platform `zime_runtime::SharedRuntime`.
///
/// Contains ONLY Windows TSF session tracking (`active_session_id`, `active_tsf_hwnd`,
/// `PendingTsfSync`, `WM_ZIME_SYNC`, `SendInput` fallback, and Win32 VK -> `KeyCode` translation).
/// All IME algorithms, I/O, networking, shortcuts, punctuation, S2T, and user dictionaries live
/// inside `zime-runtime` & `zime-core`.
pub struct EngineManager {
    runtime: SharedRuntime,
    active_session_id: u64,
    active_tsf_hwnd: u64,
    /// When a new session's `FocusIn` arrives before the previous session's `FocusOut`/`Reset`,
    /// stash the previous session's interrupt commit result so its late `FocusOut`/`Reset` still
    /// receives the exact configured commit/clear decision.
    pending_interrupt: Option<(u64, Option<String>)>,
    pending_sync: VecDeque<PendingTsfSync>,
    last_touch: Option<TouchInfo>,
    ui_notifier: Option<Arc<dyn Fn(UiEvent) + Send + Sync>>,
    foreground_checker: Arc<dyn Fn(u32) -> bool + Send + Sync>,
}

pub type SharedEngine = Arc<Mutex<EngineManager>>;

impl EngineManager {
    /// Create instant non-blocking Windows TSF host shell around `ZimeRuntime::new_loading_shell()`.
    pub fn new_boot_shell() -> Result<(Self, SharedRuntime, PathBuf, PathBuf, PathBuf), String> {
        let (rt, app_root, packs_root, config_path) = ZimeRuntime::new_loading_shell()?;
        let shared_rt: SharedRuntime = Arc::new(Mutex::new(rt));
        ZimeRuntime::bind_ai_callback(&shared_rt);
        let mgr = Self {
            runtime: shared_rt.clone(),
            active_session_id: 0,
            active_tsf_hwnd: 0,
            pending_interrupt: None,
            pending_sync: VecDeque::new(),
            last_touch: None,
            ui_notifier: None,
            foreground_checker: Arc::new(win32_is_pid_foreground),
        };
        Ok((mgr, shared_rt, app_root, packs_root, config_path))
    }

    #[cfg(test)]
    pub fn set_foreground_checker(&mut self, cb: Arc<dyn Fn(u32) -> bool + Send + Sync>) {
        self.foreground_checker = cb;
    }

    pub fn set_ui_notifier(&mut self, cb: Arc<dyn Fn(UiEvent) + Send + Sync>) {
        self.ui_notifier = Some(cb.clone());
        if let Ok(mut rt) = self.runtime.lock() {
            // IMPORTANT: `RuntimeEvent` callbacks run synchronously while `self.runtime` is locked.
            // Never re-acquire `self.runtime` (or `EngineManager`) inside this callback, otherwise
            // `finish_background_load` / `process_key` / `apply_config` will self-deadlock permanently!
            rt.set_event_notifier(Arc::new(move |ev: RuntimeEvent| match ev {
                RuntimeEvent::CandidateChanged => cb(UiEvent::RefreshCandidate),
                RuntimeEvent::OpenSettings => cb(UiEvent::OpenSettings),
                RuntimeEvent::OpenToolbox(tab) => cb(UiEvent::OpenToolbox {
                    tab: tab.as_str().to_string(),
                    pinned: false,
                }),
                RuntimeEvent::ToggleSoftKeyboard => cb(UiEvent::ToggleSoftKeyboard),
                RuntimeEvent::ShowContextMenu(_, _) => cb(UiEvent::ShowContextMenu),
                RuntimeEvent::ConfigChanged | RuntimeEvent::ModeChanged => {
                    cb(UiEvent::ConfigChanged);
                }
            }));
        }
    }

    pub fn set_context_trigger(&mut self, cb: Arc<dyn Fn(bool) + Send + Sync>) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.set_context_trigger(cb);
        }
    }

    fn emit_ui(&self, ev: UiEvent) {
        if let Some(cb) = &self.ui_notifier {
            cb(ev);
        }
    }

    fn emit_candidate_state(&self) {
        let vs = self.view_state();
        self.emit_ui(UiEvent::CandidateChanged(vs));
    }

    pub fn finish_background_load(&mut self, pre: PreloadedRuntime) {
        let (commit_opt, preedit_opt, composing) = if let Ok(mut rt) = self.runtime.lock() {
            let (c, p) = rt.finish_background_load(pre);
            (c, p, rt.is_composing())
        } else {
            return;
        };
        if commit_opt.is_some() || preedit_opt.is_some() {
            self.enqueue_tsf_sync(commit_opt, preedit_opt.unwrap_or_default(), composing);
        }
        self.emit_ui(UiEvent::ConfigChanged);
        self.emit_candidate_state();
    }

    pub fn abort_background_load(&mut self, err: &str) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.abort_background_load(err);
        }
        self.emit_candidate_state();
    }

    // ---- Context Capturer Lock-Free Helpers ----

    pub fn context_capture_snapshot(
        &self,
    ) -> (bool, bool, bool, bool, bool, Arc<ZimeEngine>, Arc<ContextManager>) {
        let rt = self.runtime.lock().unwrap();
        let watch_active = self.active_session_id != 0 || rt.is_active_recently();
        (
            rt.is_context_enabled(),
            rt.is_composing(),
            watch_active,
            rt.is_recently_typing(),
            rt.has_left_context(),
            rt.engine_arc(),
            rt.context_manager(),
        )
    }

    pub fn update_left_from_uia_if_idle(&self, left: &str) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.update_left_from_accessibility_if_idle(left);
        }
    }

    // ---- UI Helpers for Direct2D Candidate Bar & Soft Keyboard ----

    pub fn active_tsf_hwnd(&self) -> u64 {
        self.active_tsf_hwnd
    }

    pub fn view_state(&self) -> CandidateViewState {
        if let Ok(rt) = self.runtime.lock() {
            adapt_view_state(&rt, self.last_touch.clone())
        } else {
            CandidateViewState::default()
        }
    }

    pub fn config(&self) -> zime_core::EngineConfig {
        self.runtime
            .lock()
            .map(|rt| rt.config().engine.clone())
            .unwrap_or_default()
    }

    pub fn keyboard_layout(&self) -> KeyboardLayout {
        self.runtime
            .lock()
            .map(|rt| rt.keyboard_layout().clone())
            .unwrap_or_else(|_| KeyboardLayout::qwerty_staggered())
    }

    pub fn set_layout_by_name(&mut self, name: &str) -> Result<KeyboardLayout, String> {
        let mut rt = self.runtime.lock().map_err(|_| "runtime lock error".to_string())?;
        rt.set_layout_by_name(name)
    }

    /// Snapshot current skin package, settings, and live metrics for JSON-driven UI rendering.
    pub fn skin_snapshot(
        &self,
    ) -> (
        zime_runtime::skin::SkinPackage,
        Option<PathBuf>,
        zime_runtime::skin::SkinSettings,
        zime_runtime::PunctuationMode,
        zime_runtime::ScriptMode,
        u64,
        u32,
    ) {
        if let Ok(rt) = self.runtime.lock() {
            let ss = rt.skin_settings();
            let (pkg, dir, _) = rt.skin_manager().load_active_or_default(&ss.active_skin_id);
            let inp = &rt.config().input;
            let stats = rt.typing_stats_snapshot();
            let today_chars = stats.today_chars_all_devices;
            let wpm = stats.live_cpm;
            (pkg, dir, ss, inp.punctuation_mode, inp.script_mode, today_chars, wpm)
        } else {
            (
                zime_runtime::skin::SkinManager::builtin_default_skin(),
                None,
                zime_runtime::skin::SkinSettings::default(),
                zime_runtime::PunctuationMode::Chinese,
                zime_runtime::ScriptMode::Simplified,
                0,
                0,
            )
        }
    }

    pub fn save_status_bar_pos(&mut self, x: i32, y: i32) {
        if let Ok(mut rt) = self.runtime.lock() {
            let mut ss = rt.skin_settings();
            ss.status_bar_pos = Some([x, y]);
            let _ = rt.update_skin_settings(ss);
        }
    }

    pub fn handle_skin_action(&mut self, action: &str) {
        match action {
            "toggle_input_mode" => {
                if let Ok(mut rt) = self.runtime.lock() {
                    let cur = rt.is_passthrough();
                    rt.set_passthrough(!cur);
                }
                self.emit_ui(UiEvent::ConfigChanged);
                self.emit_candidate_state();
            }
            "toggle_punctuation" => {
                if let Ok(mut rt) = self.runtime.lock() {
                    let next = if rt.config().input.punctuation_mode == zime_runtime::PunctuationMode::Chinese {
                        zime_runtime::PunctuationMode::English
                    } else {
                        zime_runtime::PunctuationMode::Chinese
                    };
                    rt.set_punctuation_mode(next);
                }
                self.emit_ui(UiEvent::ConfigChanged);
            }
            "toggle_script" => {
                if let Ok(mut rt) = self.runtime.lock() {
                    let next = if rt.config().input.script_mode == zime_runtime::ScriptMode::Simplified {
                        zime_runtime::ScriptMode::Traditional
                    } else {
                        zime_runtime::ScriptMode::Simplified
                    };
                    rt.set_script_mode(next);
                }
                self.emit_ui(UiEvent::ConfigChanged);
            }
            "toggle_soft_keyboard" => self.emit_ui(UiEvent::ToggleSoftKeyboard),
            "open_settings" => self.emit_ui(UiEvent::OpenSettings),
            "prev_page" => self.turn_page_external(-1),
            "next_page" => self.turn_page_external(1),
            "commit_ai" => self.commit_ai_suggestion_external(),
            "kb_clear" => self.soft_clear(),
            "kb_space" => self.soft_space(),
            "kb_backspace" => self.soft_backspace(),
            "kb_enter" => self.soft_enter(),
            "kb_toggle_layout" => {
                let next = {
                    let cur = self.view_state().active_layout;
                    if cur.to_lowercase().contains("mobile") { "qwerty" } else { "mobile" }
                };
                let _ = self.set_layout_by_name(next);
                self.emit_ui(UiEvent::ConfigChanged);
            }
            "kb_close" => self.emit_ui(UiEvent::ToggleSoftKeyboard),
            _ => {}
        }
    }

    pub fn turn_page_external(&mut self, delta: isize) {
        let preedit_sync = if let Ok(mut rt) = self.runtime.lock() {
            if rt.turn_page(delta) && rt.is_composing() {
                Some(rt.view_state().preedit)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(pre) = preedit_sync {
            if self.active_tsf_hwnd != 0 {
                self.enqueue_tsf_sync(None, pre, true);
            }
        }
        self.emit_candidate_state();
    }

    pub fn select_page_candidate_external(&mut self, slot_in_page: usize) {
        let outcome = if let Ok(mut rt) = self.runtime.lock() {
            rt.select_page_slot(slot_in_page)
        } else {
            return;
        };
        self.deliver_external_outcome(outcome);
    }

    pub fn select_candidate_at_page_external(&mut self, page: usize, slot_in_page: usize) {
        let outcome = if let Ok(mut rt) = self.runtime.lock() {
            rt.select_candidate_at_page(page, slot_in_page)
        } else {
            return;
        };
        self.deliver_external_outcome(outcome);
    }

    pub fn commit_ai_suggestion_external(&mut self) {
        let outcome = if let Ok(mut rt) = self.runtime.lock() {
            rt.commit_ai_or_top1()
        } else {
            return;
        };
        self.deliver_external_outcome(outcome);
    }

    pub fn push_soft_touch(&mut self, x: f64, y: f64) {
        let (outcome, touch_info) = if let Ok(mut rt) = self.runtime.lock() {
            let tok = InputToken::TouchPoint {
                x,
                y,
                sigma: None,
                timestamp_ms: None,
            };
            let soft_keys = rt.engine().token_soft_keys(&tok);
            let out = rt.push_soft_touch(RuntimeTouch {
                x: x as f32,
                y: y as f32,
                sigma: None,
            });
            (out, TouchInfo { x, y, soft_keys })
        } else {
            return;
        };
        self.last_touch = Some(touch_info);
        self.deliver_external_outcome(outcome);
    }

    pub fn soft_backspace(&mut self) {
        let was_composing = self
            .runtime
            .lock()
            .map(|rt| rt.is_composing())
            .unwrap_or(false);
        if !was_composing {
            input_inject::send_virtual_key(0x08);
            return;
        }
        let outcome = if let Ok(mut rt) = self.runtime.lock() {
            rt.process_key(KeyCode::Backspace, "", Modifiers::default())
        } else {
            return;
        };
        self.deliver_external_outcome(outcome);
    }

    pub fn soft_space(&mut self) {
        let was_composing = self
            .runtime
            .lock()
            .map(|rt| rt.is_composing())
            .unwrap_or(false);
        if !was_composing {
            input_inject::send_virtual_key(0x20);
            return;
        }
        let outcome = if let Ok(mut rt) = self.runtime.lock() {
            rt.process_key(KeyCode::Space, " ", Modifiers::default())
        } else {
            return;
        };
        self.deliver_external_outcome(outcome);
    }

    pub fn soft_enter(&mut self) {
        let was_composing = self
            .runtime
            .lock()
            .map(|rt| rt.is_composing())
            .unwrap_or(false);
        if !was_composing {
            input_inject::send_virtual_key(0x0D);
            return;
        }
        let outcome = if let Ok(mut rt) = self.runtime.lock() {
            rt.process_key(KeyCode::Enter, "\r", Modifiers::default())
        } else {
            return;
        };
        self.deliver_external_outcome(outcome);
    }

    pub fn soft_clear(&mut self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.clear_composition();
        }
        self.last_touch = None;
        if self.active_tsf_hwnd != 0 {
            self.enqueue_tsf_sync(None, String::new(), false);
        }
        self.emit_candidate_state();
    }

    /// Fallback low-level Windows keyboard hook (`WH_KEYBOARD_LL`) lone modifier tap handler
    /// (supports Shift, Ctrl, Alt — any modifier configured in shortcuts!).
    pub fn handle_ll_modifier_tap(&mut self, vk: u32) {
        let Some(mk) = KeyCode::from_win32_vk(vk, None).as_modifier_key() else {
            return;
        };
        if self.active_session_id == 0 {
            // Still allow lone-modifier `open_toolbox` shortcut to pop up anywhere on desktop.
            let is_tb_mod = self
                .runtime
                .lock()
                .ok()
                .and_then(|rt| rt.open_toolbox_shortcut_spec())
                .map(|spec| spec.matches_lone_modifier(mk))
                .unwrap_or(false);
            if is_tb_mod {
                self.toggle_toolbox_menu_external();
            }
            return;
        }
        let (was_composing, outcome_opt) = if let Ok(mut rt) = self.runtime.lock() {
            let composing = rt.is_composing();
            let out = rt.handle_external_modifier_tap(mk);
            (composing, out)
        } else {
            (false, None)
        };
        if let Some(outcome) = outcome_opt {
            if was_composing {
                log_line(
                    "TSF",
                    &format!(
                        "ll_modifier_tap vk=0x{:X} sid={} commit={}",
                        vk,
                        self.active_session_id,
                        outcome.commit.is_some()
                    ),
                );
            }
            self.deliver_external_outcome(outcome);
        }
    }

    pub fn toggle_toolbox_menu_external(&mut self) {
        if let Ok(mut rt) = self.runtime.lock() {
            rt.handle_external_open_toolbox_shortcut();
        }
        self.emit_candidate_state();
    }

    pub fn open_toolbox_shortcut_spec(&self) -> Option<zime_runtime::ShortcutSpec> {
        self.runtime
            .lock()
            .ok()
            .and_then(|rt| rt.open_toolbox_shortcut_spec())
    }

    fn deliver_external_outcome(&mut self, outcome: KeyOutcome) {
        let composing = outcome.preedit.is_some();
        let preedit = outcome.preedit.unwrap_or_default();
        if outcome.commit.is_some() || outcome.mode_changed || composing || self.active_tsf_hwnd != 0 {
            if self.active_tsf_hwnd != 0 {
                self.enqueue_tsf_sync(outcome.commit, preedit, composing);
            } else if let Some(text) = outcome.commit {
                input_inject::send_unicode_text(&text);
            }
        }
        self.emit_candidate_state();
    }

    fn enqueue_tsf_sync(&mut self, commit: Option<String>, preedit: String, composing: bool) {
        self.pending_sync.push_back(PendingTsfSync {
            commit,
            preedit,
            composing,
        });
        if self.active_tsf_hwnd != 0 {
            input_inject::notify_tsf_client(self.active_tsf_hwnd);
        }
    }

    // ---- Named Pipe TSF Protocol Handler ----

    pub fn handle_request(&mut self, req: ClientRequest) -> ServerResponse {
        match req {
            ClientRequest::FocusIn {
                session_id,
                hwnd,
                pid,
            } => {
                // Defense-in-depth: reject FocusIn from non-foreground / background processes
                // (e.g. spawned hidden conhost/powershell/helper processes whose TSF thread
                // activates without ever taking foreground input focus).
                if pid != 0 && !(self.foreground_checker)(pid) {
                    let (passthrough, wants_combos) = if let Ok(rt) = self.runtime.lock() {
                        if rt.is_composing() {
                            log_line(
                                "TSF",
                                &format!(
                                    "focus_in_ignored_bg prev_sid={} ignored_sid={} pid={} hwnd=0x{:X}",
                                    self.active_session_id, session_id, pid, hwnd
                                ),
                            );
                        }
                        (rt.is_passthrough(), rt.wants_ctrl_alt_combos())
                    } else {
                        (false, false)
                    };
                    return ServerResponse {
                        eaten: false,
                        preedit: String::new(),
                        commit: None,
                        composing: false,
                        passthrough,
                        wants_ctrl_alt_combos: wants_combos,
                    };
                }

                let prev_session = self.active_session_id;
                let switched = prev_session != 0 && prev_session != session_id;
                self.active_session_id = session_id;
                if hwnd != 0 {
                    self.active_tsf_hwnd = hwnd;
                }
                self.pending_sync.clear();
                self.last_touch = None;
                let (passthrough, wants_combos) = if let Ok(mut rt) = self.runtime.lock() {
                    if switched && rt.is_composing() {
                        log_line(
                            "TSF",
                            &format!(
                                "focus_in_switch prev_sid={} new_sid={} pid={} hwnd=0x{:X}",
                                prev_session, session_id, pid, hwnd
                            ),
                        );
                        let prev_commit = rt.on_focus_out();
                        self.pending_interrupt = Some((prev_session, prev_commit));
                    }
                    rt.on_focus_in(switched);
                    (rt.is_passthrough(), rt.wants_ctrl_alt_combos())
                } else {
                    (false, false)
                };
                if switched {
                    self.emit_candidate_state();
                }
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit: None,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::FocusOut { session_id } => {
                let mut commit = None;
                if let Some((pending_sid, _)) = self.pending_interrupt {
                    if pending_sid == session_id {
                        commit = self.pending_interrupt.take().and_then(|(_, c)| c);
                    }
                }
                if self.active_session_id == session_id {
                    self.active_session_id = 0;
                    self.active_tsf_hwnd = 0;
                    self.pending_sync.clear();
                    self.last_touch = None;
                    if let Ok(mut rt) = self.runtime.lock() {
                        if rt.is_composing() {
                            log_line("TSF", &format!("focus_out sid={}", session_id));
                        }
                        if commit.is_none() {
                            commit = rt.on_focus_out();
                        } else {
                            let _ = rt.on_focus_out();
                        }
                    }
                    self.emit_candidate_state();
                }
                let (passthrough, wants_combos) = self.current_flags();
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::UpdateCaret { session_id, caret } => {
                if self.active_session_id == 0 || self.active_session_id == session_id {
                    if let Ok(mut rt) = self.runtime.lock() {
                        rt.update_caret(caret);
                    }
                }
                let (passthrough, wants_combos) = self.current_flags();
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit: None,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::UpdateContext {
                session_id,
                left,
                right,
            } => {
                if self.active_session_id == 0 || self.active_session_id == session_id {
                    if let Ok(mut rt) = self.runtime.lock() {
                        rt.update_surrounding_context(&left, &right);
                    }
                }
                let (passthrough, wants_combos) = self.current_flags();
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit: None,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::Reset { session_id } => {
                let mut commit = None;
                if let Some((pending_sid, _)) = self.pending_interrupt {
                    if pending_sid == session_id {
                        commit = self.pending_interrupt.take().and_then(|(_, c)| c);
                    }
                }
                if self.active_session_id == 0 || self.active_session_id == session_id {
                    self.pending_sync.clear();
                    self.last_touch = None;
                    if let Ok(mut rt) = self.runtime.lock() {
                        if rt.is_composing() {
                            log_line(
                                "TSF",
                                &format!(
                                    "reset sid={} active_sid={}",
                                    session_id, self.active_session_id
                                ),
                            );
                        }
                        if commit.is_none() {
                            commit = rt.on_reset();
                        } else {
                            let _ = rt.on_reset();
                        }
                    }
                    self.emit_candidate_state();
                }
                let (passthrough, wants_combos) = self.current_flags();
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::Menu { action } => {
                match action.as_str() {
                    "settings" => self.emit_ui(UiEvent::OpenSettings),
                    "soft_keyboard" => self.emit_ui(UiEvent::ToggleSoftKeyboard),
                    "popup_menu" | "context_menu" => self.emit_ui(UiEvent::ShowContextMenu),
                    _ => {}
                }
                let (passthrough, wants_combos) = self.current_flags();
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit: None,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::TogglePassthrough { .. } => {
                let (commit, passthrough, wants_combos) = if let Ok(mut rt) = self.runtime.lock() {
                    let c = rt.toggle_passthrough();
                    (c, rt.is_passthrough(), rt.wants_ctrl_alt_combos())
                } else {
                    (None, false, false)
                };
                self.emit_candidate_state();
                ServerResponse {
                    eaten: true,
                    preedit: String::new(),
                    commit,
                    composing: false,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::GetStatus { .. } => {
                let (composing, passthrough, wants_combos) = if let Ok(rt) = self.runtime.lock() {
                    (
                        rt.is_composing(),
                        rt.is_passthrough(),
                        rt.wants_ctrl_alt_combos(),
                    )
                } else {
                    (false, false, false)
                };
                ServerResponse {
                    eaten: false,
                    preedit: String::new(),
                    commit: None,
                    composing,
                    passthrough,
                    wants_ctrl_alt_combos: wants_combos,
                }
            }
            ClientRequest::PollPending { .. } => {
                let (passthrough, wants_combos) = self.current_flags();
                if let Some(sync) = self.pending_sync.pop_front() {
                    ServerResponse {
                        eaten: true,
                        preedit: sync.preedit,
                        commit: sync.commit,
                        composing: sync.composing,
                        passthrough,
                        wants_ctrl_alt_combos: wants_combos,
                    }
                } else {
                    ServerResponse {
                        eaten: false,
                        preedit: String::new(),
                        commit: None,
                        composing: false,
                        passthrough,
                        wants_ctrl_alt_combos: wants_combos,
                    }
                }
            }
            ClientRequest::TestKey {
                session_id,
                vk,
                ch,
                shift,
                ctrl,
                alt,
                down,
                repeat,
            } => {
                if self.active_session_id == 0 {
                    self.active_session_id = session_id;
                }
                let ch_first = ch.chars().next();
                let key = KeyCode::from_win32_vk(vk, ch_first);
                let mods = Modifiers { shift, ctrl, alt };
                let (out, composing) = if let Ok(mut rt) = self.runtime.lock() {
                    let o = rt.test_key_with_repeat(key, &ch, mods, down, repeat);
                    (o, rt.is_composing())
                } else {
                    return ServerResponse::passthrough_unhandled(false);
                };
                if out.mode_changed {
                    self.emit_candidate_state();
                }
                ServerResponse {
                    eaten: out.eaten,
                    preedit: out.preedit.unwrap_or_default(),
                    commit: out.commit,
                    composing,
                    passthrough: out.passthrough,
                    wants_ctrl_alt_combos: out.wants_ctrl_alt_combos,
                }
            }
            ClientRequest::Key {
                session_id,
                vk,
                ch,
                shift,
                ctrl,
                alt,
                down,
                repeat,
                caret,
            } => {
                if !down {
                    if self.active_session_id == 0 {
                        self.active_session_id = session_id;
                    }
                    let (passthrough, wants_combos) = self.current_flags();
                    return ServerResponse {
                        eaten: false,
                        preedit: String::new(),
                        commit: None,
                        composing: false,
                        passthrough,
                        wants_ctrl_alt_combos: wants_combos,
                    };
                }
                if self.active_session_id != session_id {
                    let switched = self.active_session_id != 0;
                    self.active_session_id = session_id;
                    if switched {
                        self.pending_sync.clear();
                        if let Ok(mut rt) = self.runtime.lock() {
                            rt.on_focus_in(true);
                        }
                    }
                }
                self.last_touch = None;
                let ch_first = ch.chars().next();
                let key = KeyCode::from_win32_vk(vk, ch_first);
                let mods = Modifiers { shift, ctrl, alt };
                let (out, composing) = if let Ok(mut rt) = self.runtime.lock() {
                    if let Some(c) = caret {
                        rt.update_caret(c);
                    }
                    let o = rt.process_key_with_repeat(key, &ch, mods, repeat);
                    (o, rt.is_composing())
                } else {
                    return ServerResponse::passthrough_unhandled(false);
                };
                self.emit_candidate_state();
                ServerResponse {
                    eaten: out.eaten,
                    preedit: out.preedit.unwrap_or_default(),
                    commit: out.commit,
                    composing,
                    passthrough: out.passthrough,
                    wants_ctrl_alt_combos: out.wants_ctrl_alt_combos,
                }
            }
        }
    }

    fn current_flags(&self) -> (bool, bool) {
        self.runtime
            .lock()
            .map(|rt| (rt.is_passthrough(), rt.wants_ctrl_alt_combos()))
            .unwrap_or((false, false))
    }
}

/// Returns `true` if `pid` owns the current Win32 foreground window, the foreground
/// thread's focused/active window, or an embedded child window of the foreground window
/// (covering UWP `ApplicationFrameHost` and out-of-proc WebView2/OLE hosts).
fn win32_is_pid_foreground(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut fg_pid = 0u32;
        let fg_tid = GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        if fg_pid == pid {
            return true;
        }

        if fg_tid != 0 {
            let mut gui = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(fg_tid, &mut gui).is_ok() {
                if !gui.hwndFocus.0.is_null() {
                    let mut focus_pid = 0u32;
                    GetWindowThreadProcessId(gui.hwndFocus, Some(&mut focus_pid));
                    if focus_pid == pid {
                        return true;
                    }
                }
                if !gui.hwndActive.0.is_null() {
                    let mut active_pid = 0u32;
                    GetWindowThreadProcessId(gui.hwndActive, Some(&mut active_pid));
                    if active_pid == pid {
                        return true;
                    }
                }
            }
        }

        // Slow path (only reached on mismatch): check embedded child windows of `fg`
        // (e.g. UWP CoreWindow hosted inside ApplicationFrameHost).
        struct ChildSearch {
            target_pid: u32,
            found: bool,
        }
        unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut ChildSearch);
            let mut child_pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut child_pid));
            if child_pid == ctx.target_pid {
                ctx.found = true;
                return BOOL(0); // stop enumeration
            }
            BOOL(1)
        }
        let mut search = ChildSearch {
            target_pid: pid,
            found: false,
        };
        let _ = EnumChildWindows(
            Some(fg),
            Some(enum_child_proc),
            LPARAM(&mut search as *mut ChildSearch as isize),
        );
        search.found
    }
}

fn adapt_ui_candidate(c: zime_runtime::UiCandidate) -> UiCandidate {
    UiCandidate {
        text: c.text,
        display_text: c.display_text,
        score: c.score,
        segments: c
            .segments
            .into_iter()
            .map(|s| UiSegment {
                raw: s.raw,
                text: s.text,
                channel: parse_channel_kind(&s.channel),
            })
            .collect(),
        action: c.action,
    }
}

fn adapt_view_state(rt: &ZimeRuntime, last_touch: Option<TouchInfo>) -> CandidateViewState {
    let rv = rt.view_state();
    let candidates = rv.candidates.into_iter().map(adapt_ui_candidate).collect();
    let expanded_rows = rv
        .expanded_rows
        .into_iter()
        .map(|row| row.into_iter().map(adapt_ui_candidate).collect())
        .collect();

    CandidateViewState {
        visible: rv.visible,
        committed_prefix: rv.committed_prefix,
        raw_display: rv.preedit.clone(),
        preedit_text: rv.preedit,
        single_char_only: rv.single_char_only,
        candidates,
        page: rv.page,
        page_size: zime_runtime::PAGE_SIZE,
        selected_in_page: rv.selected_in_page,
        total_pages: rv.total_pages,
        caret: rv.caret,
        passthrough: rv.passthrough,
        last_touch,
        active_scheme: rv.mode_badge,
        active_layout: rt.keyboard_layout().name.clone(),
        ai_suggestion: rv.ai_suggestion,
        expanded: rv.expanded,
        expanded_rows,
        expanded_active_row: rv.expanded_active_row,
        expanded_start_page: rv.expanded_start_page,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zime_runtime::ModifierKey;

    #[test]
    fn test_win32_vk_mapping_for_modifiers_and_punct() {
        assert_eq!(
            KeyCode::from_win32_vk(0xA2, None).as_modifier_key(),
            Some(ModifierKey::LCtrl)
        );
        assert_eq!(
            KeyCode::from_win32_vk(0xA0, None).as_modifier_key(),
            Some(ModifierKey::LShift)
        );
        assert_eq!(KeyCode::from_win32_vk(0xBE, Some('.')), KeyCode::Period);
        assert_eq!(
            KeyCode::from_win32_vk(0x6E, Some('.')),
            KeyCode::NumpadDecimal
        );
    }

    #[test]
    fn test_finish_background_load_with_ui_notifier_never_deadlocks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use zime_runtime::{AssetLoader, RuntimeConfig, UserProfileManager};

        let (mut mgr, shared_rt, _app_root, _packs_root, _cfg_path) =
            EngineManager::new_boot_shell().expect("boot shell should initialize");
        let refresh_count = Arc::new(AtomicUsize::new(0));
        let counter = refresh_count.clone();
        mgr.set_ui_notifier(Arc::new(move |ev| {
            if matches!(ev, UiEvent::RefreshCandidate | UiEvent::CandidateChanged(_)) {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }));

        let cfg = RuntimeConfig::empty();
        let assets = AssetLoader::build_empty(cfg.engine.clone());
        let user_store = UserProfileManager::load(
            None,
            cfg.engine.user_model.half_life_hours,
            assets.engine.lexicon(),
        );
        let pre = PreloadedRuntime {
            config: cfg,
            assets,
            user_store,
        };

        // Regression test: previously deadlocked permanently inside `set_ui_notifier`'s
        // `RuntimeEvent::CandidateChanged` callback re-locking `self.runtime`.
        mgr.finish_background_load(pre);
        assert!(refresh_count.load(Ordering::SeqCst) >= 1);
        assert!(!shared_rt.lock().unwrap().is_loading());
    }

    #[test]
    fn test_taskbar_popup_menu_action_emits_show_context_menu() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut mgr, _shared_rt, _app_root, _packs_root, _cfg_path) =
            EngineManager::new_boot_shell().expect("boot shell should initialize");
        let menu_count = Arc::new(AtomicUsize::new(0));
        let counter = menu_count.clone();
        mgr.set_ui_notifier(Arc::new(move |ev| {
            if matches!(ev, UiEvent::ShowContextMenu) {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }));

        mgr.handle_request(ClientRequest::Menu {
            action: "popup_menu".to_string(),
        });
        mgr.handle_request(ClientRequest::Menu {
            action: "context_menu".to_string(),
        });
        assert_eq!(menu_count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_background_focus_in_does_not_interrupt_foreground_composition() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use zime_runtime::{AssetLoader, RuntimeConfig, UserProfileManager};

        let (mut mgr, shared_rt, _app_root, _packs_root, _cfg_path) =
            EngineManager::new_boot_shell().expect("boot shell should initialize");
        let mut cfg = RuntimeConfig::default();
        cfg.engine.channels.shuangpin.enabled = false;
        cfg.engine.channels.quanpin.enabled = true;
        cfg.engine.channels.jianpin.enabled = true;
        let mut assets = AssetLoader::build_empty(cfg.engine.clone());
        let lex = zime_core::Lexicon::load_from_str("你\tni\t80000\n", "");
        assets.engine = Arc::new(ZimeEngine::new(
            cfg.engine.clone(),
            lex,
            zime_core::TrigramLM::new(),
            None,
        ));
        let user_store = UserProfileManager::load(
            None,
            cfg.engine.user_model.half_life_hours,
            assets.engine.lexicon(),
        );
        mgr.finish_background_load(PreloadedRuntime {
            config: cfg,
            assets,
            user_store,
        });
        assert!(
            !shared_rt.lock().unwrap().is_passthrough(),
            "test runtime should start in Chinese mode"
        );

        let fg_pid = Arc::new(AtomicU32::new(1001));
        let fg_pid_clone = fg_pid.clone();
        mgr.set_foreground_checker(Arc::new(move |pid| pid == fg_pid_clone.load(Ordering::SeqCst)));

        // Foreground app (pid=1001) gains focus and starts composing "ni"
        mgr.handle_request(ClientRequest::FocusIn {
            session_id: 1001_001,
            hwnd: 0x1111,
            pid: 1001,
        });
        let r1 = mgr.handle_request(ClientRequest::Key {
            session_id: 1001_001,
            vk: b'N' as u32,
            ch: "n".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
            caret: None,
        });
        assert!(r1.composing, "expected composing for 'n', got {r1:?}");
        assert!(shared_rt.lock().unwrap().is_composing());

        // Background process (pid=2002) sends spurious FocusIn while pid=1001 is still foreground
        mgr.handle_request(ClientRequest::FocusIn {
            session_id: 2002_001,
            hwnd: 0x2222,
            pid: 2002,
        });

        // Active session and composition MUST remain intact!
        assert_eq!(mgr.active_session_id, 1001_001);
        assert_eq!(mgr.active_tsf_hwnd, 0x1111);
        assert!(shared_rt.lock().unwrap().is_composing());

        // Next keystroke in foreground app continues the same composition ("ni")
        let r2 = mgr.handle_request(ClientRequest::Key {
            session_id: 1001_001,
            vk: b'I' as u32,
            ch: "i".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
            caret: None,
        });
        assert!(r2.composing);
        assert_eq!(shared_rt.lock().unwrap().view_state().remaining_raw, "ni");

        // Now user genuinely switches foreground window to pid=3003
        fg_pid.store(3003, Ordering::SeqCst);
        mgr.handle_request(ClientRequest::FocusIn {
            session_id: 3003_001,
            hwnd: 0x3333,
            pid: 3003,
        });
        assert_eq!(mgr.active_session_id, 3003_001);
        assert_eq!(mgr.active_tsf_hwnd, 0x3333);
        assert!(!shared_rt.lock().unwrap().is_composing());
    }

    #[test]
    fn test_open_toolbox_lone_v_two_phase_and_repeat() {
        use zime_runtime::{AssetLoader, RuntimeConfig, UserProfileManager};

        let (mut mgr, shared_rt, _app_root, _packs_root, _cfg_path) =
            EngineManager::new_boot_shell().expect("boot shell should initialize");
        let mut cfg = RuntimeConfig::default();
        cfg.engine.shuangpin_scheme = "xiaohe".to_string();
        cfg.engine.channels.shuangpin.enabled = false;
        cfg.engine.channels.quanpin.enabled = true;
        cfg.input.shortcuts.open_toolbox = "v".to_string();
        let mut assets = AssetLoader::build_empty(cfg.engine.clone());
        let lex = zime_core::Lexicon::load_from_str("你\tni\t80000\n", "");
        assets.engine = Arc::new(ZimeEngine::new(
            cfg.engine.clone(),
            lex,
            zime_core::TrigramLM::new(),
            None,
        ));
        let user_store = UserProfileManager::load(
            None,
            cfg.engine.user_model.half_life_hours,
            assets.engine.lexicon(),
        );
        mgr.finish_background_load(PreloadedRuntime {
            config: cfg,
            assets,
            user_store,
        });
        mgr.handle_request(ClientRequest::FocusIn {
            session_id: 42,
            hwnd: 0x4242,
            pid: 42,
        });

        // 1. Fresh tap `v` in Quanpin opens toolbox menu and paired `Key` does not enter pinyin
        let t1 = mgr.handle_request(ClientRequest::TestKey {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
        });
        assert!(t1.eaten);
        assert!(t1.composing);
        let k1 = mgr.handle_request(ClientRequest::Key {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
            caret: None,
        });
        assert!(k1.eaten);
        assert!(shared_rt.lock().unwrap().is_toolbox_menu_active());

        // 2. Auto-repeat `v` keeps menu open without falling into pinyin
        let t2 = mgr.handle_request(ClientRequest::TestKey {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: true,
        });
        assert!(t2.eaten);
        let k2 = mgr.handle_request(ClientRequest::Key {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: true,
            caret: None,
        });
        assert!(k2.eaten);
        assert!(shared_rt.lock().unwrap().is_toolbox_menu_active());

        // 3. Second fresh tap `v` closes menu cleanly without entering pinyin
        let t3 = mgr.handle_request(ClientRequest::TestKey {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
        });
        assert!(t3.eaten);
        let k3 = mgr.handle_request(ClientRequest::Key {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
            caret: None,
        });
        assert!(k3.eaten);
        assert!(!shared_rt.lock().unwrap().is_toolbox_menu_active());
        assert!(!shared_rt.lock().unwrap().is_composing());

        // 4. Direct `Key` without `TestKey` (Chromium/Edge/Electron/Win11 Notepad)
        let dk1 = mgr.handle_request(ClientRequest::Key {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
            caret: None,
        });
        assert!(dk1.eaten);
        assert!(shared_rt.lock().unwrap().is_toolbox_menu_active());
        let dk_rep = mgr.handle_request(ClientRequest::Key {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: true,
            caret: None,
        });
        assert!(dk_rep.eaten);
        assert!(shared_rt.lock().unwrap().is_toolbox_menu_active());
        let dk_close = mgr.handle_request(ClientRequest::Key {
            session_id: 42,
            vk: b'V' as u32,
            ch: "v".to_string(),
            shift: false,
            ctrl: false,
            alt: false,
            down: true,
            repeat: false,
            caret: None,
        });
        assert!(dk_close.eaten);
        assert!(!shared_rt.lock().unwrap().is_toolbox_menu_active());
        assert!(!shared_rt.lock().unwrap().is_composing());
    }
}
