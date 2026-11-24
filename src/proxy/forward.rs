// SPDX-License-Identifier: MIT

use super::ProxyState;
use crate::models::{
    extract_model_from_path, inject_thinking_level_if_missing, rewrite_proxy_request_path,
};
use crate::retry::{
    calculate_backoff, is_retriable_error, is_retriable_status, parse_in_stream_error,
    parse_retry_after,
};
use crate::session::{SessionMeta, extract_session_from_headers};
use crate::usage::{
    ActiveRequestGuard, RawUsageMetadata, StreamUsageExtractor, UsageTracker,
    extract_usage_from_chunks,
};
use axum::{
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderName, Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{Instrument, debug, error, info, info_span, warn};

fn is_hop_by_hop(header_name: &HeaderName) -> bool {
    matches!(
        header_name.as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn copy_forwarded_response_headers(src: &HeaderMap) -> HeaderMap {
    let mut dst = HeaderMap::new();
    for (name, val) in src {
        if !is_hop_by_hop(name) {
            dst.append(name.clone(), val.clone());
        }
    }
    dst
}

fn is_sse_request(path_and_query: &str, headers: &HeaderMap) -> bool {
    path_and_query.contains(":streamGenerateContent")
        || path_and_query.contains("alt=sse")
        || headers
            .get(axum::http::header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"))
}

fn status_to_gemini_status(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "INVALID_ARGUMENT",
        StatusCode::UNAUTHORIZED => "UNAUTHENTICATED",
        StatusCode::FORBIDDEN => "PERMISSION_DENIED",
        StatusCode::NOT_FOUND => "NOT_FOUND",
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => "DEADLINE_EXCEEDED",
        StatusCode::TOO_MANY_REQUESTS => "RESOURCE_EXHAUSTED",
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::BAD_GATEWAY => "UNAVAILABLE",
        _ => "INTERNAL",
    }
}

fn format_error_json_value(status: StatusCode, body_bytes: &[u8]) -> serde_json::Value {
    let text = String::from_utf8_lossy(body_bytes);
    let trimmed = text.trim();
    let json_candidate = trimmed
        .strip_prefix("data:")
        .map(str::trim)
        .unwrap_or(trimmed);

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_candidate) {
        if val.get("error").is_some() {
            return val;
        }
        if let Some(first) = val.as_array().and_then(|arr| arr.first())
            && first.get("error").is_some()
        {
            return first.clone();
        }
    }

    serde_json::json!({
        "error": {
            "code": status.as_u16(),
            "message": if trimmed.is_empty() { status.to_string() } else { trimmed.to_string() },
            "status": status_to_gemini_status(status),
        }
    })
}

fn format_sse_error_chunk(status: StatusCode, body_bytes: &[u8]) -> Bytes {
    let val = format_error_json_value(status, body_bytes);
    Bytes::from(format!("data: {}\n\n", val))
}

pub(super) fn format_json_error_chunk(status: StatusCode, body_bytes: &[u8]) -> Bytes {
    let val = format_error_json_value(status, body_bytes);
    Bytes::from(val.to_string())
}

type BoxByteStream =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

enum UpstreamBody {
    Buffered(Vec<Bytes>),
    Passthrough(BoxByteStream),
    Empty,
}

struct UpstreamOutcome {
    status: StatusCode,
    headers: HeaderMap,
    body: UpstreamBody,
}

impl UpstreamOutcome {
    fn bad_gateway(msg: String) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            headers: HeaderMap::new(),
            body: UpstreamBody::Buffered(vec![Bytes::from(msg)]),
        }
    }

    fn into_fast_response(self) -> Response {
        let body = match self.body {
            UpstreamBody::Buffered(chunks) => {
                let body_stream = futures_util::stream::iter(
                    chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
                );
                Body::from_stream(body_stream)
            }
            UpstreamBody::Passthrough(stream) => Body::from_stream(stream),
            UpstreamBody::Empty => Body::empty(),
        };

        let mut res = Response::new(body);
        *res.status_mut() = self.status;
        *res.headers_mut() = self.headers;
        res
    }

    async fn into_late_stream(self, is_sse: bool) -> BoxByteStream {
        if self.status.is_success() {
            match self.body {
                UpstreamBody::Buffered(chunks) => Box::pin(futures_util::stream::iter(
                    chunks.into_iter().map(Ok::<_, std::io::Error>),
                )),
                UpstreamBody::Passthrough(stream) => stream,
                UpstreamBody::Empty => Box::pin(futures_util::stream::empty()),
            }
        } else {
            let err_bytes = match self.body {
                UpstreamBody::Buffered(mut chunks) => {
                    if chunks.len() == 1 {
                        chunks.pop().unwrap()
                    } else {
                        let total_len: usize = chunks.iter().map(|c| c.len()).sum();
                        let mut buf = Vec::with_capacity(total_len);
                        for c in chunks {
                            buf.extend_from_slice(&c);
                        }
                        Bytes::from(buf)
                    }
                }
                UpstreamBody::Passthrough(mut stream) => {
                    let mut buf = Vec::new();
                    while let Some(Ok(c)) = stream.next().await {
                        buf.extend_from_slice(&c);
                    }
                    Bytes::from(buf)
                }
                UpstreamBody::Empty => Bytes::new(),
            };

            let formatted = if is_sse {
                format_sse_error_chunk(self.status, &err_bytes)
            } else {
                format_json_error_chunk(self.status, &err_bytes)
            };

            Box::pin(futures_util::stream::once(async move {
                Ok::<_, std::io::Error>(formatted)
            }))
        }
    }
}

