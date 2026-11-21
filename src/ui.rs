use crate::{App, size};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Row, Table, TableState, Wrap},
};
use std::path::Path;
const COLORS: [Color; 8] = [
    Color::Cyan,
    Color::Blue,
    Color::Magenta,
    Color::Green,
    Color::Yellow,
    Color::LightBlue,
    Color::LightMagenta,
    Color::LightCyan,
];
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '�' } else { c })
        .collect()
}
fn label(path: &Path) -> String {
    clean(
        &path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy(),
    )
}
fn panel(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(Color::DarkGray))
}

pub fn draw(frame: &mut Frame, app: &App, root: &Path, progress: usize) {
    let area = frame.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(4),
            Constraint::Length(2),
        ])
        .split(area);
    let heading = app.tree.as_ref().map_or_else(
        || clean(&root.display().to_string()),
        |t| {
            if app.review {
                "Deletion queue — Space to unmark, Enter to inspect".into()
            } else {
                clean(&t.nodes[app.folder].path.display().to_string())
            }
        },
    );
    frame.render_widget(
        Paragraph::new(heading)
            .style(Style::default().fg(Color::Cyan))
            .block(panel(" DISK USAGE ")),
        rows[0],
    );
    if let Some(tree) = &app.tree {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(if area.width >= 90 {
                vec![Constraint::Percentage(52), Constraint::Percentage(48)]
            } else {
                vec![Constraint::Percentage(100), Constraint::Length(0)]
            })
            .split(rows[1]);
        let entries = app.entries();
        let total: u64 = entries
            .iter()
            .map(|&i| tree.nodes[i].size(app.allocated))
            .sum();
        let items = entries.iter().enumerate().map(|(rank, &id)| {
            let n = &tree.nodes[id];
            let marked = app.marked(id);
            let quarantined = app.quarantine.blocked(&n.path);
            let name = if app.review {
                clean(&n.path.display().to_string())
            } else {
                label(&n.path)
            };
            let suffix = if n.symlink {
                " @"
            } else if n.directory {
                "/"
            } else {
                ""
            };
            let percent = if total == 0 {
                0.0
            } else {
                n.size(app.allocated) as f64 / total as f64 * 100.0
            };
            Row::new(vec![
                if marked { "●".into() } else { " ".into() },
                format!(
                    "{name}{suffix}{}",
                    if quarantined {
                        " [Q]"
                    } else if n.skipped {
                        " [skipped]"
                    } else {
                        ""
                    }
                ),
                format!(
                    "{}{}",
                    if n.skipped { "~" } else { "" },
                    size(n.size(app.allocated))
                ),
                format!("{percent:4.1}%"),
            ])
            .style(Style::default().fg(if marked {
                Color::Red
            } else if quarantined || n.skipped {
                Color::DarkGray
            } else {
                COLORS[rank % COLORS.len()]
            }))
        });
        let table = Table::new(
            items,
            [
                Constraint::Length(1),
                Constraint::Min(8),
                Constraint::Length(11),
                Constraint::Length(6),
            ],
        )
        .header(
            Row::new(["", "Name", "Size", "Share"]).style(
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .block(panel(if app.allocated {
            " Allocated bytes "
        } else {
            " Apparent bytes "
        }))
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("› ");
        let selected = if entries.is_empty() {
            None
        } else {
            Some(app.selected.min(entries.len() - 1))
        };
        // Two border rows and one header row leave this many visible entries.
        let visible = usize::from(columns[0].height.saturating_sub(3));
        let offset = selected.map_or(0, |selected| {
            selected
                .saturating_sub(visible / 2)
                .min(entries.len().saturating_sub(visible))
        });
        let mut state = TableState::default()
            .with_selected(selected)
            .with_offset(offset);
        frame.render_stateful_widget(table, columns[0], &mut state);
        if entries.is_empty() {
            frame.render_widget(
                Paragraph::new(if app.review {
                    "Queue empty. Mark items with Space."
                } else if app.scanning {
                    "Waiting for entries… sizes are partial while scanning."
                } else {
                    "Empty folder or no readable entries."
                }),
                columns[0].inner(ratatui::layout::Margin::new(2, 2)),
            );
        }
        if columns[1].width > 0 {
            let block = panel(" Treemap · same colors as list ");
            let inner = block.inner(columns[1]);
            frame.render_widget(block, columns[1]);
            let tiles: Vec<_> = entries
                .iter()
                .enumerate()
                .filter(|(_, id)| tree.nodes[**id].size(app.allocated) > 0)
                .map(|(rank, &id)| (id, rank, tree.nodes[id].size(app.allocated)))
                .collect();
            treemap(
                frame,
                app,
                &tiles,
                inner,
                entries.get(app.selected).copied(),
            );
        }
        let moved = if app.allocated {
            app.moved_allocated
        } else {
            app.moved_logical
        };
        let summary = vec![
            Line::from(vec![
                Span::styled(
                    format!(
                        "Queued: {} in {} items",
                        size(app.queued()),
                        app.marked.len()
                    ),
                    Style::default().fg(Color::Red),
                ),
                Span::raw(format!(
                    "    Moved to Trash: {} in {} items",
                    size(moved),
                    app.moved_items
                )),
            ]),
            Line::from(format!(
                "Folder: {} · {}    {}",
                size(tree.nodes[app.folder].size(app.allocated)),
                app.scan_order.label(),
                if app.scanning {
                    format!(
                        "Scanning {}… {progress} entries · browse/mark now",
                        app.scan_order.label()
                    )
                } else {
                    clean(&app.status)
                }
            )),
            Line::from(
                if app.quarantine.count() > 0 || tree.nodes.iter().any(|n| !n.removed && n.skipped)
                {
                    format!(
                        "Quarantines: {} · skipped sizes are partial/cached; Trash totals count known bytes",
                        app.quarantine.count()
                    )
                } else {
                    "Estimates: hard links/APFS clones may share blocks. Trash retains disk space."
                        .into()
                },
            ),
        ];
        frame.render_widget(Paragraph::new(summary), rows[2]);
    } else {
        frame.render_widget(Paragraph::new(format!("Scanning recursively… {progress} entries\nHidden files included · symlinks never followed\nPress q to exit")).block(panel(" Scanning ")), rows[1]);
    }
    frame.render_widget(Paragraph::new("↑↓/jk select  Enter open  ← parent  Space mark  v queue  d Trash\no Finder  a size  r rescan  b order  x quarantine  e errors  ? help  q quit").style(Style::default().fg(Color::DarkGray)), rows[3]);
    if app.confirm {
        popup(
            frame,
            " Move to macOS Trash? ",
            format!(
                "{} marked items · {}\n\nThe queue behind this dialog lists every item.\n\ny: move to Trash    n / Esc: cancel\n\nItems stay in Trash until you empty it in Finder.",
                app.marked.len(),
                size(app.queued())
            ),
            9,
        );
    } else if app.help {
        popup(frame, " Controls ", "↑↓ / j k: select    PageUp/PageDown: jump\nEnter / → / l: open folder\n← / h / Backspace: parent    o: reveal in Finder\nSpace: mark/unmark (parent includes descendants)\nv: review queue    d: confirm move to Trash\na: apparent / allocated bytes    r: rescan current folder; keeps queue\nb: switch depth/breadth-first for next rescan\nx: toggle folder quarantine (breadth-first)\ne: warnings    q: quit    ?: this help\n\nSymlinks (@) are leaf entries. Hidden files are included.\nMoved totals are session estimates, not reclaimed space.\nPress any key to close.".into(), 16);
    } else if app.errors {
        let warnings = app.tree.as_ref().map(|t| &t.warnings);
        let body = warnings.map_or_else(
            || "No warnings".into(),
            |w| {
                if w.is_empty() {
                    "No warnings".into()
                } else {
                    let mut s = w
                        .iter()
                        .skip(app.warning_page * 10)
                        .take(10)
                        .map(|s| clean(s))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if w.len() > 10 {
                        s.push_str(&format!(
                            "\nPage {} / {} · ↑↓ to browse",
                            app.warning_page + 1,
                            w.len().div_ceil(10)
                        ));
                    }
                    s
                }
            },
        );
        popup(frame, " Warnings · ↑↓ pages · Esc closes ", body, 17);
    }
}
fn popup(frame: &mut Frame, title: &str, text: String, height: u16) {
    let a = frame.area();
    let w = a.width.saturating_sub(4).min(80);
    let h = a.height.saturating_sub(2).min(height);
    let rect = Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        rect,
    );
}
// Balanced binary partition: rectangles fill the area; split along the visually longer axis.
fn treemap(
    frame: &mut Frame,
    app: &App,
    entries: &[(usize, usize, u64)],
    rect: Rect,
    selected_id: Option<usize>,
) {
    if entries.is_empty() || rect.width == 0 || rect.height == 0 {
        return;
    }
    if entries.len() == 1 || rect.width < 5 || rect.height < 3 {
        let (id, rank, _) = entries[0];
        let tree = app.tree.as_ref().unwrap();
        let color = if app.marked(id) {
            Color::Red
        } else if app.quarantine.blocked(&tree.nodes[id].path) || tree.nodes[id].skipped {
            Color::DarkGray
        } else {
            COLORS[rank % COLORS.len()]
        };
        let selected = selected_id == Some(id);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if selected { Color::White } else { color }));
        let title = if entries.len() == 1 {
            label(&tree.nodes[id].path)
        } else {
            format!("{} smaller items", entries.len())
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{title}\n{}",
                size(entries.iter().map(|e| e.2).sum())
            ))
            .style(Style::default().fg(color))
            .block(block),
            rect,
        );
        return;
    }
    let total: u64 = entries.iter().map(|e| e.2).sum();
    let mut sum = entries[0].2;
    let mut split = 1;
    while split < entries.len() - 1 && sum < total / 2 {
        sum += entries[split].2;
        split += 1;
    }
    // A terminal cell is about twice as tall as it is wide.
    let horizontal = rect.width >= rect.height.saturating_mul(2);
    let extent = if horizontal { rect.width } else { rect.height };
    let first = ((extent as f64 * sum as f64 / total as f64).round() as u16).clamp(1, extent - 1);
    let (left, right) = if horizontal {
        (
            Rect::new(rect.x, rect.y, first, rect.height),
            Rect::new(rect.x + first, rect.y, rect.width - first, rect.height),
        )
    } else {
        (
            Rect::new(rect.x, rect.y, rect.width, first),
            Rect::new(rect.x, rect.y + first, rect.width, rect.height - first),
        )
    };
    treemap(frame, app, &entries[..split], left, selected_id);
    treemap(frame, app, &entries[split..], right, selected_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::{Arc, atomic::AtomicUsize};
    #[test]
    fn renders_treemap_queue_and_dialog_at_multiple_sizes() {
        let temp = tempfile::tempdir().unwrap();
        for i in 0..50 {
            std::fs::write(temp.path().join(format!("file-{i}")), vec![0; i * 13]).unwrap();
        }
        let mut app = App::new();
        app.tree = Some(crate::scan::scan(temp.path(), Arc::new(AtomicUsize::new(0))).unwrap());
        app.toggle(1);
        for (width, height) in [(120, 36), (80, 24), (10, 5), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| draw(f, &app, temp.path(), 0)).unwrap();
            app.confirm = true;
            terminal.draw(|f| draw(f, &app, temp.path(), 0)).unwrap();
            app.confirm = false;
            if width == 120 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(text.contains("Treemap"));
                assert!(text.contains("Queued:"));
            }
        }
    }
}
