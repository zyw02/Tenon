//! Independent kernels and TCP listeners. Stdio carries test commands only.
use super::*;
use bridge::{
    Connection, NodeConfig, ProductBuilder, Supervisor, Tls,
    routing::{Network, SourceState, Subscription},
};
use plugin_sdk::affinity::{
    AffinityControlService, AffinityError, Binding, BindingHandoff, BindingHandoffService,
    BindingKey, BindingState, BindingStore, BindingStoreService, HandoffResult, HandoffStep,
    Principal, Retirement,
};
use plugin_sdk::routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, OnceLock, atomic::AtomicBool},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::TcpListener,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Notify,
};

const FRONTS: &[&str] = &["c1", "c2", "c3"];
const WORKERS: &[&str] = &["w1", "w2", "w3", "w4", "w5"];
const STORE: &str = "store";
const ISSUER: &str = "fixture";
const AUTH: &str = "auth";

#[derive(Default)]
struct PauseLookup {
    armed: AtomicBool,
    observed: Notify,
    resume: Notify,
    frozen: Notify,
    lose: AtomicBool,
}

#[derive(Default)]
struct Records {
    entries: BTreeMap<BindingKey, BindingState>,
    sealed: BTreeSet<InstanceId>,
}

#[derive(Default, Clone)]
struct Directory {
    records: Arc<Mutex<Records>>,
    pause: Option<Arc<PauseLookup>>,
}
impl BindingStore for Directory {
    async fn lookup(&self, key: BindingKey) -> Result<BindingState> {
        let state = self
            .records
            .lock()
            .unwrap()
            .entries
            .get(&key)
            .cloned()
            .unwrap_or(BindingState::Vacant);
        if let Some(pause) = &self.pause
            && pause.armed.swap(false, Ordering::AcqRel)
        {
            // The read has linearized. Delay the reply without holding the
            // directory lock so a different invocation can close this key.
            pause.observed.notify_one();
            pause.resume.notified().await;
        }
        Ok(state)
    }

    async fn claim(&self, key: BindingKey, instance: InstanceId) -> Result<BindingState> {
        let mut records = self.records.lock().unwrap();
        if records.sealed.contains(&instance) && !records.entries.contains_key(&key) {
            return Ok(BindingState::Vacant);
        }
        Ok(records
            .entries
            .entry(key.clone())
            .or_insert_with(|| {
                BindingState::Active(Binding {
                    key,
                    instance,
                    generation: 1.try_into().unwrap(),
                })
            })
            .clone())
    }

    async fn close(&self, expected: Binding) -> Result<bool> {
        let mut records = self.records.lock().unwrap();
        let Some(record) = records.entries.get_mut(&expected.key) else {
            return Ok(false);
        };
        if *record != BindingState::Active(expected) {
            return Ok(false);
        }
        *record = BindingState::Closed;
        Ok(true)
    }
}

impl BindingHandoff for Directory {
    async fn advance(&self, expected: Binding, step: HandoffStep) -> Result<HandoffResult> {
        let mut records = self.records.lock().unwrap();
        let retired = matches!(&step, HandoffStep::Activate(id) if records.sealed.contains(id));
        let current = records
            .entries
            .get(&expected.key)
            .unwrap_or(&BindingState::Vacant);
        let result = current.advance(&expected, &step, retired);
        if let Ok(state) = &result {
            records.entries.insert(expected.key, state.clone());
            if let Some(pause) = &self.pause {
                if matches!(step, HandoffStep::Freeze) {
                    pause.frozen.notify_one();
                }
                if pause.lose.swap(false, Ordering::AcqRel) {
                    return Err("receipt lost after commit".into());
                }
            }
        }
        Ok(result)
    }

    async fn seal(&self, instance: InstanceId) -> Result<Retirement> {
        let mut records = self.records.lock().unwrap();
        records.sealed.insert(instance.clone());
        let mut report = Retirement {
            instance,
            active: 0,
            draining: 0,
            ready: 0,
        };
        for state in records.entries.values() {
            match state {
                BindingState::Active(b) if b.instance == report.instance => report.active += 1,
                BindingState::Draining(b) if b.instance == report.instance => report.draining += 1,
                BindingState::Ready(b) if b.instance == report.instance => report.ready += 1,
                _ => {}
            }
        }
        Ok(report)
    }
}