fn format_endpoint(url: &reqwest::Url) -> String {
    match url.query() {
        Some(q) => format!("{}?{}", url.path(), q),
        None => url.path().to_string(),
    }
}

struct RequestContext {
    state: Arc<ProxyState>,
    method: Method,
    target_url: reqwest::Url,
    endpoint: String,
    headers: HeaderMap,
    body: Bytes,
    session: Option<SessionMeta>,
    session_prefix: String,
    model_from_path: Option<String>,
    req_start: Instant,
    active_guard: Option<ActiveRequestGuard>,
    buffer_enabled: bool,
}

enum AttemptOutcome {
    Ready(UpstreamOutcome),
    Retry(Duration),
}

impl RequestContext {
    #[allow(clippy::too_many_arguments)]
    fn new(
        state: Arc<ProxyState>,
        method: Method,
        target_url: reqwest::Url,
        endpoint: String,
        headers: HeaderMap,
        body: Bytes,
        session: Option<SessionMeta>,
        session_prefix: String,
        buffer_enabled: bool,
    ) -> Self {
        let req_start = Instant::now();
        let model_from_path = extract_model_from_path(target_url.path());
        let active_guard = model_from_path
            .as_ref()
            .map(|_| state.usage.begin_session_request(session.as_ref()));

        Self {
            state,
            method,
            target_url,
            endpoint,
            headers,
            body,
            session,
            session_prefix,
            model_from_path,
            req_start,
            active_guard,
            buffer_enabled,
        }
    }

    fn max_retries(&self) -> u32 {
        self.state.config.max_retries
    }

    fn calculate_retry_delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        calculate_backoff(
            attempt,
            Duration::from_millis(self.state.config.initial_delay_ms),
            Duration::from_millis(self.state.config.max_delay_ms),
            self.state.config.is_jitter_enabled(),
            retry_after,
        )
    }

    fn record_retry(&self) {
        if self.model_from_path.is_some() {
            self.state.usage.record_session_retry(self.session.as_ref());
        }
    }

    fn build_upstream_request(&self) -> reqwest::RequestBuilder {
        let mut req_builder = self
            .state
            .client
            .request(self.method.clone(), self.target_url.clone());

        // Forward headers, stripping hop-by-hop, accept-encoding (handled by reqwest gzip), and gateway Authorization header
        for (header_name, header_val) in &self.headers {
            if !is_hop_by_hop(header_name)
                && header_name != axum::http::header::ACCEPT_ENCODING
                && header_name != axum::http::header::AUTHORIZATION
                && header_name.as_str() != "x-goog-api-key"
            {
                req_builder = req_builder.header(header_name, header_val);
            }
        }

        req_builder
            .header("x-goog-api-key", self.state.config.api_key.trim())
            .body(self.body.clone())
    }

    fn finish_completed(
        &mut self,
        effective_model: Option<&str>,
        status: u16,
        attempt: u32,
        raw_usage: Option<&RawUsageMetadata>,
    ) {
        drop(self.active_guard.take());
        if let Some(ref req_model) = self.model_from_path {
            self.state.usage.record_session_completed_request(
                self.session.as_ref(),
                effective_model.unwrap_or(req_model),
                status,
                attempt,
                self.req_start.elapsed(),
                raw_usage,
            );
        }
    }

    fn fail_bad_gateway(&mut self, attempt: u32, msg: String) -> UpstreamOutcome {
        self.finish_completed(None, StatusCode::BAD_GATEWAY.as_u16(), attempt, None);
        UpstreamOutcome::bad_gateway(msg)
    }
}

