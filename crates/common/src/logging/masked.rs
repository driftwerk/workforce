//! Every log line with its bank and financial identifiers masked
//! ([`crate::financial`]), wherever it goes: the formatted output, the
//! in-process buffer, Sentry and OTLP (DW-974).

use std::io::{self, Write};

use crate::financial;

/// A writer that masks each formatted event before passing it on.
pub struct Masking<W>(pub W);

impl<W: Write> Write for Masking<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match std::str::from_utf8(buf) {
            Ok(text) => self
                .0
                .write_all(financial::mask(text).as_bytes())
                .map(|()| buf.len()),
            Err(_) => self.0.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Standard output, masked.
pub(super) fn stdout() -> Masking<io::Stdout> {
    Masking(io::stdout())
}

/// Standard error, masked: for a process that logs there.
pub fn stderr() -> Masking<io::Stderr> {
    Masking(io::stderr())
}

/// Sentry's options with every event and breadcrumb masked before it is sent.
#[cfg(feature = "sentry")]
pub(super) fn sentry(mut options: sentry::ClientOptions) -> sentry::ClientOptions {
    use sentry::protocol::{Breadcrumb, Event};
    use std::sync::Arc;

    options.before_send = Some(Arc::new(|mut event: Event<'static>| {
        event.message = event.message.map(|m| financial::masked_text(&m));
        if let Some(entry) = event.logentry.as_mut() {
            entry.message = financial::masked_text(&entry.message);
        }
        event.exception.values.iter_mut().for_each(|e| {
            e.value = e.value.take().map(|v| financial::masked_text(&v));
        });
        event.extra.values_mut().for_each(|v| {
            financial::mask_json(v);
        });
        Some(event)
    }));
    options.before_breadcrumb = Some(Arc::new(|mut crumb: Breadcrumb| {
        crumb.message = crumb.message.map(|m| financial::masked_text(&m));
        crumb.data.values_mut().for_each(|v| {
            financial::mask_json(v);
        });
        Some(crumb)
    }));
    options
}

/// OTLP logs, every body and attribute masked as the tracing bridge sets it.
#[cfg(feature = "otel")]
pub(super) mod otel {
    use std::borrow::Cow;
    use std::time::SystemTime;

    use opentelemetry::logs::{AnyValue, LogRecord, Logger, LoggerProvider, Severity};
    use opentelemetry::{InstrumentationScope, Key, SpanId, TraceFlags, TraceId};
    use opentelemetry_sdk::logs::SdkLoggerProvider;

    use crate::financial;

    pub(in crate::logging) struct Provider(pub SdkLoggerProvider);

    impl LoggerProvider for Provider {
        type Logger = Masked<<SdkLoggerProvider as LoggerProvider>::Logger>;

        fn logger_with_scope(&self, scope: InstrumentationScope) -> Self::Logger {
            Masked(self.0.logger_with_scope(scope))
        }
    }

    pub(in crate::logging) struct Masked<T>(T);

    impl<L: Logger> Logger for Masked<L> {
        type LogRecord = Masked<L::LogRecord>;

        fn create_log_record(&self) -> Self::LogRecord {
            Masked(self.0.create_log_record())
        }

        fn emit(&self, record: Self::LogRecord) {
            self.0.emit(record.0)
        }

        fn event_enabled(&self, level: Severity, target: &str, name: Option<&str>) -> bool {
            self.0.event_enabled(level, target, name)
        }
    }

    impl<R: LogRecord> LogRecord for Masked<R> {
        fn set_event_name(&mut self, name: &'static str) {
            self.0.set_event_name(name)
        }

        fn set_target<T>(&mut self, target: T)
        where
            T: Into<Cow<'static, str>>,
        {
            self.0.set_target(target)
        }

        fn set_timestamp(&mut self, timestamp: SystemTime) {
            self.0.set_timestamp(timestamp)
        }

        fn set_observed_timestamp(&mut self, timestamp: SystemTime) {
            self.0.set_observed_timestamp(timestamp)
        }

        fn set_severity_text(&mut self, text: &'static str) {
            self.0.set_severity_text(text)
        }

        fn set_severity_number(&mut self, number: Severity) {
            self.0.set_severity_number(number)
        }

        fn set_body(&mut self, body: AnyValue) {
            self.0.set_body(masked(body))
        }

        fn add_attributes<I, K, V>(&mut self, attributes: I)
        where
            I: IntoIterator<Item = (K, V)>,
            K: Into<Key>,
            V: Into<AnyValue>,
        {
            self.0.add_attributes(
                attributes
                    .into_iter()
                    .map(|(k, v)| (k.into(), masked(v.into()))),
            )
        }

        fn add_attribute<K, V>(&mut self, key: K, value: V)
        where
            K: Into<Key>,
            V: Into<AnyValue>,
        {
            self.0.add_attribute(key, masked(value.into()))
        }

        fn set_trace_context(
            &mut self,
            trace_id: TraceId,
            span_id: SpanId,
            trace_flags: Option<TraceFlags>,
        ) {
            self.0.set_trace_context(trace_id, span_id, trace_flags)
        }
    }

    pub(in crate::logging) fn masked(value: AnyValue) -> AnyValue {
        match value {
            AnyValue::String(s) => AnyValue::String(financial::masked_text(s.as_str()).into()),
            AnyValue::ListAny(items) => {
                AnyValue::ListAny(Box::new(items.into_iter().map(masked).collect()))
            }
            AnyValue::Map(map) => AnyValue::Map(Box::new(
                map.into_iter().map(|(k, v)| (k, masked(v))).collect(),
            )),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_lines_are_masked() {
        let mut out = Masking(Vec::new());
        let line = b"paid to GB82 WEST 1234 5698 7654 32\n";
        assert_eq!(out.write(line).unwrap(), line.len());
        assert_eq!(String::from_utf8(out.0).unwrap(), "paid to •••• 5432\n");
    }

    #[cfg(feature = "otel")]
    #[test]
    fn exported_logs_are_masked() {
        use opentelemetry::logs::AnyValue;
        assert_eq!(
            otel::masked(AnyValue::from("card 4111 1111 1111 1111")),
            AnyValue::from("card •••• 1111")
        );
        assert_eq!(otel::masked(AnyValue::Int(4)), AnyValue::Int(4));
    }

    #[cfg(feature = "sentry")]
    #[test]
    fn sentry_events_are_masked() {
        let options = super::sentry(sentry::ClientOptions::new());
        let event = sentry::protocol::Event {
            message: Some("sort code 12-34-56".into()),
            ..Default::default()
        };
        let sent = (options.before_send.unwrap())(event).unwrap();
        assert_eq!(sent.message.as_deref(), Some("sort code ••-••-••"));
    }
}