#[service(key = "fixture.document", accessor = "document", version = "1.0", wire)]
trait Document {
    #[method(affinity)]
    async fn edit(&self, ctx: &Ctx<'_, Call>, create: bool) -> Result<Value>;
    async fn where_am_i(&self, ctx: &Ctx<'_, Call>) -> Result<String>;
}
struct Worker {
    node: String,
    documents: Mutex<BTreeSet<BindingKey>>,
}
impl Document for Worker {
    async fn edit(&self, ctx: &Ctx<'_, Call>, create: bool) -> Result<Value> {
        let binding = ctx.binding().expect("admission required");
        let principal = ctx.principal().expect("identity required");
        assert_eq!(binding.key.isolation, principal.isolation);
        let mut docs = self.documents.lock().unwrap();
        if create {
            docs.insert(binding.key.clone());
        } else if !docs.contains(&binding.key) {
            return Err("document missing at target".into());
        }
        Ok(json!({"node": self.node, "binding": binding, "subject": principal.subject}))
    }

    async fn where_am_i(&self, ctx: &Ctx<'_, Call>) -> Result<String> {
        assert!(ctx.binding().is_none());
        assert_eq!(
            ctx.principal().expect("identity on ordinary call").issuer,
            ISSUER
        );
        Ok(self.node.clone())
    }
}

#[derive(Clone, Serialize, Deserialize)]
enum Use {
    View,
    State,
    Prepare(Binding),
    Commit(Binding, InstanceId),
    Bind(InstanceId),
    Edit(Option<Binding>, bool),
    Release(Binding),
    Direct(InstanceId),
    Ordinary(InstanceId),
    Forged(InstanceId),
}

#[service(key = "fixture.entry", accessor = "entry", version = "1.0")]
trait Entry {
    async fn dispatch(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        subject: String,
        op: Use,
    ) -> Result<Value>;
}

type Issuer = Arc<OnceLock<host::InvocationGrant<Principal>>>;
struct EntryPlugin(Id, Issuer);
impl Entry for EntryPlugin {
    async fn dispatch(
        &self,
        ctx: &Ctx<'_, Call>,
        key: String,
        subject: String,
        op: Use,
    ) -> Result<Value> {
        let principal = Principal {
            issuer: ISSUER.into(),
            subject,
            isolation: self.0.into(),
            expires_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 20,
        };
        if matches!(op, Use::Forged(_)) {
            let raw = ctx.with_call_attachment(principal.clone());
            return self.forward(&raw.extend(principal), key, op).await;
        }
        let ctx = ctx.with_principal(self.1.get().ok_or("no host grant")?, principal)?;
        self.forward(&ctx, key, op).await
    }
}

impl EntryPlugin {
    async fn forward(&self, ctx: &Ctx<'_, Call>, key: String, op: Use) -> Result<Value> {
        // Exercise both compositions with the same business code. Only
        // the entry holds an issuance grant. Red has a separate editor.
        if self.0 == "red" {
            ctx.get(EditorService)?.unwrap().dispatch(key, op).await
        } else {
            EditorPlugin(self.0).dispatch(ctx, key, op).await
        }
    }
}

#[service(key = "fixture.editor", accessor = "editor", version = "1.0")]
trait Editor {
    async fn dispatch(&self, ctx: &Ctx<'_, Call>, key: String, op: Use) -> Result<Value>;
}

struct EditorPlugin(Id);
impl Editor for EditorPlugin {
    async fn dispatch(&self, ctx: &Ctx<'_, Call>, key: String, op: Use) -> Result<Value> {
        if let Use::Forged(instance) = op {
            assert!(ctx.principal().is_none());
            return Ok(json!(
                ctx.at::<DocumentService>(self.0, &instance)?
                    .where_am_i()
                    .await?
            ));
        }
        assert_eq!(ctx.principal().unwrap().isolation, self.0);
        let route = ctx.affinity::<DocumentService>(self.0, &key)?;
        Ok(match op {
            Use::View => json!(ctx.instances(self.0).await?),
            Use::State => json!(route.state().await?),
            Use::Prepare(b) => {
                route.prepare_handoff(&b).await?;
                Value::Null
            }
            Use::Commit(b, id) => json!(route.commit_handoff(&b, &id).await?),
            Use::Bind(id) => json!(route.bind_if_absent(&id).await?),
            Use::Edit(binding, create) => {
                let binding = match binding {
                    Some(binding) => binding,
                    None => route.lookup().await?.ok_or("no binding")?,
                };
                route.bound(&binding)?.edit(create).await?
            }
            Use::Release(binding) => json!(route.release(&binding).await?),
            Use::Direct(id) => ctx.at::<DocumentService>(self.0, &id)?.edit(false).await?,
            Use::Ordinary(id) => json!(ctx.at::<DocumentService>(self.0, &id)?.where_am_i().await?),
            Use::Forged(_) => unreachable!(),
        })
    }
}

const POOLS: [(Id, Id, Id); 2] = [
    ("red", "red.route", "red.app"),
    ("blue", "blue.route", "blue.app"),
];

type Selections = Vec<host::ComponentSelection<'static>>;

fn pools(
    builder: &mut NodeBuilder,
    name: &str,
    front: bool,
    local: bool,
) -> Result<(Selections, [Issuer; 2], Vec<Drain>)> {
    let mut selections = vec![];
    let mut gates = vec![];
    let issuers: [Issuer; 2] = Default::default();
    for ((pool, routing, application), issuer) in POOLS.into_iter().zip(&issuers) {
        let implementation = if pool == "red" {
            "red.work"
        } else {
            "blue.work"
        };
        let profile = Pool::<DocumentService>::new(pool, pool, &["edit", "where_am_i"])?
            .named_service(implementation)?
            .affinity("documents", STORE, ISSUER)?;
        let profile = if local && pool == "red" {
            profile.allow_handoff()?
        } else {
            profile
        };
        if front || local {
            let grant = issuer.clone();
            let imports = |m: Manifest| {
                m.inject_named::<DocumentService>(pool, 0)
                    .inject_named::<DiscoveryService>(pool, 0)
                    .inject_named::<AffinityControlService>(pool, 0)
            };
            let entry = if pool == "red" {
                host::register(
                    builder.kernel(),
                    imports(Manifest::new(application)).provide::<EditorService>(0),
                    move |ctx| ctx.provide::<EditorService>(EditorPlugin(pool)),
                )?;
                selections.push(host::ComponentSelection::new(AUTH));
                Manifest::new(AUTH).inject::<EditorService>(0)
            } else {
                imports(Manifest::new(application))
            };
            host::register(
                builder.kernel(),
                entry.provide_named::<EntryService>(pool, 0),
                move |ctx| {
                    ctx.provide_named::<EntryService>(pool, EntryPlugin(pool, grant.clone()))
                },
            )?;
            if local {
                gates.push(profile.local(builder, routing, &[application])?);
                selections.push(profile.provider_selection(routing));
            } else {
                profile.consume(builder, routing, &[application], &[])?;
                selections.push(host::ComponentSelection::new(routing));
            }
            selections.push(host::ComponentSelection::new(application));
        }
        if !front {
            let worker = if local {
                if pool == "red" {
                    "red.worker"
                } else {
                    "blue.worker"
                }
            } else {
                application
            };
            let id = name.to_owned();
            host::register(
                builder.kernel(),
                Manifest::new(worker).provide_named::<DocumentService>(implementation, 0),
                move |ctx| {
                    ctx.provide_named::<DocumentService>(
                        implementation,
                        Worker {
                            node: id.clone(),
                            documents: Default::default(),
                        },
                    )
                },
            )?;
            if !local {
                gates.push(profile.provide(builder, routing, &[])?);
                selections.push(profile.provider_selection(routing));
            }
            selections.push(host::ComponentSelection::new(worker));
        }
    }
    Ok((selections, issuers, gates))
}

fn publish_issuers(node: &Node, issuers: [Issuer; 2]) -> Result<()> {
    for ((pool, ..), issuer) in POOLS.into_iter().zip(issuers) {
        let entry = node
            .kernel()
            .service_named::<EntryService>(node.scope(), pool)
            .ok_or("entry missing")?;
        assert!(issuer.set(entry.grant_invocation()?).is_ok());
    }
    Ok(())
}

fn register_store(builder: &mut NodeBuilder) -> Result<()> {
    register_directory(builder, None)
}

fn register_directory(builder: &mut NodeBuilder, pause: Option<Arc<PauseLookup>>) -> Result<()> {
    host::register(
        builder.kernel(),
        Manifest::new(STORE)
            .provide_named::<BindingStoreService>(STORE, 0)
            .provide_named::<BindingHandoffService>(STORE, 0),
        move |ctx| {
            let directory = Directory {
                records: Default::default(),
                pause: pause.clone(),
            };
            ctx.provide_named::<BindingHandoffService>(STORE, directory.clone())?;
            ctx.provide_named::<BindingStoreService>(STORE, directory)
        },
    )?;
    Ok(())
}

async fn run(node: &Node, pool: &str, key: &str, subject: &str, op: Use) -> Result<Value> {
    let pool = POOLS
        .iter()
        .find(|row| row.0 == pool)
        .ok_or("unknown pool")?
        .0;
    let entry = node
        .kernel()
        .service_named::<EntryService>(node.scope(), pool)
        .ok_or("entry not available")?;
    EntryService::bind(&entry)
        .dispatch(key.into(), subject.into(), op)
        .await
}

#[tokio::test]
async fn revoked_store_before_reconciliation_is_unavailable() -> Result<()> {
    let mut builder = NodeBuilder::new("local", "scope");
    register_store(&mut builder)?;
    let (selections, issuers, _gates) = pools(&mut builder, "local", false, true)?;
    let target = Target::new(&selections).with_components(&[host::ComponentSelection::new(STORE)]);
    let node = builder.start(target).await?;
    publish_issuers(&node, issuers)?;
    let request = |op| run(&node, "red", "doc", "author", op);
    let view: Snapshot = serde_json::from_value(request(Use::View).await?)?;
    let id = view.candidates[0].instance.clone();
    let binding: Binding = serde_json::from_value(request(Use::Bind(id.clone())).await?)?;
    assert_eq!(
        request(Use::Edit(Some(binding.clone()), true)).await?["node"],
        "local"
    );

    // Freeze the exact interval between revocation of an optional import and
    // publication of the next assembly. Both consumer and provider must fail
    // before any write is submitted, even when handed a valid old binding.
    let view = node.kernel().registry(node.scope()).unwrap();
    node.kernel().revoke_components_at(&view, &[STORE])?;
    for op in [
        Use::Edit(None, false),
        Use::Edit(Some(binding.clone()), false),
        Use::Bind(id.clone()),
        Use::Release(binding),
    ] {
        let err = request(op).await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<AffinityError>(),
            Some(&AffinityError::Unavailable),
            "{err:?}"
        );
    }
    assert_eq!(request(Use::Ordinary(id)).await?, "local");
    Ok(())
}

#[tokio::test]
async fn local_affinity_protects_both_typed_entry_points() -> Result<()> {
    let mut builder = NodeBuilder::new("local", "scope");
    register_store(&mut builder)?;
    let (selections, issuers, gates) = pools(&mut builder, "local", false, true)?;
    let target = Target::new(&selections).with_components(&[host::ComponentSelection::new(STORE)]);
    let node = builder.start(target.clone()).await?;
    publish_issuers(&node, issuers)?;
    let request = |key, op| run(&node, "red", key, "author", op);
    let view: Snapshot = serde_json::from_value(request("doc", Use::View).await?)?;
    let id = view.candidates[0].instance.clone();
    let binding: Binding = serde_json::from_value(request("doc", Use::Bind(id.clone())).await?)?;
    assert_eq!(
        request("doc", Use::Edit(None, true)).await?["subject"],
        "author"
    );
    assert!(request("doc", Use::Direct(id.clone())).await.is_err());
    assert!(request("doc", Use::Forged(id.clone())).await.is_err());
    let blue: Snapshot =
        serde_json::from_value(run(&node, "blue", "doc", "author", Use::View).await?)?;
    assert!(
        run(
            &node,
            "blue",
            "doc",
            "author",
            Use::Forged(blue.candidates[0].instance.clone())
        )
        .await
        .is_err()
    );
    let raw = node
        .kernel()
        .service_named::<DocumentService>(node.scope(), "red.work")
        .unwrap();
    assert!(DocumentService::bind(&raw).edit(true).await.is_err());
    let mut stale = binding.clone();
    stale.generation = 2.try_into()?;
    assert!(request("doc", Use::Edit(Some(stale), false)).await.is_err());
    // The instance still accepts new work. Closing this key must deny
    // a new claim even when the caller chooses the same instance.
    let retired: Binding =
        serde_json::from_value(request("retired", Use::Bind(id.clone())).await?)?;
    let mut stale_release = retired.clone();
    stale_release.generation = 2.try_into()?;
    assert_eq!(
        request("retired", Use::Release(stale_release)).await?,
        false
    );
    assert_eq!(request("retired", Use::Release(retired)).await?, true);
    let err = request("retired", Use::Bind(id.clone())).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<AffinityError>(),
        Some(&AffinityError::Closed)
    );
    assert_eq!(request("doc", Use::Ordinary(id.clone())).await?, "local");
    gates[0].stop_new_bindings();
    let err = request("doc", Use::Ordinary(id.clone())).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Draining)
    );
    // The probes coalesce briefly. The next membership revision must mark
    // the existing owner ineligible for new work while continuations succeed.
    timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = serde_json::from_value::<Snapshot>(request("doc", Use::View).await?)?;
            if snapshot.accepting().count() == 0 {
                return Result::Ok(());
            }
            sleep(Duration::from_millis(55)).await;
        }
    })
    .await??;

    let err = request("new", Use::Bind(id)).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<RouteError>(),
        Some(&RouteError::Draining)
    );
    assert_eq!(
        request("doc", Use::Edit(None, false)).await?["node"],
        "local"
    );
    assert_eq!(request("doc", Use::Release(binding.clone())).await?, true);
    assert!(
        request("doc", Use::Edit(Some(binding), true))
            .await
            .is_err()
    );
    node.set_target(Target::default()).await?;
    node.set_target(target).await?;
    let error = request("doc", Use::View).await.unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<kernel::CallError>(),
            Some(kernel::CallError::Scheduling(
                ScheduleError::PermissionDenied
            ))
        ),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test]