async fn read_error_snippet(res: &mut reqwest::Response) -> String {
    let mut snippet = String::new();
    if let Ok(Some(chunk)) = res.chunk().await {
        let bytes = &chunk[..chunk.len().min(200)];
        snippet = String::from_utf8_lossy(bytes).trim().to_string();
        if chunk.len() > 200 {
            snippet.push_str("...");
        }
    }
    snippet
}

async fn collect_buffered_response(
    ctx: &mut RequestContext,
    status: StatusCode,
    res_headers: HeaderMap,
    upstream_res: reqwest::Response,
    is_sse: bool,
    attempt: u32,
) -> AttemptOutcome {
    let max_retries = ctx.max_retries();
    let mut stream = upstream_res.bytes_stream();
    let mut buffered_chunks: Vec<Bytes> = Vec::new();
    let mut total_buffered_bytes: usize = 0;
    let mut stream_error = None;
    let mut in_stream_err_details = None;
    let mut chunk_index = 0;

    while let Some(chunk_res) = stream.next().await {
        match chunk_res {
            Ok(chunk) => {
                if status.is_success()
                    && let Some((in_stream_status, err_msg)) =
                        parse_in_stream_error(&chunk).filter(|(s, _)| is_retriable_status(*s))
                {
                    in_stream_err_details = Some((chunk_index, in_stream_status, err_msg));
                    buffered_chunks.clear();
                    buffered_chunks.push(chunk);
                    break;
                }
                total_buffered_bytes += chunk.len();
                if is_sse {
                    debug!(
                        "{}Buffered SSE chunk #{} ({} bytes, {} bytes total) for {} {}",
                        ctx.session_prefix,
                        chunk_index + 1,
                        chunk.len(),
                        total_buffered_bytes,
                        ctx.method,
                        ctx.endpoint
                    );
                }
                buffered_chunks.push(chunk);
                chunk_index += 1;
            }
            Err(err) => {
                stream_error = Some((chunk_index, err));
                break;
            }
        }
    }

    if let Some((chunk_idx, in_stream_status, ref err_msg)) = in_stream_err_details {
        if attempt < max_retries {
            let delay = ctx.calculate_retry_delay(attempt, None);
            warn!(
                "{}Upstream returned in-stream retriable error {} ({}) at chunk #{} for {} {}. Retrying in {:?} (attempt {}/{})...",
                ctx.session_prefix,
                in_stream_status,
                err_msg,
                chunk_idx + 1,
                ctx.method,
                ctx.endpoint,
                delay,
                attempt + 1,
                max_retries
            );
            return AttemptOutcome::Retry(delay);
        }
        warn!(
            "{}Max retries ({}) reached for in-stream error {}. Forwarding buffered stream to client.",
            ctx.session_prefix, max_retries, in_stream_status
        );
    } else if let Some((chunk_idx, err)) = stream_error {
        if is_retriable_error(&err) && attempt < max_retries {
            let delay = ctx.calculate_retry_delay(attempt, None);
            warn!(
                "{}Upstream stream error at chunk #{} for {} {}: {}. Retrying in {:?} (attempt {}/{})...",
                ctx.session_prefix,
                chunk_idx + 1,
                ctx.method,
                ctx.endpoint,
                err,
                delay,
                attempt + 1,
                max_retries
            );
            return AttemptOutcome::Retry(delay);
        }
        error!(
            "{}Upstream error reading stream at chunk #{} for {} {}: {}",
            ctx.session_prefix,
            chunk_idx + 1,
            ctx.method,
            ctx.endpoint,
            err
        );
        return AttemptOutcome::Ready(ctx.fail_bad_gateway(
            attempt,
            format!("Bad Gateway: upstream stream read failed: {}", err),
        ));
    }

    let (raw_usage, resp_model) = if ctx.model_from_path.is_some() {
        extract_usage_from_chunks(&buffered_chunks)
    } else {
        (None, None)
    };
    let effective_status = if let Some((_, in_stream_status, _)) = in_stream_err_details {
        in_stream_status.as_u16()
    } else {
        status.as_u16()
    };
    ctx.finish_completed(
        resp_model.as_deref(),
        effective_status,
        attempt,
        raw_usage.as_ref(),
    );

    AttemptOutcome::Ready(UpstreamOutcome {
        status,
        headers: res_headers,
        body: UpstreamBody::Buffered(buffered_chunks),
    })
}

