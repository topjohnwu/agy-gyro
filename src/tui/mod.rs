// SPDX-License-Identifier: MIT

mod client;
mod render;

use crate::config::Config;
use crate::logs::{LogEntry, LogStreamEvent, MAX_LOG_ENTRIES};
use crate::usage::{ModelUsageStats, ScopeUsageStats, SessionUsageStats, UsageSnapshot};
use client::{SseUpdate, spawn_logs_sse_listener, spawn_usage_sse_listener};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect, text::Line};
use render::{dashboard_chunks, format_wrapped_log_entry};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

pub use client::{
    fetch_logs_snapshot, fetch_usage_snapshot, reset_remote_session_usage, reset_remote_usage,
    toggle_remote_buffer,
};
pub use render::{format_duration_secs, format_number, format_usd, render_dashboard};

struct WrappedLogsCache {
    selected_session: Option<String>,
    inner_width: usize,
    log_count: usize,
    first_log_id: Option<u64>,
    last_log_id: Option<u64>,
    visible_entry_count: usize,
    lines: VecDeque<(u64, usize, Line<'static>)>,
}

/// State held by the TUI monitor dashboard.
pub struct DashboardState {
    pub endpoint_url: String,
    pub buffer_url: String,
    pub snapshot: Option<UsageSnapshot>,
    pub logs: VecDeque<LogEntry>,
    pub selected_session: Option<String>,
    pub connected: bool,
    pub last_error: Option<String>,
    pub status_message: Option<(String, Instant)>,
    pub log_scroll_from_bottom: usize,
    pub log_viewport_height: usize,
    pub log_viewport_width: usize,
    pub tick_count: u64,
    wrapped_logs_cache: RefCell<Option<WrappedLogsCache>>,
}

impl DashboardState {
    pub fn new(config: &Config) -> Self {
        let endpoint_url = config.usage_url();
        let buffer_url = config.buffer_url();
        Self {
            endpoint_url,
            buffer_url,
            snapshot: None,
            logs: VecDeque::new(),
            selected_session: None,
            connected: false,
            last_error: None,
            status_message: None,
            log_scroll_from_bottom: 0,
            log_viewport_height: 10,
            log_viewport_width: 120,
            tick_count: 0,
            wrapped_logs_cache: RefCell::new(None),
        }
    }

    pub fn apply_snapshot(&mut self, snapshot: UsageSnapshot) {
        if let Some(ref sid) = self.selected_session
            && !snapshot.sessions.iter().any(|s| &s.id == sid)
        {
            self.selected_session = None;
        }
        self.snapshot = Some(snapshot);
        self.connected = true;
        self.last_error = None;
    }

    /// Returns the currently selected [`SessionUsageStats`] if a specific session tab is active.
    pub fn active_session(&self) -> Option<&SessionUsageStats> {
        let sid = self.selected_session.as_deref()?;
        self.snapshot
            .as_ref()?
            .sessions
            .iter()
            .find(|s| s.id == sid)
    }

    /// Returns the [`ScopeUsageStats`] for the currently selected session tab, or global stats
    /// when `[All Sessions]` is active.
    pub fn active_stats(&self) -> Option<&ScopeUsageStats> {
        self.active_session()
            .map(|s| &s.stats)
            .or_else(|| self.snapshot.as_ref().map(|s| &s.stats))
    }

    /// Returns sessions in TUI tab order: active sessions first (most recently active leftmost),
    /// followed by exited sessions on the right.
    pub fn ordered_sessions(&self) -> Vec<&SessionUsageStats> {
        let Some(ref snap) = self.snapshot else {
            return Vec::new();
        };
        let mut sessions: Vec<&SessionUsageStats> = snap.sessions.iter().collect();
        sessions.sort_by_key(|s| !s.active);
        sessions
    }

    /// Switches to the next session tab (`[All Sessions]` -> most recent active -> ... -> exited -> `[All Sessions]`).
    pub fn select_next_session(&mut self) {
        let sessions = self.ordered_sessions();
        if sessions.is_empty() {
            self.selected_session = None;
            return;
        }
        let next = match self.selected_session.as_deref() {
            None => Some(sessions[0].id.clone()),
            Some(cur) => match sessions.iter().position(|s| s.id == cur) {
                Some(pos) if pos + 1 < sessions.len() => Some(sessions[pos + 1].id.clone()),
                _ => None,
            },
        };
        self.selected_session = next;
        self.log_scroll_from_bottom = 0;
    }

