//! Interactive `ratatui` + `crossterm` event loop and background worker orchestration.

pub mod modals;
pub mod render;
pub mod state;

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use serde_json::Value;

use crate::cli::{
    format_bar_plain, format_reset, format_tokens, labeled_usage_windows, MIN_AUTO_REFRESH_MINS,
};
use crate::jwtinfo::mask_email;
use crate::login::add_account;
use crate::probe::{probe_all, probe_profile};
use crate::procs;
use crate::store::{usage_error_code, usage_error_text, Store, REAUTH_REQUIRED};
use crate::switch::switch_to;

pub use render::render_frame;
pub use state::{AppState, ConfirmKind, ModalState, ToastKind, WorkerEvent};

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        let _ = execute!(io::stdout(), crossterm::cursor::Show);
    }
}

fn spawn_process_check(store: Store, tx: Sender<WorkerEvent>) {
    thread::spawn(move || {
        let chatgpt_running = procs::chatgpt_running();
        let codex_count = procs::codex_procs(true).len();
        let local_updated = crate::probe::sync_active_local_usage(&store);
        let _ = tx.send(WorkerEvent::ProcessStatus {
            chatgpt_running,
            codex_count,
            local_updated,
        });
    });
}

fn spawn_probe_one(store: Store, profile_id: String, tx: Sender<WorkerEvent>) {
    thread::spawn(move || {
        let res = probe_profile(&store, &profile_id, Duration::from_secs(20));
        let error = match res {
            Ok(usage) => usage_error_text(&usage).map(str::to_string),
            Err(_) => Some("Refresh failed. Check account details.".to_string()),
        };
        let _ = tx.send(WorkerEvent::ProbeOneDone { profile_id, error });
    });
}

fn spawn_probe_all(store: Store, ids: Vec<String>, tx: Sender<WorkerEvent>) {
    thread::spawn(move || {
        let total = ids.len();
        let mut ok_count = 0usize;
        let tx_prog = tx.clone();
        let mut cb = |pid: &str, usage: &Value| {
            let err_code = usage_error_code(usage);
            let ok = err_code.is_none();
            if ok {
                ok_count += 1;
            }
            let _ = tx_prog.send(WorkerEvent::ProbeProgress {
                profile_id: pid.to_string(),
                ok,
                reauth: err_code == Some(REAUTH_REQUIRED),
            });
        };
        let _ = probe_all(&store, &ids, Duration::from_secs(20), Some(&mut cb));
        let _ = tx.send(WorkerEvent::ProbeAllDone {
            ok: ok_count,
            total,
        });
    });
}

fn spawn_switch(store: Store, profile_id: String, open_app: bool, tx: Sender<WorkerEvent>) {
    thread::spawn(move || {
        let evt = match switch_to(&store, &profile_id, open_app, false) {
            Ok(res) => {
                let name = res
                    .profile
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut msg = format!("Switched to {name}");
                if res.opened_app {
                    msg.push_str(" and reopened ChatGPT.app");
                }
                for w in res.warnings {
                    msg.push_str(" | ");
                    msg.push_str(&w);
                }
                WorkerEvent::SwitchDone {
                    message: msg,
                    is_error: false,
                }
            }
            Err(e) => WorkerEvent::SwitchDone {
                message: e,
                is_error: true,
            },
        };
        let _ = tx.send(evt);
    });
}

