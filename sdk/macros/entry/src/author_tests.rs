use super::*;

fn lowered(mut block: syn::Block) -> (String, String) {
    let mut inferred = vec![];
    calls::expand(
        &mut block,
        [(parse_quote!(ctx), Binding::Root)],
        None,
        &mut inferred,
        Target::Author,
    );
    (
        quote!(#block).to_string(),
        quote!(#(#inferred)*).to_string(),
    )
}

#[test]
fn contract_arguments_use_the_existing_sdk_and_manifest() {
    let natural = lowered(parse_quote!({
        ctx.provide(ReaderService, Reader)?;
        let slot = ctx.provide(api::Slot)?;
        ctx.provide(Checked, value, ready)?;
        ctx.set(ReaderService, replacement)?;
        ctx.inject(
            [A, services::B],
            |child, cfg| {
                child.on(Ready, || Ok(()))?;
                child.once(api::Input, |call, id| call.emit(Reply, id), true)?;
            },
            config,
        )?;
        ctx.inject([], || Ok(()))?;
        ctx.emit(Ready)?;
        ctx.parallel(Prepare, &value).await?;
        ctx.bail(Before, next())?;
        ctx.serial(Decide, query).await?;
        ctx.waterfall(Around, query, || async { Ok(()) }).await?;
        ctx.publish(Progress, message)?;
        ctx.subscribe(Progress)?;
    }));
    let explicit = lowered(parse_quote!({
        ctx.provide::<ReaderService>(Reader)?;
        let slot = ctx.provide::<api::Slot>()?;
        ctx.provide::<Checked>(value, ready)?;
        ctx.set::<ReaderService>(replacement)?;
        ctx.inject::<(A, services::B)>(
            |child, cfg| {
                child.on::<Ready>(|| Ok(()))?;
                child.once::<api::Input>(|call, id| call.emit::<Reply>(&(id)), true)?;
            },
            config,
        )?;
        ctx.inject::<()>(|| Ok(()))?;
        ctx.emit::<Ready>(&())?;
        ctx.parallel::<Prepare>(&value).await?;
        ctx.bail::<Before>(&(next()))?;
        ctx.serial::<Decide>(&(query)).await?;
        ctx.waterfall::<Around>(&(query), || async { Ok(()) })
            .await?;
        ctx.publish::<Progress>(message)?;
        ctx.subscribe::<Progress>()?;
    }));
    assert_eq!(natural, explicit);
    assert_eq!(natural.1.matches("infer_provider").count(), 3);
    assert!(!natural.1.contains("optional"));
}

#[test]
fn provided_values_share_their_contract_with_the_manifest() {
    let (code, manifest) = lowered(parse_quote!({
        use crate::store::Catalog as Store;
        type Alias = Store;
        ctx.provide(Store { id: next_id() })?;
        let item = Store { id: next_id() };
        ctx.provide(item)?;
        let value: Alias = build()?;
        ctx.isolate(Private).provide(value)?;
        let slot = ctx.provide(api::Slot)?;
    }));
    assert_eq!(code.matches("__Provided").count(), 3);
    assert_eq!(code.matches("next_id").count(), 2);
    assert_eq!(code.matches("build").count(), 1);
    assert!(code.contains("reserve_service :: < api :: Slot >"));
    assert_eq!(manifest.matches("infer_provider").count(), 4);
    assert!(manifest.contains("use crate :: store :: Catalog as Store"));
    assert!(manifest.contains("type Alias = Store"));
    assert_eq!(
        manifest
            .matches("Store as :: plugin_sdk :: __Provided")
            .count(),
        2
    );
    assert_eq!(
        manifest
            .matches("Alias as :: plugin_sdk :: __Provided")
            .count(),
        2
    );
    assert_eq!(manifest.matches("KEY").count(), 2);
    assert!(!manifest.contains("build") && !manifest.contains("next_id"));
}

#[test]
fn unknown_or_shadowed_values_are_never_treated_as_contracts() {
    let (code, manifest) = lowered(parse_quote!({
        let value: Store = build();
        {
            let value = choose();
            ctx.provide(value)?;
        }
        {
            use other::Store;
            ctx.provide(value)?;
        }
        ctx.provide(make())?;
        ctx.provide::<Known>(value)?;
        ctx.provide(value)?;
    }));
    assert_eq!(code.matches("provide (value)").count(), 2);
    assert!(code.contains("provide (make ())"));
    assert!(code.contains("provide :: < Known > (value)"));
    assert!(!code.contains("reserve_service"));
    assert_eq!(code.matches("__Provided").count(), 1);
    assert_eq!(manifest.matches("infer_provider").count(), 2);
    assert!(!manifest.contains("other"));
}

#[test]
fn named_handlers_stay_in_the_author_facade() {
    let module: Item = parse_quote! {
        mod demo {
            use plugin_sdk::Ctx;
            fn apply(ctx: _) {
                ctx.inject([Cache], callbacks::attach)?;
                ctx.plugin(callbacks::prepare)?;
                ctx.defer(callbacks::dispose);
                ctx.once(Ready, callbacks::ready, true)?;
                ctx.on::<Message>(boxed)?;
            }
            fn helper(ctx: &Ctx<'_, Call>) {
                ctx.on(Message, Service::listen);
            }
            fn local(ctx: &other::Ctx) {
                ctx.on(Private, callbacks::local);
                ctx.plugin(callbacks::local);
            }
        }
    };
    let expand_for = |target| {
        expand(quote!(), module.clone(), target, &parse_quote!(plugin_sdk))
            .unwrap()
            .to_string()
    };
    let author = expand_for(Target::Author);
    assert_eq!(author.matches("__sdk_mount").count(), 2);
    assert_eq!(author.matches("__callback :: Listener").count(), 2);
    assert_eq!(author.matches("__callback :: Task").count(), 1);
    assert!(author.contains("on :: < Message > (boxed)"));
    assert!(author.contains("on (Private , callbacks :: local)"));
    let image = expand_for(Target::Image);
    assert!(!image.contains("__callback"));
    assert!(!image.contains("__sdk_mount"));
    for code in [author, image] {
        assert_eq!(code.matches("infer_listener").count(), 3);
    }
}

#[test]
fn cleanup_callbacks_bind_their_own_context() {
    let local: syn::Block = parse_quote!({
        let ctx = Local;
        ctx.logger("local");
        ctx.defer(|ctx| ctx.logger("other"));
    });
    let (code, manifest) = lowered(parse_quote!({
        ctx.defer(|ctx| {
            ctx.logger("shutdown").info("done");
            let _ = ctx.get_named(Store, "backup")?;
            #local
            Ok(())
        });
        ctx.defer(|cleanup| async move {
            let _ = cleanup.get_group(Store, "all")?;
            cleanup.service(Store).flush().await
        });
        ctx.defer_async(|retired| {
            Box::pin(async move {
                retired.logger("retired").info("done");
                Ok(())
            })
        });
    }));
    assert!(manifest.is_empty());
    assert!(code.contains(&quote!(#local).to_string()));
    assert_eq!(code.matches("logger () . named").count(), 2);
    assert_eq!(code.matches("defer_async").count(), 2);
    assert!(code.contains("get_named :: < Store >"));
    assert!(code.contains("get_group :: < Store >"));
    assert!(code.contains("service :: < Store >"));
}

#[test]
fn isolated_chains_check_keys_and_dispatch_does_not_grant_emit() {
    let (code, manifest) = lowered(parse_quote!({
        ctx.isolate(Local).provide(Public, service)?;
        let view = ctx.isolate(Second, label);
        view.isolate(Third).provide(Second, private)?;
        ctx.events().dispatch(Inspect)?;
        let events = ctx.events();
        events.dispatch(Snapshot)?;
        ctx.logger("worker").info(value);
        ctx.throttle(handler, delay)?;
    }));
    assert_eq!(manifest.matches("infer_provider").count(), 2);
    assert_eq!(manifest.matches("KEY").count(), 5);
    assert!(!manifest.contains("infer_emitter"));
    assert!(code.contains("dispatch :: < Inspect > ()"));
    assert!(code.contains("dispatch :: < Snapshot > ()"));
    assert!(code.contains("logger () . named"));
    assert!(code.contains("throttle (handler , delay , false)"));
}

#[test]
fn only_static_markers_on_an_identifiable_context_are_rewritten() {
    let block: syn::Block = parse_quote!({
        let key = choose();
        ctx.emit(key, payload)?;
        ctx.inject([A, pick()], callback)?;
        ctx.store().set(Key, value);
        {
            let ctx = Local;
            ctx.on(Event, handler);
        }
    });
    assert_eq!(
        lowered(block.clone()),
        (quote!(#block).to_string(), String::new())
    );
    for (imports, expected) in [
        (
            quote!(
                use crate::business::*;
            ),
            0,
        ),
        (
            quote!(
                use crate::business::Ctx;
                use plugin_sdk::prelude::*;
            ),
            0,
        ),
        (
            quote!(
                use super::*;
                use plugin_contracts::*;
            ),
            1,
        ),
        (
            quote!(
                use super::{Topic, *};
            ),
            1,
        ),
        (
            quote!(
                use plugin_sdk::prelude::*;
            ),
            1,
        ),
    ] {
        let module = parse_quote! {
            mod plugin {
                #imports
                fn apply(ctx: _) {}
                fn helper(bus: &Ctx) { bus.emit(Topic, data); }
            }
        };
        let expanded = expand(quote!(), module, Target::Author, &parse_quote!(plugin_sdk))
            .unwrap()
            .to_string();
        assert_eq!(expanded.matches("infer_emitter").count(), expected);
    }
}