async fn release_keeps_an_authorized_call_and_rejects_later_admission() -> Result<()> {
    let mut builder = NodeBuilder::new("local", "scope");
    let pause = Arc::new(PauseLookup::default());
    register_directory(&mut builder, Some(pause.clone()))?;
    let (selections, issuers, _) = pools(&mut builder, "local", false, true)?;
    let target = Target::new(&selections).with_components(&[host::ComponentSelection::new(STORE)]);
    let node = builder.start(target).await?;
    publish_issuers(&node, issuers)?;
    let request = |op| run(&node, "red", "overlap", "author", op);
    let view: Snapshot = serde_json::from_value(request(Use::View).await?)?;
    let binding: Binding =
        serde_json::from_value(request(Use::Bind(view.candidates[0].instance.clone())).await?)?;
    request(Use::Edit(Some(binding.clone()), true)).await?;
    pause.armed.store(true, Ordering::Release);

    let admitted = request(Use::Edit(Some(binding.clone()), false));
    tokio::pin!(admitted);
    timeout(Duration::from_secs(4), async {
        tokio::select! {
            _ = pause.observed.notified() => {},
            response = &mut admitted => panic!("missing directory barrier: {response:?}"),
        }

        assert_eq!(request(Use::Release(binding.clone())).await?, true);
        let late = request(Use::Edit(Some(binding.clone()), false))
            .await
            .unwrap_err();
        assert_eq!(
            late.downcast_ref::<AffinityError>(),
            Some(&AffinityError::Stale)
        );
        pause.resume.notify_one();
        assert_eq!(admitted.await?["binding"], json!(binding));
        Result::Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn handoff_fences_a_delayed_read_and_never_reuses_a_generation() -> Result<()> {
    let mut builder = NodeBuilder::new("local", "scope");
    let pause = Arc::new(PauseLookup::default());
    register_directory(&mut builder, Some(pause.clone()))?;
    let (selections, issuers, gates) = pools(&mut builder, "local", false, true)?;
    let target = Target::new(&selections).with_components(&[host::ComponentSelection::new(STORE)]);
    let node = builder.start(target).await?;
    publish_issuers(&node, issuers)?;
    let request = |op| run(&node, "red", "overlap", "author", op);
    let other = |op| run(&node, "red", "independent", "editor", op);
    let view: Snapshot = serde_json::from_value(request(Use::View).await?)?;
    let id = view.candidates[0].instance.clone();
    assert_eq!(gates[0].activations(), std::slice::from_ref(&id));
    let b: Binding = serde_json::from_value(request(Use::Bind(id.clone())).await?)?;
    let b2 = b.successor(id.clone())?;
    let commit = || Use::Commit(b.clone(), id.clone());
    let denied = |e: kernel::ComponentError, why| {
        assert_eq!(e.downcast_ref::<AffinityError>(), Some(&why), "{e:?}")
    };
    denied(request(commit()).await.unwrap_err(), AffinityError::Stale);
    denied(
        other(Use::Prepare(b.clone())).await.unwrap_err(),
        AffinityError::Denied,
    );
    pause.armed.store(true, Ordering::Release);
    let admitted = request(Use::Edit(Some(b.clone()), true));
    tokio::pin!(admitted);
    timeout(Duration::from_secs(4), async {
        tokio::select! {
            _ = pause.observed.notified() => {},
            result = &mut admitted => panic!("missing admission window: {result:?}"),
        }
        // Interrupt a caller after the freeze. No positively acknowledged
        // transition may let the old dispatch overlap the new generation.
        {
            let prepare = request(Use::Prepare(b.clone()));
            tokio::pin!(prepare);
            tokio::select! {
                biased;
                result = &mut prepare => panic!("old call still owns its read: {result:?}"),
                _ = pause.frozen.notified() => {},
            }
        }
        assert_eq!(
            request(Use::State).await?,
            json!(BindingState::Draining(b.clone()))
        );
        denied(
            request(Use::Bind(id.clone())).await.unwrap_err(),
            AffinityError::InTransition,
        );
        denied(
            request(Use::Edit(Some(b.clone()), false))
                .await
                .unwrap_err(),
            AffinityError::InTransition,
        );
        denied(request(commit()).await.unwrap_err(), AffinityError::Stale);
        assert_eq!(request(Use::Release(b.clone())).await?, false);
        let side: Binding = serde_json::from_value(other(Use::Bind(id.clone())).await?)?;
        other(Use::Edit(Some(side.clone()), true)).await?;
        other(Use::Prepare(side.clone())).await?;
        let retry = request(Use::Prepare(b.clone()));
        tokio::pin!(retry);
        tokio::select! {
            biased;
            answer = &mut retry => panic!("quiescence lost on cancellation: {answer:?}"),
            _ = tokio::task::yield_now() => {},
        }
        pause.resume.notify_one();
        assert_eq!(admitted.await?["binding"], json!(b));
        retry.await?;
        assert_eq!(
            request(Use::State).await?,
            json!(BindingState::Ready(b.clone()))
        );
        denied(
            request(Use::Edit(Some(b.clone()), false))
                .await
                .unwrap_err(),
            AffinityError::InTransition,
        );
        assert_eq!(request(Use::Release(b.clone())).await?, false);
        request(Use::Prepare(b.clone())).await?;
        pause.lose.store(true, Ordering::Release);
        assert!(request(commit()).await.unwrap_err().is::<OutcomeUnknown>());
        assert_eq!(
            request(Use::State).await?,
            json!(BindingState::Active(b2.clone()))
        );
        denied(request(commit()).await.unwrap_err(), AffinityError::Stale);
        denied(
            request(Use::Prepare(b.clone())).await.unwrap_err(),
            AffinityError::Stale,
        );
        denied(
            request(Use::Edit(Some(b.clone()), false))
                .await
                .unwrap_err(),
            AffinityError::Stale,
        );
        assert_eq!(request(Use::Release(b.clone())).await?, false);
        assert_eq!(
            request(Use::Edit(Some(b2.clone()), false)).await?["binding"],
            json!(b2)
        );
        Result::Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn handoff_rejects_ungranted_pools_and_sealed_destinations() -> Result<()> {
    let mut builder = NodeBuilder::new("local", "scope");
    register_store(&mut builder)?;
    let (selections, issuers, gates) = pools(&mut builder, "local", false, true)?;
    let node = builder
        .start(Target::new(&selections).with_components(&[host::ComponentSelection::new(STORE)]))
        .await?;
    publish_issuers(&node, issuers)?;
    for pool in ["blue", "red"] {
        let request = |op| run(&node, pool, "doc", "author", op);
        let view: Snapshot = serde_json::from_value(request(Use::View).await?)?;
        let id = view.candidates[0].instance.clone();
        let b: Binding = serde_json::from_value(request(Use::Bind(id.clone())).await?)?;
        let wrong = InstanceId::from_host("old".into());
        assert!(gates[0].retire(&wrong).is_err());
        if pool == "blue" {
            assert_eq!(
                request(Use::Prepare(b.clone()))
                    .await
                    .unwrap_err()
                    .downcast_ref(),
                Some(&AffinityError::Unsupported)
            );
            // Deny at the caller before resolving a remote destination.
            assert_eq!(
                request(Use::Commit(b.clone(), wrong))
                    .await
                    .unwrap_err()
                    .downcast_ref(),
                Some(&AffinityError::Unsupported)
            );
            assert_eq!(request(Use::State).await?, json!(BindingState::Active(b)));
            continue;
        }
        let handle = node
            .kernel()
            .service_named::<BindingHandoffService>("scope", STORE)
            .unwrap();
        let directory = BindingHandoffService::bind(&handle);
        let inventory = directory.seal(id.clone()).await?;
        assert!(gates[0].confirm_retirement(&inventory).is_err());
        assert_eq!(
            (inventory.active, inventory.draining, inventory.ready),
            (1, 0, 0)
        );
        // A delayed first-claim or commit that passed the provider gate
        // before seal must fail at the authority even with the gate open.
        assert!(
            run(&node, pool, "new", "editor", Use::Bind(id.clone()))
                .await
                .is_err()
        );
        let state = run(&node, pool, "new", "editor", Use::State).await?;
        assert_eq!(state, json!(BindingState::Vacant));
        request(Use::Prepare(b.clone())).await?;
        assert_eq!(
            request(Use::Commit(b.clone(), id.clone()))
                .await
                .unwrap_err()
                .downcast_ref(),
            Some(&AffinityError::Retired)
        );
        gates[0].retire(&id)?;
        assert_eq!(gates[0].confirm_retirement(&inventory)?, 0);
        assert_eq!(
            request(Use::Commit(b.clone(), id.clone()))
                .await
                .unwrap_err()
                .downcast_ref(),
            Some(&RouteError::Draining)
        );
        let inventory = directory.seal(id.clone()).await?;
        assert_eq!(gates[0].confirm_retirement(&inventory)?, 0);
        assert_eq!(
            (inventory.active, inventory.draining, inventory.ready),
            (0, 0, 1)
        );
    }
    Ok(())
}

type ObservedNodes = Vec<(String, String, String)>;

fn records(rows: ObservedNodes) -> Vec<NodeRecord> {
    rows.into_iter()
        .map(|(id, incarnation, address)| {
            let mut record = NodeRecord::new(id, incarnation);
            record.address = Some(address);
            record
        })
        .collect()
}

#[derive(Serialize, Deserialize)]
enum CommandFrame {
    Members(u64, ObservedNodes),
    Call(String, String, String, Use),
    RouteCounters,
    WaitDirectoryWithdrawn,
    StopNew,
    MarkDraining(u64, String, bool),
    CloseAdmissions,
    End,
}

struct Process {
    child: Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    address: String,
}

fn write_profile(certs: &Path, id: &str) -> Result<PathBuf> {
    let path = certs.join(id).join("profile.json");
    let factories = if id == "p1" {
        vec![STORE]
    } else {
        POOLS
            .into_iter()
            .flat_map(|(_, route, app)| [route, app])
            .chain(id.starts_with('c').then_some(AUTH))
            .chain(std::iter::once(CATALOG))
            .collect()
    };
    let rows: Vec<_> = factories
        .into_iter()
        .map(|id| json!({"id": id, "name": id}))
        .collect();
    fs::write(
        &path,
        serde_json::to_vec(&json!({"id": id, "scope": "lab", "rows": rows}))?,
    )?;
    Ok(path)
}

impl Process {
    async fn start(certs: &Path, id: &str, directory: &str) -> Result<Self> {
        Self::start_with_inventory(certs, id, directory, &[]).await
    }

    async fn start_with_inventory(
        certs: &Path,
        id: &str,
        directory: &str,
        inventory: &[(String, String, String)],
    ) -> Result<Self> {
        let profile = write_profile(certs, id)?;
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--ignored",
                "--exact",
                "affinity::affinity_replica",
                "--nocapture",
            ])
            .env("AFFINITY_REPLICA", id)
            .env("AFFINITY_PROFILE", profile)
            .env("AFFINITY_BOOTSTRAP", serde_json::to_string(inventory)?)
            .env("AFFINITY_CERTS", certs)
            .env("AFFINITY_DIRECTORY", directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut process = Self {
            child,
            input,
            output,
            address: String::new(),
        };
        process.address = serde_json::from_value(process.receive().await?)?;
        Ok(process)
    }

    async fn receive(&mut self) -> Result<Value> {
        timeout(Duration::from_secs(18), async {
            while let Some(line) = self.output.next_line().await? {
                if let Some(reply) = line.strip_prefix('@') {
                    return Ok(serde_json::from_str(reply)?);
                }
            }
            Err("replica exited without replying".into())
        })
        .await?
    }

    async fn command(&mut self, frame: CommandFrame) -> Result<Value> {
        let mut line = serde_json::to_vec(&frame)?;
        line.push(b'\n');
        self.input.write_all(&line).await?;
        self.receive().await
    }

    async fn call(&mut self, pool: &str, key: &str, subject: &str, op: Use) -> Result<Value> {
        let reply = self
            .command(CommandFrame::Call(
                pool.into(),
                key.into(),
                subject.into(),
                op,
            ))
            .await?;
        match reply.get("ok") {
            Some(value) => Ok(value.clone()),
            None => Err(reply["error"].to_string().into()),
        }
    }

    // Do not count a peer as serving merely because it was listed. Check
    // the actual response to a typed call for every candidate at every ingress.
    async fn locations(&mut self, count: usize) -> Result<BTreeMap<String, InstanceId>> {
        let mut actual = BTreeMap::new();
        for candidate in self.view(count).await?.candidates {
            let id = candidate.instance;
            let node = self
                .call("red", "location", "author", Use::Ordinary(id.clone()))
                .await?;
            let name = node.as_str().ok_or("missing node identity")?;
            assert!(WORKERS[..count].contains(&name));
            assert!(actual.insert(name.to_owned(), id).is_none());
        }
        assert_eq!(actual.len(), count);
        Ok(actual)
    }

    async fn view(&mut self, expected: usize) -> Result<Snapshot> {
        timeout(Duration::from_secs(12), async {
            loop {
                let view: Snapshot =
                    serde_json::from_value(self.call("red", "stat", "test", Use::View).await?)?;
                if view.candidates.len() == expected && view.unconfirmed == 0 {
                    return Ok(view);
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await?
    }
}

struct Certs(PathBuf);
impl Drop for Certs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn leaf(certs: &Path, id: &str) -> Result<Vec<u8>> {
    Ok(fs::read(certs.join(id).join(format!("{id}.der")))?)
}
fn tls(certs: &Path, id: &str) -> Result<Tls> {
    Tls::new(
        fs::read(certs.join(id).join("ca.der"))?,
        vec![leaf(certs, id)?],
        fs::read(certs.join(id).join(format!("{id}.key.der")))?,
    )
}

const CATALOG: Id = "fixture.catalog";

#[event(topic = "fixture.membership.changed", version = "1.0", dispatch = "emit", payload = u64)]
struct MembershipChanged;

#[service(
    key = "fixture.inventory-input",
    accessor = "inventory_input",
    version = "1.0"
)]
trait InventoryInput {
    fn replace(&self, ctx: &Ctx<'_, Call>, view: NodeSnapshot) -> Result<()>;
}

// The operator supplies simulated upstream observations. Only the discovered
// snapshot, selected through the source contract, may change the Bridge view.
#[derive(Clone, Default)]
struct Catalog(Arc<Mutex<Option<NodeSnapshot>>>);

impl InventoryInput for Catalog {
    fn replace(&self, ctx: &Ctx<'_, Call>, view: NodeSnapshot) -> Result<()> {
        let mut latest = self.0.lock().unwrap();
        if view.revision == 0
            || latest
                .as_ref()
                .is_some_and(|old| old.revision >= view.revision)
        {
            return Err("out-of-order fixture inventory".into());
        }
        let revision = view.revision;
        *latest = Some(view);
        ctx.publish::<MembershipChanged>(revision)?;
        Ok(())
    }
}

impl NodeSource for Catalog {
    async fn next(&self, ctx: &Ctx<'_, Call>, after: u64) -> Result<Option<NodeSnapshot>> {
        // Subscribe before the read. On any wake, including a history gap,
        // read the latest full view. The notification carries no grants.
        let mut events = ctx.subscribe::<MembershipChanged>()?;
        let observe = async {
            loop {
                if let Some(view) = self
                    .0
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|view| view.revision > after)
                {
                    return Result::Ok(Some(view.clone()));
                }
                events.wait_async().await?;
            }
        };
        match timeout(Duration::from_millis(400), observe).await {
            Ok(result) => result,
            Err(_) if after != 0 => Ok(None),
            Err(_) => Err("waiting for initial inventory".into()),
        }
    }
}

fn register_catalog(builder: &mut NodeBuilder, initial: Option<NodeSnapshot>) -> Result<()> {
    host::register(
        builder.kernel(),
        Manifest::new(CATALOG)
            .provide_named::<NodeSourceService>(CATALOG, 0)
            .provide::<InventoryInputService>(0)
            .emits::<MembershipChanged>()
            .observes::<MembershipChanged>(),
        move |ctx| {
            let catalog = Catalog(Arc::new(Mutex::new(initial.clone())));
            ctx.provide::<InventoryInputService>(catalog.clone())?;
            ctx.provide_named::<NodeSourceService>(CATALOG, catalog)
        },
    )?;
    Ok(())
}

async fn publish_inventory(
    node: &Node,
    discovery: Option<&Subscription>,
    revision: u64,
    members: &[NodeRecord],
) -> Result<()> {
    let discovery = discovery.ok_or("directory has no routing peers")?;
    let input = node
        .kernel()
        .service::<InventoryInputService>(node.scope())
        .ok_or("catalog input not assembled")?;
    InventoryInputService::bind(&input).replace(NodeSnapshot {
        revision,
        nodes: members.to_vec(),
    })?;
    let mut status = discovery.watch();
    timeout(Duration::from_secs(8), status.wait_for(|state| {
        matches!(*state, SourceState::Applied { revision: applied, .. } if applied == revision)
    })).await??;
    Ok(())
}

fn authorize_member(
    certs: &Path,
    front: bool,
    retain_bound: bool,
    row: &NodeRecord,
) -> Result<Option<Member>> {
    let peer = &row.id;
    if !(if front { WORKERS } else { FRONTS }).contains(&peer.as_str()) {
        return Err("unapproved test peer".into());
    }
    let certificate = leaf(certs, peer)?;
    let member = Member::new(peer, "lab", &row.incarnation);
    let mut member = if front {
        let address = row.address.as_deref().ok_or("missing peer address")?;
        let _: std::net::SocketAddr = address.parse()?;
        member.dial_tls(address, &format!("{peer}.test"), certificate)
    } else {
        member.accept_tls(certificate)
    };
    if retain_bound {
        member = member.retain_bound_calls_during_drain();
    }
    for (pool, ..) in POOLS {
        member = if front {
            member.import(pool)
        } else {
            member.export(pool)
        };
    }
    Ok(Some(member))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "launched as an independent process by the affinity acceptance test"]
async fn affinity_replica() -> Result<()> {
    let id = std::env::var("AFFINITY_REPLICA")?;
    let certs = PathBuf::from(std::env::var_os("AFFINITY_CERTS").ok_or("certs missing")?);
    let front = id.starts_with('c');
    let profile = std::env::var_os("AFFINITY_PROFILE").ok_or("profile missing")?;
    let config = NodeConfig::read(profile)?;
    let initial = records(serde_json::from_str(&std::env::var("AFFINITY_BOOTSTRAP")?)?);
    let endpoint = TcpListener::bind("127.0.0.1:0").await?;
    let address = endpoint.local_addr()?.to_string();
    let directory = id == "p1";
    let mut work = None;
    let product = ProductBuilder::new()
        .start_with(config, |builder, select| {
            if directory {
                register_store(builder)?;
                for &peer in FRONTS.iter().chain(WORKERS) {
                    builder.peer(peer).export_methods::<BindingStoreService>(
                        Some(STORE),
                        BindingStoreService::METHODS,
                    )?;
                }
            } else {
                builder.routing_capacity(8)?;
                builder.peer("p1").import_methods::<BindingStoreService>(
                    "store.proxy",
                    Some(STORE),
                    BindingStoreService::METHODS,
                )?;
                let (selections, issuers, gates) = pools(builder, &id, front, false)?;
                for selection in selections {
                    select.selection(selection.id(), move |value| {
                        if !value.is_null() {
                            return Err("fixture plugin accepts no profile settings".into());
                        }
                        Ok(selection.clone())
                    })?;
                }
                register_catalog(
                    builder,
                    (!initial.is_empty()).then(|| NodeSnapshot {
                        revision: 1,
                        nodes: initial.clone(),
                    }),
                )?;
                work = Some((issuers, gates));
            }
            Ok(())
        })
        .await?;
    let node = product.node().clone();

    let mut server: Option<Supervisor> = None;
    let mut link: Option<Connection> = None;
    let mut inventory = initial;
    let retain_bound = Arc::new(AtomicBool::new(false));
    let discovery;
    let gates;
    if let Some((issuers, drains)) = work {
        let directory_address = std::env::var("AFFINITY_DIRECTORY")?;
        let identity = tls(&certs, &id)?.trust("p1", leaf(&certs, "p1")?)?;
        let connection = node
            .connect_tls("p1", &directory_address, "p1.test", &identity)
            .await?;
        timeout(Duration::from_secs(8), connection.ready()).await??;
        link = Some(connection);
        if front {
            publish_issuers(&node, issuers)?;
        }
        let policy = retain_bound.clone();
        let pins = certs.clone();
        discovery = Some(
            Network::new(&node, tls(&certs, &id)?, Some(endpoint))?.follow(
                CATALOG,
                &[CATALOG],
                move |row| authorize_member(&pins, front, policy.load(Ordering::Acquire), row),
            )?,
        );
        gates = drains;
    } else {
        let mut identity = tls(&certs, &id)?;
        for &peer in FRONTS.iter().chain(WORKERS) {
            identity = identity.trust(peer, leaf(&certs, peer)?)?;
        }
        server = Some(node.listen_tls(endpoint, identity)?);
        gates = vec![];
        discovery = None;
    }
    println!("\n@{}", json!(address));
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = input.next_line().await? {
        let reply = match serde_json::from_str(&line)? {
            CommandFrame::Members(revision, rows) => {
                inventory = records(rows);
                publish_inventory(&node, discovery.as_ref(), revision, &inventory).await?;
                json!(true)
            }
            CommandFrame::Call(pool, key, subject, op) => {
                match run(&node, &pool, &key, &subject, op).await {
                    Ok(value) => json!({"ok": value}),
                    Err(error) => json!({"error": error.to_string()}),
                }
            }
            CommandFrame::RouteCounters => {
                let counters = node.routing_stats();
                json!([
                    counters.probes,
                    counters.sample_hits,
                    counters.locator_misses
                ])
            }
            CommandFrame::WaitDirectoryWithdrawn => {
                timeout(Duration::from_secs(10), async {
                    while node.status("p1")?.connected
                        || node
                            .kernel()
                            .service_named::<BindingStoreService>(node.scope(), STORE)
                            .is_some()
                    {
                        sleep(Duration::from_millis(20)).await;
                    }
                    Result::Ok(())
                })
                .await??;
                json!(true)
            }
            CommandFrame::StopNew => {
                for gate in &gates {
                    gate.stop_new_bindings();
                }
                json!(true)
            }
            CommandFrame::MarkDraining(revision, id, policy) => {
                let member = inventory
                    .iter_mut()
                    .find(|row| row.id == id)
                    .ok_or("unknown member")?;
                member.draining = true;
                retain_bound.store(policy, Ordering::Release);
                publish_inventory(&node, discovery.as_ref(), revision, &inventory).await?;
                json!(true)
            }
            CommandFrame::CloseAdmissions => {
                for gate in &gates {
                    gate.begin();
                }
                json!(true)
            }
            CommandFrame::End => break,
        };
        println!("@{reply}");
    }
    if let Some(discovery) = discovery {
        discovery.close().await?;
    }
    if let Some(link) = link {
        link.close().await?;
    }
    if let Some(server) = server {
        server.close().await?;
    }
    product.close().await
}

fn member(id: &str, generation: u64, node: &Process) -> (String, String, String) {
    (
        id.into(),
        format!("{id}-{generation}"),
        node.address.clone(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn affinity_survives_process_scale_and_refuses_retargeting() -> Result<()> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes)?;
    let certs =
        Certs(std::env::temp_dir().join(format!("affinity-{:x}", u64::from_ne_bytes(bytes))));
    let issued = Command::new("sh")
        .arg("verification/identities.sh")
        .arg(&certs.0)
        .args(FRONTS)
        .args(WORKERS)
        .arg("p1")
        .output()
        .await?;
    assert!(
        issued.status.success(),
        "{}",
        String::from_utf8_lossy(&issued.stderr)
    );

    let mut directory = Process::start(&certs.0, "p1", "").await?;
    let start = |id| Process::start(&certs.0, id, &directory.address);
    let (mut c1, mut c2, mut w1, mut w2, mut w3) = tokio::try_join!(
        start("c1"),
        start("c2"),
        start("w1"),
        start("w2"),
        start("w3"),
    )?;
    let mut fronts = vec![member("c1", 1, &c1), member("c2", 1, &c2)];
    let mut workers = vec![
        member("w1", 1, &w1),
        member("w2", 1, &w2),
        member("w3", 1, &w3),
    ];
    tokio::try_join!(
        w1.command(CommandFrame::Members(1, fronts.clone())),
        w2.command(CommandFrame::Members(1, fronts.clone())),
        w3.command(CommandFrame::Members(1, fronts.clone())),
        c1.command(CommandFrame::Members(1, workers.clone())),
        c2.command(CommandFrame::Members(1, workers.clone())),
    )?;
    let (original, peer) = tokio::try_join!(c1.locations(3), c2.locations(3))?;
    assert_eq!(original, peer);
    let id1 = original["w1"].clone();
    let id2 = original["w2"].clone();
    let ongoing = c1
        .call("red", "kept", "author", Use::Bind(original["w3"].clone()))
        .await?;
    assert_eq!(
        c1.call("red", "kept", "author", Use::Edit(None, true))
            .await?["node"],
        "w3"
    );
    // Both requests arrive via different controllers and different workers.
    for i in 0..24 {
        let key = format!("race-{i}");
        let (left, right) = tokio::try_join!(
            c1.call("red", &key, "author", Use::Bind(id1.clone())),
            c2.call("red", &key, "author", Use::Bind(id2.clone())),
        )?;
        assert_eq!(left, right);
    }
    let red: Binding = serde_json::from_value(
        c1.call("red", "doc", "author", Use::Bind(id1.clone()))
            .await?,
    )?;
    assert_eq!(
        c1.call("red", "doc", "author", Use::Edit(None, true))
            .await?["node"],
        "w1"
    );
    let blue_view: Snapshot =
        serde_json::from_value(c1.call("blue", "doc", "author", Use::View).await?)?;
    let blue: Binding = serde_json::from_value(
        c1.call(
            "blue",
            "doc",
            "author",
            Use::Bind(blue_view.candidates[0].instance.clone()),
        )
        .await?,
    )?;
    assert_ne!(red.key.isolation, blue.key.isolation);
    assert!(
        c2.call(
            "blue",
            "doc",
            "reviewer",
            Use::Edit(Some(red.clone()), true)
        )
        .await
        .is_err()
    );
    assert_eq!(
        c2.call("blue", "doc", "author", Use::Edit(None, true))
            .await?["binding"],
        json!(blue)
    );
    assert!(
        c2.call("red", "doc", "reviewer", Use::Direct(id1.clone()))
            .await
            .is_err()
    );
    assert!(
        c2.call("red", "doc", "reviewer", Use::Forged(id1.clone()))
            .await
            .is_err()
    );

    let expanding = Instant::now();
    let (mut c3, mut w4, mut w5) = tokio::try_join!(
        Process::start_with_inventory(&certs.0, "c3", &directory.address, &workers),
        start("w4"),
        start("w5"),
    )?;
    fronts.push(member("c3", 1, &c3));
    workers.extend([member("w4", 1, &w4), member("w5", 1, &w5)]);
    let scale = async {
        tokio::try_join!(
            w1.command(CommandFrame::Members(2, fronts.clone())),
            w2.command(CommandFrame::Members(2, fronts.clone())),
            w3.command(CommandFrame::Members(2, fronts.clone())),
            w4.command(CommandFrame::Members(2, fronts.clone())),
            w5.command(CommandFrame::Members(2, fronts.clone())),
            c1.command(CommandFrame::Members(2, workers.clone())),
        )?;
        assert_eq!(c3.locations(3).await?, original);
        c3.command(CommandFrame::Members(2, workers.clone()))
            .await?;
        let view = c3.locations(5).await?;
        for (worker, instance) in &original {
            assert_eq!(view.get(worker), Some(instance));
        }
        Result::Ok((view, expanding.elapsed()))
    };
    let concurrent = async {
        let mut latencies = Vec::with_capacity(24);
        for _ in 0..24 {
            let started = Instant::now();
            let result = c2
                .call("red", "doc", "reviewer", Use::Edit(None, false))
                .await?;
            assert_eq!(result["binding"], json!(red));
            latencies.push(started.elapsed());
            sleep(Duration::from_millis(10)).await;
        }
        Ok(latencies)
    };
    let ((view, ready), mut latencies) = tokio::try_join!(scale, concurrent)?;
    latencies.sort_unstable();
    eprintln!(
        "single-host scale-ready-ms={} existing-call-p95-us={} existing-call-max-us={}",
        ready.as_millis(),
        latencies[(latencies.len() * 95).div_ceil(100) - 1].as_micros(),
        latencies.last().unwrap().as_micros(),
    );
    c2.command(CommandFrame::Members(2, workers.clone()))
        .await?;
    let (left, right) = tokio::try_join!(c1.locations(5), c2.locations(5))?;
    assert_eq!(left, view);
    assert_eq!(right, view);
    let mut new = 0;
    for i in 0..12 {
        let key = format!("new-{i}");
        let worker = if i % 2 == 0 { "w4" } else { "w5" };
        let claimed = c3
            .call("red", &key, "author", Use::Bind(view[worker].clone()))
            .await?;
        let result = c3
            .call("red", &key, "author", Use::Edit(None, true))
            .await?;
        assert_eq!(result["node"], worker);
        assert_eq!(result["binding"], claimed);
        assert_eq!(
            c2.call("red", &key, "reviewer", Use::Edit(None, false))
                .await?["binding"],
            claimed
        );
        new += 1;
    }
    for _ in 0..24 {
        let reply = c3
            .call("red", "doc", "reviewer", Use::Edit(None, false))
            .await?;
        assert_eq!(reply["subject"], "reviewer");
        assert_eq!(reply["binding"], json!(red));
    }

    let mut stale = red.clone();
    stale.generation = 2.try_into()?;
    let out = c3
        .call("red", "doc", "reviewer", Use::Edit(Some(stale), false))
        .await;
    assert!(out.unwrap_err().to_string().contains("Stale"));
    let mut redirected = red.clone();
    redirected.instance = id2.clone();
    let out = c3
        .call("red", "doc", "reviewer", Use::Edit(Some(redirected), false))
        .await;
    assert!(out.unwrap_err().to_string().contains("Stale"));
    c1.child.kill().await?;

    c3.command(CommandFrame::MarkDraining(3, "w1".into(), false))
        .await?;
    let closed = c3
        .call("red", "doc", "reviewer", Use::Edit(None, false))
        .await;
    assert!(closed.unwrap_err().to_string().contains("Draining"));
    c3.command(CommandFrame::MarkDraining(4, "w1".into(), true))
        .await?;
    assert!(
        c3.view(5)
            .await?
            .candidates
            .iter()
            .find(|c| c.instance == id1)
            .unwrap()
            .draining
    );
    let new_binding = c3
        .call(
            "red",
            "new-on-member-drain",
            "author",
            Use::Bind(id1.clone()),
        )
        .await;
    assert!(new_binding.unwrap_err().to_string().contains("Draining"));
    let ordinary = c3
        .call(
            "red",
            "plain-on-member-drain",
            "author",
            Use::Ordinary(id1.clone()),
        )
        .await;
    assert!(ordinary.unwrap_err().to_string().contains("Draining"));
    assert_eq!(
        c3.call("red", "doc", "reviewer", Use::Edit(None, false))
            .await?["node"],
        "w1"
    );

    w1.command(CommandFrame::StopNew).await?;
    assert!(
        c3.call("red", "new-on-drained", "author", Use::Bind(id1.clone()))
            .await
            .is_err()
    );
    assert_eq!(
        c3.call("red", "doc", "reviewer", Use::Edit(None, false))
            .await?["node"],
        "w1"
    );
    w1.command(CommandFrame::CloseAdmissions).await?;
    let closed_export = c3
        .call("red", "doc", "reviewer", Use::Edit(None, false))
        .await;
    assert!(closed_export.unwrap_err().to_string().contains("Draining"));
    // Withdraw a draining worker and kill a second one without notice.
    // The two entrances observe the shrink at different times. The retained
    // document on w3 must stay reachable while these links are torn down.
    workers.truncate(3);
    let shrink = async {
        w4.command(CommandFrame::StopNew).await?;
        assert_eq!(
            c3.call("red", "new-0", "reviewer", Use::Edit(None, false))
                .await?["node"],
            "w4"
        );
        w5.child.kill().await?;
        c3.command(CommandFrame::Members(5, workers.clone()))
            .await?;
        let remaining = c3.view(3).await?;
        assert!(
            remaining
                .candidates
                .iter()
                .all(|c| original.values().any(|i| i == &c.instance))
        );
        w4.child.kill().await?;
        Result::Ok(())
    };
    let continuing = async {
        for _ in 0..24 {
            let edit = c2
                .call("red", "kept", "reviewer", Use::Edit(None, false))
                .await?;
            assert_eq!(edit["node"], "w3");
            assert_eq!(edit["binding"], ongoing);
            sleep(Duration::from_millis(10)).await;
        }
        Result::Ok(())
    };
    tokio::try_join!(shrink, continuing)?;
    c2.command(CommandFrame::Members(3, workers.clone()))
        .await?;
    c2.view(3).await?;
    for ingress in [&mut c2, &mut c3] {
        for key in ["new-0", "new-1"] {
            let gone = ingress
                .call("red", key, "reviewer", Use::Edit(None, false))
                .await;
            assert!(gone.unwrap_err().to_string().contains("Unavailable"));
        }
        let live = ingress
            .call("red", "kept", "reviewer", Use::Edit(None, false))
            .await?;
        assert_eq!(live["binding"], ongoing);
        assert_eq!(live["node"], "w3");
    }
    let mut wrong = red.clone();
    wrong.generation = 2.try_into()?;
    assert_eq!(
        c3.call("red", "doc", "author", Use::Release(wrong)).await?,
        false
    );

    w1.child.kill().await?;
    let mut replacement = start("w1").await?;
    workers[0] = member("w1", 2, &replacement);
    replacement
        .command(CommandFrame::Members(1, fronts))
        .await?;
    c3.command(CommandFrame::Members(6, workers)).await?;
    let visible = c3.view(3).await?;
    assert!(
        !visible
            .candidates
            .iter()
            .any(|candidate| candidate.instance == id1)
    );
    // A real old locator after same-name replacement. Let the previous
    // sample expire. The deterministic clock test checks exact probe counts.
    sleep(Duration::from_millis(55)).await;
    let before: [u64; 3] = serde_json::from_value(c3.command(CommandFrame::RouteCounters).await?)?;
    for _ in 0..16 {
        let error = c3
            .call("red", "doc", "reviewer", Use::Ordinary(id1.clone()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Unavailable"), "{error}");
    }
    let after: [u64; 3] = serde_json::from_value(c3.command(CommandFrame::RouteCounters).await?)?;
    assert_eq!(after[2] - before[2], 16);
    eprintln!(
        "retired locator over mTLS: 16 rejected, {} probes, {} sample hits",
        after[0] - before[0],
        after[1] - before[1]
    );
    assert!(
        c3.call("red", "doc", "reviewer", Use::Edit(None, false))
            .await
            .is_err()
    );
    assert_eq!(
        c3.call("red", "doc", "author", Use::Bind(id2.clone()))
            .await?,
        json!(red)
    );
    assert_eq!(
        c3.call("red", "doc", "author", Use::Release(red)).await?,
        true
    );
    assert!(
        c3.call("red", "doc", "author", Use::Bind(id2.clone()))
            .await
            .is_err()
    );

    let active: Binding = serde_json::from_value(
        c3.call("red", "live", "author", Use::Bind(id2.clone()))
            .await?,
    )?;
    c3.call("red", "live", "author", Use::Edit(None, true))
        .await?;
    directory.child.kill().await?;
    tokio::try_join!(
        c3.command(CommandFrame::WaitDirectoryWithdrawn),
        w2.command(CommandFrame::WaitDirectoryWithdrawn),
    )?;
    let reply = c3
        .call("red", "live", "reviewer", Use::Edit(Some(active), false))
        .await;
    assert!(reply.unwrap_err().to_string().contains("Unavailable"));
    assert!(
        c3.call("red", "new-after-outage", "author", Use::Bind(id2.clone()))
            .await
            .is_err()
    );
    assert_eq!(
        c3.call("red", "ordinary", "reviewer", Use::Ordinary(id2))
            .await?,
        "w2"
    );

    eprintln!(
        "affinity acceptance: 24 claim races, {new} new bindings on w4/w5, 24 continuations during expansion, 24 via a new ingress, 24 during shrink, two tenants, ingress 2→3→2, providers 3→5→3, same-name restart, directory outage"
    );
    Ok(())
}
