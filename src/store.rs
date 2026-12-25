//! Profile metadata and auth.json vault storage (100% compatible with Python schema).

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::fsutil::{acquire_locks, atomic_write, ensure_dir, FileLock};
use crate::jwtinfo::extract_account_meta;
use crate::paths::{codex_home, switcher_home};

pub const MAX_BACKUPS: usize = 20;
pub const MAX_SWITCH_LOG: usize = 100;
pub const REAUTH_REQUIRED: &str = "reauth_required";

const FORBIDDEN_STATE_KEYS: &[&str] = &[
    "id_token",
    "access_token",
    "refresh_token",
    "OPENAI_API_KEY",
];

fn jwt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // INFALLIBLE: static regex pattern is syntactically valid.
        Regex::new(r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+")
            .expect("valid jwt regex")
    })
}

fn auth_401_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // INFALLIBLE: static regex pattern is syntactically valid.
        Regex::new(r"\b401\s+unauthorized\b").expect("valid 401 regex")
    })
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // INFALLIBLE: static regex pattern is syntactically valid.
        Regex::new(r"\s+").expect("valid whitespace regex")
    })
}

fn assert_no_tokens(val: &Value) -> Result<(), String> {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if FORBIDDEN_STATE_KEYS.contains(&k.as_str()) {
                    return Err("Refusing to write token material into profiles.json".to_string());
                }
                assert_no_tokens(v)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_tokens(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Classify errors from new snapshots and older vaults.
pub fn usage_error_code(usage: &Value) -> Option<&'static str> {
    let error = usage.get("error")?;
    let is_truthy = match error {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    };
    if !is_truthy {
        return None;
    }
    if let Some(code) = usage.get("error_code").and_then(Value::as_str) {
        match code {
            REAUTH_REQUIRED => return Some(REAUTH_REQUIRED),
            "local_unavailable" => return Some("local_unavailable"),
            "timeout" => return Some("timeout"),
            "probe_failed" => return Some("probe_failed"),
            _ => {}
        }
    }
    let detail = match error {
        Value::String(s) => s.to_lowercase(),
        other => other.to_string().to_lowercase(),
    };
    let auth_markers = [
        "token_revoked",
        "invalidated oauth token",
        "refresh_token_reused",
        "refresh_token_expired",
    ];
    if auth_markers.iter().any(|m| detail.contains(m)) || auth_401_re().is_match(&detail) {
        return Some(REAUTH_REQUIRED);
    }
    if detail.contains("no local rollout limits") {
        return Some("local_unavailable");
    }
    if detail.contains("timed out") {
        return Some("timeout");
    }
    Some("probe_failed")
}

/// Return fixed display text without forwarding upstream response bodies.
pub fn usage_error_text(usage: &Value) -> Option<&'static str> {
    match usage_error_code(usage)? {
        REAUTH_REQUIRED => Some("Sign-in required"),
        "local_unavailable" => Some("No local usage snapshot yet"),
        "timeout" => Some("Usage refresh timed out"),
        "probe_failed" => Some("Could not read usage from Codex"),
        _ => None,
    }
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn default_state() -> Value {
    json!({
        "profiles": [],
        "active_id": null,
        "switch_log": []
    })
}

fn sanitize_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let collapsed = ws_re().replace_all(trimmed, "-");
    let cleaned: String = collapsed.chars().take(64).collect();
    if cleaned.is_empty() {
        "account".to_string()
    } else {
        cleaned
    }
}

/// Rank score based on available quota: `min(5h_left, 7d_left)`.
/// Returns `-1.0` when unprobed or errored.
pub fn profile_score(profile: &Value) -> f64 {
    let Some(usage) = profile.get("last_usage").and_then(Value::as_object) else {
        return -1.0;
    };
    if usage_error_code(&Value::Object(usage.clone())).is_some() {
        return -1.0;
    }
    let vals = extract_left_percents(usage);
    vals.into_iter()
        .fold(f64::INFINITY, f64::min)
        .min(101.0)
        .take_if(|v| v.is_finite())
        .unwrap_or(-1.0)
}

trait TakeIf: Sized {
    fn take_if<F: FnOnce(&Self) -> bool>(self, pred: F) -> Option<Self>;
}

