//! Logs, traces and metrics of the server process.
//!
//! The rest of the crate, and the simulations that drive it in-process, only emit
//! through the `tracing` and `metrics` facades. With no subscriber or recorder
//! installed, as in `mata-sim`, both do nothing; only `main` installs them, so nothing
//! here can reach persisted bytes, wire payloads or scheduling decisions.

use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::HttpBody as _;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use mata_sync::SyncEndpoint;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use opentelemetry::propagation::{Extractor, TextMapPropagator as _};
use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Instrument as _, Subscriber, field};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::time::{FormatTime as _, SystemTime};
use tracing_subscriber::fmt::{self as tracing_fmt, FmtContext};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

/// Requests answered, by `listener`, `route`, `method` and `status`.
pub const HTTP_REQUESTS: &str = "mata_http_requests_total";
/// Time to the response head, by `listener`, `route` and `method`. A streamed full
/// download keeps going after it; [`SYNC_FULL_DOWNLOAD_BYTES`] counts that part.
pub const HTTP_REQUEST_DURATION: &str = "mata_http_request_duration_seconds";
/// Request and response bodies whose length is known up front, by `listener` and `route`.
pub const HTTP_REQUEST_BODY_BYTES: &str = "mata_http_request_body_bytes_total";
pub const HTTP_RESPONSE_BODY_BYTES: &str = "mata_http_response_body_bytes_total";
/// Compressed bytes of full downloads, which stream with no length up front.
pub const SYNC_FULL_DOWNLOAD_BYTES: &str = "mata_sync_full_download_bytes_total";
/// How long a command waited for its user's worker, and how long the worker spent on
/// it, by `command`. The wait is the queueing every request to that user shares.
pub const WORKER_QUEUE_WAIT: &str = "mata_worker_queue_wait_seconds";
pub const WORKER_COMMAND_DURATION: &str = "mata_worker_command_duration_seconds";
/// AnkiConnect requests by `action` and `outcome`, and their time in the worker's queue
/// and on it, by `action`.
pub const ANKICONNECT_REQUESTS: &str = "mata_ankiconnect_requests_total";
pub const ANKICONNECT_DURATION: &str = "mata_ankiconnect_request_duration_seconds";
/// Backup runs by `outcome` and their duration; and, by `user`, the last success and
/// whether a snapshot waits for approval. Users are the accounts an operator created,
/// so that label stays as small as the account file.
pub const BACKUP_RUNS: &str = "mata_backup_runs_total";
pub const BACKUP_RUN_DURATION: &str = "mata_backup_run_duration_seconds";
pub const BACKUP_LAST_SUCCESS: &str = "mata_backup_last_success_timestamp_seconds";
pub const BACKUP_AWAITING_APPROVAL: &str = "mata_backup_awaiting_approval";
/// Replay checks (`crate::replay`) by `user`, `result` (`match`, `within_tolerance`,
/// `mismatch`, `not_comparable`), `reason` (why not comparable, else empty) and the
/// device's `backend`.
pub const REPLAY_CHECKS: &str = "mata_replay_checks_total";
/// Always 1, labelled with the running `version`.
pub const BUILD_INFO: &str = "mata_build_info";

/// The lowest duration bucket: about a millisecond, what the cheapest answer
/// (`/health`) takes, and finer than a request over the network can resolve.
const SHORTEST_BUCKET_SECS: f64 = 1.0 / 1024.0;

/// HTTP status codes have three digits (RFC 9110 §15).
const STATUS_CODES: u16 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable lines, for a terminal.
    Text,
    /// One JSON object per line with the trace and span ids, for a log store.
    Json,
}

impl LogFormat {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!("--log-format takes text or json, not {other:?}")),
        }
    }
}

/// Keeps the trace pipeline alive; dropping it flushes the spans still queued.
pub struct Tracing {
    provider: SdkTracerProvider,
}

impl Drop for Tracing {
    fn drop(&mut self) {
        if let Err(err) = self.provider.shutdown() {
            eprintln!("mata-server: flushing traces: {err}");
        }
    }
}

