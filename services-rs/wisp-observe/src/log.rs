//! Turns `tracing` events into the services' log lines: `[service] message {context}` on the console,
//! and the same content for Loki. Everything is redacted here, before it is written or queued.

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Number, Value, json};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};

use crate::Console;
use crate::loki::{Entry, Loki};
use crate::redact::{sanitize_context, sanitize_text};
use crate::registry::unix_nanos;

/// Distinct errors remembered, so each is reported to Loki as an aggregated error once.
const MAX_ERRORS: usize = 500;

/// The global subscriber. Spans are not recorded: neither service used any.
pub struct LogSubscriber {
    service: &'static str,
    debug: bool,
    console: Console,
    loki: Option<Arc<Loki>>,
    seen_errors: Mutex<VecDeque<u64>>,
    hasher: RandomState,
}

impl LogSubscriber {
    pub fn new(
        service: &'static str,
        debug: bool,
        console: Console,
        loki: Option<Arc<Loki>>,
    ) -> Self {
        Self {
            service,
            debug,
            console,
            loki,
            seen_errors: Mutex::default(),
            hasher: RandomState::new(),
        }
    }

    fn wants(&self, metadata: &Metadata<'_>) -> bool {
        if !metadata.is_event() {
            return false;
        }
        let most_verbose = match (is_own_module(module(metadata)), self.debug) {
            (true, true) => Level::DEBUG,
            (true, false) => Level::INFO,
            (false, _) => Level::ERROR,
        };
        *metadata.level() <= most_verbose
    }

    /// Whether this error is new among the last [`MAX_ERRORS`] distinct ones.
    fn is_new_error(&self, service: &str, message: &str) -> bool {
        let key = self.hasher.hash_one((service, message));
        let mut seen = self
            .seen_errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if seen.contains(&key) {
            return false;
        }
        if seen.len() == MAX_ERRORS {
            seen.pop_front();
        }
        seen.push_back(key);
        true
    }

    fn write(&self, metadata: &Metadata<'_>, fields: Fields) {
        let level = level_name(metadata.level());
        let service = logger_name(metadata).unwrap_or(self.service);
        let message = sanitize_text(&fields.message);
        // `logger.error` always had a context object, `{}` when the caller gave none.
        let context = (level == "error" || !fields.context.is_empty())
            .then(|| sanitize_context(fields.context));

        let mut line = format!("[{service}] {message}");
        if let Some(context) = &context {
            line.push(' ');
            line.push_str(&json!(context).to_string());
        }
        (self.console)(level, &line);

        let Some(loki) = &self.loki else {
            return;
        };
        let aggregated = (level == "error" && self.is_new_error(service, &message))
            .then(|| aggregated_error_line(&message, context.as_ref()));
        let nanos = unix_nanos();
        let push = |aggregated: bool, line: String| {
            loki.push(Entry {
                service: service.to_owned(),
                level,
                aggregated,
                nanos,
                line,
            });
        };
        push(false, log_line(&message, context));
        if let Some(line) = aggregated {
            push(true, line);
        }
    }
}

impl Subscriber for LogSubscriber {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.wants(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.wants(metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(if self.debug {
            LevelFilter::DEBUG
        } else {
            LevelFilter::INFO
        })
    }

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.write(event.metadata(), fields);
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        _ => "debug",
    }
}

fn module<'a>(metadata: &Metadata<'a>) -> &'a str {
    metadata.module_path().unwrap_or(metadata.target())
}

fn is_own_module(module: &str) -> bool {
    let krate = module.split("::").next().unwrap_or(module);
    krate.starts_with("wisp") || matches!(krate, "hosting_service" | "firehose_service")
}

/// An explicit `target:` in our own code, which stands for `createLogger(name)`.
/// The default target is the module path.
fn logger_name<'a>(metadata: &Metadata<'a>) -> Option<&'a str> {
    let (module, target) = (module(metadata), metadata.target());
    (is_own_module(module) && module != target).then_some(target)
}

fn event_type(message: &str) -> Option<&str> {
    let (name, _) = message.strip_prefix('[')?.split_once(']')?;
    (!name.is_empty()).then_some(name)
}