fn open_details_modal(state: &mut AppState) {
    let Some(p) = state.selected_profile() else {
        return;
    };
    let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
    let name = p.get("name").and_then(Value::as_str).unwrap_or(pid);
    let email = if state.mask_emails {
        mask_email(p.get("email").and_then(Value::as_str))
    } else {
        p.get("email")
            .and_then(Value::as_str)
            .unwrap_or("(unknown)")
            .to_string()
    };
    let acct_id = p.get("account_id").and_then(Value::as_str).unwrap_or("");
    let acct_short = if acct_id.chars().count() > 12 {
        format!("{}…", acct_id.chars().take(12).collect::<String>())
    } else if acct_id.is_empty() {
        "(none)".to_string()
    } else {
        acct_id.to_string()
    };
    let plan = p.get("plan").and_then(Value::as_str).unwrap_or("unknown");
    let created = p.get("created").and_then(Value::as_str).unwrap_or("--");
    let last_probe = p
        .get("last_probe")
        .and_then(Value::as_str)
        .unwrap_or("never");
    let usage = p.get("last_usage").filter(|v| v.is_object());
    let source = usage
        .and_then(|u| u.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("--");
    let err_code = usage.and_then(usage_error_code);
    let mut error_str = usage
        .and_then(usage_error_text)
        .unwrap_or("none")
        .to_string();
    if err_code == Some(REAUTH_REQUIRED) {
        if state.active_id.as_deref() == Some(pid) {
            error_str.push_str("\nRun `codex login`, then `codex-switch import-current`.");
        } else {
            error_str.push_str("\nPress Esc, then a. Sign in with this same account, then u.");
        }
    }

    let mut quota_lines = String::new();
    let mut raw_str = "none".to_string();
    if let Some(u) = usage {
        if err_code.is_none() {
            for (label, window) in labeled_usage_windows(u) {
                let reset = format_reset(window.get("resets_at").and_then(Value::as_i64), None);
                quota_lines.push_str(&format!(
                    "{label:<3} left:    {}  (resets {reset})\n",
                    format_bar_plain(Some(window), 10),
                ));
            }
            let today = format_tokens(u.get("today_tokens").and_then(Value::as_i64));
            quota_lines.push_str(&format!("Today:      {today}\n"));
            if let Some(raw) = u.get("raw").filter(|v| !v.is_null()) {
                if let Ok(pretty) = serde_json::to_string_pretty(raw) {
                    raw_str = pretty;
                }
            }
        }
    }

    let body = format!(
        "Name:       {name}\n\
         Email:      {email}\n\
         Plan:       {plan}\n\
         Account ID: {acct_short}\n\
         Created:    {created}\n\
         Last probe: {last_probe}\n\
         Source:     {source}\n\
         {quota_lines}\
         Error:      {error_str}\n\n\
         Raw limits:\n{raw_str}"
    );
    state.modal = Some(ModalState::Details {
        title: format!("Details — {name}"),
        body,
        scroll: 0,
    });
}

fn open_switch_confirm(state: &mut AppState, target_profile: Value, open_app: bool) {
    if state.is_busy() {
        return;
    }
    let pid = target_profile
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if target_profile
        .get("last_usage")
        .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED))
    {
        if let Some(pos) = state
            .visible
            .iter()
            .position(|p| p.get("id").and_then(Value::as_str) == Some(pid.as_str()))
        {
            state.selected = pos;
        }
        open_details_modal(state);
        return;
    }
    let name = target_profile
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&pid);
    let email = if state.mask_emails {
        mask_email(target_profile.get("email").and_then(Value::as_str))
    } else {
        target_profile
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let action_text = if open_app {
        "quit ChatGPT.app, swap auth.json, and reopen ChatGPT.app"
    } else {
        "quit ChatGPT.app and swap auth.json (without reopening)"
    };
    let body = format!(
        "Switch to {name} ({email})?\n\n\
         This will {action_text}.\n\
         Your live auth.json will be saved back and backed up first."
    );
    state.modal = Some(ModalState::Confirm {
        kind: ConfirmKind::Switch { open_app },
        profile_id: pid,
        title: "Confirm Account Switch".to_string(),
        body,
        confirm_label: "Switch".to_string(),
        focus_confirm: false,
    });
}