/// Whether the standard OpenTelemetry variables name somewhere to send traces.
fn otlp_configured() -> bool {
    [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Installs the process's `tracing` subscriber: logs to stderr at `RUST_LOG` (default
/// `info`), and spans exported over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
/// Spans get trace ids either way, so JSON logs carry them even when nothing exports.
///
/// Must run outside the async runtime: the exporter's blocking HTTP client starts its
/// own, which Tokio refuses inside another.
pub fn init_tracing(format: LogFormat) -> Result<Tracing, String> {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env()
        .map_err(|err| format!("RUST_LOG: {err}"))?;
    let resource = Resource::builder()
        .with_service_name("mata-server")
        .with_attribute(opentelemetry::KeyValue::new(
            "service.version",
            env!("CARGO_PKG_VERSION"),
        ))
        .build();
    let mut provider = SdkTracerProvider::builder().with_resource(resource);
    if otlp_configured() {
        // Endpoint, headers and timeout come from the standard OTEL_EXPORTER_OTLP_* variables.
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .build()
            .map_err(|err| format!("OTLP trace exporter: {err}"))?;
        provider = provider.with_batch_exporter(exporter);
    }
    let provider = provider.build();
    let otel = tracing_opentelemetry::layer().with_tracer(provider.tracer("mata-server"));

    let (text, json) = match format {
        LogFormat::Text => (
            Some(tracing_fmt::layer().with_writer(std::io::stderr)),
            None,
        ),
        LogFormat::Json => (
            None,
            Some(
                tracing_fmt::layer()
                    .with_writer(std::io::stderr)
                    .event_format(JsonLines),
            ),
        ),
    };
    tracing_subscriber::registry()
        .with(filter)
        .with(otel)
        .with(text)
        .with(json)
        .try_init()
        .map_err(|err| format!("install tracing subscriber: {err}"))?;
    Ok(Tracing { provider })
}

/// One JSON object per event: `time`, `level`, `target`, `msg`, the event's fields, and
/// the innermost span's `span`, `trace_id` and `span_id`, so a log line leads to its trace.
struct JsonLines;

impl<S, N> FormatEvent<S, N> for JsonLines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut line = Map::new();
        let mut time = String::new();
        SystemTime.format_time(&mut Writer::new(&mut time))?;
        line.insert("time".into(), Value::String(time));
        let meta = event.metadata();
        line.insert("level".into(), Value::String(meta.level().as_str().into()));
        line.insert("target".into(), Value::String(meta.target().into()));
        event.record(&mut JsonFields(&mut line));
        // The event's scope, not the current span: an event with an explicit `parent:`
        // belongs to that span even when it is not entered.
        if let Some(span) = ctx.event_scope().and_then(|mut scope| scope.next()) {
            line.insert("span".into(), Value::String(span.name().into()));
            let otel = tracing::dispatcher::get_default(|dispatch| {
                tracing_opentelemetry::get_otel_context(&span.id(), dispatch)
            });
            if let Some(cx) = otel {
                let otel_span = cx.span();
                let ids = otel_span.span_context();
                if ids.is_valid() {
                    line.insert("trace_id".into(), Value::String(ids.trace_id().to_string()));
                    line.insert("span_id".into(), Value::String(ids.span_id().to_string()));
                }
            }
        }
        writeln!(writer, "{}", Value::Object(line))
    }
}

struct JsonFields<'a>(&'a mut Map<String, Value>);

impl JsonFields<'_> {
    fn insert(&mut self, field: &Field, value: Value) {
        let name = match field.name() {
            "message" => "msg",
            name => name,
        };
        self.0.insert(name.to_string(), value);
    }
}

impl Visit for JsonFields<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.insert(field, Value::String(format!("{value:?}")));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, Value::String(value.to_string()));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Value::Bool(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        // NaN and infinities have no JSON number.
        let value = serde_json::Number::from_f64(value)
            .map_or_else(|| Value::String(value.to_string()), Value::Number);
        self.insert(field, value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, Value::String(value.to_string()));
    }
}

/// Installs the process-wide metrics recorder. Duration histograms double from about a
/// millisecond up to `longest`, the longest exchange the server allows itself.
pub fn install_metrics(longest: Duration) -> Result<PrometheusHandle, String> {
    let handle = PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Suffix("_seconds".to_string()),
            &duration_buckets(longest),
        )
        .map_err(|err| format!("metrics buckets: {err}"))?
        .install_recorder()
        .map_err(|err| format!("install metrics recorder: {err}"))?;
    metrics::gauge!(BUILD_INFO, "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    Ok(handle)
}

fn duration_buckets(longest: Duration) -> Vec<f64> {
    let longest = longest.as_secs_f64();
    let mut buckets = vec![SHORTEST_BUCKET_SECS];
    let mut edge = SHORTEST_BUCKET_SECS;
    while edge < longest {
        edge *= 2.0;
        buckets.push(edge);
    }
    buckets
}

/// `GET /metrics` in the Prometheus text format, for a listener of its own: it is not
/// for the clients the sync and AnkiConnect listeners face.
pub fn metrics_router(handle: PrometheusHandle) -> Router {
    Router::new()
        .route("/metrics", get(render_metrics))
        .with_state(handle)
}

