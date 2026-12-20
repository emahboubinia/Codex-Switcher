//! Safe atomic account switching with per-profile locks, wait-for-exit, and rollback.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::fsutil::atomic_write;
use crate::jwtinfo::extract_account_meta;
use crate::procs;
use crate::store::{usage_error_code, Store, REAUTH_REQUIRED};

fn store_setting_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // INFALLIBLE: static regex pattern is syntactically valid.
        Regex::new(r#"(?m)^\s*cli_auth_credentials_store\s*=\s*["']?([A-Za-z0-9_-]+)["']?"#)
            .expect("valid store setting regex")
    })
}

#[derive(Debug, Clone)]
pub struct SwitchResult {
    pub profile: Value,
    pub saved_back_id: Option<String>,
    pub backup_path: Option<PathBuf>,
    pub opened_app: bool,
    pub warnings: Vec<String>,
}

/// Refuse switching if `config.toml` forces `keyring` or `auto` credential storage.
pub fn check_credentials_store(codex_home: &Path) -> Result<(), String> {
    let cfg = codex_home.join("config.toml");
    if !cfg.exists() {
        return Ok(());
    }
    let Ok(text) = fs::read_to_string(&cfg) else {
        return Ok(());
    };
    let value: Option<String> = match toml::from_str::<toml::Value>(&text) {
        Ok(parsed) => parsed
            .get("cli_auth_credentials_store")
            .and_then(toml::Value::as_str)
            .map(|s| s.trim().to_lowercase()),
        Err(_) => text.lines().find_map(|line| {
            let stripped = line.split('#').next()?.trim();
            if stripped.is_empty() {
                return None;
            }
            store_setting_re()
                .captures(stripped)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_lowercase())
        }),
    };
    if let Some(v) = value {
        if v == "keyring" || v == "auto" {
            return Err(format!(
                "config.toml sets cli_auth_credentials_store = '{v}'. \
                 File-based auth.json switching is unsafe when credentials are stored \
                 in the OS keyring. Set cli_auth_credentials_store = \"file\" or remove it."
            ));
        }
    }
    Ok(())
}