fn dispatch_action(
    state: &mut AppState,
    action: &str,
    tx: &Sender<WorkerEvent>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) {
    match action {
        "options" => {
            let items = state.build_options();
            state.modal = Some(ModalState::Options { selected: 0, items });
        }
        "sort" => {
            state.sort_name = !state.sort_name;
            state.reload();
        }
        "switch_open" => {
            if let Some(p) = state.selected_profile().cloned() {
                open_switch_confirm(state, p, true);
            }
        }
        "switch_only" => {
            if let Some(p) = state.selected_profile().cloned() {
                open_switch_confirm(state, p, false);
            }
        }
        "best" => {
            if let Some(p) = state.best_profile().cloned() {
                open_switch_confirm(state, p, true);
            }
        }
        "details" => open_details_modal(state),
        "refresh_one" => {
            if state.is_busy() {
                return;
            }
            if let Some(pid) = state.selected_id().map(str::to_string) {
                state.busy_ids.insert(pid.clone());
                spawn_probe_one(state.store.clone(), pid, tx.clone());
            }
        }
        "refresh_all" => {
            if state.is_busy() || state.visible.is_empty() {
                return;
            }
            let ids: Vec<String> = state
                .visible
                .iter()
                .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            for id in &ids {
                state.busy_ids.insert(id.clone());
            }
            spawn_probe_all(state.store.clone(), ids, tx.clone());
        }
        "add_account" => {
            if !state.is_busy() {
                state.modal = Some(ModalState::AddAccount {
                    name: String::new(),
                    device: false,
                    focus: 0,
                });
            }
        }
        "rename" => {
            if state.is_busy() {
                return;
            }
            if let Some(p) = state.selected_profile() {
                let pid = p
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = p
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&pid)
                    .to_string();
                state.modal = Some(ModalState::Rename {
                    profile_id: pid,
                    current_name: name.clone(),
                    value: name,
                    focus: 0,
                });
            }
        }
        "toggle_hide" => {
            if state.is_busy() {
                return;
            }
            if let Some(pid) = state.selected_id().map(str::to_string) {
                let res = state
                    .store
                    .lock()
                    .and_then(|_l| state.store.set_hidden(&pid, None));
                match res {
                    Ok(updated) => {
                        let name = updated.get("name").and_then(Value::as_str).unwrap_or(&pid);
                        let hidden = updated
                            .get("hidden")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        state.push_toast(
                            format!(
                                "'{name}' is now {}.",
                                if hidden { "hidden" } else { "visible" }
                            ),
                            ToastKind::Info,
                            3,
                        );
                    }
                    Err(e) => state.push_toast(e, ToastKind::Error, 5),
                }
                state.reload();
            }
        }
        "toggle_show_hidden" => {
            state.show_hidden = !state.show_hidden;
            state.reload();
        }
        "toggle_mask" => {
            state.mask_emails = !state.mask_emails;
        }
        "delete" => {
            if state.is_busy() {
                return;
            }
            if let Some(pid) = state.selected_id() {
                let name = state
                    .selected_profile()
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(pid);
                let body = format!(
                    "Remove '{name}' from the switcher vault?\n\n\
                     This deletes its saved login and cached usage. \
                     Codex uses a separate live login."
                );
                state.modal = Some(ModalState::Confirm {
                    kind: ConfirmKind::Delete,
                    profile_id: pid.to_string(),
                    title: "Remove Saved Profile".to_string(),
                    body,
                    confirm_label: "Remove".to_string(),
                    focus_confirm: false,
                });
            }
        }
        "open_filter" => {
            state.filter_open = true;
        }
        "clear_filter" => {
            state.filter_open = false;
            state.filter_text.clear();
            state.reload();
        }
        "help" => {
            state.modal = Some(ModalState::Help { scroll: 0 });
        }
        "quit" => {
            if !state.is_busy() {
                state.should_quit = true;
            }
        }
        "run_login_internal" => {
            // handled directly inside modal handler
            let _ = terminal;
        }
        _ => {}
    }
}

fn run_interactive_login(
    state: &mut AppState,
    name: Option<String>,
    device: bool,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        crossterm::cursor::Show
    );

    let res = add_account(&state.store, name.as_deref(), device);

    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    );
    let _ = terminal.clear();

    match res {
        Ok((profile, created)) => {
            let verb = if created { "Added" } else { "Updated" };
            let pname = profile.get("name").and_then(Value::as_str).unwrap_or("");
            state.push_toast(format!("{verb} account '{pname}'"), ToastKind::Info, 4);
        }
        Err(e) => state.push_toast(e, ToastKind::Error, 7),
    }
    state.reload();
}

