//! Structured JSON and plain-text logging with W3C trace context for `routerd`.
//!
//! Every JSON record is emitted as a single object per line with keys in fixed order: `ts`, `level`, `event`,
//! `trace_id`, `span_id`, `service`, followed by event-specific `snake_case` fields. This matches the key order of
//! `crates/cli/src/telemetry.rs` while adding `service` (`OTEL_SERVICE_NAME`) to every line.

use std::fmt::{self, Write as _};
use std::io::Write;
#[cfg(test)]
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use opentelemetry::global;
use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

use crate::settings::{LogFormat, LogLevel};

/// Name of the OpenTelemetry tracer of this binary.
const TRACER_NAME: &str = "wowmap-router";

/// Error returned when the global tracing subscriber cannot be installed.
#[derive(Debug, thiserror::Error)]
#[error("telemetry initialization failed: {0}")]
pub struct TelemetryError(String);

/// Keeps the OpenTelemetry tracer provider alive for the process lifetime.
#[derive(Debug)]
pub struct Telemetry {
    provider: SdkTracerProvider,
}

impl Telemetry {
    /// Flushes and shuts down the OpenTelemetry tracer provider.
    pub fn shutdown(self) {
        if let Err(error) = self.provider.shutdown() {
            tracing::warn!(event = "telemetry.shutdown_failed", err = %error);
        }
    }
}

/// Installs the global subscriber with the OpenTelemetry layer and the `routerd` log layer.
///
/// No exporter is attached; spans still carry W3C trace and span ids for log correlation.
///
/// # Arguments
///
/// * `level` - Maximum verbosity of emitted events.
/// * `format` - Output format (`json` or `plain`).
/// * `service_name` - Resource attribute emitted as `service` on every line.
///
/// # Errors
///
/// Returns [`TelemetryError`] when a global subscriber is already installed.
pub fn init(
    level: LogLevel,
    format: LogFormat,
    service_name: String,
) -> Result<Telemetry, TelemetryError> {
    let provider = SdkTracerProvider::builder().build();
    let tracer = provider.tracer(TRACER_NAME);
    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(TraceContextPropagator::new());

    let log_layer = LogLayer {
        max_level: to_tracing_level(level),
        format,
        service: service_name,
        sink: LogSink::Stdout,
    };
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(log_layer);
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|error| TelemetryError(error.to_string()))?;
    Ok(Telemetry { provider })
}

/// Extracts W3C trace context from HTTP header pairs and opens a `route.request` span.
///
/// When a valid `traceparent` header is present, the span continues its trace id and this function returns `true`.
/// When absent or malformed, the span starts a fresh trace and this function returns `false`.
///
/// # Arguments
///
/// * `headers` - HTTP header `(name, value)` pairs; matching on `traceparent` and `tracestate` is ASCII case-insensitive.
///
/// # Returns
///
/// `(span, had_valid_traceparent)`.
#[must_use]
pub fn request_span(headers: &[(String, String)]) -> (tracing::Span, bool) {
    let propagator = TraceContextPropagator::new();
    let parent_cx = propagator.extract(&HeaderExtractor(headers));
    let has_valid_parent = parent_cx.span().span_context().is_valid();
    let span = tracing::info_span!("route.request");
    if has_valid_parent {
        span.set_parent(parent_cx);
    }
    (span, has_valid_parent)
}

/// Returns milliseconds elapsed since `started`, rounded to one decimal place.
///
/// # Arguments
///
/// * `started` - The start instant.
#[must_use]
pub fn elapsed_ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

/// Case-insensitive header extractor for W3C `TraceContextPropagator`.
struct HeaderExtractor<'a>(&'a [(String, String)]);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.iter().map(|(name, _)| name.as_str()).collect()
    }
}

/// Output destination for [`LogLayer`].
enum LogSink {
    Stdout,
    #[cfg(test)]
    Buffer {
        buf: Arc<Mutex<Vec<u8>>>,
        _provider: SdkTracerProvider,
    },
}

impl LogSink {
    /// Writes one formatted line followed by `\n`.
    fn write_line(&self, line: &str) {
        match self {
            Self::Stdout => {
                let stdout = std::io::stdout();
                let mut handle = stdout.lock();
                let _ = writeln!(handle, "{line}");
                let _ = handle.flush();
            }
            #[cfg(test)]
            Self::Buffer { buf, .. } => {
                let mut guard = buf.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = writeln!(guard, "{line}");
            }
        }
    }
}