impl TakeIf for f64 {
    fn take_if<F: FnOnce(&Self) -> bool>(self, pred: F) -> Option<Self> {
        if pred(&self) {
            Some(self)
        } else {
            None
        }
    }
}

fn extract_left_percents(usage: &Map<String, Value>) -> Vec<f64> {
    let mut vals = Vec::new();
    for key in ["primary", "secondary"] {
        if let Some(win) = usage.get(key).and_then(Value::as_object) {
            if let Some(lp) = win.get("left_percent") {
                if let Some(v) = lp
                    .as_f64()
                    .or_else(|| lp.as_str().and_then(|s| s.parse().ok()))
                {
                    if v.is_finite() {
                        vals.push(v);
                    }
                }
            }
        }
    }
    vals
}

/// Sort key preferring usable quota `(2, min, max)`, then unprobed `(1, -1, -1)`, then errored `(0, -1, -1)`.
pub fn profile_sort_key(profile: &Value) -> (u8, i64, i64) {
    let Some(usage_val) = profile.get("last_usage") else {
        return (1, -1, -1);
    };
    if usage_val.is_null() {
        return (1, -1, -1);
    }
    let Some(usage) = usage_val.as_object() else {
        return (1, -1, -1);
    };
    if usage_error_code(usage_val).is_some() {
        return (0, -1, -1);
    }
    let vals = extract_left_percents(usage);
    if vals.is_empty() {
        return (1, -1, -1);
    }
    let min_v = vals.iter().copied().fold(f64::INFINITY, f64::min);
    let max_v = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    // Multiply by 1000 so Ord matches f64 ordering cleanly without NaN panics.
    (
        2,
        (min_v * 1000.0).round() as i64,
        (max_v * 1000.0).round() as i64,
    )
}

#[derive(Debug, Clone)]
pub struct Store {
    pub root: PathBuf,
    pub live_codex_home: PathBuf,
    pub profiles_dir: PathBuf,
    pub backups_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub index_path: PathBuf,
    pub lock_path: PathBuf,
}

impl Store {
    pub fn new(root: Option<PathBuf>, live_codex_home: Option<PathBuf>) -> Self {
        let root = root.unwrap_or_else(switcher_home);
        let _ = ensure_dir(&root, 0o700);
        let live_codex_home = live_codex_home.unwrap_or_else(codex_home);
        let profiles_dir = root.join("profiles");
        let backups_dir = root.join("backups");
        let locks_dir = root.join("locks");
        let _ = ensure_dir(&profiles_dir, 0o700);
        let _ = ensure_dir(&backups_dir, 0o700);
        let _ = ensure_dir(&locks_dir, 0o700);
        let index_path = root.join("profiles.json");
        let lock_path = root.join("lock");
        Self {
            root,
            live_codex_home,
            profiles_dir,
            backups_dir,
            locks_dir,
            index_path,
            lock_path,
        }
    }

    pub fn lock(&self) -> Result<FileLock, String> {
        FileLock::acquire(&self.lock_path).map_err(|e| e.to_string())
    }

    pub fn profile_lock_path(&self, profile_id: &str) -> PathBuf {
        self.locks_dir.join(format!("{profile_id}.lock"))
    }

    fn validate_profile_id(id: &str) -> Result<(), String> {
        if std::path::Path::new(id)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(id)
        {
            return Err("Invalid profile ID".into());
        }
        Ok(())
    }

    pub fn profile_lock(&self, profile_id: &str) -> Result<FileLock, String> {
        Self::validate_profile_id(profile_id)?;
        FileLock::acquire(&self.profile_lock_path(profile_id)).map_err(|e| e.to_string())
    }

    pub fn acquire_profile_locks(
        &self,
        profile_ids: &[Option<&str>],
    ) -> Result<Vec<FileLock>, String> {
        let paths: Vec<PathBuf> = profile_ids
            .iter()
            .filter_map(|p| p.map(|id| self.profile_lock_path(id)))
            .collect();
        acquire_locks(paths).map_err(|e| e.to_string())
    }

