//! Log routing is scoped through ctx.extend. No process-global mutable logger,
//! implicit cross-tenant subscription, unbounded buffer or background thread.
use crate::LogContext as Context;
use crate::{Call, Cleanup, Ctx, EffectDisposer, Result, Setup};
use std::{
    fmt::Display,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug)]
pub struct LogRecord<'a> {
    pub instance: &'a Context,
    pub name: &'a str,
    pub level: LogLevel,
    pub message: &'a str,
}
type Sink = dyn for<'a> Fn(&LogRecord<'a>) + Send + Sync + 'static;

/// The host can supply one output per product, plugin or derived context.
/// A cloned configuration shares the same authorized subscriber set.
#[derive(Clone)]
pub struct Logging {
    level: LogLevel,
    primary: Arc<Sink>,
    subscribers: Arc<Mutex<Vec<Arc<Sink>>>>,
}
impl Logging {
    pub fn new(
        level: LogLevel,
        sink: impl for<'a> Fn(&LogRecord<'a>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            level,
            primary: Arc::new(sink),
            subscribers: Arc::default(),
        }
    }
    pub fn with_level(&self, level: LogLevel) -> Self {
        Self {
            level,
            ..self.clone()
        }
    }
}
pub struct Logger<'a> {
    instance: Context,
    name: &'a str,
    output: Option<&'a Logging>,
}
impl<'a> Logger<'a> {
    pub fn named<'b>(&self, name: &'b str) -> Logger<'b>
    where
        'a: 'b,
    {
        Logger {
            instance: self.instance.clone(),
            name,
            output: self.output,
        }
    }
    pub fn enabled(&self, level: LogLevel) -> bool {
        level >= self.output.map_or(LogLevel::Info, |output| output.level)
    }
    pub fn log(&self, level: LogLevel, message: impl Display) {
        if !self.enabled(level) {
            return;
        }
        let Some(output) = self.output else {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "[{:?}] [{}] {}",
                level,
                self.name,
                message
            );
            return;
        };
        let message = message.to_string();
        let record = LogRecord {
            instance: &self.instance,
            level,
            name: self.name,
            message: &message,
        };
        let other = output.subscribers.lock().expect("log exporters").clone();
        for sink in std::iter::once(&output.primary).chain(other.iter()) {
            // An exporter failure must not abort the calling service or the
            // remaining exporters. The host owns sink-specific diagnostics.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(&record)));
        }
    }
    pub fn debug(&self, message: impl Display) {
        self.log(LogLevel::Debug, message)
    }
    pub fn info(&self, message: impl Display) {
        self.log(LogLevel::Info, message)
    }
    pub fn warn(&self, message: impl Display) {
        self.log(LogLevel::Warn, message)
    }
    pub fn error(&self, message: impl Display) {
        self.log(LogLevel::Error, message)
    }
}
macro_rules! logger {
    ($phase:ty) => {
        impl Ctx<'_, $phase> {
            pub fn logger(&self) -> Logger<'_> {
                let instance: Context = self.instance_id().to_owned();
                Logger {
                    name: instance.component(),
                    instance,
                    output: self.meta::<Logging>(),
                }
            }
        }
    };
}
logger!(Setup);
logger!(Call);
logger!(Cleanup);
impl Ctx<'_, Setup> {
    /// Register a second output on an explicitly shared logging context.
    /// The owning activation removes it as a normal reversible effect.
    pub fn log_exporter(
        &mut self,
        output: impl for<'a> Fn(&LogRecord<'a>) + Send + Sync + 'static,
    ) -> Result<EffectDisposer> {
        let subscribers = self
            .meta::<Logging>()
            .ok_or("no logger in this context")?
            .subscribers
            .clone();
        let sink: Arc<Sink> = Arc::new(output);
        self.effect(move || {
            subscribers
                .lock()
                .expect("log exporters")
                .push(sink.clone());
            Ok(move || {
                subscribers
                    .lock()
                    .expect("log exporters")
                    .retain(|v| !Arc::ptr_eq(v, &sink));
                Ok(())
            })
        })
    }
}
