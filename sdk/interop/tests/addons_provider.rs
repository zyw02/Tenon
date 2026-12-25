#[path = "addons_api.rs"]
pub mod api;
use api::{Counter, Current, Formatter, FormatterService, Mode};
use plugin_sdk::prelude::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use std::time::Duration;

#[service(key = "alarms", version = "1.0", wire)]
pub trait Alarms {
    async fn edit(&self, ctx: &Ctx<'_, Call>, op: String) -> Result<String>;
}

struct Store;
impl Formatter for Store {
    async fn read(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        assert_eq!(ctx.meta::<u32>(), Some(&11));
        assert_eq!(ctx.meta::<String>(), None);
        assert!(ctx.deadline().is_some());
        assert!(!ctx.cancelled());
        assert!(ctx.instance_id().same_instance(&ctx.plugin_instance()));
        let caller = ctx.caller().ok_or("missing caller")?.component();
        ctx.timeout(Duration::from_millis(1)).await?;
        Ok(format!("{}:{}", caller, ctx.resolve_intercept::<Mode>()?))
    }
    async fn text(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        Ok(format!(
            "{}:{}",
            ctx.component(),
            ctx.resolve_intercept::<Mode>()?
        ))
    }
}
struct Manager {
    mixin: plugin_sdk::Mixin,
    clock: Timer,
    debounced: Scheduled<usize>,
    throttled: Scheduled<usize>,
    count: Arc<[AtomicUsize; 4]>,
}
impl Alarms for Manager {
    async fn edit(&self, ctx: &Ctx<'_, Call>, op: String) -> Result<String> {
        match op.as_str() {
            "revoke" => {
                assert!(self.mixin.dispose());
                assert!(!self.mixin.dispose());
                assert!(self.clock.dispose());
                assert!(self.clock.is_disposed());
                assert!(
                    !ctx.get_effects()
                        .iter()
                        .any(|item| item.label.starts_with("ctx."))
                );
                return Ok("revoked".into());
            }
            "arm" => {
                self.debounced.trigger(2)?;
                self.debounced.trigger(5)?;
                self.throttled.trigger(7)?;
                self.throttled.trigger(9)?;
                return Ok("armed".into());
            }
            "stop" => {
                self.debounced.dispose();
                self.throttled.dispose();
                assert!(!self.debounced.trigger(10)?);
                assert!(!self.throttled.trigger(10)?);
                let live: Vec<_> = ctx
                    .get_effects()
                    .into_iter()
                    .map(|item| item.label)
                    .filter(|label| label.starts_with("ctx."))
                    .collect();
                assert_eq!(live, ["ctx.interval()"]);
            }
            _ => (),
        }
        Ok(format!(
            "{}/{}/{}/{}",
            self.count[0].load(SeqCst),
            self.count[1].load(SeqCst) > 0,
            self.count[2].load(SeqCst),
            self.count[3].load(SeqCst)
        ))
    }
}
#[plugin(
    name = "formatters",
    provide(FormatterService, AlarmsService, Counter, Current)
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    use std::sync::atomic::AtomicU32;
    let id = ctx.plugin_instance().clone();
    let value = Arc::new(AtomicU32::new(17));
    let getter = value.clone();
    let setter = value.clone();
    assert!(ctx.accessor::<Counter>(Accessor::new(|_| Ok(0))).is_err());
    assert!(
        ctx.accessor::<Current>(Accessor::new(|_| Ok(0)).with_set(|_, _| Ok(())))
            .is_err()
    );
    ctx.accessor::<Counter>(
        Accessor::new(move |c| {
            assert!(id.same_instance(&c.instance_id()));
            Ok(getter.load(SeqCst))
        })
        .with_set(move |_, n| {
            setter.store(n, SeqCst);
            Ok(())
        }),
    )?;
    ctx.accessor_with_handle::<Current>(Accessor::new(move |_| Ok(value.load(SeqCst))))?;
    let events = Arc::new(AtomicUsize::new(0));
    let other = events.clone();
    let logging = Logging::new(LogLevel::Info, move |record| {
        if record.instance.component() == "formatters" {
            other.fetch_add(1, SeqCst);
        }
    });
    let mut log = ctx.extend(logging);
    let other = events.clone();
    log.log_exporter(move |record| {
        if record.name == "formatter" {
            other.fetch_add(1, SeqCst);
        }
    })?;
    log.logger().debug("below threshold");
    log.logger().named("formatter").info("preparing");
    assert_eq!(events.load(SeqCst), 2);
    log.defer(move |c| {
        assert_eq!(c.instance_id().component(), "formatters");
        assert_eq!(events.load(SeqCst), 4);
        Ok(())
    });
    log.defer_async(|c| {
        Box::pin(async move {
            c.logger().named("formatter").info("closing");
            Ok(())
        })
    });
    drop(log);
    let count = Arc::new(std::array::from_fn(|_| AtomicUsize::new(0)));
    let c = count.clone();
    ctx.timeout(
        move || {
            c[0].fetch_add(1, SeqCst);
            Ok(())
        },
        Duration::from_millis(5),
    )?;
    let c = count.clone();
    let clock = ctx.interval(
        move || {
            c[1].fetch_add(1, SeqCst);
            Ok(())
        },
        Duration::from_millis(5),
    )?;
    let c = count.clone();
    let debounced = ctx.debounce(
        move |n| {
            c[2].store(n, SeqCst);
            Ok(())
        },
        Duration::from_millis(10),
    )?;
    let c = count.clone();
    let throttled = ctx.throttle(
        move |n| {
            c[3].store(n, SeqCst);
            Ok(())
        },
        Duration::from_secs(1),
        true,
    )?;
    let labels: Vec<_> = ctx
        .get_effects()
        .into_iter()
        .map(|item| item.label)
        .filter(|label| label.starts_with("ctx."))
        .collect();
    assert_eq!(
        labels,
        [
            "ctx.timeout()",
            "ctx.interval()",
            "ctx.debounce()",
            "ctx.throttle()"
        ]
    );
    assert!(ctx.mixin::<FormatterService>(Store, &["bogus"]).is_err());
    let mixin = ctx
        .extend(11u32)
        .mixin::<FormatterService>(Store, &["short"])?;
    ctx.provide::<AlarmsService>(Manager {
        mixin,
        clock,
        debounced,
        throttled,
        count,
    })
}
