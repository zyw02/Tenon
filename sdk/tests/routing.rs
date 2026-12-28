#![cfg(feature = "wire")]
//! A host can supply both named capabilities using just the SDK.
//! This fixture has no transport, storage or application-level record of owners.
use plugin_sdk::{
    affinity::{Admission, Binding, BindingKey, Principal},
    host::{self, Target},
    prelude::*,
    routing::{
        Candidate, Discovery, DiscoveryService, InstanceId, Snapshot, SnapshotCoverage,
        SnapshotObservation,
    },
};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{Notify, watch};

fn member(name: &str, draining: bool) -> Candidate {
    Candidate {
        instance: InstanceId::from_host(name.into()),
        draining,
        running: 0,
        queued: 0,
        available: 1,
        queue_handoffs: 0,
        queue_wait_us: 0,
        peak_queue_wait_us: 0,
    }
}

#[test]
fn membership_and_probe_changes_are_independent_of_load() {
    let view = Snapshot {
        revision: 2,
        candidates: vec![member("a", false)],
        unconfirmed: 0,
        observation: None,
    };
    let mut next = view.clone();
    next.revision += 1;
    next.candidates[0].running = 1;
    next.candidates[0].available = 0;
    assert!(next.same_members(&view));
    next.unconfirmed = 1;
    assert!(!next.same_members(&view));
    next.unconfirmed = 0;
    next.candidates[0].draining = true;
    assert!(!next.same_members(&view));
    assert!(next.accepting().next().is_none());
    next.candidates[0] = member("b", false);
    assert!(!next.same_members(&view));
}

#[test]
fn old_snapshots_and_scoped_observations_share_the_wire_shape() -> Result<()> {
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Legacy {
        revision: u64,
        candidates: Vec<Candidate>,
        unconfirmed: usize,
    }

    let original = serde_json::json!({"revision":1,"candidates":[],"unconfirmed":0});
    let mut current: Snapshot = serde_json::from_value(original.clone())?;
    assert!(!current.complete());
    assert_eq!(serde_json::to_value(&current)?, original);
    current.observation = Some(SnapshotObservation::from_host(
        "router-a",
        SnapshotCoverage::default(),
    ));
    assert!(current.complete());
    let found: Snapshot = serde_json::from_value(serde_json::to_value(&current)?)?;
    assert!(current.same_cursor(&found));
    let received_by_old: Legacy = serde_json::from_value(serde_json::to_value(&current)?)?;
    assert_eq!(serde_json::to_value(received_by_old)?, original);
    let mut connecting = found;
    connecting.observation.as_mut().unwrap().coverage.connecting = 1;
    assert!(!connecting.complete());
    assert!(!connecting.same_members(&current));
    let legacy: Snapshot = serde_json::from_value(original)?;
    assert!(connecting.same_members(&legacy));
    Ok(())
}

