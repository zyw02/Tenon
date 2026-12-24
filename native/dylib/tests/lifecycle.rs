mod support;
use aios_kernel::CallError;
use plugin_dylib_host::{After, Tool};
use support::*;

#[test]
fn independent_upgrade_while_process_is_live() {
    let lab = Lab::new();
    let v1 = lab.build("echo.rs", "v1");
    let (kernel, host) = host("echo", true);
    assert!(host.report().live.is_empty());
    let revision = set(&kernel, "echo", &v1, "prefix-");
    let old = kernel.service_named::<Tool>(SCOPE, "echo").unwrap();
    let old_hook = kernel.service_named::<After>(SCOPE, "echo").unwrap();
    let answer = old
        .call(|tool, _| tool.call(request("hello")))
        .unwrap()
        .unwrap();
    let retained = old_hook.call(|h, _| h.after(answer)).unwrap().unwrap();
    assert_eq!(retained.text, "prefix-v1:hello/v1");
    assert_eq!(set(&kernel, "echo", &v1, "prefix-"), revision);
    let old_inode = host.report().live[0].inode.unwrap();
    assert!(mapped(old_inode));
    // Compile the new code after v1 was used, independently of the running host.
    let v2 = lab.build("echo.rs", "v2");
    assert_eq!(call(&kernel, "echo", "ok"), "prefix-v1:ok");
    set(&kernel, "echo", &v2, "prefix-");
    collect(&kernel);
    assert!(!mapped(old_inode));
    assert_eq!(call(&kernel, "echo", "ok"), "prefix-v2:ok");
    assert!(matches!(old.call(|_, _| ()), Err(CallError::Retired)));
    assert!(matches!(old_hook.call(|_, _| ()), Err(CallError::Retired)));
    unload(&kernel, &host);
    assert_eq!(host.report().unmapped, 2);
    // Host-owned output survives both unloads.
    assert_eq!(retained.text, "prefix-v1:hello/v1");
}

use aios_kernel::{
    ComponentSelection, Kernel, KernelBuilder, Manifest, Service, ServiceId, Target,
};
use plugin_dylib_host::Host;
use std::{path::Path, thread};

struct Driver;
impl Service for Driver {
    const ID: ServiceId = ServiceId {
        name: "test.driver",
        major: 1,
    };
    type Api = ();
}

fn driver() -> (Kernel, Host) {
    let h = Host::new(BUDGET, 3, WAIT).unwrap();
    let mut b = KernelBuilder::new();
    h.register(&mut b, "tracked", true).unwrap();
    b.register(
        Manifest::new("driver")
            .requires_named::<Tool>("tracked", 0)
            .requires_named::<After>("tracked", 0)
            .provides::<Driver>(0),
        |ctx| ctx.publish::<Driver>(Box::new(())),
    )
    .unwrap();
    (b.build(), h)
}
fn assemble(k: &Kernel, image: &Path, dir: &Path) {
    k.set_target(
        SCOPE,
        Target::new(&[
            selection("tracked", image, dir.to_str().unwrap()),
            ComponentSelection::new("driver"),
        ]),
    )
    .unwrap();
}
fn invoke(k: &Kernel, text: &str) -> String {
    k.service::<Driver>(SCOPE)
        .unwrap()
        .call(|_, ctx| {
            let result = ctx
                .with_dependency_named::<Tool, _>("tracked", |p, _| p.call(request(text)))
                .unwrap()
                .unwrap();
            ctx.with_dependency_named::<After, _>("tracked", |p, _| p.after(result))
                .unwrap()
                .unwrap()
                .text
        })
        .unwrap()
}

#[test]
fn old_future_and_post_hook_keep_the_same_revision() {
    let lab = Lab::new();
    let v1 = lab.build("traced.rs", "a");
    let v2 = lab.build("traced.rs", "b");
    let dir = v1.parent().unwrap();
    let (k, h) = driver();
    assemble(&k, &v1, dir);
    watch(dir, "job-start");
    thread::scope(|s| {
        let old = s.spawn(|| invoke(&k, "hold"));
        watch(dir, "call");
        let image = h.report().live[0].clone();
        assert_eq!(image.outstanding, [1, 1, 1, 1, 1]);
        assemble(&k, &v2, v2.parent().unwrap());
        assert_eq!(h.report().live.len(), 2);
        assert!(mapped(image.inode.unwrap()));
        assert!(!seen(dir, "stop"));
        assert_eq!(invoke(&k, "new"), "b:new/b");
        mark(dir, "allow-call");
        assert_eq!(old.join().unwrap(), "a:hold/a");
        collect(&k);
        assert!(!mapped(image.inode.unwrap()));
        assert_order(
            dir,
            &[
                "call",
                "return",
                "future-drop",
                "hook",
                "job-end",
                "job-drop",
                "job-tls",
                "hook-drop",
                "stop",
                "plugin-drop",
                "owner-tls",
            ],
        );
    });
    unload(&k, &h);
    assert_eq!(h.report().unmapped, 2);
}

