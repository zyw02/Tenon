#![forbid(unsafe_code)]
//! Compile-time expansion only. No code generation is performed by the runtime.
use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::{format_ident, quote};
use syn::{Error, FnArg, Ident, ItemTrait, LitStr, Pat, ReturnType, TraitItem, Type, parse_quote};

mod image;
mod plugin;

// All expansions refer to the same public crate in either build mode.
// The backend only selects the host or image implementation.
struct Backend {
    image: bool,
    shared_record: bool,
    sdk: Ident,
}
impl Backend {
    fn new(image: bool) -> Self {
        Self {
            image,
            shared_record: false,
            sdk: format_ident!("plugin_sdk"),
        }
    }
}

macro_rules! entries {
    ($plugin:ident,$service:ident,$event:ident,$image:expr) => {
        /// Generate the declaration and the entry point from a single apply.
        #[proc_macro_attribute]
        pub fn $plugin(args: TokenStream, item: TokenStream) -> TokenStream {
            let entry = syn::parse_macro_input!(item as syn::ItemFn);
            plugin::expand(args.into(), entry, $image, &Backend::new($image).sdk)
                .unwrap_or_else(Error::into_compile_error)
                .into()
        }
        /// Generate a service contract and its scoped client.
        #[proc_macro_attribute]
        pub fn $service(args: TokenStream, item: TokenStream) -> TokenStream {
            parse_service(args, item, Backend::new($image))
        }
        /// Declare an event or a Hook with a fixed dispatch mode.
        #[proc_macro_attribute]
        pub fn $event(args: TokenStream, item: TokenStream) -> TokenStream {
            parse_event(args, item, Backend::new($image))
        }
    };
}
entries!(plugin, service, event, false);
entries!(image_plugin, image_service, image_event, true);

// Shared SDK declarations travel in an rlib imported by every author.
// Their records belong to the declaring plugin, not the whole library.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn image_shared_service(args: TokenStream, item: TokenStream) -> TokenStream {
    let mut target = Backend::new(true);
    target.shared_record = true;
    parse_service(args, item, target)
}

// Only the Rust spelling changes. Keep all namespace components so that
// "site.labels" and "user.labels" do not both introduce ctx.labels().
fn accessor_name(key: &LitStr, explicit: Option<&LitStr>) -> syn::Result<Ident> {
    if let Some(name) = explicit {
        return name.parse();
    }
    let name = key.value().replace(['.', '/', '-'], "_");
    LitStr::new(&name, key.span()).parse().map_err(|_| {
        Error::new(
            key.span(),
            "set accessor to a valid Rust method name for this key",
        )
    })
}

fn parse_service(args: TokenStream, item: TokenStream, target: Backend) -> TokenStream {
    let mut key = None;
    let mut version = None;
    let mut accessor = None;
    let mut wire = false;
    let mut camel = false;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("rename_all") {
            if camel || meta.value()?.parse::<LitStr>()?.value() != "camelCase" {
                return Err(meta.error("expected a single rename_all = \"camelCase\""));
            }
            camel = true;
            return Ok(());
        }
        if meta.path.is_ident("wire") {
            if wire {
                return Err(meta.error("duplicate wire option"));
            }
            wire = true;
            return Ok(());
        }
        let field = if meta.path.is_ident("key") {
            &mut key
        } else if meta.path.is_ident("version") {
            &mut version
        } else if meta.path.is_ident("accessor") {
            &mut accessor
        } else {
            return Err(meta.error("expected key, version, accessor, rename_all or wire"));
        };
        if field.is_some() {
            return Err(meta.error("duplicate service attribute"));
        }
        *field = Some(meta.value()?.parse::<LitStr>()?);
        Ok(())
    });
    syn::parse_macro_input!(args with parser);
    let input = syn::parse_macro_input!(item as ItemTrait);
    // The dynamic target always needs a codec. The author need not add a
    // second annotation when switching a service to the dylib build.
    expand(
        input,
        key,
        version,
        accessor,
        wire || target.image,
        camel,
        target,
    )
    .unwrap_or_else(Error::into_compile_error)
    .into()
}

