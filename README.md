# Codex Switcher

A terminal dashboard (TUI) and CLI for switching between multiple Codex / ChatGPT Plus accounts on macOS — covering **both the Codex desktop app (`ChatGPT.app`) and the `codex` CLI** — while keeping a single shared `~/.codex` directory.

![Codex Switcher dashboard comparing five sample profiles, with the Work profile selected and its five-hour and seven-day quotas shown below](tui.png)

*Demo data only. Main is active, and Work has the most quota remaining.*

Switching replaces the live `auth.json` while keeping the same local configuration and session directory. Account profiles do **not** isolate local conversation history. Use this tool only for accounts that can share the same local data.

## Protect your credentials

The vault at `~/.codex-switcher/` holds **unencrypted login files** and backups. Keep it and `~/.codex/` outside your checkout, including when overriding `CODEX_SWITCHER_HOME` or `CODEX_HOME`. Never attach these directories, browser cookies, session logs, or raw diagnostic output to an issue. Check screenshots for names, email addresses and account IDs.

## Install

You need macOS, a current stable Rust toolchain, and the Codex CLI. Run this from the repository root.

```bash
cargo install --locked --path .
```

Or run directly from the repo without installing globally:

```bash
cargo run --locked --release
```

## Quick Start

1. Import your current login (read-only copy; safe):
   ```bash
   codex-switch import-current --name main
   ```
2. Check health:
   ```bash
   codex-switch doctor
   ```
3. Add a second account in an isolated temporary `CODEX_HOME` (never touches live `~/.codex`):
   ```bash
   codex-switch add --name work
   # or for device-code login:
   codex-switch add --name work --device
   ```
4. Launch the TUI:
   ```bash
   codex-switch
   # Optional auto-refresh (minimum 10 minutes; off by default):
   codex-switch --auto-refresh 15
   ```

## TUI Keybindings

| Key | Action |
|---|---|
| `↑` / `↓` or `j` / `k` | Select a profile (`Home` / `End` jump to ends; mouse click & scroll supported) |
| `o` | Open Options command palette (arrows + Enter) |
| `t` | Sort by name or remaining quota while keeping the selected account |
| `Enter` | Switch to selected profile and reopen `ChatGPT.app` (asks confirmation) |
| `s` | Switch to selected profile without reopening `ChatGPT.app` (asks confirmation) |
| `b` | Switch to the best available profile (asks confirmation) |
| `a` | Add or re-login an account (suspends TUI while official `codex login` runs) |
| `d` | Show account details & raw limit snapshot (never shows tokens) |
| `r` or `u` | Refresh usage for selected profile |
| `Shift+R` or `Shift+U` | Refresh usage for all visible profiles |
| `n` | Rename selected profile |
| `h` | Hide / unhide selected profile |
| `v` | Toggle displaying hidden profiles |
| `Delete`, `Backspace` or `x` | Remove the selected saved profile when the account list has focus |
| `m` | Toggle masking email addresses |
| `/` | Filter profiles by name, email, or plan (`Enter` returns to the table, `Esc` clears) |
| `F1` or `?` | Help |
| `q` | Quit |

The `ratatui` dashboard includes a live header bar with `ChatGPT` / `Codex` status pills and animated spinners, a 3-card overview strip (*Active Account*, *Best Available*, *Fleet Health*), a rounded accounts table with plan pills and smooth quota bars, a live selected-account inspector panel, and a clickable keycap footer.

### Remove a saved profile

Select the account and click **Remove** in the footer or press `x`. The dialog starts on **Cancel**. Use `Tab` or an arrow key to select **Remove**, then press `Enter`. Press `Esc` to go back. Removing the saved login and its cached usage leaves your live Codex login and existing backups in place.

### Read quota resets

The **5H** and **7D** columns show the remaining quota and reset time for each reported window. A dash pair (`--`) means the value is unavailable. Other durations appear beside the account name. For example, `30d 100% ↻ 29d 23h` means the account has its full 30-day allowance left and the next reset is in 29 days and 23 hours. Press `d` for details.

## Recover a failed refresh