#[test]
fn running_callback_stays_mapped_while_the_same_bytes_are_reactivated() {
    let lab = Lab::new();
    let v1 = lab.build("traced.rs", "a");
    let v2 = lab.build("traced.rs", "b");
    let dir = v1.parent().unwrap();
    let (k, h) = driver();
    assemble(&k, &v1, dir);
    thread::scope(|s| {
        let old = s.spawn(|| invoke(&k, "hold-hook"));
        watch(dir, "hook");
        let image = h.report().live[0].clone();
        assert_eq!(image.outstanding[1], 0);
        assemble(&k, &v2, v2.parent().unwrap());
        assert_eq!(invoke(&k, "now"), "b:now/b");
        // Even identical bytes get their own image when v1 is reactivated.
        assemble(&k, &v1, &lab.0);
        assert_eq!(invoke(&k, "back"), "a:back/a");
        let snap = h.report();
        assert!(snap.live.len() >= 2 && snap.live.len() <= 3);
        let new = snap.live.last().unwrap().inode.unwrap();
        assert_ne!(image.inode, Some(new));
        assert!(mapped(image.inode.unwrap()) && mapped(new));
        assert!(!seen(dir, "hook-drop"));
        mark(dir, "allow-hook");
        assert_eq!(old.join().unwrap(), "a:hold-hook/a");
        collect(&k);
        assert!(!mapped(image.inode.unwrap()) && mapped(new));
    });
    unload(&k, &h);
    assert_eq!(h.report().unmapped, 3);
}

#[test]
fn cancelling_pending_future_drops_it_before_plugin_shutdown() {
    let lab = Lab::new();
    let image = lab.build("traced.rs", "cancel");
    let dir = image.parent().unwrap();
    let (k, h) = host("cancel", true);
    set(&k, "cancel", &image, dir.to_str().unwrap());
    let output = k
        .service_named::<Tool>(SCOPE, "cancel")
        .unwrap()
        .call(|p, _| p.call_cancellable(request("hold"), &|| seen(dir, "call")))
        .unwrap();
    assert!(output.unwrap_err().contains("cancelled"));
    assert!(seen(dir, "future-drop"));
    unload(&k, &h);
    assert!(!seen(dir, "return"));
    assert_order(
        dir,
        &[
            "call",
            "future-drop",
            "hook-drop",
            "stop",
            "plugin-drop",
            "owner-tls",
        ],
    );
}

#[test]
fn failed_preparation_destroys_candidate_and_leaves_old_tool_live() {
    let lab = Lab::new();
    let v1 = lab.build("echo.rs", "good");
    let bad = lab.build("traced.rs", "bad");
    let dir = bad.parent().unwrap();
    mark(dir, "fail-start");
    let (k, h) = host("staged", true);
    set(&k, "staged", &v1, "");
    let old = h.report().live[0].clone();
    let err = k
        .set_target(
            SCOPE,
            Target::new(&[selection("staged", &bad, dir.to_str().unwrap())]),
        )
        .unwrap_err();
    assert!(format!("{err:?}").contains("rejected candidate"));
    collect(&k);
    assert_eq!(call(&k, "staged", "ok"), "good:ok");
    assert_eq!(h.report().live.len(), 1);
    assert_eq!(h.report().unmapped, 1);
    assert!(mapped(old.inode.unwrap()));
    assert!(!seen(dir, "job-start"));
    assert_order(dir, &["start", "job-drop", "hook-drop", "owner-tls"]);
    unload(&k, &h);
}