struct PassthroughStreamState {
    stream: BoxByteStream,
    extractor: StreamUsageExtractor,
    active_guard: Option<ActiveRequestGuard>,
    tracker: Arc<UsageTracker>,
    req_model: String,
    session: Option<SessionMeta>,
    session_prefix: String,
    method: Method,
    endpoint: String,
    req_start: Instant,
    retries_used: u32,
    effective_status: u16,
    chunk_idx: usize,
    is_sse: bool,
    span: tracing::Span,
}

impl PassthroughStreamState {
    fn record_completion(&mut self, final_status: u16) {
        if self.active_guard.take().is_some() {
            let raw_usage = self.extractor.finish();
            let effective_model = self
                .extractor
                .model_version
                .as_deref()
                .unwrap_or(&self.req_model);
            let _enter = self.span.enter();
            self.tracker.record_session_completed_request(
                self.session.as_ref(),
                effective_model,
                final_status,
                self.retries_used,
                self.req_start.elapsed(),
                raw_usage.as_ref(),
            );
        }
    }
}

impl Drop for PassthroughStreamState {
    fn drop(&mut self) {
        let final_status = self.effective_status;
        self.record_completion(final_status);
    }
}

fn wrap_usage_passthrough_stream(
    ctx: &mut RequestContext,
    full_stream: BoxByteStream,
    status: StatusCode,
    is_sse: bool,
    attempt: u32,
) -> BoxByteStream {
    let Some(req_model) = ctx.model_from_path.clone() else {
        return full_stream;
    };

    let st = PassthroughStreamState {
        stream: full_stream,
        extractor: StreamUsageExtractor::new(),
        active_guard: ctx.active_guard.take(),
        tracker: ctx.state.usage.clone(),
        req_model,
        session: ctx.session.clone(),
        session_prefix: ctx.session_prefix.clone(),
        method: ctx.method.clone(),
        endpoint: ctx.endpoint.clone(),
        req_start: ctx.req_start,
        retries_used: attempt,
        effective_status: status.as_u16(),
        chunk_idx: 0,
        is_sse,
        span: tracing::Span::current(),
    };

    Box::pin(futures_util::stream::unfold(st, |mut st| async move {
        match st.stream.next().await {
            Some(Ok(chunk)) => {
                st.chunk_idx += 1;
                if st.is_sse {
                    let _enter = st.span.enter();
                    debug!(
                        "{}Received SSE chunk #{} ({} bytes) for {} {}",
                        st.session_prefix,
                        st.chunk_idx,
                        chunk.len(),
                        st.method,
                        st.endpoint
                    );
                }
                if (200..300).contains(&st.effective_status)
                    && let Some((in_stream_status, _)) = parse_in_stream_error(&chunk)
                {
                    st.effective_status = in_stream_status.as_u16();
                }
                st.extractor.feed_chunk(&chunk);
                Some((Ok(chunk), st))
            }
            Some(Err(err)) => {
                st.record_completion(StatusCode::BAD_GATEWAY.as_u16());
                Some((Err(err), st))
            }
            None => {
                let final_status = st.effective_status;
                st.record_completion(final_status);
                None
            }
        }
    }))
}

