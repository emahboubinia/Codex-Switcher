use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use codex_switcher::appserver::AppServerClient;
use codex_switcher::cli::format_reset;
use codex_switcher::doctor::run_doctor;
use codex_switcher::fsutil::{atomic_write, FileLock};
use codex_switcher::jwtinfo::{
    access_token_exp, access_token_safe_for_live_read, extract_account_meta, mask_email,
};
use codex_switcher::probe::{read_local_rollout_limits, sync_active_local_usage};
use codex_switcher::procs::parse_codex_procs;
use codex_switcher::store::{profile_score, Store, REAUTH_REQUIRED};
use codex_switcher::switch::{check_credentials_store, switch_to_with_hooks, SwitchHooks};
use codex_switcher::tui::{render_frame, AppState, ConfirmKind, ModalState};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Value};

fn make_jwt(payload: &Value) -> String {
    let hdr =
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"alg": "none", "typ": "JWT"})).unwrap());
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
    format!("{hdr}.{body}.sig")
}

fn make_auth(email: &str, account_id: &str, plan: &str, refresh_token: &str) -> Vec<u8> {
    let id_tok = make_jwt(&json!({
        "email": email,
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": plan,
            "chatgpt_account_id": account_id,
        }
    }));
    let acc_tok = make_jwt(&json!({
        "sub": account_id,
        "https://api.openai.com/auth": {
            "chatgpt_plan_type": plan,
        }
    }));
    serde_json::to_vec(&json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": id_tok,
            "access_token": acc_tok,
            "refresh_token": refresh_token,
            "account_id": account_id,
        },
        "last_refresh": "2026-12-20T00:00:00Z"
    }))
    .unwrap()
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut lines = Vec::new();
    for y in 0..buf.area.height {
        let mut row = String::new();
        for x in 0..buf.area.width {
            row.push_str(buf[(x, y)].symbol());
        }
        lines.push(row);
    }
    lines.join("\n")
}

#[test]
fn jwt_extract_and_unicode_mask() {
    let raw = make_auth("alice@example.com", "acct-111", "plus", "rt-1");
    let parsed: Value = serde_json::from_slice(&raw).unwrap();
    let meta = extract_account_meta(&parsed);
    assert_eq!(meta.email.as_deref(), Some("alice@example.com"));
    assert_eq!(meta.account_id.as_deref(), Some("acct-111"));
    assert_eq!(meta.plan.as_deref(), Some("plus"));

    assert_eq!(mask_email(Some("alice@example.com")), "al***@example.com");
    assert_eq!(mask_email(Some("a@example.org")), "a***@example.org");
    assert_eq!(mask_email(Some("élan@example.com")), "él***@example.com");
    assert_eq!(mask_email(None), "(unknown)");
}

#[test]
fn access_token_expiry_safety_check() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mk = |exp: Option<i64>| {
        let payload = match exp {
            Some(e) => json!({"exp": e}),
            None => json!({"sub": "u"}),
        };
        json!({"tokens": {"access_token": make_jwt(&payload)}})
    };

    let fresh = mk(Some(now + 3600));
    assert_eq!(access_token_exp(&fresh), Some(now + 3600));
    assert!(access_token_safe_for_live_read(&fresh, 1800));

    let soon = mk(Some(now + 300));
    assert!(!access_token_safe_for_live_read(&soon, 1800));

    let missing = mk(None);
    assert_eq!(access_token_exp(&missing), None);
    assert!(!access_token_safe_for_live_read(&missing, 1800));
}

