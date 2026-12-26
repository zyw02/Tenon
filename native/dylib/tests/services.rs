#![cfg(feature = "services")]
#![recursion_limit = "256"]

#[path = "../../../sdk/interop/basic/browser.rs"]
mod browser;
mod support;
use plugin_dylib_host::{
    Host,
    services::{Contracts, Description, Shape},
};
use plugin_sdk::{
    channel::{LocalService, WireService},
    host::{self, Target},
};
use std::time::Duration;
use support::*;

include!("fixtures/text_service.rs");

fn spec() -> Description {
    let mut d = Description::new("text-provider");
    d.provide.push(Shape {
        key: TextService::KEY.into(),
        version: TextService::VERSION.into(),
        methods: TextService::ARITIES
            .iter()
            .map(|&(k, v)| (k.into(), v))
            .collect(),
        signatures: TextService::SIGNATURES
            .iter()
            .map(|&(k, v)| (k.into(), v.into()))
            .collect(),
    });
    d
}
fn loader() -> (
    kernel::Kernel,
    Host,
    plugin_dylib_host::services::Registered,
) {
    let mut contracts = Contracts::new();
    contracts.add::<TextService>().unwrap();
    let host = Host::new(BUDGET, 4, WAIT).unwrap();
    let k = host::builder().build();
    let mut batch = host::PluginBatch::new();
    let binding = contracts
        .resolve("text-provider", spec())
        .unwrap()
        .register(&mut batch, &host)
        .unwrap();
    batch.install(&k).unwrap();
    (k, host, binding)
}

#[test]
fn compiled_discovery_grants_can_only_change_during_resolution() {
    use plugin_sdk::discovery::IncrementalServiceService;

    let catalog = Contracts::new().with_incremental_services();
    let reader = || Description::new("reader");
    let text = spec().provide;
    let exact = [String::from("text")];
    let other = [String::from("other.*")];
    let resolve = |compiled: &[Shape], grants: Option<&[String]>| {
        catalog.resolve_with_discovery("reader", reader(), compiled, grants)
    };

    // Narrowing leaves a stale implicit import. Widening skips validation
    // of a previously excluded client, even if no imports were admitted.
    for (initial, change) in [
        (None, [].as_slice()),
        (None, other.as_slice()),
        (Some([].as_slice()), exact.as_slice()),
        (Some(other.as_slice()), exact.as_slice()),
    ] {
        assert!(matches!(
            resolve(&text, initial).unwrap().allow_discovery(change),
            Err(error) if error.to_string().contains("resolve_with_discovery")
        ));
    }
    let wrong = [Shape {
        version: "2.0".into(),
        ..text[0].clone()
    }];
    let preview = |compiled: &[Shape], grants: &[String]| {
        catalog.preview(
            "reader",
            reader(),
            compiled,
            Some(grants),
            "reader",
            "1.0.0",
        )
    };
    // A discovered client affects validation, not the portable declaration.
    assert_eq!(preview(&text, &exact).unwrap(), preview(&[], &[]).unwrap());
    assert!(preview(&wrong, &[]).is_ok());
    assert!(preview(&wrong, &exact).is_err());
    assert!(resolve(&wrong, Some(&[])).is_ok());
    assert!(resolve(&wrong, Some(&exact)).is_err());
    resolve(&text, Some(&exact)).unwrap();

    // An ordinary name-only client may still use the original builder API.
    let plugin = catalog
        .resolve("reader", reader())
        .unwrap()
        .allow_discovery(&exact)
        .unwrap();
    assert!(
        plugin
            .manifest()
            .discovery_granted::<IncrementalServiceService>("text")
    );
    let closed = plugin.allow_discovery(&[]).unwrap();
    assert!(
        !closed
            .manifest()
            .discovery_granted::<IncrementalServiceService>("text")
    );
}

