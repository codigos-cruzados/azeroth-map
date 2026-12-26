//! Structured JSON logs with W3C trace context.
//!
//! Every record is one JSON object per line on stdout, and on the `--log-file` when given. Keys: `ts`, `level`, `event`,
//! `trace_id`, `span_id`, then the event fields. These are the keys and event names of the Python importer, so
//! `tools/log-viewer` reads both. The `trace_id` and `span_id` come from the OpenTelemetry context of the current span.
//!
//! Registered paths are redacted from every string field, so the install path, the tile volume, the cache folder and
//! the database URL never reach a log line.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use opentelemetry::global;
use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};

use crate::error::CliError;

/// Name of the OpenTelemetry tracer of this binary.
const TRACER_NAME: &str = "wowmap-import";

/// Values that must never appear in a log line, each with the text that replaces it.
#[derive(Debug, Clone, Default)]
pub struct Redactions {
    entries: Arc<RwLock<Vec<(String, String)>>>,
}

impl Redactions {
    /// Creates an empty set of redactions.
    ///
    /// # Returns
    ///
    /// The empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a value to redact, in its native and its other path separator form.
    ///
    /// # Arguments
    ///
    /// * `value` - The text to hide. Empty values are ignored.
    /// * `replacement` - The text that appears in its place, for example `<WOW_ROOT>`.
    pub fn add(&self, value: &str, replacement: &str) {
        if value.is_empty() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        guard.push((value.to_owned(), replacement.to_owned()));
        if value.contains('\\') {
            guard.push((value.replace('\\', "/"), replacement.to_owned()));
        } else if value.contains('/') {
            guard.push((value.replace('/', "\\"), replacement.to_owned()));
        }
    }

    /// Replaces every registered value in a text, longest values first.
    ///
    /// # Arguments
    ///
    /// * `text` - The text to clean.
    ///
    /// # Returns
    ///
    /// The text with every registered value replaced.
    pub fn apply(&self, text: &str) -> String {
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut sorted: Vec<&(String, String)> = guard.iter().collect();
        sorted.sort_by_key(|(needle, _)| std::cmp::Reverse(needle.len()));
        let mut out = text.to_owned();
        for (needle, replacement) in sorted {
            out = out.replace(needle.as_str(), replacement);
        }
        out
    }
}

/// Keeps the telemetry pipeline alive for the whole run and flushes it at the end.
#[derive(Debug)]
pub struct Telemetry {
    provider: SdkTracerProvider,
}

impl Telemetry {
    /// Flushes and stops the tracer provider. A failure is logged as `telemetry.shutdown_failed`.
    pub fn shutdown(self) {
        if let Err(error) = self.provider.shutdown() {
            tracing::warn!(event = "telemetry.shutdown_failed", error_message = %error);
        }
    }
}

/// Installs the global subscriber: the JSON layer and the OpenTelemetry layer. Call once per process.
///
/// Spans are created with random W3C trace and span ids. No exporter is attached yet, so the ids are produced and
/// logged but not sent anywhere.
///
/// # Arguments
///
/// * `log_file` - Optional file that receives the same JSON lines as stdout. Its parent folder is created.
/// * `redactions` - Shared set of values to hide from every line.
///
/// # Returns
///
/// The guard that keeps the provider alive.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the log file cannot be opened, and [`CliError::Telemetry`] when a global subscriber is
/// already installed.
pub fn init(log_file: Option<&Path>, redactions: Redactions) -> Result<Telemetry, CliError> {
    let provider = SdkTracerProvider::builder().build();
    let tracer = provider.tracer(TRACER_NAME);
    global::set_tracer_provider(provider.clone());
    global::set_text_map_propagator(TraceContextPropagator::new());

    let file = log_file.map(open_log_file).transpose()?;
    let json_layer = JsonLayer {
        file: Mutex::new(file),
        redactions,
    };
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(json_layer);
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|error| CliError::Telemetry(error.to_string()))?;
    Ok(Telemetry { provider })
}

