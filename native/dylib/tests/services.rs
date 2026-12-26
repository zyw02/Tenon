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

mod reader_contract {
    use plugin_sdk::prelude::*;
    include!("fixtures/typed_reader_contract.rs");
}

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

#[tokio::test]
async fn typed_get_uses_the_compiled_contract_without_an_image_import() {
    use serde_json::{Value, json};

    let lab = Lab::new();
    let h = Host::new(BUDGET, 4, WAIT).unwrap();
    let k = host::builder().build();
    let catalog = Contracts::new().with_incremental_services();
    use reader_contract::ReaderService;
    let mut reader = Description::new("typed-reader");
    reader.provide.push(Shape {
        key: ReaderService::KEY.into(),
        version: ReaderService::VERSION.into(),
        methods: ReaderService::ARITIES
            .iter()
            .map(|&(k, v)| (k.into(), v))
            .collect(),
        signatures: ReaderService::SIGNATURES
            .iter()
            .map(|&(k, v)| (k.into(), v.into()))
            .collect(),
    });
    let (path, mut compiler) = lab.compiler("typed_lookup.rs", "reader");
    let script = lab.0.join("contracts.ld");
    use plugin_dylib_host::services::{CONTRACT_LINKER_SCRIPT, image_contracts};
    std::fs::write(&script, CONTRACT_LINKER_SCRIPT).unwrap();
    assert!(
        compiler
            .arg("-Clink-arg=-T")
            .arg(format!("-Clink-arg={}", script.display()))
            .status()
            .unwrap()
            .success()
    );
    let compiled = image_contracts(&path).unwrap();
    let expected = spec().provide.remove(0);
    assert_eq!(compiled.len(), 2);
    assert!(compiled.contains(&expected));
    assert!(compiled.contains(&reader.provide[0]));
    let grants = ["text".into(), "typed.*".into()];
    let mut ambiguous = compiled.clone();
    ambiguous.push(Shape {
        version: "2.0".into(),
        ..expected.clone()
    });
    assert!(
        catalog
            .resolve_with_discovery("typed-reader", reader.clone(), &ambiguous, Some(&grants))
            .is_err()
    );
    let denied = catalog
        .staged()
        .resolve_with_discovery(
            "typed-reader",
            reader.clone(),
            &ambiguous,
            Some(&["text.*".into()]),
        )
        .unwrap();
    // A named route reserves the family, even under an exact grant.
    let mut routed = reader.clone();
    routed.optional.push(Shape {
        key: "text#private".into(),
        ..expected.clone()
    });
    catalog
        .staged()
        .resolve_with_discovery("typed-reader", routed, &ambiguous, Some(&grants))
        .unwrap();
    let closed = catalog
        .staged()
        .resolve_with_discovery("typed-reader", reader.clone(), &compiled, Some(&[]))
        .unwrap();
    let exact = catalog
        .staged()
        .resolve_with_discovery("typed-reader", reader.clone(), &compiled, Some(&grants))
        .unwrap();
    let mut repeated = compiled.clone();
    repeated.push(expected.clone());
    let plugin = catalog
        .resolve_with_discovery("typed-reader", reader, &repeated, None)
        .unwrap();
    let public = plugin.plugin_json("reader", "1.0.0").unwrap();
    for entry in [&public["inject"], &public["contracts"]["inject"]] {
        assert!(entry.is_null() || entry == &json!([]));
    }

    for shape in [
        Shape {
            version: "2.0".into(),
            ..expected.clone()
        },
        Shape {
            signatures: [("readValue".into(), "String -> Result<String>".into())].into(),
            ..expected.clone()
        },
    ] {
        let mut wrong = Description::new("text-provider");
        wrong.provide.push(shape);
        assert!(matches!(
            catalog.resolve("text-provider", wrong),
            Err(e) if e.to_string().contains("incompatible incremental service contract")
        ));
    }

    let mut batch = host::PluginBatch::new();
    let reader = plugin.register_async(&mut batch, &h).unwrap();
    assert!(!reader.same_discovery(&denied));
    assert!(!reader.same_discovery(&closed));
    assert!(reader.same_discovery(&exact));
    let provider = catalog
        .resolve("text-provider", spec())
        .unwrap()
        .register_async(&mut batch, &h)
        .unwrap();
    batch.install_async(&k).await.unwrap();
    let reader = reader.select(SCOPE, artifact(&path, ""));
    let provider_path = lab.build("typed.rs", "v1");
    let provider = provider.select(SCOPE, artifact(&provider_path, ""));
    let read = || catalog.call(&k, SCOPE, "typed.reader", "read", json!(3));
    let initial = || catalog.call(&k, SCOPE, "typed.reader", "at_start", Value::Null);
    for available in [false, true, false, true] {
        let mut selected = vec![reader.selection()];
        if available {
            selected.push(provider.selection());
        }
        k.set_target_async(SCOPE, Target::new(&selected))
            .await
            .unwrap();
        assert_eq!(initial().await.unwrap(), Value::Null);
        assert_eq!(
            catalog
                .call(&k, SCOPE, "typed.reader", "read", json!(42))
                .await
                .unwrap(),
            json!("private-42")
        );
        assert_eq!(
            read().await.unwrap(),
            if available {
                json!("v1-3")
            } else {
                Value::Null
            }
        );
    }

    k.set_target_async(SCOPE, Target::new(&[provider.selection()]))
        .await
        .unwrap();
    k.set_target_async(
        SCOPE,
        Target::new(&[reader.selection(), provider.selection()]),
    )
    .await
    .unwrap();
    assert_eq!(initial().await.unwrap(), "v1-7");
    unload(&k, &h);

    // Same artifacts, provider already active, no grant for the exact key.
    let k = host::builder().build();
    let mut batch = host::PluginBatch::new();
    let reader = denied
        .register_async(&mut batch, &h)
        .unwrap()
        .select(SCOPE, artifact(&path, "deny"));
    let provider = catalog
        .resolve("text-provider", spec())
        .unwrap()
        .register_async(&mut batch, &h)
        .unwrap()
        .select(SCOPE, artifact(&provider_path, ""));
    batch.install_async(&k).await.unwrap();
    k.set_target_async(SCOPE, Target::new(&[provider.selection()]))
        .await
        .unwrap();
    k.set_target_async(
        SCOPE,
        Target::new(&[reader.selection(), provider.selection()]),
    )
    .await
    .unwrap();
    for (method, input) in [("at_start", Value::Null), ("read", json!(3))] {
        assert_eq!(
            catalog
                .call(&k, SCOPE, "typed.reader", method, input)
                .await
                .unwrap(),
            Value::Null
        );
    }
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
