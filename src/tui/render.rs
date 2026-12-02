// SPDX-License-Identifier: MIT

use super::DashboardState;
use crate::logs::LogEntry;
use crate::session::short_session_id;
use crate::usage::ScopeUsageStats;
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};
use std::rc::Rc;
use std::time::Duration;

/// Formats an integer with thousands separators (e.g. `1234567` -> `"1,234,567"`).
pub fn format_number(n: u64) -> String {
    let s = n.to_string();
    let len = s.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, b) in s.bytes().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Formats a USD price value with appropriate precision.
pub fn format_usd(amount: f64) -> String {
    if amount == 0.0 {
        "$0.0000".to_string()
    } else if amount < 0.01 {
        format!("${:.6}", amount)
    } else if amount < 10.0 {
        format!("${:.4}", amount)
    } else {
        format!("${:.2}", amount)
    }
}

/// Formats seconds into `HH:MM:SS`.
pub fn format_duration_secs(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

pub(super) fn dashboard_chunks(area: Rect, state: &DashboardState) -> Rc<[Rect]> {
    let model_rows = state.active_stats().map_or(0, |s| s.models.len()).max(1) as u16;
    // 2 border rows + 1 header row + N model rows
    let models_table_height = model_rows.saturating_add(3);

    Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),                   // Header bar + Session tab bar
            Constraint::Length(6),                   // 4 Summary cards
            Constraint::Length(models_table_height), // Per-model breakdown table (sized to content)
            Constraint::Fill(1), // Real-time gateway logs (expands to remaining space)
            Constraint::Length(1), // Footer keybindings bar
        ])
        .split(area)
}

/// Renders the complete TUI dashboard frame from [`DashboardState`].
pub fn render_dashboard(frame: &mut Frame, state: &DashboardState) {
    let chunks = dashboard_chunks(frame.area(), state);

    render_header(frame, chunks[0], state);
    render_summary_cards(frame, chunks[1], state);
    render_models_table(frame, chunks[2], state);
    render_logs_panel(frame, chunks[3], state);
    render_footer(frame, chunks[4], state);
}