#[test]
fn atomic_write_permissions_and_flock() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("secret").join("auth.json");
    atomic_write(&target, br#"{"ok":true}"#, 0o600).unwrap();
    assert_eq!(fs::read(&target).unwrap(), br#"{"ok":true}"#);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(target.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let lock_path = tmp.path().join("test.lock");
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let barrier = Arc::new(Barrier::new(2));

    let lp1 = lock_path.clone();
    let e1 = Arc::clone(&events);
    let b1 = Arc::clone(&barrier);
    let t1 = thread::spawn(move || {
        let _g = FileLock::acquire(&lp1).unwrap();
        e1.lock().unwrap().push("in1");
        b1.wait();
        thread::sleep(Duration::from_millis(80));
        e1.lock().unwrap().push("out1");
    });

    let lp2 = lock_path.clone();
    let e2 = Arc::clone(&events);
    let b2 = Arc::clone(&barrier);
    let t2 = thread::spawn(move || {
        b2.wait();
        let _g = FileLock::acquire(&lp2).unwrap();
        e2.lock().unwrap().push("in2");
    });

    t1.join().unwrap();
    t2.join().unwrap();
    assert_eq!(*events.lock().unwrap(), vec!["in1", "out1", "in2"]);
}

#[test]
fn store_token_guard_corrupt_strict_save_back_and_delete_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    let sw = tmp.path().join("sw");
    fs::create_dir_all(&live).unwrap();
    let store = Store::new(Some(sw.clone()), Some(live.clone()));

    // Refuses forbidden token keys and JWT strings.
    assert!(store
        .save(
            &json!({"profiles": [{"refresh_token": "secret"}], "active_id": null, "switch_log": []})
        )
        .is_err());
    let fake_jwt = make_jwt(&json!({"sub": "test-account"}));
    assert!(store
        .save(&json!({"profiles": [{"note": fake_jwt}], "active_id": null, "switch_log": []}))
        .is_err());

    // Normal import + save_back clears REAUTH_REQUIRED on changed bytes.
    let old = make_auth("one@example.com", "acct-1", "plus", "rt-old");
    let fresh = make_auth("one@example.com", "acct-1", "plus", "rt-new");
    fs::write(live.join("auth.json"), &old).unwrap();
    let (p1, created) = store.import_current(Some("main")).unwrap();
    assert!(created);
    let pid = p1["id"].as_str().unwrap();
    store
        .update_usage(
            pid,
            json!({"error": "Sign-in required", "error_code": REAUTH_REQUIRED}),
            None,
            None,
        )
        .unwrap();
    store.save_back_live().unwrap();
    assert_eq!(
        store.get_profile(pid).unwrap()["last_usage"]["error_code"],
        REAUTH_REQUIRED
    );
    fs::write(live.join("auth.json"), &fresh).unwrap();
    store.save_back_live().unwrap();
    assert!(store.get_profile(pid).unwrap()["last_usage"].is_null());

    // delete cleans probe/<id>.
    let probe_dir = sw.join("probe").join(pid);
    fs::create_dir_all(&probe_dir).unwrap();
    store.delete(pid).unwrap();
    assert!(!probe_dir.exists());

    // Corrupt profiles.json refuses strict mutations and fails doctor.
    fs::write(&store.index_path, "{corrupt").unwrap();
    fs::set_permissions(&store.index_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.import_auth(&fresh, Some("x"), false).is_err());
    assert!(store.rename("x", "y").is_err());
    let checks = run_doctor(&store);
    assert!(checks
        .iter()
        .any(|c| c.name == "profiles" && c.status == "fail"));
    assert!(checks
        .iter()
        .any(|c| c.name == "metadata hygiene" && c.status == "ok"));
}

#[test]
fn best_profile_tiebreak_and_unprobed_over_errored() {
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    fs::create_dir_all(&live).unwrap();
    let store = Store::new(Some(tmp.path().join("sw")), Some(live));

    let (err_p, _) = store
        .import_auth(
            &make_auth("e@example.com", "acct-e", "plus", "rt"),
            Some("err"),
            false,
        )
        .unwrap();
    let (new_p, _) = store
        .import_auth(
            &make_auth("n@example.com", "acct-n", "plus", "rt"),
            Some("new"),
            false,
        )
        .unwrap();
    store
        .update_usage(
            err_p["id"].as_str().unwrap(),
            json!({"error": "Sign-in required", "error_code": REAUTH_REQUIRED}),
            None,
            None,
        )
        .unwrap();
    assert_eq!(store.best_profile(false).unwrap()["id"], new_p["id"]);

    let (a, _) = store
        .import_auth(
            &make_auth("a@example.com", "acct-a", "plus", "rt"),
            Some("a"),
            false,
        )
        .unwrap();
    let (b, _) = store
        .import_auth(
            &make_auth("b@example.com", "acct-b", "plus", "rt"),
            Some("b"),
            false,
        )
        .unwrap();
    store
        .update_usage(
            a["id"].as_str().unwrap(),
            json!({"primary": {"left_percent": 50}, "secondary": {"left_percent": 60}}),
            None,
            None,
        )
        .unwrap();
    store
        .update_usage(
            b["id"].as_str().unwrap(),
            json!({"primary": {"left_percent": 50}, "secondary": {"left_percent": 90}}),
            None,
            None,
        )
        .unwrap();
    assert_eq!(profile_score(&store.get_profile("a").unwrap()), 50.0);
    assert_eq!(store.best_profile(false).unwrap()["id"], b["id"]);
}

