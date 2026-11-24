// SPDX-License-Identifier: MIT

use crate::logs::{LogEntry, LogStreamEvent};
use crate::proxy::SetBufferRequest;
use crate::usage::UsageSnapshot;
use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::time::Duration;

/// Drains the first complete `\n`-terminated SSE `data:` JSON payload from `buf`,
/// preserving any remaining bytes for subsequent reads.
fn drain_sse_first_data_line(buf: &mut Vec<u8>) -> Option<String> {
    let mut start = 0;
    let mut result = None;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let nl = start + rel;
        let line = String::from_utf8_lossy(&buf[start..nl]);
        start = nl + 1;
        if let Some(data) = line
            .trim()
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            result = Some(data.to_owned());
            break;
        }
    }
    if start > 0 {
        buf.drain(..start);
    }
    result
}

/// Parses all complete `\n`-terminated SSE `data:` events in `buf`, invoking `on_item` for each
/// deserialized payload. Returns `false` if `on_item` requests termination.
fn process_sse_lines<T: DeserializeOwned>(
    buf: &mut Vec<u8>,
    mut on_item: impl FnMut(T) -> bool,
) -> bool {
    let mut start = 0;
    let mut keep_going = true;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let nl = start + rel;
        let line = String::from_utf8_lossy(&buf[start..nl]);
        start = nl + 1;
        if let Some(json_str) = line
            .trim()
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Ok(parsed) = serde_json::from_str::<T>(json_str)
            && !on_item(parsed)
        {
            keep_going = false;
            break;
        }
    }
    if start > 0 {
        buf.drain(..start);
    }
    keep_going
}

async fn fetch_sse_first_event<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, String> {
    let res = client
        .get(url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|e| format!("Connection error: {}", e))?;

    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }

    let mut stream = res.bytes_stream();
    let mut buf = Vec::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("SSE read error: {}", e))?;
        buf.extend_from_slice(&chunk);

        if let Some(json_str) = drain_sse_first_data_line(&mut buf) {
            return serde_json::from_str::<T>(&json_str)
                .map_err(|e| format!("Invalid SSE JSON payload: {}", e));
        }
    }

    Err("SSE stream closed before emitting an event".to_string())
}

/// Connects to the SSE `GET /usage` stream and reads the initial [`UsageSnapshot`] event.
pub async fn fetch_usage_snapshot(
    client: &reqwest::Client,
    endpoint_url: &str,
) -> Result<UsageSnapshot, String> {
    fetch_sse_first_event(client, endpoint_url).await
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum WireLogEvent {
    Event(LogStreamEvent),
    LegacySnapshot(Vec<LogEntry>),
}

impl From<WireLogEvent> for LogStreamEvent {
    fn from(wire: WireLogEvent) -> Self {
        match wire {
            WireLogEvent::Event(event) => event,
            WireLogEvent::LegacySnapshot(entries) => LogStreamEvent::Snapshot { entries },
        }
    }
}

/// Connects to the SSE `GET /logs` stream and reads the initial log snapshot event.
pub async fn fetch_logs_snapshot(
    client: &reqwest::Client,
    logs_url: &str,
) -> Result<Vec<LogEntry>, String> {
    let event: WireLogEvent = fetch_sse_first_event(client, logs_url).await?;
    let entries = match LogStreamEvent::from(event) {
        LogStreamEvent::Snapshot { entries } | LogStreamEvent::Append { entries } => entries,
    };
    Ok(entries)
}

/// Resets usage statistics on the target `agy-gyro` instance via `DELETE /usage`.
pub async fn reset_remote_usage(
    client: &reqwest::Client,
    endpoint_url: &str,
) -> Result<UsageSnapshot, String> {
    reset_remote_session_usage(client, endpoint_url, None).await
}

/// Resets usage statistics for all sessions (`None`) or a single session (`Some(session_id)`)
/// via `DELETE /usage` or `DELETE /usage?session=<id>`.
pub async fn reset_remote_session_usage(
    client: &reqwest::Client,
    endpoint_url: &str,
    session_id: Option<&str>,
) -> Result<UsageSnapshot, String> {
    let url = match session_id {
        Some(sid) => format!("{}?session={}", endpoint_url, sid),
        None => endpoint_url.to_string(),
    };
    let res = client
        .delete(&url)
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|e| format!("Reset failed: {}", e))?;

    if !res.status().is_success() {
        return Err(format!("Reset returned HTTP {}", res.status()));
    }

    res.json::<UsageSnapshot>()
        .await
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

/// Toggles (`None`) or sets (`Some(enabled)`) full SSE buffering on the running daemon via `POST /buffer`.
pub async fn toggle_remote_buffer(
    client: &reqwest::Client,
    buffer_url: &str,
    enabled: Option<bool>,
) -> Result<UsageSnapshot, String> {
    let res = client
        .post(buffer_url)
        .json(&SetBufferRequest { enabled })
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|e| format!("Buffer toggle failed: {}", e))?;

    if !res.status().is_success() {
        return Err(format!("Buffer toggle returned HTTP {}", res.status()));
    }

    res.json::<UsageSnapshot>()
        .await
        .map_err(|e| format!("Invalid JSON response: {}", e))
}

