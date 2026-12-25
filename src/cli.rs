//! CLI entrypoint and formatting helpers for `codex-switch`.

use std::io::{self, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};

use crate::doctor::{checks_exit_code, format_checks, run_doctor};
use crate::jwtinfo::{extract_account_meta, mask_email};
use crate::login::add_account;
use crate::probe::{probe_all, usage_window_label, usage_windows};
use crate::procs;
use crate::store::{
    profile_score, profile_sort_key, usage_error_code, usage_error_text, Store, REAUTH_REQUIRED,
};
use crate::switch::{check_credentials_store, switch_to};
use crate::tui::run_tui;
use crate::VERSION;

pub const MIN_AUTO_REFRESH_MINS: u64 = 10;

#[derive(Parser, Debug)]
#[command(
    name = "codex-switch",
    version = VERSION,
    about = "Safe multi-account switcher for Codex CLI & ChatGPT desktop app."
)]
pub struct Cli {
    /// Optional TUI auto-refresh interval (minimum 10 minutes).
    #[arg(long, value_name = "MINUTES")]
    pub auto_refresh: Option<u64>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List saved profiles
    List {
        #[arg(long)]
        json: bool,
        /// Include hidden profiles
        #[arg(long)]
        all: bool,
        /// Show full email addresses
        #[arg(long)]
        unmask: bool,
    },
    /// Show active login and process status (never prints tokens)
    Status {
        /// Show full email address
        #[arg(long)]
        unmask: bool,
    },
    /// Switch to a profile by name, email, id, or #
    Use {
        selector: String,
        /// Do not reopen ChatGPT.app
        #[arg(long)]
        no_open: bool,
        /// Proceed even if codex processes remain
        #[arg(long)]
        force: bool,
    },
    /// Add or re-login an account via isolated `codex login`
    Add {
        #[arg(long)]
        name: Option<String>,
        /// Use --device-auth
        #[arg(long)]
        device: bool,
    },
    /// Import the live ~/.codex/auth.json
    ImportCurrent {
        #[arg(long)]
        name: Option<String>,
    },
    /// Refresh usage limits for one or all profiles
    Refresh {
        selector: Option<String>,
        /// Include hidden profiles
        #[arg(long)]
        all: bool,
    },
    /// Rename a profile
    Rename { selector: String, new_name: String },
    /// Hide or unhide a profile
    Hide {
        selector: String,
        #[arg(long)]
        unhide: bool,
    },
    /// Delete a profile from the vault
    Remove {
        selector: String,
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Restore live auth.json from a backup
    Restore {
        backup: Option<String>,
        /// List available backups
        #[arg(long)]
        list: bool,
        /// Restore even if ChatGPT.app or codex processes are running
        #[arg(long)]
        force: bool,
    },
    /// Run read-only safety and configuration checks
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Show (or switch to) the profile with most usage left
    Best {
        #[arg(long)]
        use_best: bool,
        #[arg(long = "use", hide = true)]
        use_flag: bool,
        #[arg(long)]
        no_open: bool,
        #[arg(long)]
        force: bool,
    },
}

pub fn format_tokens(count: Option<i64>) -> String {
    let Some(c) = count else {
        return "--".to_string();
    };
    if c >= 1_000_000_000 {
        format!("{:.2}B", c as f64 / 1_000_000_000.0)
    } else if c >= 1_000_000 {
        format!("{:.2}M", c as f64 / 1_000_000.0)
    } else if c >= 1_000 {
        format!("{:.1}K", c as f64 / 1_000.0)
    } else {
        c.to_string()
    }
}

pub fn format_reset(resets_at: Option<i64>, now_secs: Option<i64>) -> String {
    let Some(ts) = resets_at else {
        return "--".to_string();
    };
    let cur = now_secs.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    });
    let secs = ts - cur;
    if secs <= 0 {
        return "now".to_string();
    }
    if secs < 60 {
        return "<1m".to_string();
    }
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hours = rem / 3_600;
    let mins = (rem % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours:02}h")
    } else if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else {
        format!("{mins}m")
    }
}

pub fn format_age(iso_ts: Option<&str>) -> String {
    let Some(raw) = iso_ts.filter(|s| !s.is_empty()) else {
        return "unprobed".to_string();
    };
    let normalized = raw.replace('Z', "+00:00");
    let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) else {
        return "stale".to_string();
    };
    let secs = (Utc::now() - dt.with_timezone(&Utc)).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

