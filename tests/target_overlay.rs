//! Host extensions of a product target must keep the original restrictions.
use kernel::{
    ComponentSelection, KernelBuilder, Manifest, PrepareError, ReconcileError, Service, ServiceId,
    ServiceKey, Target,
};

struct Data;
impl Service for Data {
    const ID: ServiceId = ServiceId {
        name: "private",
        major: 1,
    };
    type Api = usize;
}

#[test]
fn planned_edit_cannot_indirectly_withdraw_an_exact_retained_activation() {
    fn ready<T>(future: impl std::future::Future<Output = T>) -> T {
        use std::task::{Context, Poll, Waker};
        let Poll::Ready(result) =
            std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("synchronous factories suspended target edit");
        };
        result
    }
    let mut builder = KernelBuilder::new();
    builder
        .register(Manifest::new("data").provides::<Data>(0), |ctx| {
            ctx.publish::<Data>(Box::new(7))
        })
        .unwrap();
    builder
        .register(Manifest::new("export").requires::<Data>(0), |_| Ok(()))
        .unwrap();
    builder
        .register(Manifest::new("other"), |_| Ok(()))
        .unwrap();
    let kernel = builder.build();
    kernel
        .set_target("app", Target::from_ids(&["data", "export", "other"]))
        .unwrap();
    let initial = kernel.registry("app").unwrap();
    let changes = Target::from_ids(&["export", "other"]);
    assert!(matches!(
        ready(kernel.set_target_retaining_at(&initial, changes.clone(), &["export"])),
        Err(ReconcileError::Prepare(PrepareError::RetentionRequired(
            "export"
        )))
    ));
    assert_eq!(kernel.status("app").revision, initial.revision());
    assert!(kernel.service::<Data>("app").is_some());

    ready(kernel.set_target_retaining_at(
        &initial,
        Target::from_ids(&["data", "export"]),
        &["export"],
    ))
    .unwrap();
    assert!(matches!(
        ready(kernel.set_target_retaining_at(&initial, changes, &[])),
        Err(ReconcileError::Prepare(PrepareError::StaleRegistry))
    ));
    let current = kernel.registry("app").unwrap();
    kernel.revoke_components_at(&current, &["data"]).unwrap();
    ready(kernel.set_target_async("app", Target::from_ids(&["export"]))).unwrap();
    assert!(kernel.status("app").components.is_empty());
}

#[test]
fn adding_roots_preserves_child_grants_preferences_and_isolation() {
    let mut b = KernelBuilder::new();
    for id in ["entry", "backup", "child", "bridge"] {
        b.register(Manifest::new(id), |_| Ok(())).unwrap();
    }
    let k = b.build();
    let base = Target::from_ids(&["backup", "entry"])
        .allow_child("entry", ComponentSelection::new("child"))
        .prefer(&["entry", "backup"])
        .isolate::<Data>(None);
    let target = base
        .clone()
        .with_components(&[ComponentSelection::new("bridge")]);
    assert!(target.contains_component("child"));
    assert!(!base.contains_component("bridge"));
    assert!(target.is_service_isolated(ServiceKey::unnamed(Data::ID)));
    assert!(!target.is_service_isolated(ServiceKey::named(Data::ID, "other")));
    let before = k.set_target("a", target.clone()).unwrap();
    assert_eq!(before.standby, ["backup"]);
    let report = k.set_target("a", target.clone()).unwrap();
    assert_eq!(report.revision, before.revision);
    assert!(
        k.set_target(
            "a",
            target.with_components(&[ComponentSelection::new("entry")])
        )
        .is_err()
    );
    let current = k.registry("a").unwrap();
    assert_eq!(current.revision(), before.revision);
    let mut ids = current
        .components
        .iter()
        .map(|c| c.component)
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, ["bridge", "entry"]);
}

#[test]
fn revocation_survives_health_refresh_but_not_a_new_grant() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("link").provides::<Data>(0), |c| {
        c.publish::<Data>(Box::new(9))
    })
    .unwrap();
    b.register(Manifest::new("client").requires::<Data>(0), |_| Ok(()))
        .unwrap();
    b.register(Manifest::new("sibling"), |_| Ok(())).unwrap();
    let k = b.build();
    let ids = ["client", "link", "sibling"];
    k.set_target("app", Target::from_ids(&ids)).unwrap();
    let initial = k.registry("app").unwrap();
    let old = k.service::<Data>("app").unwrap();
    let health = k.begin_availability_observation(&initial).unwrap();
    let after = k.revoke_components_at(&initial, &["link"]).unwrap();
    assert_eq!(after.components, ["sibling"]);
    assert!(old.call(|v, _| *v).is_err());
    assert!(k.revoke_components_at(&initial, &["sibling"]).is_err());
    k.report_availability(health, &ids).unwrap();
    assert_eq!(k.status("app").components, ["sibling"]);
    assert!(k.service::<Data>("app").is_none());
    let current = k.registry("app").unwrap();
    k.revoke_components_at(&current, &["link"]).unwrap();
    assert_eq!(current.revision(), k.status("app").revision);
    k.set_target("app", Target::from_ids(&["client", "sibling"]))
        .unwrap();
    k.set_target("app", Target::from_ids(&ids)).unwrap();
    assert_eq!(
        k.service::<Data>("app").unwrap().call(|v, _| *v).unwrap(),
        9
    );
    assert!(old.call(|v, _| *v).is_err());
    assert!(k.status("app").components.contains(&"client"));
}

#[test]
fn revoking_a_waiting_component_also_blocks_late_activation() {
    let mut b = KernelBuilder::new();
    b.register(Manifest::new("link").provides::<Data>(0), |c| {
        c.publish::<Data>(Box::new(8))
    })
    .unwrap();
    b.register(Manifest::new("client").requires::<Data>(0), |_| Ok(()))
        .unwrap();
    let k = b.build();
    k.set_target("app", Target::from_ids(&["client"])).unwrap();
    let before = k.registry("app").unwrap();
    k.revoke_components_at(&before, &["client"]).unwrap();
    k.set_target("app", Target::from_ids(&["client", "link"]))
        .unwrap();
    assert_eq!(k.status("app").components, ["link"]);
    k.set_target("app", Target::from_ids(&["link"])).unwrap();
    k.set_target("app", Target::from_ids(&["client", "link"]))
        .unwrap();
    assert_eq!(k.status("app").components, ["link", "client"]);
}
