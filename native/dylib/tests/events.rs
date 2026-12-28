//! A resident SDK caller and a real, separately built service + Hook image.
//! Verify both directions against the real kernel, including a revision race.
#![cfg(feature = "services")]
#![recursion_limit = "256"]
mod support;
use plugin_abi::events::EventShape;
use plugin_dylib_host::{
    Host,
    services::{Contracts, Deployment, Description, Registered, Shape},
};
use plugin_sdk::{
    channel::{LocalService, WireService},
    host::{self, ComponentSelection, Target},
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use support::*;
include!("fixtures/event_contracts.rs");

#[service(key = "resident", version = "1.0")]
trait Resident {
    async fn call_hook(&self, ctx: &Ctx<'_, Call>, id: u64, asynchronous: bool) -> Result<String>;
}
#[derive(Default)]
struct Signals {
    opened: tokio::sync::Notify,
    release: tokio::sync::Notify,
    terminals: AtomicUsize,
    notices: AtomicUsize,
}
struct Caller(Arc<Signals>);
impl Resident for Caller {
    async fn call_hook(&self, c: &Ctx<'_, Call>, id: u64, asynchronous: bool) -> Result<String> {
        if !asynchronous {
            return c.waterfall::<Check>(&id, || {
                self.0.terminals.fetch_add(1, Ordering::Relaxed);
                Ok("done".into())
            });
        }
        c.waterfall_async::<Around>(&id, || {
            Box::pin(async {
                self.0.terminals.fetch_add(1, Ordering::Relaxed);
                if id == 0 {
                    self.0.opened.notify_one();
                    self.0.release.notified().await;
                }
                Ok("done".into())
            })
        })
        .await
    }
}

fn topic<E: plugin_sdk::Event>(mode: &str) -> EventShape {
    EventShape {
        topic: E::ID.name.into(),
        version: format!("{}.{}", E::ID.major, E::MINOR),
        mode: mode.into(),
        signature: E::SIGNATURE.into(),
        phase: None,
    }
}
fn description() -> Description {
    let mut d = Description::new("bridge");
    d.provide.push(Shape {
        affinity: Default::default(),
        key: PortService::KEY.into(),
        version: PortService::VERSION.into(),
        methods: PortService::ARITIES
            .iter()
            .map(|&(key, n)| (key.into(), n))
            .collect(),
        signatures: PortService::SIGNATURES
            .iter()
            .map(|&(k, v)| (k.into(), v.into()))
            .collect(),
    });
    let check = topic::<Check>("waterfall");
    let mut around = topic::<Around>("waterfall_async");
    d.observes = vec![topic::<Audit>("emit"), topic::<Record>("emit")];
    d.emits = d.observes.clone();
    d.emits.extend([
        topic::<Notify>("parallel"),
        topic::<Before>("bail"),
        topic::<Decide>("serial"),
        check.clone(),
        around.clone(),
    ]);
    around.phase = Some("around".into());
    d.hooks = vec![around, check];
    d
}
fn contracts() -> Contracts {
    let mut c = Contracts::new();
    c.add::<PortService>()
        .unwrap()
        .add_event::<Audit>()
        .unwrap()
        .add_event::<Record>()
        .unwrap()
        .add_event::<Notify>()
        .unwrap()
        .add_event::<Before>()
        .unwrap()
        .add_event::<Decide>()
        .unwrap()
        .add_event::<Check>()
        .unwrap()
        .add_hook_phase::<Around>("around")
        .unwrap();
    c
}

struct App {
    k: kernel::Kernel,
    h: Host,
    reg: Registered,
    signals: Arc<Signals>,
}
impl App {
    fn new() -> Self {
        let signals = Arc::new(Signals::default());
        let consume = signals.clone();
        let mut b = host::builder();
        host::register(
            &mut b,
            Manifest::new("resident")
                .provide::<ResidentService>(0)
                .emits::<Check>()
                .emits::<Around>()
                .observes::<Before>()
                .observes::<Decide>()
                .observes::<Notify>(),
            move |c| {
                let called = consume.clone();
                c.on_with_ctx::<Before>(|ctx, id| {
                    if *id == 8 && ctx.receiver::<u64>() != Some(id) {
                        return Err("receiver".into());
                    }
                    Ok(Some("bail".into()))
                })?;
                c.on_with_options::<Before>(
                    plugin_sdk::ListenerOptions {
                        prepend: true,
                        once: false,
                    },
                    |id| Ok((*id == 9).then(|| "first".into())),
                )?;
                c.on::<Decide>(|_| Box::pin(async { Ok(Some("serial".into())) }))?;
                c.on::<Notify>(move |_| {
                    let counter = called.clone();
                    Box::pin(async move {
                        counter.notices.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    })
                })?;
                c.provide::<ResidentService>(Caller(consume.clone()))
            },
        )
        .unwrap();
        let h = Host::new(BUDGET, 4, WAIT)
            .unwrap()
            .with_shared_runtime(1.try_into().unwrap());
        let reg = contracts()
            .resolve("bridge", description())
            .unwrap()
            .register(&mut b, &h)
            .unwrap();
        Self {
            k: b.build(),
            h,
            reg,
            signals,
        }
    }
    fn image(&self, path: &Path, config: &str) -> Deployment {
        // SAFETY: these fixtures contain no TLS or independent work.
        self.reg
            .select(SCOPE, unsafe { artifact(path, config).allow_shared() })
    }
    fn select(&self, d: &Deployment) -> Result<u64> {
        Ok(self
            .k
            .set_target(
                SCOPE,
                Target::new(&[ComponentSelection::new("resident"), d.selection()]),
            )?
            .revision)
    }
    async fn attempt(&self, id: u64) -> Result<String> {
        let handle = self.k.service::<PortService>(SCOPE).unwrap();
        tokio::time::timeout(WAIT, PortService::bind(&handle).attempt(id)).await?
    }
    async fn hook(&self, id: u64, async_hook: bool) -> Result<String> {
        let handle = self.k.service::<ResidentService>(SCOPE).unwrap();
        tokio::time::timeout(
            WAIT,
            ResidentService::bind(&handle).call_hook(id, async_hook),
        )
        .await?
    }
    async fn hold(&self) -> tokio::task::JoinHandle<Result<String>> {
        let caller = self.k.service::<ResidentService>(SCOPE).unwrap();
        let task =
            tokio::spawn(async move { ResidentService::bind(&caller).call_hook(0, true).await });
        tokio::time::timeout(WAIT, self.signals.opened.notified())
            .await
            .unwrap();
        task
    }
}

#[test]
fn unapproved_modes_versions_signatures_and_hook_phases_fail_before_loading() {
    let mut c = contracts();
    assert!(c.add_event::<Audit>().is_err());
    assert!(c.resolve("bridge", description()).is_ok());
    let mut bad = description();
    bad.hooks[0].phase = Some("after".into());
    assert!(c.resolve("bridge", bad).is_err());
    let mut bad = description();
    bad.hooks.remove(0);
    bad.observes.push(topic::<Around>("waterfall_async"));
    assert!(c.resolve("bridge", bad).is_err());
    let mut bad = description();
    bad.hooks[1].mode = "serial".into();
    assert!(c.resolve("bridge", bad).is_err());
    let mut bad = description();
    bad.emits[0].signature = "String -> ()".into();
    assert!(c.resolve("bridge", bad).is_err());
    let mut bad = description();
    bad.observes[0].version = "2.0".into();
    assert!(c.resolve("bridge", bad).is_err());
    let mut bad = description();
    bad.observes.push(topic::<Secret>("emit"));
    assert!(c.resolve("bridge", bad).is_err());
    let mut bad = description();
    bad.observes.push(topic::<Check>("waterfall"));
    assert!(c.resolve("bridge", bad).is_err());
}

#[tokio::test]
async fn switching_a_mixed_plugin_keeps_the_old_hook_pinned_until_next_finishes() -> Result<()> {
    let lab = Lab::new();
    let v1 = lab.build("event_image.rs", "v1");
    let v2 = lab.build("event_image.rs", "v2");
    let app = App::new();
    let first = app.image(&v1, "");
    app.select(&first)?;
    assert!(app.reg.requires_target());
    assert!(first.replace(artifact(&v2, "")).await.is_err());
    let old = app.h.report().live[0].inode.unwrap();
    assert_eq!(app.attempt(100).await?, "v1");
    let pending = app.hold().await;
    assert!(app.h.report().live[0].outstanding[2] > 0);
    app.select(&app.image(&v2, ""))?;
    assert!(mapped(old));
    assert_eq!(app.h.report().live.len(), 2);
    assert_eq!(app.attempt(100).await?, "v2");
    // The resident service is still busy with the first call. Dispatch the
    // next event from the new image, without changing any per-service budget.
    assert_eq!(app.attempt(10).await?, "v2:nested");
    app.signals.release.notify_one();
    assert_eq!(tokio::time::timeout(WAIT, pending).await???, "v1:done");
    collect(&app.k);
    assert!(!mapped(old));
    assert_eq!(app.hook(1, true).await?, "v2:done");
    assert_eq!(app.hook(1, false).await?, "v2:done");
    assert!(app.select(&app.image(&v1, "fail")).is_err());
    collect(&app.k);
    assert_eq!(app.h.report().live.len(), 1);
    assert_eq!(app.hook(1, true).await?, "v2:done");
    assert_eq!(app.attempt(100).await?, "v2");
    let pending = app.hold().await;
    app.k.set_target(SCOPE, Target::from_ids(&["resident"]))?;
    assert!(app.k.service::<PortService>(SCOPE).is_none());
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(app.hook(1, true).await?, "done");
    unload(&app.k, &app.h);
    Ok(())
}

#[tokio::test]
async fn both_directions_share_the_real_bus_and_dispose_every_registration() -> Result<()> {
    let lab = Lab::new();
    let path = lab.build("event_image.rs", "v1");
    let app = App::new();
    let live = app.image(&path, "");
    let rev = app.select(&live)?;
    assert_eq!(app.select(&live)?, rev);
    assert_eq!(app.attempt(1).await?, "v1/10");
    assert_eq!(app.attempt(2).await?, "v1/121");
    assert_eq!(app.attempt(2).await?, "v1/132");
    assert_eq!(app.attempt(3).await?, "v1/142");
    assert_eq!(app.attempt(4).await?, "v1/142");
    assert_eq!(app.attempt(2).await?, "v1/1152");
    assert_eq!(app.attempt(5).await?, "v1/1152");
    assert_eq!(app.attempt(2).await?, "v1/1162");
    assert_eq!(app.attempt(6).await?, "v1/1162");
    assert_eq!(app.attempt(7).await?, "v1/1162");
    assert_eq!(app.attempt(8).await?, "bail:serial:v1:sync:v1:async");
    assert_eq!(app.signals.notices.load(Ordering::Relaxed), 1);
    assert_eq!(app.attempt(9).await?, "first");
    assert_eq!(app.attempt(10).await?, "v1:nested");
    // Leave a live runtime listener for the kernel to withdraw.
    app.attempt(4).await?;
    unload(&app.k, &app.h);
    Ok(())
}

#[tokio::test]
async fn changing_one_scope_preserves_the_other_scopes_hook_and_once_state() -> Result<()> {
    let lab = Lab::new();
    let v1 = lab.build("event_image.rs", "v1");
    let v2 = lab.build("event_image.rs", "v2");
    let app = App::new();
    // Use the same image twice. "Global" must only skip the receiver filter,
    // never the kernel's scope boundary. Keep the peer's original handles.
    let peer = app.reg.select("other", artifact(&v1, ""));
    app.k.set_target(
        "other",
        Target::new(&[ComponentSelection::new("resident"), peer.selection()]),
    )?;
    let peer_inode = app.h.report().live[0].inode.unwrap();
    let port = app.k.service::<PortService>("other").unwrap();
    let caller = app.k.service::<ResidentService>("other").unwrap();
    app.select(&app.image(&v1, ""))?;
    assert_eq!(app.attempt(2).await?, "v1/111");
    assert_eq!(PortService::bind(&port).attempt(2).await?, "v1/111");
    app.attempt(4).await?;
    assert_eq!(app.attempt(2).await?, "v1/1122");
    assert_eq!(PortService::bind(&port).attempt(2).await?, "v1/122");
    app.select(&app.image(&v2, ""))?;
    collect(&app.k);
    assert_eq!(app.h.report().live.len(), 2);
    assert!(mapped(peer_inode));
    assert_eq!(app.hook(1, true).await?, "v2:done");
    assert_eq!(app.attempt(2).await?, "v2/111");
    app.k.set_target(SCOPE, Target::from_ids(&[]))?;
    collect(&app.k);
    assert_eq!(app.h.report().live.len(), 1);
    assert!(mapped(peer_inode));
    assert_eq!(
        ResidentService::bind(&caller).call_hook(1, true).await?,
        "v1:done"
    );
    assert_eq!(PortService::bind(&port).attempt(2).await?, "v1/133");
    app.k.set_target("other", Target::from_ids(&[]))?;
    unload(&app.k, &app.h);
    assert!(!mapped(peer_inode));
    Ok(())
}

#[tokio::test]
async fn a_denied_or_repeated_next_does_not_repeat_the_operation() -> Result<()> {
    let lab = Lab::new();
    let path = lab.build("event_image.rs", "v1");
    let app = App::new();
    app.select(&app.image(&path, ""))?;
    for asynchronous in [false, true] {
        let count = app.signals.terminals.load(Ordering::Relaxed);
        assert_eq!(app.hook(11, asynchronous).await?, "no");
        assert_eq!(app.signals.terminals.load(Ordering::Relaxed), count);
        assert!(app.hook(12, asynchronous).await.is_err());
        assert_eq!(app.signals.terminals.load(Ordering::Relaxed), count + 1);
    }
    assert!(app.hook(13, true).await.is_err());
    assert!(app.hook(77, false).await.is_err());
    assert!(app.hook(78, false).await.is_err());
    assert_eq!(app.hook(1, true).await?, "v1:done");
    unload(&app.k, &app.h);
    Ok(())
}

#[tokio::test]
async fn compact_handlers_share_the_existing_event_and_lifecycle_paths() -> Result<()> {
    let lab = Lab::new();
    let path = lab.build("compact.rs", "compact");
    let (business, mut cmd) = lab.compiler("compact.rs", "business");
    assert!(
        cmd.args(["--cfg", "business_ctx"])
            .status()
            .unwrap()
            .success()
    );
    let h = Host::new(BUDGET, 4, WAIT)?;
    let mut b = host::builder();
    let mut d = description();
    // Notify is explicit. The image registers Record before Audit,
    // but the inferred descriptor must still match Audit then Record.
    d.observes.insert(0, topic::<Notify>("parallel"));
    d.emits = vec![
        topic::<Around>("waterfall_async"),
        topic::<Audit>("emit"),
        topic::<Record>("emit"),
    ];
    d.hooks.truncate(1);
    let registration = contracts()
        .resolve("bridge", d)?
        .register_async(&mut b, &h)?;
    let deployment = registration.select(SCOPE, artifact(&path, ""));
    let shadowed = registration.select(SCOPE, artifact(&business, ""));
    let k = b.build();
    for deployment in [&deployment, &deployment, &shadowed] {
        k.set_target_async(SCOPE, Target::new(&[deployment.selection()]))
            .await?;
        {
            let handle = k.service::<PortService>(SCOPE).unwrap();
            let port = PortService::bind(&handle);
            assert_eq!(port.attempt(1).await?, "wrapped:11");
            assert_eq!(port.attempt(2).await?, "wrapped:12");
        }
        k.set_target_async(SCOPE, Target::new(&[])).await?;
    }
    unload(&k, &h);
    Ok(())
}
