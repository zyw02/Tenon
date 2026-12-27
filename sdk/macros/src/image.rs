//! The image and resident sides share one parser and wire spelling. The
//! image holds its vtables privately. Only owned values enter the handoff.
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Ident, ItemTrait, LitStr, Path};

/// The host reads these pointer-free records from the approved ELF without
/// running plugin code. An empty method name terminates each record.
pub(super) fn contract_record(
    key: &LitStr,
    version: &LitStr,
    metadata: &[TokenStream],
) -> TokenStream {
    retained(encoding(key, version, metadata))
}

fn encoding(key: &LitStr, version: &LitStr, metadata: &[TokenStream]) -> TokenStream {
    quote!(concat!(#key, "\0", #version, "\0", #(#metadata)* "\0"))
}

// The compiler resolves paths before comparing records. Repeated named
// imports and type aliases must not consume additional contract slots.
pub(super) fn declared_records(services: &[Path], sdk: &Ident) -> TokenStream {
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

#[derive(Default)]
pub(super) struct Methods {
    pub shared_record: bool,
    pub metadata: Vec<TokenStream>,
    pub receive: Vec<TokenStream>,
    pub send: Vec<TokenStream>,
    pub uses_ctx: bool,
    pub aliases: Vec<TokenStream>,
    pub scoped: Vec<String>,
    pub affinity: Vec<LitStr>,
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
            shared_record,
            metadata,
            receive,
            send,
            uses_ctx,
            aliases,
            scoped,
            affinity,
        } = self;
        let bytes = encoding(key, version, metadata);
        let (record, shared) = if *shared_record {
            (
                quote!(),
                quote!(const SHARED_RECORD: &'static str = #bytes;),
            )
        } else {
            (retained(bytes), quote!())
        };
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
                #shared
                const KEY:&'static str=#key;
                const VERSION:&'static str=#version;
                const METHODS:&'static [(&'static str,u8)]=&[#(#arities),*];
                const AFFINITY_METHODS:&'static [&'static str]=&[#(#affinity),*];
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