/// Returns the W3C `traceparent` (and `tracestate`) headers of the current span, for outgoing HTTP requests.
///
/// # Returns
///
/// The headers as name and value pairs. Empty when no trace is active.
pub fn outgoing_headers() -> HashMap<String, String> {
    let context = tracing::Span::current().context();
    let mut headers = HashMap::new();
    global::get_text_map_propagator(|propagator| propagator.inject_context(&context, &mut headers));
    headers
}

/// Runs a named step inside its own span, logging `step.start`, then `step.end` with the duration, or `step.error`.
///
/// # Arguments
///
/// * `name` - The step name, for example `casc.open`.
/// * `body` - The work of the step.
///
/// # Returns
///
/// The value returned by `body`.
///
/// # Errors
///
/// Returns the error of `body` unchanged, after logging it.
pub fn step<T>(
    name: &'static str,
    body: impl FnOnce() -> Result<T, CliError>,
) -> Result<T, CliError> {
    run_step(name, None, body)
}

/// Runs a database step on the `maps` table for one map, logging `table` and `map_id` with its events.
///
/// Port of the Python importer's `telemetry.step("db.upsert", table="maps", map_id=map_id)`. Otherwise the same as
/// [`step`].
///
/// # Arguments
///
/// * `name` - The step name, for example `db.upsert`.
/// * `map_id` - The map whose `maps` row the step writes.
/// * `body` - The work of the step.
///
/// # Returns
///
/// The value returned by `body`.
///
/// # Errors
///
/// Returns the error of `body` unchanged, after logging it.
pub fn maps_step<T>(
    name: &'static str,
    map_id: i32,
    body: impl FnOnce() -> Result<T, CliError>,
) -> Result<T, CliError> {
    run_step(name, Some(map_id), body)
}

/// Shared body of [`step`] and [`maps_step`]: the span, the start, end and error events and the duration.
fn run_step<T>(
    name: &'static str,
    map_id: Option<i32>,
    body: impl FnOnce() -> Result<T, CliError>,
) -> Result<T, CliError> {
    let span = tracing::info_span!("step", step = name);
    let _entered = span.enter();
    let started = Instant::now();
    if let Some(map_id) = map_id {
        tracing::info!(event = "step.start", step = name, table = "maps", map_id);
    } else {
        tracing::info!(event = "step.start", step = name);
    }
    let outcome = body();
    let duration_ms = elapsed_ms(started);
    match (&outcome, map_id) {
        (Ok(_), Some(map_id)) => tracing::info!(
            event = "step.end",
            step = name,
            table = "maps",
            map_id,
            duration_ms
        ),
        (Ok(_), None) => tracing::info!(event = "step.end", step = name, duration_ms),
        (Err(error), Some(map_id)) => tracing::error!(
            event = "step.error",
            step = name,
            table = "maps",
            map_id,
            duration_ms,
            error_message = %error
        ),
        (Err(error), None) => tracing::error!(
            event = "step.error",
            step = name,
            duration_ms,
            error_message = %error
        ),
    }
    outcome
}

/// Milliseconds since `started`, rounded to one decimal, as the Python importer logs them.
///
/// # Arguments
///
/// * `started` - The start instant.
///
/// # Returns
///
/// The elapsed time in milliseconds.
pub fn elapsed_ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

/// Opens a log file for appending, creating its parent folder.
///
/// # Arguments
///
/// * `path` - The file to open.
///
/// # Returns
///
/// The open file handle.
///
/// # Errors
///
/// Returns [`CliError::Io`] when the folder or the file cannot be created.
fn open_log_file(path: &Path) -> Result<File, CliError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| io_error(path, source))
}

