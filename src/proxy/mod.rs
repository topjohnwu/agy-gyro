// SPDX-License-Identifier: MIT

mod forward;

use crate::config::Config;
use crate::logs::{LogStreamCursor, UsageLogLayer};
use crate::models::{
    DEFAULT_MODEL_RULES_URL, GatewayModelEntry, ModelRules, build_gateway_models,
    fetch_upstream_gemini_models, try_fetch_model_rules,
};
use crate::pricing::{DEFAULT_PRICING_URL, PricingTable, try_fetch_model_pricing};
use crate::usage::{UsageSnapshot, UsageTracker};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{any, get, post},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tracing::{debug, info};

pub use forward::proxy_handler;

/// Default interval before committing early 200 OK headers and between keep-alive heartbeats
/// when full SSE buffering is enabled.
/// Set to 15 seconds to stay well below agy's 60-second ResponseHeaderTimeout.
pub const DEFAULT_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

struct ModelCatalog {
    rules: Arc<ModelRules>,
    models: Arc<[GatewayModelEntry]>,
    last_error: Option<String>,
}

pub struct ProxyState {
    pub config: Config,
    pub client: reqwest::Client,
    pub upstream_base: String,
    pub pricing_url: String,
    pub model_rules_url: String,
    pub keep_alive_interval: Duration,
    pub build_id: String,
    pub usage: Arc<UsageTracker>,
    catalog: RwLock<ModelCatalog>,
    refresh_in_flight: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
}

struct RefreshInFlightGuard {
    state: Arc<ProxyState>,
    tx: tokio::sync::watch::Sender<bool>,
}

impl Drop for RefreshInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self
            .state
            .refresh_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
        drop(guard);
        let _ = self.tx.send(true);
    }
}

impl ProxyState {
    pub fn new(config: Config, client: reqwest::Client) -> Self {
        use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

        let _ = tracing_subscriber::registry()
            .with(EnvFilter::new("info,agy_gyro=debug"))
            .with(UsageLogLayer)
            .try_init();

        let upstream_base = config.upstream.trim_end_matches('/').to_string();
        let usage = Arc::new(UsageTracker::default());
        usage.init_buffer_enabled(config.is_buffer_enabled());
        usage.register_global_logger();
        usage.spawn_process_monitor();
        let (shutdown_tx, _) = tokio::sync::watch::channel(false);
        Self {
            config,
            client,
            upstream_base,
            pricing_url: DEFAULT_PRICING_URL.to_string(),
            model_rules_url: DEFAULT_MODEL_RULES_URL.to_string(),
            keep_alive_interval: DEFAULT_KEEP_ALIVE_INTERVAL,
            build_id: crate::BUILD_ID.to_string(),
            usage,
            catalog: RwLock::new(ModelCatalog {
                rules: Arc::new(ModelRules::bundled().clone()),
                models: Arc::from([]),
                last_error: None,
            }),
            refresh_in_flight: Mutex::new(None),
            shutdown_tx,
        }
    }

    pub fn with_keep_alive_interval(mut self, interval: Duration) -> Self {
        self.keep_alive_interval = interval;
        self
    }

    pub fn with_pricing(self, pricing: PricingTable) -> Self {
        self.usage.set_pricing(pricing);
        self
    }

    pub fn with_pricing_url(mut self, pricing_url: impl Into<String>) -> Self {
        self.pricing_url = pricing_url.into();
        self
    }

    pub fn with_model_rules_url(mut self, model_rules_url: impl Into<String>) -> Self {
        self.model_rules_url = model_rules_url.into();
        self
    }

    pub fn model_rules(&self) -> Arc<ModelRules> {
        Arc::clone(&self.catalog.read().unwrap_or_else(|e| e.into_inner()).rules)
    }

    pub fn is_buffer_enabled(&self) -> bool {
        self.usage.is_buffer_enabled()
    }

    pub fn set_gateway_models(&self, models: Vec<GatewayModelEntry>) {
        let non_empty = !models.is_empty();
        let mut catalog = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        catalog.models = Arc::from(models);
        if non_empty {
            catalog.last_error = None;
        }
    }

    pub fn gateway_models(&self) -> Arc<[GatewayModelEntry]> {
        Arc::clone(
            &self
                .catalog
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .models,
        )
    }

    pub fn last_model_fetch_error(&self) -> Option<String> {
        self.catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .last_error
            .clone()
    }