#[service(key = "render", version = "1.0", wire)]
trait Render {
    async fn render(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

#[derive(Clone)]
struct Adapter {
    view: watch::Receiver<Snapshot>,
    watching: Arc<Notify>,
}

impl Discovery for Adapter {
    async fn snapshot(&self, ctx: &Ctx<'_, Call>) -> Result<Snapshot> {
        assert!(ctx.principal().is_none() && ctx.binding().is_none());
        Ok(self.view.borrow().clone())
    }

    async fn watch(&self, ctx: &Ctx<'_, Call>, previous: Snapshot) -> Result<Snapshot> {
        assert!(ctx.principal().is_none() && ctx.binding().is_none());
        let mut changes = self.view.clone();
        self.watching.notify_one();
        let next = changes
            .wait_for(|view| !view.same_members(&previous))
            .await?;
        Ok(next.clone())
    }
}

impl Render for Adapter {
    async fn render(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let id = ctx.call_attachment::<InstanceId>().ok_or("unselected")?;
        if !self
            .view
            .borrow()
            .accepting()
            .any(|row| row.instance == *id)
        {
            return Err("inactive".into());
        }
        assert!(ctx.binding().is_none(), "admission crossed a dispatch");
        Ok(match ctx.principal() {
            Some(p) => format!("{}:{}", p.subject, id.as_str()),
            None => id.as_str().into(),
        })
    }
}

#[service(key = "preview", version = "1.0")]
trait Preview {
    async fn generate(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}

struct Editor;
impl Preview for Editor {
    async fn generate(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        if ctx.principal().is_some() {
            assert_eq!(ctx.binding().unwrap().key.key, "preview-1");
        }
        let mut view = ctx.instances("art").await?;
        while view.accepting().next().is_none() {
            view = ctx.watch_instances("art", view).await?;
        }
        // Deliberately choose the last accepting instance in the plugin.
        let selected = &view.accepting().last().unwrap().instance;
        ctx.at::<RenderService>("art", selected)?.render().await
    }
}

struct Observer;
impl Preview for Observer {
    async fn generate(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let view = ctx.instances("art").await?;
        let id = &view.accepting().next().ok_or("empty pool")?.instance;
        assert!(ctx.at::<RenderService>("art", id).is_err());
        Ok(id.as_str().into())
    }
}

// Emulate an upstream adapter admitting one request to the editor.
// No Bridge implementation is linked into this test.
#[derive(Default)]
struct Grants {
    principal: OnceLock<host::InvocationGrant<Principal>>,
    admission: OnceLock<host::InvocationGrant<Admission>>,
}

struct Ingress(Arc<Grants>);
impl Preview for Ingress {
    async fn generate(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        let ctx = ctx.with_principal(
            self.0.principal.get().unwrap(),
            Principal {
                issuer: "studio".into(),
                isolation: "team".into(),
                subject: "designer".into(),
                expires_at: u64::MAX,
            },
        )?;
        let ctx = ctx.with_affinity_admission(
            self.0.admission.get().unwrap(),
            Admission {
                hold: None,
                service: <PreviewService as host::Service>::ID,
                method: "generate".into(),
                binding: Binding {
                    key: BindingKey {
                        isolation: "team".into(),
                        service: "preview@1".into(),
                        target: "editors".into(),
                        key: "preview-1".into(),
                    },
                    instance: InstanceId::from_host("editor".into()),
                    generation: 1.try_into()?,
                },
            },
        )?;
        ctx.get(PreviewService)?.unwrap().generate().await
    }
}

#[tokio::test]
async fn discovery_can_be_provided_by_a_standalone_sdk_plugin() -> Result<()> {
    let (updates, view) = watch::channel(Snapshot {
        revision: 1,
        candidates: vec![],
        unconfirmed: 0,
        observation: None,
    });
    let watching = Arc::new(Notify::new());
    let adapter = Adapter {
        view,
        watching: watching.clone(),
    };
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("adapter")
            .provide_named::<DiscoveryService>("art", 0)
            .provide_named::<RenderService>("art", 0),
        move |ctx| {
            ctx.provide_named::<DiscoveryService>("art", adapter.clone())?;
            ctx.provide_named::<RenderService>("art", adapter.clone())
        },
    )?;
    host::register(
        &mut builder,
        Manifest::new("editor")
            .inject_named::<DiscoveryService>("art", 0)
            .inject_named::<RenderService>("art", 0)
            .provide::<PreviewService>(0),
        |ctx| ctx.provide::<PreviewService>(Editor),
    )?;
    host::register(
        &mut builder,
        Manifest::new("observer")
            .inject_named::<DiscoveryService>("art", 0)
            .provide_named::<PreviewService>("read-only", 0),
        |ctx| ctx.provide_named::<PreviewService>("read-only", Observer),
    )?;
    let grants = Arc::new(Grants::default());
    let authority = grants.clone();
    host::register(
        &mut builder,
        Manifest::new("ingress")
            .inject::<PreviewService>(0)
            .provide_named::<PreviewService>("admitted", 0),
        move |ctx| ctx.provide_named::<PreviewService>("admitted", Ingress(authority.clone())),
    )?;
    let kernel = builder.build();
    kernel.set_target(
        "studio",
        Target::from_ids(&["adapter", "editor", "observer", "ingress"]),
    )?;
    let handle = kernel.service::<PreviewService>("studio").unwrap();
    let ingress = kernel
        .service_named::<PreviewService>("studio", "admitted")
        .unwrap();
    assert!(grants.principal.set(ingress.grant_invocation()?).is_ok());
    assert!(grants.admission.set(ingress.grant_invocation()?).is_ok());
    let client = PreviewService::bind(&ingress);
    // Publish only after the editor has observed the empty pool and entered
    // a watch. A caller that polls instead or skips discovery cannot pass.
    let publish = async {
        watching.notified().await;
        updates.send(Snapshot {
            revision: 2,
            candidates: vec![member("a", false), member("b", false), member("c", true)],
            unconfirmed: 0,
            observation: None,
        })?;
        Result::Ok(())
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(client.generate(), publish)
    })
    .await??;
    assert_eq!(reply, "designer:b");
    assert_eq!(PreviewService::bind(&handle).generate().await?, "b");
    let observer = kernel
        .service_named::<PreviewService>("studio", "read-only")
        .unwrap();
    assert_eq!(PreviewService::bind(&observer).generate().await?, "a");
    Ok(())
}

// The outer source is itself an SDK consumer. The deployment can substitute
// another upstream, or the source can select, filter and combine its inputs.
use plugin_sdk::routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService};