// Resolve without client metadata, then deploy an image containing a client
// for "text". The final grants decide whether that client needs a binding.
fn load_after_grant_change(initial: &[String], grants: &[String]) {
    let lab = Lab::new();
    let path = lab.build("implicit_reader.rs", "reader");
    let compiled = plugin_dylib_host::services::check_image(&path).unwrap();
    assert_eq!(compiled, spec().provide);
    let log = lab.0.join("applied");
    let host = Host::new(BUDGET, 4, WAIT).unwrap();
    let mut builder = host::builder();
    let reader = Contracts::new()
        .with_incremental_services()
        .resolve_with_discovery("reader", Description::new("reader"), &[], Some(initial))
        .unwrap()
        .allow_discovery(grants)
        .unwrap()
        .register(&mut builder, &host)
        .unwrap();
    let kernel = builder.build();
    let image = artifact(&path, log.to_str().unwrap());
    let deployment = reader.select(SCOPE, image.clone());
    let result = kernel.set_target(SCOPE, Target::new(&[deployment.selection()]));
    if grants.is_empty() {
        result.unwrap();
        assert!(log.exists());
    } else {
        let error = result.unwrap_err();
        assert!(format!("{error:?}").contains("compiled service bindings changed"));
        assert!(!log.exists());

        // A legacy approval authorizes only name lookup on this exact image.
        let legacy = reader.select(SCOPE, image.name_grants_only());
        kernel
            .set_target(SCOPE, Target::new(&[legacy.selection()]))
            .unwrap();
        assert!(log.exists());
    }
    unload(&kernel, &host);
}

#[test]
fn widening_empty_client_grants_requires_a_binding_before_apply() {
    load_after_grant_change(&[], &["text".into()]);
}

#[test]
fn narrowing_empty_client_grants_excludes_the_client_at_load() {
    load_after_grant_change(&["text".into()], &[]);
}

#[test]
fn declared_bindings_reject_incompatible_compiled_clients_even_with_discovery_closed() {
    let text = spec().provide.remove(0);
    let mut required = Description::new("text-provider");
    required.inject.push(text.clone());
    let mut optional = Description::new("text-provider");
    optional.optional.push(text.clone());
    let mut named = Description::new("text-provider");
    named.optional.push(Shape {
        key: "text#private".into(),
        ..text.clone()
    });
    let mut group = Description::new("text-provider");
    group.inject.push(Shape {
        key: "text#steps".into(),
        ..text.clone()
    });
    group.groups.push("text#steps".into());
    let mut version = text.clone();
    version.version = "2.0".into();
    let mut arity = text.clone();
    arity.methods.insert("readValue".into(), 2);
    let mut signature = text.clone();
    signature
        .signatures
        .insert("readValue".into(), "String -> Result<String>".into());
    for declaration in [optional, required, named, group, spec()] {
        let catalog = Contracts::new().with_incremental_services();
        for grants in [None, Some([].as_slice())] {
            // Identical records may be generated by independent modules.
            catalog
                .resolve_with_discovery(
                    "text-provider",
                    declaration.clone(),
                    &[text.clone(), text.clone()],
                    grants,
                )
                .unwrap();
            for wrong in [&version, &arity, &signature] {
                let candidate = catalog.staged().resolve_with_discovery(
                    "text-provider",
                    declaration.clone(),
                    &[text.clone(), wrong.clone()],
                    grants,
                );
                assert!(matches!(
                    candidate,
                    Err(e) if e.to_string().starts_with("incompatible incremental service contract text")
                        && e.to_string().contains("compiled contract mismatch")
                ));
            }
        }
    }
}

#[test]
fn a_different_plugin_is_rejected_before_synchronous_apply() {
    let lab = Lab::new();
    let (k, h, binding) = loader();
    let log = lab.0.join("applied");
    let observer = lab.build("typed_observer.rs", "observer");
    let path = log.to_str().unwrap();
    let candidate = binding.select(SCOPE, artifact(&observer, path));
    let error = k
        .set_target(SCOPE, Target::new(&[candidate.selection()]))
        .unwrap_err();
    assert!(format!("{error:?}").contains("loaded image does not match registered plugin"));
    assert!(!log.exists());
    unload(&k, &h);

    let (k, h) = support::host("text-tool", false);
    let tool = selection("text-tool", &observer, path);
    let error = k.set_target(SCOPE, Target::new(&[tool])).unwrap_err();
    assert!(format!("{error:?}").contains("cannot bind a service image as a text tool"));
    assert!(!log.exists());
    unload(&k, &h);
}

