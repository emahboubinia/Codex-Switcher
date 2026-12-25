//! Modal dialog rendering helpers for the redesigned `ratatui` TUI.

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use crate::tui::state::{
    ConfirmKind, ModalState, ACCENT, BG, BORDER, BORDER_FOCUS, CORAL, DIM, ELEVATED, GREEN, MUTED,
    SURFACE, TEXT,
};

pub const HELP_TEXT: &str = "\
↑ / ↓ / j / k   Select a profile
Home / End      Jump to first or last profile
Enter           Switch to selected & reopen ChatGPT.app
s               Switch without reopening ChatGPT.app
b               Switch to best available profile
r / u           Refresh usage for selected profile
R / U           Refresh usage for all visible profiles
a               Add account or sign in again
Delete / x      Remove selected saved profile (confirmation)
Backspace       Remove selected when the account list has focus
d               Show account details and usage snapshot
n               Rename selected profile
h               Hide or unhide selected profile
v               Toggle showing hidden profiles
m               Toggle masking email addresses
t               Sort by usage or name
/               Find profiles by name, email, or plan
o               Open Options
F1 / ?          Show keyboard help
q               Quit

Safety guarantees:
  • All accounts share one ~/.codex (chats, skills, config).
  • Only auth.json is swapped atomically with backup & rollback.
  • Active account is never probed from a copy (protects tokens).";

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(2)).max(24);
    let h = height.min(area.height.saturating_sub(2)).max(8);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

