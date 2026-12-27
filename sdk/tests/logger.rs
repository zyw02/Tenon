use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{Arc, Mutex};
#[service(key = "probe", version = "1.0")]
trait Probe {
    fn run(&self, ctx: &Ctx<'_, Call>) -> Result<()>;
}
struct Reporter;
impl Probe for Reporter {
    fn run(&self, c: &Ctx<'_, Call>) -> Result<()> {
        c.logger().debug("suppressed");
        let audit = c.logger().named("audit");
        audit.warn("observed");
        Ok(())
    }
}
#[tokio::test]
async fn scoped_exporters_follow_owners_and_respect_level_and_origin() {
    let rows = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::new(Mutex::new(None));
    let (capture, secondary, copy) = (rows.clone(), rows.clone(), saved.clone());
    let sink = Logging::new(LogLevel::Info, move |entry| {
        capture.lock().unwrap().push(format!(
            "{}:{}:{}",
            entry.instance.scope(),
            entry.name,
            entry.message
        ));
    });
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("reporter").provide::<ProbeService>(0),
        move |c| {
            let mut c = c.extend(sink.clone());
            c.provide::<ProbeService>(Reporter)?;
            let rows = secondary.clone();
            *copy.lock().unwrap() = Some(c.plugin(move |body| {
                let rows = rows.clone();
                body.log_exporter(move |event| rows.lock().unwrap().push(event.name.to_string()))?;
                Ok(())
            })?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["reporter"]))
        .unwrap();
    let handle = k.service::<ProbeService>("app").unwrap();
    ProbeService::bind(&handle).run().unwrap();
    let fiber = saved.lock().unwrap().take().unwrap();
    fiber.dispose_async().await.unwrap();
    ProbeService::bind(&handle).run().unwrap();
    assert_eq!(
        *rows.lock().unwrap(),
        ["app:audit:observed", "audit", "app:audit:observed"]
    );
}
