#![cfg(feature = "services")]
#![recursion_limit = "256"]
mod support;
use plugin_abi::events::EventShape;
use plugin_dylib_host::{
    Host,
    services::{Contracts, Description, Registered, Shape},
};
use plugin_sdk::{
    channel::{LocalService, WireService},
    host::{self, ComponentSelection, PluginBatch, Target},
};
use serde_json::json;
use std::sync::Arc;
use support::*;
include!("fixtures/event_contracts.rs");
include!("fixtures/incremental_gate.rs");

fn topic<E: plugin_sdk::Event>(mode: &str) -> EventShape {
    EventShape {
        topic: E::ID.name.into(),
        version: format!("{}.{}", E::ID.major, E::MINOR),
        mode: mode.into(),
        signature: E::SIGNATURE.into(),
        phase: None,
    }
}
fn service<S: LocalService + WireService>() -> Shape {
    Shape {
        key: S::ID.name.into(),
        version: format!("{}.{}", S::ID.major, S::MINOR),
        methods: S::ARITIES.iter().map(|&(key, n)| (key.into(), n)).collect(),
        affinity: S::AFFINITY_METHODS.iter().map(|m| (*m).into()).collect(),
        signatures: S::SIGNATURES
            .iter()
            .map(|&(key, s)| (key.into(), s.into()))
            .collect(),
    }
}
fn emitter() -> Description {
    let mut d = Description::new("late-emitter");
    d.provide.push(service::<PortService>());
    d.inject.push(service::<GateService>());
    d.observes.push(topic::<Record>("emit"));
    d.emits = vec![
        topic::<Audit>("emit"),
        topic::<Record>("emit"),
        topic::<Notify>("parallel"),
        topic::<Before>("bail"),
        topic::<Decide>("serial"),
        topic::<Check>("waterfall"),
        topic::<Around>("waterfall_async"),
    ];
    d
}
fn listener(phase: &str) -> Description {
    let mut d = Description::new("late-listener");
    d.observes
        .extend([topic::<Audit>("emit"), topic::<Notify>("parallel")]);
    let mut around = topic::<Around>("waterfall_async");
    around.phase = Some(phase.into());
    d.hooks.extend([
        around,
        topic::<Check>("waterfall"),
        topic::<Before>("bail"),
        topic::<Decide>("serial"),
    ]);
    d
}
fn contracts() -> Contracts {
    let mut c = Contracts::new().with_incremental_events();
    c.add::<PortService>()
        .unwrap()
        .add::<GateService>()
        .unwrap();
    c
}

#[test]
fn preview_matches_registration_for_mixed_events_and_scheduling() {
    let mut catalog = Contracts::new()
        .with_incremental_events()
        .with_incremental_services();
    catalog.add_event::<Record>().unwrap();
    catalog.add_event::<Notify>().unwrap();
    catalog.add_event::<Check>().unwrap();
    let preview = |spec| {
        catalog.preview(
            "late-listener",
            spec,
            &[],
            Some(&[]),
            "late-listener",
            "1.0.0",
        )
    };
    // An uncommitted preview cannot fix the phase for a subsequent listener.
    preview(listener("after")).unwrap();
    let mut sender = Description::new("late-listener");
    sender.emits = emitter().emits;
    let mut sync = sender.clone();
    sync.observes.push(topic::<Audit>("emit"));
    let mut asynchronous = sender.clone();
    asynchronous.hooks.push(listener("around").hooks.remove(0));
    let mut mixed = listener("around");
    mixed.provide.push(service::<PortService>());
    for d in [
        sender,
        sync,
        asynchronous
            .clone()
            .scheduling(plugin_abi::services::Scheduling::SINGLE),
        asynchronous,
        mixed,
    ] {
        let doc = preview(d.clone()).unwrap();
        let resolved = catalog.resolve("late-listener", d).unwrap();
        assert_eq!(doc, resolved.plugin_json("late-listener", "1.0.0").unwrap());
    }
    assert!(preview(listener("after")).is_err());
}