fn render_header(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let spinner_frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spinner = spinner_frames[(state.tick_count as usize) % spinner_frames.len()];

    let active_in_flight = state.active_stats().map_or(0, |s| s.active_requests);

    let (status_span, uptime_str, pricing_src, buffer_span, active_span) =
        match (&state.snapshot, state.connected) {
            (Some(snap), true) => {
                let active = if active_in_flight > 0 {
                    Span::styled(
                        format!(" {} {} in-flight ", spinner, active_in_flight),
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled(" idle ", Style::default().fg(Color::DarkGray))
                };
                let buffer = if snap.buffer_enabled {
                    Span::styled(
                        "ON",
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled("OFF", Style::default().fg(Color::DarkGray))
                };
                (
                    Span::styled(
                        " ● CONNECTED ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    format_duration_secs(snap.uptime_secs),
                    snap.pricing_source.as_str(),
                    buffer,
                    active,
                )
            }
            _ => (
                Span::styled(
                    " ○ DISCONNECTED ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                "--:--:--".to_string(),
                "n/a",
                Span::styled("n/a", Style::default().fg(Color::DarkGray)),
                Span::styled(" waiting ", Style::default().fg(Color::DarkGray)),
            ),
        };

    let header_line = Line::from(vec![
        Span::styled(
            " agy-gyro ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        status_span,
        Span::styled(" │ Endpoint: ", Style::default().fg(Color::DarkGray)),
        Span::styled(&state.endpoint_url, Style::default().fg(Color::White)),
        Span::styled(" │ Pricing: ", Style::default().fg(Color::DarkGray)),
        Span::styled(pricing_src, Style::default().fg(Color::Magenta)),
        Span::styled(" │ Buffer: ", Style::default().fg(Color::DarkGray)),
        buffer_span,
        Span::styled(" │ Uptime: ", Style::default().fg(Color::DarkGray)),
        Span::styled(uptime_str, Style::default().fg(Color::White)),
        Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
        active_span,
    ]);

    let mut session_spans = vec![Span::styled(
        " Sessions (Tab/←/→): ",
        Style::default().fg(Color::DarkGray),
    )];

    let all_selected = state.selected_session.is_none();
    let total_sessions = state
        .snapshot
        .as_ref()
        .map(|s| s.sessions.len())
        .unwrap_or(0);
    let all_cost = state
        .snapshot
        .as_ref()
        .map(|s| s.totals.total_cost_usd)
        .unwrap_or(0.0);
    let all_label = format!(
        " All Sessions ({}) · {} ",
        total_sessions,
        format_usd(all_cost)
    );
    session_spans.push(Span::styled(
        all_label,
        if all_selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        },
    ));

    for sess in state.ordered_sessions() {
        session_spans.push(Span::raw("  "));
        let is_selected = state.selected_session.as_deref() == Some(sess.id.as_str());
        let indicator = if sess.active_requests > 0 {
            spinner
        } else if sess.active {
            "●"
        } else {
            "○"
        };
        let suffix = if !sess.active {
            " [exited]".to_string()
        } else if let Some(pid) = sess.pid {
            format!(" ({})", pid)
        } else {
            String::new()
        };
        let tab_text = format!(
            " {} #{} {}{} · {} ",
            indicator,
            short_session_id(&sess.id),
            sess.label,
            suffix,
            format_usd(sess.totals.total_cost_usd)
        );
        let style = if is_selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if sess.active {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        session_spans.push(Span::styled(tab_text, style));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" Antigravity Enterprise Gateway — Live Token & Price Monitor ");

    let paragraph = Paragraph::new(vec![header_line, Line::from(session_spans)]).block(block);
    frame.render_widget(paragraph, area);
}

fn render_metric_card(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    border_color: Color,
    rows: [(&'static str, String, Style); 4],
) {
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|(label, value, style)| {
            Line::from(vec![
                Span::styled(label, Style::default().fg(Color::DarkGray)),
                Span::styled(value, style),
            ])
        })
        .collect();

    let card = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .title(title),
    );
    frame.render_widget(card, area);
}

fn render_summary_cards(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let cards = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
        ])
        .split(area);

    let default_stats = ScopeUsageStats::default();
    let stats = state.active_stats().unwrap_or(&default_stats);
    let totals = &stats.totals;

    let cache_hit_pct = if totals.input_tokens > 0 {
        (totals.cached_input_tokens as f64 / totals.input_tokens as f64) * 100.0
    } else {
        0.0
    };

    let think_pct = if totals.output_tokens > 0 {
        (totals.thoughts_tokens as f64 / totals.output_tokens as f64) * 100.0
    } else {
        0.0
    };

    let bold = |fg: Color| Style::default().fg(fg).add_modifier(Modifier::BOLD);
    let plain = |fg: Color| Style::default().fg(fg);

    render_metric_card(
        frame,
        cards[0],
        " Input Tokens ",
        Color::Blue,
        [
            (
                "Total Input: ",
                format_number(totals.input_tokens),
                bold(Color::White),
            ),
            (
                "Uncached:    ",
                format_number(totals.uncached_input_tokens),
                plain(Color::Cyan),
            ),
            (
                "Uncached $:  ",
                format_usd(totals.uncached_input_cost_usd),
                plain(Color::Yellow),
            ),
            (
                "Total In $:  ",
                format_usd(totals.input_cost_usd),
                bold(Color::Green),
            ),
        ],
    );

    render_metric_card(
        frame,
        cards[1],
        " Cached Input Tokens ",
        Color::Magenta,
        [
            (
                "Cached Tok:  ",
                format_number(totals.cached_input_tokens),
                bold(Color::Magenta),
            ),
            (
                "Cache Hit:   ",
                format!("{:.1}%", cache_hit_pct),
                plain(Color::Cyan),
            ),
            (
                "Cached $:    ",
                format_usd(totals.cached_input_cost_usd),
                plain(Color::Yellow),
            ),
            (
                "Cache Saved: ",
                format_usd(totals.cache_savings_usd),
                bold(Color::Green),
            ),
        ],
    );

    render_metric_card(
        frame,
        cards[2],
        " Output & Thinking Tokens ",
        Color::Yellow,
        [
            (
                "Output Tok:  ",
                format_number(totals.output_tokens),
                bold(Color::White),
            ),
            (
                "Candidates:  ",
                format_number(totals.candidates_tokens),
                plain(Color::Cyan),
            ),
            (
                "Thinking:    ",
                format!(
                    "{} ({:.0}%)",
                    format_number(totals.thoughts_tokens),
                    think_pct
                ),
                plain(Color::LightYellow),
            ),
            (
                "Output $:    ",
                format_usd(totals.output_cost_usd),
                bold(Color::Green),
            ),
        ],
    );

    render_metric_card(
        frame,
        cards[3],
        " Total Price & Reliability ",
        Color::Green,
        [
            (
                "Total Price: ",
                format_usd(totals.total_cost_usd),
                bold(Color::LightGreen),
            ),
            (
                "All Tokens:  ",
                format_number(totals.total_tokens),
                plain(Color::White),
            ),
            (
                "Requests:    ",
                format!(
                    "{} ok / {} err",
                    stats.successful_requests, stats.failed_requests
                ),
                plain(if stats.failed_requests > 0 {
                    Color::LightRed
                } else {
                    Color::Cyan
                }),
            ),
            (
                "Retries:     ",
                format_number(stats.total_retries),
                plain(if stats.total_retries > 0 {
                    Color::Yellow
                } else {
                    Color::DarkGray
                }),
            ),
        ],
    );
}

fn compute_table_widths<const N: usize>(
    content_widths: [usize; N],
    inner_width: usize,
    column_spacing: usize,
) -> [Constraint; N] {
    let mut widths = content_widths;
    let budget = inner_width.saturating_sub(N.saturating_sub(1) * column_spacing);
    let mut total: usize = widths.iter().sum();

    if total <= budget {
        let extra = budget - total;
        let flex_cols = N.saturating_sub(1);
        if let Some(per_col) = extra.checked_div(flex_cols) {
            let rem = extra % flex_cols;
            for (i, w) in widths.iter_mut().take(flex_cols).enumerate() {
                *w += per_col + usize::from(i < rem);
            }
        }
    } else {
        while total > budget {
            let Some((widest_idx, _)) = widths.iter().enumerate().max_by_key(|&(_, w)| w) else {
                break;
            };
            if widths[widest_idx] <= 1 {
                break;
            }
            widths[widest_idx] -= 1;
            total -= 1;
        }
    }

    widths.map(|w| Constraint::Length(w as u16))
}

fn render_models_table(frame: &mut Frame, area: Rect, state: &DashboardState) {
    const MODEL_TABLE_HEADERS: [&str; 11] = [
        "Model",
        "Reqs",
        "Input",
        "Uncached",
        "Cached (%)",
        "Out (Think)",
        "In $",
        "Cache $",
        "Out $",
        "Total $",
        "Rates ($/1M)",
    ];
    const COLUMN_SPACING: usize = 1;

    let mut col_widths = MODEL_TABLE_HEADERS.map(|h| Span::raw(h).width());
    let header_cells = MODEL_TABLE_HEADERS.into_iter().map(|h| {
        Cell::from(h).style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    });

    let header = Row::new(header_cells).height(1);
    let models = state.sorted_models();

    let rows: Vec<Row> = if models.is_empty() {
        let empty_row: [&str; 11] = [
            "No model requests recorded yet",
            "-",
            "0",
            "0",
            "0 (0.0%)",
            "0 (0)",
            "$0.0000",
            "$0.0000",
            "$0.0000",
            "$0.0000",
            "-",
        ];
        for (col, text) in empty_row.iter().enumerate() {
            col_widths[col] = col_widths[col].max(Span::raw(*text).width());
        }
        vec![Row::new(empty_row.into_iter().map(Cell::from))]
    } else {
        models
            .iter()
            .map(|m| {
                let t = &m.totals;
                let hit_pct = if t.input_tokens > 0 {
                    (t.cached_input_tokens as f64 / t.input_tokens as f64) * 100.0
                } else {
                    0.0
                };
                let req_str = if t.retries > 0 {
                    format!("{} ({}↻)", t.requests, t.retries)
                } else {
                    t.requests.to_string()
                };
                let rates_str = match &m.pricing {
                    Some(p) => format!(
                        "${:.2} / ${:.3} / ${:.2}",
                        p.input_per_1m, p.cached_per_1m, p.output_per_1m
                    ),
                    None => "n/a".to_string(),
                };
                let input_str = format_number(t.input_tokens);
                let uncached_str = format_number(t.uncached_input_tokens);
                let cached_str =
                    format!("{} ({:.0}%)", format_number(t.cached_input_tokens), hit_pct);
                let output_str = format!(
                    "{} ({})",
                    format_number(t.output_tokens),
                    format_number(t.thoughts_tokens)
                );
                let uncached_cost_str = format_usd(t.uncached_input_cost_usd);
                let cached_cost_str = format_usd(t.cached_input_cost_usd);
                let output_cost_str = format_usd(t.output_cost_usd);
                let total_cost_str = format_usd(t.total_cost_usd);

                let texts = [
                    m.model.as_str(),
                    req_str.as_str(),
                    input_str.as_str(),
                    uncached_str.as_str(),
                    cached_str.as_str(),
                    output_str.as_str(),
                    uncached_cost_str.as_str(),
                    cached_cost_str.as_str(),
                    output_cost_str.as_str(),
                    total_cost_str.as_str(),
                    rates_str.as_str(),
                ];
                for (col, text) in texts.iter().enumerate() {
                    col_widths[col] = col_widths[col].max(Span::raw(*text).width());
                }

                Row::new(vec![
                    Cell::from(m.model.as_str()).style(
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Cell::from(req_str),
                    Cell::from(input_str),
                    Cell::from(uncached_str),
                    Cell::from(cached_str).style(Style::default().fg(Color::Magenta)),
                    Cell::from(output_str),
                    Cell::from(uncached_cost_str),
                    Cell::from(cached_cost_str),
                    Cell::from(output_cost_str),
                    Cell::from(total_cost_str).style(
                        Style::default()
                            .fg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Cell::from(rates_str).style(Style::default().fg(Color::DarkGray)),
                ])
            })
            .collect()
    };

    let inner_width = area.width.saturating_sub(2) as usize;
    let widths = compute_table_widths(col_widths, inner_width, COLUMN_SPACING);

    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(COLUMN_SPACING as u16)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::White))
                .title(" Per-Model Token Usage & Price Breakdown "),
        );

    frame.render_widget(table, area);
}

fn wrap_text_to_width(text: &str, max_width: usize) -> Vec<String> {
    let width = max_width.max(1);
    let mut wrapped = Vec::new();

    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            wrapped.push(String::new());
            continue;
        }

        let chars: Vec<char> = raw_line.chars().collect();
        let mut start = 0;
        while start < chars.len() {
            let remaining = chars.len() - start;
            if remaining <= width {
                let chunk: String = chars[start..].iter().collect();
                wrapped.push(chunk);
                break;
            }

            let end_limit = start + width;
            let split_at = chars[start..end_limit]
                .iter()
                .rposition(|&c| c == ' ')
                .filter(|&rel_pos| rel_pos > 0)
                .map(|rel_pos| start + rel_pos);

            if let Some(space_idx) = split_at {
                let chunk: String = chars[start..space_idx].iter().collect();
                wrapped.push(chunk);
                start = space_idx + 1;
                while start < chars.len() && chars[start] == ' ' {
                    start += 1;
                }
            } else {
                let chunk: String = chars[start..end_limit].iter().collect();
                wrapped.push(chunk);
                start = end_limit;
            }
        }
    }

    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    wrapped
}

