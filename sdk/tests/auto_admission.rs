//! Public plugin author API. A sync apply can install async services and an
//! async apply can install sync services. Inspect actual service and listener declarations.
use plugin_sdk::{
    host::{self, ChannelLimits, PluginBatch, QueueLimits, Target},
    prelude::*,
};
use std::{
    num::NonZeroUsize,
    task::{Context, Waker},
};
use tokio::sync::Semaphore;

#[service(key = "search", version = "1.0")]
trait Search {
    async fn read(&self, id: u64) -> Result<u64>;
}
struct Store(Semaphore);
impl Search for Store {
    async fn read(&self, id: u64) -> Result<u64> {
        self.0.acquire().await?.forget();
        Ok(id)
    }
}

mod plain {
    use super::*;
    #[plugin(
        name = "reader",
        provide(SearchService),
        provide_named(SearchService, "alias")
    )]
    pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        ctx.provide::<SearchService>(Store(Semaphore::new(0)))?;
        ctx.provide_named::<SearchService>("alias", Store(Semaphore::new(0)))
    }
}

mod in_order {
    use super::*;
    #[plugin(name = "reader", provide(SearchService), scheduling = Scheduling::SINGLE)]
    pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
        ctx.provide::<SearchService>(Store(Semaphore::new(0)))
    }
}

#[service(key = "mixed", version = "1.0")]
pub trait Mixed {
    async fn get(&self) -> Result<u64>;
    fn reset(&self) -> Result<()>;
}

#[event(topic = "audit", version = "1.0", dispatch = "emit", payload = u64)]
struct Audit;

#[event(topic = "notify", version = "1.0", dispatch = "parallel", payload = u64)]
struct Notify;

#[event(topic = "decide", version = "1.0", dispatch = "serial", payload = u64, result = u64)]
struct Decide;

#[event(topic = "around", version = "1.0", dispatch = "waterfall", asynchronous = true, payload = u64, result = u64)]
struct Around;

#[service(key = "sync", version = "1.0")]
pub trait SyncRead {
    fn read(&self) -> Result<u64>;
}

#[test]
fn infer_from_all_receiving_contracts_independently_of_apply_and_publishing() {
    let m = plain::plugin_manifest();
    let p = m.scheduling_declaration().unwrap();
    assert_eq!(p.execution, Execution::Async);
    assert_eq!(p.concurrency, Concurrency::Unlimited);
    assert_eq!(p.replication, Replication::Singleton);
    assert_eq!(m.clone().emits::<Audit>().scheduling_declaration(), Some(p));
    for typed in [
        m.clone().observes::<Audit>(),
        m.provide::<MixedService>(0),
        Manifest::new("mixed").provide::<MixedService>(0),
        Manifest::new("listener").observes::<Notify>(),
        Manifest::new("listener").observes::<Decide>(),
        Manifest::new("listener").observes::<Around>(),
        Manifest::new("mixed")
            .provide::<SyncReadService>(0)
            .observes::<Around>(),
    ] {
        assert_eq!(typed.scheduling_declaration(), Some(p));
        assert_eq!(
            typed
                .scheduling(Scheduling::SINGLE)
                .scheduling_declaration(),
            Some(Scheduling::SINGLE)
        );
    }
    for sync in [
        Manifest::new("sync").provide::<SyncReadService>(0),
        Manifest::new("listener").observes::<Audit>(),
        Manifest::new("outgoing").emits::<Notify>(),
    ] {
        assert_eq!(sync.scheduling_declaration(), None);
    }
    assert_eq!(
        in_order::plugin_manifest().scheduling_declaration(),
        Some(Scheduling::SINGLE)
    );
}

#[tokio::test]
async fn live_registration_infers_once_across_aliases_and_never_widens_single() {
    for serial in [true, false] {
        let mut b = host::builder();
        let slots = NonZeroUsize::new(3).unwrap();
        b.service_channel("reader", ChannelLimits::new(slots, QueueLimits::NONE));
        let k = b.build();
        let mut batch = PluginBatch::new();
        if serial {
            in_order::register(&mut batch).unwrap();
        } else {
            plain::register(&mut batch).unwrap();
        }
        batch.install(&k).unwrap();
        k.set_target("app", Target::from_ids(&["reader"])).unwrap();
        let h = k.service::<SearchService>("app").unwrap();
        let alias = k.service_named::<SearchService>("app", "alias");
        assert_eq!(alias.is_some(), !serial);
        let first = SearchService::bind(&h);
        let other = SearchService::bind(alias.as_ref().unwrap_or(&h));
        let mut calls = Vec::new();
        let width = if serial { 1 } else { slots.get() };
        for i in 0..=width {
            let s = if i % 2 == 0 { &first } else { &other };
            let mut future = Box::pin(s.read(i as u64));
            assert!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            calls.push(future);
        }
        let load = h.load().unwrap().unwrap();
        assert_eq!(
            (load.running, load.backpressured, load.rejected),
            (width, 1, 0)
        );
        if let Some(other) = &alias {
            assert_eq!(other.load().unwrap().unwrap(), load);
        }
        drop(calls);
        let load = h.load().unwrap().unwrap();
        assert_eq!((load.pending(), load.running), (0, 0));
    }
}

#[cfg(feature = "wire")]
#[test]
fn portable_manifest_reports_the_actual_handler_policy() {
    for (m, expected) in [
        (plain::plugin_manifest(), "unlimited"),
        (in_order::plugin_manifest(), "single"),
    ] {
        let json = plugin_sdk::plugin_json(&m, "reader", "1.0.0").unwrap();
        assert_eq!(json["scheduling"]["execution"], "async");
        assert_eq!(json["scheduling"]["concurrency"], expected);
        assert_eq!(json["scheduling"]["replication"], "singleton");
        assert_eq!(
            plugin_sdk::policy::plugin(json.get("scheduling")).unwrap(),
            m.scheduling_declaration().unwrap()
        );
    }
}
