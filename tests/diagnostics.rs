//! Public read APIs must describe one commit without becoming a lease.
use kernel::{
    CapacityBlocker, ComponentState, KernelBuilder, Manifest, Service, ServiceId, Target,
};
use std::num::NonZeroUsize;
use std::task::{Context, Waker};

struct Probe;
impl Service for Probe {
    const ID: ServiceId = ServiceId {
        name: "probe",
        major: 1,
    };
    type Api = ();
}

fn pair() -> KernelBuilder {
    #[cfg(feature = "scheduling")]
    let mut builder = KernelBuilder::with_service_channels();
    #[cfg(not(feature = "scheduling"))]
    let mut builder = KernelBuilder::new();
    for id in ["primary", "backup"] {
        builder
            .register(Manifest::new(id).provides::<Probe>(1), |ctx| {
                ctx.publish::<Probe>(Box::new(()))
            })
            .unwrap();
    }
    builder
}

#[test]
fn readiness_distinguishes_standby_from_a_refresh_waiting_for_capacity() {
    for global in [false, true] {
        let mut builder = pair();
        let expected = if global {
            builder.preparation_limit(NonZeroUsize::MIN);
            CapacityBlocker::KernelPreparations
        } else {
            builder.scope_preparation_limit(NonZeroUsize::MIN);
            CapacityBlocker::ScopePreparations
        };
        builder
            .register_async(Manifest::new("busy"), |_| Box::pin(std::future::pending()))
            .unwrap();
        let k = builder.build();
        let target = Target::from_ids(&["primary", "backup"]).prefer(&["primary", "backup"]);
        k.set_target("app", target).unwrap();
        let initial = k.scope_readiness("app").unwrap();
        assert_eq!(initial.standby_for["backup"], "primary");
        assert!(initial.capacity_blocker.is_none());
        let scope = if global { "other" } else { "app" };
        let mut busy = Box::pin(k.set_target_async(scope, Target::from_ids(&["busy"])));
        assert!(
            busy.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let observation = k.begin_availability_observation(&initial.registry).unwrap();
        assert!(k.report_availability(observation, &["backup"]).is_err());
        let blocked = k.scope_snapshot("app").unwrap();
        assert_eq!(blocked.capacity_blocker, Some(expected));
        assert!(blocked.target.as_ref().unwrap().waiting_for_capacity);
        // Withdrawal publishes immediately, even when activating the
        // replacement still needs a preparation slot.
        assert_eq!(blocked.registry.revision(), initial.registry.revision() + 1);
        assert_eq!(
            blocked.target.as_ref().unwrap().revision,
            blocked.registry.revision()
        );
        assert_eq!(blocked.usage.revision, blocked.registry.revision());
        assert_eq!(
            blocked.registry.components[0].state,
            ComponentState::Withdrawn
        );
        assert!(!blocked.registry.services[0].available);
        assert!(blocked.standby_for.is_empty());
        drop(busy);
        let recovered = k.scope_readiness("app").unwrap();
        assert!(recovered.capacity_blocker.is_none());
        assert_eq!(recovered.standby_for["primary"], "backup");
        assert!(recovered.registry.services[0].available);
        assert_eq!(initial.standby_for["backup"], "primary");
    }
}

#[test]
fn concurrent_replacement_never_splices_two_revisions_into_one_read() {
    use std::sync::mpsc::sync_channel;

    let k = pair().build();
    let next = |i| {
        let ids = if i % 2 == 1 {
            ["primary", "absent_a"]
        } else {
            ["backup", "absent_b"]
        };
        k.set_target("app", Target::from_ids(&ids)).unwrap()
    };
    assert_eq!(next(1).revision, 1);
    // Race a publication with each read. Either adjacent revision is valid
    // but its report, usage, service and activation must all agree.
    std::thread::scope(|threads| {
        let (start, requests) = sync_channel(0);
        let (done, commits) = sync_channel(0);
        threads.spawn(move || {
            for i in requests {
                done.send(next(i).revision).unwrap();
            }
        });
        for i in 2..=257 {
            start.send(i).unwrap();
            let snapshot = if i % 2 == 0 {
                k.scope_readiness("app")
            } else {
                k.scope_snapshot("app")
            }
            .unwrap();
            assert_eq!(commits.recv().unwrap(), i);
            let revision = snapshot.registry.revision();
            assert!((i - 1..=i).contains(&revision));
            let (active, missing) = if revision % 2 == 1 {
                ("primary", "absent_a")
            } else {
                ("backup", "absent_b")
            };
            let target = snapshot.target.unwrap();
            assert_eq!(target.revision, revision);
            assert_eq!(target.unregistered, [missing]);
            assert_eq!(snapshot.usage.revision, revision);
            assert_eq!(snapshot.registry.components[0].component, active);
            assert_eq!(
                snapshot.registry.components[0].activation_revision,
                revision
            );
            assert_eq!(snapshot.registry.services[0].binding.provider, active);
            #[cfg(feature = "scheduling")]
            if i % 2 == 0 {
                assert!(snapshot.providers.is_empty());
            } else {
                assert_eq!(
                    snapshot.providers.keys().copied().collect::<Vec<_>>(),
                    [active]
                );
            }
        }
    });
}