    pub fn load(&self, strict: bool) -> Result<Value, String> {
        if !self.index_path.exists() {
            return Ok(default_state());
        }
        let text = match fs::read_to_string(&self.index_path) {
            Ok(t) => t,
            Err(e) => {
                if strict {
                    return Err(format!(
                        "Corrupted profiles index at {}: {e}",
                        self.index_path.display()
                    ));
                }
                return Ok(default_state());
            }
        };
        let mut data: Value = match serde_json::from_str(&text) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(_) => {
                if strict {
                    return Err(format!(
                        "Corrupted profiles index at {}",
                        self.index_path.display()
                    ));
                }
                return Ok(default_state());
            }
            Err(e) => {
                if strict {
                    return Err(format!(
                        "Corrupted profiles index at {}: {e}",
                        self.index_path.display()
                    ));
                }
                return Ok(default_state());
            }
        };
        if let Some(obj) = data.as_object_mut() {
            obj.entry("profiles").or_insert_with(|| json!([]));
            obj.entry("active_id").or_insert(Value::Null);
            obj.entry("switch_log").or_insert_with(|| json!([]));
        }
        Ok(data)
    }

    pub fn save(&self, state: &Value) -> Result<(), String> {
        assert_no_tokens(state)?;
        let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
        if jwt_re().is_match(&text) {
            return Err("Refusing to write JWT token material into profiles.json".to_string());
        }
        atomic_write(&self.index_path, text.as_bytes(), 0o600).map_err(|e| e.to_string())
    }

    pub fn auth_path(&self, profile_id: &str) -> PathBuf {
        self.profiles_dir.join(profile_id).join("auth.json")
    }

    pub fn live_auth_path(&self) -> PathBuf {
        self.live_codex_home.join("auth.json")
    }

    pub fn read_auth_bytes(&self, profile_id: &str) -> Result<Vec<u8>, String> {
        fs::read(self.auth_path(profile_id)).map_err(|e| e.to_string())
    }

    pub fn write_auth_bytes(&self, profile_id: &str, data: &[u8]) -> Result<(), String> {
        let p = self.auth_path(profile_id);
        if let Some(parent) = p.parent() {
            ensure_dir(parent, 0o700).map_err(|e| e.to_string())?;
        }
        atomic_write(&p, data, 0o600).map_err(|e| e.to_string())
    }

    pub fn read_live_auth_bytes(&self) -> Result<Option<Vec<u8>>, String> {
        let p = self.live_auth_path();
        if !p.exists() {
            return Ok(None);
        }
        fs::read(&p).map(Some).map_err(|e| e.to_string())
    }

    pub fn read_live_auth(&self) -> Result<Option<Value>, String> {
        let Some(raw) = self.read_live_auth_bytes()? else {
            return Ok(None);
        };
        serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    pub fn backup_live_auth(&self, data: Option<&[u8]>) -> Result<Option<PathBuf>, String> {
        let owned;
        let bytes = match data {
            Some(b) => b,
            None => match self.read_live_auth_bytes()? {
                Some(b) => {
                    owned = b;
                    &owned
                }
                None => return Ok(None),
            },
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let dt: DateTime<Utc> = DateTime::from_timestamp(now.as_secs() as i64, now.subsec_nanos())
            .unwrap_or_else(Utc::now);
        let stamp = dt.format("%Y%m%dT%H%M%SZ").to_string();
        let ms = now.subsec_millis();
        let mut dest = self.backups_dir.join(format!("auth-{stamp}-{ms:03}.json"));
        let mut counter = 1u32;
        while dest.exists() {
            dest = self
                .backups_dir
                .join(format!("auth-{stamp}-{ms:03}-{counter}.json"));
            counter += 1;
        }
        atomic_write(&dest, bytes, 0o600).map_err(|e| e.to_string())?;
        self.prune_backups();
        Ok(Some(dest))
    }

    pub fn list_backups(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(&self.backups_dir) else {
            return Vec::new();
        };
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = p.file_name()?.to_str()?;
                if name.starts_with("auth-") && name.ends_with(".json") {
                    let mtime = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    Some((mtime, p))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        files.into_iter().map(|(_, p)| p).collect()
    }

    fn prune_backups(&self) {
        let backups = self.list_backups();
        for old in backups.into_iter().skip(MAX_BACKUPS) {
            let _ = fs::remove_file(old);
        }
    }

    pub fn list_profiles(&self, include_hidden: bool) -> Vec<Value> {
        let state = self.load(false).unwrap_or_else(|_| default_state());
        let profiles = state
            .get("profiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if include_hidden {
            profiles
        } else {
            profiles
                .into_iter()
                .filter(|p| !p.get("hidden").and_then(Value::as_bool).unwrap_or(false))
                .collect()
        }
    }

    fn find_index_in_state(state: &Value, selector: &str) -> Option<usize> {
        let profiles = state.get("profiles")?.as_array()?;
        if let Some(pos) = profiles
            .iter()
            .position(|p| p.get("id").and_then(Value::as_str) == Some(selector))
        {
            return Some(pos);
        }
        let low = selector.to_lowercase();
        if let Some(pos) = profiles.iter().position(|p| {
            p.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.to_lowercase() == low)
        }) {
            return Some(pos);
        }
        if let Some(pos) = profiles.iter().position(|p| {
            p.get("email")
                .and_then(Value::as_str)
                .is_some_and(|e| e.to_lowercase() == low)
        }) {
            return Some(pos);
        }
        if !selector.is_empty() && selector.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(idx) = selector.parse::<usize>() {
                if idx >= 1 && idx <= profiles.len() {
                    return Some(idx - 1);
                }
            }
        }
        None
    }

    pub fn get_profile(&self, selector: &str) -> Option<Value> {
        let state = self.load(false).ok()?;
        let idx = Self::find_index_in_state(&state, selector)?;
        state.get("profiles")?.as_array()?.get(idx).cloned()
    }

    pub fn identify(&self, auth: &Value, state: Option<&Value>) -> Option<Value> {
        let owned;
        let st = match state {
            Some(s) => s,
            None => {
                owned = self.load(false).ok()?;
                &owned
            }
        };
        let idx = Self::identify_index(auth, st)?;
        st.get("profiles")?.as_array()?.get(idx).cloned()
    }

    fn identify_index(auth: &Value, state: &Value) -> Option<usize> {
        let meta = extract_account_meta(auth);
        if meta.account_id.is_none() && meta.email.is_none() {
            return None;
        }
        let profiles = state.get("profiles")?.as_array()?;
        if let (Some(aid), Some(email)) = (&meta.account_id, &meta.email) {
            let elow = email.to_lowercase();
            if let Some(pos) = profiles.iter().position(|p| {
                p.get("account_id").and_then(Value::as_str) == Some(aid.as_str())
                    && p.get("email")
                        .and_then(Value::as_str)
                        .is_some_and(|e| e.to_lowercase() == elow)
            }) {
                return Some(pos);
            }
        }
        if let Some(aid) = &meta.account_id {
            if let Some(pos) = profiles
                .iter()
                .position(|p| p.get("account_id").and_then(Value::as_str) == Some(aid.as_str()))
            {
                return Some(pos);
            }
        }
        if let Some(email) = &meta.email {
            let elow = email.to_lowercase();
            if let Some(pos) = profiles.iter().position(|p| {
                p.get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.to_lowercase() == elow)
            }) {
                return Some(pos);
            }
        }
        None
    }

    fn unique_name(desired: &str, state: &Value, exclude_id: Option<&str>) -> String {
        let base = sanitize_name(desired);
        let existing: HashSet<String> = state
            .get("profiles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|p| p.get("id").and_then(Value::as_str) != exclude_id)
            .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_lowercase))
            .collect();
        if !existing.contains(&base.to_lowercase()) {
            return base;
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{base}-{n}");
            if !existing.contains(&candidate.to_lowercase()) {
                return candidate;
            }
            n += 1;
        }
    }

    pub fn import_auth(
        &self,
        auth_bytes: &[u8],
        name: Option<&str>,
        mark_active: bool,
    ) -> Result<(Value, bool), String> {
        let auth: Value = serde_json::from_slice(auth_bytes)
            .map_err(|e| format!("auth.json is not valid JSON: {e}"))?;
        if !auth.is_object() {
            return Err("auth.json must contain a JSON object".to_string());
        }
        let meta = extract_account_meta(&auth);
        if meta.account_id.is_none() && meta.email.is_none() {
            return Err("auth.json does not contain recognizable ChatGPT account metadata".into());
        }

        let mut state = self.load(true)?;
        if let Some(idx) = Self::identify_index(&auth, &state) {
            let pid = state["profiles"][idx]["id"]
                .as_str()
                .ok_or_else(|| "Profile missing id".to_string())?
                .to_string();
            let clear_reauth = state["profiles"][idx]
                .get("last_usage")
                .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED))
                && (!self.auth_path(&pid).exists()
                    || self.read_auth_bytes(&pid).ok().as_deref() != Some(auth_bytes));

            let new_name = name.map(|n| Self::unique_name(n, &state, Some(&pid)));
            self.write_auth_bytes(&pid, auth_bytes)?;

            let entry = &mut state["profiles"][idx];
            if clear_reauth {
                entry["last_usage"] = Value::Null;
                entry["last_probe"] = Value::Null;
            }
            if let Some(email) = meta.email {
                entry["email"] = Value::String(email);
            }
            if let Some(aid) = meta.account_id {
                entry["account_id"] = Value::String(aid);
            }
            if let Some(plan) = meta.plan {
                entry["plan"] = Value::String(plan);
            }
            if let Some(n) = new_name {
                entry["name"] = Value::String(n);
            }
            let updated = entry.clone();
            if mark_active {
                state["active_id"] = Value::String(pid);
            }
            self.save(&state)?;
            return Ok((updated, false));
        }

        let pid: String = Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(12)
            .collect();
        let default_name = match (name, &meta.email) {
            (Some(n), _) => n.to_string(),
            (None, Some(e)) => e.split('@').next().unwrap_or("account").to_string(),
            (None, None) => format!("account-{}", &pid[..6.min(pid.len())]),
        };
        let final_name = Self::unique_name(&default_name, &state, None);
        let profile = json!({
            "id": pid,
            "name": final_name,
            "email": meta.email,
            "account_id": meta.account_id,
            "plan": meta.plan.unwrap_or_else(|| "unknown".to_string()),
            "hidden": false,
            "created": now_iso(),
            "last_usage": null,
            "last_probe": null,
        });
        self.write_auth_bytes(&pid, auth_bytes)?;
        if let Some(arr) = state.get_mut("profiles").and_then(Value::as_array_mut) {
            arr.push(profile.clone());
        }
        if mark_active {
            state["active_id"] = Value::String(pid);
        }
        self.save(&state)?;
        Ok((profile, true))
    }

    pub fn import_current(&self, name: Option<&str>) -> Result<(Value, bool), String> {
        let Some(raw) = self.read_live_auth_bytes()? else {
            return Err(format!(
                "No live auth.json found at {}",
                self.live_auth_path().display()
            ));
        };
        self.import_auth(&raw, name, true)
    }

    /// Persist live auth.json back into its owning profile (or auto-import it).
    pub fn save_back_live(&self) -> Result<Option<Value>, String> {
        let Some(raw) = self.read_live_auth_bytes()? else {
            return Ok(None);
        };
        let Ok(auth) = serde_json::from_slice::<Value>(&raw) else {
            return Ok(None);
        };
        if !auth.is_object() {
            return Ok(None);
        }
        let mut state = self.load(true)?;
        if let Some(idx) = Self::identify_index(&auth, &state) {
            let pid = state["profiles"][idx]["id"]
                .as_str()
                .ok_or_else(|| "Profile missing id".to_string())?
                .to_string();
            let clear_reauth = state["profiles"][idx]
                .get("last_usage")
                .is_some_and(|u| usage_error_code(u) == Some(REAUTH_REQUIRED))
                && (!self.auth_path(&pid).exists()
                    || self.read_auth_bytes(&pid).ok().as_deref() != Some(raw.as_slice()));
            self.write_auth_bytes(&pid, &raw)?;
            let meta = extract_account_meta(&auth);
            let entry = &mut state["profiles"][idx];
            if clear_reauth {
                entry["last_usage"] = Value::Null;
                entry["last_probe"] = Value::Null;
            }
            if let Some(plan) = meta.plan {
                entry["plan"] = Value::String(plan);
            }
            if let Some(email) = meta.email {
                entry["email"] = Value::String(email);
            }
            let updated = entry.clone();
            self.save(&state)?;
            return Ok(Some(updated));
        }

        let meta = extract_account_meta(&auth);
        if meta.account_id.is_none() && meta.email.is_none() {
            return Ok(None);
        }
        let label = match (&meta.email, &meta.account_id) {
            (Some(e), _) => format!("imported-{e}"),
            (None, Some(aid)) => {
                let prefix: String = aid.chars().take(8).collect();
                format!("imported-{prefix}")
            }
            _ => "imported".to_string(),
        };
        let (profile, _) = self.import_auth(&raw, Some(&label), false)?;
        Ok(Some(profile))
    }

    pub fn rename(&self, selector: &str, new_name: &str) -> Result<Value, String> {
        let mut state = self.load(true)?;
        let idx = Self::find_index_in_state(&state, selector)
            .ok_or_else(|| format!("Profile not found: {selector}"))?;
        let pid = state["profiles"][idx]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let unique = Self::unique_name(new_name, &state, Some(&pid));
        state["profiles"][idx]["name"] = Value::String(unique);
        let updated = state["profiles"][idx].clone();
        self.save(&state)?;
        Ok(updated)
    }

    pub fn set_hidden(&self, selector: &str, hidden: Option<bool>) -> Result<Value, String> {
        let mut state = self.load(true)?;
        let idx = Self::find_index_in_state(&state, selector)
            .ok_or_else(|| format!("Profile not found: {selector}"))?;
        let cur = state["profiles"][idx]
            .get("hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let next = hidden.unwrap_or(!cur);
        state["profiles"][idx]["hidden"] = Value::Bool(next);
        let updated = state["profiles"][idx].clone();
        self.save(&state)?;
        Ok(updated)
    }

    pub fn delete(&self, selector: &str) -> Result<Value, String> {
        let state = self.load(true)?;
        let idx = Self::find_index_in_state(&state, selector)
            .ok_or_else(|| format!("Profile not found: {selector}"))?;
        self.delete_at(state, idx)
    }

    /// A confirmed ID must never fall back to a different profile's name or index.
    pub fn delete_by_id(&self, id: &str) -> Result<Value, String> {
        let state = self.load(true)?;
        let idx = state["profiles"]
            .as_array()
            .and_then(|profiles| profiles.iter().position(|p| p["id"].as_str() == Some(id)))
            .ok_or_else(|| format!("Profile not found: {id}"))?;
        self.delete_at(state, idx)
    }

    fn delete_at(&self, mut state: Value, idx: usize) -> Result<Value, String> {
        let removed = state["profiles"]
            .as_array_mut()
            .ok_or_else(|| "Corrupted profiles list".to_string())?
            .remove(idx);
        let pid = removed
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Self::validate_profile_id(&pid)?;
        if state.get("active_id").and_then(Value::as_str) == Some(pid.as_str()) {
            state["active_id"] = Value::Null;
        }
        self.save(&state)?;
        let pdir = self.profiles_dir.join(&pid);
        if pdir.exists() {
            let _ = fs::remove_dir_all(pdir);
        }
        let probe_dir = self.root.join("probe").join(&pid);
        if probe_dir.exists() {
            let _ = fs::remove_dir_all(probe_dir);
        }
        Ok(removed)
    }

    pub fn record_switch(&self, profile_id: &str) -> Result<(), String> {
        let mut state = self.load(true)?;
        state["active_id"] = Value::String(profile_id.to_string());
        let log = state
            .as_object_mut()
            .ok_or_else(|| "Corrupted state".to_string())?
            .entry("switch_log")
            .or_insert_with(|| json!([]));
        if let Some(arr) = log.as_array_mut() {
            arr.push(json!({"ts": now_iso(), "id": profile_id}));
            if arr.len() > MAX_SWITCH_LOG {
                let drain = arr.len() - MAX_SWITCH_LOG;
                arr.drain(0..drain);
            }
        }
        self.save(&state)
    }

    pub fn update_usage(
        &self,
        profile_id: &str,
        usage: Value,
        plan: Option<&str>,
        email: Option<&str>,
    ) -> Result<Value, String> {
        let mut state = self.load(true)?;
        let idx = Self::find_index_in_state(&state, profile_id)
            .ok_or_else(|| format!("Profile not found: {profile_id}"))?;
        let entry = &mut state["profiles"][idx];
        entry["last_usage"] = usage;
        entry["last_probe"] = Value::String(now_iso());
        if let Some(p) = plan.filter(|s| !s.is_empty()) {
            entry["plan"] = Value::String(p.to_string());
        }
        if let Some(e) = email.filter(|s| !s.is_empty()) {
            entry["email"] = Value::String(e.to_string());
        }
        let updated = entry.clone();
        self.save(&state)?;
        Ok(updated)
    }

    pub fn restore_backup(
        &self,
        selector: Option<&str>,
    ) -> Result<(PathBuf, crate::jwtinfo::AccountMeta), String> {
        let _guard = self.lock()?;
        let backups = self.list_backups();
        if backups.is_empty() {
            return Err("No backups found in ~/.codex-switcher/backups".to_string());
        }
        let chosen = match selector {
            None => backups[0].clone(),
            Some(sel) => {
                let candidate = crate::paths::expand_user(sel);
                if candidate.exists() {
                    candidate
                } else {
                    backups
                        .iter()
                        .find(|b| {
                            b.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n == sel || n.contains(sel))
                        })
                        .cloned()
                        .ok_or_else(|| format!("Backup not found: {sel}"))?
                }
            }
        };
        let data = fs::read(&chosen).map_err(|e| e.to_string())?;
        let parsed: Value =
            serde_json::from_slice(&data).map_err(|e| format!("Backup is not valid JSON: {e}"))?;
        if !parsed.is_object() {
            return Err(format!(
                "Backup {} does not contain a JSON object",
                chosen.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
        let meta = extract_account_meta(&parsed);
        if meta.account_id.is_none() && meta.email.is_none() {
            return Err(format!(
                "Backup {} does not contain recognizable account metadata",
                chosen.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
        let orig_live_bytes = self.read_live_auth_bytes()?;
        self.backup_live_auth(orig_live_bytes.as_deref())?;
        let live_path = self.live_auth_path();
        let verify_result = (|| -> Result<Value, String> {
            atomic_write(&live_path, &data, 0o600).map_err(|e| e.to_string())?;
            let verify = self.read_live_auth()?.unwrap_or(Value::Null);
            let vmeta = extract_account_meta(&verify);
            if let Some(ref aid) = meta.account_id {
                if vmeta.account_id.as_deref() != Some(aid.as_str()) {
                    return Err("Post-restore verification failed: account_id mismatch".to_string());
                }
            } else if let Some(ref email) = meta.email {
                if vmeta.email.as_deref().map(str::to_lowercase) != Some(email.to_lowercase()) {
                    return Err("Post-restore verification failed: email mismatch".to_string());
                }
            }
            Ok(verify)
        })();
        let verify = match verify_result {
            Ok(v) => v,
            Err(err) => {
                match orig_live_bytes {
                    Some(ref orig) => {
                        let _ = atomic_write(&live_path, orig, 0o600);
                    }
                    None => {
                        let _ = fs::remove_file(&live_path);
                    }
                }
                return Err(err);
            }
        };
        if let Some(matched) = self.identify(&verify, None) {
            if let Some(pid) = matched.get("id").and_then(Value::as_str) {
                let _ = self.record_switch(pid);
            }
        }
        Ok((chosen, meta))
    }

    /// Identify the active profile by checking live `auth.json` FIRST.
    pub fn active_profile(&self) -> Option<Value> {
        let state = self.load(false).ok()?;
        if let Ok(Some(live_bytes)) = self.read_live_auth_bytes() {
            if let Ok(live) = serde_json::from_slice::<Value>(&live_bytes) {
                if live.is_object() {
                    if let Some(matched) = self.identify(&live, Some(&state)) {
                        return Some(matched);
                    }
                }
            }
        }
        let aid = state.get("active_id").and_then(Value::as_str)?;
        state
            .get("profiles")?
            .as_array()?
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(aid))
            .cloned()
    }

    /// Return the profile with the highest available usage score.
    pub fn best_profile(&self, include_hidden: bool) -> Option<Value> {
        let mut profiles = self.list_profiles(include_hidden);
        if profiles.is_empty() {
            return None;
        }
        profiles.sort_by_key(|p| std::cmp::Reverse(profile_sort_key(p)));
        profiles.into_iter().next()
    }
}
