use crate::calls::{self, Binding};
use proc_macro2::TokenStream;
use quote::quote;
use std::collections::BTreeSet;
use syn::{
    Error, FnArg, Ident, Item, ItemFn, LitStr, Pat, Path, Token, Type, parenthesized, parse_quote,
    punctuated::Punctuated,
};

pub(super) fn check_binding(alias: &LitStr) -> syn::Result<()> {
    let text = alias.value();
    if text.len() > 128
        || !text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error::new(
            alias.span(),
            "invalid service binding name: start with a letter and use up to 128 ASCII letters, digits, '.', '_' or '-'",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Target {
    Resident,
    Image,
    Author,
}

pub(super) fn expand(
    args: TokenStream,
    item: Item,
    target: Target,
    sdk: &syn::Ident,
) -> syn::Result<TokenStream> {
    match item {
        Item::Fn(entry) => expand_entry(args, entry, target, sdk, Vec::new()),
        Item::Mod(mut module) if target != Target::Resident => {
            let Some((_, items)) = &mut module.content else {
                return Err(Error::new_spanned(module, "expected inline plugin module"));
            };
            let index = items
                .iter()
                .position(|i| matches!(i, Item::Fn(f) if f.sig.ident == "apply"))
                .ok_or_else(|| Error::new_spanned(&module.ident, "missing fn apply"))?;
            let Item::Fn(entry) = items.remove(index) else {
                unreachable!()
            };
            let contexts = Contexts::new(items, sdk);
            let mut extra = Vec::new();
            for item in items.iter_mut() {
                match item {
                    Item::Impl(block) if block.generics.params.is_empty() => {
                        let start = extra.len();
                        for method in &mut block.items {
                            if let syn::ImplItem::Fn(f) = method {
                                scan_helper(
                                    &f.sig,
                                    &mut f.block,
                                    &f.attrs,
                                    &contexts,
                                    Some(&block.self_ty),
                                    &mut extra,
                                    target,
                                );
                            }
                        }
                        calls::guard(&mut extra, start, &block.attrs);
                    }
                    Item::Fn(f) => scan_helper(
                        &f.sig,
                        &mut f.block,
                        &f.attrs,
                        &contexts,
                        None,
                        &mut extra,
                        target,
                    ),
                    _ => {}
                }
            }
            items.insert(
                index,
                Item::Verbatim(expand_entry(args, entry, target, sdk, extra)?),
            );
            Ok(quote!(#module))
        }
        other => Err(Error::new_spanned(other, "expected fn apply")),
    }
}

// The compiler resolves paths before comparing records. Repeated named
// imports and type aliases must not consume additional contract slots.
fn declared_records(services: &[Path], sdk: &Ident) -> TokenStream {
    if services.is_empty() {
        return TokenStream::new();
    }
    let entries = (0..services.len())
        .map(|index| retained(quote!(::#sdk::services::shared_record(RECORDS, #index))));
    quote! {
        const _: () = {
            const RECORDS: &[&str] = &[
                #(<#services as ::#sdk::services::Contract>::SHARED_RECORD),*
            ];
            #(#entries)*
        };
    }
}

fn retained(record: TokenStream) -> TokenStream {
    quote! {
        const _: () = {
            const RECORD: &str = #record;
            // On the pinned Linux toolchain #[used] gives each input section
            // SHF_GNU_RETAIN. Leave symbol disambiguation to rustc: a single
            // macro expansion can declare the same trait in two local scopes.
            #[used]
            #[unsafe(link_section = ".aios.contracts")]
            static CONTRACT: [u8; RECORD.len()] = {
                let mut bytes = [0; RECORD.len()];
                bytes.copy_from_slice(RECORD.as_bytes());
                bytes
            };
        };
    }
}

fn expand_entry(
    args: TokenStream,
    mut entry: ItemFn,
    target: Target,
    sdk: &Ident,
    extra: Vec<TokenStream>,
) -> syn::Result<TokenStream> {
    use syn::parse::Parser;
    let image = target != Target::Resident;
    let mut name: Option<LitStr> = None;
    let mut declarations = Vec::new();
    let mut services = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let parser = syn::meta::parser(|meta| {
        let key = meta
            .path
            .get_ident()
            .ok_or_else(|| meta.error("expected a plugin field"))?;
        let named = matches!(
            key.to_string().as_str(),
            "provide_named" | "inject_named" | "optional_named" | "uses_group"
        );
        if !seen.insert(key.to_string()) && key != "hook_phase" && !named {
            return Err(meta.error("duplicate plugin field"));
        }
        if key == "name" {
            let value = meta.value()?.parse::<LitStr>()?;
            if value.value().trim().is_empty() {
                return Err(meta.error("plugin name cannot be empty"));
            }
            name = Some(value);
            return Ok(());
        }
        if key == "scheduling" {
            let policy: syn::Expr = meta.value()?.parse()?;
            declarations.push(quote!(.scheduling(#policy)));
            return Ok(());
        }
        if named {
            let body;
            parenthesized!(body in meta.input);
            let path: Path = body.parse()?;
            body.parse::<Token![,]>()?;
            let alias: LitStr = body.parse()?;
            check_binding(&alias)?;
            if !body.is_empty() {
                return Err(meta.error("expected service type and a valid binding name"));
            }
            if image {
                services.push(path.clone());
                declarations.push(quote!(.#key::<#path>(#alias)));
            } else {
                let method = if key == "optional_named" {
                    quote!(uses_optional_named)
                } else {
                    quote!(#key)
                };
                declarations
                    .push(quote!(.#method::<#path>(#alias, <#path as ::#sdk::Contract>::MINOR)));
            }
            return Ok(());
        }
        if key == "hook_phase" {
            let body;
            parenthesized!(body in meta.input);
            let path: Path = body.parse()?;
            body.parse::<Token![,]>()?;
            let phase: LitStr = body.parse()?;
            if !body.is_empty() || phase.value().trim().is_empty() {
                return Err(body.error("expected hook_phase(Topic, \"phase\")"));
            }
            declarations.push(quote!(.hook_phase::<#path>(#phase)));
            return Ok(());
        }
        let method = match key.to_string().as_str() {
            "inject" | "provide" | "emits" | "observes" | "hooks" => quote!(#key),
            "optional" => quote!(uses_optional),
            _ => {
                return Err(
                    meta.error("expected name, provide, inject, optional, provide_named, inject_named, optional_named, uses_group, emits, observes, hooks, hook_phase or scheduling")
                );
            }
        };
        let body;
        parenthesized!(body in meta.input);
        let paths = Punctuated::<Path, Token![,]>::parse_terminated(&body)?;
        if paths.is_empty() {
            return Err(body.error("expected at least one contract"));
        }
        for path in paths {
            if image {
                if key == "provide" || key == "inject" || key == "optional" {
                    services.push(path.clone());
                }
                declarations.push(quote!(.#key::<#path>()));
                continue;
            }
            let version = (key != "emits" && key != "observes" && key != "hooks")
                .then(|| quote!(<#path as ::#sdk::Contract>::MINOR));
            declarations.push(quote!(.#method::<#path>(#version)));
        }
        Ok(())
    });
    parser.parse2(args)?;
    let mut inferred = Vec::new();
    if image {
        prepare(&mut entry, sdk, &mut inferred, target)?;
        inferred.extend(extra);
    }
    let sig = &entry.sig;
    let name = match name {
        Some(name) => quote!(#name),
        None if image => {
            quote!(::core::option_env!("PLUGIN_BUILD_NAME").unwrap_or(::core::module_path!()))
        }
        None => return Err(Error::new_spanned(sig, "missing plugin name")),
    };
    let apply = &sig.ident;
    if apply != "apply"
        || sig.inputs.len() != 1
        || sig.unsafety.is_some()
        || sig.abi.is_some()
        || !sig.generics.params.is_empty()
        || sig.variadic.is_some()
    {
        return Err(Error::new_spanned(
            sig,
            "expected fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult, optionally async",
        ));
    }
    if image {
        let export = if sig.asyncness.is_some() {
            quote!(::#sdk::export_services!(plugin_manifest, async apply);)
        } else {
            quote!(::#sdk::export_services!(plugin_manifest, apply);)
        };
        let records = declared_records(&services, sdk);
        // Reload compares descriptors exactly. Preserve explicit declarations
        // and execution order in apply, sorting only the inferred suffixes.
        return Ok(quote! {
            #records
            #entry
            pub fn plugin_manifest() -> ::#sdk::services::Description {
                let __sdk_manifest = ::#sdk::services::Description::new(#name) #(#declarations)*;
                let __sdk_providers = __sdk_manifest.provide.len();
                let __sdk_emits = __sdk_manifest.emits.len();
                let __sdk_observes = __sdk_manifest.observes.len();
                let __sdk_hooks = __sdk_manifest.hooks.len();
                #(#inferred)*
                let mut __sdk_manifest = __sdk_manifest;
                __sdk_manifest.provide[__sdk_providers..]
                    .sort_by(|a, b| a.key.cmp(&b.key));
                for __sdk_events in [
                    &mut __sdk_manifest.emits[__sdk_emits..],
                    &mut __sdk_manifest.observes[__sdk_observes..],
                    &mut __sdk_manifest.hooks[__sdk_hooks..],
                ] {
                    __sdk_events.sort_by(|__sdk_a, __sdk_b| __sdk_a.topic.cmp(&__sdk_b.topic));
                }
                __sdk_manifest
            }
            #export
        });
    }
    let register = if sig.asyncness.is_some() {
        quote!(::#sdk::host::register_async(target, plugin_manifest(), |mut ctx| {
            ::std::boxed::Box::pin(async move { #apply(&mut ctx).await })
        }))
    } else {
        quote!(::#sdk::host::register(target, plugin_manifest(), #apply))
    };
    let vis = &entry.vis;
    let wire = (seen.contains("hooks") || seen.contains("hook_phase")).then(|| {
        quote!(
            use ::#sdk::ManifestExt as _;
        )
    });
    Ok(quote! {
        #entry
        /// Metadata only. Does not invoke the plugin.
        #vis fn plugin_manifest() -> ::#sdk::Manifest {
            #wire
            ::#sdk::Manifest::new(#name) #(#declarations)*
        }
        /// Register with an SDK builder or a live installation batch.
        #vis fn register(target: &mut impl ::#sdk::host::PluginRegistry)
            -> ::core::result::Result<(), ::#sdk::host::AssemblyError>
        {
            #register
        }
    })
}

fn prepare(
    entry: &mut ItemFn,
    sdk: &Ident,
    inferred: &mut Vec<TokenStream>,
    target: Target,
) -> syn::Result<()> {
    let sig = &mut entry.sig;
    let config = if sig.inputs.len() == 2 {
        sig.inputs.pop().map(|v| v.into_value())
    } else {
        None
    };
    let Some(FnArg::Typed(input)) = sig.inputs.first_mut() else {
        return Err(Error::new_spanned(sig, "expected a setup context"));
    };
    if matches!(*input.ty, Type::Infer(_)) {
        *input.ty = parse_quote!(&mut ::#sdk::Ctx<'_, ::#sdk::Setup>);
    }
    if let Pat::Ident(ctx) = &*input.pat {
        let ident = &ctx.ident;
        if let Some(FnArg::Typed(config)) = config {
            entry
                .block
                .stmts
                .insert(0, parse_quote!(let #config = #ident.config_as()?;));
        }
        calls::expand(
            &mut entry.block,
            [(ident.clone(), Binding::Root)],
            None,
            inferred,
            target,
        );
    } else if config.is_some() {
        return Err(Error::new_spanned(
            input,
            "typed config needs a named context",
        ));
    }
    if matches!(sig.output, syn::ReturnType::Default) {
        sig.output = parse_quote!(-> ::#sdk::StartResult);
        if ends_in_statements(&entry.block) {
            entry.block.stmts.push(syn::Stmt::Expr(
                parse_quote!(::core::result::Result::Ok(())),
                None,
            ));
        }
    }
    Ok(())
}

// A cfg block or a group of conditional registrations can itself be the
// last statement. Leave potential Result values (including labeled breaks)
// untouched so an error can never be converted into a successful startup.
fn ends_in_statements(block: &syn::Block) -> bool {
    fn statement(expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::ForLoop(_) | syn::Expr::While(_) => true,
            syn::Expr::Block(b) => b.label.is_none() && ends_in_statements(&b.block),
            syn::Expr::If(i) => match &i.else_branch {
                None => true,
                Some((_, other)) => ends_in_statements(&i.then_branch) && statement(other),
            },
            _ => false,
        }
    }
    match block.stmts.last() {
        Some(syn::Stmt::Expr(expr, None)) => statement(expr),
        _ => true,
    }
}

// Only aliases visible in the annotated module can identify a qualified
// SDK path. An unrelated crate can export a type named Ctx too.
fn sdk_roots(items: &[Item], sdk: &Ident) -> Vec<Ident> {
    fn aliases(tree: &syn::UseTree, source: &str, roots: &mut Vec<Ident>) {
        match tree {
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    aliases(item, source, roots);
                }
            }
            syn::UseTree::Path(p) if p.ident == source => aliases(&p.tree, "self", roots),
            syn::UseTree::Rename(r) if r.ident == source => roots.push(r.rename.clone()),
            _ => {}
        }
    }
    let mut roots = vec![sdk.clone()];
    let name = sdk.to_string();
    for item in items {
        match item {
            Item::Use(import) if !calls::conditional(&import.attrs) => {
                aliases(&import.tree, &name, &mut roots);
            }
            Item::ExternCrate(import)
                if import.ident == *sdk && !calls::conditional(&import.attrs) =>
            {
                if let Some((_, name)) = &import.rename {
                    roots.push(name.clone());
                }
            }
            _ => {}
        }
    }
    roots
}

struct Contexts {
    roots: Vec<Ident>,
    names: BTreeSet<Ident>,
    sdk_ctx: Vec<TokenStream>,
    shadow_ctx: Vec<TokenStream>,
}

// Keep predicates for rustc. A cfg_attr can change the item arbitrarily.
fn predicate(attrs: &[syn::Attribute]) -> Option<TokenStream> {
    let mut tests = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("cfg_attr") {
            return None;
        }
        if attr.path().is_ident("cfg") {
            tests.push(&attr.meta.require_list().ok()?.tokens);
        }
    }
    Some(quote!(all(#(#tests),*)))
}

impl Contexts {
    fn new(items: &[Item], sdk: &Ident) -> Self {
        let mut contexts = Self {
            roots: sdk_roots(items, sdk),
            names: BTreeSet::new(),
            sdk_ctx: vec![],
            shadow_ctx: vec![],
        };
        let mut other = BTreeSet::new();
        for item in items {
            let (name, attrs) = match item {
                Item::Use(u) => {
                    contexts.import(&u.tree, None, &u.attrs, &mut other);
                    continue;
                }
                Item::Struct(i) => (&i.ident, &i.attrs),
                Item::Enum(i) => (&i.ident, &i.attrs),
                Item::Union(i) => (&i.ident, &i.attrs),
                Item::Type(i) if matches!(&*i.ty, Type::Path(p) if contexts.qualified(p)) => {
                    if i.ident == "Ctx" {
                        contexts.sdk_ctx.extend(predicate(&i.attrs));
                    }
                    if !calls::conditional(&i.attrs) {
                        contexts.names.insert(i.ident.clone());
                    }
                    continue;
                }
                Item::Type(i) => (&i.ident, &i.attrs),
                _ => continue,
            };
            contexts.shadow(name, attrs, &mut other);
        }
        if !contexts.shadow_ctx.is_empty() && contexts.sdk_ctx.is_empty() {
            other.insert(parse_quote!(Ctx));
        }
        contexts.names.retain(|name| !other.contains(name));
        contexts
    }

    fn shadow(&mut self, name: &Ident, attrs: &[syn::Attribute], other: &mut BTreeSet<Ident>) {
        if name == "Ctx"
            && calls::conditional(attrs)
            && let Some(test) = predicate(attrs)
        {
            self.shadow_ctx.push(test);
        } else {
            other.insert(name.clone());
        }
    }

    fn import(
        &mut self,
        tree: &syn::UseTree,
        sdk: Option<bool>,
        attrs: &[syn::Attribute],
        other: &mut BTreeSet<Ident>,
    ) {
        use syn::UseTree;
        let (source, local) = match tree {
            UseTree::Name(n) => (&n.ident, &n.ident),
            UseTree::Rename(r) => (&r.ident, &r.rename),
            UseTree::Path(p) => {
                // The conventional inline plugin inherits its SDK prelude
                // via super::*. An unrelated glob alone is not evidence of
                // an SDK Ctx. Leave those methods to the user's own type.
                if sdk.is_none()
                    && p.ident == "super"
                    && (matches!(&*p.tree, UseTree::Glob(_))
                        || matches!(&*p.tree, UseTree::Group(g) if g.items.iter().any(|i| matches!(i, UseTree::Glob(_)))))
                {
                    self.names.insert(parse_quote!(Ctx));
                }
                let from_sdk = match sdk {
                    None => self.roots.contains(&p.ident),
                    Some(known) => known && (p.ident == "prelude" || p.ident == "services"),
                };
                return self.import(&p.tree, Some(from_sdk), attrs, other);
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.import(item, sdk, attrs, other);
                }
                return;
            }
            UseTree::Glob(_) => {
                if sdk == Some(true) {
                    self.names.insert(parse_quote!(Ctx));
                    self.sdk_ctx.extend(predicate(attrs));
                }
                return;
            }
        };
        if source == "Ctx" && sdk == Some(true) {
            if local == "Ctx" {
                self.names.insert(local.clone());
                self.sdk_ctx.extend(predicate(attrs));
            }
            if !calls::conditional(attrs) {
                self.names.insert(local.clone());
            }
        } else {
            self.shadow(local, attrs, other);
        }
    }

    fn qualified(&self, p: &syn::TypePath) -> bool {
        let path = &p.path.segments;
        p.qself.is_none()
            && path.len() > 1
            && self.roots.contains(&path[0].ident)
            && path.last().is_some_and(|s| s.ident == "Ctx")
    }

    fn recognizes(&self, ty: &Type, plain_ctx: bool) -> bool {
        // Async mounts own their setup context. Synchronous callbacks borrow it.
        let ty = match ty {
            Type::Reference(r) => &r.elem,
            _ => ty,
        };
        let Type::Path(p) = ty else { return false };
        self.qualified(p)
            || (p.qself.is_none()
                && p.path.segments.len() == 1
                && (plain_ctx || p.path.segments[0].ident != "Ctx")
                && self.names.contains(&p.path.segments[0].ident))
    }
}

fn scan_helper(
    sig: &syn::Signature,
    body: &mut syn::Block,
    attrs: &[syn::Attribute],
    contexts: &Contexts,
    owner: Option<&Type>,
    inferred: &mut Vec<TokenStream>,
    target: Target,
) {
    // ServiceFuture callbacks often name the borrow shared by the
    // context, payload and result. Type/const parameters stay local.
    if sig.generics.type_params().next().is_some() || sig.generics.const_params().next().is_some() {
        return;
    }
    let arguments = |plain_ctx| {
        sig.inputs.iter().filter_map(move |input| {
            if let FnArg::Typed(arg) = input
                && let Pat::Ident(ctx) = &*arg.pat
            {
                let kind = if contexts.recognizes(&arg.ty, plain_ctx) {
                    Binding::View
                } else {
                    Binding::Other
                };
                Some((ctx.ident.clone(), kind))
            } else {
                None
            }
        })
    };
    let start = inferred.len();
    if !contexts.shadow_ctx.is_empty() && arguments(true).ne(arguments(false)) {
        // One choice for all bare Ctx parameters. Keep business callbacks
        // intact and condition SDK shorthand and grants on the same imports.
        let known = &contexts.sdk_ctx;
        let shadow = &contexts.shadow_ctx;
        let test = quote!(all(any(#(#known),*), not(any(#(#shadow),*))));
        let mut other = body.clone();
        calls::expand(&mut other, arguments(false), owner, inferred, target);
        calls::guard(inferred, start, &[parse_quote!(#[cfg(not(#test))])]);
        let here = inferred.len();
        calls::expand(body, arguments(true), owner, inferred, target);
        calls::guard(inferred, here, &[parse_quote!(#[cfg(#test)])]);
        *body = parse_quote!({
            #[cfg(not(#test))] #other
            #[cfg(#test)] #body
        });
    } else {
        calls::expand(body, arguments(true), owner, inferred, target);
    }
    calls::guard(inferred, start, attrs);
}

#[cfg(test)]
#[path = "author_tests.rs"]
mod author_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_blocks_accept_statements_without_discarding_results() {
        fn expanded(tail: TokenStream) -> usize {
            let mut entry = parse_quote!(fn apply(ctx: _) { #tail });
            prepare(
                &mut entry,
                &parse_quote!(plugin_sdk),
                &mut vec![],
                Target::Image,
            )
            .unwrap();
            entry.block.stmts.len()
        }
        assert_eq!(
            expanded(quote!(
                #[cfg(all())]
                {
                    register()?;
                }
            )),
            2
        );
        assert_eq!(
            expanded(quote!(if a {
                one()?;
            } else {
                two()?;
            })),
            2
        );
        assert_eq!(expanded(quote!({ Err(failure) })), 1);
        assert_eq!(expanded(quote!(if a { Ok(()) } else { Err(failure) })), 1);
        assert_eq!(
            expanded(quote!('setup: {
                break 'setup Err(failure);
            })),
            1
        );
    }

    #[test]
    fn conditional_locals_cannot_change_the_grant_by_source_order() {
        let mut block = parse_quote!({
            let bus = Local;
            #[cfg(any())]
            let bus = ctx;
            bus.emit::<Hidden>(&id);
            #[cfg(all())]
            let (ctx, _) = (Local, 0);
            ctx.on::<Hidden>(|_| Ok(()));
        });
        let mut inferred = vec![];
        calls::expand(
            &mut block,
            [(parse_quote!(ctx), Binding::Root)],
            None,
            &mut inferred,
            Target::Image,
        );
        assert_eq!(inferred.len(), 2);
        for entry in inferred {
            let entry = entry.to_string();
            assert!(entry.contains("conditional binding"), "{entry}");
            assert!(!entry.contains("infer_"), "{entry}");
        }
    }

    #[test]
    fn cfg_scoped_binding_and_fields_keep_their_own_declarations() {
        let mut block = parse_quote!({
            let _ = State {
                #[cfg(any())]
                active: ctx.emit::<Hidden>(&id)?,
            };
            #[cfg(all())]
            {
                let ctx = Local;
                ctx.on::<NotAnEvent>(|_, _| ());
            }
            ctx.on::<Visible>(|| Ok(()))?;
        });
        let mut inferred = vec![];
        calls::expand(
            &mut block,
            [(parse_quote!(ctx), Binding::Root)],
            None,
            &mut inferred,
            Target::Image,
        );
        assert_eq!(inferred.len(), 2);
        assert!(inferred[0].to_string().contains("cfg (any ())"));
        assert!(inferred[1].to_string().contains("Visible"));
    }

    #[test]
    fn a_qualified_ctx_must_come_from_the_sdk_or_its_visible_alias() {
        let module = parse_quote! {
            mod plugin {
                use plugin_sdk::{self as api, prelude::*};
                fn apply(ctx: _) {}
                fn helper(ctx: &api::Ctx<'_, Call>, other: &other::Ctx) {
                    ctx.on::<Visible>(|ctx, id| ctx.emit::<Reply>(id));
                    other.on::<Hidden>(|_, _| ());
                    other.subscribe::<Hidden>();
                    other.emit::<Hidden>(&0);
                }
                fn register<'a>(ctx: &'a plugin_sdk::prelude::Ctx<'_, Call>) {
                    ctx.on::<Other>(|| Ok(()));
                    ctx.emit::<Borrowed<'a>>(&0);
                }
                fn generic<T>(ctx: &api::Ctx<'_, Call>) {
                    ctx.emit::<T>(&0);
                }
            }
        };
        let expanded = expand(quote!(), module, Target::Image, &parse_quote!(plugin_sdk))
            .unwrap()
            .to_string();
        assert_eq!(expanded.matches("infer_listener").count(), 2);
        assert_eq!(expanded.matches("infer_emitter").count(), 1);
        assert_eq!(expanded.matches("on_with_ctx").count(), 1);
    }

    #[test]
    fn async_mounts_can_take_a_context_by_value_without_exporting_child_services() {
        let module = parse_quote! {
            mod plugin {
                use plugin_sdk::prelude::*;
                fn apply(ctx: _) {
                    ctx.plugin_async(mount)?;
                }
                fn mount<'a>(mut child: Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> {
                    Box::pin(async move {
                        child.once::<Tick>(|ctx, id| ctx.emit::<Reply>(id))?;
                        child.provide::<Private>(Service)?;
                        Ok(())
                    })
                }
                fn business(other: other::Ctx) {
                    other.once::<Unrelated>(|_, _| ());
                }
            }
        };
        let expanded = expand(quote!(), module, Target::Image, &parse_quote!(plugin_sdk))
            .unwrap()
            .to_string();
        assert_eq!(expanded.matches("infer_listener").count(), 1);
        assert_eq!(expanded.matches("infer_emitter").count(), 1);
        assert_eq!(expanded.matches("once_with_ctx").count(), 1);
        assert!(!expanded.contains("infer_provider"));
    }

    #[test]
    fn explicit_context_names_override_the_prelude() {
        let items = [
            parse_quote!(
                use plugin_sdk::{self as api, prelude::*};
            ),
            parse_quote!(
                struct Ctx;
            ),
            parse_quote!(
                use api::{Ctx as CallCtx, Setup};
            ),
            parse_quote!(
                type SetupCtx<'a> = api::Ctx<'a, Setup>;
            ),
        ];
        let contexts = Contexts::new(&items, &parse_quote!(plugin_sdk));
        assert!(!contexts.recognizes(&parse_quote!(&Ctx), true));
        assert!(!contexts.recognizes(&parse_quote!(Ctx), true));
        assert!(contexts.recognizes(&parse_quote!(SetupCtx<'_>), true));
        assert!(contexts.recognizes(&parse_quote!(&CallCtx<'_, Call>), true));
        assert!(contexts.recognizes(&parse_quote!(&mut SetupCtx<'_>), true));
    }

    #[test]
    fn callback_blocks_bind_only_the_returned_closure() {
        let mut block = parse_quote!({
            ctx.on_with_ctx::<Input>({
                let capture = |bus: &Local| bus.emit::<Hidden>(&id);
                (move |bus, id| bus.emit::<Output>(id))
            });
        });
        let mut inferred = vec![];
        calls::expand(
            &mut block,
            [(parse_quote!(ctx), Binding::Root)],
            None,
            &mut inferred,
            Target::Image,
        );
        assert_eq!(inferred.len(), 2);
        assert!(inferred[1].to_string().contains("Output"));
    }

    #[test]
    fn infer_properties_only_on_the_public_entry_context() {
        let mut block = parse_quote!({
            ctx.accessor::<Public>(read)?;
            ctx.accessor_with_handle::<Writable>(write)?;
            let mut local = ctx.isolate::<Private>(Some(label));
            local.accessor::<Private>(read)?;
            local.isolate::<Other>(None).provide::<Public>(value)?;
            {
                type Private = Other;
                local.provide::<Uncertain>(value)?;
            }
            local = ctx.isolate::<Replacement>(None);
            local.provide::<Replacement>(value)?;
            ctx.plugin(|child| child.accessor::<Nested>(read))?;
        });
        let ctx: Ident = parse_quote!(ctx);
        let mut inferred = vec![];
        calls::expand(
            &mut block,
            [(ctx, Binding::Root)],
            None,
            &mut inferred,
            Target::Image,
        );
        assert_eq!(inferred.len(), 4);
        for (item, name) in inferred.iter().zip(["Public", "Writable"]) {
            let item = item.to_string();
            assert!(
                item.contains("infer_provider") && item.contains(name),
                "{item}"
            );
        }
        // Private plus the requested type, then two nested keys plus the
        // requested type. No public declaration for ambiguous or child views.
        assert_eq!(inferred[2].to_string().matches("KEY").count(), 2);
        assert_eq!(inferred[3].to_string().matches("KEY").count(), 3);
    }

    #[test]
    fn invalid_inferred_names_fail_at_the_literal_before_describing_an_image() {
        for call in [
            quote!(ctx.provide_named::<Api>("bad name", value)),
            quote!(ctx.provide_named_with_handle::<Api>("0", value)),
            quote!(ctx.provide_factory::<Api>(Some("name#other"), build)),
        ] {
            let mut block = parse_quote!({ #call?; });
            let ctx: Ident = parse_quote!(ctx);
            let mut inferred = vec![];
            calls::expand(
                &mut block,
                [(ctx, Binding::Root)],
                None,
                &mut inferred,
                Target::Image,
            );
            assert_eq!(inferred.len(), 1);
            assert!(
                inferred[0]
                    .to_string()
                    .contains("invalid service binding name")
            );
        }
    }
}