/// Verify Codex appears to be using readable file-based `auth.json` storage.
pub fn check_auth_storage(codex_home: &Path, force: bool) -> Result<(), String> {
    check_credentials_store(codex_home)?;
    let live_auth = codex_home.join("auth.json");
    if live_auth.exists() {
        let text = fs::read_to_string(&live_auth).map_err(|e| {
            format!(
                "Live auth.json at {} is not readable JSON: {e}",
                live_auth.display()
            )
        })?;
        let data: Value = serde_json::from_str(&text).map_err(|e| {
            format!(
                "Live auth.json at {} is not readable JSON: {e}",
                live_auth.display()
            )
        })?;
        let Some(obj) = data.as_object() else {
            return Err(format!(
                "Live auth.json at {} must be a JSON object.",
                live_auth.display()
            ));
        };
        let has_tokens = obj.get("tokens").is_some_and(Value::is_object);
        let has_api_key = obj
            .get("OPENAI_API_KEY")
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()));
        if !has_tokens && !has_api_key {
            return Err("Live auth.json does not contain recognizable tokens. \
                 Codex may have changed how it stores logins; switching disabled."
                .to_string());
        }
    } else {
        let has_state = codex_home.join("state_5.sqlite").exists()
            || codex_home.join(".codex-global-state.sqlite").exists();
        if has_state && !force {
            return Err(
                "Codex may have changed how it stores logins (auth.json missing while \
                 state DB exists); switching disabled. Pass --force only if you are signed out."
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn rollback(live_auth_path: &Path, backup_bytes: Option<&[u8]>) {
    match backup_bytes {
        Some(bytes) => {
            let _ = atomic_write(live_auth_path, bytes, 0o600);
        }
        None => {
            let _ = fs::remove_file(live_auth_path);
        }
    }
}

pub struct SwitchHooks<'a> {
    pub chatgpt_running: &'a mut dyn FnMut() -> bool,
    pub codex_procs: &'a mut dyn FnMut() -> Vec<procs::ProcInfo>,
    pub quit_chatgpt: &'a mut dyn FnMut() -> bool,
    pub stop_daemon: &'a mut dyn FnMut(),
    pub open_chatgpt: &'a mut dyn FnMut() -> Result<(), String>,
    pub post_write: Option<&'a mut dyn FnMut(&Path)>,
}

/// Switch live `~/.codex/auth.json` to the selected profile safely.
/// Lock order: `acquire_profile_locks(sorted ids) -> store.lock()`.
pub fn switch_to(
    store: &Store,
    selector: &str,
    open_app: bool,
    force: bool,
) -> Result<SwitchResult, String> {
    let mut chatgpt_running = procs::chatgpt_running;
    let mut codex_procs = || procs::codex_procs(true);
    let mut quit_chatgpt = || procs::quit_chatgpt(Duration::from_secs(15));
    let mut stop_daemon = procs::stop_daemon;
    let mut open_chatgpt = procs::open_chatgpt;
    let mut hooks = SwitchHooks {
        chatgpt_running: &mut chatgpt_running,
        codex_procs: &mut codex_procs,
        quit_chatgpt: &mut quit_chatgpt,
        stop_daemon: &mut stop_daemon,
        open_chatgpt: &mut open_chatgpt,
        post_write: None,
    };
    switch_to_with_hooks(
        store,
        selector,
        open_app,
        force,
        Duration::from_secs(15),
        Duration::from_millis(300),
        &mut hooks,
    )
}

pub fn switch_to_with_hooks(
    store: &Store,
    selector: &str,
    open_app: bool,
    force: bool,
    wait_timeout: Duration,
    poll_interval: Duration,
    hooks: &mut SwitchHooks<'_>,
) -> Result<SwitchResult, String> {
    let mut warnings = Vec::new();

    let target_preview = store
        .get_profile(selector)
        .ok_or_else(|| format!("Profile not found: {selector}"))?;
    let target_id = target_preview
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Profile missing id".to_string())?
        .to_string();
    let current_id = store
        .active_profile()
        .and_then(|p| p.get("id").and_then(Value::as_str).map(str::to_string));

    let updated_target;
    let saved_back_id;
    let backup_path;

    {
        let _plocks = store.acquire_profile_locks(&[Some(&target_id), current_id.as_deref()])?;
        let _slock = store.lock()?;

        check_auth_storage(&store.live_codex_home, force)?;

        let target = store
            .get_profile(&target_id)
            .ok_or_else(|| format!("Profile not found: {selector}"))?;
        let target_name = target
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&target_id);

        if target
            .get("last_usage")
            .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED))
        {
            return Err(
                "Sign-in required. Run `codex-switch refresh` for recovery instructions before switching."
                    .to_string(),
            );
        }

        let target_auth_path = store.auth_path(&target_id);
        if !target_auth_path.exists() {
            return Err(format!(
                "Missing stored auth.json for profile '{target_name}'"
            ));
        }

        // Validate stored target auth BEFORE closing ChatGPT.app or Codex processes.
        let preview_bytes = fs::read(&target_auth_path).map_err(|e| e.to_string())?;
        let preview_auth: Value = serde_json::from_slice(&preview_bytes).map_err(|e| {
            format!("Stored auth.json for profile '{target_name}' is not valid JSON: {e}")
        })?;
        if !preview_auth.is_object() || !preview_auth.get("tokens").is_some_and(Value::is_object) {
            return Err(format!(
                "Stored auth.json for profile '{target_name}' does not contain valid tokens."
            ));
        }
        let preview_meta = extract_account_meta(&preview_auth);
        if preview_meta.account_id.is_none() && preview_meta.email.is_none() {
            return Err(format!(
                "Stored auth.json for profile '{target_name}' lacks recognizable account metadata."
            ));
        }

        // Stop ChatGPT.app and daemon if running, then wait for helpers to exit.
        let was_app_running = (hooks.chatgpt_running)();
        if was_app_running {
            let closed = (hooks.quit_chatgpt)();
            if !closed && !force {
                return Err(
                    "ChatGPT.app did not quit within the timeout. Quit it manually or use --force."
                        .to_string(),
                );
            }
            if !closed {
                warnings
                    .push("ChatGPT.app was still running when switching (--force).".to_string());
            }
        }

        let mut running_codex = (hooks.codex_procs)();
        if !running_codex.is_empty() || was_app_running {
            (hooks.stop_daemon)();
            running_codex =
                procs::wait_for_codex_exit(wait_timeout, poll_interval, hooks.codex_procs);
        }
        if !running_codex.is_empty() {
            let summary: String = running_codex
                .iter()
                .take(5)
                .map(|p| p.pid.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            if !force {
                return Err(format!(
                    "Codex processes are still running (PID: {summary}). \
                     Close them before switching to avoid losing rotated refresh tokens, or pass --force."
                ));
            }
            warnings.push(format!(
                "Switched with running codex PIDs ({summary}) due to --force."
            ));
        }

        // Capture original live bytes for automatic rollback on any failure.
        let orig_live_bytes = store.read_live_auth_bytes()?;

        // Save-back live auth.json to its owning profile so rotated tokens are never lost.
        saved_back_id = store
            .save_back_live()?
            .and_then(|p| p.get("id").and_then(Value::as_str).map(str::to_string));

        // Backup live auth.json.
        backup_path = store.backup_live_auth(orig_live_bytes.as_deref())?;

        // Re-read target bytes in case save-back updated the target profile itself.
        let target_bytes = fs::read(&target_auth_path).map_err(|e| e.to_string())?;
        let target_auth: Value = serde_json::from_slice(&target_bytes).map_err(|e| {
            format!("Stored auth.json for profile '{target_name}' is not valid JSON: {e}")
        })?;
        if !target_auth.is_object() {
            return Err(format!(
                "Stored auth.json for profile '{target_name}' must be a JSON object."
            ));
        }
        let target_meta = extract_account_meta(&target_auth);

        // Atomic swap into live CODEX_HOME/auth.json (0600), with rollback on error.
        let live_path = store.live_auth_path();
        let swap_result = (|| -> Result<(), String> {
            atomic_write(&live_path, &target_bytes, 0o600).map_err(|e| e.to_string())?;
            if let Some(hook) = hooks.post_write.as_deref_mut() {
                hook(&live_path);
            }
            let verify_auth = store.read_live_auth()?.unwrap_or(Value::Null);
            let verify_meta = extract_account_meta(&verify_auth);
            if let Some(ref aid) = target_meta.account_id {
                if verify_meta.account_id.as_deref() != Some(aid.as_str()) {
                    return Err(
                        "Post-write verification failed: live auth.json account_id does not match target. \
                         Previous auth.json has been restored."
                            .to_string(),
                    );
                }
            } else if let Some(ref email) = target_meta.email {
                if verify_meta.email.as_deref().map(str::to_lowercase) != Some(email.to_lowercase())
                {
                    return Err(
                        "Post-write verification failed: live auth.json email does not match target. \
                         Previous auth.json has been restored."
                            .to_string(),
                    );
                }
            }
            Ok(())
        })();

        if let Err(err) = swap_result {
            rollback(&live_path, orig_live_bytes.as_deref());
            return Err(err);
        }

        store.record_switch(&target_id)?;
        updated_target = store.get_profile(&target_id).unwrap_or(target);
    }

    // Open ChatGPT after releasing all locks.
    let mut opened = false;
    if open_app {
        match (hooks.open_chatgpt)() {
            Ok(()) => opened = true,
            Err(e) => warnings.push(format!("Could not launch ChatGPT.app: {e}")),
        }
    }

    Ok(SwitchResult {
        profile: updated_target,
        saved_back_id,
        backup_path,
        opened_app: opened,
        warnings,
    })
}