#[test]
fn rejected_port_binding_cleans_up_without_replacing_the_running_image() {
    let lab = Lab::new();
    let old = lab.build("echo.rs", "old");
    let next = lab.build("echo.rs", "new");
    let host = Host::new(BUDGET, 2, WAIT).unwrap();
    let mut builder = KernelBuilder::new();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    host.register_with_ports(
        &mut builder,
        Manifest::new("external").provides_named::<Tool>("external", 0),
        true,
        move |ctx, tool, hook| {
            assert!(hook.is_some());
            ctx.publish_named::<Tool>("external", Box::new(tool))?;
            if attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                return Err("application rejected candidate".into());
            }
            Ok(())
        },
    )
    .unwrap();
    let k = builder.build();
    assert!(host.report().live.is_empty());
    set(&k, "external", &old, "");
    let err = k
        .set_target(SCOPE, Target::new(&[selection("external", &next, "")]))
        .unwrap_err();
    assert!(format!("{err:?}").contains("application rejected candidate"));
    collect(&k);
    assert_eq!(call(&k, "external", "ok"), "old:ok");
    assert_eq!(host.report().live.len(), 1);
    assert_eq!(host.report().unmapped, 1);
    set(&k, "external", &next, "");
    collect(&k);
    assert_eq!(call(&k, "external", "ok"), "new:ok");
    unload(&k, &host);
    assert_eq!(host.report().unmapped, 3);
}

#[test]
fn eight_callers_keep_their_old_bindings_across_repeated_swaps() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let lab = Lab::new();
    let files = [lab.build("echo.rs", "a"), lab.build("echo.rs", "b")];
    let target = |ix: usize| {
        Target::new(&[
            selection("tracked", &files[ix], ""),
            ComponentSelection::new("driver"),
        ])
    };
    let (k, h) = driver();
    k.set_target(SCOPE, target(0)).unwrap();
    for i in 0..32 {
        let admitted = AtomicUsize::new(0);
        let published = AtomicBool::new(false);
        let old = if i % 2 == 0 { "a" } else { "b" };
        let new = if i % 2 == 0 { "b" } else { "a" };
        thread::scope(|s| {
            for n in 0..8 {
                let k = &k;
                let admitted = &admitted;
                let published = &published;
                s.spawn(move || {
                    let text = k
                        .service::<Driver>(SCOPE)
                        .unwrap()
                        .call(|_, ctx| {
                            let compute = || {
                                ctx.with_dependency_named::<Tool, _>("tracked", |p, _| {
                                    p.call(request("x"))
                                })
                                .unwrap()
                                .unwrap()
                            };
                            // Half the admitted callers haven't entered old code yet.
                            let previous = (n % 2 == 0).then(compute);
                            admitted.fetch_add(1, Ordering::AcqRel);
                            wait(|| published.load(Ordering::Acquire));
                            let value = previous.unwrap_or_else(compute);
                            ctx.with_dependency_named::<After, _>("tracked", |p, _| p.after(value))
                                .unwrap()
                                .unwrap()
                                .text
                        })
                        .unwrap();
                    assert_eq!(text, format!("{old}:x/{old}"));
                });
            }
            wait(|| admitted.load(Ordering::Acquire) == 8);
            k.set_target(SCOPE, target((i + 1) % 2)).unwrap();
            assert_eq!(invoke(&k, "fresh"), format!("{new}:fresh/{new}"));
            assert_eq!(h.report().live.len(), 2);
            published.store(true, Ordering::Release);
        });
        collect(&k);
        assert_eq!(h.report().live.len(), 1);
    }
    unload(&k, &h);
    assert_eq!(h.report().unmapped, 33);
}

#[test]
fn a_different_scope_keeps_its_instance_of_the_same_plugin() {
    let lab = Lab::new();
    let a = lab.build("echo.rs", "v1");
    let b = lab.build("echo.rs", "v2");
    let (k, h) = host("shared", true);
    let select = |scope: &str, path: &Path| {
        k.set_target(scope, Target::new(&[selection("shared", path, scope)]))
            .unwrap()
    };
    select("left", &a);
    select("right", &a);
    let other = k.service_named::<Tool>("right", "shared").unwrap();
    let inode = h.report().live[1].inode.unwrap();
    select("left", &b);
    collect(&k);
    assert!(mapped(inode));
    assert_eq!(
        k.service_named::<Tool>("left", "shared")
            .unwrap()
            .call(|p, _| p.call(request("ok")))
            .unwrap()
            .unwrap()
            .text,
        "leftv2:ok"
    );
    k.set_target("left", Target::from_ids(&[])).unwrap();
    collect(&k);
    assert!(mapped(inode));
    assert_eq!(
        other
            .call(|p, _| p.call(request("ok")))
            .unwrap()
            .unwrap()
            .text,
        "rightv1:ok"
    );
    k.set_target("right", Target::from_ids(&[])).unwrap();
    collect(&k);
    assert!(h.report().live.is_empty() && !mapped(inode));
}
