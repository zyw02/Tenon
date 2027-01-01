extern crate plugin_abi as plugin_sdk;

include!("text_service_ctx.rs");

#[plugin(name = "text-provider", provide(TextService), scheduling = Scheduling::default())]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<TextService>(Store(ctx.config().into()))
}

struct Store(std::path::PathBuf);
impl Text for Store {
    async fn read_value(&self, ctx: &Ctx<'_, Call>, n: u64) -> Result<String> {
        if n == 0 {
            // Deliberately hold a single poll on the independent owner lane.
            // The watchdog only keeps a failed test from wedging the process.
            let start = std::time::Instant::now();
            std::fs::write(self.0.join("entered"), b"").map_err(|e| e.to_string())?;
            while !self.0.join("exit").exists() {
                if start.elapsed() > std::time::Duration::from_secs(10) {
                    return Err("test owner watchdog".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            std::fs::write(self.0.join("exited"), b"").map_err(|e| e.to_string())?;
        }
        if n == 2 {
            let at = ctx.deadline().ok_or("missing request deadline")?;
            std::fs::write(self.0.join("polling"), b"").map_err(|e| e.to_string())?;
            let mut first = true;
            std::future::poll_fn(|cx| {
                if first {
                    first = false;
                    // Cross the exact bound inside one poll and ask for
                    // another poll before the caller can send cancellation.
                    std::thread::sleep(at.saturating_duration_since(std::time::Instant::now()));
                    cx.waker().wake_by_ref();
                    return std::task::Poll::Pending;
                }
                std::task::Poll::Ready(())
            })
            .await;
            std::fs::write(self.0.join("late"), b"").map_err(|e| e.to_string())?;
        }
        Ok(n.to_string())
    }
}
