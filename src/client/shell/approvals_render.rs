//! The approvals inbox as drawn: one line per blocked agent, the selected
//! one expanded with its dialog, then the keys.

use super::*;
use crate::client::shell::approvals_overlay::{
    ClientApprovalRow, ClientApprovalsOverlay, SELECTED_EXCERPT_LINES,
};

/// Lines the selected row takes: its header plus its dialog.
fn row_line_count(row: &ClientApprovalRow, selected: bool) -> usize {
    1 + if selected {
        SELECTED_EXCERPT_LINES.min(row.excerpt.lines().count())
    } else {
        0
    }
}

/// The scroll that keeps the selected row's block visible: the whole block
/// when it fits in `visible` lines, else its first line.
fn approval_scroll(rows: &[ClientApprovalRow], selected: usize, visible: usize) -> usize {
    let start: usize = rows
        .iter()
        .take(selected)
        .map(|row| row_line_count(row, false))
        .sum();
    let end = start
        + rows
            .get(selected)
            .map_or(1, |row| row_line_count(row, true));
    end.saturating_sub(visible).min(start)
}

/// The inbox: one line per blocked agent, the selected one expanded with its
/// dialog, then the keys.
pub(super) fn render_approvals_overlay(
    b: &mut Buffer,
    approvals: &ClientApprovalsOverlay,
    rows: &[ClientApprovalRow],
    active_endpoint_id: &ClientEndpointId,
    p: &Palette,
) -> Option<OverlayRender> {
    let screen = b.area;
    let width = 96.min(screen.width.saturating_sub(4)).max(20);
    let body_lines: usize = rows
        .iter()
        .enumerate()
        .map(|(index, row)| row_line_count(row, index == approvals.selected))
        .sum();
    // Borders, the title, the two rules, and the footer take six lines besides the rows.
    let height = (body_lines.saturating_add(6) as u16).clamp(8, screen.height.saturating_sub(2));
    let popup = popup(screen, width, height)?;
    let inner = panel(b, popup, p.accent, p.panel_bg)?;
    let title = if approvals.loading {
        "approvals · loading…".to_owned()
    } else {
        format!("approvals · {} blocked", rows.len())
    };
    put_text(
        b,
        inner.x,
        inner.y,
        inner.width,
        &format!(" {title}"),
        Style::default()
            .fg(p.text)
            .bg(p.panel_bg)
            .add_modifier(Modifier::BOLD),
    );
    put_text(
        b,
        inner.x,
        inner.y + 1,
        inner.width,
        &"─".repeat(inner.width as usize),
        Style::default().fg(p.surface1).bg(p.panel_bg),
    );
    put_text(
        b,
        inner.x,
        inner.bottom() - 2,
        inner.width,
        &"─".repeat(inner.width as usize),
        Style::default().fg(p.surface1).bg(p.panel_bg),
    );
    // Footer: the last outcome, else the key legend.
    let footer = approvals.message.as_deref().unwrap_or(
        " y yes · n no · 1-9 option · A same class · r refresh · enter jump · esc close",
    );
    put_text(
        b,
        inner.x,
        inner.bottom() - 1,
        inner.width,
        &format!(" {footer}"),
        Style::default()
            .fg(if approvals.message.is_some() {
                p.subtext0
            } else {
                p.overlay0
            })
            .bg(p.panel_bg),
    );
    let body = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(4),
    );
    let visible = body.height as usize;
    let scroll = approval_scroll(rows, approvals.selected, visible);
    let mut row_hits = Vec::new();
    let mut line = 0usize;
    let mut y = body.y;
    for (index, row) in rows.iter().enumerate() {
        let selected = index == approvals.selected;
        for offset in 0..row_line_count(row, selected) {
            if line >= scroll && y < body.bottom() {
                if offset == 0 {
                    let rect = Rect::new(body.x, y, body.width, 1);
                    row_hits.push((rect, index));
                    render_approval_row(b, rect, row, selected, active_endpoint_id, p);
                } else {
                    let text = row
                        .excerpt
                        .lines()
                        .nth(offset - 1)
                        .unwrap_or_default()
                        .trim_end();
                    put_text(
                        b,
                        body.x,
                        y,
                        body.width,
                        &format!("     {text}"),
                        Style::default().fg(p.overlay0).bg(p.panel_bg),
                    );
                }
                y += 1;
            }
            line += 1;
        }
    }
    if rows.is_empty() {
        put_text(
            b,
            body.x,
            body.y,
            body.width,
            " no blocked agents",
            Style::default().fg(p.overlay0).bg(p.panel_bg),
        );
    }
    Some(OverlayRender {
        area: popup,
        approvals_popup: popup,
        approvals_rows: row_hits,
        ..OverlayRender::default()
    })
}

fn render_approval_row(
    b: &mut Buffer,
    rect: Rect,
    row: &ClientApprovalRow,
    selected: bool,
    active_endpoint_id: &ClientEndpointId,
    p: &Palette,
) {
    let here = row.answerable_here(active_endpoint_id);
    let style = if selected {
        Style::default().fg(p.accent_foreground()).bg(p.accent)
    } else {
        Style::default().fg(p.text).bg(p.panel_bg)
    };
    b.set_style(rect, style);
    let marker = if selected { "❯ " } else { "  " };
    let kind = row.kind.as_deref().unwrap_or("agent");
    let mut left = format!("{marker}{kind}  {}", row.label());
    if row.name.is_some() {
        left.push_str(&format!("  {}", row.pane_id));
    }
    left.push_str(&format!("  {}", row.workspace));
    if let Some(class) = &row.class {
        left.push_str(&format!("  {class}"));
    }
    put_text(
        b,
        rect.x,
        rect.y,
        rect.width,
        &left,
        style.add_modifier(Modifier::BOLD),
    );
    let age = row
        .blocked_for_ms
        .map(crate::approvals::format_age)
        .unwrap_or_else(|| "?".to_owned());
    let right = if here {
        format!("{}  {}", row.machine, age)
    } else {
        format!("{} · enter to jump  {}", row.machine, age)
    };
    put_right_text(
        b,
        rect,
        rect.y,
        &right,
        if here {
            style
        } else {
            Style::default().fg(p.overlay0).bg(p.panel_bg)
        },
    );
}
