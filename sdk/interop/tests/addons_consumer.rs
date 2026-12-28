#[cfg(test)]
use super::addons_provider::api;
use plugin_sdk::prelude::*;
#[cfg(not(test))]
#[path = "addons_api.rs"]
mod api;
use api::*;
use std::time::Duration;

#[service(key = "render", version = "1.0", wire)]
pub trait Render {
    async fn output(&self, ctx: &Ctx<'_, Call>, op: String) -> Result<String>;
}
struct Consumer(TaskScope<'static>);
impl Render for Consumer {
    async fn output(&self, ctx: &Ctx<'_, Call>, op: String) -> Result<String> {
        let meta = ctx.extend("private".to_owned());
        let limited = meta.with_timeout(Duration::from_secs(2));
        let charge = limited.with_payload_bytes(20);
        let outer = charge.intercept::<Mode>("outer".into());
        let inner = outer.intercept::<Mode>("inner".into());
        assert_eq!(inner.meta::<String>().map(String::as_str), Some("private"));
        match op.as_str() {
            "scoped" => {
                let l = ctx.with_timeout(Duration::from_secs(1));
                let tasks = l.task_scope()?;
                let child = tasks.child()?;
                assert!(!self.0.status().closed);
                let result = child
                    .run(|signal| async move {
                        assert!(signal.deadline().is_some());
                        assert!(!signal.is_cancelled());
                        42
                    })
                    .await?;
                assert_eq!(tasks.status().peak_outstanding, 1);
                assert_eq!(tasks.status().outstanding, 0);
                assert_eq!(tasks.load().peak_running, 1);
                child.cancel_and_wait().await;
                assert!(child.status().cancelled);
                assert!(child.run(|_| async { 0 }).await.is_err());
                tasks.join().await;
                assert!(tasks.status().closed);
                Ok(result.to_string())
            }
            "edit" => {
                let before = ctx.counter().get_async().await?;
                // Constructing and dropping an unpolled call must not edit the provider.
                drop(ctx.counter().set_async(0));
                assert_eq!(ctx.current().get_async().await?, before);
                ctx.counter().set_async(before + 1).await?;
                Ok(format!("{before}/{}", ctx.current().get_async().await?))
            }
            "alias" => inner.short().await,
            "raw" => outer.formatter().text().await,
            "expired" => {
                let late = inner.with_timeout(Duration::ZERO);
                assert!(late.say().await.is_err());
                assert!(late.sleep(Duration::ZERO).await.is_err());
                Ok("expired".into())
            }
            "wait" => {
                // Drop a pending wait, then use the same call for another timer.
                {
                    let mut wait = std::pin::pin!(ctx.sleep(Duration::from_secs(60)));
                    std::future::poll_fn(|cx| {
                        assert!(wait.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                }
                let mut ticks = inner.interval(Duration::from_millis(1))?;
                ticks.next().await?;
                inner.sleep(Duration::from_millis(1)).await?;
                Ok("awake".into())
            }
            _ => inner.say().await,
        }
    }
}
#[plugin(
    name = "renderer",
    inject(FormatterService, Counter, Current),
    provide(RenderService)
)]
pub async fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    assert!(ctx.get("unrelated")?.is_none());
    let tasks = ctx.task_scope()?;
    ctx.provide::<RenderService>(Consumer(tasks))
}