pub fn format_bar_plain(window: Option<&Value>, width: usize) -> String {
    let Some(pct_raw) = window
        .and_then(|w| w.get("left_percent"))
        .and_then(Value::as_f64)
    else {
        return format!("{}  --", "▱".repeat(width));
    };
    let pct = pct_raw.clamp(0.0, 100.0);
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{} {:3.0}%", "▰".repeat(filled), "▱".repeat(empty), pct)
}

pub fn labeled_usage_windows(usage: &Value) -> Vec<(String, &Value)> {
    let windows = usage_windows(usage);
    let mut labeled = Vec::new();
    if let Some(window) = windows.five_hour {
        labeled.push(("5h".to_string(), window));
    }
    if let Some(window) = windows.weekly {
        labeled.push(("7d".to_string(), window));
    }
    labeled.extend(
        windows
            .other
            .into_iter()
            .map(|window| (usage_window_label(window), window)),
    );
    labeled
}

pub fn format_window_summary(window: &Value) -> String {
    let label = usage_window_label(window);
    let percent = window
        .get("left_percent")
        .and_then(Value::as_f64)
        .map(|v| format!("{v:.0}%"))
        .unwrap_or_else(|| "--".to_string());
    let reset = format_reset(window.get("resets_at").and_then(Value::as_i64), None);
    format!("{label} {percent} ↻ {reset}")
}

pub fn public_profile(p: &Value, active_id: Option<&str>) -> Value {
    let usage = p.get("last_usage").filter(|v| v.is_object());
    let clean_usage = usage.map(|u| {
        let error = usage_error_text(u);
        let code = usage_error_code(u);
        json!({
            "source": u.get("source").cloned().unwrap_or(Value::Null),
            "primary": if error.is_none() { u.get("primary").cloned().unwrap_or(Value::Null) } else { Value::Null },
            "secondary": if error.is_none() { u.get("secondary").cloned().unwrap_or(Value::Null) } else { Value::Null },
            "today_tokens": if error.is_none() { u.get("today_tokens").cloned().unwrap_or(Value::Null) } else { Value::Null },
            "error": error,
            "error_code": code,
        })
    });
    let aid_prefix: Option<String> = p
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(12).collect());
    let pid = p.get("id").and_then(Value::as_str);
    json!({
        "id": p.get("id").cloned().unwrap_or(Value::Null),
        "name": p.get("name").cloned().unwrap_or(Value::Null),
        "email": p.get("email").cloned().unwrap_or(Value::Null),
        "account_id_prefix": aid_prefix,
        "plan": p.get("plan").cloned().unwrap_or(Value::Null),
        "hidden": p.get("hidden").and_then(Value::as_bool).unwrap_or(false),
        "active": pid.is_some() && pid == active_id,
        "score": profile_score(p),
        "last_probe": p.get("last_probe").cloned().unwrap_or(Value::Null),
        "last_usage": clean_usage,
    })
}