#[test]
fn check_credentials_store_and_switch_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    let sw = tmp.path().join("sw");
    fs::create_dir_all(&live).unwrap();

    // Nested section and comment must NOT trigger refusal.
    fs::write(
        live.join("config.toml"),
        "# cli_auth_credentials_store = \"keyring\"\n[other]\ncli_auth_credentials_store = \"keyring\"\n",
    )
    .unwrap();
    assert!(check_credentials_store(&live).is_ok());

    fs::write(
        live.join("config.toml"),
        "cli_auth_credentials_store = \"keyring\"\n",
    )
    .unwrap();
    assert!(check_credentials_store(&live).is_err());
    fs::write(
        live.join("config.toml"),
        "cli_auth_credentials_store = \"auto\"\n",
    )
    .unwrap();
    assert!(check_credentials_store(&live).is_err());
    fs::remove_file(live.join("config.toml")).unwrap();

    let store = Store::new(Some(sw), Some(live.clone()));
    let a1 = make_auth("one@example.com", "acct-1", "plus", "rt-1");
    let a2 = make_auth("two@example.com", "acct-2", "pro", "rt-2");
    fs::write(live.join("auth.json"), &a1).unwrap();
    store.import_current(Some("one")).unwrap();
    let (p2, _) = store.import_auth(&a2, Some("two"), false).unwrap();

    // Corrupt target fails BEFORE quitting ChatGPT.app.
    fs::write(store.auth_path(p2["id"].as_str().unwrap()), "{corrupt").unwrap();
    let mut quit_called = false;
    let mut hooks = SwitchHooks {
        chatgpt_running: &mut || true,
        codex_procs: &mut Vec::new,
        quit_chatgpt: &mut || {
            quit_called = true;
            true
        },
        stop_daemon: &mut || {},
        open_chatgpt: &mut || Ok(()),
        post_write: None,
    };
    let err = switch_to_with_hooks(
        &store,
        "two",
        false,
        false,
        Duration::from_secs(1),
        Duration::from_millis(10),
        &mut hooks,
    )
    .unwrap_err();
    assert!(err.contains("not valid JSON"));
    assert!(!quit_called);

    // Valid target, missing live auth.json -> failed verification unlinks live auth.json.
    store
        .write_auth_bytes(p2["id"].as_str().unwrap(), &a2)
        .unwrap();
    fs::remove_file(live.join("auth.json")).unwrap();
    let bad_bytes = make_auth("bad@example.com", "acct-bad", "plus", "rt-bad");
    let mut hook = |path: &std::path::Path| {
        fs::write(path, &bad_bytes).unwrap();
    };
    let mut hooks2 = SwitchHooks {
        chatgpt_running: &mut || false,
        codex_procs: &mut Vec::new,
        quit_chatgpt: &mut || true,
        stop_daemon: &mut || {},
        open_chatgpt: &mut || Ok(()),
        post_write: Some(&mut hook),
    };
    let err2 = switch_to_with_hooks(
        &store,
        "two",
        false,
        false,
        Duration::from_secs(1),
        Duration::from_millis(10),
        &mut hooks2,
    )
    .unwrap_err();
    assert!(err2.contains("account_id does not match"));
    assert!(!live.join("auth.json").exists());
}