    /// Switches to the previous session tab (`[All Sessions]` <- most recent active <- ... <- exited).
    pub fn select_prev_session(&mut self) {
        let sessions = self.ordered_sessions();
        if sessions.is_empty() {
            self.selected_session = None;
            return;
        }
        let prev = match self.selected_session.as_deref() {
            None => sessions.last().map(|s| s.id.clone()),
            Some(cur) => match sessions.iter().position(|s| s.id == cur) {
                Some(pos) if pos > 0 => Some(sessions[pos - 1].id.clone()),
                _ => None,
            },
        };
        self.selected_session = prev;
        self.log_scroll_from_bottom = 0;
    }

    pub fn sorted_models(&self) -> Vec<&ModelUsageStats> {
        let Some(stats) = self.active_stats() else {
            return Vec::new();
        };
        let mut list: Vec<&ModelUsageStats> = stats.models.values().collect();
        list.sort_by(|a, b| {
            b.totals
                .total_cost_usd
                .partial_cmp(&a.totals.total_cost_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.totals.total_tokens.cmp(&a.totals.total_tokens))
                .then_with(|| a.model.cmp(&b.model))
        });
        list
    }

    fn matches_session(entry: &LogEntry, selected_session: Option<&str>) -> bool {
        match selected_session {
            Some(sid) => entry.session_id.as_deref() == Some(sid),
            None => true,
        }
    }

    fn ensure_wrapped_logs_cache(&self, inner_width: usize) {
        let first_id = self.logs.front().map(|l| l.id);
        let last_id = self.logs.back().map(|l| l.id);
        let log_count = self.logs.len();

        {
            let cache_ref = self.wrapped_logs_cache.borrow();
            if let Some(ref cache) = *cache_ref
                && cache.inner_width == inner_width
                && cache.log_count == log_count
                && cache.first_log_id == first_id
                && cache.last_log_id == last_id
                && cache.selected_session == self.selected_session
            {
                return;
            }
        }

        let mut lines = VecDeque::new();
        let mut visible_entry_count = 0usize;
        for entry in &self.logs {
            if Self::matches_session(entry, self.selected_session.as_deref()) {
                visible_entry_count += 1;
                for (sub_idx, line) in format_wrapped_log_entry(entry, inner_width)
                    .into_iter()
                    .enumerate()
                {
                    lines.push_back((entry.id, sub_idx, line));
                }
            }
        }

        *self.wrapped_logs_cache.borrow_mut() = Some(WrappedLogsCache {
            selected_session: self.selected_session.clone(),
            inner_width,
            log_count,
            first_log_id: first_id,
            last_log_id: last_id,
            visible_entry_count,
            lines,
        });
    }

    fn with_wrapped_logs_cache<R>(
        &self,
        inner_width: usize,
        f: impl FnOnce(&WrappedLogsCache) -> R,
    ) -> R {
        self.ensure_wrapped_logs_cache(inner_width);
        let cache_ref = self.wrapped_logs_cache.borrow();
        f(cache_ref.as_ref().expect("wrapped logs cache initialized"))
    }

    /// Returns all visible log entries pre-wrapped into visual terminal [`Line`]s for `inner_width`,
    /// tagged with `(entry_id, subline_index, line)`.
    pub fn visual_log_lines(&self, inner_width: usize) -> Vec<(u64, usize, Line<'static>)> {
        self.with_wrapped_logs_cache(inner_width, |cache| cache.lines.iter().cloned().collect())
    }

    /// Maximum number of visual lines the log panel can scroll up from the bottom
    /// while keeping the viewport full.
    pub fn max_log_scroll(&self) -> usize {
        self.with_wrapped_logs_cache(self.log_viewport_width, |cache| {
            cache
                .lines
                .len()
                .saturating_sub(self.log_viewport_height.max(1))
        })
    }

    pub fn update_viewport_size(&mut self, area: Rect) {
        let chunks = dashboard_chunks(area, self);
        self.log_viewport_height = chunks[3].height.saturating_sub(2) as usize;
        self.log_viewport_width = chunks[3].width.saturating_sub(2) as usize;
        let max_scroll = self.max_log_scroll();
        if self.log_scroll_from_bottom > max_scroll {
            self.log_scroll_from_bottom = max_scroll;
        }
    }