fn cmd_list(store: &Store, json_out: bool, all: bool, unmask: bool) -> i32 {
    let _ = crate::probe::sync_active_local_usage(store);
    let all_profiles = store.list_profiles(true);
    let mut profile_numbers = std::collections::HashMap::new();
    for (i, p) in all_profiles.iter().enumerate() {
        if let Some(pid) = p.get("id").and_then(Value::as_str) {
            profile_numbers.insert(pid.to_string(), i + 1);
        }
    }
    let mut profiles: Vec<Value> = all_profiles
        .into_iter()
        .filter(|p| all || !p.get("hidden").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    let active = store.active_profile();
    let active_id = active
        .as_ref()
        .and_then(|a| a.get("id").and_then(Value::as_str));
    profiles.sort_by_key(|p| std::cmp::Reverse(profile_sort_key(p)));

    if json_out {
        let out: Vec<Value> = profiles
            .iter()
            .map(|p| public_profile(p, active_id))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".to_string())
        );
        return 0;
    }

    if profiles.is_empty() {
        println!(
            "No profiles saved yet. Run `codex-switch import-current --name main` or `codex-switch add`."
        );
        return 0;
    }

    let display_email = |p: &Value| -> String {
        let email = p.get("email").and_then(Value::as_str);
        if unmask {
            email.unwrap_or("(unknown)").to_string()
        } else {
            mask_email(email)
        }
    };

    let name_width = profiles
        .iter()
        .map(|p| {
            p.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .count()
        })
        .max()
        .unwrap_or(0)
        .max(16);
    let email_width = profiles
        .iter()
        .map(|p| display_email(p).chars().count())
        .max()
        .unwrap_or(0)
        .max(28);

    println!(
        "{:<4} {:<nw$} {:<ew$} {:<8} {:<8} {:<16} {:<8} {:<16} {:<8} STATUS",
        "#",
        "NAME",
        "EMAIL",
        "PLAN",
        "TODAY",
        "5H LEFT",
        "RESET",
        "7D LEFT",
        "RESET",
        nw = name_width,
        ew = email_width
    );

    for p in &profiles {
        let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
        let idx = profile_numbers.get(pid).copied().unwrap_or(0);
        let usage = p.get("last_usage").filter(|v| v.is_object());
        let error = usage.and_then(usage_error_text);
        let clean_usage = if error.is_some() { None } else { usage };
        let windows = clean_usage.map(usage_windows);
        let p_win = windows.as_ref().and_then(|w| w.five_hour);
        let s_win = windows.as_ref().and_then(|w| w.weekly);
        let today = clean_usage
            .and_then(|u| u.get("today_tokens"))
            .and_then(Value::as_i64);

        let mut status = if Some(pid) == active_id {
            "active".to_string()
        } else if p.get("hidden").and_then(Value::as_bool).unwrap_or(false) {
            "hidden".to_string()
        } else {
            String::new()
        };
        if let Some(err) = error {
            status = if status.is_empty() {
                err.to_string()
            } else {
                format!("{status} ({err})")
            };
        }
        if let Some(windows) = windows.as_ref() {
            let extra = windows
                .other
                .iter()
                .map(|window| format_window_summary(window))
                .collect::<Vec<_>>()
                .join(" · ");
            if !extra.is_empty() {
                status = if status.is_empty() {
                    extra
                } else {
                    format!("{extra} · {status}")
                };
            }
        }
        let plan = p
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_uppercase();
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        println!(
            "{:<4} {:<nw$} {:<ew$} {:<8} {:<8} {:<16} {:<8} {:<16} {:<8} {}",
            idx,
            name,
            display_email(p),
            plan,
            format_tokens(today),
            format_bar_plain(p_win, 10),
            format_reset(
                p_win
                    .and_then(|w| w.get("resets_at"))
                    .and_then(Value::as_i64),
                None
            ),
            format_bar_plain(s_win, 10),
            format_reset(
                s_win
                    .and_then(|w| w.get("resets_at"))
                    .and_then(Value::as_i64),
                None
            ),
            status,
            nw = name_width,
            ew = email_width
        );
    }
    0
}

fn cmd_status(store: &Store, unmask: bool) -> i32 {
    let live_res = store.read_live_auth();
    let active = store.active_profile();
    println!("Codex Switcher {VERSION}");
    println!("CODEX_HOME:  {}", store.live_codex_home.display());
    println!("Vault:       {}", store.root.display());
    println!(
        "ChatGPT.app: {}",
        if procs::chatgpt_running() {
            "running"
        } else {
            "stopped"
        }
    );
    println!("Codex procs: {}", procs::codex_procs(true).len());
    match live_res {
        Err(_) => println!("Live login:  unreadable (invalid JSON)"),
        Ok(Some(live)) => {
            let meta = extract_account_meta(&live);
            let shown = if unmask {
                meta.email.as_deref().unwrap_or("(unknown)").to_string()
            } else {
                mask_email(meta.email.as_deref())
            };
            println!(
                "Live login:  {} ({})",
                shown,
                meta.plan.as_deref().unwrap_or("unknown")
            );
            if let Some(act) = active {
                println!(
                    "Active prof: {} (id={})",
                    act.get("name").and_then(Value::as_str).unwrap_or(""),
                    act.get("id").and_then(Value::as_str).unwrap_or("")
                );
            } else {
                println!("Active prof: (not imported yet — run `codex-switch import-current`)");
            }
        }
        Ok(None) => println!("Live login:  none (auth.json missing)"),
    }
    println!("Profiles:    {}", store.list_profiles(true).len());
    0
}