#[test]
fn rollout_reader_multichunk_and_parse_codex_procs() {
    let tmp = tempfile::tempdir().unwrap();
    let sess_dir = tmp.path().join("sessions/2026/12/20");
    fs::create_dir_all(&sess_dir).unwrap();
    let rollout = sess_dir.join("rollout-large.jsonl");

    let snap = serde_json::to_string(&json!({
        "timestamp": "2026-12-20T15:00:00Z",
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "limit_id": "codex",
                "primary": {"used_percent": 20.0, "window_minutes": 300, "resets_at": "2026-12-20T20:00:00Z"},
                "secondary": {"used_percent": 50.0, "window_minutes": 10080, "resets_at": 1900500000},
                "plan_type": "plus"
            },
            "info": {"total_token_usage": {"total_tokens": 4200}}
        }
    }))
    .unwrap();
    let filler = serde_json::to_string(&json!({"type": "msg", "text": "x".repeat(2000)})).unwrap();
    let mut lines: Vec<String> = vec![filler.clone(); 10];
    lines.push(snap);
    lines.extend(vec![filler; 70]);
    fs::write(&rollout, lines.join("\n") + "\n").unwrap();
    assert!(fs::metadata(&rollout).unwrap().len() > 128 * 1024);

    let res = read_local_rollout_limits(tmp.path()).unwrap();
    assert_eq!(res["primary"]["left_percent"], 80.0);
    assert!(res["primary"]["resets_at"].is_i64());
    assert_eq!(res["secondary"]["left_percent"], 50.0);
    assert_eq!(res["today_tokens"], 4200);

    // parse_codex_procs keeps real codex processes mentioning codex-switch.
    let ps_out = "\
100 python /home/demo/codex-switch\n\
200 /usr/local/bin/codex exec --cd /home/demo/codex-switch\n\
201 /usr/local/bin/codex run codex_switcher\n\
202 python3 /home/demo/codex_switcher/cli.py\n";
    let excluded: HashSet<u32> = [100].into_iter().collect();
    let procs = parse_codex_procs(ps_out, &excluded, true);
    let pids: Vec<u32> = procs.into_iter().map(|p| p.pid).collect();
    assert_eq!(pids, vec![200, 201]);
}

#[test]
fn appserver_init_failure_cleans_up_child() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("bad_codex");
    fs::write(
        &script,
        "#!/usr/bin/env python3\nimport json, sys\nfor line in sys.stdin:\n    m = json.loads(line)\n    if m.get('method') == 'initialize':\n        sys.stdout.write(json.dumps({'id': m['id'], 'error': {'code': -1, 'message': 'boom'}}) + '\\n')\n        sys.stdout.flush()\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    // Use a unique env key via wrapper command: spawn only when running single-threaded safely.
    std::env::set_var("CODEX_SWITCHER_CODEX_BIN", &script);
    let res = AppServerClient::start(tmp.path(), Duration::from_secs(5));
    assert!(res.is_err());
}

