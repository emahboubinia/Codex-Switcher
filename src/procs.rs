//! Process detection and lifecycle helpers for ChatGPT.app and codex CLI.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::paths::codex_bin;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub command: String,
}

fn fake_procs_enabled() -> bool {
    env::var("CODEX_SWITCHER_FAKE_PROCS").as_deref() == Ok("1")
}

/// Return true if the ChatGPT desktop app is currently running.
pub fn chatgpt_running() -> bool {
    if fake_procs_enabled() {
        return false;
    }
    match Command::new("pgrep").args(["-x", "ChatGPT"]).output() {
        Ok(out) => out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        Err(_) => false,
    }
}

fn descendant_pids(root_pid: u32) -> HashSet<u32> {
    let mut excluded = HashSet::new();
    let Ok(out) = Command::new("ps").args(["-eo", "pid=,ppid="]).output() else {
        excluded.insert(root_pid);
        return excluded;
    };
    if !out.status.success() {
        excluded.insert(root_pid);
        return excluded;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(p_s), Some(pp_s)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (p_s.parse::<u32>(), pp_s.parse::<u32>()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
    }
    let mut stack = vec![root_pid];
    while let Some(cur) = stack.pop() {
        if excluded.insert(cur) {
            if let Some(kids) = children.get(&cur) {
                stack.extend(kids.iter().copied());
            }
        }
    }
    excluded
}

/// Pure parser for `ps -eo pid=,args=` output (testable without spawning processes).
pub fn parse_codex_procs(
    ps_output: &str,
    excluded: &HashSet<u32>,
    include_app_server: bool,
) -> Vec<ProcInfo> {
    let mut found = Vec::new();
    for line in ps_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((pid_str, args_raw)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if excluded.contains(&pid) {
            continue;
        }
        let args = args_raw.trim_start();
        let exe = args.split_whitespace().next().unwrap_or("");
        let base = Path::new(exe)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if !include_app_server && args.contains("app-server") {
            continue;
        }
        if base == "codex" || exe.ends_with("/codex-cli/bin/codex") {
            found.push(ProcInfo {
                pid,
                command: args.to_string(),
            });
        }
    }
    found
}

/// List running codex CLI/daemon processes excluding our own process tree.
pub fn codex_procs(include_app_server: bool) -> Vec<ProcInfo> {
    if fake_procs_enabled() {
        return Vec::new();
    }
    let excluded = descendant_pids(std::process::id());
    let Ok(out) = Command::new("ps").args(["-eo", "pid=,args="]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_codex_procs(&text, &excluded, include_app_server)
}

/// Ask `ChatGPT.app` to quit cleanly and wait up to `timeout`.
pub fn quit_chatgpt(timeout: Duration) -> bool {
    if !chatgpt_running() {
        return true;
    }
    let _ = Command::new("osascript")
        .args(["-e", "tell application \"ChatGPT\" to quit"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !chatgpt_running() {
            return true;
        }
        thread::sleep(Duration::from_millis(300));
    }
    !chatgpt_running()
}

/// Stop the codex app-server daemon if running (errors are ignored).
pub fn stop_daemon() {
    if fake_procs_enabled() {
        return;
    }
    if let Ok(bin) = codex_bin() {
        let _ = Command::new(bin)
            .args(["app-server", "daemon", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Poll until running codex processes exit or `timeout` expires.
pub fn wait_for_codex_exit<F>(
    timeout: Duration,
    poll_interval: Duration,
    codex_procs_fn: &mut F,
) -> Vec<ProcInfo>
where
    F: FnMut() -> Vec<ProcInfo> + ?Sized,
{
    let deadline = Instant::now() + timeout;
    let mut remaining = codex_procs_fn();
    while !remaining.is_empty() && Instant::now() < deadline {
        thread::sleep(poll_interval);
        remaining = codex_procs_fn();
    }
    remaining
}

/// Launch `ChatGPT.app`, returning an error on non-zero exit.
pub fn open_chatgpt() -> Result<(), String> {
    let out = Command::new("open")
        .args(["-a", "ChatGPT"])
        .output()
        .map_err(|e| format!("Failed to invoke open: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.is_empty() {
            return Err(format!(
                "'open -a ChatGPT' exited with status {}",
                out.status.code().unwrap_or(-1)
            ));
        }
        return Err(stderr);
    }
    Ok(())
}
