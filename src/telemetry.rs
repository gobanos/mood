//! Logs to stderr (`RUST_LOG`, default `mood=warn`) and, when
//! `OTEL_EXPORTER_OTLP_ENDPOINT` is set, traces + logs over OTLP/HTTP
//! (`MOOD_OTEL_LOG`, default `mood=info`).

use std::io::{self, Write};
use std::sync::Mutex;
use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::warn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);
/// The SDK reports failed exports through its own targets.
const DEFAULT_STDERR: &str = "mood=warn,opentelemetry_sdk=warn,opentelemetry_otlp=warn";
const DEFAULT_OTEL: &str = "mood=info";
/// The final error: printed plainly by main, so only OTel takes it as an event.
pub const EXIT_TARGET: &str = "mood_exit";

pub struct Telemetry {
    providers: Option<(SdkTracerProvider, SdkLoggerProvider)>,
}

/// Stderr logs written while held, e.g. while the TUI owns the screen.
static HELD: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// Holds stderr logs until dropped, then prints them.
pub struct Hold(());

pub fn hold_stderr() -> Hold {
    *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    Hold(())
}

impl Drop for Hold {
    fn drop(&mut self) {
        let held = HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(bytes) = held {
            let _ = io::stderr().write_all(&bytes);
        }
    }
}

struct Stderr;

impl Write for Stderr {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match HELD.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            Some(held) => {
                held.extend_from_slice(buf);
                Ok(buf.len())
            }
            None => io::stderr().write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

pub fn init() -> Telemetry {
    let stderr_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(DEFAULT_STDERR))
        .add_directive(
            format!("{EXIT_TARGET}=off")
                .parse()
                .expect("valid directive"),
        );
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(|| Stderr)
        .with_filter(stderr_filter);

    let enabled = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok_and(|v| !v.trim().is_empty());
    let (providers, error) = if enabled {
        match providers() {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(e)),
        }
    } else {
        (None, None)
    };

    let (traces, logs) = match &providers {
        Some((tracer, logger)) => (
            Some(
                tracing_opentelemetry::layer()
                    .with_tracer(tracer.tracer("mood"))
                    .with_filter(otel_filter()),
            ),
            Some(OpenTelemetryTracingBridge::new(logger).with_filter(otel_filter())),
        ),
        None => (None, None),
    };

    tracing_subscriber::registry()
        .with(stderr)
        .with(traces)
        .with(logs)
        .init();
    if let Some(e) = error {
        warn!("OTel export disabled: {e:#}");
    }
    Telemetry { providers }
}

impl Telemetry {
    /// Flushes pending exports. Call before exiting.
    pub fn shutdown(self) {
        if let Some((tracer, logger)) = self.providers {
            if let Err(e) = tracer.shutdown_with_timeout(EXPORT_TIMEOUT) {
                warn!("OTel trace export: {e}");
            }
            if let Err(e) = logger.shutdown_with_timeout(EXPORT_TIMEOUT) {
                eprintln!("warning: OTel log export: {e}");
            }
        }
    }
}

fn otel_filter() -> EnvFilter {
    EnvFilter::try_from_env("MOOD_OTEL_LOG")
        .unwrap_or_else(|_| EnvFilter::new(DEFAULT_OTEL))
        .add_directive(
            format!("{EXIT_TARGET}=error")
                .parse()
                .expect("valid directive"),
        )
}

/// Endpoint and headers come from the standard `OTEL_EXPORTER_OTLP_*` variables.
fn providers() -> anyhow::Result<(SdkTracerProvider, SdkLoggerProvider)> {
    let mut resource = Resource::builder();
    if std::env::var_os("OTEL_SERVICE_NAME").is_none() {
        resource = resource.with_service_name("mood");
    }
    let resource = resource.build();

    let spans = SpanExporter::builder()
        .with_http()
        .with_timeout(EXPORT_TIMEOUT)
        .build()?;
    let tracer = SdkTracerProvider::builder()
        .with_batch_exporter(spans)
        .with_resource(resource.clone())
        .build();

    let logs = LogExporter::builder()
        .with_http()
        .with_timeout(EXPORT_TIMEOUT)
        .build()?;
    let logger = SdkLoggerProvider::builder()
        .with_batch_exporter(logs)
        .with_resource(resource)
        .build();
    Ok((tracer, logger))
}