fn cmd_use(store: &Store, selector: &str, no_open: bool, force: bool) -> i32 {
    match switch_to(store, selector, !no_open, force) {
        Ok(res) => {
            let name = res
                .profile
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let email = mask_email(res.profile.get("email").and_then(Value::as_str));
            let mut msg = format!("Switched to '{name}' ({email})");
            if res.opened_app {
                msg.push_str(" and reopened ChatGPT.app");
            }
            println!("{msg}");
            for w in res.warnings {
                eprintln!("Warning: {w}");
            }
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_add(store: &Store, name: Option<&str>, device: bool) -> i32 {
    match add_account(store, name, device) {
        Ok((profile, created)) => {
            let verb = if created { "Added" } else { "Updated" };
            println!(
                "{verb} profile '{}' ({}, plan={})",
                profile.get("name").and_then(Value::as_str).unwrap_or(""),
                mask_email(profile.get("email").and_then(Value::as_str)),
                profile
                    .get("plan")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            );
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_import_current(store: &Store, name: Option<&str>) -> i32 {
    let existing_id = store
        .read_live_auth()
        .ok()
        .flatten()
        .and_then(|live| store.identify(&live, None))
        .and_then(|p| p.get("id").and_then(Value::as_str).map(str::to_string));

    let res = match existing_id {
        Some(pid) => store
            .profile_lock(&pid)
            .and_then(|_pl| store.lock().and_then(|_sl| store.import_current(name))),
        None => store.lock().and_then(|_sl| store.import_current(name)),
    };
    match res {
        Ok((profile, created)) => {
            let verb = if created { "Imported" } else { "Updated" };
            println!(
                "{verb} current login as '{}' ({}, plan={})",
                profile.get("name").and_then(Value::as_str).unwrap_or(""),
                mask_email(profile.get("email").and_then(Value::as_str)),
                profile
                    .get("plan")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            );
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_refresh(store: &Store, selector: Option<&str>, all: bool) -> i32 {
    let profiles = match selector {
        Some(sel) => match store.get_profile(sel) {
            Some(p) => vec![p],
            None => {
                eprintln!("Error: Profile not found: {sel}");
                return 1;
            }
        },
        None => store.list_profiles(all),
    };
    if profiles.is_empty() {
        println!("No profiles to refresh.");
        return 0;
    }

    let active_id = store
        .active_profile()
        .and_then(|a| a.get("id").and_then(Value::as_str).map(str::to_string));
    let ids: Vec<String> = profiles
        .iter()
        .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();

    let results = probe_all(store, &ids, Duration::from_secs(20), None);
    let mut failed = false;
    for p in &profiles {
        let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
        let name = p.get("name").and_then(Value::as_str).unwrap_or(pid);
        let Some(usage) = results.get(pid) else {
            continue;
        };
        if let Some(err) = usage_error_text(usage) {
            failed = true;
            let mut msg = err.to_string();
            if usage_error_code(usage) == Some(REAUTH_REQUIRED) {
                if active_id.as_deref() == Some(pid) {
                    msg.push_str(
                        ". Run `codex login` for this account, then `codex-switch import-current`.",
                    );
                } else {
                    msg.push_str(". Run `codex-switch add` and sign in to the same account.");
                }
            }
            println!("{name}: {msg}");
        } else {
            let today = usage.get("today_tokens").and_then(Value::as_i64);
            let source = usage
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let limits = labeled_usage_windows(usage)
                .into_iter()
                .map(|(label, window)| format!("{label}={}", format_bar_plain(Some(window), 10)))
                .collect::<Vec<_>>()
                .join("  ");
            println!(
                "{name}: {limits}  today={}  source={source}",
                format_tokens(today)
            );
        }
    }
    if failed {
        1
    } else {
        0
    }
}

fn cmd_rename(store: &Store, selector: &str, new_name: &str) -> i32 {
    let res = store.lock().and_then(|_l| store.rename(selector, new_name));
    match res {
        Ok(p) => {
            println!(
                "Renamed to '{}'",
                p.get("name").and_then(Value::as_str).unwrap_or("")
            );
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_hide(store: &Store, selector: &str, unhide: bool) -> i32 {
    let res = store
        .lock()
        .and_then(|_l| store.set_hidden(selector, Some(!unhide)));
    match res {
        Ok(p) => {
            let hidden = p.get("hidden").and_then(Value::as_bool).unwrap_or(false);
            let py_bool = if hidden { "True" } else { "False" };
            println!(
                "'{}' hidden={py_bool}",
                p.get("name").and_then(Value::as_str).unwrap_or("")
            );
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_remove(store: &Store, selector: &str, yes: bool) -> i32 {
    let Some(p) = store.get_profile(selector) else {
        eprintln!("Error: Profile not found: {selector}");
        return 1;
    };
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
    if !yes {
        print!("Delete saved profile '{name}' from vault? [y/N] ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        match io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => {
                println!("\nCancelled.");
                return 1;
            }
            Ok(_) => {
                let ans = line.trim().to_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("Cancelled.");
                    return 0;
                }
            }
        }
    }
    let res = store
        .profile_lock(&pid)
        .and_then(|_pl| store.lock().and_then(|_sl| store.delete_by_id(&pid)));
    match res {
        Ok(_) => {
            println!("Deleted '{name}'");
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_restore(store: &Store, backup: Option<&str>, list: bool, force: bool) -> i32 {
    if list {
        let backups = store.list_backups();
        if backups.is_empty() {
            println!("No backups found.");
            return 0;
        }
        for b in backups {
            if let Some(name) = b.file_name().and_then(|n| n.to_str()) {
                println!("{name}");
            }
        }
        return 0;
    }
    if let Err(e) = check_credentials_store(&store.live_codex_home) {
        eprintln!("Error: {e}");
        return 1;
    }
    if (procs::chatgpt_running() || !procs::codex_procs(true).is_empty()) && !force {
        eprintln!(
            "Error: ChatGPT.app or codex processes are still running. Close them before restoring or pass --force."
        );
        return 1;
    }
    match store.restore_backup(backup) {
        Ok((chosen, meta)) => {
            println!(
                "Restored {} ({}, plan={})",
                chosen.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                mask_email(meta.email.as_deref()),
                meta.plan.as_deref().unwrap_or("None")
            );
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn cmd_doctor(store: &Store, json_out: bool) -> i32 {
    let checks = run_doctor(store);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&checks).unwrap_or_else(|_| "[]".to_string())
        );
    } else {
        println!("{}", format_checks(&checks));
    }
    checks_exit_code(&checks)
}

fn cmd_best(store: &Store, use_best: bool, no_open: bool, force: bool) -> i32 {
    let _ = crate::probe::sync_active_local_usage(store);
    let Some(best) = store.best_profile(false) else {
        eprintln!("No profiles saved yet.");
        return 1;
    };
    let score = profile_score(&best);
    if score < 0.0
        && best
            .get("last_usage")
            .is_some_and(|u| usage_error_code(u).is_some())
    {
        eprintln!(
            "No profile has usable quota data. Check `codex-switch list` for account status."
        );
        return 1;
    }
    if use_best {
        if score < 0.0 {
            eprintln!("No profile has usable quota data. Run `codex-switch refresh` first.");
            return 1;
        }
        let best_id = best.get("id").and_then(Value::as_str).unwrap_or("");
        match switch_to(store, best_id, !no_open, force) {
            Ok(res) => {
                let name = res
                    .profile
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut msg = format!("Switched to best profile '{name}' (score={score:.0}%)");
                if res.opened_app {
                    msg.push_str(" and reopened ChatGPT.app");
                }
                println!("{msg}");
                for w in res.warnings {
                    eprintln!("Warning: {w}");
                }
                return 0;
            }
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        }
    }
    let name = best.get("name").and_then(Value::as_str).unwrap_or("");
    let email = mask_email(best.get("email").and_then(Value::as_str));
    let score_str = if score >= 0.0 {
        format!("{score:.0}%")
    } else {
        "unprobed".to_string()
    };
    println!("{name} ({email}, available={score_str})");
    0
}

pub fn run_cli() -> i32 {
    let cli = Cli::parse();
    if let Some(mins) = cli.auto_refresh {
        if mins < MIN_AUTO_REFRESH_MINS {
            eprintln!("error: --auto-refresh must be at least {MIN_AUTO_REFRESH_MINS} minutes");
            return 2;
        }
    }
    let store = Store::new(None, None);
    match cli.command {
        None => match run_tui(store, cli.auto_refresh) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("TUI error: {e}");
                1
            }
        },
        Some(Commands::List { json, all, unmask }) => cmd_list(&store, json, all, unmask),
        Some(Commands::Status { unmask }) => cmd_status(&store, unmask),
        Some(Commands::Use {
            selector,
            no_open,
            force,
        }) => cmd_use(&store, &selector, no_open, force),
        Some(Commands::Add { name, device }) => cmd_add(&store, name.as_deref(), device),
        Some(Commands::ImportCurrent { name }) => cmd_import_current(&store, name.as_deref()),
        Some(Commands::Refresh { selector, all }) => cmd_refresh(&store, selector.as_deref(), all),
        Some(Commands::Rename { selector, new_name }) => cmd_rename(&store, &selector, &new_name),
        Some(Commands::Hide { selector, unhide }) => cmd_hide(&store, &selector, unhide),
        Some(Commands::Remove { selector, yes }) => cmd_remove(&store, &selector, yes),
        Some(Commands::Restore {
            backup,
            list,
            force,
        }) => cmd_restore(&store, backup.as_deref(), list, force),
        Some(Commands::Doctor { json }) => cmd_doctor(&store, json),
        Some(Commands::Best {
            use_best,
            use_flag,
            no_open,
            force,
        }) => cmd_best(&store, use_best || use_flag, no_open, force),
    }
}