async fn prepare_passthrough_response(
    ctx: &mut RequestContext,
    status: StatusCode,
    res_headers: HeaderMap,
    upstream_res: reqwest::Response,
    is_sse: bool,
    attempt: u32,
) -> AttemptOutcome {
    let max_retries = ctx.max_retries();
    let mut stream = upstream_res.bytes_stream();

    // Peek at the initial stream chunk to catch in-stream 503 / 429 errors early
    match stream.next().await {
        Some(Ok(first_chunk)) => {
            if status.is_success()
                && let Some((in_stream_status, err_msg)) =
                    parse_in_stream_error(&first_chunk).filter(|(s, _)| is_retriable_status(*s))
            {
                if attempt < max_retries {
                    let delay = ctx.calculate_retry_delay(attempt, None);
                    warn!(
                        "{}Upstream returned in-stream retriable error {} ({}) for {} {}. Retrying in {:?} (attempt {}/{})...",
                        ctx.session_prefix,
                        in_stream_status,
                        err_msg,
                        ctx.method,
                        ctx.endpoint,
                        delay,
                        attempt + 1,
                        max_retries
                    );
                    return AttemptOutcome::Retry(delay);
                }
                warn!(
                    "{}Max retries ({}) reached for in-stream error {}. Forwarding stream to client.",
                    ctx.session_prefix, max_retries, in_stream_status
                );
            }

            let full_stream: BoxByteStream = Box::pin(
                futures_util::stream::once(async move { Ok::<_, std::io::Error>(first_chunk) })
                    .chain(stream.map(|res| res.map_err(std::io::Error::other))),
            );
            let passthrough_stream =
                wrap_usage_passthrough_stream(ctx, full_stream, status, is_sse, attempt);

            AttemptOutcome::Ready(UpstreamOutcome {
                status,
                headers: res_headers,
                body: UpstreamBody::Passthrough(passthrough_stream),
            })
        }
        Some(Err(err)) => {
            if is_retriable_error(&err) && attempt < max_retries {
                let delay = ctx.calculate_retry_delay(attempt, None);
                warn!(
                    "{}Upstream stream error on initial chunk for {} {}: {}. Retrying in {:?} (attempt {}/{})...",
                    ctx.session_prefix,
                    ctx.method,
                    ctx.endpoint,
                    err,
                    delay,
                    attempt + 1,
                    max_retries
                );
                return AttemptOutcome::Retry(delay);
            }
            error!(
                "{}Upstream error reading initial stream chunk for {} {}: {}",
                ctx.session_prefix, ctx.method, ctx.endpoint, err
            );
            AttemptOutcome::Ready(ctx.fail_bad_gateway(
                attempt,
                format!("Bad Gateway: upstream stream read failed: {}", err),
            ))
        }
        None => {
            ctx.finish_completed(None, status.as_u16(), attempt, None);
            AttemptOutcome::Ready(UpstreamOutcome {
                status,
                headers: res_headers,
                body: UpstreamBody::Empty,
            })
        }
    }
}