/// Tracing subscriber layer that filters by `LOG_LEVEL` and formats lines as JSON or plain text.
struct LogLayer {
    max_level: Level,
    format: LogFormat,
    service: String,
    sink: LogSink,
}

impl<S> Layer<S> for LogLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_event(&self, event: &Event<'_>, context: Context<'_, S>) {
        let metadata = event.metadata();
        if *metadata.level() > self.max_level {
            return;
        }
        let mut collected = FieldCollector::default();
        event.record(&mut collected);
        let (trace_id, span_id) = span_ids_from_context(&context);
        let ts = now_rfc3339();
        let level = level_name(*metadata.level());
        let event_name = collected
            .event
            .or(collected.message)
            .unwrap_or_else(|| metadata.name().to_owned());

        let line = match self.format {
            LogFormat::Json => format_json_line(
                &ts,
                level,
                &event_name,
                trace_id.as_deref(),
                span_id.as_deref(),
                &self.service,
                &collected.fields,
            ),
            LogFormat::Plain => format_plain_line(
                &ts,
                level,
                &event_name,
                trace_id.as_deref(),
                span_id.as_deref(),
                &self.service,
                &collected.fields,
            ),
        };
        self.sink.write_line(&line);
    }
}

/// Formats one JSON line with keys strictly ordered: `ts`, `level`, `event`, `trace_id`, `span_id`, `service`,
/// followed by the event's fields.
fn format_json_line(
    ts: &str,
    level: &str,
    event: &str,
    trace_id: Option<&str>,
    span_id: Option<&str>,
    service: &str,
    fields: &Map<String, Value>,
) -> String {
    let mut out = String::with_capacity(192);
    out.push('{');
    push_json_pair(&mut out, "ts", &Value::String(ts.to_owned()), true);
    push_json_pair(&mut out, "level", &Value::String(level.to_owned()), false);
    push_json_pair(&mut out, "event", &Value::String(event.to_owned()), false);
    push_json_pair(
        &mut out,
        "trace_id",
        &trace_id.map_or(Value::Null, |id| Value::String(id.to_owned())),
        false,
    );
    push_json_pair(
        &mut out,
        "span_id",
        &span_id.map_or(Value::Null, |id| Value::String(id.to_owned())),
        false,
    );
    push_json_pair(
        &mut out,
        "service",
        &Value::String(service.to_owned()),
        false,
    );
    for (key, value) in fields {
        push_json_pair(&mut out, key, value, false);
    }
    out.push('}');
    out
}

/// Appends one `"key":value` entry to a JSON object buffer.
fn push_json_pair(out: &mut String, key: &str, value: &Value, is_first: bool) {
    if !is_first {
        out.push(',');
    }
    let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
    let val_json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
    out.push_str(&key_json);
    out.push(':');
    out.push_str(&val_json);
}

/// Formats one plain-text line: `ts level event service=... [trace_id=...] [span_id=...] key=value ...`.
fn format_plain_line(
    ts: &str,
    level: &str,
    event: &str,
    trace_id: Option<&str>,
    span_id: Option<&str>,
    service: &str,
    fields: &Map<String, Value>,
) -> String {
    let mut out = String::with_capacity(160);
    let _ = write!(out, "{ts} {level} {event} service={service}");
    if let Some(tid) = trace_id {
        let _ = write!(out, " trace_id={tid}");
    }
    if let Some(sid) = span_id {
        let _ = write!(out, " span_id={sid}");
    }
    for (key, value) in fields {
        match value {
            Value::String(text) => {
                let _ = write!(out, " {key}={text}");
            }
            other => {
                let _ = write!(out, " {key}={other}");
            }
        }
    }
    out
}

/// Collects the fields of one tracing event into `event`, `message`, and remaining fields.
#[derive(Default)]
struct FieldCollector {
    event: Option<String>,
    message: Option<String>,
    fields: Map<String, Value>,
}

impl FieldCollector {
    /// Stores one field under its name.
    fn put(&mut self, field: &Field, value: Value) {
        match field.name() {
            "event" => self.event = value.as_str().map(str::to_owned),
            "message" => self.message = value.as_str().map(str::to_owned),
            name => {
                self.fields.insert(name.to_owned(), value);
            }
        }
    }
}

impl Visit for FieldCollector {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, Value::String(value.to_owned()));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, Value::Bool(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(
            field,
            serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number),
        );
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, Value::String(format!("{value:?}")));
    }
}

