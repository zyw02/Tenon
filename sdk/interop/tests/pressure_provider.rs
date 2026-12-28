//! No explicit scheduling on either side. Measure actual overlapping calls
//! inside one service object, rather than the number of futures submitted.
include!("pressure_api.rs");
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

#[derive(Default)]
struct Provider {
    delay: Duration,
    active: AtomicUsize,
    first: AtomicUsize,
    peak: AtomicUsize,
    done: AtomicUsize,
}

struct Active<'a>(&'a AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

impl Probe for Provider {
    async fn echo(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<u64> {
        let active = self.active.fetch_add(1, SeqCst) + 1;
        let _guard = Active(&self.active);
        if self.done.load(SeqCst) == 0 {
            self.first.fetch_max(active, SeqCst);
        }
        self.peak.fetch_max(active, SeqCst);
        ctx.sleep(self.delay).await?;
        self.done.fetch_add(1, SeqCst);
        Ok(id)
    }
    async fn count(&self) -> Result<Vec<u64>> {
        Ok([&self.done, &self.first, &self.peak, &self.active]
            .map(|x| x.load(SeqCst) as u64)
            .to_vec())
    }
}

#[plugin(name = "provider", provide(ProbeService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let config = ctx.config_as::<plugin_sdk::Value>()?;
    ctx.provide::<ProbeService>(Provider {
        delay: Duration::from_millis(config["delay_ms"].as_u64().unwrap_or(10)),
        ..Default::default()
    })
}