async fn execute_single_attempt(ctx: &mut RequestContext, attempt: u32) -> AttemptOutcome {
    let max_retries = ctx.max_retries();
    debug!(
        "{}Forwarding request {} {} (attempt {}/{})",
        ctx.session_prefix, ctx.method, ctx.endpoint, attempt, max_retries
    );

    match ctx.build_upstream_request().send().await {
        Ok(mut upstream_res) => {
            let status = upstream_res.status();

            if is_retriable_status(status) {
                if attempt < max_retries {
                    let retry_after = upstream_res
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|val| val.to_str().ok())
                        .and_then(parse_retry_after);
                    let delay = ctx.calculate_retry_delay(attempt, retry_after);
                    let snippet = read_error_snippet(&mut upstream_res).await;

                    warn!(
                        "{}Upstream returned retriable status {} for {} {}. Retrying in {:?} (attempt {}/{}). Response: {}",
                        ctx.session_prefix,
                        status,
                        ctx.method,
                        ctx.endpoint,
                        delay,
                        attempt + 1,
                        max_retries,
                        snippet
                    );
                    return AttemptOutcome::Retry(delay);
                }
                warn!(
                    "{}Max retries ({}) reached for status {}. Forwarding upstream error to client.",
                    ctx.session_prefix, max_retries, status
                );
            } else if status.is_success() {
                if attempt > 0 {
                    info!(
                        "{}Request {} {} succeeded after {} retries (status {})",
                        ctx.session_prefix, ctx.method, ctx.endpoint, attempt, status
                    );
                } else {
                    debug!(
                        "{}Request {} {} succeeded (status {})",
                        ctx.session_prefix, ctx.method, ctx.endpoint, status
                    );
                }
            } else {
                debug!(
                    "{}Request {} {} returned non-retriable status {}",
                    ctx.session_prefix, ctx.method, ctx.endpoint, status
                );
            }

            let res_headers = copy_forwarded_response_headers(upstream_res.headers());
            let is_sse = is_sse_request(&ctx.endpoint, &ctx.headers)
                || res_headers
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.contains("text/event-stream"));

            if ctx.buffer_enabled {
                collect_buffered_response(ctx, status, res_headers, upstream_res, is_sse, attempt)
                    .await
            } else {
                prepare_passthrough_response(
                    ctx,
                    status,
                    res_headers,
                    upstream_res,
                    is_sse,
                    attempt,
                )
                .await
            }
        }
        Err(err) => {
            if is_retriable_error(&err) && attempt < max_retries {
                let delay = ctx.calculate_retry_delay(attempt, None);
                warn!(
                    "{}Upstream network error for {} {}: {}. Retrying in {:?} (attempt {}/{})...",
                    ctx.session_prefix,
                    ctx.method,
                    ctx.endpoint,
                    err,
                    delay,
                    attempt + 1,
                    max_retries
                );
                return AttemptOutcome::Retry(delay);
            }
            error!(
                "{}Upstream error for {} {}: {} (retries exhausted or non-retriable)",
                ctx.session_prefix, ctx.method, ctx.endpoint, err
            );
            AttemptOutcome::Ready(ctx.fail_bad_gateway(
                attempt,
                format!("Bad Gateway: upstream request failed: {}", err),
            ))
        }
    }
}