/// Wraps an I/O error with the path it concerns.
///
/// # Arguments
///
/// * `path` - The path of the operation.
/// * `source` - The underlying error.
///
/// # Returns
///
/// The [`CliError::Io`] value.
fn io_error(path: &Path, source: std::io::Error) -> CliError {
    CliError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Subscriber layer that writes one JSON object per event.
struct JsonLayer {
    file: Mutex<Option<File>>,
    redactions: Redactions,
}

impl<S: Subscriber> Layer<S> for JsonLayer {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let mut collected = FieldCollector::default();
        event.record(&mut collected);
        let metadata = event.metadata();
        let (trace_id, span_id) = current_ids();

        let event_name = collected
            .event
            .or(collected.message)
            .unwrap_or_else(|| metadata.name().to_owned());
        let mut line = String::with_capacity(192);
        line.push('{');
        push_json_pair(
            &mut line,
            "ts",
            &self.redact(Value::String(now_rfc3339())),
            true,
        );
        push_json_pair(
            &mut line,
            "level",
            &self.redact(Value::String(level_name(*metadata.level()).to_owned())),
            false,
        );
        push_json_pair(
            &mut line,
            "event",
            &self.redact(Value::String(event_name)),
            false,
        );
        push_json_pair(
            &mut line,
            "trace_id",
            &self.redact(trace_id.map_or(Value::Null, Value::String)),
            false,
        );
        push_json_pair(
            &mut line,
            "span_id",
            &self.redact(span_id.map_or(Value::Null, Value::String)),
            false,
        );
        for (key, value) in collected.fields {
            push_json_pair(&mut line, &key, &self.redact(value), false);
        }
        line.push('}');
        self.write_line(&line);
    }
}

/// Appends one `"key":value` entry to a JSON object buffer in emission order.
///
/// # Arguments
///
/// * `out` - The JSON object buffer being built.
/// * `key` - The object key name.
/// * `value` - The already-redacted JSON value.
/// * `is_first` - Whether this is the first entry in the object.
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

impl JsonLayer {
    /// Applies the redactions to every string of a JSON value.
    ///
    /// # Arguments
    ///
    /// * `value` - The record to clean.
    ///
    /// # Returns
    ///
    /// The cleaned record.
    fn redact(&self, value: Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.redactions.apply(&text)),
            Value::Array(items) => {
                Value::Array(items.into_iter().map(|item| self.redact(item)).collect())
            }
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, item)| (key, self.redact(item)))
                    .collect(),
            ),
            other => other,
        }
    }

    /// Writes one line to stdout and to the log file, flushing both.
    ///
    /// Write errors are dropped: a logger cannot report its own failure.
    ///
    /// # Arguments
    ///
    /// * `line` - The JSON text of one record, without a newline.
    fn write_line(&self, line: &str) {
        {
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            let _ = writeln!(handle, "{line}");
            let _ = handle.flush();
        }
        let mut guard = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(file) = guard.as_mut() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }
}

/// Collects the fields of one event: the `event` name, the `message`, and every other field as JSON.
#[derive(Default)]
struct FieldCollector {
    event: Option<String>,
    message: Option<String>,
    fields: Map<String, Value>,
}