async fn render_metrics(State(handle): State<PrometheusHandle>) -> Response {
    // Folds recorded histogram samples into their buckets; a scrape is when they are read.
    handle.run_upkeep();
    let mut response = handle.render().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
}

/// Which listener a request came in on, and so which routes it can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listener {
    Sync,
    AnkiConnect,
}

impl Listener {
    fn name(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::AnkiConnect => "ankiconnect",
        }
    }

    /// The route label: one of a fixed set, so a client cannot grow the series count by
    /// requesting made-up paths.
    fn route(self, path: &str) -> &'static str {
        match self {
            Self::AnkiConnect => "/",
            Self::Sync if path == "/health" => "health",
            Self::Sync => path
                .strip_prefix('/')
                .and_then(SyncEndpoint::from_path)
                .map_or("other", SyncEndpoint::path),
        }
    }
}

fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::OPTIONS => "OPTIONS",
        Method::HEAD => "HEAD",
        _ => "other",
    }
}

/// Middleware for every route of a listener: a server span per request, and the
/// request, duration and body-size metrics.
pub async fn track(State(listener): State<Listener>, req: Request, next: Next) -> Response {
    let method = method_label(req.method());
    let route = listener.route(req.uri().path());
    let request_bytes = req.body().size_hint().exact();
    let name = format!("{method} {route}");
    let span = tracing::info_span!(
        "http.request",
        otel.name = name.as_str(),
        otel.kind = "server",
        otel.status_code = field::Empty,
        http.request.method = method,
        http.route = route,
        http.response.status_code = field::Empty,
    );
    // A Mata app sends one W3C traceparent for all the requests of a sync, so they
    // land in one trace. The app exports no spans of its own: the parent stays a
    // remote id that only groups them.
    let parent = TraceContextPropagator::new().extract(&Headers(req.headers()));
    if parent.span().span_context().is_valid() {
        // Fails only without the OpenTelemetry layer (no tracing installed), where
        // there is no trace to join.
        let _ = span.set_parent(parent);
    }
    let started = Instant::now();
    let response = next.run(req).instrument(span.clone()).await;
    let elapsed = started.elapsed();
    let status = response.status();
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "error");
    }
    tracing::debug!(
        parent: &span,
        status = status.as_u16(),
        elapsed_ms = elapsed.as_secs_f64() * 1000.0,
        "answered"
    );

    let listener = listener.name();
    metrics::counter!(
        HTTP_REQUESTS,
        "listener" => listener,
        "route" => route,
        "method" => method,
        "status" => status_label(status.as_u16()),
    )
    .increment(1);
    metrics::histogram!(
        HTTP_REQUEST_DURATION,
        "listener" => listener,
        "route" => route,
        "method" => method,
    )
    .record(elapsed);
    if let Some(bytes) = request_bytes {
        metrics::counter!(HTTP_REQUEST_BODY_BYTES, "listener" => listener, "route" => route)
            .increment(bytes);
    }
    if let Some(bytes) = response.body().size_hint().exact() {
        metrics::counter!(HTTP_RESPONSE_BODY_BYTES, "listener" => listener, "route" => route)
            .increment(bytes);
    }
    response
}

/// Request headers as an OpenTelemetry propagation carrier.
struct Headers<'a>(&'a header::HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(header::HeaderName::as_str).collect()
    }
}

/// A status as a label, without allocating one per request.
fn status_label(status: u16) -> &'static str {
    static LABELS: OnceLock<Vec<String>> = OnceLock::new();
    let labels = LABELS.get_or_init(|| (0..STATUS_CODES).map(|code| code.to_string()).collect());
    labels
        .get(usize::from(status))
        .map_or("other", String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_are_a_fixed_set() {
        assert_eq!(Listener::Sync.route("/sync/meta"), "sync/meta");
        assert_eq!(Listener::Sync.route("/msync/begin"), "msync/begin");
        assert_eq!(Listener::Sync.route("/health"), "health");
        assert_eq!(Listener::Sync.route("/sync/whatever"), "other");
        assert_eq!(Listener::Sync.route("/wp-login.php"), "other");
        assert_eq!(Listener::AnkiConnect.route("/anything"), "/");
    }

    #[test]
    fn buckets_reach_the_longest_exchange() {
        let buckets = duration_buckets(Duration::from_secs(900));
        assert_eq!(buckets.first(), Some(&SHORTEST_BUCKET_SECS));
        assert_eq!(buckets.last(), Some(&1024.0));
        assert!(buckets.windows(2).all(|w| w[1] == w[0] * 2.0));
    }

    #[test]
    fn status_labels() {
        assert_eq!(status_label(200), "200");
        assert_eq!(status_label(599), "599");
        assert_eq!(status_label(1000), "other");
    }
}
