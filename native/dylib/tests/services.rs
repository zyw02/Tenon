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
        affinity: Default::default(),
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
async fn an_expired_owner_poll_keeps_its_service_permit_until_actual_exit() {
    use kernel::{CallOptions, ChannelLimits, QueueLimits};
    use std::{
        num::NonZeroUsize,
        task::{Context, Waker},
        time::Instant,
    };

    let lab = Lab::new();
    let image = lab.build("blocked_owner.rs", "blocked");
    let mut spec = spec();
    spec.scheduling = Some(Default::default());
    assert!(!spec.direct_dispatch());
    let mut contracts = Contracts::new();
    contracts.add::<TextService>().unwrap();
    let h = Host::new(BUDGET, 4, WAIT).unwrap();
    let mut builder = host::builder();
    builder.service_channel(
        "text-provider",
        ChannelLimits::new(NonZeroUsize::MIN, QueueLimits::NONE),
    );
    let k = builder.build();
    let mut batch = host::PluginBatch::new();
    let registered = contracts
        .resolve("text-provider", spec)
        .unwrap()
        .register(&mut batch, &h)
        .unwrap();
    batch.install(&k).unwrap();
    let selection = registered.select(SCOPE, artifact(&image, lab.0.to_str().unwrap()));
    k.set_target(SCOPE, Target::new(&[selection.selection()]))
        .unwrap();

    let port = k.service::<TextService>(SCOPE).unwrap();
    let end = Instant::now() + Duration::from_millis(200);
    let client = TextService::bind_with(&port, CallOptions::default().with_deadline(end));
    let mut pending = Box::pin(client.read_value(0));
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    wait(|| lab.0.join("entered").exists());
    let error = tokio::time::timeout(WAIT, pending)
        .await
        .unwrap()
        .unwrap_err();
    let before = port.load().unwrap().unwrap();
    let still_polling = h.report().live[0].outstanding[1];
    mark(&lab.0, "exit");
    wait(|| lab.0.join("exited").exists() && port.load().unwrap().unwrap().running == 0);
    assert!(Instant::now() >= end);
    assert!(matches!(
        error.downcast_ref::<kernel::CallError>(),
        Some(kernel::CallError::Scheduling(
            kernel::ScheduleError::DeadlineExceeded
        ))
    ));
    assert_eq!(still_polling, 1);
    assert_eq!((before.running, before.expired), (1, 1));
    let after = port.load().unwrap().unwrap();
    assert_eq!((after.running, after.pending(), after.expired), (0, 0, 1));
    assert_eq!(TextService::bind(&port).read_value(1).await.unwrap(), "1");

    // The caller is deliberately not repolled. The owner must check the
    // inherited instant independently before re-entering plugin code.
    let deadline = Instant::now() + Duration::from_millis(200);
    let call = TextService::bind_with(&port, CallOptions::default().with_deadline(deadline));
    let mut delayed = Box::pin(call.read_value(2));
    assert!(
        delayed
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    wait(|| lab.0.join("polling").exists() && h.report().live[0].outstanding[1] == 0);
    assert!(Instant::now() >= deadline);
    assert!(
        !lab.0.join("late").exists(),
        "entered an expired owner poll"
    );
    assert!(delayed.await.is_err());
    assert_eq!(port.load().unwrap().unwrap().expired, 2);
    unload(&k, &h);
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

fn compile_with_contracts(
    lab: &Lab,
    source: &str,
    name: &str,
    cfgs: &[&str],
) -> (std::path::PathBuf, Vec<Shape>) {
    use plugin_dylib_host::services::check_image;
    let (path, mut compiler) = lab.compiler(source, name);
    for &cfg in cfgs {
        compiler.args(["--cfg", cfg]);
    }
    assert!(compiler.status().unwrap().success());
    let compiled = check_image(&path).unwrap();
    (path, compiled)
}

#[tokio::test]
async fn late_wire_lookup_uses_the_same_binding_inline_and_on_the_owner() {
    use serde_json::{Value, json};

    struct Resident;
    impl Text for Resident {
        async fn read_value(&self, n: u64) -> Result<String> {
            Ok(format!("resident-{n}"))
        }
    }

    let lab = Lab::new();
    for (mode, cfgs) in [
        ("inline", ["plugin_image"].as_slice()),
        ("owner", ["plugin_image", "owner"].as_slice()),
    ] {
        let (path, compiled) = compile_with_contracts(&lab, "late_wire.rs", mode, cfgs);
        let mut spec = Description::new("typed-reader");
        spec.provide.push(
            compiled
                .iter()
                .find(|s| s.key == "typed.reader")
                .unwrap()
                .clone(),
        );
        if mode == "owner" {
            spec.scheduling = Some(Default::default());
        }
        assert_eq!(spec.direct_dispatch(), mode == "inline");
        for granted in [false, true] {
            let h = Host::new(BUDGET, 4, WAIT).unwrap();
            let mut builder = host::builder();
            host::register(
                &mut builder,
                Manifest::new("resident").provide::<TextService>(0),
                |ctx| ctx.provide::<TextService>(Resident),
            )
            .unwrap();
            let mut catalog = Contracts::new().with_incremental_services();
            catalog.add::<TextService>().unwrap();
            let reader = catalog
                .resolve_with_discovery("typed-reader", spec.clone(), &compiled, None)
                .unwrap()
                .register_async(&mut builder, &h)
                .unwrap()
                .select(SCOPE, artifact(&path, ""));
            // The loader's image imports have already been fixed at this point.
            if granted {
                builder.allow_lookup::<TextService>("typed-reader").unwrap();
            }
            let k = builder.build();
            for present in [false, true, false] {
                let mut selected = vec![reader.selection()];
                if present {
                    selected.push(host::ComponentSelection::new("resident"));
                }
                k.set_target_async(SCOPE, Target::new(&selected))
                    .await
                    .unwrap();
                let value = catalog
                    .call(&k, SCOPE, "typed.reader", "read", json!(7))
                    .await
                    .unwrap();
                assert_eq!(
                    value,
                    if granted && present {
                        json!("resident-7")
                    } else {
                        Value::Null
                    },
                    "{mode}, granted={granted}, present={present}"
                );
            }
            unload(&k, &h);
        }
    }
}

#[tokio::test]
async fn property_setter_mismatch_cannot_replace_a_live_property() {
    use serde_json::{Value, json};

    let lab = Lab::new();
    let (path, compiled) = compile_with_contracts(&lab, "typed_property.rs", "property", &[]);
    let shape = |key: &str| compiled.iter().find(|s| s.key == key).unwrap().clone();
    let mut spec = Description::new("property");
    spec.provide = vec![
        shape("counter"),
        shape("fixed"),
        Shape {
            key: "counter#backup".into(),
            ..shape("counter")
        },
        shape("editor"),
    ];
    spec.optional.push(shape("shadow"));
    let h = Host::new(BUDGET, 4, WAIT).unwrap();
    let mut builder = host::builder();
    let catalog = Contracts::new().with_incremental_services();
    let plugin = catalog
        .resolve_with_discovery("property", spec, &compiled, Some(&[]))
        .unwrap()
        .register_async(&mut builder, &h)
        .unwrap();
    let k = builder.build();
    let select = |mode| plugin.select(SCOPE, artifact(&path, mode)).selection();
    k.set_target_async(SCOPE, Target::new(&[select("valid")]))
        .await
        .unwrap();
    let get = |key| catalog.call(&k, SCOPE, key, "get", Value::Null);
    for key in ["counter", "counter#backup"] {
        catalog
            .call(&k, SCOPE, key, "set", json!(42))
            .await
            .unwrap();
    }
    // Exercise both a live registration handle and ctx.set from inside a call.
    catalog
        .call(&k, SCOPE, "editor", "edit", Value::Null)
        .await
        .unwrap();
    let error = k
        .set_target_async(SCOPE, Target::new(&[select("invalid")]))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("accessor setter and declared write access differ"),
        "{error}"
    );
    for key in ["counter", "counter#backup"] {
        assert_eq!(get(key).await.unwrap(), json!(42));
        catalog
            .call(&k, SCOPE, key, "set", json!(43))
            .await
            .unwrap();
        assert_eq!(get(key).await.unwrap(), json!(43));
    }
    assert_eq!(get("fixed").await.unwrap(), json!(99));
    unload(&k, &h);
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
async fn replacing_a_reader_checks_the_actual_compiled_client_before_apply() {
    use serde_json::{Value, json};
    let lab = Lab::new();
    let h = Host::new(BUDGET, 4, WAIT).unwrap();
    let k = host::builder().build();
    let catalog = Contracts::new().with_incremental_services();
    let (v1, compiled) = compile_with_contracts(&lab, "typed_lookup.rs", "reader", &[]);
    let (v2, changed) = compile_with_contracts(&lab, "typed_lookup.rs", "reader-2", &["text_v2"]);
    // The same service definitions can be used by a different declaration.
    let (explicit, same) =
        compile_with_contracts(&lab, "typed_lookup.rs", "explicit", &["explicit_text"]);
    assert_eq!(compiled.len(), same.len());
    assert!(compiled.iter().all(|shape| same.contains(shape)));
    assert!(
        changed
            .iter()
            .any(|s| s.key == "text" && s.version == "2.0")
    );
    let mut spec_reader = Description::new("typed-reader");
    spec_reader.provide.push(
        compiled
            .iter()
            .find(|s| s.key == "typed.reader")
            .unwrap()
            .clone(),
    );
    let mut batch = host::PluginBatch::new();
    let binding = catalog
        .resolve_with_discovery(
            "typed-reader",
            spec_reader,
            &compiled,
            Some(&["text".into()]),
        )
        .unwrap()
        .register_async(&mut batch, &h)
        .unwrap();
    let provider = catalog
        .resolve("text-provider", spec())
        .unwrap()
        .register_async(&mut batch, &h)
        .unwrap()
        .select(SCOPE, artifact(&lab.build("typed.rs", "v1"), ""));
    batch.install_async(&k).await.unwrap();
    let reader = binding.select(SCOPE, artifact(&v1, "get-only"));
    k.set_target_async(SCOPE, Target::new(&[provider.selection()]))
        .await
        .unwrap();
    k.set_target_async(
        SCOPE,
        Target::new(&[provider.selection(), reader.selection()]),
    )
    .await
    .unwrap();
    assert_eq!(
        catalog
            .call(&k, SCOPE, "typed.reader", "at_start", Value::Null)
            .await
            .unwrap(),
        json!("v1-7")
    );

    let marker = lab.0.join("applied");
    for (path, reason) in [
        (&v2, "compiled service bindings changed"),
        (&explicit, "loaded image does not match registered plugin"),
    ] {
        let candidate = || artifact(path, &format!("mark:{}", marker.display()));
        let failure = reader
            .replace_or_select(candidate())
            .await
            .err()
            .expect("replaced a reader with incompatible declarations");
        assert!(failure.to_string().contains(reason), "{failure}");
        assert!(!marker.exists(), "unexpected apply for {path:?}");
        let next = binding.select(SCOPE, candidate());
        let error = k
            .set_target_async(
                SCOPE,
                Target::new(&[provider.selection(), next.selection()]),
            )
            .await
            .unwrap_err();
        assert!(format!("{error:?}").contains(reason), "{error:?}");
        assert!(!marker.exists(), "unexpected apply for {path:?}");
    }
    assert_eq!(
        catalog
            .call(&k, SCOPE, "typed.reader", "read", json!(3))
            .await
            .unwrap(),
        json!("v1-3")
    );
    // The same registration still accepts a compatible update after rollback.
    assert!(
        reader
            .replace(artifact(&v1, &format!("mark:{}", marker.display())))
            .await
            .unwrap()
    );
    assert!(marker.exists());
    unload(&k, &h);
}

#[tokio::test]
async fn replica_setup_cannot_mistake_an_implicit_import_for_an_absent_service() {
    use kernel::{CallError, ScheduleError};
    use plugin_sdk::host::{ChannelLimits, QueueLimits};
    use reader_contract::ReaderService;
    use std::num::NonZeroUsize;

    let lab = Lab::new();
    let (path, compiled) =
        compile_with_contracts(&lab, "typed_lookup.rs", "reader", &["replicated"]);
    let text = lab.build("typed.rs", "v1");
    let mut reader = Description::new("typed-reader").scheduling(plugin_abi::Scheduling {
        replication: plugin_abi::Replication::Stateless,
        ..plugin_abi::Scheduling::SINGLE
    });
    reader.provide.push(
        compiled
            .iter()
            .find(|s| s.key == "typed.reader")
            .unwrap()
            .clone(),
    );
    let two = NonZeroUsize::new(2).unwrap();
    for grants in [None, Some([].as_slice())] {
        let h = Host::new(BUDGET, 4, WAIT).unwrap();
        let mut builder = host::builder();
        builder.service_channel(
            "typed-reader",
            ChannelLimits::new(two, QueueLimits::NONE)
                .with_replicas(NonZeroUsize::MIN, two)
                .unwrap(),
        );
        let mut catalog = Contracts::new().with_incremental_services();
        catalog.add::<ReaderService>().unwrap();
        let provider = catalog
            .resolve("text-provider", spec())
            .unwrap()
            .register_async(&mut builder, &h)
            .unwrap()
            .select(SCOPE, artifact(&text, ""));
        let consumer = catalog
            .resolve_with_discovery("typed-reader", reader.clone(), &compiled, grants)
            .unwrap()
            .register_async(&mut builder, &h)
            .unwrap()
            .select(SCOPE, artifact(&path, "get-only"));
        let k = builder.build();
        k.set_target_async(SCOPE, Target::new(&[provider.selection()]))
            .await
            .unwrap();
        k.set_target_async(
            SCOPE,
            Target::new(&[provider.selection(), consumer.selection()]),
        )
        .await
        .unwrap();
        let service = k.service::<ReaderService>(SCOPE).unwrap();
        let client = ReaderService::bind(&service);
        let expected = grants.is_none().then_some("v1-7");
        assert_eq!(client.at_start().await.unwrap().as_deref(), expected);
        let resize = service.resize_replicas(two).await;
        let count = if grants.is_none() {
            // Only the primary instance can borrow the asynchronous startup view.
            assert!(matches!(
                resize,
                Err(CallError::Scheduling(ScheduleError::FactoryFailed))
            ));
            1
        } else {
            // A denied key is genuinely absent on every replica.
            resize.unwrap();
            2
        };
        assert_eq!(service.load().unwrap().unwrap().ready_replicas, count);
        assert_eq!(client.at_start().await.unwrap().as_deref(), expected);
        unload(&k, &h);
    }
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
        affinity: ReaderService::AFFINITY_METHODS
            .iter()
            .map(|method| (*method).into())
            .collect(),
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
    let (path, compiled) = compile_with_contracts(&lab, "typed_lookup.rs", "reader", &[]);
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
        .resolve_with_discovery("typed-reader", routed, &compiled, Some(&grants))
        .unwrap();
    catalog
        .staged()
        .resolve_with_discovery("typed-reader", reader.clone(), &compiled, Some(&[]))
        .unwrap();
    catalog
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
    assert!(reader.validate_clients(&[]).is_err());
    assert!(reader.validate_clients(&ambiguous).is_err());
    reader.validate_clients(&compiled).unwrap();
    reader.validate_clients(&repeated).unwrap();
    // Rejected replacements must not exhaust the process-wide name budget.
    for i in 0..1025 {
        let extra = Shape {
            key: format!("unapproved.{i}"),
            ..expected.clone()
        };
        assert!(matches!(reader.validate_clients(&[extra]), Err(e)
            if e.to_string().contains("compiled service bindings changed")));
    }
    let mut fresh = spec();
    fresh.provide[0].key = "budget.available".into();
    catalog.staged().resolve("text-provider", fresh).unwrap();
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
            let error = result.unwrap_err().to_string();
            assert!(error.contains("reject candidate"), "{error}");
            assert!(error.contains("failed fixture cleanup"), "{error}");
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
async fn failed_child_refresh_cannot_revert_an_already_published_service_on_reactivation() {
    struct Child;
    impl kernel::Service for Child {
        const ID: kernel::ServiceId = kernel::ServiceId {
            name: "child",
            major: 1,
        };
        type Api = ();
    }
    let lab = Lab::new();
    let v1 = lab.build("typed.rs", "v1");
    let v2 = lab.build("typed.rs", "v2");
    let (k, h, binding) = loader();
    let mut batch = kernel::ComponentBatch::new();
    batch
        .register(
            kernel::Manifest::new("blocked").provides::<Child>(0),
            |_| Err("child rejected change".into()),
        )
        .unwrap();
    batch
        .register(
            kernel::Manifest::new("fallback").provides::<Child>(0),
            |ctx| ctx.publish::<Child>(Box::new(())),
        )
        .unwrap();
    k.register_components(batch).unwrap();
    let deployment = binding.select(SCOPE, artifact(&v1, ""));
    let target = || Target::new(&[deployment.selection()]);
    k.set_target(SCOPE, target()).unwrap();
    k.set_target(
        "child",
        Target::from_ids(&["blocked", "fallback"])
            .prefer(&["blocked", "fallback"])
            .inherit(&k.registry(SCOPE).unwrap()),
    )
    .unwrap();
    let error = deployment.replace(artifact(&v2, "")).await.unwrap_err();
    assert!(
        matches!(error.downcast_ref::<kernel::ReconcileError>(),
        Some(kernel::ReconcileError::Descendant { scope, .. }) if scope == "child"),
        "{error}"
    );
    let read = || async {
        let live = k.service::<TextService>(SCOPE).unwrap();
        TextService::bind(&live).read_value(3).await.unwrap()
    };
    assert_eq!(read().await, "v2-3");
    k.set_target("child", Target::default()).unwrap();
    unload(&k, &h);
    // Reactivation consumes the image stored by the deployment, not the
    // already published service binding.
    k.set_target(SCOPE, target()).unwrap();
    assert_eq!(read().await, "v2-3");
    assert!(!deployment.replace(artifact(&v2, "")).await.unwrap());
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
    let h = Host::new_with_timeouts(
        BUDGET,
        2,
        plugin_dylib_host::ImageTimeouts {
            startup: Duration::from_millis(500),
            activation: WAIT,
            retirement: WAIT,
        },
    )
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
    assert!(
        error.to_string().contains("startup timeout (budget 500ms)"),
        "{error:?}"
    );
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
