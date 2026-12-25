//! Rate-limit and usage probing with strict active-profile safety.
//!
//! Critical rule: NEVER run a refresh-capable probe on a copy of the active
//! profile's tokens. Refresh tokens rotate; a probe on a copy would invalidate
//! the live `~/.codex/auth.json` session.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{json, Value};
use walkdir::WalkDir;

use crate::appserver::AppServerClient;
use crate::fsutil::{atomic_write, ensure_dir};
use crate::jwtinfo::{access_token_safe_for_live_read, extract_account_meta};
use crate::procs;
use crate::store::{usage_error_code, usage_error_text, Store, REAUTH_REQUIRED};

pub const MAX_CONCURRENT_PROBES: usize = 3;

const FIVE_HOUR_MINUTES: i64 = 5 * 60;
const WEEKLY_MINUTES: i64 = 7 * 24 * 60;
const WINDOW_SLOTS: [&str; 2] = ["primary", "secondary"];

pub struct UsageWindows<'a> {
    pub five_hour: Option<&'a Value>,
    pub weekly: Option<&'a Value>,
    pub other: Vec<&'a Value>,
}

/// Classify named windows by duration while retaining every reported limit.
pub fn usage_windows(usage: &Value) -> UsageWindows<'_> {
    let windows = WINDOW_SLOTS.map(|key| usage.get(key).filter(|window| window.is_object()));
    let observed = ["observed_at", "fetched_at", "timestamp"]
        .into_iter()
        .find_map(|key| parse_int_or_iso_epoch(usage.get(key)));
    let standard_window = |minutes, legacy_slot: usize| {
        windows
            .into_iter()
            .flatten()
            .find(|window| window_minutes(window) == Some(minutes))
            .or_else(|| {
                windows[legacy_slot].filter(|window| {
                    window_duration(window).is_none()
                        && reset_epoch(window)
                            .zip(observed)
                            .is_none_or(|(reset, observed)| {
                                reset.saturating_sub(observed) <= minutes * 60
                            })
                })
            })
    };
    let five_hour = standard_window(FIVE_HOUR_MINUTES, 0);
    let weekly = standard_window(WEEKLY_MINUTES, 1);
    let other = windows
        .into_iter()
        .flatten()
        .filter(|window| {
            ![five_hour, weekly]
                .into_iter()
                .flatten()
                .any(|standard| std::ptr::eq(*window, standard))
        })
        .collect();
    UsageWindows {
        five_hour,
        weekly,
        other,
    }
}

/// Format the reported duration of a quota window for display.
pub fn usage_window_label(window: &Value) -> String {
    match window_minutes(window) {
        Some(minutes) if minutes % 1440 == 0 => format!("{}d", minutes / 1440),
        Some(minutes) if minutes % 60 == 0 => format!("{}h", minutes / 60),
        Some(minutes) => format!("{minutes}m"),
        None => "Window".into(),
    }
}

fn failed_usage(source: &str, error_code: Option<&str>, raw_detail: Option<&str>) -> Value {
    let mut err_obj = json!({
        "error": raw_detail.unwrap_or("unavailable"),
    });
    if let Some(code) = error_code {
        err_obj["error_code"] = Value::String(code.to_string());
    }
    let code = usage_error_code(&err_obj);
    let text = usage_error_text(&err_obj);
    json!({
        "source": source,
        "primary": null,
        "secondary": null,
        "today_tokens": null,
        "error": text,
        "error_code": code,
    })
}

fn window_duration(window: &Value) -> Option<&Value> {
    ["window_minutes", "windowDurationMins"]
        .into_iter()
        .find_map(|key| window.get(key).filter(|duration| !duration.is_null()))
}

fn window_minutes(window: &Value) -> Option<i64> {
    match window_duration(window)? {
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && *f < i64::MAX as f64)
                .map(|f| f as i64)
        }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
    .filter(|minutes| *minutes > 0)
}

