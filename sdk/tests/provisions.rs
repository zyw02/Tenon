use plugin_sdk::{
    host::{self, Target},
    prelude::*,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

#[service(key = "memory", version = "1.0")]
trait Memory {
    fn read(&self) -> Result<u32>;
}
#[service(key = "other", version = "1.0")]
trait Other {
    fn stable(&self) -> Result<usize>;
}
struct Store(u32);
impl Memory for Store {
    fn read(&self) -> Result<u32> {
        Ok(self.0)
    }
}
struct Sibling(usize);
impl Other for Sibling {
    fn stable(&self) -> Result<usize> {
        Ok(self.0)
    }
}
#[derive(Default, Clone)]
struct Trace(Arc<Mutex<Vec<i64>>>);
impl Trace {
    fn push(&self, n: i64) {
        self.0.lock().unwrap().push(n)
    }
    fn check(&self, expected: &[i64]) {
        assert_eq!(*self.0.lock().unwrap(), expected)
    }
    fn consumers(&self, b: &mut host::KernelBuilder) {
        let log = self.clone();
        host::register(
            b,
            Manifest::new("app").uses_optional::<MemoryService>(0),
            move |ctx| {
                log.push(100);
                let l = log.clone();
                ctx.inject::<MemoryService>(move |body| {
                    let n = body.memory().read()? as i64;
                    l.push(n);
                    let trace = l.clone();
                    body.defer(move |_| {
                        trace.push(-n);
                        Ok(())
                    });
                    Ok(())
                })?;
                Ok(())
            },
        )
        .unwrap();
        let log = self.clone();
        host::register(
            b,
            Manifest::new("needs-memory").inject::<MemoryService>(0),
            move |ctx| {
                let n = ctx.memory().read()? as i64;
                log.push(1000 + n);
                let trace = log.clone();
                ctx.defer(move |_| {
                    trace.push(-1000 - n);
                    Ok(())
                });
                Ok(())
            },
        )
        .unwrap();
    }
}
#[tokio::test]
async fn reserve_set_withdraw_rebind_and_dispose_keep_the_owner_and_its_other_service() {
    let mut b = host::builder();
    let trace = Trace::default();
    trace.consumers(&mut b);
    let reg = Arc::new(Mutex::new(None));
    let copy = reg.clone();
    let n = Arc::new(AtomicUsize::new(0));
    let starts = n.clone();
    host::register(
        &mut b,
        Manifest::new("provider")
            .provide::<MemoryService>(0)
            .provide::<OtherService>(0),
        move |ctx| {
            *copy.lock().unwrap() = Some(ctx.reserve_service::<MemoryService>()?);
            assert!(ctx.reserve_service::<MemoryService>().is_err());
            ctx.provide::<OtherService>(Sibling(starts.fetch_add(1, SeqCst) + 1))
        },
    )
    .unwrap();
    let k = b.build();
    let target = || Target::from_ids(&["app", "provider", "needs-memory"]);
    let report = k.set_target("demo", target()).unwrap();
    let slot = reg.lock().unwrap().take().unwrap();
    assert_eq!(slot.state(), ProvisionState::Reserved);
    assert_eq!(report.suspended.len(), 1);
    assert_eq!(report.suspended[0].component, "needs-memory");
    assert!(k.service::<MemoryService>("demo").is_none());
    let stable = k.service::<OtherService>("demo").unwrap();
    trace.check(&[100]);
    slot.set(Store(3)).await.unwrap();
    assert_eq!(slot.state(), ProvisionState::Ready);
    let old = k.service::<MemoryService>("demo").unwrap();
    assert_eq!(MemoryService::bind(&old).read().unwrap(), 3);
    trace.check(&[100, 1003, 3]);
    assert!(slot.unset().await.unwrap());
    assert!(!slot.unset().await.unwrap());
    assert!(MemoryService::bind(&old).read().is_err());
    trace.check(&[100, 1003, 3, -3, -1003]);
    assert_eq!(OtherService::bind(&stable).stable().unwrap(), 1);
    assert_eq!(k.set_target("demo", target()).unwrap().suspended.len(), 1);
    slot.set(Store(4)).await.unwrap();
    trace.check(&[100, 1003, 3, -3, -1003, 1004, 4]);
    assert!(slot.dispose().await.unwrap());
    assert_eq!(slot.state(), ProvisionState::Disposed);
    assert!(!slot.dispose().await.unwrap());
    assert!(slot.set(Store(6)).await.is_err());
    assert_eq!(k.set_target("demo", target()).unwrap().suspended.len(), 1);
    assert_eq!(OtherService::bind(&stable).stable().unwrap(), 1);
    assert_eq!(n.load(SeqCst), 1);
    trace.check(&[100, 1003, 3, -3, -1003, 1004, 4, -4, -1004]);
    k.set_target("demo", Target::default()).unwrap();
    k.set_target("demo", target()).unwrap();
    assert!(slot.set(Store(10)).await.is_err());
    assert_eq!(n.load(SeqCst), 2);
}

#[tokio::test]
async fn predicate_gates_injection_without_hiding_the_service() {
    let mut b = host::builder();
    let trace = Trace::default();
    trace.consumers(&mut b);
    let reg = Arc::new(Mutex::new(None));
    let copy = reg.clone();
    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    host::register(
        &mut b,
        Manifest::new("provider").provide::<MemoryService>(0),
        move |ctx| {
            let f = f.clone();
            *copy.lock().unwrap() =
                Some(ctx.provide_checked::<MemoryService>(Store(7), move || f.load(SeqCst))?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    let target = || Target::from_ids(&["app", "provider", "needs-memory"]);
    k.set_target("s", target()).unwrap();
    let slot = reg.lock().unwrap().take().unwrap();
    trace.check(&[100]);
    assert_eq!(slot.state(), ProvisionState::Registered);
    let live = k.service::<MemoryService>("s").unwrap();
    assert_eq!(MemoryService::bind(&live).read().unwrap(), 7);
    flag.store(true, SeqCst);
    assert!(slot.notify().await.unwrap());
    assert!(!slot.notify().await.unwrap());
    assert_eq!(slot.state(), ProvisionState::Ready);
    trace.check(&[100, 1007, 7]);
    flag.store(false, SeqCst);
    assert!(slot.notify().await.unwrap());
    assert_eq!(slot.state(), ProvisionState::Registered);
    assert_eq!(MemoryService::bind(&live).read().unwrap(), 7);
    trace.check(&[100, 1007, 7, -7, -1007]);
    assert!(slot.dispose().await.unwrap());
    assert!(MemoryService::bind(&live).read().is_err());
}

#[tokio::test]
async fn registered_during_setup_and_named_slots_respect_the_manifest() {
    let mut b = host::builder();
    let reg = Arc::new(Mutex::new(None));
    let copy = reg.clone();
    host::register(
        &mut b,
        Manifest::new("provider")
            .provide::<MemoryService>(0)
            .provide_named::<MemoryService>("b", 0),
        move |ctx| {
            assert!(ctx.reserve_service::<OtherService>().is_err());
            assert!(
                ctx.provide_named_with_handle::<MemoryService>("c", Store(0))
                    .is_err()
            );
            ctx.reserve_service::<MemoryService>()?;
            ctx.set::<MemoryService>(Store(11))?;
            assert_eq!(ctx.memory().read()?, 11);
            *copy.lock().unwrap() =
                Some(ctx.provide_named_with_handle::<MemoryService>("b", Store(22))?);
            Ok(())
        },
    )
    .unwrap();
    let k = b.build();
    k.set_target("demo", Target::from_ids(&["provider"]))
        .unwrap();
    let named = k.service_named::<MemoryService>("demo", "b").unwrap();
    assert_eq!(MemoryService::bind(&named).read().unwrap(), 22);
    let slot = reg.lock().unwrap().take().unwrap();
    slot.dispose().await.unwrap();
    assert!(k.service_named::<MemoryService>("demo", "b").is_none());
    assert_eq!(
        MemoryService::bind(&k.service::<MemoryService>("demo").unwrap())
            .read()
            .unwrap(),
        11
    );
}