    async fn perform_catalog_and_pricing_refresh(&self) {
        let (upstream_res, rules_opt, pricing_opt) = tokio::join!(
            fetch_upstream_gemini_models(&self.client, &self.config),
            try_fetch_model_rules(&self.client, &self.model_rules_url),
            try_fetch_model_pricing(&self.client, &self.pricing_url),
        );

        let current_rules = self.model_rules();
        let updated_rules = rules_opt
            .filter(|fetched| {
                if fetched.version > current_rules.version {
                    info!(
                        "Updated model discovery rules to v{} from {} (previous v{})",
                        fetched.version, self.model_rules_url, current_rules.version
                    );
                    true
                } else {
                    debug!(
                        "Keeping model discovery rules v{} (fetched v{} from {})",
                        current_rules.version, fetched.version, self.model_rules_url
                    );
                    false
                }
            })
            .map(Arc::new);
        let effective_rules = updated_rules.as_ref().unwrap_or(&current_rules);
        let models_res =
            upstream_res.and_then(|all_models| build_gateway_models(&all_models, effective_rules));

        {
            let mut catalog = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            if let Some(new_rules) = updated_rules {
                catalog.rules = new_rules;
            }
            match models_res {
                Ok(models) => {
                    catalog.models = Arc::from(models);
                    catalog.last_error = None;
                }
                Err(err) => {
                    catalog.last_error = Some(err);
                }
            }
        }

        if let Some(pricing) = pricing_opt {
            self.usage.set_pricing(pricing);
        }
    }

    fn start_or_join_refresh(self: &Arc<Self>) -> tokio::sync::watch::Receiver<bool> {
        let mut guard = self
            .refresh_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing_rx) = guard.as_ref() {
            return existing_rx.clone();
        }

        let (tx, rx) = tokio::sync::watch::channel(false);
        *guard = Some(rx.clone());
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = RefreshInFlightGuard {
                state: Arc::clone(&state),
                tx,
            };
            state.perform_catalog_and_pricing_refresh().await;
        });
        rx
    }

    /// Starts a background refresh of the model catalog and live pricing table if one is not
    /// already in flight.
    pub fn spawn_refresh_catalog_and_pricing(self: &Arc<Self>) {
        let _ = self.start_or_join_refresh();
    }

    /// Refreshes the upstream model catalog (when an API key is configured) and live pricing table.
    /// If a refresh is already in flight, awaits that in-flight refresh instead of issuing
    /// duplicate concurrent upstream requests.
    pub async fn refresh_catalog_and_pricing(self: &Arc<Self>) {
        let mut rx = self.start_or_join_refresh();
        let _ = rx.wait_for(|&done| done).await;
    }

    /// Awaits any currently in-flight model catalog and pricing refresh without starting a new one.
    pub async fn wait_for_in_flight_refresh(&self) {
        let maybe_rx = self
            .refresh_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(mut rx) = maybe_rx {
            let _ = rx.wait_for(|&done| done).await;
        }
    }

    pub fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn trigger_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Builds a tuned reqwest HTTP client from the proxy configuration.
pub fn build_http_client(config: &Config) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(config.request_timeout_secs))
        .pool_max_idle_per_host(32)
        .tcp_keepalive(Duration::from_secs(60))
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_while_idle(true)
        .tcp_nodelay(true)
        .build()
}

async fn usage_handler(
    State(state): State<Arc<ProxyState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let tracker = state.usage.clone();
    let rx = tracker.subscribe();
    let shutdown_rx = state.subscribe_shutdown();
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let stream = futures_util::stream::unfold(
        (tracker, rx, shutdown_rx, ticker, true),
        |(tracker, mut rx, mut shutdown_rx, mut ticker, is_first)| async move {
            if *shutdown_rx.borrow() {
                return None;
            }
            if !is_first {
                tokio::select! {
                    res = rx.changed() => {
                        if res.is_err() {
                            return None;
                        }
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            return None;
                        }
                    }
                    _ = ticker.tick() => {}
                }
            }
            let _ = rx.borrow_and_update();
            let snap = tracker.snapshot();
            let json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
            Some((
                Ok(Event::default().data(json)),
                (tracker, rx, shutdown_rx, ticker, false),
            ))
        },
    );

    Sse::new(stream)
}

#[derive(Debug, Default, Deserialize)]
struct ResetUsageQuery {
    session: Option<String>,
}

async fn reset_usage_handler(
    State(state): State<Arc<ProxyState>>,
    Query(query): Query<ResetUsageQuery>,
) -> Json<UsageSnapshot> {
    if let Some(ref session_id) = query.session {
        state.usage.reset_session(session_id);
    } else {
        state.usage.reset();
    }
    Json(state.usage.snapshot())
}

/// Optional request payload for `POST /buffer` to explicitly enable/disable or toggle buffering.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SetBufferRequest {
    pub enabled: Option<bool>,
}

