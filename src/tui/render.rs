//! Pure immediate-mode renderer for the redesigned `ratatui` dashboard.

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::Frame;
use serde_json::Value;

use crate::cli::{
    format_age, format_reset, format_tokens, format_window_summary, labeled_usage_windows,
};
use crate::jwtinfo::mask_email;
use crate::probe::{usage_window_label, usage_windows};
use crate::store::{profile_score, usage_error_code, usage_error_text, REAUTH_REQUIRED};
use crate::tui::modals::render_modal;
use crate::tui::state::{
    plan_style, quota_color, AppState, FooterHitbox, ToastKind, ACCENT, BG, BORDER, BORDER_FOCUS,
    CORAL, DIM, ELEVATED, GREEN, MUTED, SURFACE, TEXT,
};
use crate::VERSION;

fn bar_spans(pct_opt: Option<f64>, width: usize, bg: Color) -> Vec<Span<'static>> {
    let Some(pct_raw) = pct_opt else {
        return vec![
            Span::styled("─".repeat(width), Style::default().fg(DIM).bg(bg)),
            Span::styled("  -- ", Style::default().fg(DIM).bg(bg)),
        ];
    };
    let pct = pct_raw.clamp(0.0, 100.0);
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    let color = quota_color(pct);
    vec![
        Span::styled("━".repeat(filled), Style::default().fg(color).bg(bg)),
        Span::styled("─".repeat(empty), Style::default().fg(DIM).bg(bg)),
        Span::styled(
            format!(" {:3.0}%", pct),
            Style::default()
                .fg(color)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ),
    ]
}

fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let prefix: String = s.chars().take(max - 1).collect();
    format!("{prefix}…")
}

/// Render the full dashboard frame cleanly (pure except recording layout hitboxes).
pub fn render_frame(state: &mut AppState, frame: &mut Frame) {
    let area = frame.area();
    frame.render_widget(Block::default().style(Style::default().bg(BG)), area);

    let show_cards = area.width >= 94 && area.height >= 24;
    let show_inspector = area.height >= 18;
    let filter_height = if state.filter_open { 3 } else { 0 };
    let cards_height = if show_cards { 5 } else { 1 };
    let inspector_height = if show_inspector { 6 } else { 0 };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                // Top header bar
            Constraint::Length(cards_height),     // Overview cards or compact strip
            Constraint::Length(filter_height),    // Inline filter bar
            Constraint::Min(5),                   // Accounts table
            Constraint::Length(inspector_height), // Live inspector panel
            Constraint::Length(1),                // Keycap footer bar
        ])
        .split(area);

    render_header(state, chunks[0], frame);
    if show_cards {
        render_overview_cards(state, chunks[1], frame);
    } else {
        render_compact_strip(state, chunks[1], frame);
    }
    if state.filter_open {
        render_filter_bar(state, chunks[2], frame);
    }
    render_table(state, chunks[3], frame);
    if show_inspector {
        render_inspector(state, chunks[4], frame);
    }
    render_footer(state, chunks[5], frame);

    if let Some(ref toast) = state.toast {
        render_toast(toast.message.as_str(), toast.kind, area, frame);
    }
    if let Some(ref modal) = state.modal {
        render_modal(modal, area, frame);
    }
}

