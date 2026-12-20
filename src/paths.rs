//! Path and binary resolution for Codex Switcher.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const CHATGPT_CODEX_BIN: &str =
    "/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex";

/// Expand a leading `~` or `~/` to the user's home directory.
pub fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Return the live CODEX_HOME directory (default `~/.codex`).
pub fn codex_home() -> PathBuf {
    match env::var("CODEX_HOME") {
        Ok(val) if !val.is_empty() => expand_user(&val),
        _ => home_dir().join(".codex"),
    }
}

/// Return the switcher state directory (default `~/.codex-switcher`), mode `0700`.
pub fn switcher_home() -> PathBuf {
    let path = match env::var("CODEX_SWITCHER_HOME") {
        Ok(val) if !val.is_empty() => expand_user(&val),
        _ => home_dir().join(".codex-switcher"),
    };
    let _ = fs::create_dir_all(&path);
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
    path
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

/// Find an executable in `PATH`, matching `shutil.which("codex")`.
fn which_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Return the path to the `codex` binary.
pub fn codex_bin() -> Result<String, String> {
    if let Ok(val) = env::var("CODEX_SWITCHER_CODEX_BIN") {
        if !val.is_empty() {
            return Ok(expand_user(&val).to_string_lossy().into_owned());
        }
    }
    if let Some(found) = which_in_path("codex") {
        return Ok(found.to_string_lossy().into_owned());
    }
    let candidates = [
        PathBuf::from(CHATGPT_CODEX_BIN),
        home_dir().join("Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"),
    ];
    for candidate in candidates {
        if is_executable(&candidate) {
            return Ok(candidate.to_string_lossy().into_owned());
        }
    }
    Err(
        "Could not find the `codex` binary. Install Codex or set CODEX_SWITCHER_CODEX_BIN."
            .to_string(),
    )
}
