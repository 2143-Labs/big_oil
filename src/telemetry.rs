//! OpenTelemetry traces: OTLP/HTTP to the Alloy DaemonSet.
//!
//! Disabled by configuration: with `OTEL_EXPORTER_OTLP_ENDPOINT` unset or empty nothing is
//! installed and `layer()` returns `None`.

use std::sync::OnceLock;
use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{KeyValue, global};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider, Tracer};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::Registry;

static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();
static SERVICE_NAME: OnceLock<String> = OnceLock::new();

/// The layer `main` installs on its subscriber, or `None` when tracing is disabled.
pub type TelemetryLayer = Option<OpenTelemetryLayer<Registry, Tracer>>;

/// Installs the OTLP/HTTP span exporter when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
///
/// The service name is `OTEL_SERVICE_NAME` when set and non-empty, otherwise `default_service_name`.
///
/// The exporter uses reqwest's **blocking** client on purpose: the batch span processor exports
/// from its own std thread, and the async client needs a tokio reactor there. Without one, every
/// export panics with "there is no reactor running" — the processor then logs
/// `BatchSpanProcessor.OnEnd.AfterShutdown` for every span and no trace ever reaches Tempo. The
/// blocking client spawns its own runtime thread, so it works from any thread. The game server
/// uses the same feature for the same reason.
pub fn init(default_service_name: &str, service_version: &str, attrs: Vec<KeyValue>) -> bool {
    // The presence of the variable is the switch; `opentelemetry-otlp` reads its value itself
    // and appends `/v1/traces`, which `with_endpoint` would not (`OTEL_EXPORTER_OTLP_ENDPOINT`
    // is a base URL, not a signal URL).
    let enabled =
        std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok_and(|endpoint| !endpoint.is_empty());
    if !enabled {
        return false;
    }
    let service_name = std::env::var("OTEL_SERVICE_NAME")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| default_service_name.to_string());
    let _ = SERVICE_NAME.set(service_name.clone());
    let resource = Resource::builder()
        .with_service_name(service_name)
        .with_attributes(
            std::iter::once(KeyValue::new(
                "service.version",
                service_version.to_string(),
            ))
            .chain(attrs),
        )
        .build();
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .expect("building the OTLP/HTTP span exporter");
    let ratio: f64 = std::env::var("OTEL_TRACES_SAMPLER_ARG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    let provider = SdkTracerProvider::builder()
        .with_resource(resource)
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            ratio,
        ))))
        .with_batch_exporter(exporter)
        .build();
    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(opentelemetry_sdk::propagation::TraceContextPropagator::new());
    PROVIDER.set(provider).is_ok()
}

/// The layer for the tracing subscriber; `None` when tracing is disabled.
pub fn layer() -> TelemetryLayer {
    let tracer = PROVIDER.get()?.tracer(SERVICE_NAME.get()?.clone());
    Some(tracing_opentelemetry::layer().with_tracer(tracer))
}

/// The per-process identity Mimir turns into the `instance` label: Kubernetes sets `HOSTNAME` to
/// the pod name, and a pid-derived fallback keeps locally started binaries distinct.
pub fn instance_id() -> String {
    std::env::var("HOSTNAME").unwrap_or_else(|_| format!("pid-{}", std::process::id()))
}

/// Records the span's OTel trace id as a `trace_id` field, which the fmt layer prints inside the
/// span block — that is the token Grafana's Loki→Tempo link matches. The span must declare
/// `"trace_id" = tracing::field::Empty`. Inert when no provider is installed.
pub fn record_trace_id(span: &tracing::Span) {
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let cx = span.context();
    let span_context = cx.span().span_context().clone();
    if span_context.is_valid() {
        span.record("trace_id", tracing::field::display(span_context.trace_id()));
    }
}

/// Flush the batch before the process exits.
pub fn shutdown() {
    if let Some(provider) = PROVIDER.get() {
        let _ = provider.shutdown_with_timeout(Duration::from_secs(2));
    }
}

/// Paths probes and scrapers hit every few seconds; never traced.
const UNTRACED_PATHS: &[&str] = &[
    "/health", "/healthz", "/ready", "/readyz", "/livez", "/metrics",
];