#[tokio::test]
async fn resident_consumer_discovers_and_releases_an_independent_dylib() {
    let lab = Lab::new();
    let mut builder = host::builder();
    host::register(
        &mut builder,
        browser::plugin_manifest()
            .allow_discovery(&["text".into()])
            .unwrap(),
        browser::apply,
    )
    .unwrap();
    let kernel = builder.build();
    let caller = || host::ComponentSelection::new("browser");
    kernel.set_target(SCOPE, Target::new(&[caller()])).unwrap();
    let handle = kernel.service::<browser::BrowserService>(SCOPE).unwrap();
    let client = browser::BrowserService::bind(&handle);
    assert!(client.list().await.unwrap().is_empty());

    let host = Host::new(BUDGET, 4, WAIT).unwrap();
    let mut batch = host::PluginBatch::new();
    let contracts = Contracts::new().with_incremental_services();
    let binding = contracts
        .resolve("text-provider", spec())
        .unwrap()
        .register(&mut batch, &host)
        .unwrap();
    batch.install(&kernel).unwrap();
    let provider = binding.select(SCOPE, artifact(&lab.build("typed.rs", "v1"), ""));
    kernel
        .set_target(SCOPE, Target::new(&[caller(), provider.selection()]))
        .unwrap();
    assert_eq!(client.list().await.unwrap(), ["text"]);
    assert_eq!(
        client.describe("text".into()).await.unwrap()["methods"]["readValue"],
        1
    );
    assert_eq!(
        client
            .invoke("text".into(), "readValue".into(), 1.into())
            .await
            .unwrap(),
        "v1-1"
    );

    kernel.set_target(SCOPE, Target::new(&[caller()])).unwrap();
    assert!(client.list().await.unwrap().is_empty());
    assert!(client.describe("text".into()).await.is_err());
    assert!(contracts.services(&kernel, SCOPE).is_empty());
    unload(&kernel, &host);
}

#[tokio::test]
async fn nested_optional_branch_tracks_a_typed_service_without_any_public_export() {
    let lab = Lab::new();
    let (k, h, registration) = loader();
    let mut catalog = Contracts::new();
    catalog.add::<TextService>().unwrap();
    let mut description = Description::new("observer");
    description.optional = spec().provide;
    let mut batch = host::PluginBatch::new();
    let entry = catalog
        .resolve("observer", description)
        .unwrap()
        .register(&mut batch, &h)
        .unwrap();
    batch.install(&k).unwrap();
    let log = lab.0.join("trace");
    let trace = || std::fs::read_to_string(&log).unwrap();
    let app = entry.select(
        SCOPE,
        artifact(
            &lab.build("typed_observer.rs", "observer"),
            log.to_str().unwrap(),
        ),
    );
    let text = registration.select(SCOPE, artifact(&lab.build("typed.rs", "v1"), ""));
    let paused = || Target::new(&[app.selection()]);
    let active = || Target::new(&[app.selection(), text.selection()]);
    k.set_target(SCOPE, paused()).unwrap();
    let serial = h.report().live[0].serial;
    assert_eq!(trace(), "P");
    k.set_target(SCOPE, active()).unwrap();
    k.set_target(SCOPE, active()).unwrap();
    assert_eq!(trace(), "PA");
    k.set_target(SCOPE, paused()).unwrap();
    collect(&k);
    assert_eq!(trace(), "PAa");
    assert_eq!(h.report().live[0].serial, serial);
    k.set_target(SCOPE, active()).unwrap();
    assert_eq!(trace(), "PAaA");
    unload(&k, &h);
    assert_eq!(trace(), "PAaAap");
}