async fn execute_proxy_request(mut ctx: RequestContext) -> UpstreamOutcome {
    let mut attempt = 0;

    loop {
        match execute_single_attempt(&mut ctx, attempt).await {
            AttemptOutcome::Ready(outcome) => return outcome,
            AttemptOutcome::Retry(delay) => {
                ctx.record_retry();
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

enum KeepAlivePhase<F> {
    SendInitialHeartbeat {
        work_fut: F,
        interval: tokio::time::Interval,
    },
    Waiting {
        work_fut: F,
        interval: tokio::time::Interval,
    },
    Flushing {
        payload_stream: BoxByteStream,
    },
}

struct KeepAliveStreamState<F> {
    phase: KeepAlivePhase<F>,
    heartbeat: Bytes,
    is_sse: bool,
    method: Method,
    endpoint: String,
    session_prefix: String,
    span: tracing::Span,
}

pub async fn proxy_handler(
    State(state): State<Arc<ProxyState>>,
    method: Method,
    OriginalUri(original_uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw_path_and_query = original_uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let session = extract_session_from_headers(&headers);
    let session_prefix = session
        .as_ref()
        .map(SessionMeta::log_prefix)
        .unwrap_or_default();
    let session_id_str = session.as_ref().map(|s| s.id.as_str()).unwrap_or("");
    let req_span = info_span!("proxy_request", session_id = %session_id_str);

    let (target_url, body, rewritten_path_and_query, buffer_enabled) =
        match req_span.in_scope(|| {
            let rules = state.model_rules();
            let (rewritten_path_and_query, effort_from_path) =
                rewrite_proxy_request_path(raw_path_and_query, &rules, || state.gateway_models());
            let body = match effort_from_path {
                Some(effort) => inject_thinking_level_if_missing(body, effort),
                None => body,
            };

            let target_url_str = format!("{}{}", state.upstream_base, rewritten_path_and_query);
            let target_url = match reqwest::Url::parse(&target_url_str) {
                Ok(url) => url,
                Err(err) => {
                    error!(
                        "{}Failed to parse target URL {}: {}",
                        session_prefix, target_url_str, err
                    );
                    return Err(format!("Invalid target URL: {}", err));
                }
            };

            let buffer_enabled = state.is_buffer_enabled();
            Ok((target_url, body, rewritten_path_and_query, buffer_enabled))
        }) {
            Ok(parsed) => parsed,
            Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
        };

    let endpoint = format_endpoint(&target_url);

    if !buffer_enabled {
        let ctx = RequestContext::new(
            state,
            method,
            target_url,
            endpoint,
            headers,
            body,
            session,
            session_prefix,
            false,
        );
        let outcome = execute_proxy_request(ctx)
            .instrument(req_span.clone())
            .await;
        return outcome.into_fast_response();
    }

    let is_sse = is_sse_request(&rewritten_path_and_query, &headers);
    let keep_alive_interval = state.keep_alive_interval;
    let ctx = RequestContext::new(
        state,
        method.clone(),
        target_url,
        endpoint.clone(),
        headers,
        body,
        session,
        session_prefix.clone(),
        true,
    );

    let mut work_fut = Box::pin(execute_proxy_request(ctx).instrument(req_span.clone()));

    // Wait up to `keep_alive_interval` for the request (including buffering/retries) to finish
    // before committing HTTP 200 OK headers and starting keep-alive heartbeats.
    if let Ok(outcome) = tokio::time::timeout(keep_alive_interval, &mut work_fut).await {
        return outcome.into_fast_response();
    }

    req_span.in_scope(|| {
        debug!(
            "{}Request {} {} still in progress after {:?}; committing 200 OK headers and starting keep-alive stream",
            session_prefix, method, endpoint, keep_alive_interval
        );
    });

    let heartbeat = if is_sse {
        Bytes::from_static(b": keep-alive\n\n")
    } else {
        Bytes::from_static(b"\n")
    };

    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + keep_alive_interval,
        keep_alive_interval,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let keep_alive_state = KeepAliveStreamState {
        phase: KeepAlivePhase::SendInitialHeartbeat { work_fut, interval },
        heartbeat,
        is_sse,
        method,
        endpoint,
        session_prefix: session_prefix.clone(),
        span: req_span.clone(),
    };

    let keep_alive_stream = futures_util::stream::unfold(keep_alive_state, |mut st| async move {
        match st.phase {
            KeepAlivePhase::SendInitialHeartbeat { work_fut, interval } => {
                let hb = st.heartbeat.clone();
                st.phase = KeepAlivePhase::Waiting { work_fut, interval };
                Some((Ok::<Bytes, std::io::Error>(hb), st))
            }
            KeepAlivePhase::Waiting {
                mut work_fut,
                mut interval,
            } => {
                tokio::select! {
                    biased;
                    outcome = &mut work_fut => {
                        let mut payload_stream = outcome.into_late_stream(st.is_sse).await;
                        let item = payload_stream.next().await?;
                        st.phase = KeepAlivePhase::Flushing { payload_stream };
                        Some((item, st))
                    }
                    _ = interval.tick() => {
                        st.span.in_scope(|| {
                            debug!(
                                "{}Sending keep-alive heartbeat for in-flight request {} {}",
                                st.session_prefix, st.method, st.endpoint
                            );
                        });
                        let hb = st.heartbeat.clone();
                        st.phase = KeepAlivePhase::Waiting { work_fut, interval };
                        Some((Ok(hb), st))
                    }
                }
            }
            KeepAlivePhase::Flushing { mut payload_stream } => {
                let item = payload_stream.next().await?;
                st.phase = KeepAlivePhase::Flushing { payload_stream };
                Some((item, st))
            }
        }
    });

    let mut res_builder = Response::builder().status(StatusCode::OK);
    if is_sse {
        res_builder = res_builder
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
            .header(axum::http::header::CACHE_CONTROL, "no-cache");
    } else {
        res_builder = res_builder.header(axum::http::header::CONTENT_TYPE, "application/json");
    }

    match res_builder.body(Body::from_stream(keep_alive_stream)) {
        Ok(res) => res,
        Err(err) => {
            req_span.in_scope(|| {
                error!(
                    "{}Failed to build keep-alive proxy response: {}",
                    session_prefix, err
                );
            });
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build keep-alive proxy response: {}", err),
            )
                .into_response()
        }
    }
}