#[test]
fn rejected_declarations_cannot_pin_a_topic_or_hook_phase() {
    let mut closed = Contracts::new();
    closed
        .add::<PortService>()
        .unwrap()
        .add::<GateService>()
        .unwrap();
    assert!(closed.resolve("late-emitter", emitter()).is_err());
    assert!(closed.resolve("late-listener", listener("around")).is_err());

    let mut c = contracts().with_incremental_services();
    assert!(
        c.validate_replacement("late-listener", listener("around"))
            .is_err()
    );
    let mut invalid_batch = listener("after");
    let mut invalid_service = service::<PortService>();
    invalid_service.key = "aios.reserved".into();
    invalid_batch.provide.push(invalid_service);
    assert!(c.resolve("late-listener", invalid_batch).is_err());
    // No reservation even for the *valid* entries in a rejected batch.
    assert!(
        c.validate_replacement("late-listener", listener("after"))
            .is_err()
    );
    // A rejected event in the same batch cannot reserve a service either.
    let mut invalid_event = listener("after");
    let mut new_service = service::<PortService>();
    new_service.key = "late.service".into();
    invalid_event.provide.push(new_service.clone());
    invalid_event.hooks[0].mode = "emit".into();
    assert!(c.resolve("late-listener", invalid_event).is_err());
    let mut service_only = Description::new("service-only");
    new_service.version = "2.0".into();
    service_only.provide.push(new_service);
    assert!(c.resolve("service-only", service_only).is_ok());

    c.resolve("late-emitter", emitter()).unwrap();
    assert!(c.add_event::<Audit>().is_err());
    // All topic shapes are known but receive phase is not. Replacement checks
    // must not fix it, and an observe-only registration cannot masquerade as a Hook.
    assert!(
        c.validate_replacement("late-listener", listener("before"))
            .is_err()
    );
    let mut duplicate = listener("after");
    duplicate.observes.push(topic::<Around>("waterfall_async"));
    assert!(c.resolve("late-listener", duplicate).is_err());
    let plugin = c.resolve("late-listener", listener("around")).unwrap();
    assert!(
        c.validate_replacement("late-listener", listener("around"))
            .is_ok()
    );
    assert!(c.resolve("late-listener", listener("after")).is_err());

    let doc = plugin.plugin_json("late-listener", "1.0.0").unwrap();
    assert_eq!(
        doc["observes"][0],
        json!({"topic":"audit", "version":"1.0"})
    );
    assert!(
        doc["hooks"]
            .as_array()
            .unwrap()
            .contains(&json!({"hook":"around", "phase":"around", "version":"1.0"}))
    );
    let mut observes_hook = listener("around");
    observes_hook.hooks.remove(0);
    observes_hook
        .observes
        .push(topic::<Around>("waterfall_async"));
    assert!(c.resolve("late-listener", observes_hook).is_err());
    for (field, value) in [
        ("version", "2.0"),
        ("mode", "emit"),
        ("signature", "String -> String"),
    ] {
        let mut d = emitter();
        let shape = d.emits.last_mut().unwrap();
        match field {
            "version" => shape.version = value.into(),
            "mode" => shape.mode = value.into(),
            _ => shape.signature = value.into(),
        }
        assert!(
            c.resolve("late-emitter", d).is_err(),
            "accepted {field} mismatch"
        );
    }
    let c = contracts();
    c.resolve("late-listener", listener("around")).unwrap();
    c.resolve("late-emitter", emitter()).unwrap();
}

#[derive(Default)]
struct Barrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
struct GateImpl(Arc<Barrier>);
impl Gate for GateImpl {
    async fn wait(&self, id: u64) -> Result<()> {
        if id == 0 {
            self.0.entered.notify_one();
            self.0.release.notified().await;
        }
        Ok(())
    }
}