/// Returns `(trace_id, span_id)` from the current span's [`tracing_opentelemetry::OtelData`] extension.
fn span_ids_from_context<S>(context: &Context<'_, S>) -> (Option<String>, Option<String>)
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    let Some(span_ref) = context.lookup_current() else {
        return (None, None);
    };
    let extensions = span_ref.extensions();
    let Some(otel_data) = extensions.get::<tracing_opentelemetry::OtelData>() else {
        return (None, None);
    };
    let parent_trace_id = {
        let parent_ref = otel_data.parent_cx.span();
        let parent_sc = parent_ref.span_context();
        parent_sc.is_valid().then(|| parent_sc.trace_id())
    };
    let trace_id = parent_trace_id
        .or(otel_data.builder.trace_id)
        .map(|id| id.to_string());
    let span_id = otel_data.builder.span_id.map(|id| id.to_string());
    (trace_id, span_id)
}

/// Maps [`LogLevel`] to the corresponding [`tracing::Level`].
fn to_tracing_level(level: LogLevel) -> Level {
    match level {
        LogLevel::Error => Level::ERROR,
        LogLevel::Warn => Level::WARN,
        LogLevel::Info => Level::INFO,
        LogLevel::Debug => Level::DEBUG,
    }
}

/// Returns the lowercase level string emitted in logs.
fn level_name(level: Level) -> &'static str {
    if level == Level::ERROR {
        "error"
    } else if level == Level::WARN {
        "warn"
    } else if level == Level::INFO {
        "info"
    } else {
        "debug"
    }
}

/// Formats the current UTC time as RFC 3339 with milliseconds and `+00:00` offset.
fn now_rfc3339() -> String {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = i64::try_from(since_epoch.as_secs()).unwrap_or(i64::MAX);
    let millis = since_epoch.subsec_millis();
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}+00:00",
        day_seconds / 3600,
        (day_seconds % 3600) / 60,
        day_seconds % 60
    )
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// Ensures a process-wide tracing registry is installed once so callsites never latch `Interest::never()` from
/// `NoSubscriber` when unlocked tests run concurrently alongside `with_default` tests.
#[cfg(test)]
static TEST_GLOBAL_SUBSCRIBER: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Runs `f` with a scoped test subscriber capturing log lines into a shared buffer without racing on `tracing`'s
/// global callsite interest cache.
#[cfg(test)]
pub(crate) fn with_test_subscriber<R>(
    level: LogLevel,
    format: LogFormat,
    service: &str,
    f: impl FnOnce() -> R,
) -> (R, Arc<Mutex<Vec<u8>>>) {
    TEST_GLOBAL_SUBSCRIBER.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        tracing::callsite::rebuild_interest_cache();
    });
    let (sub, buf) = test_subscriber(level, format, service);
    let result = tracing::subscriber::with_default(sub, f);
    (result, buf)
}

/// Builds a test subscriber that captures log lines into a shared buffer without touching the global subscriber.
#[cfg(test)]
fn test_subscriber(
    level: LogLevel,
    format: LogFormat,
    service: &str,
) -> (impl Subscriber + Send + Sync, Arc<Mutex<Vec<u8>>>) {
    let provider = SdkTracerProvider::builder().build();
    let tracer = provider.tracer(TRACER_NAME);
    let buf = Arc::new(Mutex::new(Vec::new()));
    let layer = LogLayer {
        max_level: to_tracing_level(level),
        format,
        service: service.to_owned(),
        sink: LogSink::Buffer {
            buf: Arc::clone(&buf),
            _provider: provider,
        },
    };
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(layer);
    (subscriber, buf)
}

#[cfg(test)]
mod tests {
    use std::sync::PoisonError;

    use serde_json::Value;

    use super::{request_span, with_test_subscriber};
    use crate::settings::{LogFormat, LogLevel};

    fn captured_lines(buf: &std::sync::Mutex<Vec<u8>>) -> Vec<String> {
        let guard = buf.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(guard.clone())
            .expect("utf8 log output")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn json_line_has_required_keys_in_exact_order() {
        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                let span = tracing::info_span!("test.op");
                let _entered = span.enter();
                tracing::info!(
                    event = "router.start",
                    port = 3103_u16,
                    http_workers = 4_u32
                );
            });

        let lines = captured_lines(&buf);
        assert_eq!(lines.len(), 1);
        let raw = &lines[0];