pub(super) fn format_wrapped_log_entry(entry: &LogEntry, inner_width: usize) -> Vec<Line<'static>> {
    let (level_str, level_style) = match entry.level.as_str() {
        "ERROR" => (
            "ERROR",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        "WARN" => (
            "WARN ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        "INFO" => ("INFO ", Style::default().fg(Color::Green)),
        "DEBUG" => ("DEBUG", Style::default().fg(Color::Cyan)),
        other => (other, Style::default().fg(Color::DarkGray)),
    };

    let ts_prefix = format!("[{}] ", format_duration_secs(entry.timestamp_secs));
    let lvl_prefix = format!("{} ", level_str);
    let prefix_width = ts_prefix.chars().count() + lvl_prefix.chars().count();
    let msg_width = inner_width.saturating_sub(prefix_width).max(12);

    let chunks = wrap_text_to_width(&entry.message, msg_width);
    let indent = if chunks.len() > 1 {
        " ".repeat(prefix_width)
    } else {
        String::new()
    };

    let mut lines = Vec::with_capacity(chunks.len());
    let mut iter = chunks.into_iter();
    if let Some(first_chunk) = iter.next() {
        lines.push(Line::from(vec![
            Span::styled(ts_prefix, Style::default().fg(Color::DarkGray)),
            Span::styled(lvl_prefix, level_style),
            Span::styled(first_chunk, Style::default().fg(Color::White)),
        ]));
    }
    for chunk in iter {
        lines.push(Line::from(vec![
            Span::raw(indent.clone()),
            Span::styled(chunk, Style::default().fg(Color::White)),
        ]));
    }
    lines
}

fn render_logs_panel(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let inner_width = area.width.saturating_sub(2) as usize;
    let visible_rows = area.height.saturating_sub(2) as usize;
    let (total_entries, effective_scroll, lines) =
        state.with_wrapped_logs_cache(inner_width, |cache| {
            let total_entries = cache.visible_entry_count;
            let total_visual = cache.lines.len();
            let max_scroll = total_visual.saturating_sub(visible_rows);
            let effective_scroll = state.log_scroll_from_bottom.min(max_scroll);
            let end_idx = total_visual.saturating_sub(effective_scroll);
            let start_idx = end_idx.saturating_sub(visible_rows);

            let lines: Vec<Line> = if cache.lines.is_empty() {
                vec![Line::from(Span::styled(
                    "Waiting for gateway logs...",
                    Style::default().fg(Color::DarkGray),
                ))]
            } else {
                cache
                    .lines
                    .range(start_idx..end_idx)
                    .map(|(_, _, line)| line.clone())
                    .collect()
            };
            (total_entries, effective_scroll, lines)
        });

    let title = if effective_scroll > 0 {
        format!(
            " Live Gateway Logs (paused -{} lines, ↑/↓/PgUp/PgDn to scroll) ",
            effective_scroll
        )
    } else {
        format!(
            " Live Gateway Logs ({} entries, ↑/↓/PgUp/PgDn to scroll) ",
            total_entries
        )
    };

    let paragraph = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Blue))
            .title(title),
    );

    frame.render_widget(paragraph, area);
}

