//! Add or re-authenticate an account in an isolated temporary CODEX_HOME.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;
use uuid::Uuid;

use crate::fsutil::{atomic_write, ensure_dir};
use crate::paths::codex_bin;
use crate::store::Store;

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run `codex login` in a throwaway CODEX_HOME and import the resulting auth.json.
/// Never touches the live `~/.codex` directory.
pub fn add_account(
    store: &Store,
    name: Option<&str>,
    device: bool,
) -> Result<(Value, bool), String> {
    let tmp_root = ensure_dir(&store.root.join("tmp"), 0o700).map_err(|e| e.to_string())?;
    let hex: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(12)
        .collect();
    let tmp_home =
        ensure_dir(&tmp_root.join(format!("login-{hex}")), 0o700).map_err(|e| e.to_string())?;
    let _cleanup = TempDirGuard(tmp_home.clone());

    atomic_write(
        &tmp_home.join("config.toml"),
        b"cli_auth_credentials_store = \"file\"\n",
        0o600,
    )
    .map_err(|e| e.to_string())?;

    let bin = codex_bin()?;
    let mut cmd = Command::new(bin);
    cmd.arg("login");
    if device {
        cmd.arg("--device-auth");
    }
    cmd.env("CODEX_HOME", &tmp_home);

    let status = cmd
        .status()
        .map_err(|e| format!("Failed to run codex login: {e}"))?;
    if !status.success() {
        return Err(format!(
            "codex login exited with status {}",
            status.code().unwrap_or(-1)
        ));
    }

    let auth_file = tmp_home.join("auth.json");
    if !auth_file.exists() {
        return Err(
            "codex login completed, but no auth.json was created in the temporary CODEX_HOME. \
             Check that credentials are stored in files rather than the OS keyring."
                .to_string(),
        );
    }
    let auth_bytes = fs::read(&auth_file).map_err(|e| e.to_string())?;
    let existing_id = serde_json::from_slice::<Value>(&auth_bytes)
        .ok()
        .filter(Value::is_object)
        .and_then(|parsed| store.identify(&parsed, None))
        .and_then(|p| p.get("id").and_then(Value::as_str).map(str::to_string));

    if let Some(pid) = existing_id {
        let _plock = store.profile_lock(&pid)?;
        let _slock = store.lock()?;
        store.import_auth(&auth_bytes, name, false)
    } else {
        let _slock = store.lock()?;
        store.import_auth(&auth_bytes, name, false)
    }
}