fn install(
    c: &Contracts,
    k: &kernel::Kernel,
    h: &Host,
    id: &'static str,
    d: Description,
) -> Result<Registered> {
    let mut batch = PluginBatch::new();
    let reg = c.resolve(id, d)?.register(&mut batch, h)?;
    batch.install(k)?;
    Ok(reg)
}

#[tokio::test]
async fn approved_topics_hot_load_switch_and_drain_without_replacing_the_emitter() -> Result<()> {
    let lab = Lab::new();
    let barrier = Arc::new(Barrier::default());
    let signal = barrier.clone();
    let mut b = host::builder();
    host::register(
        &mut b,
        Manifest::new("gate").provide::<GateService>(0),
        move |ctx| ctx.provide::<GateService>(GateImpl(signal.clone())),
    )?;
    let k = b.build();
    let h = Host::new(BUDGET, 4, WAIT)?.with_shared_runtime(1.try_into().unwrap());
    let base = ComponentSelection::new("gate");
    k.set_target(SCOPE, Target::new(std::slice::from_ref(&base)))?;

    let c = contracts();
    let emitter_path = lab.build("incremental_emitter.rs", "emitter");
    let send =
        install(&c, &k, &h, "late-emitter", emitter())?.select(SCOPE, artifact(&emitter_path, ""));
    let select = |listener| {
        let mut components = vec![base.clone(), send.selection()];
        components.extend(listener);
        k.set_target(SCOPE, Target::new(&components))
            .map(|r| r.revision)
    };
    let call = |id| {
        let port = k.service::<PortService>(SCOPE).unwrap();
        async move { tokio::time::timeout(WAIT, PortService::bind(&port).attempt(id)).await? }
    };
    select(None)?;
    let send_inode = h.report().live[0].inode.unwrap();
    assert_eq!(call(1).await?, "terminal|sync||");

    // Build a listener-only binary after the emitter is already running.
    let v1 = lab.build("incremental_listener.rs", "v1");
    let v2 = lab.build("incremental_listener.rs", "v2");
    let receiver = install(&c, &k, &h, "late-listener", listener("around"))?;
    let first = receiver.select(SCOPE, artifact(&v1, ""));
    let revision = select(Some(first.selection()))?;
    assert_eq!(select(Some(first.selection()))?, revision);
    assert_eq!(call(1).await?, "v1:terminal|v1:sync|audit:1|parallel:1");

    let port = k.service::<PortService>(SCOPE).unwrap();
    let pending = tokio::spawn(async move { PortService::bind(&port).attempt(0).await });
    tokio::time::timeout(WAIT, barrier.entered.notified()).await?;
    let old_inode = h
        .report()
        .live
        .iter()
        .find(|entry| entry.name == "late-listener")
        .unwrap()
        .inode
        .unwrap();
    assert!(
        select(Some(
            receiver.select(SCOPE, artifact(&v2, "fail")).selection()
        ))
        .is_err()
    );
    select(Some(receiver.select(SCOPE, artifact(&v2, "")).selection()))?;
    assert!(mapped(old_inode));
    barrier.release.notify_one();
    assert_eq!(
        tokio::time::timeout(WAIT, pending).await???,
        "v1:terminal|v1:sync|audit:2|parallel:2"
    );
    collect(&k);
    assert!(!mapped(old_inode));
    assert_eq!(call(1).await?, "v2:terminal|v2:sync|audit:1|parallel:1");
    assert!(mapped(send_inode));

    select(None)?;
    k.unregister_components(&["late-listener"])?;
    collect(&k);
    assert_eq!(call(1).await?, "terminal|sync||");
    assert!(mapped(send_inode));
    let receiver = install(&c, &k, &h, "late-listener", listener("around"))?;
    select(Some(receiver.select(SCOPE, artifact(&v1, "")).selection()))?;
    assert_eq!(call(1).await?, "v1:terminal|v1:sync|audit:1|parallel:1");
    unload(&k, &h);
    Ok(())
}
