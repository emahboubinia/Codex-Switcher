//! TUI state, modal types, theme palette, and worker events.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::Color;
use serde_json::Value;

use crate::store::{profile_sort_key, usage_error_code, Store, REAUTH_REQUIRED};

// ── Modern Deep-Carbon Theme Palette ────────────────────────────────────────
pub const BG: Color = Color::Rgb(13, 17, 23); // #0d1117
pub const SURFACE: Color = Color::Rgb(19, 25, 34); // #131922
pub const ELEVATED: Color = Color::Rgb(27, 36, 51); // #1b2433
pub const BORDER: Color = Color::Rgb(40, 51, 69); // #283345
pub const BORDER_FOCUS: Color = Color::Rgb(88, 166, 255); // #58a6ff
pub const TEXT: Color = Color::Rgb(230, 237, 243); // #e6edf3
pub const MUTED: Color = Color::Rgb(139, 148, 158); // #8b949e
pub const DIM: Color = Color::Rgb(72, 79, 88); // #484f58
pub const ACCENT: Color = Color::Rgb(88, 166, 255); // #58a6ff
pub const GREEN: Color = Color::Rgb(63, 185, 80); // #3fb950
pub const VIOLET: Color = Color::Rgb(163, 113, 247); // #a371f7
pub const AMBER: Color = Color::Rgb(227, 179, 65); // #e3b341
pub const CORAL: Color = Color::Rgb(248, 81, 73); // #f85149

pub const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn quota_color(pct: f64) -> Color {
    if pct > 50.0 {
        GREEN
    } else if pct >= 20.0 {
        AMBER
    } else {
        CORAL
    }
}