/// The OTel layer's filter. Caps the HTTP/DB client crates so their debug events (raw headers,
/// SQL) never become span events in Tempo.
pub fn otel_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::new(
        "info,h2=warn,hyper=warn,hyper_util=warn,reqwest=warn,ureq=warn,ureq_proto=warn,sqlx=warn,tower_http=warn",
    )
}

/// Parents `span` on the W3C trace context in `headers`, so a request Traefik traced joins its trace.
pub fn set_parent_from_headers(span: &tracing::Span, headers: &axum::http::HeaderMap) {
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    let parent = opentelemetry::global::get_text_map_propagator(|p| {
        p.extract(&opentelemetry_http::HeaderExtractor(headers))
    });
    let _ = span.set_parent(parent);
}

/// Server span per request: named "<METHOD> <route template>", parented on incoming traceparent.
pub fn with_http_tracing<S>(router: axum::Router<S>) -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(
        tower_http::trace::TraceLayer::new_for_http()
            .make_span_with(|req: &axum::http::Request<axum::body::Body>| {
                let path = req.uri().path();
                if UNTRACED_PATHS.contains(&path) {
                    return tracing::Span::none();
                }
                let route = req
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .map_or("fallback", |m| m.as_str());
                let span = tracing::info_span!(
                    "http.request",
                    "otel.kind" = "server",
                    "otel.name" = %format!("{} {}", req.method(), route),
                    "http.request.method" = %req.method(),
                    "http.route" = route,
                    "url.path" = %path,
                    "http.response.status_code" = tracing::field::Empty,
                    "trace_id" = tracing::field::Empty,
                );
                set_parent_from_headers(&span, req.headers());
                record_trace_id(&span);
                span
            })
            .on_response(
                |res: &axum::http::Response<_>,
                 _latency: std::time::Duration,
                 span: &tracing::Span| {
                    span.record("http.response.status_code", res.status().as_u16());
                },
            ),
    )
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    /// A `MakeWriter` that keeps the formatted output in memory.
    #[derive(Clone, Default)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Buf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::writer::MakeWriter<'a> for Buf {
        type Writer = Buf;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// The log line the Loki→Tempo link reads is `trace_id=<hex>` inside the span block, so the
    /// field has to survive being recorded after the span was created.
    #[test]
    fn record_trace_id_prints_the_trace_id() {
        let buf = Buf::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(buf.clone())
                    .with_ansi(false),
            );
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("t", "trace_id" = tracing::field::Empty);
            super::record_trace_id(&span);
            let _guard = span.enter();
            tracing::info!("hello");
        });
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("trace_id="), "span fields were {out}");
        assert!(
            !out.contains("trace_id=00000000000000000000000000000000"),
            "recorded an invalid trace id: {out}"
        );
    }
}

#[cfg(test)]
mod export_probe {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    use opentelemetry::trace::{Tracer as _, TracerProvider as _};
    use opentelemetry_otlp::WithExportConfig as _;

    /// A one-shot HTTP endpoint that captures the whole request. The exporter talks to it from
    /// the batch processor's own thread, so the listener has to live in the test process.
    fn one_shot_endpoint() -> (String, mpsc::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut want: Option<usize> = None;
            loop {
                let n = match sock.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&chunk[..n]);
                if want.is_none()
                    && let Some(head) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let len = String::from_utf8_lossy(&buf[..head])
                        .to_lowercase()
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    want = Some(head + 4 + len);
                }
                if want.is_some_and(|total| buf.len() >= total) {
                    break;
                }
            }
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
            let _ = tx.send(buf);
        });
        (format!("http://{addr}/v1/traces"), rx)
    }

    /// The batch span processor exports from its own thread, so the exporter must not need a
    /// runtime there. Built with the async reqwest client it panics with "there is no reactor
    /// running" and no span ever leaves the process; this is the regression test for that.
    #[test]
    fn spans_reach_the_otlp_endpoint_from_the_batch_thread() {
        let (endpoint, rx) = one_shot_endpoint();
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint)
            .build()
            .expect("building the OTLP/HTTP span exporter");
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .build();
        let tracer = provider.tracer("probe");
        tracer.in_span("probe", |_cx| {});
        let _ = provider.shutdown_with_timeout(Duration::from_secs(5));
        let body = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("no span was exported");
        assert!(!body.is_empty(), "the export carried no payload");
    }
}