#[test]
fn an_unsuccessful_undo_blocks_unloading_even_if_setup_was_rejected() {
    for (id, rollback) in [("undo-rollback", true), ("undo-stop", false)] {
        let lab = Lab::new();
        let (path, mut command) = lab.compiler("failed_undo.rs", id);
        if rollback {
            command.args(["--cfg", "rollback"]);
        }
        let out = command.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let host = Host::new(BUDGET, 4, WAIT).unwrap();
        let mut builder = host::builder();
        let entry = Contracts::new()
            .resolve(id, Description::new(id))
            .unwrap()
            .register(&mut builder, &host)
            .unwrap()
            .select(SCOPE, artifact(&path, ""));
        let k = builder.build();
        let result = k.set_target(SCOPE, Target::new(&[entry.selection()]));
        if rollback {
            assert!(result.is_err());
        } else {
            result.unwrap();
            let retired = k.set_target(SCOPE, Target::from_ids(&[]));
            assert!(
                matches!(
                    retired,
                    Err(kernel::ReconcileError::Reclamation {
                        published: true, ref issues, ..
                    }) if issues.iter().flat_map(|issue| &issue.failures).any(|failure| {
                        failure.component == id && failure.reason == "failed fixture cleanup"
                    })
                ),
                "{retired:?}"
            );
        }
        assert_eq!(k.collect_retired(WAIT).pending, 0);
        let report = host.report();
        assert_eq!(report.live.len(), 1, "{report:?}");
        let reason = report.live[0]
            .quarantine
            .as_deref()
            .expect("unverified cleanup");
        assert!(
            reason.contains("restart_required") && reason.contains("failed fixture cleanup"),
            "{reason}"
        );
        assert!(report.bytes > 0);
        assert_eq!(report.unmapped, 0);
    }
}

#[tokio::test]
async fn first_local_effect_runs_once_and_unpublished_images_roll_back() {
    use plugin_dylib_host::services::Replacement;
    let lab = Lab::new();
    let simple = lab.build("typed.rs", "v1");
    let scoped = lab.build("typed_lifetime.rs", "v2");
    let log = lab.0.join("lifetime");
    let image = |mode: &str| artifact(&scoped, &format!("{}|{mode}", log.display()));
    let (k, h, registration) = loader();
    let first = registration.select(SCOPE, artifact(&simple, ""));
    k.set_target(SCOPE, Target::new(&[first.selection()]))
        .unwrap();
    let trace = || std::fs::read_to_string(&log).unwrap();
    assert!(first.replace_or_select(image("reject")).await.is_err());
    assert_eq!(trace(), "ABba");
    let replacement = first.replace_or_select(image("drop")).await.unwrap();
    assert!(matches!(replacement, Replacement::Target(_)));
    assert_eq!(trace(), "ABbaAB");
    drop(replacement);
    assert_eq!(trace(), "ABbaABba");
    assert_eq!(h.report().live.len(), 1);
    let read = || async {
        let service = k.service::<TextService>(SCOPE).unwrap();
        TextService::bind(&service).read_value(1).await.unwrap()
    };
    assert_eq!(read().await, "v1-1");
    let Replacement::Target(next) = first.replace_or_select(image("publish")).await.unwrap() else {
        panic!("a local cleanup must have a kernel activation");
    };
    for _ in 0..2 {
        k.set_target(SCOPE, Target::new(&[next.selection()]))
            .unwrap();
        collect(&k);
        assert_eq!(read().await, "local-1");
        assert_eq!(trace(), "ABbaABbaAB");
    }
    let Replacement::Target(last) = next.replace_or_select(artifact(&simple, "")).await.unwrap()
    else {
        panic!("local cleanup must finish on transition to a pure provider");
    };
    k.set_target(SCOPE, Target::new(&[last.selection()]))
        .unwrap();
    collect(&k);
    assert_eq!(read().await, "v1-1");
    assert_eq!(trace(), "ABbaABbaABba");
    unload(&k, &h);
}