fn render_header(state: &AppState, area: Rect, frame: &mut Frame) {
    let left = Line::from(vec![
        Span::styled(" ◆ ", Style::default().fg(ACCENT).bg(SURFACE)),
        Span::styled(
            "CODEX SWITCHER",
            Style::default()
                .fg(TEXT)
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  v{VERSION}"),
            Style::default().fg(DIM).bg(SURFACE),
        ),
    ]);

    let mut right_spans: Vec<Span> = Vec::new();
    if state.switching {
        right_spans.push(Span::styled(
            format!(" {} Switching…  ", state.spinner()),
            Style::default()
                .fg(ACCENT)
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        ));
    } else if !state.busy_ids.is_empty() {
        right_spans.push(Span::styled(
            format!(
                " {} Refreshing {}…  ",
                state.spinner(),
                state.busy_ids.len()
            ),
            Style::default()
                .fg(ACCENT)
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if state.chatgpt_running {
        right_spans.push(Span::styled(
            " ● ChatGPT ",
            Style::default()
                .fg(GREEN)
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        right_spans.push(Span::styled(
            " ○ ChatGPT ",
            Style::default().fg(MUTED).bg(SURFACE),
        ));
    }
    right_spans.push(Span::styled(" · ", Style::default().fg(DIM).bg(SURFACE)));
    if state.codex_count > 0 {
        right_spans.push(Span::styled(
            format!("● Codex ({}) ", state.codex_count),
            Style::default()
                .fg(Color::Rgb(227, 179, 65))
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        right_spans.push(Span::styled(
            "○ Idle ",
            Style::default().fg(MUTED).bg(SURFACE),
        ));
    }

    frame.render_widget(Block::default().style(Style::default().bg(SURFACE)), area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(22), Constraint::Length(48)])
        .split(area);
    frame.render_widget(Paragraph::new(left), cols[0]);
    frame.render_widget(
        Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right),
        cols[1],
    );
}

fn render_compact_strip(state: &AppState, area: Rect, frame: &mut Frame) {
    let active_name = state
        .active_profile()
        .and_then(|p| p.get("name").and_then(Value::as_str))
        .unwrap_or("none");
    let sort = if state.sort_name {
        "Name ↑"
    } else {
        "Usage ↓"
    };
    let mut parts = vec![
        Span::styled(" Active: ", Style::default().fg(MUTED)),
        Span::styled(
            active_name.to_string(),
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  ·  {}/{}  ·  {sort}",
                state.visible.len(),
                state.profiles.len()
            ),
            Style::default().fg(MUTED),
        ),
    ];
    if state.hidden_count > 0 {
        parts.push(Span::styled(
            format!(
                "  ·  {} hidden{}",
                state.hidden_count,
                if state.show_hidden { " shown" } else { "" }
            ),
            Style::default().fg(DIM),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(parts)), area);
}

fn render_overview_cards(state: &AppState, area: Rect, frame: &mut Frame) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
            Constraint::Ratio(1, 3),
        ])
        .split(area);

    // Card 1: Active Account
    let active = state.active_profile();
    let act_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if active.is_some() { GREEN } else { BORDER }))
        .style(Style::default().bg(SURFACE))
        .title(Span::styled(
            " ● ACTIVE ACCOUNT ",
            Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
        ));
    let act_lines = if let Some(p) = active {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        let plan = p
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_uppercase();
        let (pfg, pbg) = plan_style(&plan);
        let usage = p.get("last_usage").filter(|v| v.is_object());
        let err = usage.and_then(usage_error_text);
        let l1 = Line::from(vec![
            Span::styled(
                format!(" {name} "),
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {plan} "),
                Style::default()
                    .fg(pfg)
                    .bg(pbg)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        let l2 = if let Some(e) = err {
            Line::from(Span::styled(
                format!(" ⚠ {e}"),
                Style::default().fg(Color::Rgb(227, 179, 65)),
            ))
        } else {
            let windows = usage.map(labeled_usage_windows).unwrap_or_default();
            let mut spans = Vec::new();
            if windows.is_empty() {
                spans.push(Span::styled(" Usage unavailable", Style::default().fg(DIM)));
            }
            for (label, window) in windows {
                let pct = window.get("left_percent").and_then(Value::as_f64);
                spans.push(Span::styled(
                    format!(" {label} "),
                    Style::default().fg(MUTED),
                ));
                spans.push(Span::styled(
                    pct.map(|v| format!("{v:.0}%"))
                        .unwrap_or_else(|| "--".into()),
                    Style::default()
                        .fg(pct.map(quota_color).unwrap_or(DIM))
                        .add_modifier(Modifier::BOLD),
                ));
            }
            Line::from(spans)
        };
        let email = if state.mask_emails {
            mask_email(p.get("email").and_then(Value::as_str))
        } else {
            p.get("email")
                .and_then(Value::as_str)
                .unwrap_or("(unknown)")
                .to_string()
        };
        vec![
            l1,
            l2,
            Line::from(Span::styled(
                format!(" {email}"),
                Style::default().fg(MUTED),
            )),
        ]
    } else {
        vec![
            Line::from(Span::styled(" None active", Style::default().fg(MUTED))),
            Line::from(Span::styled(
                " Press a or import-current",
                Style::default().fg(DIM),
            )),
        ]
    };
    frame.render_widget(Paragraph::new(act_lines).block(act_block), cols[0]);

    // Card 2: Best Available
    let best = state.best_profile();
    let best_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(SURFACE))
        .title(Span::styled(
            " ★ BEST AVAILABLE ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    let best_lines = if let Some(p) = best {
        let name = p.get("name").and_then(Value::as_str).unwrap_or("");
        let score = profile_score(p);
        let is_same = p.get("id").and_then(Value::as_str) == state.active_id.as_deref();
        if score >= 0.0 {
            vec![
                Line::from(vec![
                    Span::styled(
                        format!(" {name}  "),
                        Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("{score:.0}% min left"),
                        Style::default()
                            .fg(quota_color(score))
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(Span::styled(
                    if is_same {
                        " Already active"
                    } else {
                        " Press b to switch directly"
                    },
                    Style::default().fg(if is_same { GREEN } else { MUTED }),
                )),
                Line::from(Span::styled(
                    format!(
                        " Probed {}",
                        format_age(p.get("last_probe").and_then(Value::as_str))
                    ),
                    Style::default().fg(DIM),
                )),
            ]
        } else {
            vec![
                Line::from(Span::styled(format!(" {name}"), Style::default().fg(TEXT))),
                Line::from(Span::styled(
                    " Unprobed · press U to refresh",
                    Style::default().fg(MUTED),
                )),
            ]
        }
    } else {
        vec![Line::from(Span::styled(
            " No profiles saved",
            Style::default().fg(MUTED),
        ))]
    };
    frame.render_widget(Paragraph::new(best_lines).block(best_block), cols[1]);

    // Card 3: Fleet Health
    let (healthy, low, reauth, unprobed) = state.fleet_counts();
    let health_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if reauth > 0 {
            Color::Rgb(227, 179, 65)
        } else {
            BORDER
        }))
        .style(Style::default().bg(SURFACE))
        .title(Span::styled(
            " ◈ FLEET HEALTH ",
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ));
    let health_lines = vec![
        Line::from(vec![
            Span::styled(
                format!(" {healthy} "),
                Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
            ),
            Span::styled("healthy   ", Style::default().fg(MUTED)),
            Span::styled(
                format!("{low} "),
                Style::default().fg(CORAL).add_modifier(Modifier::BOLD),
            ),
            Span::styled("low", Style::default().fg(MUTED)),
        ]),
        Line::from(vec![
            Span::styled(
                format!(" {reauth} "),
                Style::default()
                    .fg(if reauth > 0 {
                        Color::Rgb(227, 179, 65)
                    } else {
                        DIM
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("sign-in   ", Style::default().fg(MUTED)),
            Span::styled(
                format!("{unprobed} "),
                Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled("unprobed", Style::default().fg(MUTED)),
        ]),
        Line::from(Span::styled(
            format!(
                " {} total · {}{}",
                state.profiles.len(),
                if state.sort_name {
                    "Name ↑"
                } else {
                    "Usage ↓"
                },
                state
                    .auto_refresh_mins
                    .map(|m| format!(" · Auto {m}m"))
                    .unwrap_or_default()
            ),
            Style::default().fg(DIM),
        )),
    ];
    frame.render_widget(Paragraph::new(health_lines).block(health_block), cols[2]);
}

fn render_filter_bar(state: &AppState, area: Rect, frame: &mut Frame) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BORDER_FOCUS))
        .style(Style::default().bg(SURFACE))
        .title(Span::styled(
            " / Filter (Enter table · Esc clear) ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    let content = if state.filter_text.is_empty() {
        Line::from(Span::styled(
            "Type name, email, or plan…",
            Style::default().fg(DIM),
        ))
    } else {
        Line::from(vec![
            Span::styled(state.filter_text.as_str(), Style::default().fg(TEXT)),
            Span::styled("_", Style::default().fg(ACCENT)),
        ])
    };
    frame.render_widget(Paragraph::new(content).block(block), area);
}

fn render_table(state: &mut AppState, area: Rect, frame: &mut Frame) {
    let sort_label = if state.sort_name {
        "Name ↑"
    } else {
        "Usage ↓"
    };
    let mask_label = if state.mask_emails {
        "masked"
    } else {
        "visible"
    };
    let title = format!(
        " Accounts ({}/{}) · {sort_label} · emails {mask_label} ",
        state.visible.len(),
        state.profiles.len()
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(BG))
        .title(Span::styled(
            title,
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if state.visible.is_empty() {
        state.table_body_rect = Rect::default();
        let msg = if state.profiles.is_empty() {
            "No profiles yet.\nPress `a` to sign in with `codex login`, or run `codex-switch import-current`."
        } else if !state.filter_text.is_empty() {
            "No profiles match your filter.\nPress `Esc` to clear the search."
        } else {
            "All profiles are hidden.\nPress `v` to display hidden profiles."
        };
        let top_pad = inner.height.saturating_sub(2) / 2;
        let centered = Rect::new(
            inner.x,
            inner.y + top_pad,
            inner.width,
            inner.height.saturating_sub(top_pad),
        );
        frame.render_widget(
            Paragraph::new(msg)
                .style(Style::default().fg(MUTED))
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            centered,
        );
        return;
    }

    let w = inner.width;
    let full = w >= 106;
    let resets = w >= 82;
    let bars = w >= 66;
    let bar_w: usize = if full {
        10
    } else if bars {
        5
    } else {
        0
    };
    let quota_col_w: u16 = (bar_w + 5) as u16;
    let status_w: u16 = if w >= 60 { 14 } else { 9 };
    let account_width = w.saturating_sub(
        2 * quota_col_w
            + status_w
            + if full { 14 } else { 0 }
            + if resets { 14 } else { 0 }
            + if full {
                7
            } else if resets {
                5
            } else {
                3
            }
            + 1,
    ) as usize;

    let mut header_cells = vec![Cell::from("  ACCOUNT")];
    let mut constraints = vec![Constraint::Min(14)];

    if full {
        header_cells.push(Cell::from("PLAN"));
        constraints.push(Constraint::Length(7));
        header_cells.push(Cell::from("TODAY"));
        constraints.push(Constraint::Length(7));
    }
    header_cells.push(Cell::from(if bars { "5H LEFT" } else { "5H" }));
    constraints.push(Constraint::Length(quota_col_w));
    if resets {
        header_cells.push(Cell::from("RESET"));
        constraints.push(Constraint::Length(7));
    }
    header_cells.push(Cell::from(if bars { "7D LEFT" } else { "7D" }));
    constraints.push(Constraint::Length(quota_col_w));
    if resets {
        header_cells.push(Cell::from("RESET"));
        constraints.push(Constraint::Length(7));
    }
    header_cells.push(Cell::from("STATUS"));
    constraints.push(Constraint::Length(status_w));

    let header = Row::new(header_cells)
        .style(
            Style::default()
                .fg(MUTED)
                .bg(SURFACE)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let rows: Vec<Row> = state
        .visible
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
            let is_sel = idx == state.selected;
            let row_bg = if is_sel { ELEVATED } else { BG };
            let is_active = state.active_id.as_deref() == Some(pid);
            let is_best = state.best_id.as_deref() == Some(pid) && profile_score(p) >= 0.0;
            let is_busy = state.busy_ids.contains(pid);
            let is_hidden = p.get("hidden").and_then(Value::as_bool).unwrap_or(false);

            let usage = p.get("last_usage").filter(|v| v.is_object());
            let err_code = usage.and_then(usage_error_code);
            let clean_usage = if err_code.is_some() { None } else { usage };

            let (icon, icon_color) = if is_busy {
                (state.spinner(), ACCENT)
            } else if err_code == Some(REAUTH_REQUIRED) {
                ("⚠", Color::Rgb(227, 179, 65))
            } else if is_active {
                ("●", GREEN)
            } else if is_best {
                ("★", ACCENT)
            } else {
                (" ", DIM)
            };

            let name = p.get("name").and_then(Value::as_str).unwrap_or("");
            let other = clean_usage
                .map(usage_windows)
                .map(|w| w.other)
                .unwrap_or_default();
            let mut extra = other
                .iter()
                .map(|window| format_window_summary(window))
                .collect::<Vec<_>>()
                .join(" · ");
            if !extra.is_empty() && extra.chars().count() + 6 > account_width {
                extra = other
                    .iter()
                    .map(|window| {
                        let pct = window
                            .get("left_percent")
                            .and_then(Value::as_f64)
                            .map(|v| format!("{v:.0}%"))
                            .unwrap_or_else(|| "--".to_string());
                        format!("{} {pct}", usage_window_label(window))
                    })
                    .collect::<Vec<_>>()
                    .join(" · ");
                extra = truncate_chars(&extra, account_width.saturating_sub(6));
            }
            let name_width = if extra.is_empty() {
                20
            } else {
                20.min(account_width.saturating_sub(extra.chars().count() + 3))
            };
            let mut acct_spans = vec![
                Span::styled(
                    format!("{icon} "),
                    Style::default().fg(icon_color).bg(row_bg),
                ),
                Span::styled(
                    truncate_chars(name, name_width),
                    Style::default()
                        .fg(if is_active { GREEN } else { TEXT })
                        .bg(row_bg)
                        .add_modifier(if is_active || is_sel {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            if !extra.is_empty() {
                acct_spans.push(Span::styled(
                    format!(" {extra}"),
                    Style::default().fg(ACCENT).bg(row_bg),
                ));
            }
            if is_hidden {
                acct_spans.push(Span::styled(" [h]", Style::default().fg(DIM).bg(row_bg)));
            }
            if w >= 72 || !state.mask_emails {
                let email = if state.mask_emails {
                    mask_email(p.get("email").and_then(Value::as_str))
                } else {
                    p.get("email")
                        .and_then(Value::as_str)
                        .unwrap_or("(unknown)")
                        .to_string()
                };
                acct_spans.push(Span::styled(
                    format!("  {}", truncate_chars(&email, 26)),
                    Style::default().fg(MUTED).bg(row_bg),
                ));
            }

            let mut cells = vec![Cell::from(Line::from(acct_spans))];

            if full {
                let plan = p
                    .get("plan")
                    .and_then(Value::as_str)
                    .unwrap_or("--")
                    .to_uppercase();
                let (pfg, pbg) = plan_style(&plan);
                cells.push(Cell::from(Line::from(Span::styled(
                    format!(" {plan} "),
                    Style::default()
                        .fg(pfg)
                        .bg(pbg)
                        .add_modifier(Modifier::BOLD),
                ))));
                let today = clean_usage
                    .and_then(|u| u.get("today_tokens"))
                    .and_then(Value::as_i64);
                cells.push(Cell::from(Span::styled(
                    format_tokens(today),
                    Style::default().fg(MUTED).bg(row_bg),
                )));
            }

            let windows = clean_usage.map(usage_windows);
            let p_win = windows.as_ref().and_then(|w| w.five_hour);
            let s_win = windows.as_ref().and_then(|w| w.weekly);
            let p_pct = p_win
                .and_then(|x| x.get("left_percent"))
                .and_then(Value::as_f64);
            let s_pct = s_win
                .and_then(|x| x.get("left_percent"))
                .and_then(Value::as_f64);

            cells.push(Cell::from(Line::from(bar_spans(p_pct, bar_w, row_bg))));
            if resets {
                let r = format_reset(
                    p_win
                        .and_then(|x| x.get("resets_at"))
                        .and_then(Value::as_i64),
                    Some(now_secs),
                );
                cells.push(Cell::from(Span::styled(
                    r,
                    Style::default().fg(MUTED).bg(row_bg),
                )));
            }
            cells.push(Cell::from(Line::from(bar_spans(s_pct, bar_w, row_bg))));
            if resets {
                let r = format_reset(
                    s_win
                        .and_then(|x| x.get("resets_at"))
                        .and_then(Value::as_i64),
                    Some(now_secs),
                );
                cells.push(Cell::from(Span::styled(
                    r,
                    Style::default().fg(MUTED).bg(row_bg),
                )));
            }

            let compact = status_w < 12;
            let status_span = if is_busy {
                Span::styled(
                    if compact {
                        "syncing…"
                    } else {
                        "refreshing…"
                    },
                    Style::default().fg(ACCENT).bg(row_bg),
                )
            } else if err_code == Some(REAUTH_REQUIRED) {
                Span::styled(
                    if compact { "Sign in" } else { "Sign in · d" },
                    Style::default()
                        .fg(Color::Rgb(227, 179, 65))
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                )
            } else if err_code.is_some() {
                Span::styled(
                    if compact {
                        "Error · d"
                    } else {
                        "Details · d"
                    },
                    Style::default().fg(Color::Rgb(227, 179, 65)).bg(row_bg),
                )
            } else if is_active {
                let src = clean_usage
                    .and_then(|u| u.get("source"))
                    .and_then(Value::as_str);
                let label = if !compact && src == Some("local") {
                    "active · local"
                } else {
                    "active"
                };
                Span::styled(
                    label,
                    Style::default()
                        .fg(GREEN)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                )
            } else if let Some(probe_ts) = p.get("last_probe").and_then(Value::as_str) {
                Span::styled(
                    format_age(Some(probe_ts)),
                    Style::default().fg(MUTED).bg(row_bg),
                )
            } else {
                Span::styled("u refresh", Style::default().fg(DIM).bg(row_bg))
            };
            cells.push(Cell::from(status_span));

            Row::new(cells).style(Style::default().bg(row_bg)).height(1)
        })
        .collect();

    let table = Table::new(rows, constraints)
        .header(header)
        .row_highlight_style(Style::default().bg(ELEVATED))
        .highlight_symbol("▎")
        .column_spacing(1);

    let mut tstate = TableState::default().with_selected(Some(state.selected));
    frame.render_stateful_widget(table, inner, &mut tstate);

    state.table_scroll_offset = tstate.offset();
    // Body starts 1 row below header.
    state.table_body_rect = Rect::new(
        inner.x,
        inner.y.saturating_add(1),
        inner.width,
        inner.height.saturating_sub(1),
    );
}

fn render_inspector(state: &AppState, area: Rect, frame: &mut Frame) {
    let Some(p) = state.selected_profile() else {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(BORDER))
            .style(Style::default().bg(SURFACE))
            .title(Span::styled(" Inspector ", Style::default().fg(MUTED)));
        frame.render_widget(block, area);
        return;
    };

    let pid = p.get("id").and_then(Value::as_str).unwrap_or("");
    let name = p.get("name").and_then(Value::as_str).unwrap_or(pid);
    let plan = p
        .get("plan")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_uppercase();
    let (pfg, pbg) = plan_style(&plan);
    let is_active = state.active_id.as_deref() == Some(pid);
    let usage = p.get("last_usage").filter(|v| v.is_object());
    let err_code = usage.and_then(usage_error_code);
    let err_text = usage.and_then(usage_error_text);

    let border_col = if err_code == Some(REAUTH_REQUIRED) {
        Color::Rgb(227, 179, 65)
    } else if is_active {
        GREEN
    } else {
        BORDER_FOCUS
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_col))
        .style(Style::default().bg(SURFACE))
        .title(Line::from(vec![
            Span::styled(
                format!(" Selected: {name} "),
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {plan} "),
                Style::default()
                    .fg(pfg)
                    .bg(pbg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
        ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let email = if state.mask_emails {
        mask_email(p.get("email").and_then(Value::as_str))
    } else {
        p.get("email")
            .and_then(Value::as_str)
            .unwrap_or("(unknown)")
            .to_string()
    };
    let acct_id: String = p
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 12 {
                format!("{}…", s.chars().take(12).collect::<String>())
            } else {
                s.to_string()
            }
        })
        .unwrap_or_else(|| "(none)".to_string());
    let last_probe = format_age(p.get("last_probe").and_then(Value::as_str));

    if let Some(err) = err_text {
        let guidance = if err_code == Some(REAUTH_REQUIRED) {
            if is_active {
                "Run `codex login` for this account, then `codex-switch import-current`."
            } else {
                "Press `a` to sign in again with this same account, then refresh with `u`."
            }
        } else {
            "Press `d` for details or `u` to retry refreshing usage."
        };
        let lines = vec![
            Line::from(vec![
                Span::styled(" ⚠ ", Style::default().fg(Color::Rgb(227, 179, 65))),
                Span::styled(
                    err,
                    Style::default()
                        .fg(Color::Rgb(227, 179, 65))
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
                format!(" {guidance}"),
                Style::default().fg(TEXT),
            )),
            Line::from(Span::styled(
                format!(" Email: {email}   ·   ID: {acct_id}   ·   Last probe: {last_probe}"),
                Style::default().fg(MUTED),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let wide_bar = (inner.width as usize).saturating_sub(42).clamp(8, 28);
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let today = format_tokens(
        usage
            .and_then(|u| u.get("today_tokens"))
            .and_then(Value::as_i64),
    );
    let source = usage
        .and_then(|u| u.get("source"))
        .and_then(Value::as_str)
        .unwrap_or("--");

    let mut lines = Vec::new();
    for (label, window) in usage.map(labeled_usage_windows).unwrap_or_default() {
        let pct = window.get("left_percent").and_then(Value::as_f64);
        let reset = format_reset(
            window.get("resets_at").and_then(Value::as_i64),
            Some(now_secs),
        );
        let heading = if label == "Window" {
            " Window  ".to_string()
        } else {
            format!(" {label} Window  ")
        };
        let mut spans = vec![Span::styled(heading, Style::default().fg(MUTED))];
        spans.extend(bar_spans(pct, wide_bar, SURFACE));
        if let Some(v) = pct {
            spans.push(Span::styled(
                format!(" left  ({:.0}% used)", (100.0 - v).clamp(0.0, 100.0)),
                Style::default().fg(DIM),
            ));
        }
        spans.push(Span::styled(
            format!("  resets {reset}"),
            Style::default().fg(MUTED),
        ));
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(Span::styled(
        format!(" {email}  ·  ID {acct_id}  ·  Today {today}  ·  {source}  ·  {last_probe}"),
        Style::default().fg(MUTED),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_footer(state: &mut AppState, area: Rect, frame: &mut Frame) {
    state.footer_hitboxes.clear();
    frame.render_widget(Block::default().style(Style::default().bg(SURFACE)), area);

    let items: &[(&str, &str, &str)] = &[
        ("o", "Options", "options"),
        ("Enter", "Switch", "switch_open"),
        ("a", "Add", "add_account"),
        ("x", "Remove", "delete"),
        ("r", "Refresh", "refresh_one"),
        ("/", "Find", "open_filter"),
        ("?", "Help", "help"),
        ("R", "All", "refresh_all"),
        ("t", "Sort", "sort"),
        ("d", "Details", "details"),
        ("b", "Best", "best"),
        ("q", "Quit", "quit"),
    ];

    let mut x = area.x;
    let mut spans = Vec::new();
    for &(key, label, action) in items {
        let seg_w = (key.len() + label.len() + 4) as u16;
        if x + seg_w > area.x + area.width {
            break;
        }
        spans.push(Span::styled(
            format!(" {key} "),
            Style::default()
                .fg(BG)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {label} "),
            Style::default().fg(TEXT).bg(SURFACE),
        ));
        state.footer_hitboxes.push(FooterHitbox {
            rect: Rect::new(x, area.y, seg_w, 1),
            action,
        });
        x += seg_w;
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_toast(message: &str, kind: ToastKind, area: Rect, frame: &mut Frame) {
    let color = match kind {
        ToastKind::Info => GREEN,
        ToastKind::Warn => Color::Rgb(227, 179, 65),
        ToastKind::Error => CORAL,
    };
    let icon = match kind {
        ToastKind::Info => "✓",
        ToastKind::Warn => "⚠",
        ToastKind::Error => "✕",
    };
    let max_w = area.width.saturating_sub(4).min(56);
    let content = format!(
        " {icon} {} ",
        truncate_chars(message, max_w.saturating_sub(6) as usize)
    );
    let w = (content.chars().count() as u16 + 2).min(max_w).max(16);
    let rect = Rect::new(
        area.x + area.width.saturating_sub(w + 2),
        area.y.saturating_add(1),
        w,
        3,
    );
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(ELEVATED));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            content,
            Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
        )))
        .block(block),
        rect,
    );
}
