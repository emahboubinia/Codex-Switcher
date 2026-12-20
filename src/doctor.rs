//! Health checks for Codex Switcher (`codex-switch doctor`).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use serde::Serialize;
use serde_json::Value;

use crate::jwtinfo::{extract_account_meta, mask_email};
use crate::paths::codex_bin;
use crate::procs;
use crate::store::{usage_error_code, Store, REAUTH_REQUIRED};
use crate::switch::check_credentials_store;

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: String, // "ok" | "warn" | "fail"
    pub detail: String,
}

impl Check {
    fn new(name: impl Into<String>, status: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: status.into(),
            detail: detail.into(),
        }
    }
}

fn mode_bits(path: &Path) -> u32 {
    fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0)
}

/// Run read-only diagnostics on codex, live auth, vault, and profiles.
pub fn run_doctor(store: &Store) -> Vec<Check> {
    let mut checks = Vec::new();

    // 1. codex binary + version
    match codex_bin() {
        Ok(binary) => match Command::new(&binary).arg("--version").output() {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let combined = if !stdout.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                };
                let ver = combined.lines().next().unwrap_or("unknown");
                checks.push(Check::new(
                    "codex binary",
                    "ok",
                    format!("{binary} ({ver})"),
                ));
            }
            Err(e) => checks.push(Check::new(
                "codex binary",
                "warn",
                format!("{binary} (version check failed: {e})"),
            )),
        },
        Err(e) => checks.push(Check::new("codex binary", "fail", e)),
    }

    // 2. CODEX_HOME exists
    let chome = &store.live_codex_home;
    if chome.is_dir() {
        checks.push(Check::new("CODEX_HOME", "ok", chome.display().to_string()));
    } else {
        checks.push(Check::new(
            "CODEX_HOME",
            "fail",
            format!("Directory not found: {}", chome.display()),
        ));
    }

    // 3. Live auth.json + permissions + keyring config
    let live_auth = store.live_auth_path();
    let mut live_meta = None;
    if live_auth.exists() {
        let mode = mode_bits(&live_auth);
        match fs::read_to_string(&live_auth)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()))
        {
            Ok(raw) => {
                let meta = extract_account_meta(&raw);
                if meta.account_id.is_some() || meta.email.is_some() {
                    if mode == 0o600 {
                        checks.push(Check::new(
                            "live auth.json",
                            "ok",
                            format!(
                                "readable, mode 0600, {} ({})",
                                mask_email(meta.email.as_deref()),
                                meta.plan.as_deref().unwrap_or("unknown")
                            ),
                        ));
                    } else {
                        checks.push(Check::new(
                            "live auth.json",
                            "warn",
                            format!(
                                "mode {mode:04o} is broader than 0600 (run chmod 600 {})",
                                live_auth.display()
                            ),
                        ));
                    }
                    live_meta = Some(meta);
                } else {
                    checks.push(Check::new(
                        "live auth.json",
                        "fail",
                        "no recognizable ChatGPT tokens found (Codex may have changed auth storage)",
                    ));
                }
            }
            Err(e) => checks.push(Check::new(
                "live auth.json",
                "fail",
                format!("cannot parse JSON: {e}"),
            )),
        }
    } else {
        let has_state = chome.join("state_5.sqlite").exists()
            || chome.join(".codex-global-state.sqlite").exists();
        if has_state {
            checks.push(Check::new(
                "live auth.json",
                "fail",
                "missing while Codex state DB exists (Codex may have moved auth storage)",
            ));
        } else {
            checks.push(Check::new(
                "live auth.json",
                "warn",
                format!("not found at {}", live_auth.display()),
            ));
        }
    }

    match check_credentials_store(chome) {
        Ok(()) => checks.push(Check::new(
            "credentials store",
            "ok",
            "file mode (safe for switching)",
        )),
        Err(e) => checks.push(Check::new("credentials store", "fail", e)),
    }

    // 4. Process status
    let app_up = procs::chatgpt_running();
    let cx_procs = procs::codex_procs(true);
    checks.push(Check::new(
        "processes",
        "ok",
        format!(
            "ChatGPT.app={}, codex procs={}",
            if app_up { "running" } else { "stopped" },
            cx_procs.len()
        ),
    ));

    // 5. Vault permissions and per-profile auth.json
    let vault_mode = mode_bits(&store.root);
    if vault_mode == 0o700 {
        checks.push(Check::new(
            "vault permissions",
            "ok",
            format!("{} (0700)", store.root.display()),
        ));
    } else {
        checks.push(Check::new(
            "vault permissions",
            "warn",
            format!(
                "{} is {vault_mode:04o}, expected 0700",
                store.root.display()
            ),
        ));
    }

    let mut state: Option<Value> = None;
    if store.index_path.exists() {
        let idx_mode = mode_bits(&store.index_path);
        if idx_mode != 0o600 {
            checks.push(Check::new(
                "profiles index permissions",
                "warn",
                format!(
                    "{} is {idx_mode:04o}, expected 0600",
                    store.index_path.display()
                ),
            ));
        }
        match fs::read_to_string(&store.index_path)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()))
        {
            Ok(Value::Object(map)) => state = Some(Value::Object(map)),
            Ok(_) => checks.push(Check::new(
                "profiles",
                "fail",
                "profiles.json is corrupted (must be a JSON object)",
            )),
            Err(e) => checks.push(Check::new(
                "profiles",
                "fail",
                format!("profiles.json is corrupted ({e})"),
            )),
        }
    } else {
        state = Some(serde_json::json!({"profiles": [], "active_id": null}));
    }

    if let Some(ref st) = state {
        let profiles = st
            .get("profiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if profiles.is_empty() {
            checks.push(Check::new(
                "profiles",
                "warn",
                "no profiles saved yet (run: codex-switch import-current)",
            ));
        } else {
            let mut bad = Vec::new();
            let mut perm_warn = Vec::new();
            let mut reauth_warn = Vec::new();
            for p in &profiles {
                let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
                let name = p.get("name").and_then(Value::as_str).unwrap_or(pid);
                let ap = store.auth_path(pid);
                if !ap.exists() {
                    bad.push(format!("{name} (missing auth.json)"));
                    continue;
                }
                let pm = mode_bits(&ap);
                if pm != 0o600 {
                    perm_warn.push(format!("{name} ({pm:04o})"));
                }
                match fs::read_to_string(&ap)
                    .map_err(|e| e.to_string())
                    .and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string()))
                {
                    Ok(parsed) if parsed.get("tokens").is_some_and(Value::is_object) => {}
                    Ok(_) => bad.push(format!("{name} (no tokens)")),
                    Err(_) => bad.push(format!("{name} (invalid JSON)")),
                }
                if p.get("last_usage")
                    .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED))
                {
                    reauth_warn.push(name.to_string());
                }
            }
            if !bad.is_empty() {
                checks.push(Check::new(
                    "profiles",
                    "fail",
                    format!("invalid: {}", bad.join(", ")),
                ));
            } else if !perm_warn.is_empty() {
                checks.push(Check::new(
                    "profiles",
                    "warn",
                    format!(
                        "{} valid; broad perms: {}",
                        profiles.len(),
                        perm_warn.join(", ")
                    ),
                ));
            } else if !reauth_warn.is_empty() {
                checks.push(Check::new(
                    "profiles",
                    "warn",
                    format!(
                        "{} valid; sign-in required: {}",
                        profiles.len(),
                        reauth_warn.join(", ")
                    ),
                ));
            } else {
                checks.push(Check::new(
                    "profiles",
                    "ok",
                    format!("{} profile(s), all valid and mode 0600", profiles.len()),
                ));
            }
        }

        // 6. Active profile matches live auth.json
        if let Some(meta) = live_meta {
            let active = store.active_profile();
            let recorded_id = st.get("active_id").and_then(Value::as_str);
            match active {
                None => checks.push(Check::new(
                    "active match",
                    "warn",
                    "live auth.json is not imported yet (run: codex-switch import-current)",
                )),
                Some(act) => {
                    let act_id = act.get("id").and_then(Value::as_str).unwrap_or("");
                    let act_name = act.get("name").and_then(Value::as_str).unwrap_or(act_id);
                    let matches_live = if let Some(ref aid) = meta.account_id {
                        act.get("account_id").and_then(Value::as_str) == Some(aid.as_str())
                    } else {
                        act.get("email")
                            .and_then(Value::as_str)
                            .map(str::to_lowercase)
                            == meta.email.as_deref().map(str::to_lowercase)
                    };
                    if matches_live {
                        if let Some(rec) = recorded_id {
                            if rec != act_id {
                                checks.push(Check::new(
                                    "active match",
                                    "warn",
                                    format!(
                                        "live auth matches '{act_name}' (recorded active_id differs; account was likely changed inside ChatGPT.app)"
                                    ),
                                ));
                            } else {
                                checks.push(Check::new(
                                    "active match",
                                    "ok",
                                    format!("live auth matches '{act_name}'"),
                                ));
                            }
                        } else {
                            checks.push(Check::new(
                                "active match",
                                "ok",
                                format!("live auth matches '{act_name}'"),
                            ));
                        }
                    } else {
                        checks.push(Check::new(
                            "active match",
                            "warn",
                            "live auth.json does not match recorded active profile",
                        ));
                    }
                }
            }
        }
    }

    // 7. Ensure profiles.json contains no JWT tokens
    if store.index_path.exists() {
        let text = fs::read_to_string(&store.index_path).unwrap_or_default();
        if text.contains("eyJ") {
            checks.push(Check::new(
                "metadata hygiene",
                "fail",
                "profiles.json appears to contain a JWT token ('eyJ')!",
            ));
        } else {
            checks.push(Check::new(
                "metadata hygiene",
                "ok",
                "no tokens detected in profiles.json",
            ));
        }
    } else {
        checks.push(Check::new(
            "metadata hygiene",
            "ok",
            "profiles.json not created yet",
        ));
    }

    checks
}

pub fn format_checks(checks: &[Check]) -> String {
    checks
        .iter()
        .map(|c| {
            let icon = match c.status.as_str() {
                "ok" => "[OK]  ",
                "warn" => "[WARN]",
                "fail" => "[FAIL]",
                _ => "[?]   ",
            };
            format!("{icon} {}: {}", c.name, c.detail)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn checks_exit_code(checks: &[Check]) -> i32 {
    if checks.iter().any(|c| c.status == "fail") {
        1
    } else {
        0
    }
}