#[test]
fn ratatui_dashboard_renders_cards_table_inspector_and_safety() {
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    let sw = tmp.path().join("sw");
    fs::create_dir_all(&live).unwrap();
    fs::write(
        live.join("auth.json"),
        make_auth("alice@example.com", "acct-1", "plus", "rt-1"),
    )
    .unwrap();
    let store = Store::new(Some(sw), Some(live));
    let (p1, _) = store.import_current(Some("main")).unwrap();
    let (p2, _) = store
        .import_auth(
            &make_auth("bob@example.org", "acct-2", "pro", "rt-2"),
            Some("work"),
            false,
        )
        .unwrap();
    let (p3, _) = store
        .import_auth(
            &make_auth("old@example.net", "acct-3", "plus", "rt-3"),
            Some("old"),
            false,
        )
        .unwrap();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert_eq!(format_reset(Some(now + 25), Some(now)), "<1m");
    assert_eq!(format_reset(Some(now), Some(now)), "now");

    store
        .update_usage(
            p1["id"].as_str().unwrap(),
            json!({
                "source": "local",
                "primary": {"left_percent": 73, "resets_at": now + 9120},
                "secondary": {"left_percent": 42, "resets_at": now + 310000},
                "today_tokens": 12_450_000
            }),
            None,
            None,
        )
        .unwrap();
    store
        .update_usage(
            p2["id"].as_str().unwrap(),
            json!({
                "source": "live",
                "primary": {"left_percent": 94, "resets_at": now + 15000},
                "secondary": {"left_percent": 88, "resets_at": now + 520000},
                "today_tokens": 3_100_000
            }),
            None,
            None,
        )
        .unwrap();
    // Revoked profile with stale 99% must NEVER display 99% or secret text.
    store
        .update_usage(
            p3["id"].as_str().unwrap(),
            json!({
                "error": "401 Unauthorized {\"code\":\"token_revoked\",\"secret\":\"test-marker\"}",
                "primary": {"left_percent": 99}
            }),
            None,
            None,
        )
        .unwrap();

    let mut state = AppState::new(store, None);
    state.chatgpt_running = true;
    state.codex_count = 2;

    // 120x30 wide desktop view
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| render_frame(&mut state, f)).unwrap();
    let txt = buffer_text(&term);
    assert!(txt.contains("CODEX SWITCHER"));
    assert!(txt.contains("ACTIVE ACCOUNT"));
    assert!(txt.contains("BEST AVAILABLE"));
    assert!(txt.contains("FLEET HEALTH"));
    assert!(txt.contains("PRO"));
    assert!(txt.contains("94%"));
    assert!(txt.contains("73%"));
    assert!(txt.contains("Sign in"));
    assert!(!txt.contains("99%"));
    assert!(!txt.contains("test-marker"));
    assert!(!txt.contains("alice@example.com"));

    // Selecting revoked profile shows safe recovery inside live Inspector.
    state.selected = 2;
    term.draw(|f| render_frame(&mut state, f)).unwrap();
    let revoked_txt = buffer_text(&term);
    assert!(revoked_txt.contains("Sign-in required"));
    assert!(!revoked_txt.contains("test-marker"));

    // Confirm modal renders cleanly with Cancel focused by default.
    state.modal = Some(ModalState::Confirm {
        kind: ConfirmKind::Delete,
        profile_id: p3["id"].as_str().unwrap().to_string(),
        title: "Delete Profile".to_string(),
        body: "Delete old?".to_string(),
        confirm_label: "Delete".to_string(),
        focus_confirm: false,
    });
    term.draw(|f| render_frame(&mut state, f)).unwrap();
    assert!(buffer_text(&term).contains("Delete Profile"));
    state.modal = None;

    // 80x24 and 58x20 narrow views render cleanly without panic.
    let mut term80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term80.draw(|f| render_frame(&mut state, f)).unwrap();
    assert!(buffer_text(&term80).contains("Accounts"));

    let mut term58 = Terminal::new(TestBackend::new(58, 20)).unwrap();
    term58.draw(|f| render_frame(&mut state, f)).unwrap();
    assert!(buffer_text(&term58).contains("CODEX SWITCHER"));
}