        // Verify exact key order in the raw JSON text.
        let expected_keys = [
            "\"ts\":",
            "\"level\":",
            "\"event\":",
            "\"trace_id\":",
            "\"span_id\":",
            "\"service\":",
        ];
        let mut last_pos = 0;
        for needle in expected_keys {
            let pos = raw
                .find(needle)
                .unwrap_or_else(|| panic!("missing key {needle}"));
            assert!(pos >= last_pos, "key {needle} out of order in {raw}");
            last_pos = pos + needle.len();
        }
        let field_pos = raw.find("\"http_workers\":").expect("missing field");
        assert!(field_pos > last_pos, "fields must follow service");

        let parsed: Value = serde_json::from_str(raw).expect("valid json");
        assert_eq!(parsed["level"], "info");
        assert_eq!(parsed["event"], "router.start");
        assert_eq!(parsed["service"], "wowmap-router");
        assert_eq!(parsed["port"], 3103);
        assert_eq!(parsed["http_workers"], 4);
        assert_eq!(parsed["trace_id"].as_str().map(str::len), Some(32));
        assert_eq!(parsed["span_id"].as_str().map(str::len), Some(16));
    }

    #[test]
    fn warn_level_drops_info_and_keeps_warn_and_error() {
        let ((), buf) =
            with_test_subscriber(LogLevel::Warn, LogFormat::Json, "wowmap-router", || {
                tracing::debug!(event = "dbg.line");
                tracing::info!(event = "info.line");
                tracing::warn!(event = "warn.line");
                tracing::error!(event = "err.line");
            });

        let lines = captured_lines(&buf);
        assert_eq!(lines.len(), 2);
        let v0: Value = serde_json::from_str(&lines[0]).expect("json");
        let v1: Value = serde_json::from_str(&lines[1]).expect("json");
        assert_eq!(v0["event"], "warn.line");
        assert_eq!(v0["level"], "warn");
        assert_eq!(v1["event"], "err.line");
        assert_eq!(v1["level"], "error");
    }

    #[test]
    fn plain_format_emits_ts_level_event_and_key_values() {
        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Plain, "wowmap-router", || {
                tracing::info!(event = "router.start", port = 3103_u16);
            });

        let lines = captured_lines(&buf);
        assert_eq!(lines.len(), 1);
        let parts: Vec<&str> = lines[0].split_whitespace().collect();
        assert!(parts.len() >= 5);
        assert_eq!(parts[1], "info");
        assert_eq!(parts[2], "router.start");
        assert!(lines[0].contains("service=wowmap-router"));
        assert!(lines[0].contains("port=3103"));
    }

    #[test]
    fn request_span_continues_valid_traceparent_and_starts_new_when_missing_or_malformed() {
        let incoming_trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let valid_headers = vec![(
            "Traceparent".to_owned(),
            format!("00-{incoming_trace}-00f067aa0ba902b7-01"),
        )];
        let malformed_headers = vec![("traceparent".to_owned(), "not-a-valid-header".to_owned())];
        let empty_headers: Vec<(String, String)> = Vec::new();

        let ((), buf) =
            with_test_subscriber(LogLevel::Info, LogFormat::Json, "wowmap-router", || {
                let (span_valid, had_valid) = request_span(&valid_headers);
                assert!(had_valid);
                let g1 = span_valid.enter();
                tracing::info!(event = "req.valid");
                drop(g1);

                let (span_malformed, had_malformed) = request_span(&malformed_headers);
                assert!(!had_malformed);
                let g2 = span_malformed.enter();
                tracing::info!(event = "req.malformed");
                drop(g2);

                let (span_empty, had_empty) = request_span(&empty_headers);
                assert!(!had_empty);
                let g3 = span_empty.enter();
                tracing::info!(event = "req.empty");
                drop(g3);
            });

        let lines = captured_lines(&buf);
        assert_eq!(lines.len(), 3);
        let v_valid: Value = serde_json::from_str(&lines[0]).expect("json");
        let v_malformed: Value = serde_json::from_str(&lines[1]).expect("json");
        let v_empty: Value = serde_json::from_str(&lines[2]).expect("json");

        assert_eq!(v_valid["trace_id"], incoming_trace);
        let malformed_tid = v_malformed["trace_id"].as_str().expect("fresh trace id");
        assert_eq!(malformed_tid.len(), 32);
        assert_ne!(malformed_tid, incoming_trace);

        let empty_tid = v_empty["trace_id"].as_str().expect("fresh trace id");
        assert_eq!(empty_tid.len(), 32);
        assert_ne!(empty_tid, incoming_trace);
    }
}