fn expand(
    mut input: ItemTrait,
    key: Option<LitStr>,
    version: Option<LitStr>,
    accessor: Option<LitStr>,
    wire: bool,
    camel: bool,
    target: Backend,
) -> syn::Result<Tokens> {
    let Backend {
        image,
        sdk,
        shared_record,
    } = target;
    // Private to the resident service adapter. Images cannot define how
    // names in a host namespace are interpreted.
    let mut slots = Tokens::new();
    if !image
        && let Some(i) = input
            .attrs
            .iter()
            .position(|a| a.path().is_ident("__slot_separator"))
    {
        let sep = input.attrs.remove(i).parse_args::<syn::LitChar>()?;
        slots = quote!(const SLOT_SEPARATOR: ::core::option::Option<char> = ::core::option::Option::Some(#sep););
    }
    let name = &input.ident;
    let vis = &input.vis;
    let key = key.ok_or_else(|| Error::new(name.span(), "missing service key"))?;
    let version = version.ok_or_else(|| Error::new(name.span(), "missing service version"))?;
    let text = key.value();
    if image && (text.contains('#') || text.contains('\0')) {
        return Err(Error::new(
            key.span(),
            "service keys cannot contain '#' or NUL; use a named binding instead",
        ));
    }
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return Err(Error::new(
            key.span(),
            "service key must be nonempty and contain no spaces",
        ));
    }
    let accessor = accessor_name(&key, accessor.as_ref())?;
    let (major, minor) = parse_version(&version)?;
    if !input.generics.params.is_empty()
        || input.generics.where_clause.is_some()
        || input.unsafety.is_some()
        || input.auto_token.is_some()
        || input.items.is_empty()
    {
        return Err(Error::new(
            name.span(),
            "expected a non-generic service trait with methods",
        ));
    }
    let marker = format_ident!("{name}Service");
    let client = format_ident!("{name}Client");
    let ext = format_ident!("{name}Ext");
    let host = format_ident!("{name}Handle");
    let mut host_calls = Vec::new();
    let mut local_routes = Vec::new();
    let mut local_signatures = Vec::new();
    let mut image_methods = image::Methods::default();
    let dispatch = format_ident!("__{name}Dispatch");
    let mut signatures = Vec::new();
    let mut implementations = Vec::new();
    let mut clients = Vec::new();
    let mut methods = Vec::<LitStr>::new();
    let mut arities = Vec::new();
    let mut routes = Vec::new();
    let mut outgoing = Vec::new();
    let mut proxy_dispatch = Vec::new();
    let mut affinity_methods = Vec::new();
    let mut synchronous = Vec::new();
    // This must include non-wire methods, before async fn is lowered to
    // fn -> impl Future. The shape of apply() says nothing about services.
    let async_count = input
        .items
        .iter()
        .filter(|item| matches!(item, TraitItem::Fn(method) if method.sig.asyncness.is_some()))
        .count();
    let async_only = async_count == input.items.len();
    let has_async = async_count > 0;
    let mut inherited = Vec::new();
    let mut mixins = Vec::new();
    let mut scoped_mixins = Vec::new();
    let mut aliases = std::collections::BTreeSet::from([accessor.to_string()]);

    for item in &mut input.items {
        let TraitItem::Fn(method) = item else {
            return Err(Error::new_spanned(item, "services contain methods only"));
        };
        let sig = &mut method.sig;
        let id = &sig.ident;
        // Keep the protocol spelling even when the Rust method uses snake_case.
        let mut external = None;
        let mut mixin = None;
        let mut scoped = false;
        let mut affinity = false;
        for attr in method.attrs.iter().filter(|a| a.path().is_ident("method")) {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("affinity") && !affinity {
                    affinity = true;
                } else if meta.path.is_ident("name") && external.is_none() {
                    external = Some(meta.value()?.parse::<LitStr>()?);
                } else if (meta.path.is_ident("mixin") || meta.path.is_ident("scoped_mixin"))
                    && mixin.is_none()
                {
                    scoped = meta.path.is_ident("scoped_mixin");
                    let alias = meta.value()?.parse::<LitStr>()?.parse::<Ident>()?;
                    if !aliases.insert(alias.to_string()) {
                        return Err(Error::new(alias.span(), "duplicate context method"));
                    }
                    mixin = Some(alias);
                } else {
                    return Err(
                        meta.error("expected a unique name, mixin or scoped_mixin attribute")
                    );
                }
                Ok(())
            })?;
            if external.is_none() && mixin.is_none() && !affinity {
                return Err(Error::new_spanned(
                    attr,
                    "missing external method name or mixin",
                ));
            }
        }
        method.attrs.retain(|a| !a.path().is_ident("method"));
        let external = external.unwrap_or_else(|| {
            let rust = id.to_string();
            let rust = rust.trim_start_matches("r#");
            if !camel {
                return LitStr::new(rust, id.span());
            }
            let mut parts = rust.split('_');
            let mut name = parts.next().unwrap_or_default().to_owned();
            for part in parts {
                let mut chars = part.chars();
                if let Some(first) = chars.next() {
                    name.push(first.to_ascii_uppercase());
                    name.push_str(chars.as_str());
                }
            }
            LitStr::new(&name, id.span())
        });
        if affinity {
            if !wire || !async_only {
                return Err(Error::new_spanned(
                    sig,
                    "affinity requires an async wire service",
                ));
            }
            affinity_methods.push(external.clone());
        }
        let text = external.value();
        if text.len() > 128
            || !text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(Error::new(
                external.span(),
                "invalid method name for plugin.json",
            ));
        }
        if methods.iter().any(|m| m.value() == text) {
            return Err(Error::new(
                external.span(),
                "duplicate external method name",
            ));
        }
        if sig.unsafety.is_some()
            || sig.abi.is_some()
            || sig.constness.is_some()
            || !sig.generics.params.is_empty()
            || sig.generics.where_clause.is_some()
            || method.default.is_some()
            || sig.variadic.is_some()
            || !matches!(sig.inputs.first(),Some(FnArg::Receiver(r)) if r.reference.is_some() && r.mutability.is_none() && r.colon_token.is_none())
        {
            return Err(Error::new_spanned(
                sig,
                "expected a non-generic method with &self and no body",
            ));
        }
        if method
            .attrs
            .iter()
            .any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
        {
            return Err(Error::new_spanned(
                sig,
                "service methods must not vary with build features",
            ));
        }
        let ReturnType::Type(_, output) = &sig.output else {
            return Err(Error::new_spanned(
                sig,
                "service methods must return Result<T>",
            ));
        };
        if !matches!(output.as_ref(),Type::Path(p) if p.path.segments.last().is_some_and(|s|s.ident=="Result"))
        {
            return Err(Error::new_spanned(
                output,
                "service methods must return Result<T>",
            ));
        }
        // A context argument is supplied at delivery, never copied from the caller.
        let has_ctx = matches!(sig.inputs.get(1),Some(FnArg::Typed(a))
            if matches!(a.ty.as_ref(), Type::Reference(r) if r.mutability.is_none() &&
                matches!(r.elem.as_ref(),Type::Path(p) if p.path.segments.last().is_some_and(|seg|seg.ident=="Ctx"))));
        let ctx_arg = has_ctx.then(|| quote! {&::#sdk::Ctx::from_invocation(__plugin_ctx),});
        let args: Vec<_> = sig.inputs.iter().skip(1 + usize::from(has_ctx)).collect();
        let mut vars = Vec::new();
        let mut charges = Vec::new();
        for arg in &args {
            let FnArg::Typed(param) = arg else {
                unreachable!()
            };
            let Pat::Ident(p) = param.pat.as_ref() else {
                return Err(Error::new_spanned(arg, "expected a named argument"));
            };
            if p.ident.to_string().starts_with("__plugin_")
                || p.subpat.is_some()
                || p.by_ref.is_some()
                || p.mutability.is_some()
            {
                return Err(Error::new_spanned(
                    arg,
                    "use a plain argument name without the SDK prefix __plugin_",
                ));
            }
            if sig.asyncness.is_some() && matches!(param.ty.as_ref(), Type::Reference(_)) {
                return Err(Error::new_spanned(
                    arg,
                    "async service arguments must be owned",
                ));
            }
            let param_name = &p.ident;
            let charge = match &*param.ty {
                Type::Path(value)
                    if value
                        .path
                        .segments
                        .last()
                        .is_some_and(|s| s.ident == "String") =>
                {
                    quote! {#param_name.len()}
                }
                Type::Path(value)
                    if value.path.segments.last().is_some_and(|s| s.ident == "Vec") =>
                {
                    quote! {::core::mem::size_of_val(#param_name.as_slice())}
                }
                _ => quote! {::core::mem::size_of_val(&#param_name)},
            };
            charges.push(charge);
            vars.push(&p.ident);
        }
        let bytes = quote! {0usize #(.saturating_add(#charges))*};
        let op = format_ident!("__plugin_{}", id);
        let mut logic = quote! {<__PluginImpl as #name>::#id(self, #ctx_arg #(#vars),*)};
        let invoke = quote! {#dispatch::#op(__plugin_api,__plugin_ctx, #(#vars),*)};
        let docs = method.attrs.iter().filter(|a| a.path().is_ident("doc"));
        if wire {
            let arity = u8::try_from(vars.len()).map_err(|_| {
                Error::new_spanned(&sig.ident, "wire methods support at most 255 arguments")
            })?;
            arities.push(quote! { (#external, #arity) });
            // One argument uses the payload directly. Multiple positional
            // arguments are a JSON tuple. A zero-argument method requires null.
            let mut owned = Vec::new();
            let mut borrows = Vec::new();
            for (arg, var) in args.iter().zip(&vars) {
                let FnArg::Typed(param) = arg else {
                    unreachable!()
                };
                let ty = &param.ty;
                if let Type::Reference(r) = ty.as_ref() {
                    let elem = &r.elem;
                    owned.push(quote! {<#elem as ::std::borrow::ToOwned>::Owned});
                    borrows.push(quote! {let #var=::std::borrow::Borrow::<#elem>::borrow(&#var);});
                } else {
                    owned.push(quote! {#ty});
                }
            }
            let (pattern, types, encoded) = if vars.len() == 1 {
                (quote! {#(#vars)*}, quote! {#(#owned)*}, quote! {#(#vars)*})
            } else {
                (
                    quote! {(#(#vars,)*)},
                    quote! {(#(#owned,)*)},
                    quote! {(#(#vars,)*)},
                )
            };
            if async_only {
                let call = quote! {fn #op<'__call>(&'__call self, __plugin_ctx: ::#sdk::__private::CallContext<'__call>, #(#args),*) -> ::#sdk::__private::ServiceFuture<'__call,#output>};
                proxy_dispatch.push(quote! {
                    #call {
                        ::std::boxed::Box::pin(async move {
                            let __plugin_source = ::#sdk::Ctx::from_invocation(__plugin_ctx);
                            let __plugin_value = ::#sdk::__private::serde_json::to_value(#encoded)?;
                            let __plugin_reply = self.request(#external, __plugin_value, Some(&__plugin_source)).await?;
                            Ok(::#sdk::__private::serde_json::from_value(__plugin_reply)?)
                        })
                    }
                });
            }
            let ctx_arg_wire =
                has_ctx.then(|| quote! {__plugin_source: &::#sdk::Ctx<'_,::#sdk::Call>,});
            let declared = if sig.asyncness.is_some() {
                quote! {
                    ::#sdk::channel::invoke_dependency(
                        Some(__plugin_ctx), &__plugin_client.0, #bytes,
                        move |__plugin_api,__plugin_ctx| #invoke,
                    ).await
                }
            } else {
                quote! { __plugin_client.#id(#(#vars),*) }
            };
            local_signatures.push(quote! {(#external,stringify!(#types -> #output))});
            local_routes.push(quote!{
                #external => {
                    let #pattern:#types = ::#sdk::__private::serde_json::from_value(__plugin_payload)?;
                    #(#borrows)*
                    let __plugin_result=#declared?;
                    Ok(::#sdk::__private::serde_json::to_value(__plugin_result)?)
                }
            });
            if image {
                let count = arity.to_string();
                let admission = if affinity { "affinity" } else { "ordinary" };
                image_methods.metadata.push(quote! {
                    #external, "\0", #count, "\0", stringify!(#types -> #output), "\0", #admission, "\0",
                });
                // Crossing the image boundary is always awaitable, including
                // admission and cancellation. A short synchronous provider
                // method runs directly inside the existing dispatch future.
                let check = if let Some(alias) = mixin.as_ref().filter(|_| scoped) {
                    let private = format_ident!("__plugin_alias_{}", id);
                    image_methods.scoped.push(alias.to_string());
                    image_methods.send.push(quote! {
                        async fn #private(&self,#(#args),*) -> #output {
                            let input=::#sdk::services::encode(#encoded)?;
                            ::#sdk::services::decode(self.0.request_alias(#external,input,Some(stringify!(#alias))).await?)
                        }
                    });
                    quote! {__plugin_ctx.check_mixin(Some(stringify!(#alias)))?;}
                } else {
                    quote! {}
                };
                let admission = affinity.then(|| {
                    quote! {
                        if __plugin_ctx.binding().is_none() || __plugin_ctx.principal().is_none() {
                            return Err("affinity: Denied".into());
                        }
                    }
                });
                let borrowed_ctx = has_ctx.then(|| quote! {__plugin_ctx,});
                image_methods.uses_ctx |= has_ctx;
                let wait = sig.asyncness.is_some().then(|| quote! { .await });
                image_methods.receive.push(quote! {
                    #external => {
                        #check
                        #admission
                        let #pattern:#types = ::#sdk::services::decode(__plugin_payload)?;
                        #(#borrows)*
                        let value = <T as #name>::#id(&self.0,#borrowed_ctx #(#vars),*)#wait?;
                        ::#sdk::services::encode(value)
                    }
                });
                image_methods.send.push(quote! {
                    pub fn #id(&self,#(#args),*) -> ::#sdk::services::Response<
                        impl ::core::future::Future<Output=::#sdk::services::Detailed<#output>> + Send
                    > {
                        ::#sdk::services::Response::new(async move {
                            let input=::#sdk::services::encode(#encoded)?;
                            let value=self.0.request(#external,input).await?;
                            Ok(::#sdk::services::decode(value)?)
                        })
                    }
                });
            }
            let inherit = if has_ctx {
                quote! {Some(__plugin_source)}
            } else {
                quote! {None}
            };
            let host_call = if sig.asyncness.is_some() {
                if !has_ctx {
                    // Even when the public plugin method omits its context, a
                    // generated transport proxy must receive the host envelope.
                    let hook = format_ident!("__plugin_transport_{}", id);
                    inherited.push(syn::parse2::<TraitItem>(quote!{
                        #[doc(hidden)]
                        fn #hook(&self, _: &::#sdk::Ctx<'_,::#sdk::Call>, #(#args),*) -> impl ::core::future::Future<Output=#output> + Send {
                            self.#id(#(#vars),*)
                        }
                    })?);
                    logic = quote! {<__PluginImpl as #name>::#hook(self,&::#sdk::Ctx::from_invocation(__plugin_ctx),#(#vars),*)};
                    outgoing.push(quote!{
                        fn #hook(&self,__plugin_source:&::#sdk::Ctx<'_,::#sdk::Call>,#(#args),*) -> impl ::core::future::Future<Output=#output> + Send {
                            async move {
                                let __plugin_value=::#sdk::__private::serde_json::to_value(#encoded)?;
                                let __plugin_reply=self.request(#external,__plugin_value,Some(__plugin_source)).await?;
                                Ok(::#sdk::__private::serde_json::from_value(__plugin_reply)?)
                            }
                        }
                    });
                }
                outgoing.push(quote!{
                    fn #id(&self,#ctx_arg_wire #(#args),*) -> impl ::core::future::Future<Output=#output> + Send {
                        async move {
                            let __plugin_value=::#sdk::__private::serde_json::to_value(#encoded)?;
                            let reply=self.request(#external,__plugin_value,#inherit).await?;
                            Ok(::#sdk::__private::serde_json::from_value(reply)?)
                        }
                    }
                });
                quote! {
                    __plugin_handle.call_async_with(__plugin_options,move |__plugin_api,__plugin_raw|{
                        ::std::boxed::Box::pin(async move{
                            __plugin_call.begin()?;
                            let __plugin_ctx=__plugin_raw.with_envelope(&__plugin_call);
                            let __plugin_value=#invoke.await?;
                            ::#sdk::Result::Ok(::#sdk::__private::serde_json::to_value(__plugin_value)?)
                        })
                    }).await?
                }
            } else {
                synchronous.push(external.clone());
                if !has_ctx {
                    let hook = format_ident!("__plugin_transport_{}", id);
                    inherited.push(syn::parse2::<TraitItem>(quote! {
                        #[doc(hidden)]
                        fn #hook(&self, _: &::#sdk::Ctx<'_,::#sdk::Call>, #(#args),*) -> #output {
                            self.#id(#(#vars),*)
                        }
                    })?);
                    logic = quote! {<__PluginImpl as #name>::#hook(self,&::#sdk::Ctx::from_invocation(__plugin_ctx),#(#vars),*)};
                    outgoing.push(quote!{
                        fn #hook(&self,__plugin_source:&::#sdk::Ctx<'_,::#sdk::Call>,#(#args),*) -> #output {
                            let __plugin_value=::#sdk::__private::serde_json::to_value(#encoded)?;
                            let __plugin_reply=self.request_sync(#external,__plugin_value,Some(__plugin_source))?;
                            Ok(::#sdk::__private::serde_json::from_value(__plugin_reply)?)
                        }
                    });
                }
                outgoing.push(quote! {
                    fn #id(&self,#ctx_arg_wire #(#args),*) -> #output {
                        let __plugin_value=::#sdk::__private::serde_json::to_value(#encoded)?;
                        let __plugin_reply=self.request_sync(#external,__plugin_value,#inherit)?;
                        Ok(::#sdk::__private::serde_json::from_value(__plugin_reply)?)
                    }
                });
                quote! {
                    __plugin_handle.call_with(__plugin_options,move |__plugin_api,__plugin_raw|{
                        __plugin_call.begin()?;
                        let __plugin_ctx=__plugin_raw.with_envelope(&__plugin_call);
                        let __plugin_value=#invoke?;
                        ::#sdk::Result::Ok(::#sdk::__private::serde_json::to_value(__plugin_value)?)
                    })?
                }
            };
            routes.push(quote! {
                #external=>{
                    let #pattern:#types=::#sdk::__private::serde_json::from_value(__plugin_payload)?;
                    #(#borrows)*
                    #host_call
                }
            });
        }
        if let Some(alias) = mixin {
            // A mixin forwards to a client minted from this view, so a caller
            // cannot retain the original provider through a later rebinding.
            let target = if scoped {
                scoped_mixins.push(alias.to_string());
                let private = format_ident!("__plugin_alias_{}", id);
                let check = quote! {
                    ::#sdk::__private::check_mixin::<#marker>(&__plugin_ctx, stringify!(#alias))?;
                };
                clients.push(if sig.asyncness.is_some() {
                    quote! {
                        async fn #private(&self,#(#args),*) -> #output {
                            self.0.invoke_charged_async(#bytes,move |__plugin_api,__plugin_ctx| {
                                match ::#sdk::__private::check_mixin::<#marker>(&__plugin_ctx,stringify!(#alias)) {
                                    Ok(())=> #invoke,
                                    Err(error)=> ::std::boxed::Box::pin(::core::future::ready(Err(error))),
                                }
                            }).await?
                        }
                    }
                } else {
                    quote! {
                        fn #private(&self,#(#args),*) -> #output {
                            self.0.invoke(move |__plugin_api,__plugin_ctx| {
                                #check
                                #invoke
                            })?
                        }
                    }
                });
                private
            } else {
                id.clone()
            };
            let body = if image || sig.asyncness.is_some() {
                quote! {
                    fn #alias(&self,#(#args),*) -> impl ::core::future::Future<Output=#output> + Send {
                        let __plugin_client=self.#accessor();
                        async move { __plugin_client.#target(#(#vars),*).await }
                    }
                }
            } else {
                quote! {fn #alias(&self,#(#args),*) -> #output {self.#accessor().#target(#(#vars),*)}}
            };
            if image {
                image_methods.aliases.push(body);
            } else {
                mixins.push(body);
            }
        }
        methods.push(external.clone());
        if sig.asyncness.take().is_some() {
            host_calls.push(quote! {pub async fn #id(&self,#(#args),*) -> #output {
                self.0.call_async_with(self.1.at_least_bytes(#bytes),move |__plugin_api,__plugin_ctx| #invoke).await?
            }});
            let call = quote! {fn #op<'__call>(&'__call self, __plugin_ctx: ::#sdk::__private::CallContext<'__call>, #(#args),*) -> ::#sdk::__private::ServiceFuture<'__call,#output>};
            signatures.push(quote! {#call;});
            let guard = affinity.then(|| {
                quote! {
                    ::#sdk::affinity::require_binding(
                        &__plugin_ctx, <#marker as ::#sdk::__private::Service>::ID, #external
                    )?;
                }
            });
            implementations.push(quote! {
                #call { ::std::boxed::Box::pin(async move { #guard #logic.await }) }
            });
            let send = if wire {
                quote! {
                    ::#sdk::channel::invoke_dependency(
                        None, &self.0, #bytes, move |__plugin_api,__plugin_ctx| #invoke,
                    ).await
                }
            } else {
                quote! { self.0.invoke_charged_async(#bytes,move |__plugin_api,__plugin_ctx| #invoke).await? }
            };
            clients.push(
                quote! {#(#docs)* pub async fn #id(&self,#(#args),*) -> #output {
                    #send
                }},
            );
            sig.output =
                parse_quote!(-> impl ::core::future::Future<Output=#output> + ::core::marker::Send);
        } else {
            host_calls.push(quote! {pub fn #id(&self,#(#args),*) -> #output {
                self.0.call_with(self.1,move |__plugin_api,__plugin_ctx| #invoke)?
            }});
            let call = quote! {fn #op(&self, __plugin_ctx: ::#sdk::__private::CallContext<'_>, #(#args),*) -> #output};
            signatures.push(quote! {#call;});
            implementations.push(quote! {#call { #logic }});
            clients.push(quote! {#(#docs)* pub fn #id(&self,#(#args),*) -> #output {
                self.0.invoke(move |__plugin_api,__plugin_ctx| #invoke)?
            }});
        }
    }
    if image {
        image_methods.shared_record = shared_record;
        image_methods.affinity = affinity_methods;
        return Ok(image_methods.expand(
            &input,
            &accessor,
            &key,
            &version,
            (&arities, &local_signatures),
            &sdk,
        ));
    }
    input.items.extend(inherited);
    let local_dispatch = (wire && synchronous.is_empty()).then(|| {
        let proxy = if affinity_methods.is_empty() {
            quote! { impl #name for ::#sdk::channel::LocalProxy<#marker> { #(#outgoing)* } }
        } else {
            quote! {
                impl #dispatch for ::#sdk::channel::LocalProxy<#marker> { #(#proxy_dispatch)* }
                impl ::core::convert::From<::#sdk::channel::LocalProxy<#marker>>
                    for ::std::boxed::Box<dyn #dispatch> {
                    fn from(value: ::#sdk::channel::LocalProxy<#marker>) -> Self {
                        ::std::boxed::Box::new(value)
                    }
                }
            }
        };
        quote! {
            #proxy
            impl ::#sdk::channel::LocalService for #marker {
                const AFFINITY_METHODS: &'static [&'static str] = &[#(#affinity_methods),*];
                const SIGNATURES:&'static [(&'static str,&'static str)] =
                    <Self as ::#sdk::channel::WireService>::LOOKUP_SIGNATURES;
                fn call_dependency<'a>(
                    __plugin_ctx:&'a ::#sdk::Ctx<'_,::#sdk::Call>,
                    __plugin_method:&'a str, __plugin_payload: ::#sdk::envelope::Value,
                )->::#sdk::ServiceFuture<'a,::#sdk::Result<::#sdk::envelope::Value>>{
                    <Self as ::#sdk::channel::WireService>::invoke_declared(
                        __plugin_ctx, __plugin_method, __plugin_payload
                    )
                }
                fn call_selected<'a>(
                    __plugin_ctx:&'a ::#sdk::Ctx<'_,::#sdk::Call>,
                    target: ::#sdk::channel::LocalTarget<'a>,
                    __plugin_method:&'a str, __plugin_payload: ::#sdk::envelope::Value,
                )->::#sdk::ServiceFuture<'a,::#sdk::Result<::#sdk::envelope::Value>>{
                    ::std::boxed::Box::pin(async move {
                        use ::#sdk::channel::LocalTarget;
                        let client = match target {
                            LocalTarget::Default => __plugin_ctx.#accessor(),
                            LocalTarget::Named(name) => __plugin_ctx
                                .get_named::<Self>(name)?.ok_or("named service unavailable")?,
                            LocalTarget::At(name, id) =>
                                ::#sdk::routing::RoutingExt::at::<Self>(__plugin_ctx, name, id)?,
                            LocalTarget::Bound(name, binding) =>
                                ::#sdk::affinity::bound_client::<Self>(__plugin_ctx, name, binding)?,
                        };
                        Self::__plugin_dispatch_client(__plugin_ctx, &client, __plugin_method, __plugin_payload).await
                    })
                }
            }
        }
    });
    let adapter = wire.then(|| {
        quote! {
            impl #marker {
                async fn __plugin_dispatch_client(
                    __plugin_ctx:&::#sdk::Ctx<'_,::#sdk::Call>,
                    __plugin_client: &#client<'_>,
                    __plugin_method:&str,
                    __plugin_payload: ::#sdk::envelope::Value,
                ) -> ::#sdk::Result<::#sdk::envelope::Value> {
                    match __plugin_method {
                        #(#local_routes,)*
                        _ => Err("unknown dependency method".into()),
                    }
                }
            }
            impl ::#sdk::channel::WireService for #marker {
                const ARITIES: &'static [(&'static str, u8)] = &[#(#arities),*];
                const SYNC_METHODS: &'static [&'static str] = &[#(#synchronous),*];
                const LOOKUP_SIGNATURES:&'static [(&'static str,&'static str)] = &[#(#local_signatures),*];
                fn invoke_declared<'a>(
                    __plugin_ctx:&'a ::#sdk::Ctx<'_,::#sdk::Call>,
                    __plugin_method:&'a str, __plugin_payload: ::#sdk::envelope::Value,
                )->::#sdk::ServiceFuture<'a,::#sdk::Result<::#sdk::envelope::Value>>{
                    ::std::boxed::Box::pin(async move {
                        let client = __plugin_ctx.#accessor();
                        Self::__plugin_dispatch_client(__plugin_ctx, &client, __plugin_method, __plugin_payload).await
                    })
                }
                fn dispatch<'a>(
                    __plugin_handle:&'a ::#sdk::host::ServiceHandle<Self>,
                    __plugin_method:&'a str,
                    __plugin_payload: ::#sdk::envelope::Value,
                    __plugin_options: ::#sdk::host::CallOptions,
                    __plugin_call: ::#sdk::channel::Invocation,
                )->::#sdk::ServiceFuture<'a,::#sdk::Result<::#sdk::envelope::Value>>{
                    ::std::boxed::Box::pin(async move{
                        match __plugin_method{
                            #(#routes,)*
                            _=>Err("method not in contract".into())
                        }
                    })
                }
            }
        }
    });
    let remote = wire.then(|| {
        quote! {
            impl #name for ::#sdk::channel::Remote<#marker> {
                #(#outgoing)*
            }
        }
    });
    let codec = wire.then(|| quote!{
        const CODEC: Option<fn() -> &'static (dyn ::std::any::Any + Send + Sync)> = Some(|| {
            static VALUE: ::#sdk::channel::ServiceCodec = ::#sdk::channel::ServiceCodec::of::<#marker>();
            &VALUE
        });
    });
    Ok(quote! {
        #input
        #adapter
        #remote
        #local_dispatch
        #[doc(hidden)]
        #vis trait #dispatch: ::core::marker::Send + ::core::marker::Sync + 'static {
            #(#signatures)*
        }
        impl<__PluginImpl: #name + ::core::marker::Send + ::core::marker::Sync + 'static> #dispatch for __PluginImpl {
            #(#implementations)*
        }
        /// Typed entry into an existing host-issued handle. This does not grant new access.
        #vis struct #host<'ctx>(&'ctx ::#sdk::host::ServiceHandle<#marker>, ::#sdk::host::CallOptions);
        impl #host<'_> { #(#host_calls)* }
        #vis struct #marker;
        impl #marker {
            pub fn bind(handle: &::#sdk::host::ServiceHandle<Self>) -> #host<'_> {
                #host(handle,::core::default::Default::default())
            }
            pub fn bind_with(handle: &::#sdk::host::ServiceHandle<Self>,options: ::#sdk::host::CallOptions) -> #host<'_> {
                #host(handle,options)
            }
            pub const KEY: &'static str = #key;
            pub const VERSION: &'static str = #version;
            pub const MINOR: u16 = #minor;
            pub const METHODS: &'static [&'static str] = &[#(#methods),*];
        }
        impl ::#sdk::__private::Service for #marker {
            #slots
            #codec
            const ASYNC_ONLY: bool = #async_only;
            const HAS_ASYNC_METHODS: ::core::option::Option<bool> = ::core::option::Option::Some(#has_async);
            const ID: ::#sdk::__private::ServiceId = ::#sdk::__private::ServiceId {name:#key, major:#major};
            const CONTRACT: ::core::option::Option<(u16, &'static [&'static str])> = ::core::option::Option::Some((#minor, Self::METHODS));
            type Api = dyn #dispatch;
        }
        impl ::#sdk::Contract for #marker {
            const MINOR:u16 = Self::MINOR;
            const METHODS:&'static [&'static str] = Self::METHODS;
            const SCOPED_MIXINS:&'static [&'static str] = &[#(#scoped_mixins),*];
        }
        #vis struct #client<'ctx>(::#sdk::__private::ServiceProxy<'ctx,#marker>);
        impl #client<'_> { #(#clients)* }
        impl ::#sdk::__private::ClientService for #marker {
            type Client<'ctx> = #client<'ctx>;
            fn client(proxy: ::#sdk::__private::ServiceProxy<'_,Self>) -> Self::Client<'_> {
                #client(proxy)
            }
        }
        #vis trait #ext {fn #accessor(&self) -> #client<'_>; #(#mixins)*}
        impl<__Context: ::#sdk::__private::ClientSource> #ext for __Context {
            fn #accessor(&self) -> #client<'_> {
                ::#sdk::__private::ClientSource::service_client::<#marker>(self)
            }
        }
        impl<__PluginImpl: #name + ::core::marker::Send + ::core::marker::Sync + 'static>
            ::core::convert::From<__PluginImpl> for ::std::boxed::Box<dyn #dispatch> {
            fn from(value:__PluginImpl) -> Self { ::std::boxed::Box::new(value) }
        }
    })
}

fn parse_version(version: &LitStr) -> syn::Result<(u16, u16)> {
    let number = |s: &str| s.parse::<u16>().ok().filter(|v| v.to_string() == s);
    let Some((major, minor)) = version
        .value()
        .split_once('.')
        .and_then(|(a, b)| number(a).zip(number(b)))
    else {
        return Err(Error::new(
            version.span(),
            "expected MAJOR.MINOR, each a decimal u16",
        ));
    };
    Ok((major, minor))
}

fn parse_event(args: TokenStream, item: TokenStream, target: Backend) -> TokenStream {
    let Backend { image, sdk, .. } = target;
    let mut topic = None;
    let mut version = None;
    let mut dispatch = None;
    let mut payload = None;
    let mut reply = None;
    let mut asynchronous = None;
    let mut wire = false;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("wire") {
            if wire {
                return Err(meta.error("duplicate wire option"));
            }
            wire = true;
            return Ok(());
        }
        if meta.path.is_ident("asynchronous") {
            if asynchronous.is_some() {
                return Err(meta.error("duplicate asynchronous"));
            }
            asynchronous = Some(meta.value()?.parse::<syn::LitBool>()?);
            return Ok(());
        }
        if meta.path.is_ident("result") {
            if reply.is_some() {
                return Err(meta.error("duplicate result"));
            }
            reply = Some(meta.value()?.parse::<Type>()?);
            return Ok(());
        }
        if meta.path.is_ident("payload") {
            if payload.is_some() {
                return Err(meta.error("duplicate payload"));
            }
            payload = Some(meta.value()?.parse::<Type>()?);
            return Ok(());
        }
        let field = if meta.path.is_ident("topic") {
            &mut topic
        } else if meta.path.is_ident("version") {
            &mut version
        } else if meta.path.is_ident("dispatch") {
            &mut dispatch
        } else {
            return Err(meta.error("expected topic, version, dispatch or payload"));
        };
        if field.is_some() {
            return Err(meta.error("duplicate event attribute"));
        }
        *field = Some(meta.value()?.parse::<LitStr>()?);
        Ok(())
    });
    syn::parse_macro_input!(args with parser);
    let input = syn::parse_macro_input!(item as syn::ItemStruct);
    let name = &input.ident;
    let result = (|| -> syn::Result<Tokens> {
        if !matches!(input.fields, syn::Fields::Unit) || !input.generics.params.is_empty() {
            return Err(Error::new_spanned(
                &input,
                "an event requires a unit struct",
            ));
        }
        let (Some(topic), Some(version), Some(dispatch), Some(payload)) =
            (topic, version, dispatch, payload)
        else {
            return Err(Error::new(
                name.span(),
                "expected topic, version, dispatch and payload",
            ));
        };
        if topic.value().trim().is_empty() {
            return Err(Error::new(topic.span(), "empty event topic"));
        }
        if asynchronous.is_some() && dispatch.value() != "waterfall" {
            return Err(Error::new(
                dispatch.span(),
                "asynchronous is specific to waterfall",
            ));
        }
        let (mode, needs_value) = match dispatch.value().as_str() {
            "emit" => (quote!(Emit), false),
            "parallel" => (quote!(Parallel), false),
            "serial" => (quote!(Serial), true),
            "bail" => (quote!(Bail), true),
            "waterfall" if asynchronous.is_some_and(|a| a.value) => (quote!(AsyncWaterfall), true),
            "waterfall" => (quote!(Waterfall), true),
            _ => return Err(Error::new(dispatch.span(), "unknown dispatch mode")),
        };
        if needs_value != reply.is_some() {
            return Err(Error::new(
                dispatch.span(),
                "result is required only for serial, bail and waterfall",
            ));
        }
        let value = reply.unwrap_or_else(|| parse_quote!(()));
        let charge = match &payload {
            Type::Path(v) if v.path.is_ident("String") => {
                quote! {fn retained_bytes(p:&Self::Payload)->usize{::core::mem::size_of_val(p).saturating_add(p.len())}}
            }
            Type::Path(v) if v.path.segments.last().is_some_and(|s| s.ident == "Vec") => {
                quote! {fn retained_bytes(p:&Self::Payload)->usize{::core::mem::size_of_val(p).saturating_add(::core::mem::size_of_val(p.as_slice()))}}
            }
            _ => quote!(),
        };
        let (major, minor) = parse_version(&version)?;
        if image {
            return Ok(quote! {
                #input
                impl #name {
                    pub const TOPIC:&'static str=#topic;
                    pub const VERSION:&'static str=#version;
                }
                impl ::#sdk::Event for #name {
                    const TOPIC:&'static str=#topic;
                    const VERSION:&'static str=#version;
                    const SIGNATURE:&'static str=stringify!(#payload -> #value);
                    type Mode=::#sdk::events::#mode;
                    type Payload=#payload;
                    type Value=#value;
                }
            });
        }
        let codec=wire.then(||quote!{
            const CODEC: Option<fn() -> &'static (dyn ::std::any::Any + Send + Sync)> = Some(|| {
                static VALUE: ::#sdk::channel::events::EventCodec = ::#sdk::channel::events::EventCodec::of::<#name>();
                &VALUE
            });
        });
        Ok(quote! {
            #input
            impl #name {
                pub const TOPIC:&'static str=#topic;
                pub const VERSION:&'static str=#version;
            }
            impl ::#sdk::Topic for #name {
                #codec
                const ID: ::#sdk::__private::TopicId=::#sdk::__private::TopicId{name:#topic,major:#major};
                const MINOR:u16 = #minor;
                const ASYNC_LISTENER: ::core::option::Option<bool> =
                    ::core::option::Option::Some(<::#sdk::events::#mode as ::#sdk::events::Mode<Self>>::ASYNC);
                const COLLECT_LISTENER_ERRORS:bool=true;
                type Payload=#payload;
                #charge
            }
            impl ::#sdk::Event for #name {
                const SIGNATURE:&'static str=stringify!(#payload -> #value);
                type Mode=::#sdk::events::#mode;
                type Value=#value;
            }
        })
    })();
    result.unwrap_or_else(Error::into_compile_error).into()
}

/// Declare a typed computed property on the current context. The key and
/// version have the same meaning as on an ordinary service declaration.
#[proc_macro_attribute]
pub fn accessor(args: TokenStream, item: TokenStream) -> TokenStream {
    parse_accessor(args, item, Backend::new(false))
}
#[doc(hidden)]
#[proc_macro_attribute]
pub fn image_accessor(args: TokenStream, item: TokenStream) -> TokenStream {
    parse_accessor(args, item, Backend::new(true))
}
fn parse_accessor(args: TokenStream, item: TokenStream, backend: Backend) -> TokenStream {
    let Backend { image, sdk, .. } = backend;
    let mut key = None;
    let mut version = None;
    let mut alias = None;
    let mut value = None;
    let mut writable = false;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("writable") && !writable {
            writable = true;
        } else if meta.path.is_ident("value") && value.is_none() {
            value = Some(meta.value()?.parse::<Type>()?);
        } else if meta.path.is_ident("key") && key.is_none() {
            key = Some(meta.value()?.parse::<LitStr>()?);
        } else if meta.path.is_ident("version") && version.is_none() {
            version = Some(meta.value()?.parse::<LitStr>()?);
        } else if meta.path.is_ident("accessor") && alias.is_none() {
            alias = Some(meta.value()?.parse::<LitStr>()?);
        } else {
            return Err(meta.error("unknown or duplicate property attribute"));
        }
        Ok(())
    });
    syn::parse_macro_input!(args with parser);
    let input = syn::parse_macro_input!(item as syn::ItemStruct);
    let vis = &input.vis;
    let marker = &input.ident;
    let expand = || -> syn::Result<Tokens> {
        if !matches!(input.fields, syn::Fields::Unit)
            || !input.generics.params.is_empty()
            || input.generics.where_clause.is_some()
        {
            return Err(Error::new_spanned(&input, "expected a unit struct"));
        }
        let key = key.ok_or_else(|| Error::new(marker.span(), "missing property key"))?;
        let value =
            value.ok_or_else(|| Error::new(marker.span(), "missing property value type"))?;
        let version =
            version.ok_or_else(|| Error::new(marker.span(), "missing property version"))?;
        let (major, minor) = parse_version(&version)?;
        if key.value().is_empty() || key.value().chars().any(char::is_whitespace) {
            return Err(Error::new(
                key.span(),
                "property key must be nonempty and contain no spaces",
            ));
        }
        if image && key.value().contains(['#', '\0']) {
            return Err(Error::new(
                key.span(),
                "property keys cannot contain '#' or NUL",
            ));
        }
        let access = accessor_name(&key, alias.as_ref())?;
        let ext = format_ident!("{marker}Ext");
        let methods = if writable {
            quote! {&["get","set"]}
        } else {
            quote! {&["get"]}
        };
        let write = writable.then(|| quote! {impl ::#sdk::Writable for #marker {}});
        if image {
            let get_sig = quote!(stringify!(() -> Result<#value>));
            let set_sig = quote!(stringify!(#value -> Result<()>));
            let mut metadata =
                vec![quote!("get", "\0", "0", "\0", #get_sig, "\0", "ordinary", "\0",)];
            if writable {
                metadata.push(quote!("set", "\0", "1", "\0", #set_sig, "\0", "ordinary", "\0",));
            }
            let record = image::contract_record(&key, &version, &metadata);
            let set = writable.then(|| quote! {("set",1),});
            let set_sig = writable.then(|| quote! {("set",#set_sig),});
            return Ok(quote! {
                #input
                #record
                impl #marker {
                    pub const KEY:&'static str=#key;
                    pub const VERSION:&'static str=#version;
                    pub const MINOR:u16=#minor;
                    pub const METHODS:&'static [&'static str]=#methods;
                }
                impl ::#sdk::services::Contract for #marker {
                    const KEY:&'static str=#key;
                    const VERSION:&'static str=#version;
                    const METHODS:&'static [(&'static str,u8)]=&[("get",0),#set];
                    const SIGNATURES:&'static [(&'static str,&'static str)]=&[
                        ("get",#get_sig),#set_sig
                    ];
                    type Implementation=::#sdk::Accessor<#value>;
                    fn erase(value:Self::Implementation)->::std::boxed::Box<dyn ::#sdk::services::Dispatch>{
                        ::std::boxed::Box::new(value)
                    }
                    type Client<'a>=::#sdk::AccessorClient<'a,Self>;
                    fn client(proxy: ::#sdk::services::Client<'_>)->Self::Client<'_>{
                        ::#sdk::AccessorClient::from_proxy(proxy)
                    }
                }
                impl ::#sdk::Property for #marker{
                    type Value=#value;
                    const WRITABLE:bool=#writable;
                }
                #write
                #vis trait #ext {
                    fn #access(&self)->::#sdk::AccessorClient<'_,#marker>;
                }
                impl #ext for ::#sdk::Ctx<'_,::#sdk::Call>{
                    fn #access(&self)->::#sdk::AccessorClient<'_,#marker>{
                        self.service::<#marker>()
                    }
                }
                impl #ext for ::#sdk::Ctx<'_,::#sdk::Setup>{
                    fn #access(&self)->::#sdk::AccessorClient<'_,#marker>{
                        self.service::<#marker>()
                    }
                }
                impl #ext for ::#sdk::Ctx<'_,::#sdk::Cleanup>{
                    fn #access(&self)->::#sdk::AccessorClient<'_,#marker>{
                        self.service::<#marker>()
                    }
                }
            });
        }
        Ok(quote! {
            #input
            impl #marker {
                pub const KEY:&'static str=#key;
                pub const VERSION:&'static str=#version;
                pub const MINOR:u16=#minor;
                pub const METHODS:&'static [&'static str]=#methods;
            }
            impl ::#sdk::__private::Service for #marker {
                const ID: ::#sdk::__private::ServiceId=::#sdk::__private::ServiceId{name:#key,major:#major};
                const CONTRACT:Option<(u16,&'static [&'static str])>=Some((#minor,Self::METHODS));
                type Api=::#sdk::Accessor<#value>;
            }
            impl ::#sdk::__private::ClientService for #marker {
                type Client<'a>=::#sdk::AccessorClient<'a,Self>;
                fn client(proxy: ::#sdk::__private::ServiceProxy<'_,Self>)->Self::Client<'_>{
                    ::#sdk::AccessorClient::from_proxy(proxy)
                }
            }
            impl ::#sdk::Contract for #marker{
                const MINOR:u16=Self::MINOR;
                const METHODS:&'static [&'static str]=Self::METHODS;
            }
            impl ::#sdk::Property for #marker{
                type Value=#value;
                const WRITABLE:bool=#writable;
            }
            #write
            #vis trait #ext{
                fn #access(&self)->::#sdk::AccessorClient<'_,#marker>;
            }
            impl<C: ::#sdk::__private::ClientSource> #ext for C{
                fn #access(&self)->::#sdk::AccessorClient<'_,#marker>{
                    ::#sdk::__private::ClientSource::service_client::<#marker>(self)
                }
            }
        })
    };
    expand().unwrap_or_else(Error::into_compile_error).into()
}