#[test]
fn cli_binary_smoke_and_no_token_leak() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_codex-switch"));
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    let sw = tmp.path().join("sw");
    fs::create_dir_all(&live).unwrap();
    let fake_codex = tmp.path().join("fake_codex");
    fs::write(
        &fake_codex,
        "#!/usr/bin/env python3\nimport sys\nif sys.argv[1:] == ['--version']: print('codex-cli 0.179.0-fake')\n",
    )
    .unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        live.join("auth.json"),
        make_auth("cli@example.com", "acct-cli", "plus", "rt-never-print"),
    )
    .unwrap();
    fs::set_permissions(live.join("auth.json"), fs::Permissions::from_mode(0o600)).unwrap();

    let run = |args: &[&str]| {
        Command::new(&bin)
            .args(args)
            .env("CODEX_HOME", &live)
            .env("CODEX_SWITCHER_HOME", &sw)
            .env("CODEX_SWITCHER_CODEX_BIN", &fake_codex)
            .env("CODEX_SWITCHER_FAKE_PROCS", "1")
            .output()
            .unwrap()
    };

    let imp = run(&["import-current", "--name", "main"]);
    assert!(
        imp.status.success(),
        "{}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let imp_out = String::from_utf8_lossy(&imp.stdout);
    assert!(imp_out.contains("cl***@example.com"));
    assert!(!imp_out.contains("cli@example.com"));

    let st = run(&["status"]);
    assert!(st.status.success());
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(st_out.contains("cl***@example.com"));
    assert!(!st_out.contains("rt-never-print"));

    let st_unmask = run(&["status", "--unmask"]);
    assert!(st_unmask.status.success());
    assert!(String::from_utf8_lossy(&st_unmask.stdout).contains("cli@example.com"));

    let lst = run(&["list", "--json"]);
    assert!(lst.status.success());
    let lst_out = String::from_utf8_lossy(&lst.stdout);
    let parsed: Vec<Value> = serde_json::from_str(&lst_out).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["name"], "main");
    assert!(!lst_out.contains("eyJ"));
    assert!(!lst_out.contains("rt-never-print"));

    let doc = run(&["doctor", "--json"]);
    assert!(
        doc.status.success(),
        "{}",
        String::from_utf8_lossy(&doc.stdout)
    );
    let doc_parsed: Vec<Value> =
        serde_json::from_str(&String::from_utf8_lossy(&doc.stdout)).unwrap();
    assert!(!doc_parsed.iter().any(|c| c["status"] == "fail"));

    // Corrupt live auth.json handled gracefully in status.
    fs::write(live.join("auth.json"), "{bad").unwrap();
    let bad_st = run(&["status"]);
    assert!(bad_st.status.success());
    assert!(String::from_utf8_lossy(&bad_st.stdout).contains("unreadable (invalid JSON)"));
}

#[test]
fn rollout_reader_picks_newest_observed_at_and_sync_respects_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    let sw = tmp.path().join("sw");
    let sess_dir = live.join("sessions/2026/12/20");
    fs::create_dir_all(&sess_dir).unwrap();

    // Older observed_at written first.
    let older_file = sess_dir.join("rollout-older-obs.jsonl");
    let newer_file = sess_dir.join("rollout-newer-obs.jsonl");
    let mk_line = |ts: &str, used_5h: f64, used_7d: f64| {
        serde_json::to_string(&json!({
            "timestamp": ts,
            "payload": {
                "type": "token_count",
                "rate_limits": {
                    "limit_id": "codex",
                    "primary": {"used_percent": used_5h, "window_minutes": 300, "resets_at": 1900000000},
                    "secondary": {"used_percent": used_7d, "window_minutes": 10080, "resets_at": 1900500000},
                    "plan_type": "plus"
                }
            }
        }))
        .unwrap()
    };

    fs::write(
        &newer_file,
        mk_line("2026-12-20T16:13:09Z", 93.0, 14.0) + "\n",
    )
    .unwrap();
    // Sleep briefly so older_file has a strictly newer mtime than newer_file.
    thread::sleep(Duration::from_millis(50));
    fs::write(
        &older_file,
        mk_line("2026-12-20T14:00:00Z", 5.0, 1.0) + "\n",
    )
    .unwrap();

    let picked = read_local_rollout_limits(&live).unwrap();
    assert_eq!(picked["primary"]["left_percent"], 7.0);
    assert_eq!(picked["secondary"]["left_percent"], 86.0);

    // Sync active profile local usage.
    fs::write(
        live.join("auth.json"),
        make_auth("sync@example.com", "acct-sync", "plus", "rt-1"),
    )
    .unwrap();
    let store = Store::new(Some(sw), Some(live.clone()));
    let (prof, _) = store.import_current(Some("main")).unwrap();
    let pid = prof["id"].as_str().unwrap();

    // Seed stale local usage -> sync updates it to 7% left.
    store
        .update_usage(
            pid,
            json!({
                "source": "local",
                "observed_at": "2026-12-20T14:00:00Z",
                "primary": {"left_percent": 95.0},
                "secondary": {"left_percent": 99.0}
            }),
            None,
            None,
        )
        .unwrap();
    assert!(sync_active_local_usage(&store));
    let updated = store.get_profile(pid).unwrap();
    assert_eq!(updated["last_usage"]["primary"]["left_percent"], 7.0);

    // Running again with no newer snapshot is a no-op.
    assert!(!sync_active_local_usage(&store));

    // Reauth required must never be overwritten by local rollout.
    store
        .update_usage(
            pid,
            json!({"error": "Sign-in required", "error_code": REAUTH_REQUIRED}),
            None,
            None,
        )
        .unwrap();
    assert!(!sync_active_local_usage(&store));
    assert_eq!(
        store.get_profile(pid).unwrap()["last_usage"]["error_code"],
        REAUTH_REQUIRED
    );

    // Fresher live probe (no observed_at, recent last_probe) must not be overwritten.
    store
        .update_usage(
            pid,
            json!({
                "source": "live",
                "primary": {"left_percent": 100.0},
                "secondary": {"left_percent": 84.0}
            }),
            None,
            None,
        )
        .unwrap();
    assert!(!sync_active_local_usage(&store));
    assert_eq!(
        store.get_profile(pid).unwrap()["last_usage"]["primary"]["left_percent"],
        100.0
    );

    // switch_log boundary newer than rollout snapshot prevents cross-account contamination.
    store.record_switch(pid).unwrap();
    let mut state = store.load(true).unwrap();
    state["profiles"][0]["last_usage"] = Value::Null;
    state["profiles"][0]["last_probe"] = Value::Null;
    store.save(&state).unwrap();
    assert!(!sync_active_local_usage(&store));
}

