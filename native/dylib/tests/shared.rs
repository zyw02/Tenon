#![cfg(feature = "shared-runtime")]
mod support;
use aios_kernel::{CallError, ComponentSelection, Kernel, KernelBuilder, Target};
use plugin_dylib_host::{After, Host, Tool};
use std::{path::Path, time::Duration};
use support::*;

fn pool() -> Host {
    Host::new(BUDGET, 3, WAIT)
        .unwrap()
        .with_shared_runtime(1.try_into().unwrap())
}

fn shared(id: &'static str, image: &Path, config: &str) -> ComponentSelection<'static> {
    // SAFETY: only reviewed fixtures. The unused TLS marker and staged job
    // case must be refused without ever executing their forbidden behavior.
    ComponentSelection::configured_value(id, unsafe { artifact(image, config).allow_shared() })
}

fn io() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

async fn invoke(k: &Kernel, id: &'static str, text: &str) -> String {
    let input = request(text);
    k.service_named::<Tool>(SCOPE, id)
        .unwrap()
        .call_async(move |tool, _| Box::pin(tool.call_async(input)))
        .await
        .unwrap()
        .unwrap()
        .text
}

fn components(h: &Host, ids: &[&'static str]) -> Kernel {
    let mut b = KernelBuilder::new();
    for id in ids {
        h.register(&mut b, id, false).unwrap();
    }
    b.build()
}

#[test]
fn one_lane_yields_and_dropped_waiter_cancels_a_never_ready_plugin() {
    let lab = Lab::new();
    let a = lab.build("cooperative.rs", "v1");
    let host = pool();
    let k = components(&host, &["a", "b"]);
    k.set_target(
        SCOPE,
        Target::new(&[shared("a", &a, "first"), shared("b", &a, "second")]),
    )
    .unwrap();
    io().block_on(async {
        let f = invoke(&k, "a", "pending");
        let mut pending = Box::pin(f);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                pending.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        wait(|| {
            host.report()
                .live
                .iter()
                .any(|m| m.name == "a" && m.outstanding[1] == 1)
        });
        // Both instances occupy the same thread. No timeout poll can
        // complete the pending request. A second instance must still run.
        assert_eq!(
            tokio::time::timeout(WAIT, invoke(&k, "b", "ok"))
                .await
                .unwrap(),
            "second:v1:ok:1"
        );
        drop(pending);
        wait(|| host.report().live.iter().all(|m| m.outstanding[1] == 0));
        assert_eq!(invoke(&k, "a", "pause").await, "first:v1:pause:2");
    });
    unload(&k, &host);
    assert_eq!(host.report().unmapped, 2);
}

#[test]
fn update_keeps_the_old_local_actor_through_a_borrowed_call_and_hook() {
    let lab = Lab::new();
    let old = lab.build("cooperative.rs", "v1");
    let new = lab.build("cooperative.rs", "v2");
    let host = pool();
    let mut b = KernelBuilder::new();
    host.register(&mut b, "hook", true).unwrap();
    let k = b.build();
    k.set_target(SCOPE, Target::new(&[shared("hook", &old, "hook")]))
        .unwrap();
    let previous = k.service_named::<Tool>(SCOPE, "hook").unwrap();
    io().block_on(async {
        let mut f =
            Box::pin(previous.call_async(|tool, _| Box::pin(tool.call_async(request("pause")))));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(f.as_mut().poll(cx).is_pending()))
                .await
        );
        wait(|| host.report().live[0].outstanding[1] == 1);
        k.set_target(SCOPE, Target::new(&[shared("hook", &new, "hook")]))
            .unwrap();
        assert_eq!(k.collect_retired(Duration::ZERO).pending, 1);
        assert!(matches!(previous.call(|_, _| ()), Err(CallError::Retired)));
        let current = invoke(&k, "hook", "ready").await;
        assert_eq!(current, "hook:v2:ready:1");
        let after = k.service_named::<After>(SCOPE, "hook").unwrap();
        let reply = plugin_dylib_host::Reply {
            text: current,
            call_id: "test".into(),
        };
        let updated = after
            .call_async(move |hook, _| Box::pin(hook.after_async(reply)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.text, "hook:v2:ready:1/after");
        assert_eq!(f.await.unwrap().unwrap().text, "hook:v1:pause:1");
    });
    collect(&k);
    assert_eq!(host.report().unmapped, 1);
    unload(&k, &host);
    assert_eq!(host.report().unmapped, 2);
}

#[test]
fn shared_tls_job_and_missing_runtime_are_rejected_before_activation() {
    use object::read::elf::{ElfFile64, ProgramHeader};
    let lab = Lab::new();
    let (tls, mut cmd) = lab.compiler("cooperative.rs", "tls");
    assert!(
        cmd.args(["--cfg", "tls_fixture"])
            .status()
            .unwrap()
            .success()
    );
    let bytes = std::fs::read(&tls).unwrap();
    let image = ElfFile64::<object::LittleEndian>::parse(&bytes[..]).unwrap();
    assert!(
        image
            .elf_program_headers()
            .iter()
            .any(|p| p.p_type(object::LittleEndian) == object::elf::PT_TLS),
        "the negative fixture must actually contain a TLS segment"
    );
    let good = lab.build("cooperative.rs", "ok");
    let h = pool();
    let k = components(&h, &["strict"]);
    let target = |img: &Path, config| Target::new(&[shared("strict", img, config)]);
    let failure = k.set_target(SCOPE, target(&tls, "unused")).unwrap_err();
    assert!(format!("{failure:?}").contains("TLS"), "{failure:?}");
    assert!(h.report().live.is_empty());
    let failure = k.set_target(SCOPE, target(&good, "job")).unwrap_err();
    assert!(
        format!("{failure:?}").contains("private jobs"),
        "{failure:?}"
    );
    assert!(h.report().live.is_empty());
    let default = Host::new(BUDGET, 3, WAIT).unwrap();
    let k = components(&default, &["strict"]);
    let failure = k.set_target(SCOPE, target(&good, "no pool")).unwrap_err();
    assert!(
        format!("{failure:?}").contains("not configured"),
        "{failure:?}"
    );
    assert!(default.report().live.is_empty());
}

#[test]
fn private_approval_stays_private_on_a_mixed_host() {
    let lab = Lab::new();
    let echo = lab.build("echo.rs", "private");
    let h = pool();
    let mut b = KernelBuilder::new();
    h.register(&mut b, "dedicated", true).unwrap();
    let k = b.build();
    set(&k, "dedicated", &echo, "");
    assert_eq!(call(&k, "dedicated", "test"), "private:test");
    unload(&k, &h);
}

#[test]
fn failed_actor_is_quarantined_without_breaking_peer() {
    let lab = Lab::new();
    let good = lab.build("cooperative.rs", "ok");
    let host = pool();
    let k = components(&host, &["panic-shared", "peer", "bad-stop-shared"]);
    let peer = shared("peer", &good, "peer");
    k.set_target(
        SCOPE,
        Target::new(&[
            shared("panic-shared", &good, "panic"),
            peer.clone(),
            shared("bad-stop-shared", &good, "failed-stop"),
        ]),
    )
    .unwrap();
    let f = k.service_named::<Tool>(SCOPE, "panic-shared").unwrap();
    let err = io()
        .block_on(f.call_async(|t, _| Box::pin(t.call_async(request("panic")))))
        .unwrap();
    assert!(err.is_err());
    let result = k.set_target(SCOPE, Target::new(&[peer]));
    assert!(
        matches!(result,Err(aios_kernel::ReconcileError::Reclamation {
        published: true, ref issues, ..
    }) if issues.iter().map(|r| r.failures.len()).sum::<usize>() == 2),
        "{result:?}"
    );
    let report = k.collect_retired(WAIT);
    assert_eq!(report.pending, 0);
    let r = host.report();
    assert_eq!(r.unmapped, 0);
    assert_eq!(r.live.iter().filter(|m| m.quarantine.is_some()).count(), 2);
    assert!(r.live.iter().all(|m| mapped(m.inode.unwrap())));
    assert_eq!(call(&k, "peer", "ok"), "peer:ok:ok:1");
    k.close_scope(SCOPE);
    collect(&k);
    assert_eq!(host.report().unmapped, 1);
}