fn log_line(message: &str, context: Option<Map<String, Value>>) -> String {
    let mut line = json!({ "_msg": message, "message": message });
    if let Some(context) = context {
        line["context"] = context.into();
    }
    if let Some(event_type) = event_type(message) {
        line["eventType"] = event_type.into();
    }
    line.to_string()
}

/// The error tracker's shape: `stack` beside the context, and the error as `{name, message}` in it.
fn aggregated_error_line(message: &str, context: Option<&Map<String, Value>>) -> String {
    let mut context = context.cloned().unwrap_or_default();
    let stack = context.shift_remove("stack");
    if context.contains_key("error")
        && let Some(name) = context.shift_remove("errorName")
    {
        let message = context["error"].take();
        context["error"] = json!({ "name": name, "message": message });
    }
    let mut line = json!({ "_msg": message, "message": message });
    if let Some(stack) = stack {
        line["stack"] = stack;
    }
    if !context.is_empty() {
        line["context"] = context.into();
    }
    line["count"] = 1.into();
    line.to_string()
}

/// An event's message, and its other fields as the JSON context in the order they were written.
#[derive(Default)]
struct Fields {
    message: String,
    context: Map<String, Value>,
}

impl Fields {
    fn insert(&mut self, field: &Field, value: Value) {
        // `r#type = ..` is how a field named after a keyword is written.
        let name = field.name().trim_start_matches("r#");
        self.context.insert(name.to_owned(), value);
    }

    fn insert_text(&mut self, field: &Field, text: String) {
        match field.name() {
            "message" => self.message = text,
            // `context = %json!({..})` carries fields only known at run time.
            "context" => match serde_json::from_str(&text) {
                Ok(Value::Object(fields)) => self.context.extend(fields),
                _ => self.insert(field, text.into()),
            },
            _ => self.insert(field, text.into()),
        }
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.insert_text(field, format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert_text(field, value.to_owned());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, value.into());
    }

    /// Whole numbers print without a fraction, and NaN and infinities as `null`, as `JSON.stringify` does.
    fn record_f64(&mut self, field: &Field, value: f64) {
        const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
        let number = if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER {
            (value as i64).into()
        } else {
            Number::from_f64(value).map_or(Value::Null, Value::Number)
        };
        self.insert(field, number);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        let message = value.to_string();
        if field.name() != "error" {
            return self.insert(field, message.into());
        }
        let mut stack = format!("Error: {message}");
        let mut source = value.source();
        while let Some(cause) = source {
            stack.push_str(&format!("\n    caused by: {cause}"));
            source = cause.source();
        }
        self.context.insert("error".into(), message.into());
        self.context.insert("errorName".into(), "Error".into());
        if value.source().is_some() {
            self.context.insert("stack".into(), stack.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_modules_are_told_from_dependencies() {
        for own in [
            "wisp_store::s3",
            "wisp_at",
            "hosting_service::edge",
            "firehose_service",
        ] {
            assert!(is_own_module(own), "{own}");
        }
        for other in ["sqlx::query", "hyper_util::client", "jacquard", ""] {
            assert!(!is_own_module(other), "{other}");
        }
    }

    #[test]
    fn event_type_is_the_leading_tag() {
        assert_eq!(event_type("[Leader] Won"), Some("Leader"));
        assert_eq!(event_type("Won [Leader]"), None);
        assert_eq!(event_type("[] x"), None);
        assert_eq!(event_type("[Leader"), None);
    }

    #[test]
    fn an_error_is_new_again_once_500_others_displaced_it() {
        let subscriber = LogSubscriber::new("firehose-service", true, Arc::new(|_, _| {}), None);
        assert!(subscriber.is_new_error("a", "first"));
        assert!(!subscriber.is_new_error("a", "first"));
        assert!(subscriber.is_new_error("b", "first"));
        for i in 0..MAX_ERRORS - 1 {
            assert!(subscriber.is_new_error("a", &i.to_string()));
        }
        assert!(subscriber.is_new_error("a", "first"));
    }
}