fn parse_int_or_iso_epoch(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => {
            let text = s.trim();
            if text.is_empty() {
                return None;
            }
            if let Ok(f) = text.parse::<f64>() {
                if f.is_finite() {
                    return Some(f as i64);
                }
            }
            let normalized = text.replace('Z', "+00:00");
            if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
                return Some(dt.timestamp());
            }
            if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f") {
                return Some(naive.and_utc().timestamp());
            }
            if let Ok(naive) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S") {
                return Some(naive.and_utc().timestamp());
            }
            None
        }
        _ => None,
    }
}

fn reset_epoch(window: &Value) -> Option<i64> {
    parse_int_or_iso_epoch(window.get("resetsAt").or_else(|| window.get("resets_at")))
}

fn extract_window(win: Option<&Value>) -> Option<Value> {
    let win = win?;
    let used_val = win.get("usedPercent").or_else(|| win.get("used_percent"))?;
    let used_f = match used_val {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !used_f.is_finite() {
        return None;
    }
    let left = (100.0 - used_f).clamp(0.0, 100.0);
    Some(json!({
        "used_percent": used_f,
        "left_percent": left,
        "window_minutes": window_minutes(win),
        "resets_at": reset_epoch(win),
    }))
}

fn pick_snapshot(rate_resp: &Value) -> Option<&Value> {
    let codex = rate_resp
        .get("rateLimitsByLimitId")
        .and_then(|by_id| by_id.get("codex"))
        .filter(|snapshot| snapshot.is_object());
    let default = rate_resp
        .get("rateLimits")
        .filter(|snapshot| snapshot.is_object())
        .filter(|snapshot| {
            matches!(
                snapshot.get("limitId").and_then(Value::as_str),
                None | Some("codex")
            )
        });
    [codex, default]
        .into_iter()
        .flatten()
        .find(|snapshot| {
            WINDOW_SLOTS
                .into_iter()
                .any(|key| extract_window(snapshot.get(key)).is_some())
        })
        .or(codex)
        .or(default)
}

fn today_tokens(usage_resp: &Value) -> Option<i64> {
    let obj = usage_resp.as_object()?;
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let buckets = obj
        .get("dailyBuckets")
        .or_else(|| obj.get("daily"))
        .or_else(|| obj.get("buckets"))?
        .as_array()?;
    for b in buckets {
        let start = b
            .get("startDate")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if start.starts_with(&today) {
            if let Some(val) = b.get("tokens").and_then(Value::as_f64) {
                return Some(val as i64);
            }
        }
    }
    None
}

/// Read lines from the end of a file in 64 KB chunks without loading the whole file.
fn read_rollout_file_backwards(path: &Path) -> Option<Value> {
    const CHUNK_SIZE: usize = 65_536;
    let mut file = File::open(path).ok()?;
    let mut pos = file.seek(SeekFrom::End(0)).ok()?;
    let mut remainder: Vec<u8> = Vec::new();

    let parse_line = |raw: &[u8]| -> Option<Value> {
        let line = String::from_utf8_lossy(raw);
        if !line.contains("\"token_count\"") || !line.contains("\"rate_limits\"") {
            return None;
        }
        let obj: Value = serde_json::from_str(&line).ok()?;
        let payload = obj.get("payload")?.as_object()?;
        if payload.get("type").and_then(Value::as_str) != Some("token_count") {
            return None;
        }
        let rl = payload.get("rate_limits")?.as_object()?;
        let limit_id = rl.get("limit_id").and_then(Value::as_str);
        if !matches!(limit_id, None | Some("codex")) {
            return None;
        }
        let primary = extract_window(rl.get("primary"));
        let secondary = extract_window(rl.get("secondary"));
        if primary.is_none() && secondary.is_none() {
            return None;
        }
        let tokens = payload
            .get("info")
            .and_then(|i| i.get("total_token_usage"))
            .and_then(|t| t.get("total_tokens"))
            .and_then(Value::as_f64)
            .map(|f| f as i64);
        Some(json!({
            "source": "local",
            "plan": rl.get("plan_type").cloned().unwrap_or(Value::Null),
            "primary": primary,
            "secondary": secondary,
            "today_tokens": tokens,
            "error": null,
            "observed_at": obj.get("timestamp").cloned().unwrap_or(Value::Null),
            "raw": Value::Object(rl.clone()),
        }))
    };

    while pos > 0 {
        let read_len = (CHUNK_SIZE as u64).min(pos) as usize;
        pos -= read_len as u64;
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut chunk = vec![0u8; read_len];
        file.read_exact(&mut chunk).ok()?;
        chunk.extend_from_slice(&remainder);
        let mut parts = chunk.split(|&b| b == b'\n');
        let first = parts.next().unwrap_or(&[]).to_vec();
        let rest: Vec<&[u8]> = parts.collect();
        for raw_line in rest.into_iter().rev() {
            if !raw_line.is_empty() {
                if let Some(found) = parse_line(raw_line) {
                    return Some(found);
                }
            }
        }
        remainder = first;
    }
    if !remainder.is_empty() {
        return parse_line(&remainder);
    }
    None
}

fn parse_rfc3339_ts(val: Option<&Value>) -> Option<i64> {
    let text = val?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let normalized = text.replace('Z', "+00:00");
    DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Read the newest `token_count` `rate_limits` snapshot from local rollout files.
/// Compares `observed_at` timestamps across the 20 newest files by mtime so an
/// unrelated file with a newer mtime never shadows a fresher rate-limit snapshot.
pub fn read_local_rollout_limits(codex_home: &Path) -> Option<Value> {
    let sessions_dir = codex_home.join("sessions");
    if !sessions_dir.exists() {
        return None;
    }
    let mut files: Vec<(SystemTime, PathBuf)> = WalkDir::new(&sessions_dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            let name = e.file_name().to_string_lossy();
            name.starts_with("rollout-") && name.ends_with(".jsonl")
        })
        .map(|e| {
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            (mtime, e.into_path())
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut best: Option<(Option<i64>, Value)> = None;
    for (_, path) in files.into_iter().take(20) {
        if let Some(snap) = read_rollout_file_backwards(&path) {
            let ts = parse_rfc3339_ts(snap.get("observed_at"));
            let replace = match &best {
                None => true,
                Some((best_ts, _)) => match (ts, *best_ts) {
                    (Some(cur), Some(prev)) => cur > prev,
                    (Some(_), None) => true,
                    _ => false,
                },
            };
            if replace {
                best = Some((ts, snap));
            }
        }
    }
    best.map(|(_, snap)| snap)
}

/// Refresh the active profile's stored usage from local rollout logs if a strictly
/// newer snapshot exists (respecting `switch_log`, `last_probe`, and `REAUTH_REQUIRED`).
pub fn sync_active_local_usage(store: &Store) -> bool {
    let Ok(state) = store.load(false) else {
        return false;
    };
    let Some(active) = store.active_profile() else {
        return false;
    };
    let Some(pid) = active.get("id").and_then(Value::as_str).map(str::to_string) else {
        return false;
    };
    if active
        .get("last_usage")
        .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED))
    {
        return false;
    }

    let Some(local) = read_local_rollout_limits(&store.live_codex_home) else {
        return false;
    };
    let Some(snap_ts) = parse_rfc3339_ts(local.get("observed_at")) else {
        return false;
    };

    // Guard against cross-account contamination after switching accounts.
    if let Some(last_switch_ts) = state
        .get("switch_log")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|entry| parse_rfc3339_ts(entry.get("ts")))
    {
        if snap_ts <= last_switch_ts {
            return false;
        }
    }

    // Guard against overwriting fresher usage data.
    if let Some(prev_obs) = active
        .get("last_usage")
        .and_then(|u| parse_rfc3339_ts(u.get("observed_at")))
    {
        if snap_ts <= prev_obs {
            return false;
        }
    } else if let Some(prev_probe) = parse_rfc3339_ts(active.get("last_probe")) {
        if snap_ts <= prev_probe {
            return false;
        }
    }

    let plan = local
        .get("plan")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Ok(_plock) = store.profile_lock(&pid) else {
        return false;
    };
    let Ok(_slock) = store.lock() else {
        return false;
    };
    store
        .update_usage(&pid, local, plan.as_deref(), None)
        .is_ok()
}