#[tokio::test]
async fn replacement_waits_for_a_pinned_call_before_unmapping_the_old_image() {
    let lab = Lab::new();
    let v1 = lab.build("typed.rs", "v1");
    let v2 = lab.build("typed.rs", "v2");
    let (k, h, binding) = loader();
    let deployment = binding.select(SCOPE, artifact(&v1, lab.0.to_str().unwrap()));
    let target = || Target::new(&[deployment.selection()]);
    k.set_target(SCOPE, target()).unwrap();
    let old = h.report().live[0].inode.unwrap();
    let original = k.service::<TextService>(SCOPE).unwrap();
    let captured = k.service::<TextService>(SCOPE).unwrap();
    let pending = tokio::spawn(async move { TextService::bind(&captured).read_value(0).await });
    tokio::time::timeout(WAIT, async {
        while !lab.0.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(1)).await
        }
    })
    .await
    .unwrap();
    // A real call is still running in the original, unconfigured image.
    // A second call must reach that same instance on multi-CPU hosts.
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let load = original.load().unwrap().unwrap();
    assert_eq!((load.concurrency_limit, load.running), (cpus, 1));
    if cpus > 1 {
        let text = TextService::bind(&original);
        let second = tokio::time::timeout(WAIT, text.read_value(4))
            .await
            .expect("ordinary async service was serialized")
            .unwrap();
        assert_eq!(second, "v1-4");
    }
    assert!(
        tokio::time::timeout(WAIT, deployment.replace(artifact(&v2, "")))
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(h.report().live.len(), 2);
    assert!(mapped(old));
    mark(&lab.0, "release");
    let answer = tokio::time::timeout(WAIT, pending)
        .await
        .expect("pinned request was not woken after release")
        .unwrap()
        .unwrap();
    assert_eq!(answer, "v1-0");
    collect(&k);
    assert!(!mapped(old));
    assert_eq!(h.report().live.len(), 1);
    assert!(TextService::bind(&original).read_value(1).await.is_err());
    let live = k.service::<TextService>(SCOPE).unwrap();
    assert_eq!(
        TextService::bind(&live).read_value(1).await.unwrap(),
        "v2-1"
    );
    assert!(deployment.replace(artifact(&v1, "reject")).await.is_err());
    assert_eq!(
        TextService::bind(&live).read_value(2).await.unwrap(),
        "v2-2"
    );
    assert_eq!(h.report().live.len(), 1);
    unload(&k, &h);
    assert!(deployment.replace(artifact(&v1, "")).await.is_err());
    k.set_target(SCOPE, target()).unwrap();
    let restored = k.service::<TextService>(SCOPE).unwrap();
    assert_eq!(
        TextService::bind(&restored).read_value(3).await.unwrap(),
        "v2-3"
    );
    unload(&k, &h);
}

#[tokio::test]
async fn cancelled_call_and_independent_scopes_cannot_keep_a_replaced_image_alive() {
    let lab = Lab::new();
    let v1 = lab.build("typed.rs", "one");
    let v2 = lab.build("typed.rs", "two");
    let (k, h, binding) = loader();
    let a = binding.select(SCOPE, artifact(&v1, lab.0.to_str().unwrap()));
    let b = binding.select("other", artifact(&v1, ""));
    assert!(
        k.set_target("other", Target::new(&[a.selection()]))
            .is_err()
    );
    k.set_target("other", Target::new(&[b.selection()]))
        .unwrap();
    k.set_target(SCOPE, Target::new(&[a.selection()])).unwrap();
    let unaffected = k.service::<TextService>("other").unwrap();
    let before = k.service::<TextService>(SCOPE).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            TextService::bind(&before).read_value(0)
        )
        .await
        .is_err()
    );
    assert!(lab.0.join("started").exists());
    assert!(a.replace(artifact(&v2, "")).await.unwrap());
    collect(&k);
    assert_eq!(
        TextService::bind(&unaffected).read_value(1).await.unwrap(),
        "one-1"
    );
    assert_eq!(h.report().live.len(), 2);
    k.set_target("other", Target::default()).unwrap();
    unload(&k, &h);
}

