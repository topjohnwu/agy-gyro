// SPDX-License-Identifier: MIT

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Instant;
use tracing_subscriber::registry::LookupSpan;

/// Maximum number of real-time log entries retained in the log ring buffer.
pub const MAX_LOG_ENTRIES: usize = 10_000;

/// A single real-time tracing log entry streamed by `GET /logs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp_secs: u64,
    pub level: String,
    pub target: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Incremental SSE event payload streamed by `GET /logs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LogStreamEvent {
    /// Full replacement of the buffered log list (sent on initial connect, reset, or lag resync).
    Snapshot { entries: Vec<LogEntry> },
    /// Incremental batch of newly appended log entries.
    Append { entries: Vec<LogEntry> },
}

/// Server-side cursor tracking a `GET /logs` SSE subscriber's position in the log buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogStreamCursor {
    generation: u64,
    last_id: u64,
    initialized: bool,
}

#[derive(Debug)]
struct LogBuffer {
    next_id: u64,
    generation: u64,
    evicted_through_id: u64,
    entries: VecDeque<LogEntry>,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self {
            next_id: 1,
            generation: 0,
            evicted_through_id: 0,
            entries: VecDeque::new(),
        }
    }
}

/// Thread-safe ring buffer and SSE change broadcaster for real-time gateway logs.
pub struct LogStore {
    started_at: Instant,
    buf: RwLock<LogBuffer>,
    change_tx: tokio::sync::watch::Sender<u64>,
}

impl LogStore {
    pub fn new(started_at: Instant) -> Self {
        let (change_tx, _) = tokio::sync::watch::channel(0u64);
        Self {
            started_at,
            buf: RwLock::new(LogBuffer::default()),
            change_tx,
        }
    }

    fn notify_change(&self) {
        self.change_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// Subscribes to live log notifications for `GET /logs` SSE streaming.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.change_tx.subscribe()
    }

    /// Registers this `LogStore` as a sink for real-time `tracing` log events.
    pub fn register_global(self: &Arc<Self>) {
        let mut list = global_log_stores()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(self));
    }

    /// Appends a real-time log entry associated with an optional `session_id` and notifies `GET /logs` subscribers.
    pub fn record(
        &self,
        level: &str,
        target: &str,
        session_id: Option<String>,
        message: impl Into<String>,
    ) {
        let timestamp_secs = self.started_at.elapsed().as_secs();
        {
            let mut buf = self.buf.write().unwrap_or_else(|e| e.into_inner());
            let log_id = buf.next_id;
            buf.next_id = buf.next_id.saturating_add(1);
            buf.entries.push_back(LogEntry {
                id: log_id,
                timestamp_secs,
                level: level.to_string(),
                target: target.to_string(),
                message: message.into(),
                session_id,
            });
            while buf.entries.len() > MAX_LOG_ENTRIES {
                if let Some(evicted) = buf.entries.pop_front() {
                    buf.evicted_through_id = evicted.id;
                }
            }
        }
        self.notify_change();
    }

    /// Returns a snapshot of all buffered log entries.
    pub fn snapshot(&self) -> Vec<LogEntry> {
        let buf = self.buf.read().unwrap_or_else(|e| e.into_inner());
        buf.entries.iter().cloned().collect()
    }

    /// Computes the next incremental [`LogStreamEvent`] for a subscriber at `cursor`,
    /// advancing `cursor` in place. Returns `None` if no new log changes have occurred.
    pub fn next_event(&self, cursor: &mut LogStreamCursor) -> Option<LogStreamEvent> {
        let buf = self.buf.read().unwrap_or_else(|e| e.into_inner());
        let latest_id = buf.entries.back().map_or(0, |e| e.id);

        if !cursor.initialized
            || buf.generation != cursor.generation
            || buf.evicted_through_id > cursor.last_id
        {
            cursor.initialized = true;
            cursor.generation = buf.generation;
            cursor.last_id = latest_id;
            return Some(LogStreamEvent::Snapshot {
                entries: buf.entries.iter().cloned().collect(),
            });
        }

        if latest_id <= cursor.last_id {
            return None;
        }

        let new_count = buf
            .entries
            .iter()
            .rev()
            .take_while(|e| e.id > cursor.last_id)
            .count();
        let start_idx = buf.entries.len().saturating_sub(new_count);
        let entries: Vec<LogEntry> = buf.entries.range(start_idx..).cloned().collect();
        cursor.last_id = latest_id;
        Some(LogStreamEvent::Append { entries })
    }

    /// Clears all buffered log entries and notifies subscribers to resync.
    pub fn clear(&self) {
        {
            let mut buf = self.buf.write().unwrap_or_else(|e| e.into_inner());
            buf.entries.clear();
            buf.next_id = 1;
            buf.generation = buf.generation.wrapping_add(1);
            buf.evicted_through_id = 0;
        }
        self.notify_change();
    }

    /// Removes all buffered logs associated with `session_id`, notifying subscribers if any were removed.
    pub fn remove_session(&self, session_id: &str) {
        let removed_any = {
            let mut buf = self.buf.write().unwrap_or_else(|e| e.into_inner());
            let before = buf.entries.len();
            buf.entries
                .retain(|l| l.session_id.as_deref() != Some(session_id));
            if buf.entries.len() != before {
                buf.generation = buf.generation.wrapping_add(1);
                buf.evicted_through_id = 0;
                true
            } else {
                false
            }
        };
        if removed_any {
            self.notify_change();
        }
    }
}

fn global_log_stores() -> &'static RwLock<Vec<Weak<LogStore>>> {
    static STORES: OnceLock<RwLock<Vec<Weak<LogStore>>>> = OnceLock::new();
    STORES.get_or_init(|| RwLock::new(Vec::new()))
}

#[derive(Clone, Debug)]
struct SpanSessionId(String);

#[derive(Default)]
struct SessionFieldVisitor {
    session_id: Option<String>,
}

impl tracing::field::Visit for SessionFieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "session_id" {
            let s = format!("{:?}", value).trim_matches('"').to_string();
            if !s.is_empty() {
                self.session_id = Some(s);
            }
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "session_id" && !value.is_empty() {
            self.session_id = Some(value.to_string());
        }
    }
}

#[derive(Default)]
struct LogEventVisitor {
    message: String,
    session_id: Option<String>,
    fields: Vec<String>,
}

impl tracing::field::Visit for LogEventVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{:?}", value);
        } else if field.name() == "session_id" {
            let s = format!("{:?}", value).trim_matches('"').to_string();
            if !s.is_empty() {
                self.session_id = Some(s);
            }
        } else {
            self.fields.push(format!("{}={:?}", field.name(), value));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else if field.name() == "session_id" {
            if !value.is_empty() {
                self.session_id = Some(value.to_string());
            }
        } else {
            self.fields.push(format!("{}={}", field.name(), value));
        }
    }
}

/// A `tracing_subscriber::Layer` that routes `agy_gyro` log events into active [`LogStore`] instances.
pub struct UsageLogLayer;

impl<S> tracing_subscriber::Layer<S> for UsageLogLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = SessionFieldVisitor::default();
        attrs.record(&mut visitor);
        if let Some(sid) = visitor.session_id
            && let Some(span) = ctx.span(id)
        {
            span.extensions_mut().insert(SpanSessionId(sid));
        }
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = SessionFieldVisitor::default();
        values.record(&mut visitor);
        if let Some(sid) = visitor.session_id
            && let Some(span) = ctx.span(id)
        {
            span.extensions_mut().insert(SpanSessionId(sid));
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        if !meta.target().starts_with("agy_gyro") {
            return;
        }

        let mut stores: Vec<Arc<LogStore>> = global_log_stores()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        if stores.is_empty() {
            return;
        }

        let mut visitor = LogEventVisitor::default();
        event.record(&mut visitor);

        let session_id = visitor.session_id.or_else(|| {
            ctx.event_scope(event).and_then(|scope| {
                for span in scope {
                    if let Some(ext) = span.extensions().get::<SpanSessionId>() {
                        return Some(ext.0.clone());
                    }
                }
                None
            })
        });

        let text = if visitor.fields.is_empty() {
            visitor.message
        } else if visitor.message.is_empty() {
            visitor.fields.join(" ")
        } else {
            format!("{} {}", visitor.message, visitor.fields.join(" "))
        };

        if !text.is_empty()
            && let Some(last) = stores.pop()
        {
            for store in stores {
                store.record(
                    meta.level().as_str(),
                    meta.target(),
                    session_id.clone(),
                    text.clone(),
                );
            }
            last.record(meta.level().as_str(), meta.target(), session_id, text);
        }
    }
}