pub fn render_modal(modal: &ModalState, area: Rect, frame: &mut Frame) {
    // Subtle dark scrim over background area.
    let dim_style = Style::default().bg(BG).fg(DIM);
    for y in area.y..area.y + area.height {
        if let Some(row_area) = Some(Rect::new(area.x, y, area.width, 1)) {
            let _ = row_area;
        }
    }
    let _ = dim_style;

    match modal {
        ModalState::Confirm {
            kind,
            title,
            body,
            confirm_label,
            focus_confirm,
            ..
        } => {
            let border_color = match kind {
                ConfirmKind::Delete => CORAL,
                ConfirmKind::Switch { .. } => BORDER_FOCUS,
            };
            let box_area = centered_rect(area, 62, 12);
            frame.render_widget(Clear, box_area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_color))
                .style(Style::default().bg(SURFACE))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(Span::styled(
                    " Tab/←→ select · Enter apply · Esc cancel ",
                    Style::default().fg(MUTED),
                ));
            let inner = block.inner(box_area);
            frame.render_widget(block, box_area);

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(3), Constraint::Length(2)])
                .margin(1)
                .split(inner);

            frame.render_widget(
                Paragraph::new(body.as_str())
                    .style(Style::default().fg(TEXT).bg(SURFACE))
                    .wrap(Wrap { trim: false }),
                chunks[0],
            );

            let cancel_style = if !focus_confirm {
                Style::default()
                    .fg(BG)
                    .bg(TEXT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED).bg(ELEVATED)
            };
            let ok_bg = match kind {
                ConfirmKind::Delete => CORAL,
                ConfirmKind::Switch { .. } => ACCENT,
            };
            let ok_style = if *focus_confirm {
                Style::default()
                    .fg(BG)
                    .bg(ok_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(ok_bg).bg(ELEVATED)
            };
            let buttons = Line::from(vec![
                Span::styled("  Cancel  ", cancel_style),
                Span::raw("  "),
                Span::styled(format!("  {confirm_label}  "), ok_style),
            ]);
            frame.render_widget(
                Paragraph::new(buttons).alignment(Alignment::Right),
                chunks[1],
            );
        }

        ModalState::AddAccount {
            name,
            device,
            focus,
        } => {
            let box_area = centered_rect(area, 62, 13);
            frame.render_widget(Clear, box_area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(GREEN))
                .style(Style::default().bg(SURFACE))
                .title(Span::styled(
                    " Add account or sign in again ",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(box_area);
            frame.render_widget(block, box_area);

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(2),
                    Constraint::Length(3),
                    Constraint::Length(2),
                    Constraint::Length(2),
                ])
                .margin(1)
                .split(inner);

            frame.render_widget(
                Paragraph::new("Runs `codex login` in an isolated temp home. Leave label blank to keep an existing name.")
                    .style(Style::default().fg(MUTED).bg(SURFACE))
                    .wrap(Wrap { trim: true }),
                chunks[0],
            );

            let input_border = if *focus == 0 { GREEN } else { BORDER };
            let input_text = if name.is_empty() {
                Span::styled("Optional label (e.g. work-2)", Style::default().fg(DIM))
            } else {
                Span::styled(format!("{name}_"), Style::default().fg(TEXT))
            };
            frame.render_widget(
                Paragraph::new(Line::from(input_text)).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(Style::default().fg(input_border))
                        .style(Style::default().bg(BG)),
                ),
                chunks[1],
            );

            let check_mark = if *device { "☑" } else { "☐" };
            let check_style = if *focus == 1 {
                Style::default().fg(GREEN).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(TEXT)
            };
            frame.render_widget(
                Paragraph::new(format!(
                    "{check_mark}  Use device-code login (--device-auth)"
                ))
                .style(check_style),
                chunks[2],
            );

            let cancel_style = if *focus == 2 {
                Style::default()
                    .fg(BG)
                    .bg(TEXT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED).bg(ELEVATED)
            };
            let start_style = if *focus == 3 {
                Style::default()
                    .fg(BG)
                    .bg(GREEN)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(GREEN).bg(ELEVATED)
            };
            let buttons = Line::from(vec![
                Span::styled("  Cancel  ", cancel_style),
                Span::raw("  "),
                Span::styled("  Start Login  ", start_style),
            ]);
            frame.render_widget(
                Paragraph::new(buttons).alignment(Alignment::Right),
                chunks[3],
            );
        }

        ModalState::Rename {
            current_name,
            value,
            focus,
            ..
        } => {
            let box_area = centered_rect(area, 52, 10);
            frame.render_widget(Clear, box_area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Rgb(227, 179, 65)))
                .style(Style::default().bg(SURFACE))
                .title(Span::styled(
                    format!(" Rename '{current_name}' "),
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(box_area);
            frame.render_widget(block, box_area);

            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Length(2)])
                .margin(1)
                .split(inner);

            let border = if *focus == 0 {
                Color::Rgb(227, 179, 65)
            } else {
                BORDER
            };
            frame.render_widget(
                Paragraph::new(format!("{value}_"))
                    .style(Style::default().fg(TEXT))
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .border_type(BorderType::Rounded)
                            .border_style(Style::default().fg(border))
                            .style(Style::default().bg(BG)),
                    ),
                chunks[0],
            );

            let cancel_style = if *focus == 1 {
                Style::default()
                    .fg(BG)
                    .bg(TEXT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED).bg(ELEVATED)
            };
            let save_style = if *focus == 2 {
                Style::default()
                    .fg(BG)
                    .bg(Color::Rgb(227, 179, 65))
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Rgb(227, 179, 65)).bg(ELEVATED)
            };
            let buttons = Line::from(vec![
                Span::styled("  Cancel  ", cancel_style),
                Span::raw("  "),
                Span::styled("  Save  ", save_style),
            ]);
            frame.render_widget(
                Paragraph::new(buttons).alignment(Alignment::Right),
                chunks[1],
            );
        }

        ModalState::Details {
            title,
            body,
            scroll,
        } => {
            let box_area = centered_rect(area, 78, area.height.saturating_sub(4).min(26));
            frame.render_widget(Clear, box_area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(BORDER_FOCUS))
                .style(Style::default().bg(SURFACE))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(Span::styled(
                    " ↑↓ scroll · Esc/Enter close ",
                    Style::default().fg(MUTED),
                ));
            let inner = block.inner(box_area);
            frame.render_widget(block, box_area);
            frame.render_widget(
                Paragraph::new(body.as_str())
                    .style(Style::default().fg(TEXT).bg(SURFACE))
                    .scroll((*scroll, 0))
                    .wrap(Wrap { trim: false }),
                Rect::new(
                    inner.x + 1,
                    inner.y + 1,
                    inner.width.saturating_sub(2),
                    inner.height.saturating_sub(2),
                ),
            );
        }

        ModalState::Help { scroll } => {
            let box_area = centered_rect(area, 66, 26);
            frame.render_widget(Clear, box_area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(BORDER_FOCUS))
                .style(Style::default().bg(SURFACE))
                .title(Span::styled(
                    " Keyboard Shortcuts & Safety ",
                    Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(Span::styled(
                    " ↑↓ scroll · Esc/Enter close ",
                    Style::default().fg(MUTED),
                ));
            let inner = block.inner(box_area);
            frame.render_widget(block, box_area);
            frame.render_widget(
                Paragraph::new(HELP_TEXT)
                    .style(Style::default().fg(TEXT).bg(SURFACE))
                    .scroll((*scroll, 0))
                    .wrap(Wrap { trim: false }),
                Rect::new(
                    inner.x + 1,
                    inner.y + 1,
                    inner.width.saturating_sub(2),
                    inner.height.saturating_sub(2),
                ),
            );
        }

        ModalState::Options { selected, items } => {
            let h = (items.len() as u16 + 4).min(area.height.saturating_sub(2));
            let box_area = centered_rect(area, 52, h);
            frame.render_widget(Clear, box_area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(BORDER_FOCUS))
                .style(Style::default().bg(SURFACE))
                .title(Span::styled(
                    " Options ",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(Span::styled(
                    " ↑↓ select · Enter apply · Esc close ",
                    Style::default().fg(MUTED),
                ));
            let inner = block.inner(box_area);
            frame.render_widget(block, box_area);

            let lines: Vec<Line> = items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    let is_sel = i == *selected;
                    let row_bg = if is_sel { ELEVATED } else { SURFACE };
                    let key_fg = if item.disabled {
                        DIM
                    } else if is_sel {
                        ACCENT
                    } else {
                        MUTED
                    };
                    let label_fg = if item.disabled {
                        DIM
                    } else if is_sel {
                        TEXT
                    } else {
                        Color::Rgb(201, 209, 217)
                    };
                    let indicator = if is_sel { " ▸ " } else { "   " };
                    Line::from(vec![
                        Span::styled(indicator, Style::default().fg(ACCENT).bg(row_bg)),
                        Span::styled(
                            format!("{:>7}", item.key),
                            Style::default()
                                .fg(key_fg)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("   ", Style::default().bg(row_bg)),
                        Span::styled(
                            format!("{:<35}", item.label),
                            Style::default().fg(label_fg).bg(row_bg),
                        ),
                    ])
                })
                .collect();

            let height = inner.height.saturating_sub(2);
            let scroll = (*selected + 1).saturating_sub(usize::from(height)) as u16;
            frame.render_widget(
                Paragraph::new(lines)
                    .style(Style::default().bg(SURFACE))
                    .scroll((scroll, 0)),
                Rect::new(inner.x, inner.y + 1, inner.width, height),
            );
        }
    }
}