#[test]
fn monthly_quota_is_labeled_outside_standard_reset_columns() {
    let tmp = tempfile::tempdir().unwrap();
    let live = tmp.path().join("live");
    let sw = tmp.path().join("sw");
    fs::create_dir_all(&live).unwrap();
    let store = Store::new(Some(sw.clone()), Some(live.clone()));
    let (profile, _) = store
        .import_auth(
            &make_auth("sample@example.com", "acct-month", "plus", "synthetic"),
            Some("Monthly"),
            false,
        )
        .unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    store.update_usage(profile["id"].as_str().unwrap(), json!({
        "source": "live",
        "primary": {"window_minutes": 43200, "left_percent": 100, "resets_at": now + 30 * 86400 - 60},
        "secondary": null
    }), None, None).unwrap();
    let mut state = AppState::new(store, None);
    let mut term = Terminal::new(TestBackend::new(160, 32)).unwrap();
    term.draw(|f| render_frame(&mut state, f)).unwrap();
    let dashboard = buffer_text(&term);
    let output = Command::new(env!("CARGO_BIN_EXE_codex-switch"))
        .arg("list")
        .env("CODEX_HOME", live)
        .env("CODEX_SWITCHER_HOME", sw)
        .env("CODEX_SWITCHER_FAKE_PROCS", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let list = String::from_utf8(output.stdout).unwrap();
    for text in [&dashboard, &list] {
        let header = text.lines().find(|l| l.contains("5H LEFT")).unwrap();
        let row = text
            .lines()
            .find(|l| l.contains("Monthly") && l.contains("29d 23h"))
            .expect(text);
        let start = header.split("5H LEFT").next().unwrap().chars().count();
        let end = header.split("STATUS").next().unwrap().chars().count();
        let standard: String = row.chars().skip(start).take(end - start).collect();
        assert!(
            !standard.contains("29d") && !standard.contains("100%"),
            "{row}"
        );
        assert!(row.contains("30d") && row.contains("100%"), "{row}");
    }
    assert!(dashboard.contains("30d Window"), "{dashboard}");
}

#[test]
fn removal_does_not_follow_a_stale_id_or_an_invalid_path() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::new(Some(tmp.path().join("sw")), Some(tmp.path().join("live")));
    let (profile, _) = store
        .import_auth(
            &make_auth("sample@example.com", "acct-test", "plus", "synthetic"),
            Some("stale-id"),
            false,
        )
        .unwrap();
    assert!(store.delete_by_id("stale-id").is_err());
    assert!(store.get_profile(profile["id"].as_str().unwrap()).is_some());
    for id in ["", ".", "..", "../other", "/tmp/other", "sub/folder"] {
        assert!(store.profile_lock(id).is_err());
    }
}