    pub fn scroll_logs_up(&mut self, lines: usize) {
        let max_scroll = self.max_log_scroll();
        self.log_scroll_from_bottom = (self.log_scroll_from_bottom + lines).min(max_scroll);
    }

    pub fn scroll_logs_down(&mut self, lines: usize) {
        let max_scroll = self.max_log_scroll();
        self.log_scroll_from_bottom = self
            .log_scroll_from_bottom
            .min(max_scroll)
            .saturating_sub(lines);
    }

    /// Applies an incremental [`LogStreamEvent`] received from `GET /logs`.
    pub fn apply_log_event(&mut self, event: LogStreamEvent) {
        match event {
            LogStreamEvent::Snapshot { entries } => self.set_logs(entries),
            LogStreamEvent::Append { entries } => self.append_logs(entries),
        }
    }

    /// Replaces the log buffer while keeping the viewport anchored on the same visual log line when paused.
    pub fn set_logs(&mut self, new_logs: Vec<LogEntry>) {
        let mut deque = VecDeque::from(new_logs);
        while deque.len() > MAX_LOG_ENTRIES {
            deque.pop_front();
        }

        if self.log_scroll_from_bottom > 0 {
            let width = self.log_viewport_width;
            let anchor = self.with_wrapped_logs_cache(width, |cache| {
                if cache.lines.is_empty() {
                    return None;
                }
                let max_prev_scroll = cache
                    .lines
                    .len()
                    .saturating_sub(self.log_viewport_height.max(1));
                let effective_prev_scroll = self.log_scroll_from_bottom.min(max_prev_scroll);
                let prev_end_idx = cache.lines.len().saturating_sub(effective_prev_scroll);
                if prev_end_idx > 0 {
                    cache
                        .lines
                        .get(prev_end_idx - 1)
                        .map(|&(id, sub, _)| (id, sub))
                } else {
                    None
                }
            });

            self.logs = deque;
            *self.wrapped_logs_cache.borrow_mut() = None;

            if let Some((anchor_id, anchor_sub)) = anchor {
                let (found_pos, new_len) = self.with_wrapped_logs_cache(width, |cache| {
                    let pos = cache
                        .lines
                        .iter()
                        .position(|(id, sub, _)| *id == anchor_id && *sub == anchor_sub);
                    (pos, cache.lines.len())
                });
                let max_scroll = new_len.saturating_sub(self.log_viewport_height.max(1));
                if let Some(pos) = found_pos {
                    let new_scroll = new_len.saturating_sub(pos + 1);
                    self.log_scroll_from_bottom = new_scroll.min(max_scroll);
                } else {
                    self.log_scroll_from_bottom = max_scroll;
                }
                return;
            }
        } else {
            self.logs = deque;
            *self.wrapped_logs_cache.borrow_mut() = None;
        }

        let max_scroll = self.max_log_scroll();
        if self.log_scroll_from_bottom > max_scroll {
            self.log_scroll_from_bottom = max_scroll;
        }
    }