#[test]
fn declarations_fail_closed_before_loading() {
    let mut contracts = Contracts::new();
    contracts.add::<TextService>().unwrap();
    assert!(contracts.add::<TextService>().is_err());
    let mut bad = spec();
    bad.provide[0]
        .signatures
        .insert("readValue".into(), "String -> Result<String>".into());
    assert!(contracts.resolve("text-provider", bad).is_err());
    let mut bad = spec();
    bad.provide[0].version = "2.0".into();
    assert!(contracts.resolve("text-provider", bad).is_err());
    let mut bad = spec();
    bad.provide[0].methods.insert("readValue".into(), 0);
    assert!(contracts.resolve("text-provider", bad).is_err());
    let mut bad = spec();
    bad.inject.push(bad.provide[0].clone());
    assert!(contracts.resolve("text-provider", bad).is_err());
    assert!(contracts.resolve("other", spec()).is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn scope_jobs_in_a_late_image_use_the_host_pool_and_release_the_image() {
    let lab = Lab::new();
    let file = lab.build("typed_tasks.rs", "tasks");
    let h = Host::new(BUDGET, 4, WAIT)
        .unwrap()
        .with_shared_runtime(1.try_into().unwrap());
    let mut catalog = Contracts::new();
    catalog.add::<TextService>().unwrap();
    let mut b = host::builder();
    b.blocking_pool(kernel::BlockingLimits::new(
        1.try_into().unwrap(),
        kernel::QueueLimits::new(2, 64).unwrap(),
    ));
    let spec = catalog
        .resolve("text-provider", spec())
        .unwrap()
        .register_async(&mut b, &h)
        .unwrap();
    let k = b.build();
    for shared in [false, true] {
        let image = artifact(&file, "");
        // SAFETY: no TLS or unmanaged work, and all submitted jobs are joined.
        let image = if shared {
            unsafe { image.allow_shared() }
        } else {
            image
        };
        let app = spec.select(SCOPE, image);
        k.set_target_async(SCOPE, Target::new(&[app.selection()]))
            .await
            .unwrap();
        {
            let handle = k.service::<TextService>(SCOPE).unwrap();
            let client = TextService::bind(&handle);
            for i in 1..=4 {
                assert_eq!(client.read_value(i).await.unwrap(), (i + 1).to_string());
            }
        }
        k.set_target_async(SCOPE, Target::default()).await.unwrap();
        k.wait_retired_work(&k.registry(SCOPE).unwrap())
            .await
            .unwrap();
        assert_eq!(k.collect_retired_async().await.pending, 0);
        assert!(h.report().live.is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_image_is_private_until_ready_and_cancellation_rolls_back() {
    let lab = Lab::new();
    let first = lab.build("typed.rs", "base");
    let file = lab.build("typed_async.rs", "async");
    for shared in [true, false] {
        let path = lab.0.join(if shared { "shared" } else { "dedicated" });
        let trace = || std::fs::read_to_string(&path).unwrap_or_default();
        let h = Host::new(BUDGET, 4, Duration::from_secs(2))
            .unwrap()
            .with_shared_runtime(1.try_into().unwrap());
        let mut contracts = Contracts::new();
        contracts.add::<TextService>().unwrap();
        let mut builder = host::builder();
        let registered = contracts
            .resolve("text-provider", spec())
            .unwrap()
            .register_async(&mut builder, &h)
            .unwrap();
        let k = builder.build();
        let orig = registered.select(SCOPE, artifact(&first, ""));
        k.set_target_async(SCOPE, Target::new(&[orig.selection()]))
            .await
            .unwrap();
        let read = || async {
            let service = k.service::<TextService>(SCOPE).unwrap();
            TextService::bind(&service).read_value(2).await.unwrap()
        };
        let image = |mode: &str| {
            let img = artifact(&file, &format!("{}|{mode}", path.display()));
            if shared {
                // SAFETY: fixture has no TLS, unmanaged tasks or retained wakers.
                unsafe { img.allow_shared() }
            } else {
                img
            }
        };
        assert_eq!(read().await, "base-2");
        assert!(orig.replace_or_select(image("reject")).await.is_err());
        assert_eq!(trace(), "Aa");
        let candidate = registered.select(SCOPE, image("stall"));
        {
            let mut pending =
                std::pin::pin!(k.set_target_async(SCOPE, Target::new(&[candidate.selection()])));
            tokio::select! {
                outcome = &mut pending => panic!("published an unfinished image: {outcome:?}"),
                _ = tokio::time::timeout(WAIT, async {
                    while trace() != "AaAB" { tokio::time::sleep(Duration::from_millis(1)).await; }
                }) => { assert_eq!(trace(),"AaAB"); }
            }
            assert_eq!(read().await, "base-2");
            assert!(h.report().live.iter().any(|m| m.outstanding[1] != 0));
        }
        assert_eq!(trace(), "AaABa");
        assert_eq!(h.report().live.len(), 1);
        assert_eq!(read().await, "base-2");
        assert!(orig.replace(image("pure")).await.unwrap());
        assert_eq!(read().await, "async-2");
        let complete = registered.select(SCOPE, image("ok"));
        for _ in 0..2 {
            k.set_target_async(SCOPE, Target::new(&[complete.selection()]))
                .await
                .unwrap();
            k.collect_retired_async().await;
            assert_eq!(trace(), "AaABaAC");
            assert_eq!(read().await, "async-2");
        }
        k.set_target_async(SCOPE, Target::from_ids(&[]))
            .await
            .unwrap();
        assert_eq!(k.collect_retired_async().await.pending, 0);
        assert_eq!(trace(), "AaABaACa");
        assert!(h.report().live.is_empty());
    }
}

#[tokio::test]
async fn async_image_deadline_drops_pending_effect_before_unmapping() {
    let lab = Lab::new();
    let file = lab.build("typed_async.rs", "timeout");
    let log = lab.0.join("trace");
    let h = Host::new(BUDGET, 2, Duration::from_millis(500))
        .unwrap()
        .with_shared_runtime(1.try_into().unwrap());
    let mut contracts = Contracts::new();
    contracts.add::<TextService>().unwrap();
    let mut builder = host::builder();
    let plugin = contracts
        .resolve("text-provider", spec())
        .unwrap()
        .register_async(&mut builder, &h)
        .unwrap();
    let k = builder.build();
    // SAFETY: fixed cooperative fixture with no external tasks.
    let image = unsafe { artifact(&file, &format!("{}|stall", log.display())).allow_shared() };
    let selected = plugin.select(SCOPE, image);
    let error = k
        .set_target_async(SCOPE, Target::new(&[selected.selection()]))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("timeout"), "{error:?}");
    assert_eq!(std::fs::read_to_string(log).unwrap(), "ABa");
    assert!(k.service::<TextService>(SCOPE).is_none());
    assert!(h.report().live.is_empty());
    assert_eq!(h.report().unmapped, 1);
}

#[path = "measure/swap.rs"]
mod swap;

#[tokio::test]
async fn async_image_transfers_effects_once_and_preserves_rollback_order() {
    let lab = Lab::new();
    let path = lab.build("typed_async.rs", "group");
    let log = lab.0.join("trace");
    let h = Host::new(BUDGET, 4, WAIT)
        .unwrap()
        .with_shared_runtime(1.try_into().unwrap());
    let mut catalog = Contracts::new();
    catalog.add::<TextService>().unwrap();
    let mut builder = host::builder();
    let plugin = catalog
        .resolve("text-provider", spec())
        .unwrap()
        .register_async(&mut builder, &h)
        .unwrap();
    let k = builder.build();
    let select = |mode: &str| {
        // SAFETY: fixed fixture with no independent jobs or image TLS.
        let image = unsafe { artifact(&path, &format!("{}|{mode}", log.display())).allow_shared() };
        plugin.select(SCOPE, image)
    };
    let trace = || std::fs::read_to_string(&log).unwrap_or_default();
    let failure = select("group_fail");
    assert!(
        k.set_target_async(SCOPE, Target::new(&[failure.selection()]))
            .await
            .is_err()
    );
    assert_eq!(trace(), "ADeda");
    let stall = select("group_stall");
    {
        let mut startup =
            std::pin::pin!(k.set_target_async(SCOPE, Target::new(&[stall.selection()])));
        tokio::select! {
            result=&mut startup=>panic!("unexpected activation {result:?}"),
            result=tokio::time::timeout(WAIT,async{while trace()!="ADedaAD"{tokio::time::sleep(Duration::from_millis(1)).await;}})=>result.unwrap()
        }
    }
    assert_eq!(trace(), "ADedaADeda");
    let ok = select("group");
    k.set_target_async(SCOPE, Target::new(&[ok.selection()]))
        .await
        .unwrap();
    assert_eq!(trace(), "ADedaADedaAD");
    k.set_target_async(SCOPE, Target::from_ids(&[]))
        .await
        .unwrap();
    assert_eq!(k.collect_retired_async().await.pending, 0);
    assert_eq!(trace(), "ADedaADedaADeda");
    assert!(h.report().live.is_empty());
}
