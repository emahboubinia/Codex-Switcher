//! Minimal newline-delimited JSON-RPC client for `codex app-server`.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::paths::codex_bin;
use crate::VERSION;

pub struct AppServerClient {
    timeout: Duration,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Receiver<Option<Value>>,
    reader: Option<JoinHandle<()>>,
    next_id: u64,
}

impl AppServerClient {
    pub fn start(codex_home: &Path, timeout: Duration) -> Result<Self, String> {
        let bin = codex_bin()?;
        let mut child = Command::new(bin)
            .arg("app-server")
            .env("CODEX_HOME", codex_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn codex app-server: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "app-server stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "app-server stdout unavailable".to_string())?;

        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut buf_reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match buf_reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
                            if tx.send(Some(Value::Object(map))).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            let _ = tx.send(None);
        });

        let mut client = Self {
            timeout,
            child: Some(child),
            stdin: Some(stdin),
            rx,
            reader: Some(reader),
            next_id: 1,
        };

        if let Err(err) = client.handshake() {
            client.close();
            return Err(err);
        }
        Ok(client)
    }

    fn handshake(&mut self) -> Result<(), String> {
        self.request(
            "initialize",
            Some(json!({
                "clientInfo": {
                    "name": "codex-switcher",
                    "version": VERSION,
                }
            })),
        )?;
        self.notify("initialized", None)
    }

    fn send(&mut self, payload: &Value) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("app-server is not running".to_string());
        };
        let encoded = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        stdin
            .write_all(encoded.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("app-server closed stdin: {e}"))
    }

    pub fn notify(&mut self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.send(&msg)
    }

    pub fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let req_id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.send(&msg)?;

        let deadline = Instant::now() + self.timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("Timed out waiting for response to {method}"));
            }
            let remaining = deadline - now;
            let incoming = match self.rx.recv_timeout(remaining) {
                Ok(Some(v)) => v,
                Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("app-server exited while waiting for {method}"));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("Timed out waiting for response to {method}"));
                }
            };

            let has_method = incoming.get("method").is_some();
            let has_id = incoming.get("id").is_some();

            // Server-initiated request: reply method-not-found.
            if has_method && has_id {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": incoming["id"],
                    "error": { "code": -32601, "message": "not supported" }
                });
                let _ = self.send(&resp);
                continue;
            }

            // Notification: ignore.
            if has_method {
                continue;
            }

            if incoming.get("id").and_then(Value::as_u64) == Some(req_id) {
                if let Some(err) = incoming.get("error").filter(|v| !v.is_null()) {
                    let text = err
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| err.to_string());
                    return Err(format!("{method} failed: {text}"));
                }
                return Ok(incoming.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    pub fn is_running(&self) -> bool {
        self.child.is_some()
    }

    pub fn close(&mut self) {
        // Drop stdin first to signal EOF.
        drop(self.stdin.take());

        if let Some(mut child) = self.child.take() {
            if !wait_with_timeout(&mut child, Duration::from_millis(1000)) {
                // SAFETY: sending SIGTERM to our own child PID before waiting.
                unsafe {
                    libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                }
                if !wait_with_timeout(&mut child, Duration::from_millis(2000)) {
                    let _ = child.kill();
                    let _ = wait_with_timeout(&mut child, Duration::from_millis(2000));
                }
            }
        }

        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return true,
        }
    }
}

impl Drop for AppServerClient {
    fn drop(&mut self) {
        self.close();
    }
}