struct Settings;
impl NodeSource for Settings {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        assert_eq!(ctx.caller().unwrap().component(), "region");
        Ok((after == 0).then(|| NodeSnapshot {
            revision: 1,
            nodes: vec![
                NodeRecord::new("east", "workload-a"),
                NodeRecord::new("west", "workload-b"),
            ],
        }))
    }
}

struct Region;
impl NodeSource for Region {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        let input = ctx
            .get_named::<NodeSourceService>("settings")?
            .ok_or("no input")?;
        let mut next = input.next(after).await?;
        if let Some(view) = &mut next {
            view.nodes.retain(|row| row.id == "east");
        }
        Ok(next)
    }
}

#[tokio::test]
async fn node_sources_compose_through_ctx_without_a_transport_or_registry() -> Result<()> {
    let mut builder = host::builder();
    host::register(
        &mut builder,
        Manifest::new("settings").provide_named::<NodeSourceService>("settings", 0),
        |ctx| ctx.provide_named::<NodeSourceService>("settings", Settings),
    )?;
    host::register(
        &mut builder,
        Manifest::new("region")
            .inject_named::<NodeSourceService>("settings", 0)
            .provide_named::<NodeSourceService>("fabric", 0),
        |ctx| ctx.provide_named::<NodeSourceService>("fabric", Region),
    )?;
    let kernel = builder.build();
    kernel.set_target("tenant", Target::from_ids(&["region", "settings"]))?;
    let h = kernel
        .service_named::<NodeSourceService>("tenant", "fabric")
        .unwrap();
    let source = NodeSourceService::bind(&h);
    let first = source.next(0).await?.unwrap();
    assert_eq!(first.nodes, [NodeRecord::new("east", "workload-a")]);
    assert_eq!(source.next(first.revision).await?, None);
    kernel.set_target("tenant", Target::default())?;
    assert!(source.next(0).await.is_err());
    Ok(())
}

#[tokio::test]
async fn classified_failures_use_types_and_explicit_dispatch_evidence() {
    use plugin_sdk::{
        affinity::AffinityError,
        channel::{OutcomeUnknown, RemoteError},
        envelope::{Failure, Stage},
        routing::{FailureKind as Kind, RouteError},
    };

    async fn kind(err: plugin_sdk::ComponentError) -> Kind {
        let message = err.to_string();
        let failure = std::future::ready(Result::<()>::Err(err))
            .classified()
            .await
            .unwrap_err();
        assert_eq!(failure.message, message);
        failure.kind
    }
    for err in [
        RouteError::Denied,
        RouteError::Unsupported,
        RouteError::Unavailable,
        RouteError::Draining,
    ] {
        assert_eq!(kind(err.into()).await, Kind::Route(err));
        assert_eq!(kind(err.to_string().into()).await, Kind::Other);
    }
    for err in [
        AffinityError::Denied,
        AffinityError::Unsupported,
        AffinityError::Unavailable,
        AffinityError::Stale,
        AffinityError::Closed,
    ] {
        assert_eq!(kind(err.into()).await, Kind::Affinity(err));
        assert_eq!(kind(err.to_string().into()).await, Kind::Other);
    }
    for (err, expected) in [
        (ScheduleError::Busy, Kind::Busy),
        (ScheduleError::QueueFull, Kind::QueueFull),
        (ScheduleError::DeadlineExceeded, Kind::DeadlineExceeded),
        (ScheduleError::Cancelled, Kind::Cancelled),
    ] {
        assert_eq!(kind(err.into()).await, expected);
        let nested = CallError::NamedService {
            name: "render",
            error: Box::new(CallError::Scheduling(err)),
        };
        assert_eq!(kind(nested.into()).await, expected);
    }
    for started in [Some(false), None, Some(true)] {
        let remote = RemoteError(Failure {
            code: "busy".into(),
            message: RouteError::Denied.to_string(),
            stage: Stage::Admission,
            started,
        });
        let expected = if started == Some(false) {
            Kind::NotStarted
        } else {
            Kind::OutcomeUnknown
        };
        assert_eq!(kind(remote.into()).await, expected);
    }
    assert_eq!(kind(OutcomeUnknown.into()).await, Kind::OutcomeUnknown);
    assert_eq!(kind(OutcomeUnknown.to_string().into()).await, Kind::Other);
    assert_eq!(
        std::future::ready(Result::Ok(37))
            .classified()
            .await
            .unwrap(),
        37
    );
}