pub(super) enum SseUpdate {
    Snapshot(Box<UsageSnapshot>),
    LogEvent(LogStreamEvent),
    Disconnected(String),
}

fn spawn_sse_listener<T, F>(
    client: reqwest::Client,
    url: String,
    read_timeout: Duration,
    report_disconnect: bool,
    map_event: F,
    tx: tokio::sync::mpsc::UnboundedSender<SseUpdate>,
) -> tokio::task::JoinHandle<()>
where
    T: DeserializeOwned + Send + 'static,
    F: Fn(T) -> SseUpdate + Send + 'static,
{
    tokio::spawn(async move {
        let send_disconnect = |reason: String| {
            if report_disconnect {
                tx.send(SseUpdate::Disconnected(reason)).is_ok()
            } else {
                !tx.is_closed()
            }
        };

        loop {
            match client.get(&url).send().await {
                Ok(res) if res.status().is_success() => {
                    let mut stream = res.bytes_stream();
                    let mut buf = Vec::new();
                    let mut stream_err = "SSE stream closed".to_string();

                    loop {
                        match tokio::time::timeout(read_timeout, stream.next()).await {
                            Ok(Some(Ok(chunk))) => {
                                buf.extend_from_slice(&chunk);
                                if !process_sse_lines::<T>(&mut buf, |parsed| {
                                    tx.send(map_event(parsed)).is_ok()
                                }) {
                                    return;
                                }
                            }
                            Ok(Some(Err(e))) => {
                                stream_err = format!("SSE stream error: {}", e);
                                break;
                            }
                            Ok(None) => break,
                            Err(_) => {
                                stream_err = "SSE stream timed out".to_string();
                                break;
                            }
                        }
                    }

                    if !send_disconnect(stream_err) {
                        return;
                    }
                }
                Ok(res) => {
                    if !send_disconnect(format!("HTTP {}", res.status())) {
                        return;
                    }
                }
                Err(e) => {
                    if !send_disconnect(format!("Connection error: {}", e)) {
                        return;
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
}

pub(super) fn spawn_usage_sse_listener(
    client: reqwest::Client,
    usage_url: String,
    tx: tokio::sync::mpsc::UnboundedSender<SseUpdate>,
) -> tokio::task::JoinHandle<()> {
    spawn_sse_listener::<UsageSnapshot, _>(
        client,
        usage_url,
        Duration::from_secs(5),
        true,
        |snap| SseUpdate::Snapshot(Box::new(snap)),
        tx,
    )
}

pub(super) fn spawn_logs_sse_listener(
    client: reqwest::Client,
    logs_url: String,
    tx: tokio::sync::mpsc::UnboundedSender<SseUpdate>,
) -> tokio::task::JoinHandle<()> {
    spawn_sse_listener::<WireLogEvent, _>(
        client,
        logs_url,
        Duration::from_secs(30),
        false,
        |wire| SseUpdate::LogEvent(wire.into()),
        tx,
    )
}