fn handle_modal_key(
    state: &mut AppState,
    key: KeyEvent,
    tx: &Sender<WorkerEvent>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) {
    let Some(mut modal) = state.modal.take() else {
        return;
    };
    let mut keep = true;

    match &mut modal {
        ModalState::Confirm {
            kind,
            profile_id,
            focus_confirm,
            ..
        } => match key.code {
            KeyCode::Esc => keep = false,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                *focus_confirm = !*focus_confirm;
            }
            KeyCode::Enter => {
                keep = false;
                if *focus_confirm && !state.is_busy() {
                    match *kind {
                        ConfirmKind::Switch { open_app } => {
                            state.switching = true;
                            spawn_switch(
                                state.store.clone(),
                                profile_id.clone(),
                                open_app,
                                tx.clone(),
                            );
                        }
                        ConfirmKind::Delete => {
                            let res = state.store.profile_lock(profile_id).and_then(|_pl| {
                                state
                                    .store
                                    .lock()
                                    .and_then(|_sl| state.store.delete_by_id(profile_id))
                            });
                            match res {
                                Ok(deleted) => {
                                    let name = deleted
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or(profile_id);
                                    state.push_toast(
                                        format!("Removed '{name}'."),
                                        ToastKind::Info,
                                        3,
                                    );
                                }
                                Err(e) => state.push_toast(e, ToastKind::Error, 5),
                            }
                            state.reload();
                        }
                    }
                }
            }
            _ => {}
        },

        ModalState::AddAccount {
            name,
            device,
            focus,
        } => match key.code {
            KeyCode::Esc => keep = false,
            KeyCode::Tab | KeyCode::Down => *focus = (*focus + 1) % 4,
            KeyCode::BackTab | KeyCode::Up => *focus = (*focus + 3) % 4,
            KeyCode::Char(' ') if *focus == 1 => *device = !*device,
            KeyCode::Backspace if *focus == 0 => {
                name.pop();
            }
            KeyCode::Char(c) if *focus == 0 && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                name.push(c);
            }
            KeyCode::Enter => {
                if *focus == 1 {
                    *device = !*device;
                } else if *focus == 2 {
                    keep = false;
                } else {
                    let chosen_name = (!name.trim().is_empty()).then(|| name.trim().to_string());
                    let use_device = *device;
                    state.modal = None;
                    run_interactive_login(state, chosen_name, use_device, terminal);
                    return;
                }
            }
            _ => {}
        },

        ModalState::Rename {
            profile_id,
            value,
            focus,
            ..
        } => match key.code {
            KeyCode::Esc => keep = false,
            KeyCode::Tab | KeyCode::Down => *focus = (*focus + 1) % 3,
            KeyCode::BackTab | KeyCode::Up => *focus = (*focus + 2) % 3,
            KeyCode::Backspace if *focus == 0 => {
                value.pop();
            }
            KeyCode::Char(c) if *focus == 0 && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                value.push(c);
            }
            KeyCode::Enter => {
                keep = false;
                if *focus != 1 {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        let res = state
                            .store
                            .lock()
                            .and_then(|_l| state.store.rename(profile_id, trimmed));
                        match res {
                            Ok(u) => state.push_toast(
                                format!(
                                    "Renamed to '{}'",
                                    u.get("name").and_then(Value::as_str).unwrap_or("")
                                ),
                                ToastKind::Info,
                                3,
                            ),
                            Err(e) => state.push_toast(e, ToastKind::Error, 5),
                        }
                        state.reload();
                    }
                }
            }
            _ => {}
        },

        ModalState::Details { scroll, .. } | ModalState::Help { scroll } => match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => keep = false,
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown => *scroll = scroll.saturating_add(8),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(8),
            _ => {}
        },

        ModalState::Options { selected, items } => match key.code {
            KeyCode::Esc => keep = false,
            KeyCode::Down | KeyCode::Char('j') => {
                if !items.is_empty() {
                    *selected = (*selected + 1).min(items.len() - 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
            KeyCode::Enter => {
                keep = false;
                if let Some(item) = items.get(*selected) {
                    if !item.disabled {
                        let act = item.id;
                        state.modal = None;
                        dispatch_action(state, act, tx, terminal);
                        return;
                    }
                }
            }
            _ => {}
        },
    }

    if keep {
        state.modal = Some(modal);
    }
}

fn handle_key(
    state: &mut AppState,
    key: KeyEvent,
    tx: &Sender<WorkerEvent>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) {
    if key.kind != KeyEventKind::Press {
        return;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        if !state.is_busy() {
            state.should_quit = true;
        }
        return;
    }
    if state.modal.is_some() {
        handle_modal_key(state, key, tx, terminal);
        return;
    }

    if state.filter_open {
        match key.code {
            KeyCode::Esc => dispatch_action(state, "clear_filter", tx, terminal),
            KeyCode::Enter => {
                state.filter_open = false;
            }
            KeyCode::Backspace => {
                state.filter_text.pop();
                state.reload();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.filter_text.push(c);
                state.reload();
            }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Down | KeyCode::Char('j') => state.select_next(),
        KeyCode::Up | KeyCode::Char('k') => state.select_prev(),
        KeyCode::Home => state.selected = 0,
        KeyCode::End => {
            if !state.visible.is_empty() {
                state.selected = state.visible.len() - 1;
            }
        }
        KeyCode::Enter => dispatch_action(state, "switch_open", tx, terminal),
        KeyCode::Esc => {
            if !state.filter_text.is_empty() {
                dispatch_action(state, "clear_filter", tx, terminal);
            }
        }
        KeyCode::Char('o') => dispatch_action(state, "options", tx, terminal),
        KeyCode::Char('t') => dispatch_action(state, "sort", tx, terminal),
        KeyCode::Char('s') => dispatch_action(state, "switch_only", tx, terminal),
        KeyCode::Char('b') => dispatch_action(state, "best", tx, terminal),
        KeyCode::Char('a') => dispatch_action(state, "add_account", tx, terminal),
        KeyCode::Char('d') => dispatch_action(state, "details", tx, terminal),
        KeyCode::Char('r' | 'u') => dispatch_action(state, "refresh_one", tx, terminal),
        KeyCode::Char('R' | 'U') => dispatch_action(state, "refresh_all", tx, terminal),
        KeyCode::Char('n') => dispatch_action(state, "rename", tx, terminal),
        KeyCode::Char('h') => dispatch_action(state, "toggle_hide", tx, terminal),
        KeyCode::Char('v') => dispatch_action(state, "toggle_show_hidden", tx, terminal),
        KeyCode::Delete | KeyCode::Backspace | KeyCode::Char('x') => {
            dispatch_action(state, "delete", tx, terminal)
        }
        KeyCode::Char('m') => dispatch_action(state, "toggle_mask", tx, terminal),
        KeyCode::Char('/') => dispatch_action(state, "open_filter", tx, terminal),
        KeyCode::F(1) | KeyCode::Char('?') => dispatch_action(state, "help", tx, terminal),
        KeyCode::Char('q') => dispatch_action(state, "quit", tx, terminal),
        _ => {}
    }
}

fn handle_mouse(
    state: &mut AppState,
    mouse: MouseEvent,
    tx: &Sender<WorkerEvent>,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
) {
    if state.modal.is_some() {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollDown => state.select_next(),
        MouseEventKind::ScrollUp => state.select_prev(),
        MouseEventKind::Down(MouseButton::Left) => {
            let col = mouse.column;
            let row = mouse.row;
            // Footer keycaps
            let hit = state
                .footer_hitboxes
                .iter()
                .find(|h| {
                    col >= h.rect.x
                        && col < h.rect.x + h.rect.width
                        && row >= h.rect.y
                        && row < h.rect.y + h.rect.height
                })
                .map(|h| h.action);
            if let Some(action) = hit {
                dispatch_action(state, action, tx, terminal);
                return;
            }
            // Table rows
            let body = state.table_body_rect;
            if col >= body.x
                && col < body.x + body.width
                && row >= body.y
                && row < body.y + body.height
            {
                let clicked_idx = state.table_scroll_offset + (row - body.y) as usize;
                if clicked_idx < state.visible.len() {
                    state.selected = clicked_idx;
                }
            }
        }
        _ => {}
    }
}

fn drain_events(state: &mut AppState, rx: &Receiver<WorkerEvent>) -> bool {
    let mut dirty = false;
    while let Ok(evt) = rx.try_recv() {
        dirty = true;
        match evt {
            WorkerEvent::ProcessStatus {
                chatgpt_running,
                codex_count,
                local_updated,
            } => {
                state.chatgpt_running = chatgpt_running;
                state.codex_count = codex_count;
                if local_updated {
                    state.reload();
                }
            }
            WorkerEvent::ProbeProgress { profile_id, .. } => {
                state.busy_ids.remove(&profile_id);
                state.reload();
            }
            WorkerEvent::ProbeAllDone { ok, total } => {
                state.busy_ids.clear();
                state.reload();
                let failed = total.saturating_sub(ok);
                if failed > 0 {
                    state.push_toast(
                        format!("Refreshed {ok}/{total}. {failed} need attention (d for details)."),
                        ToastKind::Warn,
                        6,
                    );
                } else {
                    state.push_toast(
                        format!("Refreshed {ok}/{total} profiles."),
                        ToastKind::Info,
                        4,
                    );
                }
            }
            WorkerEvent::ProbeOneDone { profile_id, error } => {
                state.busy_ids.remove(&profile_id);
                state.reload();
                match error {
                    Some(e) => state.push_toast(e, ToastKind::Warn, 5),
                    None => state.push_toast("Usage refreshed.", ToastKind::Info, 3),
                }
            }
            WorkerEvent::SwitchDone { message, is_error } => {
                state.switching = false;
                state.reload();
                state.push_toast(
                    message,
                    if is_error {
                        ToastKind::Error
                    } else {
                        ToastKind::Info
                    },
                    if is_error { 7 } else { 4 },
                );
            }
        }
    }
    dirty
}

pub fn run_tui(store: Store, auto_refresh_mins: Option<u64>) -> io::Result<()> {
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let _ = terminal.clear();

    let effective_auto = auto_refresh_mins.map(|m| m.max(MIN_AUTO_REFRESH_MINS));
    let _ = crate::probe::sync_active_local_usage(&store);
    let mut state = AppState::new(store.clone(), effective_auto);
    let (tx, rx) = mpsc::channel::<WorkerEvent>();

    spawn_process_check(store.clone(), tx.clone());
    let mut last_proc_poll = Instant::now();
    let mut last_auto_refresh = Instant::now();
    let mut last_tick = Instant::now();
    let tick_rate = Duration::from_millis(80);
    let mut dirty = true;

    loop {
        if dirty {
            terminal.draw(|frame| render_frame(&mut state, frame))?;
            dirty = false;
        }

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(k) => {
                    handle_key(&mut state, k, &tx, &mut terminal);
                    dirty = true;
                }
                Event::Mouse(m) => {
                    handle_mouse(&mut state, m, &tx, &mut terminal);
                    dirty = true;
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }

        if drain_events(&mut state, &rx) {
            dirty = true;
        }

        if last_tick.elapsed() >= tick_rate {
            last_tick = Instant::now();
            if state.is_busy() {
                state.spinner_tick = state.spinner_tick.wrapping_add(1);
                dirty = true;
            }
            if state.expire_toast() {
                dirty = true;
            }
        }

        if last_proc_poll.elapsed() >= Duration::from_secs(15) {
            last_proc_poll = Instant::now();
            if state.modal.is_none() {
                spawn_process_check(store.clone(), tx.clone());
                state.reload();
                dirty = true;
            }
        }

        if let Some(mins) = state.auto_refresh_mins {
            if last_auto_refresh.elapsed() >= Duration::from_secs(mins * 60) {
                last_auto_refresh = Instant::now();
                if state.modal.is_none() && !state.is_busy() && !state.visible.is_empty() {
                    dispatch_action(&mut state, "refresh_all", &tx, &mut terminal);
                    dirty = true;
                }
            }
        }

        if state.should_quit {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::{TerminalOptions, Viewport};
    use std::fs;
    use std::path::Path;

    const TEST_AUTH: &[u8] = br#"{"tokens":{"account_id":"test-account"}}"#;

    fn temporary_store(home: &Path) -> Store {
        let live = home.join("live");
        fs::create_dir(&live).unwrap();
        Store::new(Some(home.join("vault")), Some(live))
    }

    fn input_terminal() -> Terminal<CrosstermBackend<io::Stdout>> {
        Terminal::with_options(
            CrosstermBackend::new(io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap()
    }

    fn press(state: &mut AppState, code: KeyCode) {
        let (tx, _rx) = mpsc::channel();
        handle_key(
            state,
            KeyEvent::new(code, KeyModifiers::NONE),
            &tx,
            &mut input_terminal(),
        );
    }

    #[test]
    fn remove_shortcuts_default_to_cancel_and_respect_filter_focus() {
        let home = tempfile::tempdir().unwrap();
        let store = temporary_store(home.path());
        let (profile, _) = store.import_auth(TEST_AUTH, Some("Main"), false).unwrap();
        let id = profile["id"].as_str().unwrap();
        let mut state = AppState::new(store.clone(), None);

        for key in [KeyCode::Delete, KeyCode::Backspace, KeyCode::Char('x')] {
            press(&mut state, key);
            assert!(matches!(
                &state.modal,
                Some(ModalState::Confirm {
                    kind: ConfirmKind::Delete,
                    profile_id,
                    focus_confirm: false,
                    ..
                }) if profile_id == id
            ));
            press(&mut state, KeyCode::Enter);
            assert!(state.modal.is_none());
            assert!(store.get_profile(id).is_some());
        }

        press(&mut state, KeyCode::Char('/'));
        press(&mut state, KeyCode::Char('m'));
        press(&mut state, KeyCode::Backspace);
        press(&mut state, KeyCode::Delete);
        assert!(state.filter_text.is_empty());
        assert!(state.filter_open);
        assert!(state.modal.is_none());
    }

    #[test]
    fn remove_footer_opens_confirmation_and_removes_only_the_saved_profile() {
        let home = tempfile::tempdir().unwrap();
        let store = temporary_store(home.path());
        let (profile, _) = store.import_auth(TEST_AUTH, Some("Main"), true).unwrap();
        let id = profile["id"].as_str().unwrap();
        fs::write(store.live_auth_path(), TEST_AUTH).unwrap();
        let history = store.live_codex_home.join("history.jsonl");
        fs::write(&history, b"test history").unwrap();
        let mut state = AppState::new(store.clone(), None);
        let mut display = Terminal::new(TestBackend::new(58, 20)).unwrap();
        display
            .draw(|frame| render_frame(&mut state, frame))
            .unwrap();
        let hit = state
            .footer_hitboxes
            .iter()
            .find(|hit| hit.action == "delete")
            .unwrap();
        let (tx, _rx) = mpsc::channel();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.rect.x,
            row: hit.rect.y,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(&mut state, click, &tx, &mut input_terminal());
        assert!(store.auth_path(id).exists());
        press(&mut state, KeyCode::Tab);
        press(&mut state, KeyCode::Enter);

        assert!(state.visible.is_empty());
        assert!(!store.auth_path(id).exists());
        assert_eq!(fs::read(store.live_auth_path()).unwrap(), TEST_AUTH);
        assert_eq!(fs::read(history).unwrap(), b"test history");
    }

    #[test]
    fn stale_remove_confirmation_preserves_a_profile_with_the_matching_name() {
        let home = tempfile::tempdir().unwrap();
        let store = temporary_store(home.path());
        let (profile, _) = store.import_auth(TEST_AUTH, Some("Main"), false).unwrap();
        let id = profile["id"].as_str().unwrap();
        let mut state = AppState::new(store.clone(), None);
        press(&mut state, KeyCode::Delete);

        store.delete_by_id(id).unwrap();
        let (other, _) = store
            .import_auth(
                br#"{"tokens":{"account_id":"other-test-account"}}"#,
                Some(id),
                false,
            )
            .unwrap();
        let other_id = other["id"].as_str().unwrap();
        press(&mut state, KeyCode::Tab);
        press(&mut state, KeyCode::Enter);

        assert!(store.auth_path(other_id).exists());
        assert_eq!(state.selected_id(), Some(other_id));
        assert_eq!(state.toast.unwrap().kind, ToastKind::Error);
    }
}