    /// Incrementally appends newly received log entries, updating the wrapped-line cache in O(k)
    /// and preserving the viewport scroll anchor when paused.
    pub fn append_logs(&mut self, new_entries: Vec<LogEntry>) {
        if new_entries.is_empty() {
            return;
        }

        // When paused, warm the cache before mutating so we can shift the scroll offset in O(1).
        let prev_scroll = if self.log_scroll_from_bottom > 0 {
            let width = self.log_viewport_width;
            let old_max = self.with_wrapped_logs_cache(width, |cache| {
                cache
                    .lines
                    .len()
                    .saturating_sub(self.log_viewport_height.max(1))
            });
            Some(self.log_scroll_from_bottom.min(old_max))
        } else {
            None
        };

        let old_first_id = self.logs.front().map(|l| l.id);
        let old_last_id = self.logs.back().map(|l| l.id);
        let old_count = self.logs.len();

        let mut added_count = 0usize;
        for entry in new_entries {
            if self.logs.back().is_some_and(|last| entry.id <= last.id) {
                continue;
            }
            self.logs.push_back(entry);
            added_count += 1;
        }

        if added_count == 0 {
            return;
        }

        let mut max_evicted_id: Option<u64> = None;
        let mut evicted_old_count = 0usize;
        let mut evicted_visible_entries = 0usize;
        while self.logs.len() > MAX_LOG_ENTRIES {
            if let Some(evicted) = self.logs.pop_front() {
                max_evicted_id = Some(evicted.id);
                if evicted_old_count < old_count {
                    evicted_old_count += 1;
                    if Self::matches_session(&evicted, self.selected_session.as_deref()) {
                        evicted_visible_entries += 1;
                    }
                }
            }
        }

        let new_first_id = self.logs.front().map(|l| l.id);
        let new_last_id = self.logs.back().map(|l| l.id);
        let new_count = self.logs.len();

        let mut added_visual_lines = 0usize;
        let mut cache_updated = false;
        if let Some(ref mut cache) = *self.wrapped_logs_cache.borrow_mut()
            && cache.selected_session == self.selected_session
            && cache.log_count == old_count
            && cache.first_log_id == old_first_id
            && cache.last_log_id == old_last_id
        {
            if let Some(evicted_id) = max_evicted_id {
                while let Some(&(id, _, _)) = cache.lines.front() {
                    if id <= evicted_id {
                        cache.lines.pop_front();
                    } else {
                        break;
                    }
                }
                cache.visible_entry_count = cache
                    .visible_entry_count
                    .saturating_sub(evicted_visible_entries);
            }

            let tail_start = self.logs.len().saturating_sub(added_count);
            for entry in self.logs.range(tail_start..) {
                if Self::matches_session(entry, self.selected_session.as_deref()) {
                    cache.visible_entry_count += 1;
                    for (sub_idx, line) in format_wrapped_log_entry(entry, cache.inner_width)
                        .into_iter()
                        .enumerate()
                    {
                        cache.lines.push_back((entry.id, sub_idx, line));
                        added_visual_lines += 1;
                    }
                }
            }

            cache.log_count = new_count;
            cache.first_log_id = new_first_id;
            cache.last_log_id = new_last_id;
            cache_updated = true;
        }

        if !cache_updated {
            *self.wrapped_logs_cache.borrow_mut() = None;
        }

        if let Some(effective_prev_scroll) = prev_scroll {
            let max_scroll = self.max_log_scroll();
            self.log_scroll_from_bottom = effective_prev_scroll
                .saturating_add(added_visual_lines)
                .min(max_scroll);
        }
    }