A revoked login appears as **Sign-in required**. For an inactive profile such as `main`, run the following and sign in to the same account in the browser. Leave the label unset to preserve the saved name.

```bash
codex-switch add
codex-switch refresh main
```

If the affected account is the active login, run `codex login` for that account, then `codex-switch import-current` and refresh again. Switching to a profile flagged for sign-in is blocked until a fresh login is imported or a live refresh succeeds.

Batch refresh prints each result and exits with status 1 if any profile fails. A local usage snapshot is not a live sign-in check. In the dashboard, Shift+R, Shift+U and automatic refresh respect both search and hidden-profile settings.

## Tests

Install Python 3 for the fake CLI. Run `cargo test --locked`, `cargo clippy --all-targets -- -D warnings`, and `cargo fmt --check`. The suite uses temporary homes, synthetic accounts, a fake Codex executable, and `ratatui::backend::TestBackend`.

## CLI Reference

```bash
codex-switch                       # Open TUI
codex-switch list [--json] [--all] [--unmask]
codex-switch status [--unmask]     # Active login & process status (never prints tokens)
codex-switch use <name|email|id|#> [--no-open] [--force]
codex-switch add [--name NAME] [--device]
codex-switch import-current [--name NAME]
codex-switch refresh [selector] [--all]
codex-switch rename <selector> <new_name>
codex-switch hide <selector> [--unhide]
codex-switch remove <selector> [--yes]
codex-switch restore [backup] [--list] [--force]
codex-switch doctor [--json]
codex-switch best [--use] [--no-open] [--force]
```

## Safety Model

- **Refresh-token rotation protection:** OAuth refresh tokens rotate on refresh.
  - Before every switch, live `~/.codex/auth.json` is saved back into its owning profile.
  - The active profile is **never** probed from a copy (uses local `rollout-*.jsonl` limits while `ChatGPT.app` or `codex` is running, or probes live `~/.codex` directly when nothing is running).
  - Inactive profiles are probed in isolated `~/.codex-switcher/probe/<id>` directories and any refreshed tokens are written back.
- **Per-profile & global locking:** `profile_lock(sorted ids) -> store.lock()` via `flock` prevents concurrent probe/switch races.
- **Clean shutdown + wait:** Switching quits `ChatGPT.app`, stops the `app-server` daemon, and waits up to 15s for dying `codex` helper processes to exit before swapping. Refuses if processes remain unless `--force`.
- **Atomic writes & rollback:** The atomic writer sets file permissions on a temporary file, syncs it and renames it into place. When a live login exists, switching saves a backup in `~/.codex-switcher/backups/` (newest 20 kept). If post-write `account_id` verification fails, the previous `auth.json` is restored automatically.
- **Metadata hygiene:** Vault directory is `0700`, token files are `0600`, and `profiles.json` contains zero tokens (`doctor` verifies no `eyJ` JWT strings exist).
- **Auth storage guard:** Refuses switching if `config.toml` sets `cli_auth_credentials_store` to `keyring` or `auto`, or if `auth.json` disappears while Codex state DBs exist.
- **Zero network code:** This tool makes no HTTP calls, patches no binaries, and injects no proxies. Login and usage queries use only the official `codex` binary.

## Real-World Verification Checklist (Manual)

1. Run `codex-switch add --name acct2` and finish browser sign-in.
2. Open `codex-switch`, select `acct2`, and press `Enter`. `ChatGPT.app` closes and reopens.
3. Verify `ChatGPT.app` shows `acct2` and lists your existing threads. Open a thread and send a message.
4. Run `codex login status` in a terminal to confirm the CLI also shows `acct2`.
5. Switch back to `main` and verify again.

> **Caveat on continuing old threads:** While `~/.codex` already stores threads across multiple accounts, OpenAI's backend may reject replayed encrypted reasoning items or enforce resume-account checks on some threads. If a resumed thread is rejected under a new account, start a new thread referencing the old one.

## Disclaimer

This tool only manages your own legitimate local Codex login files using the official `codex` binary. You are responsible for ensuring your use of multiple accounts complies with OpenAI's Terms of Service.