fn render_footer(frame: &mut Frame, area: Rect, state: &DashboardState) {
    let reset_label = if state.selected_session.is_some() {
        " Reset Session  "
    } else {
        " Reset All  "
    };
    let buffer_enabled = state
        .snapshot
        .as_ref()
        .is_some_and(|snap| snap.buffer_enabled);
    let mut spans = vec![
        Span::styled(
            " q / Esc ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Quit  "),
        Span::styled(
            " Tab / ←/→ ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Switch Session  "),
        Span::styled(
            " r ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(reset_label),
        Span::styled(
            " b ",
            Style::default()
                .fg(Color::Black)
                .bg(if buffer_enabled {
                    Color::Yellow
                } else {
                    Color::White
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Toggle Buffer  "),
        Span::styled(
            " ↑/↓ / PgUp/PgDn ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" Scroll Logs  "),
    ];

    if let Some((ref msg, ts)) = state.status_message
        && ts.elapsed() < Duration::from_secs(4)
    {
        spans.push(Span::styled(
            format!("│ {} ", msg),
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));
    } else if let Some(ref err) = state.last_error {
        spans.push(Span::styled(
            format!("│ {} ", err),
            Style::default().fg(Color::Yellow),
        ));
    }

    let footer = Paragraph::new(Line::from(spans)).alignment(Alignment::Left);
    frame.render_widget(footer, area);
}