/// Return true if `new_bytes` is a valid ChatGPT `auth.json` for the same account.
pub fn is_valid_auth_update(new_bytes: &[u8], orig_bytes: Option<&[u8]>) -> bool {
    let Ok(new_data) = serde_json::from_slice::<Value>(new_bytes) else {
        return false;
    };
    if !new_data.get("tokens").is_some_and(Value::is_object) {
        return false;
    }
    let new_meta = extract_account_meta(&new_data);
    if new_meta.account_id.is_none() && new_meta.email.is_none() {
        return false;
    }
    if let Some(orig) = orig_bytes {
        if let Ok(orig_data) = serde_json::from_slice::<Value>(orig) {
            if orig_data.is_object() {
                let orig_meta = extract_account_meta(&orig_data);
                if let (Some(o_id), Some(n_id)) = (orig_meta.account_id, new_meta.account_id) {
                    if o_id != n_id {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn run_appserver_probe(
    codex_home: &Path,
    timeout: Duration,
) -> Result<(Value, Option<String>, Option<String>), String> {
    let mut email: Option<String> = None;
    let mut plan: Option<String> = None;
    let mut client = AppServerClient::start(codex_home, timeout)?;

    if let Ok(acct_resp) = client.request("account/read", Some(json!({}))) {
        if let Some(acct) = acct_resp.get("account").and_then(Value::as_object) {
            if acct.get("type").and_then(Value::as_str) == Some("chatgpt") {
                email = acct
                    .get("email")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                plan = acct
                    .get("planType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
        }
    }

    let rate_resp = client.request("account/rateLimits/read", None)?;
    let fetched_at = Utc::now().timestamp();
    let snap = pick_snapshot(&rate_resp);
    let primary = snap.and_then(|s| extract_window(s.get("primary")));
    let secondary = snap.and_then(|s| extract_window(s.get("secondary")));
    if plan.is_none() {
        plan = snap
            .and_then(|s| s.get("planType").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    let today_tok = client
        .request("account/usage/read", None)
        .ok()
        .and_then(|resp| today_tokens(&resp));

    client.close();

    let usage = json!({
        "source": "live",
        "plan": plan,
        "primary": primary,
        "secondary": secondary,
        "today_tokens": today_tok,
        "error": null,
        "fetched_at": fetched_at,
        "raw": snap,
    });
    Ok((usage, plan, email))
}

struct UnlinkGuard(PathBuf);

impl Drop for UnlinkGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Probe a single profile safely and persist `last_usage`.
/// Holds `profile_lock -> store.lock` ordering.
pub fn probe_profile(store: &Store, selector: &str, timeout: Duration) -> Result<Value, String> {
    let preview = store
        .get_profile(selector)
        .ok_or_else(|| format!("Profile not found: {selector}"))?;
    let pid = preview
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "Profile missing id".to_string())?
        .to_string();

    let _plock = store.profile_lock(&pid)?;
    let profile = store
        .get_profile(&pid)
        .ok_or_else(|| format!("Profile not found: {selector}"))?;

    let is_active = store
        .active_profile()
        .and_then(|a| a.get("id").and_then(Value::as_str).map(str::to_string))
        .as_deref()
        == Some(pid.as_str());

    if is_active {
        if procs::chatgpt_running() || !procs::codex_procs(true).is_empty() {
            let prev_reauth = profile
                .get("last_usage")
                .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED));
            let can_live_read = store
                .read_live_auth()
                .ok()
                .flatten()
                .is_some_and(|a| access_token_safe_for_live_read(&a, 1800));

            if can_live_read {
                match run_appserver_probe(&store.live_codex_home, timeout) {
                    Ok((usage, plan, email)) => {
                        let _slock = store.lock()?;
                        store.update_usage(
                            &pid,
                            usage.clone(),
                            plan.as_deref(),
                            email.as_deref(),
                        )?;
                        return Ok(usage);
                    }
                    Err(err) => {
                        let failed = failed_usage("live", None, Some(&err));
                        if usage_error_code(&failed) == Some(REAUTH_REQUIRED) {
                            let _slock = store.lock()?;
                            store.update_usage(&pid, failed.clone(), None, None)?;
                            return Ok(failed);
                        }
                        // Transient failure while running -> fall back to local rollout safely.
                        if prev_reauth {
                            let usage = failed_usage("live", Some(REAUTH_REQUIRED), None);
                            let _slock = store.lock()?;
                            store.update_usage(&pid, usage.clone(), None, None)?;
                            return Ok(usage);
                        }
                        let usage = match read_local_rollout_limits(&store.live_codex_home) {
                            Some(local) => local,
                            None => failed,
                        };
                        let plan = usage.get("plan").and_then(Value::as_str);
                        let _slock = store.lock()?;
                        store.update_usage(&pid, usage.clone(), plan, None)?;
                        return Ok(usage);
                    }
                }
            }

            if prev_reauth {
                let usage = failed_usage("live", Some(REAUTH_REQUIRED), None);
                let _slock = store.lock()?;
                store.update_usage(&pid, usage.clone(), None, None)?;
                return Ok(usage);
            }
            let usage = match read_local_rollout_limits(&store.live_codex_home) {
                Some(local) => local,
                None => failed_usage("local", Some("local_unavailable"), None),
            };
            let plan = usage.get("plan").and_then(Value::as_str);
            let _slock = store.lock()?;
            store.update_usage(&pid, usage.clone(), plan, None)?;
            return Ok(usage);
        }

        // No ChatGPT/codex running: probe live CODEX_HOME directly.
        match run_appserver_probe(&store.live_codex_home, timeout) {
            Ok((usage, plan, email)) => {
                let _slock = store.lock()?;
                if let Ok(Some(live_bytes)) = store.read_live_auth_bytes() {
                    let orig_vault = store.read_auth_bytes(&pid).ok();
                    if is_valid_auth_update(&live_bytes, orig_vault.as_deref()) {
                        let _ = store.write_auth_bytes(&pid, &live_bytes);
                    }
                }
                store.update_usage(&pid, usage.clone(), plan.as_deref(), email.as_deref())?;
                Ok(usage)
            }
            Err(err) => {
                let usage = failed_usage("live", None, Some(&err));
                let _slock = store.lock()?;
                store.update_usage(&pid, usage.clone(), None, None)?;
                Ok(usage)
            }
        }
    } else {
        // Inactive profile: isolated probe dir + cleanup of probe auth.json.
        let probe_home =
            ensure_dir(&store.root.join("probe").join(&pid), 0o700).map_err(|e| e.to_string())?;
        atomic_write(
            &probe_home.join("config.toml"),
            b"cli_auth_credentials_store = \"file\"\n",
            0o600,
        )
        .map_err(|e| e.to_string())?;
        let probe_auth = probe_home.join("auth.json");
        let orig_bytes = store.read_auth_bytes(&pid)?;
        atomic_write(&probe_auth, &orig_bytes, 0o600).map_err(|e| e.to_string())?;
        let _unlink_guard = UnlinkGuard(probe_auth.clone());

        let result = run_appserver_probe(&probe_home, timeout);

        // Validate and write back refreshed tokens before `_unlink_guard` deletes probe_auth.
        if probe_auth.exists() {
            if let Ok(new_bytes) = fs::read(&probe_auth) {
                if new_bytes != orig_bytes && is_valid_auth_update(&new_bytes, Some(&orig_bytes)) {
                    if let Ok(_slock) = store.lock() {
                        let _ = store.write_auth_bytes(&pid, &new_bytes);
                    }
                }
            }
        }

        match result {
            Ok((usage, plan, email)) => {
                let _slock = store.lock()?;
                store.update_usage(&pid, usage.clone(), plan.as_deref(), email.as_deref())?;
                Ok(usage)
            }
            Err(err) => {
                let usage = failed_usage("live", None, Some(&err));
                let _slock = store.lock()?;
                store.update_usage(&pid, usage.clone(), None, None)?;
                Ok(usage)
            }
        }
    }
}

pub type ProbeProgressCallback<'a> = &'a mut (dyn FnMut(&str, &Value) + Send);

/// Probe explicit profile IDs or all allowed profiles with bounded concurrency (`MAX_CONCURRENT_PROBES`).
pub fn probe_all(
    store: &Store,
    profile_ids: &[String],
    timeout: Duration,
    mut on_done: Option<ProbeProgressCallback<'_>>,
) -> HashMap<String, Value> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = profile_ids
        .iter()
        .filter(|id| seen.insert((*id).clone()))
        .cloned()
        .collect();
    if unique.is_empty() {
        return HashMap::new();
    }

    let results: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
    let queue = Arc::new(Mutex::new(unique));
    let worker_count = MAX_CONCURRENT_PROBES.min(queue.lock().map(|q| q.len()).unwrap_or(1));
    let (tx, rx) = std::sync::mpsc::channel::<(String, Value)>();

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let store_c = store.clone();
        let queue_c = Arc::clone(&queue);
        let tx_c = tx.clone();
        handles.push(thread::spawn(move || loop {
            let next_id = {
                let Ok(mut q) = queue_c.lock() else {
                    break;
                };
                q.pop()
            };
            let Some(pid) = next_id else {
                break;
            };
            let usage = match probe_profile(&store_c, &pid, timeout) {
                Ok(u) => u,
                Err(e) => failed_usage("live", None, Some(&e)),
            };
            let _ = tx_c.send((pid, usage));
        }));
    }
    drop(tx);

    while let Ok((pid, usage)) = rx.recv() {
        if let Some(cb) = on_done.as_deref_mut() {
            cb(&pid, &usage);
        }
        if let Ok(mut map) = results.lock() {
            map.insert(pid, usage);
        }
    }

    for h in handles {
        let _ = h.join();
    }

    results.lock().map(|m| m.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monthly_quota_is_preserved_outside_standard_windows() {
        let upstream = json!({
            "usedPercent": 20,
            "windowDurationMins": 43200,
            "resetsAt": 1902500000,
        });
        let usage = json!({
            "primary": extract_window(Some(&upstream)),
            "secondary": null,
        });
        let windows = usage_windows(&usage);
        assert!(windows.five_hour.is_none());
        assert!(windows.weekly.is_none());
        assert_eq!(windows.other, vec![&usage["primary"]]);
        assert_eq!(usage_window_label(windows.other[0]), "30d");
        assert_eq!(windows.other[0]["left_percent"], 80.0);
        assert_eq!(windows.other[0]["resets_at"], 1902500000);
    }

    #[test]
    fn cached_standard_windows_use_duration_over_position() {
        let usage = json!({
            "primary": {"window_minutes": "10080", "left_percent": 35},
            "secondary": {"window_minutes": 300, "left_percent": 90},
        });
        let windows = usage_windows(&usage);
        assert_eq!(windows.five_hour, Some(&usage["secondary"]));
        assert_eq!(windows.weekly, Some(&usage["primary"]));
        assert!(windows.other.is_empty());

        let legacy = json!({
            "primary": {"left_percent": 35},
            "secondary": {"left_percent": 90},
        });
        let windows = usage_windows(&legacy);
        assert_eq!(windows.five_hour, Some(&legacy["primary"]));
        assert_eq!(windows.weekly, Some(&legacy["secondary"]));
    }

    #[test]
    fn missing_duration_with_long_reset_stays_an_unknown_window() {
        let usage = json!({
            "fetched_at": 1900000000,
            "primary": {"left_percent": 25, "resets_at": 1902500000},
            "secondary": {"left_percent": 70, "resets_at": 1900600000},
        });
        let windows = usage_windows(&usage);
        assert!(windows.five_hour.is_none());
        assert_eq!(windows.weekly, Some(&usage["secondary"]));
        assert_eq!(windows.other, vec![&usage["primary"]]);
        assert_eq!(usage_window_label(windows.other[0]), "Window");
    }

    #[test]
    fn base_codex_snapshot_wins_over_model_specific_limits() {
        let mut response = json!({
            "rateLimits": {"primary": {"usedPercent": 5, "windowDurationMins": 43200}},
            "rateLimitsByLimitId": {
                "other-model": {
                    "primary": {"usedPercent": 10, "windowDurationMins": 300},
                },
                "codex": {"primary": null},
            },
        });
        assert_eq!(pick_snapshot(&response), Some(&response["rateLimits"]));

        response["rateLimitsByLimitId"]["codex"]["secondary"] =
            json!({"usedPercent": 15, "windowDurationMins": 10080});
        assert_eq!(
            pick_snapshot(&response),
            Some(&response["rateLimitsByLimitId"]["codex"]),
        );
    }
}