    fn clear_logs_for_session(&mut self, session_id: Option<&str>) {
        if let Some(sid) = session_id {
            self.logs.retain(|l| l.session_id.as_deref() != Some(sid));
        } else {
            self.logs.clear();
        }
        *self.wrapped_logs_cache.borrow_mut() = None;
    }
}

struct TerminalRestoreGuard;

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

/// Runs the interactive live TUI usage and cost monitor dashboard over SSE.
pub async fn run_monitor(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let _ = crate::runner::restart_daemon_if_build_mismatch(&config).await;

    let sse_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .tcp_keepalive(Duration::from_secs(15))
        .build()?;
    let cmd_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;

    let mut state = DashboardState::new(&config);
    let logs_url = config.logs_url();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let usage_sse_handle =
        spawn_usage_sse_listener(sse_client.clone(), state.endpoint_url.clone(), tx.clone());
    let logs_sse_handle = spawn_logs_sse_listener(sse_client, logs_url, tx);

    enable_raw_mode()?;
    let _restore_guard = TerminalRestoreGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = run_monitor_loop(&mut terminal, &cmd_client, &mut state, rx).await;

    usage_sse_handle.abort();
    logs_sse_handle.abort();

    res
}

async fn run_monitor_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    cmd_client: &reqwest::Client,
    state: &mut DashboardState,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<SseUpdate>,
) -> Result<(), Box<dyn std::error::Error>> {
    let tick_rate = Duration::from_millis(100);

    loop {
        while let Ok(update) = rx.try_recv() {
            match update {
                SseUpdate::Snapshot(snapshot) => state.apply_snapshot(*snapshot),
                SseUpdate::LogEvent(event) => state.apply_log_event(event),
                SseUpdate::Disconnected(error) => {
                    state.connected = false;
                    state.last_error = Some(error);
                }
            }
        }

        terminal.draw(|frame| {
            state.update_viewport_size(frame.area());
            render_dashboard(frame, state);
        })?;

        if event::poll(tick_rate)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                    state.select_next_session();
                }
                KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                    state.select_prev_session();
                }
                KeyCode::Up | KeyCode::Char('k') => state.scroll_logs_up(1),
                KeyCode::Down | KeyCode::Char('j') => state.scroll_logs_down(1),
                KeyCode::PageUp | KeyCode::Char('[') => state.scroll_logs_up(5),
                KeyCode::PageDown | KeyCode::Char(']') => state.scroll_logs_down(5),
                KeyCode::Home | KeyCode::Char('g') => {
                    state.log_scroll_from_bottom = state.max_log_scroll();
                }
                KeyCode::End | KeyCode::Char('G') => {
                    state.log_scroll_from_bottom = 0;
                }
                KeyCode::Char('r') => {
                    let target_session = state.selected_session.clone();
                    match reset_remote_session_usage(
                        cmd_client,
                        &state.endpoint_url,
                        target_session.as_deref(),
                    )
                    .await
                    {
                        Ok(snap) => {
                            state.apply_snapshot(snap);
                            state.clear_logs_for_session(target_session.as_deref());
                            state.log_scroll_from_bottom = 0;
                            state.status_message =
                                Some(("Usage statistics reset.".to_string(), Instant::now()));
                        }
                        Err(err) => {
                            state.last_error = Some(err);
                        }
                    }
                }
                KeyCode::Char('b') => {
                    match toggle_remote_buffer(cmd_client, &state.buffer_url, None).await {
                        Ok(snap) => {
                            let enabled = snap.buffer_enabled;
                            state.apply_snapshot(snap);
                            state.status_message = Some((
                                format!(
                                    "Full SSE buffering {}.",
                                    if enabled { "enabled" } else { "disabled" }
                                ),
                                Instant::now(),
                            ));
                        }
                        Err(err) => {
                            state.last_error = Some(err);
                        }
                    }
                }
                _ => {}
            }
        }

        state.tick_count = state.tick_count.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::LogEntry;
    use crate::pricing::ModelPricing;
    use crate::usage::{ScopeUsageStats, TokenUsageTotals};
    use client::WireLogEvent;
    use ratatui::backend::TestBackend;
    use std::collections::BTreeMap;

    #[test]
    fn test_format_helpers() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1_234_567), "1,234,567");
        assert_eq!(format_usd(0.0), "$0.0000");
        assert_eq!(format_usd(0.1234), "$0.1234");
        assert_eq!(format_duration_secs(3661), "01:01:01");
    }

    #[test]
    fn test_render_dashboard_with_test_backend() {
        let mut state = DashboardState::new(&Config::default());
        state.connected = true;

        let mut models = BTreeMap::new();
        models.insert(
            "gemini-4-argon".to_string(),
            ModelUsageStats {
                model: "gemini-4-argon".to_string(),
                totals: TokenUsageTotals {
                    requests: 5,
                    retries: 1,
                    input_tokens: 150_000,
                    uncached_input_tokens: 30_000,
                    cached_input_tokens: 120_000,
                    output_tokens: 10_000,
                    candidates_tokens: 4_000,
                    thoughts_tokens: 6_000,
                    total_tokens: 160_000,
                    uncached_input_cost_usd: 0.06,
                    cached_input_cost_usd: 0.012,
                    input_cost_usd: 0.072,
                    output_cost_usd: 0.10,
                    total_cost_usd: 0.172,
                    cache_savings_usd: 0.228,
                },
                pricing: Some(ModelPricing::flat(2.0, 0.1, 10.0)),
            },
        );

        let totals = models["gemini-4-argon"].totals.clone();
        let scope_stats = ScopeUsageStats {
            active_requests: 1,
            total_requests: 5,
            successful_requests: 5,
            failed_requests: 0,
            total_retries: 1,
            totals,
            models,
        };
        state.snapshot = Some(UsageSnapshot {
            uptime_secs: 95,
            stats: scope_stats.clone(),
            pricing_source: "models.dev (live)".to_string(),
            buffer_enabled: false,
            sessions: vec![SessionUsageStats {
                id: "1".to_string(),
                label: "agy-gyro".to_string(),
                pid: Some(48210),
                active: true,
                stats: scope_stats,
            }],
        });
        state.logs = VecDeque::from(vec![LogEntry {
            id: 1,
            timestamp_secs: 90,
            level: "INFO".to_string(),
            target: "agy_gyro::proxy".to_string(),
            message: "Request #5 [gemini-4-argon] status=200".to_string(),
            session_id: Some("1".to_string()),
        }]);

        let backend = TestBackend::new(140, 38);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render_dashboard(frame, &state))
            .unwrap();

        let render_to_string = |term: &Terminal<TestBackend>| {
            let buffer = term.backend().buffer();
            let mut rendered = String::new();
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    rendered.push_str(buffer[(x, y)].symbol());
                }
                rendered.push('\n');
            }
            rendered
        };

        let rendered = render_to_string(&terminal);

        assert!(rendered.contains("CONNECTED"));
        assert!(rendered.contains("Buffer: OFF"));
        assert!(rendered.contains("Toggle Buffer"));
        assert!(rendered.contains("All Sessions (1)"));
        assert!(rendered.contains("#1 agy-gyro (48210)"));
        assert!(rendered.contains("gemini-4-argon"));
        assert!(rendered.contains("150,000"));
        assert!(rendered.contains("120,000 (80%)"));
        assert!(rendered.contains("10,000 (6,000)"));
        assert!(rendered.contains("$0.1720"));
        assert!(rendered.contains("$2.00 / $0.100 / $10.00"));
        assert!(rendered.contains("Rates ($/1M)"));
        assert!(!rendered.contains("Recent Requests Activity"));
        assert!(rendered.contains("Live Gateway Logs"));
        assert!(rendered.contains("Request #5 [gemini-4-argon] status=200"));

        // Verify Buffer: ON indicator when full buffering is enabled
        state.snapshot.as_mut().unwrap().buffer_enabled = true;
        terminal
            .draw(|frame| render_dashboard(frame, &state))
            .unwrap();
        let rendered_buffered = render_to_string(&terminal);
        assert!(rendered_buffered.contains("Buffer: ON"));

        // Verify session tab navigation
        state.select_next_session();
        assert_eq!(state.selected_session.as_deref(), Some("1"));
        state.select_next_session();
        assert_eq!(state.selected_session, None);
        state.select_prev_session();
        assert_eq!(state.selected_session.as_deref(), Some("1"));
    }

    #[test]
    fn test_log_scrolling_bounds_at_top_and_bottom() {
        let mut state = DashboardState::new(&Config::default());
        state.log_viewport_height = 5;

        // 1. Fewer logs than viewport height: scrolling up should stay at 0
        state.logs = (1..=3)
            .map(|id| LogEntry {
                id,
                timestamp_secs: id,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: format!("Log {}", id),
                session_id: None,
            })
            .collect();
        state.scroll_logs_up(1);
        assert_eq!(state.log_scroll_from_bottom, 0);

        // 2. More logs than viewport height (12 logs, viewport 5 -> max_scroll = 7)
        state.logs = (1..=12)
            .map(|id| LogEntry {
                id,
                timestamp_secs: id,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: format!("Log {}", id),
                session_id: None,
            })
            .collect();
        state.scroll_logs_up(100);
        assert_eq!(state.log_scroll_from_bottom, 7);

        // Scrolling down 1 line from the very top immediately moves to 6
        state.scroll_logs_down(1);
        assert_eq!(state.log_scroll_from_bottom, 6);

        // Paused viewport stays anchored on the same lines when new logs arrive via Snapshot
        let new_logs: Vec<LogEntry> = (1..=15)
            .map(|id| LogEntry {
                id,
                timestamp_secs: id,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: format!("Log {}", id),
                session_id: None,
            })
            .collect();
        state.set_logs(new_logs);
        assert_eq!(state.log_scroll_from_bottom, 9);

        // Paused viewport also stays anchored when new logs arrive incrementally via Append
        state.apply_log_event(LogStreamEvent::Append {
            entries: (16..=18)
                .map(|id| LogEntry {
                    id,
                    timestamp_secs: id,
                    level: "INFO".to_string(),
                    target: "agy_gyro".to_string(),
                    message: format!("Log {}", id),
                    session_id: None,
                })
                .collect(),
        });
        assert_eq!(state.logs.len(), 18);
        assert_eq!(state.log_scroll_from_bottom, 12);
    }

    #[test]
    fn test_incremental_append_cache_eviction_and_wire_compat() {
        // WireLogEvent supports both tagged LogStreamEvent and legacy bare Vec<LogEntry>
        let snapshot_json = serde_json::to_string(&LogStreamEvent::Snapshot {
            entries: vec![LogEntry {
                id: 1,
                timestamp_secs: 1,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: "hello".to_string(),
                session_id: None,
            }],
        })
        .unwrap();
        let parsed_snap: LogStreamEvent = serde_json::from_str::<WireLogEvent>(&snapshot_json)
            .unwrap()
            .into();
        assert!(matches!(parsed_snap, LogStreamEvent::Snapshot { entries } if entries.len() == 1));

        let append_json = serde_json::to_string(&LogStreamEvent::Append {
            entries: vec![LogEntry {
                id: 2,
                timestamp_secs: 2,
                level: "WARN".to_string(),
                target: "agy_gyro".to_string(),
                message: "world".to_string(),
                session_id: Some("s1".to_string()),
            }],
        })
        .unwrap();
        let parsed_append: LogStreamEvent = serde_json::from_str::<WireLogEvent>(&append_json)
            .unwrap()
            .into();
        assert!(matches!(parsed_append, LogStreamEvent::Append { entries } if entries.len() == 1));

        let legacy_json = serde_json::to_string(&vec![LogEntry {
            id: 9,
            timestamp_secs: 9,
            level: "INFO".to_string(),
            target: "agy_gyro".to_string(),
            message: "legacy".to_string(),
            session_id: None,
        }])
        .unwrap();
        let parsed_legacy: LogStreamEvent = serde_json::from_str::<WireLogEvent>(&legacy_json)
            .unwrap()
            .into();
        assert!(
            matches!(parsed_legacy, LogStreamEvent::Snapshot { entries } if entries[0].id == 9)
        );

        // Verify incremental cache matches a fresh rebuild across session filter + overflow eviction
        let mut state = DashboardState::new(&Config::default());
        state.log_viewport_height = 5;
        state.log_viewport_width = 80;
        state.selected_session = Some("s1".to_string());

        let initial: Vec<LogEntry> = (1..=(MAX_LOG_ENTRIES as u64))
            .map(|id| LogEntry {
                id,
                timestamp_secs: id,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: format!("Entry {}", id),
                session_id: Some(if id % 2 == 0 { "s1" } else { "s2" }.to_string()),
            })
            .collect();
        state.apply_log_event(LogStreamEvent::Snapshot { entries: initial });
        assert_eq!(state.logs.len(), MAX_LOG_ENTRIES);

        // Warm cache, then pause 10 lines up from bottom
        state.scroll_logs_up(10);
        assert_eq!(state.log_scroll_from_bottom, 10);

        // Append 4 entries (2 for s1, 2 for s2) + 1 duplicate ID that should be ignored
        let extra = vec![
            LogEntry {
                id: MAX_LOG_ENTRIES as u64,
                timestamp_secs: 0,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: "duplicate".to_string(),
                session_id: Some("s1".to_string()),
            },
            LogEntry {
                id: MAX_LOG_ENTRIES as u64 + 1,
                timestamp_secs: 1,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: "Extra 1".to_string(),
                session_id: Some("s2".to_string()),
            },
            LogEntry {
                id: MAX_LOG_ENTRIES as u64 + 2,
                timestamp_secs: 2,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: "Extra 2".to_string(),
                session_id: Some("s1".to_string()),
            },
            LogEntry {
                id: MAX_LOG_ENTRIES as u64 + 3,
                timestamp_secs: 3,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: "Extra 3".to_string(),
                session_id: Some("s2".to_string()),
            },
            LogEntry {
                id: MAX_LOG_ENTRIES as u64 + 4,
                timestamp_secs: 4,
                level: "INFO".to_string(),
                target: "agy_gyro".to_string(),
                message: "Extra 4".to_string(),
                session_id: Some("s1".to_string()),
            },
        ];
        state.apply_log_event(LogStreamEvent::Append { entries: extra });

        assert_eq!(state.logs.len(), MAX_LOG_ENTRIES);
        assert_eq!(state.logs.front().unwrap().id, 5);
        assert_eq!(state.logs.back().unwrap().id, MAX_LOG_ENTRIES as u64 + 4);
        // 2 new s1 entries were added at bottom -> paused scroll shifts from 10 to 12
        assert_eq!(state.log_scroll_from_bottom, 12);

        // Incremental cache must match a cold rebuild identically
        let cached_lines = state.visual_log_lines(80);
        let cached_visible_count = state.with_wrapped_logs_cache(80, |c| c.visible_entry_count);
        *state.wrapped_logs_cache.borrow_mut() = None;
        let rebuilt_lines = state.visual_log_lines(80);
        let rebuilt_visible_count = state.with_wrapped_logs_cache(80, |c| c.visible_entry_count);

        assert_eq!(cached_visible_count, rebuilt_visible_count);
        assert_eq!(cached_visible_count, MAX_LOG_ENTRIES / 2);
        assert_eq!(cached_lines.len(), rebuilt_lines.len());
        assert_eq!(
            cached_lines.first().unwrap().0,
            rebuilt_lines.first().unwrap().0
        );
        assert_eq!(
            cached_lines.last().unwrap().0,
            rebuilt_lines.last().unwrap().0
        );
    }

    #[test]
    fn test_log_soft_wrapping_and_hanging_indent() {
        let entry = LogEntry {
            id: 1,
            timestamp_secs: 5,
            level: "INFO".to_string(),
            target: "agy_gyro".to_string(),
            message: "First segment of a long message that wraps onto a second visual row\nExplicit newline row".to_string(),
            session_id: None,
        };

        // Prefix "[00:00:05] INFO  " is 17 columns; width 52 leaves 35 columns for message text
        let wrapped = format_wrapped_log_entry(&entry, 52);
        assert!(wrapped.len() >= 3);

        let first_text: String = wrapped[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(first_text.starts_with("[00:00:05] INFO  First segment"));

        // Continuation lines have 17-space hanging indent
        let second_text: String = wrapped[1]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(second_text.starts_with(&" ".repeat(17)));

        let last_text: String = wrapped
            .last()
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(last_text, format!("{}Explicit newline row", " ".repeat(17)));
    }

    #[test]
    fn test_session_tab_ordering_and_navigation() {
        let mut state = DashboardState::new(&Config::default());
        state.connected = true;
        state.snapshot = Some(UsageSnapshot {
            uptime_secs: 42,
            stats: ScopeUsageStats::default(),
            pricing_source: "test".to_string(),
            buffer_enabled: false,
            // Deliberately place an exited session ahead of active sessions to verify TUI ordering
            sessions: vec![
                SessionUsageStats {
                    id: "dead-1".to_string(),
                    label: "old-proj".to_string(),
                    pid: None,
                    active: false,
                    stats: ScopeUsageStats::default(),
                },
                SessionUsageStats {
                    id: "a1-new".to_string(),
                    label: "recent-proj".to_string(),
                    pid: Some(200),
                    active: true,
                    stats: ScopeUsageStats::default(),
                },
                SessionUsageStats {
                    id: "a2-old".to_string(),
                    label: "earlier-proj".to_string(),
                    pid: Some(100),
                    active: true,
                    stats: ScopeUsageStats::default(),
                },
            ],
        });

        let backend = TestBackend::new(160, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render_dashboard(frame, &state))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let mut rendered = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                rendered.push_str(buffer[(x, y)].symbol());
            }
            rendered.push('\n');
        }

        // Layout: [All Sessions]  [most recent active]  [older active]  [exited]
        let all_pos = rendered.find("All Sessions (3)").unwrap();
        let recent_pos = rendered.find("#a1 recent-proj").unwrap();
        let earlier_pos = rendered.find("#a2 earlier-proj").unwrap();
        let dead_pos = rendered.find("#dead old-proj [exited]").unwrap();
        assert!(all_pos < recent_pos);
        assert!(recent_pos < earlier_pos);
        assert!(earlier_pos < dead_pos);

        // Forward Tab / → navigation follows exact left-to-right visual tab order
        assert_eq!(state.selected_session, None);
        state.select_next_session();
        assert_eq!(state.selected_session.as_deref(), Some("a1-new"));
        state.select_next_session();
        assert_eq!(state.selected_session.as_deref(), Some("a2-old"));
        state.select_next_session();
        assert_eq!(state.selected_session.as_deref(), Some("dead-1"));
        state.select_next_session();
        assert_eq!(state.selected_session, None);

        // Backward Shift+Tab / ← navigation follows reverse visual tab order
        state.select_prev_session();
        assert_eq!(state.selected_session.as_deref(), Some("dead-1"));
        state.select_prev_session();
        assert_eq!(state.selected_session.as_deref(), Some("a2-old"));
        state.select_prev_session();
        assert_eq!(state.selected_session.as_deref(), Some("a1-new"));
        state.select_prev_session();
        assert_eq!(state.selected_session, None);
    }
}