impl FieldCollector {
    /// Stores one field value under its name.
    ///
    /// # Arguments
    ///
    /// * `field` - The field, whose name selects the destination.
    /// * `value` - The value to store.
    fn put(&mut self, field: &Field, value: Value) {
        match field.name() {
            "event" => self.event = text_of(&value),
            "message" => self.message = text_of(&value),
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

/// Returns the text of a string value, or `None` for any other kind.
///
/// # Arguments
///
/// * `value` - The JSON value.
///
/// # Returns
///
/// The text, or `None`.
fn text_of(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

/// Returns the trace id of the current OpenTelemetry span.
///
/// # Returns
///
/// The trace id as lowercase hexadecimal text, or `None` when no valid span is active.
pub(crate) fn current_trace_id() -> Option<String> {
    current_ids().0
}

/// Returns the trace id and span id of the current OpenTelemetry span, or `None` for each when no valid span is active.
///
/// # Returns
///
/// `(trace_id, span_id)` as lowercase hexadecimal text.
fn current_ids() -> (Option<String>, Option<String>) {
    let context = tracing::Span::current().context();
    let reference = context.span();
    let span_context = reference.span_context();
    if span_context.is_valid() {
        (
            Some(span_context.trace_id().to_string()),
            Some(span_context.span_id().to_string()),
        )
    } else {
        (None, None)
    }
}

/// The Python importer's level names: `debug`, `info`, `warning` and `error`.
///
/// # Arguments
///
/// * `level` - The tracing level of the event.
///
/// # Returns
///
/// The level name.
fn level_name(level: Level) -> &'static str {
    if level == Level::ERROR {
        "error"
    } else if level == Level::WARN {
        "warning"
    } else if level == Level::INFO {
        "info"
    } else {
        "debug"
    }
}

/// The current time as RFC 3339 with milliseconds and a `+00:00` offset, as the Python importer writes it.
///
/// # Returns
///
/// The timestamp text.
pub(crate) fn now_rfc3339() -> String {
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

/// Converts days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`.
///
/// # Arguments
///
/// * `days` - Days since the Unix epoch.
///
/// # Returns
///
/// The year, the month (1 to 12) and the day of the month (1 to 31).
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

#[cfg(test)]
mod tests {
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use tracing_subscriber::layer::SubscriberExt;

    use super::current_trace_id;

    #[test]
    fn inside_a_span_the_trace_id_is_32_lowercase_hex_characters() {
        let provider = SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));

        let (first, again) = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("work");
            let _entered = span.enter();
            (current_trace_id(), current_trace_id())
        });

        let id = first.expect("a trace id inside a span");
        assert_eq!(id.len(), 32);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(Some(id), again);
    }

    #[test]
    fn outside_any_span_there_is_no_trace_id() {
        assert_eq!(current_trace_id(), None);
    }

    #[test]
    fn redactions_replace_both_separator_forms_longest_first() {
        let redactions = super::Redactions::new();
        redactions.add(r"D:\data\client", "<WOW_ROOT>");
        redactions.add(r"D:\data", "<DATA>");
        let out = redactions.apply("open D:\\data\\client\\a and D:/data/client/b");
        assert_eq!(out, "open <WOW_ROOT>\\a and <WOW_ROOT>/b");
    }

    #[test]
    fn json_layer_emits_required_keys_in_order_and_redacts() {
        use std::fs;
        use std::sync::Mutex;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("wowmap_telemetry_test_{nanos}.log"));
        let file = super::open_log_file(&path).expect("open temp log");
        let redactions = super::Redactions::new();
        redactions.add("/secret/path", "<ROOT>");
        let subscriber = tracing_subscriber::registry().with(super::JsonLayer {
            file: Mutex::new(Some(file)),
            redactions,
        });

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(event = "test.event", detail = "/secret/path/file");
        });
        let text = fs::read_to_string(&path).expect("read temp log");
        let _ = fs::remove_file(&path);
        let line = text.lines().next().expect("one JSON line");
        let expected_keys = [
            "\"ts\":",
            "\"level\":",
            "\"event\":",
            "\"trace_id\":",
            "\"span_id\":",
            "\"detail\":",
        ];
        let mut last_pos = 0;
        for needle in expected_keys {
            let pos = line
                .find(needle)
                .unwrap_or_else(|| panic!("missing key {needle} in {line}"));
            assert!(pos >= last_pos, "key {needle} out of order in {line}");
            last_pos = pos + needle.len();
        }
        let parsed: serde_json::Value = serde_json::from_str(line).expect("valid json");
        assert_eq!(parsed["event"], "test.event");
        assert_eq!(parsed["detail"], "<ROOT>/file");
        assert!(!line.contains("/secret/path"));
    }
}
