//! Lower an inherent impl to the same service trait used by both backends.
//! Keep both definitions in the author's scope so relative paths stay valid.
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::BTreeSet;
use syn::{
    Attribute, Error, FnArg, Ident, ImplItem, ItemImpl, Pat, ReturnType, Type, Visibility,
    parse_quote,
    visit_mut::{self, VisitMut},
};

fn unconditional(attrs: &[Attribute]) -> syn::Result<()> {
    if let Some(attr) = attrs
        .iter()
        .find(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
    {
        return Err(Error::new_spanned(
            attr,
            "service methods must not vary with build features",
        ));
    }
    Ok(())
}

// The generated client cannot resolve Self as the provider. Local callbacks
// and trait objects are fine. Only the wire/image backend requires codecs.
#[derive(Default)]
struct SignatureCheck {
    error: Option<Error>,
    result: bool,
}
impl VisitMut for SignatureCheck {
    fn visit_type_mut(&mut self, ty: &mut Type) {
        if self.error.is_some() {
            return;
        }
        match ty {
            // A borrowed callback argument is not a borrowed service result.
            Type::BareFn(_) | Type::TraitObject(_) => {
                let result = std::mem::take(&mut self.result);
                visit_mut::visit_type_mut(self, ty);
                self.result = result;
            }
            Type::Ptr(_) | Type::ImplTrait(_) => {
                self.error = Some(Error::new_spanned(
                    ty,
                    "expected a concrete safe service type",
                ));
            }
            Type::Path(path) if path.path.segments[0].ident == "Self" => {
                self.error = Some(Error::new_spanned(ty, "use a concrete service data type"));
            }
            Type::Reference(_) if self.result => {
                self.error = Some(Error::new_spanned(ty, "service results must be owned"));
            }
            Type::Reference(r) if r.mutability.is_some() => {
                self.error = Some(Error::new_spanned(
                    ty,
                    "service data cannot be borrowed mutably",
                ));
            }
            _ => visit_mut::visit_type_mut(self, ty),
        }
    }
}

pub(super) fn expand(mut block: ItemImpl, attribute: TokenStream) -> syn::Result<TokenStream> {
    let Type::Path(path) = block.self_ty.as_ref() else {
        return Err(Error::new_spanned(
            &block.self_ty,
            "expected a service type name",
        ));
    };
    let Some(name) = path.path.get_ident().filter(|_| path.qself.is_none()) else {
        return Err(Error::new_spanned(
            path,
            "expected a local service type name",
        ));
    };
    if block.trait_.is_some()
        || block.unsafety.is_some()
        || block.defaultness.is_some()
        || !block.generics.params.is_empty()
        || block.generics.where_clause.is_some()
    {
        return Err(Error::new_spanned(
            &block,
            "expected a non-generic inherent impl",
        ));
    }
    unconditional(&block.attrs)?;
    let api = format_ident!("__{name}Api");
    let marker = format_ident!("{name}Service");
    let mut methods = Vec::new();
    let mut forwards = Vec::new();
    let mut names = BTreeSet::new();
    for item in &mut block.items {
        let ImplItem::Fn(f) = item else { continue };
        let mut metadata = Vec::new();
        f.attrs.retain(|a| {
            if a.path().is_ident("method") {
                metadata.push(a.clone());
                false
            } else {
                true
            }
        });
        if metadata.len() == 1 && metadata[0].parse_args::<Ident>().is_ok_and(|i| i == "skip") {
            continue;
        }
        if !matches!(f.vis, Visibility::Public(_)) || f.sig.receiver().is_none() {
            if let Some(attr) = metadata.first() {
                return Err(Error::new_spanned(
                    attr,
                    "only public instance methods can be exported",
                ));
            }
            continue;
        }
        unconditional(&f.attrs)?;
        let mut sig = f.sig.clone();
        if !matches!(sig.receiver(), Some(r) if r.reference.is_some() && r.mutability.is_none() && r.colon_token.is_none())
            || sig.unsafety.is_some()
            || sig.abi.is_some()
            || sig.variadic.is_some()
            || sig.constness.is_some()
            || !sig.generics.params.is_empty()
            || sig.generics.where_clause.is_some()
        {
            return Err(Error::new_spanned(
                sig,
                "expected a safe non-generic service method with &self, or #[method(skip)]",
            ));
        }
        let id = &sig.ident;
        if !names.insert(id.clone()) {
            return Err(Error::new_spanned(id, "duplicate service method"));
        }
        let mut arguments = Vec::new();
        let mut check = SignatureCheck::default();
        for (index, arg) in sig.inputs.iter_mut().enumerate() {
            let param = match arg {
                FnArg::Receiver(receiver) => {
                    unconditional(&receiver.attrs)?;
                    continue;
                }
                FnArg::Typed(param) => param,
            };
            unconditional(&param.attrs)?;
            check.visit_type_mut(&mut param.ty);
            if matches!(*param.pat, Pat::Wild(_)) {
                let arg = format_ident!("__sdk_arg_{index}");
                *param.pat = parse_quote!(#arg);
            }
            let Pat::Ident(binding) = param.pat.as_mut() else {
                return Err(Error::new_spanned(
                    param,
                    "expected a named service argument",
                ));
            };
            binding.mutability = None;
            let var = &binding.ident;
            // An async dispatch owns its input across suspension. Borrow the
            // decoded storage only inside the provider's forwarding future.
            if sig.asyncness.is_some()
                && let Type::Reference(r) = param.ty.as_ref()
                && r.mutability.is_none()
                && r.lifetime.is_none()
            {
                let owned: Option<Type> = match r.elem.as_ref() {
                    Type::Path(path) if path.path.is_ident("str") => Some(parse_quote!(String)),
                    Type::Slice(slice) => {
                        let element = &slice.elem;
                        Some(parse_quote!(Vec<#element>))
                    }
                    _ => None,
                };
                if let Some(ty) = owned {
                    *param.ty = ty;
                    arguments.push(quote!(&#var));
                    continue;
                }
            }
            arguments.push(quote!(#var));
        }
        let wait = sig.asyncness.is_some().then(|| quote!(.await));
        let call = quote!(#name::#id(self #(, #arguments)*)#wait);
        let mut output: Type = match sig.output {
            ReturnType::Default => parse_quote!(()),
            ReturnType::Type(_, ref ty) => (**ty).clone(),
        };
        check.result = true;
        check.visit_type_mut(&mut output);
        if let Some(error) = check.error {
            return Err(error);
        }
        let body = if matches!(&output, Type::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Result"))
        {
            call
        } else {
            sig.output = parse_quote!(-> Result<#output>);
            quote!(::core::result::Result::Ok(#call))
        };
        let docs = f.attrs.iter().filter(|a| a.path().is_ident("doc"));
        methods.push(quote!(#(#docs)* #(#metadata)* #sig;));
        forwards.push(quote!(#sig { #body }));
    }
    if methods.is_empty() {
        return Err(Error::new_spanned(
            name,
            "expected a public service method with &self",
        ));
    }
    let aliases = ["Service", "Client", "Ext"].map(|suffix| {
        let generated = format_ident!("{api}{suffix}");
        let public = format_ident!("{name}{suffix}");
        quote!(#[allow(unused_imports)] pub use self::#generated as #public;)
    });
    Ok(quote! {
        #block
        #attribute
        #[doc(hidden)]
        pub trait #api { #(#methods)* }
        impl #api for #name { #(#forwards)* }
        #(#aliases)*
        impl ::plugin_sdk::__Provided for #name { type Service = #marker; }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::Kind;

    #[test]
    fn only_public_instance_methods_reach_the_existing_generator() {
        let output = Kind::Service
            .expand(
                quote!("store.catalog", rename_all = "camelCase", wire),
                quote! {
                    impl Catalog {
                        pub fn new() -> Self { Self }
                        fn internal(&self) {}
                        pub(super) fn restricted(&self) {}
                        pub(crate) fn shared(&self) {}
                        #[method(skip)]
                        pub fn local(&mut self) {}
                        #[method(name = "read", mixin = "lookup")]
                        pub async fn get_item(&self, ctx: &Ctx<'_, Call>, id: u64) -> super::Item {
                            self.lookup(ctx, id).await
                        }
                        pub fn revision(&self) -> Result<u64> { Ok(2) }
                        pub fn clear(&self) {}
                    }
                },
            )
            .unwrap();
        let syntax = syn::parse2::<syn::File>(output.clone()).unwrap();
        let original = &syntax.items[0];
        assert!(!quote!(#original).to_string().contains("method"));
        let contract = &syntax.items[1];
        let expected = quote! {
            #[::plugin_sdk::__service(key = "store.catalog", version = "1.0", rename_all = "camelCase", wire)]
            #[doc(hidden)]
            pub trait __CatalogApi {
                #[method(name = "read", mixin = "lookup")]
                async fn get_item(&self, ctx: &Ctx<'_, Call>, id: u64) -> Result<super::Item>;
                fn revision(&self) -> Result<u64>;
                fn clear(&self) -> Result<()>;
            }
        };
        assert_eq!(quote!(#contract).to_string(), expected.to_string());
        let code = output.to_string();
        for tokens in [
            quote!(::core::result::Result::Ok(
                Catalog::get_item(self, ctx, id).await
            )),
            quote!(
                fn revision(&self) -> Result<u64> {
                    Catalog::revision(self)
                }
            ),
            quote!(::core::result::Result::Ok(Catalog::clear(self))),
            quote!(impl ::plugin_sdk::__Provided for Catalog { type Service = CatalogService; }),
        ] {
            assert!(code.contains(&tokens.to_string()), "{tokens}");
        }
    }

    #[test]
    fn local_callbacks_and_objects_keep_their_rust_types() {
        let output = Kind::Service.expand(quote!("catalog"),quote! {
            impl Catalog {
                pub async fn read(&self, _: &Ctx<'_, Call>, arg: Arc<dyn Store + Send + Sync>,
                    map: Arc<dyn Fn(u64) -> u64 + Send + Sync>, f: fn(u64) -> u64) {}
            }
        }).unwrap().to_string();
        assert!(
            output
                .contains(&quote!(Catalog::read(self, __sdk_arg_1, arg, map, f).await).to_string())
        );
    }

    #[test]
    fn invalid_exports_fail_at_the_declaration() {
        for item in [
            quote!(impl Other for Catalog { pub fn read(&self) {} }),
            quote!(
                impl<T> Catalog {
                    pub fn read(&self) {}
                }
            ),
            quote!(impl Catalog { fn internal(&self) {} }),
            quote!(impl Catalog { pub unsafe fn read(&self) {} }),
            quote!(impl Catalog { pub fn read(&mut self) {} }),
            quote!(impl Catalog { pub fn read<T>(&self, arg: T) {} }),
            quote!(impl Catalog { pub fn read(&self) -> &str { "" } }),
            quote!(impl Catalog { pub fn read(&self, arg: *const str) {} }),
            quote!(impl Catalog { pub fn read(&self) -> Result<&str> { Ok("") } }),
            quote!(impl Catalog { pub fn read(&self) {} pub fn read(&self) {} }),
            quote!(impl Catalog { #[cfg(test)] pub fn read(&self) {} }),
            quote!(impl Catalog { pub fn read(&self, #[cfg(test)] arg: u8) {} }),
            quote!(impl Catalog { #[cfg_attr(test, method(skip))] pub fn read(&self) {} }),
        ] {
            assert!(
                Kind::Service
                    .expand(quote!("catalog"), item.clone())
                    .is_err(),
                "{item}"
            );
        }
    }
}