async fn toggle_buffer_handler(
    State(state): State<Arc<ProxyState>>,
    body: Bytes,
) -> Result<Json<UsageSnapshot>, (StatusCode, String)> {
    let desired = if body.is_empty() {
        None
    } else {
        let req = serde_json::from_slice::<SetBufferRequest>(&body)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid JSON body: {}", e)))?;
        req.enabled
    };

    match desired {
        Some(enabled) => {
            state.usage.set_buffer_enabled(enabled);
        }
        None => {
            state.usage.toggle_buffer_enabled();
        }
    }

    Ok(Json(state.usage.snapshot()))
}

/// Optional query parameters for `GET /sessions`.
#[derive(Debug, Default, Deserialize)]
struct DaemonStatusQuery {
    refresh: Option<String>,
}

impl DaemonStatusQuery {
    fn should_refresh(&self) -> bool {
        self.refresh
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }
}

/// Response payload from `GET /sessions` for checking daemon liveness, build ID, and active model list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusResponse {
    pub pid: u32,
    #[serde(default)]
    pub build_id: Option<String>,
    pub gateway_models: Vec<String>,
}

async fn daemon_status_handler(
    State(state): State<Arc<ProxyState>>,
    Query(query): Query<DaemonStatusQuery>,
) -> Json<DaemonStatusResponse> {
    if query.should_refresh() {
        state.refresh_catalog_and_pricing().await;
    } else {
        state.wait_for_in_flight_refresh().await;
    }
    let gateway_models = state
        .gateway_models()
        .iter()
        .map(|m| m.id().to_string())
        .collect();
    Json(DaemonStatusResponse {
        pid: std::process::id(),
        build_id: Some(state.build_id.clone()),
        gateway_models,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BorrowedModelsResponse<'a> {
    models: &'a [GatewayModelEntry],
}

async fn models_handler(State(state): State<Arc<ProxyState>>) -> Response {
    state.wait_for_in_flight_refresh().await;
    let mut models = state.gateway_models();
    if models.is_empty() {
        state.refresh_catalog_and_pricing().await;
        models = state.gateway_models();
    }

    if models.is_empty() {
        let err_msg = state
            .last_model_fetch_error()
            .unwrap_or_else(|| "Upstream backend did not return any Gemini models".to_string());
        return (
            StatusCode::BAD_GATEWAY,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            forward::format_json_error_chunk(StatusCode::BAD_GATEWAY, err_msg.as_bytes()),
        )
            .into_response();
    }

    Json(BorrowedModelsResponse { models: &models }).into_response()
}

/// Response payload from `POST /shutdown`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShutdownResponse {
    pub status: String,
    pub pid: u32,
}

async fn shutdown_handler(State(state): State<Arc<ProxyState>>) -> Json<ShutdownResponse> {
    let pid = std::process::id();
    info!("Shutdown requested via /shutdown endpoint (pid={})", pid);
    state.trigger_shutdown();
    Json(ShutdownResponse {
        status: "stopping".to_string(),
        pid,
    })
}

async fn logs_handler(
    State(state): State<Arc<ProxyState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let tracker = state.usage.clone();
    let rx = tracker.subscribe_logs();
    let shutdown_rx = state.subscribe_shutdown();

    let stream = futures_util::stream::unfold(
        (tracker, rx, shutdown_rx, LogStreamCursor::default(), true),
        |(tracker, mut rx, mut shutdown_rx, mut cursor, mut is_first)| async move {
            loop {
                if *shutdown_rx.borrow() {
                    return None;
                }
                if !is_first {
                    tokio::select! {
                        res = rx.changed() => {
                            if res.is_err() {
                                return None;
                            }
                        }
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return None;
                            }
                        }
                    }
                }
                is_first = false;
                let _ = rx.borrow_and_update();
                if let Some(event) = tracker.next_log_stream_event(&mut cursor) {
                    let json = serde_json::to_string(&event)
                        .unwrap_or_else(|_| r#"{"type":"snapshot","entries":[]}"#.to_string());
                    return Some((
                        Ok(Event::default().data(json)),
                        (tracker, rx, shutdown_rx, cursor, false),
                    ));
                }
            }
        },
    );

    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
}

pub fn create_router(state: Arc<ProxyState>) -> Router {
    Router::new()
        .route("/usage", get(usage_handler).delete(reset_usage_handler))
        .route("/buffer", post(toggle_buffer_handler))
        .route("/logs", get(logs_handler))
        .route("/sessions", get(daemon_status_handler))
        .route("/shutdown", post(shutdown_handler))
        .route("/v1beta/models", get(models_handler))
        .route("/", any(proxy_handler))
        .route("/{*path}", any(proxy_handler))
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}
