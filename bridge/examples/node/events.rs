//! Optional Cordis interoperability exercise. Dispatch actual ctx events in
//! both directions. Only the application owns these topic and service names.
use super::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[event(topic="probe/notice", version="1.0", dispatch="emit", payload=String)]
struct Notice;
#[event(topic="probe/fan", version="1.0", dispatch="parallel", payload=String)]
struct Fan;
#[event(topic="probe/color", version="1.0", dispatch="serial", payload=String, result=String)]
struct Color;
#[event(topic="probe/gate", version="1.0", dispatch="bail", payload=String, result=String)]
struct Gate;
#[event(topic="probe/answer", version="1.0", dispatch="serial", payload=String, result=bool)]
struct Answer;
#[event(topic="probe/nested", version="1.0", dispatch="serial", payload=String, result=Option<bool>)]
struct Nested;
#[event(topic="probe/js",version="1.0",dispatch="waterfall",asynchronous=true,payload=String,result=String)]
struct Js;
#[event(topic="probe/rust",version="1.0",dispatch="waterfall",asynchronous=true,payload=String,result=String)]
struct Rust;

#[service(key = "round", version = "1.0", wire)]
trait Round {
    async fn start(&self) -> Result<String>;
}
#[service(key = "probe", version = "1.0")]
trait Probe {
    async fn run(&self, ctx: &Ctx<'_, Call>, color: String) -> Result<()>;
}

#[derive(Clone, Default)]
struct Log {
    notices: Arc<Mutex<Vec<String>>>,
    parallel: Arc<AtomicUsize>,
}
impl Probe for Log {
    async fn run(&self, ctx: &Ctx<'_, Call>, color: String) -> Result<()> {
        for i in 0..3 {
            ctx.emit::<Notice>(&format!("rust-{i}"))?;
        }
        ctx.parallel::<Fan>(&"from-rust".to_owned()).await?;
        assert_eq!(
            ctx.serial::<Color>(&"color".into()).await?,
            Some(color.clone())
        );
        assert_eq!(ctx.serial::<Color>(&"none".into()).await?, None);
        assert_eq!(ctx.bail::<Gate>(&"stop".into())?, Some(color.clone()));
        assert_eq!(ctx.bail::<Gate>(&"go".into())?, None);
        let hits = AtomicUsize::new(0);
        for (action, expected) in [
            ("deny", "blocked".to_owned()),
            ("go", format!("{color}(local)")),
        ] {
            let result = ctx
                .waterfall_async::<Js>(&action.into(), || {
                    Box::pin(async {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok("local".into())
                    })
                })
                .await?;
            assert_eq!(result, expected);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // Executes in the JS root. Its listeners call back to the Rust bus.
        assert_eq!(ctx.round().start().await?, "remote checked");
        assert_eq!(self.parallel.swap(0, Ordering::SeqCst), 2);
        tokio::time::timeout(Duration::from_secs(3), async {
            while self.notices.lock().unwrap().len() < 6 {
                tokio::task::yield_now().await
            }
        })
        .await?;
        assert_eq!(
            std::mem::take(&mut *self.notices.lock().unwrap()),
            ["rust-0", "rust-1", "rust-2", "js-0", "js-1", "js-2"]
        );
        Ok(())
    }
}

fn enabled() -> bool {
    std::env::var_os("AIOS_BRIDGE_JS_EVENTS").is_some()
}
pub fn prepare(b: &mut NodeBuilder, base: Target) -> Result<Target> {
    if !enabled() {
        return Ok(base);
    }
    b.peer("edge")
        .import::<RoundService>("edge.round")?
        .send_event::<Notice>()?
        .receive_event::<Notice>()?
        .send_parallel::<Fan>()?
        .receive_parallel::<Fan>()?
        .send_serial::<Color>()?
        .send_bail::<Gate>()?
        .receive_serial::<Answer>()?
        .receive_serial::<Nested>()?
        .send_waterfall::<Js>()?
        .receive_waterfall::<Rust>()?;
    let log = Log::default();
    let writer = log.clone();
    host::register(
        b.kernel(),
        Manifest::new("observe")
            .observes::<Notice>()
            .observes::<Fan>()
            .observes::<Answer>()
            .observes::<Nested>()
            .observes::<Rust>(),
        move |ctx| {
            let capture = writer.clone();
            ctx.on::<Notice>(move |msg| {
                capture.notices.lock().unwrap().push(msg.clone());
                Ok(())
            })?;
            let capture = writer.clone();
            ctx.on::<Fan>(move |_| {
                let capture = capture.clone();
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    capture.parallel.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            })?;
            ctx.on::<Answer>(|msg| Box::pin(async move { Ok(Some(msg == "allow")) }))?;
            ctx.on::<Nested>(|msg| {
                Box::pin(async move { Ok(Some((msg == "false").then_some(false))) })
            })?;
            ctx.on::<Rust>(|step| {
                Box::pin(async move {
                    if step.payload == "deny" {
                        return Ok("veto".to_owned());
                    }
                    Ok(format!("rust({})", step.next().await?))
                })
            })?;
            Ok(())
        },
    )?;
    host::register(
        b.kernel(),
        Manifest::new("inspect")
            .inject::<RoundService>(0)
            .provide::<ProbeService>(0)
            .emits::<Notice>()
            .emits::<Fan>()
            .emits::<Color>()
            .emits::<Gate>()
            .emits::<Js>(),
        move |ctx| ctx.provide::<ProbeService>(log.clone()),
    )?;
    Ok(base.with_components(&[
        host::ComponentSelection::new("observe"),
        host::ComponentSelection::new("inspect"),
    ]))
}

pub async fn check(node: &Node, color: &str) -> Result<()> {
    if enabled() {
        let service = node
            .kernel()
            .service::<ProbeService>(node.scope())
            .ok_or("missing event probe")?;
        ProbeService::bind(&service).run(color.to_owned()).await?;
        println!(
            "PASS Rust ↔ Cordis {color}: emit, parallel, serial, async waterfall and veto, bail"
        );
    }
    Ok(())
}
