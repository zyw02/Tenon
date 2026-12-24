use plugin_sdk::{
    host::{self, ComponentSelection, Target},
    prelude::*,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

#[service(key = "admin", version = "1.0")]
trait Admin {
    async fn change(&self, ctx: &Ctx<'_, Call>, enable: bool) -> Result<()>;
}
struct Parent(ChildSlot);
impl Admin for Parent {
    async fn change(&self, c: &Ctx<'_, Call>, enable: bool) -> Result<()> {
        if enable {
            self.0.mount(c).await?;
        } else {
            self.0.unmount(c).await?;
        }
        Ok(())
    }
}

#[service(key = "read", version = "1.0")]
trait Read {
    fn current(&self) -> Result<u32>;
}
struct Value(u32);
impl Read for Value {
    fn current(&self) -> Result<u32> {
        Ok(self.0)
    }
}

struct Child(Arc<AtomicUsize>);
impl Plugin for Child {
    type Config = u32;
    fn validate(value: &u32) -> StartResult {
        if *value == 0 {
            return Err("empty config".into());
        }
        Ok(())
    }
    async fn apply(&self, c: &mut Ctx<'_, Setup>, cfg: &u32) -> StartResult {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        c.provide::<ReadService>(Value(*cfg))
    }
}

#[tokio::test]
async fn child_is_authorized_by_the_host_and_only_the_owner_can_change_it() {
    let mut b = host::builder();
    for (who, child) in [("app", "child"), ("other", "child")] {
        host::register(
            &mut b,
            Manifest::new(who).provide_named::<AdminService>(who, 0),
            move |ctx| ctx.provide_named::<AdminService>(who, Parent(ctx.child(child))),
        )
        .unwrap();
    }
    host::register_configured(
        &mut b,
        Manifest::new("child").provide::<ReadService>(0),
        || Child(Arc::default()),
    )
    .unwrap();
    let k = b.build();
    k.set_target_async(
        "s",
        Target::from_ids(&["app", "other"])
            .allow_child("app", ComponentSelection::configured_value("child", 3u32)),
    )
    .await
    .unwrap();
    let parent = k.service_named::<AdminService>("s", "app").unwrap();
    let peer = k.service_named::<AdminService>("s", "other").unwrap();
    let h = AdminService::bind(&parent);
    assert!(AdminService::bind(&peer).change(true).await.is_err());
    h.change(true).await.unwrap();
    let read = k.service::<ReadService>("s").unwrap();
    assert_eq!(ReadService::bind(&read).current().unwrap(), 3);
    assert!(AdminService::bind(&peer).change(false).await.is_err());
    h.change(false).await.unwrap();
    assert!(ReadService::bind(&read).current().is_err());
    h.change(true).await.unwrap();
    assert_eq!(
        ReadService::bind(&k.service::<ReadService>("s").unwrap())
            .current()
            .unwrap(),
        3
    );
}

#[tokio::test]
async fn config_update_is_atomic_bad_values_do_not_publish_and_restart_is_explicit() {
    let mut b = host::builder();
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    host::register_configured(
        &mut b,
        Manifest::new("child").provide::<ReadService>(0),
        move || Child(c.clone()),
    )
    .unwrap();
    let k = b.build();
    let update = |n: u32| Target::new(&[ComponentSelection::configured_value("child", n)]);
    k.set_target_async("s", update(1)).await.unwrap();
    let handle = k.service::<ReadService>("s").unwrap();
    let c = ReadService::bind(&handle);
    for (cfg, expected, starts) in [(1, 1, 1), (0, 1, 1), (2, 2, 2), (2, 2, 2)] {
        assert_eq!(k.set_target_async("s", update(cfg)).await.is_ok(), cfg != 0);
        let current = k.service::<ReadService>("s").unwrap();
        assert_eq!(ReadService::bind(&current).current().unwrap(), expected);
        if expected == 1 {
            assert_eq!(c.current().unwrap(), 1);
        } else {
            assert!(matches!(
                c.current().unwrap_err().downcast_ref::<CallError>(),
                Some(CallError::Retired)
            ));
        }
        assert_eq!(count.load(Ordering::SeqCst), starts);
    }
    k.set_target_async(
        "s",
        Target::new(&[ComponentSelection::configured("child", 2u32)]),
    )
    .await
    .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 3);
    let latest = k.service::<ReadService>("s").unwrap();
    assert_eq!(ReadService::bind(&latest).current().unwrap(), 2);
}

#[test]
fn local_plugin_is_scoped_keeps_metadata_and_disposes_only_its_own_effects() {
    let mut b = host::builder();
    let saved: Arc<Mutex<Option<Fiber>>> = Arc::default();
    let copy = saved.clone();
    let counts = Arc::new(AtomicUsize::new(0));
    let c = counts.clone();
    host::register(&mut b, Manifest::new("parent"), move |ctx| {
        let log = c.clone();
        let fiber = ctx.extend(42u32).plugin(move |child| {
            assert_eq!(child.meta::<u32>(), Some(&42u32));
            let l = log.clone();
            child.effect(move || {
                l.fetch_add(1, Ordering::SeqCst);
                Ok(move || {
                    l.fetch_add(10, Ordering::SeqCst);
                    Ok(())
                })
            })?;
            Ok(())
        })?;
        assert_eq!(fiber.state(), FiberState::Pending);
        *copy.lock().unwrap() = Some(fiber);
        Ok(())
    })
    .unwrap();
    let k = b.build();
    k.set_target("s", Target::from_ids(&["parent"])).unwrap();
    let f = saved.lock().unwrap().take().unwrap();
    assert_eq!(f.state(), FiberState::Active);
    assert_eq!(counts.load(Ordering::SeqCst), 1);
    assert!(f.dispose().unwrap());
    assert_eq!(f.state(), FiberState::Disposed);
    assert_eq!(counts.load(Ordering::SeqCst), 11);
    k.set_target("s", Target::default()).unwrap();
    assert!(!f.dispose().unwrap());
    assert_eq!(counts.load(Ordering::SeqCst), 11);
}
