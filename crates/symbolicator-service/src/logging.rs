use sentry::integrations::tracing::{ErrorLayer, LogLayer, SpanLayer};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::time::UtcTime;
use tracing_subscriber::fmt::{self, MakeWriter};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Layer};

/// Captures spans and logs at INFO and above, and events at ERROR.
pub fn sentry_layer<S>() -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    SpanLayer::new()
        .with_filter(LevelFilter::INFO)
        .and_then(ErrorLayer::new().with_filter(LevelFilter::ERROR))
        .and_then(LogLayer::new().with_filter(LevelFilter::INFO))
}

pub fn json_subscriber<W>(
    env_filter: &str,
    make_writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let fmt_layer = fmt::layer()
        .with_timer(UtcTime::rfc_3339())
        .with_target(true)
        .json()
        .flatten_event(true)
        .with_current_span(true)
        .with_span_list(true)
        .with_file(true)
        .with_line_number(true)
        .log_internal_errors(true)
        .with_writer(make_writer);

    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(sentry_layer())
        .with(EnvFilter::new(env_filter))
}

#[cfg(test)]
mod tests {
    use std::io::Seek as _;

    use super::*;

    #[test]
    fn test_json_subscriber() {
        let mut output = tempfile::tempfile().unwrap();
        let subscriber = json_subscriber("info", output.try_clone().unwrap());

        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!("filtered out");
            tracing::info!("logging started");
        });

        output.rewind().unwrap();
        let event: serde_json::Value = serde_json::from_reader(output).unwrap();
        assert_eq!(event["level"], "INFO");
        assert_eq!(event["message"], "logging started");
    }
}