pub fn plan_style(plan: &str) -> (Color, Color) {
    match plan.to_lowercase().as_str() {
        "pro" => (VIOLET, Color::Rgb(42, 28, 66)),
        "plus" => (ACCENT, Color::Rgb(20, 41, 66)),
        "team" | "enterprise" => (GREEN, Color::Rgb(20, 46, 30)),
        _ => (MUTED, Color::Rgb(33, 38, 45)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    pub kind: ToastKind,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKind {
    Switch { open_app: bool },
    Delete,
}

#[derive(Debug, Clone)]
pub enum ModalState {
    Confirm {
        kind: ConfirmKind,
        profile_id: String,
        title: String,
        body: String,
        confirm_label: String,
        /// `false` = Cancel (safe default), `true` = Confirm.
        focus_confirm: bool,
    },
    AddAccount {
        name: String,
        device: bool,
        /// 0 = name input, 1 = device checkbox, 2 = Cancel, 3 = Start Login
        focus: usize,
    },
    Rename {
        profile_id: String,
        current_name: String,
        value: String,
        /// 0 = input, 1 = Cancel, 2 = Save
        focus: usize,
    },
    Details {
        title: String,
        body: String,
        scroll: u16,
    },
    Help {
        scroll: u16,
    },
    Options {
        selected: usize,
        items: Vec<OptionItem>,
    },
}

#[derive(Debug, Clone)]
pub struct OptionItem {
    pub id: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub disabled: bool,
}

#[derive(Debug)]
pub enum WorkerEvent {
    ProcessStatus {
        chatgpt_running: bool,
        codex_count: usize,
        local_updated: bool,
    },
    ProbeProgress {
        profile_id: String,
        ok: bool,
        reauth: bool,
    },
    ProbeAllDone {
        ok: usize,
        total: usize,
    },
    ProbeOneDone {
        profile_id: String,
        error: Option<String>,
    },
    SwitchDone {
        message: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone)]
pub struct FooterHitbox {
    pub rect: Rect,
    pub action: &'static str,
}

pub struct AppState {
    pub store: Store,
    pub profiles: Vec<Value>,
    pub visible: Vec<Value>,
    pub active_id: Option<String>,
    pub best_id: Option<String>,
    pub hidden_count: usize,
    pub selected: usize,
    pub sort_name: bool,
    pub show_hidden: bool,
    pub mask_emails: bool,
    pub filter_open: bool,
    pub filter_text: String,
    pub chatgpt_running: bool,
    pub codex_count: usize,
    pub busy_ids: HashSet<String>,
    pub switching: bool,
    pub auto_refresh_mins: Option<u64>,
    pub spinner_tick: usize,
    pub modal: Option<ModalState>,
    pub toast: Option<Toast>,
    pub should_quit: bool,
    /// Clickable row hitboxes updated on each frame render.
    pub table_body_rect: Rect,
    pub table_scroll_offset: usize,
    pub footer_hitboxes: Vec<FooterHitbox>,
}

impl AppState {
    pub fn new(store: Store, auto_refresh_mins: Option<u64>) -> Self {
        let mut s = Self {
            store,
            profiles: Vec::new(),
            visible: Vec::new(),
            active_id: None,
            best_id: None,
            hidden_count: 0,
            selected: 0,
            sort_name: false,
            show_hidden: false,
            mask_emails: true,
            filter_open: false,
            filter_text: String::new(),
            chatgpt_running: false,
            codex_count: 0,
            busy_ids: HashSet::new(),
            switching: false,
            auto_refresh_mins,
            spinner_tick: 0,
            modal: None,
            toast: None,
            should_quit: false,
            table_body_rect: Rect::default(),
            table_scroll_offset: 0,
            footer_hitboxes: Vec::new(),
        };
        s.reload();
        s
    }

    pub fn is_busy(&self) -> bool {
        self.switching || !self.busy_ids.is_empty()
    }

    pub fn spinner(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_tick % SPINNER_FRAMES.len()]
    }

    pub fn push_toast(&mut self, msg: impl Into<String>, kind: ToastKind, secs: u64) {
        self.toast = Some(Toast {
            message: msg.into(),
            kind,
            expires_at: Instant::now() + Duration::from_secs(secs),
        });
    }

    pub fn expire_toast(&mut self) -> bool {
        if let Some(ref t) = self.toast {
            if Instant::now() >= t.expires_at {
                self.toast = None;
                return true;
            }
        }
        false
    }

    pub fn selected_profile(&self) -> Option<&Value> {
        self.visible.get(self.selected)
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.selected_profile()
            .and_then(|p| p.get("id").and_then(Value::as_str))
    }

    pub fn active_profile(&self) -> Option<&Value> {
        let aid = self.active_id.as_deref()?;
        self.profiles
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(aid))
    }

    pub fn best_profile(&self) -> Option<&Value> {
        let bid = self.best_id.as_deref()?;
        self.profiles
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(bid))
    }

    pub fn fleet_counts(&self) -> (usize, usize, usize, usize) {
        let mut healthy = 0usize;
        let mut low = 0usize;
        let mut reauth = 0usize;
        let mut unprobed = 0usize;
        for p in &self.profiles {
            if let Some(u) = p.get("last_usage").filter(|v| v.is_object()) {
                if let Some(code) = usage_error_code(u) {
                    if code == REAUTH_REQUIRED {
                        reauth += 1;
                    } else {
                        unprobed += 1;
                    }
                    continue;
                }
                let score = crate::store::profile_score(p);
                if score < 0.0 {
                    unprobed += 1;
                } else if score < 20.0 {
                    low += 1;
                } else {
                    healthy += 1;
                }
            } else {
                unprobed += 1;
            }
        }
        (healthy, low, reauth, unprobed)
    }

    pub fn reload(&mut self) {
        let prev_id = self.selected_id().map(str::to_string);
        self.profiles = self.store.list_profiles(true);
        self.active_id = self
            .store
            .active_profile()
            .and_then(|p| p.get("id").and_then(Value::as_str).map(str::to_string));
        self.best_id = self
            .store
            .best_profile(false)
            .and_then(|p| p.get("id").and_then(Value::as_str).map(str::to_string));
        self.hidden_count = self
            .profiles
            .iter()
            .filter(|p| p.get("hidden").and_then(Value::as_bool).unwrap_or(false))
            .count();

        let ft = self.filter_text.trim().to_lowercase();
        let mut vis: Vec<Value> = self
            .profiles
            .iter()
            .filter(|p| {
                self.show_hidden || !p.get("hidden").and_then(Value::as_bool).unwrap_or(false)
            })
            .filter(|p| {
                if ft.is_empty() {
                    return true;
                }
                let name = p
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                let email = p
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                let plan = p
                    .get("plan")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                name.contains(&ft) || email.contains(&ft) || plan.contains(&ft)
            })
            .cloned()
            .collect();

        if self.sort_name {
            vis.sort_by(|a, b| {
                let an = a
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                let bn = b
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                an.cmp(&bn)
            });
        } else {
            vis.sort_by_key(|p| std::cmp::Reverse(profile_sort_key(p)));
        }

        self.visible = vis;
        if let Some(pid) = prev_id {
            if let Some(pos) = self
                .visible
                .iter()
                .position(|p| p.get("id").and_then(Value::as_str) == Some(pid.as_str()))
            {
                self.selected = pos;
                return;
            }
        }
        if self.visible.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.visible.len() - 1);
        }
    }

    pub fn select_next(&mut self) {
        if !self.visible.is_empty() {
            self.selected = (self.selected + 1).min(self.visible.len() - 1);
        }
    }

    pub fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn build_options(&self) -> Vec<OptionItem> {
        let sel = self.selected_profile();
        let has_row = sel.is_some();
        let is_hidden = sel
            .and_then(|p| p.get("hidden").and_then(Value::as_bool))
            .unwrap_or(false);
        let busy = self.is_busy();
        vec![
            OptionItem {
                id: "details",
                key: "d",
                label: "Details",
                disabled: !has_row,
            },
            OptionItem {
                id: "switch_open",
                key: "Enter",
                label: "Switch & reopen ChatGPT",
                disabled: !has_row || busy,
            },
            OptionItem {
                id: "switch_only",
                key: "s",
                label: "Switch without reopening",
                disabled: !has_row || busy,
            },
            OptionItem {
                id: "best",
                key: "b",
                label: "Switch to best available",
                disabled: self.best_id.is_none() || busy,
            },
            OptionItem {
                id: "refresh_one",
                key: "r / u",
                label: "Refresh selected",
                disabled: !has_row || busy,
            },
            OptionItem {
                id: "refresh_all",
                key: "R / U",
                label: "Refresh all visible",
                disabled: self.visible.is_empty() || busy,
            },
            OptionItem {
                id: "add_account",
                key: "a",
                label: "Add account / sign in again",
                disabled: busy,
            },
            OptionItem {
                id: "delete",
                key: "Del / x",
                label: "Remove saved profile…",
                disabled: self.selected_id().is_none() || busy,
            },
            OptionItem {
                id: "open_filter",
                key: "/",
                label: "Find profiles",
                disabled: false,
            },
            OptionItem {
                id: "sort",
                key: "t",
                label: if self.sort_name {
                    "Sort by usage"
                } else {
                    "Sort by name"
                },
                disabled: false,
            },
            OptionItem {
                id: "toggle_mask",
                key: "m",
                label: if self.mask_emails {
                    "Show full emails"
                } else {
                    "Mask emails"
                },
                disabled: false,
            },
            OptionItem {
                id: "toggle_show_hidden",
                key: "v",
                label: if self.show_hidden {
                    "Hide hidden profiles"
                } else {
                    "Show hidden profiles"
                },
                disabled: false,
            },
            OptionItem {
                id: "rename",
                key: "n",
                label: "Rename selected",
                disabled: !has_row || busy,
            },
            OptionItem {
                id: "toggle_hide",
                key: "h",
                label: if is_hidden {
                    "Unhide selected"
                } else {
                    "Hide selected"
                },
                disabled: !has_row || busy,
            },
            OptionItem {
                id: "help",
                key: "F1 / ?",
                label: "Keyboard help",
                disabled: false,
            },
            OptionItem {
                id: "quit",
                key: "q",
                label: "Quit",
                disabled: busy,
            },
        ]
    }
}
