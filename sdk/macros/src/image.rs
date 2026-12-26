//! The image and resident sides share one parser and wire spelling. The
//! image holds its vtables privately. Only owned values enter the handoff.
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Ident, ItemTrait, LitStr};

/// The host reads these pointer-free records from the approved ELF without
/// running plugin code. An empty method name terminates each record.
pub(super) fn contract_record(
    item: &Ident,
    key: &LitStr,
    version: &LitStr,
    metadata: &[TokenStream],
) -> TokenStream {
    quote! {
        const _: () = {
            const RECORD: &str = concat!(#key, "\0", #version, "\0", #(#metadata)* "\0");
            #[used]
            #[unsafe(link_section = ".aios.contracts")]
            // Exporting each record keeps it live in a Rust dylib, including
            // a direct rustc build with section GC and multiple codegen units.
            // Name the definition, not the key shared by independent modules.
            #[unsafe(export_name = ::core::concat!(
                "__aios_contract_", ::core::module_path!(), "_", ::core::stringify!(#item),
                "_", ::core::line!(), "_", ::core::column!()
            ))]
            static CONTRACT: [u8; RECORD.len()] = {
                let mut bytes = [0; RECORD.len()];
                bytes.copy_from_slice(RECORD.as_bytes());
                bytes
            };
        };
    }
}

#[derive(Default)]
pub(super) struct Methods {
    pub metadata: Vec<TokenStream>,
    pub receive: Vec<TokenStream>,
    pub send: Vec<TokenStream>,
    pub uses_ctx: bool,
    pub aliases: Vec<TokenStream>,
    pub scoped: Vec<String>,
}
impl Methods {
    pub fn expand(
        &self,
        contract: &ItemTrait,
        accessor: &Ident,
        key: &LitStr,
        version: &LitStr,
        (arities, signatures): (&[TokenStream], &[TokenStream]),
        sdk: &Ident,
    ) -> TokenStream {
        let name = &contract.ident;
        let vis = &contract.vis;
        let marker = format_ident!("{name}Service");
        let entry = format_ident!("__{name}Entry");
        let container = format_ident!("__{name}Implementation");
        let client = format_ident!("{name}Client");
        let ext = format_ident!("{name}Ext");
        let Self {
            metadata,
            receive,
            send,
            uses_ctx,
            aliases,
            scoped,
        } = self;
        let record = contract_record(name, key, version, metadata);
        quote! {
            #contract
            #vis struct #marker;
            #record
            struct #entry<T>(T);
            impl<T: #name + Send + Sync + 'static> ::#sdk::services::Dispatch for #entry<T>{
                fn needs_port(&self) -> bool { #uses_ctx }
                fn invoke<'a>(&'a self, __plugin_ctx:&'a ::#sdk::Ctx<'_,::#sdk::Call>,
                    __plugin_method:&'a str, __plugin_payload: ::#sdk::services::Value)
                    -> ::#sdk::services::Pending<'a>{
                    ::std::boxed::Box::pin(async move{
                        match __plugin_method{
                            #(#receive,)*
                            _=>Err("method not in plugin contract".into())
                        }
                    })
                }
            }
            #[doc(hidden)]
            #vis struct #container(::std::boxed::Box<dyn ::#sdk::services::Dispatch>);
            impl<T:#name + Send + Sync + 'static> ::core::convert::From<T> for #container {
                fn from(value:T)->Self{Self(::std::boxed::Box::new(#entry(value)))}
            }
            impl ::#sdk::services::Contract for #marker{
                const KEY:&'static str=#key;
                const VERSION:&'static str=#version;
                const METHODS:&'static [(&'static str,u8)]=&[#(#arities),*];
                const SIGNATURES:&'static [(&'static str,&'static str)]=&[#(#signatures),*];
                const SCOPED_MIXINS:&'static [&'static str]=&[#(#scoped),*];
                type Implementation=#container;
                fn erase(value:Self::Implementation)->::std::boxed::Box<dyn ::#sdk::services::Dispatch> { value.0 }
                type Client<'a>=#client<'a>;
                fn client(client: ::#sdk::services::Client<'_>)->Self::Client<'_>{#client(client)}
            }
            #vis struct #client<'ctx>(::#sdk::services::Client<'ctx>);
            impl #client<'_>{#(#send)*}
            #vis trait #ext{fn #accessor(&self)->#client<'_>; #(#aliases)*}
            impl #ext for ::#sdk::Ctx<'_,::#sdk::Call>{
                fn #accessor(&self)->#client<'_>{self.service::<#marker>()}
            }
            impl #ext for ::#sdk::Ctx<'_,::#sdk::Setup>{
                fn #accessor(&self)->#client<'_>{self.service::<#marker>()}
            }
            impl #ext for ::#sdk::Ctx<'_,::#sdk::Cleanup>{
                fn #accessor(&self)->#client<'_>{self.service::<#marker>()}
            }
        }
    }
}
