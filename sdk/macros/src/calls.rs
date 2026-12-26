//! Lower direct image SDK calls before collecting the static manifest.
//! Keep the registration, lifetime and dispatch checks in the existing SDK.
use crate::plugin::check_binding;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::BTreeSet;
use syn::{
    Block, Expr, ExprClosure, ExprMethodCall, GenericArgument, Ident, Item, Pat, ReturnType, Stmt,
    Type, UseTree, parse_quote,
    visit_mut::{self, VisitMut},
};

pub(super) fn expand(
    block: &mut syn::Block,
    arguments: impl IntoIterator<Item = (Ident, Binding)>,
    owner: Option<&Type>,
    inferred: &mut Vec<TokenStream>,
) {
    let bindings: Vec<_> = arguments.into_iter().collect();
    if !bindings.iter().any(|(_, kind)| *kind != Binding::Other) {
        return;
    }
    let start = inferred.len();
    let mut calls = Calls {
        bindings,
        inferred,
        names: ContractNames::default(),
    };
    calls.visit_block_mut(block);
    if let Some(ty) = owner
        && calls.names.0.iter().any(|name| name == "Self")
    {
        // Resolve the impl type outside the method's local imports. One of
        // them may shadow the name of the type that Self refers to.
        let body = inferred.split_off(start);
        inferred.push(quote! {
            let __sdk_manifest = {
                #[allow(dead_code)]
                type __SdkSelf = #ty;
                #(#body)*
                __sdk_manifest
            };
        });
    }
}

pub(super) fn conditional(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.path().is_ident("cfg") || a.path().is_ident("cfg_attr"))
}

// Keep generated statements under the source item's cfg, evaluated by
// rustc for this plugin (not by the compiler running the proc macro).
pub(super) fn guard(inferred: &mut Vec<TokenStream>, start: usize, attrs: &[syn::Attribute]) {
    if start == inferred.len() {
        return;
    }
    for attr in attrs {
        if attr.path().is_ident("cfg") {
            for statement in &mut inferred[start..] {
                *statement = quote!(#attr #statement);
            }
        } else if attr.path().is_ident("cfg_attr") {
            // Arbitrary cfg_attr may expand to non-statement attributes.
            // These sites continue to require an explicit declaration.
            inferred.truncate(start);
            return;
        }
    }
}

// syn stores attributes on each expression variant. Even an outer return,
// match or loop can disable calls several blocks below it.
fn attributes(expr: &Expr) -> &[syn::Attribute] {
    macro_rules! attrs {
        ($($kind:ident),*) => {
            match expr {
                $(Expr::$kind(node) => &node.attrs,)*
                _ => &[],
            }
        };
    }
    attrs!(
        Array, Assign, Async, Await, Binary, Block, Break, Call, Cast, Closure, Const, Field,
        ForLoop, Group, If, Index, Let, Loop, Match, MethodCall, Paren, Range, RawAddr, Reference,
        Repeat, Return, Struct, Try, TryBlock, Tuple, Unary, Unsafe, While, Yield
    )
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Binding {
    Root,
    View,
    Other,
    Conditional,
}

struct Calls<'a> {
    bindings: Vec<(Ident, Binding)>,
    inferred: &'a mut Vec<TokenStream>,
    names: ContractNames,
}

impl Calls<'_> {
    fn receiver(&self, expr: &Expr) -> Binding {
        match expr {
            Expr::Path(p) => self
                .bindings
                .iter()
                .rev()
                .find(|(name, _)| p.path.is_ident(name))
                .map_or(Binding::Other, |(_, kind)| *kind),
            Expr::MethodCall(c) => match c.method.to_string().as_str() {
                // Extension and interception preserve the service owner. An
                // isolated binding must never become a public export.
                "extend" | "intercept" => self.receiver(&c.receiver),
                "with_receiver" | "with_timeout" | "isolate" | "filter" | "with_payload_bytes" => {
                    match self.receiver(&c.receiver) {
                        Binding::Root | Binding::View => Binding::View,
                        other => other,
                    }
                }
                _ => Binding::Other,
            },
            Expr::Paren(p) => self.receiver(&p.expr),
            Expr::Reference(r) => self.receiver(&r.expr),
            Expr::Unary(u) if matches!(u.op, syn::UnOp::Deref(_)) => self.receiver(&u.expr),
            _ => Binding::Other,
        }
    }

    fn bind(&mut self, pat: &mut Pat, binding: Binding) {
        match pat {
            Pat::Ident(p) if p.subpat.is_none() => self.bindings.push((p.ident.clone(), binding)),
            Pat::Type(p) => self.bind(&mut p.pat, binding),
            Pat::Paren(p) => self.bind(&mut p.pat, binding),
            // Destructured values shadow older names without inheriting the
            // receiver identity of the value being destructured.
            _ => self.visit_pat_mut(pat),
        }
    }

    fn closure(&mut self, c: &mut ExprClosure, takes_ctx: bool) {
        let saved = self.bindings.len();
        for (index, p) in c.inputs.iter_mut().enumerate() {
            self.bind(
                p,
                if index == 0 && takes_ctx {
                    Binding::View
                } else {
                    Binding::Other
                },
            );
        }
        self.visit_expr_mut(&mut c.body);
        self.bindings.truncate(saved);
    }

    fn declare(&mut self, call: &ExprMethodCall, root: bool) {
        let Some(contract) = call.turbofish.as_ref().and_then(|g| {
            g.args.iter().find_map(|a| match a {
                GenericArgument::Type(Type::Path(p)) => Some(p),
                _ => None,
            })
        }) else {
            return;
        };
        let mut contract = contract.clone();
        let mut needed = ContractNames::default();
        needed.visit_type_path_mut(&mut contract);
        let named_provider = |name: &syn::ExprLit| {
            let argument = if let syn::Lit::Str(alias) = &name.lit
                && let Err(error) = check_binding(alias)
            {
                error.into_compile_error()
            } else {
                quote!(::core::option::Option::Some(#name))
            };
            quote!(.infer_provider::<#contract>(#argument))
        };
        let declaration = match call.method.to_string().as_str() {
            "on"
            | "once"
            | "on_global"
            | "on_with_options"
            | "on_with_ctx"
            | "once_with_ctx"
            | "on_with_ctx_options"
            | "subscribe" => quote!(.infer_listener::<#contract>()),
            // Asking for a callback snapshot via events().dispatch() must
            // not grant the caller permission to invoke those callbacks.
            "emit" | "serial" | "bail" | "parallel" | "waterfall" | "waterfall_async"
            | "publish" => quote!(.infer_emitter::<#contract>()),
            "provide"
            | "provide_checked"
            | "provide_with_handle"
            | "reserve_service"
            | "accessor"
            | "accessor_with_handle"
                if root =>
            {
                quote!(.infer_provider::<#contract>(::core::option::Option::None))
            }
            "provide_named" | "provide_named_with_handle" if root => {
                let Some(Expr::Lit(name)) = call.args.first() else {
                    return;
                };
                named_provider(name)
            }
            "provide_factory" if root => match call.args.first() {
                Some(Expr::Path(n)) if n.path.is_ident("None") => {
                    quote!(.infer_provider::<#contract>(::core::option::Option::None))
                }
                Some(Expr::Call(c))
                    if matches!(&*c.func, Expr::Path(p) if p.path.is_ident("Some"))
                        && let Some(Expr::Lit(name)) = c.args.first() =>
                {
                    named_provider(name)
                }
                _ => return,
            },
            _ => return,
        };
        self.names.0.append(&mut needed.0);
        self.inferred
            .push(quote!(let __sdk_manifest = __sdk_manifest #declaration;));
    }
}

impl VisitMut for Calls<'_> {
    fn visit_item_mut(&mut self, _: &mut Item) {}
    fn visit_pat_ident_mut(&mut self, pat: &mut syn::PatIdent) {
        self.bindings.push((pat.ident.clone(), Binding::Other));
        visit_mut::visit_pat_ident_mut(self, pat);
    }
    fn visit_arm_mut(&mut self, arm: &mut syn::Arm) {
        let saved = self.bindings.len();
        let start = self.inferred.len();
        visit_mut::visit_arm_mut(self, arm);
        guard(self.inferred, start, &arm.attrs);
        self.bindings.truncate(saved);
    }
    fn visit_field_value_mut(&mut self, field: &mut syn::FieldValue) {
        let start = self.inferred.len();
        visit_mut::visit_field_value_mut(self, field);
        guard(self.inferred, start, &field.attrs);
    }
    fn visit_expr_for_loop_mut(&mut self, expr: &mut syn::ExprForLoop) {
        self.visit_expr_mut(&mut expr.expr);
        let saved = self.bindings.len();
        self.visit_pat_mut(&mut expr.pat);
        self.visit_block_mut(&mut expr.body);
        self.bindings.truncate(saved);
    }
    fn visit_expr_let_mut(&mut self, expr: &mut syn::ExprLet) {
        // The new names are visible to subsequent let-chain conditions.
        self.visit_expr_mut(&mut expr.expr);
        self.visit_pat_mut(&mut expr.pat);
    }
    fn visit_expr_if_mut(&mut self, expr: &mut syn::ExprIf) {
        let saved = self.bindings.len();
        self.visit_expr_mut(&mut expr.cond);
        self.visit_block_mut(&mut expr.then_branch);
        self.bindings.truncate(saved);
        if let Some((_, other)) = &mut expr.else_branch {
            self.visit_expr_mut(other);
        }
    }
    fn visit_expr_while_mut(&mut self, expr: &mut syn::ExprWhile) {
        let saved = self.bindings.len();
        visit_mut::visit_expr_while_mut(self, expr);
        self.bindings.truncate(saved);
    }
    fn visit_block_mut(&mut self, block: &mut syn::Block) {
        let saved = self.bindings.len();
        let start = self.inferred.len();
        let outer = std::mem::take(&mut self.names);
        for statement in &mut block.stmts {
            if let Stmt::Local(local) = statement {
                let start = self.inferred.len();
                // The initializer still sees the previous binding.
                let kind = if let Some(init) = &mut local.init {
                    self.visit_local_init_mut(init);
                    self.receiver(&init.expr)
                } else {
                    Binding::Other
                };
                let before = self.bindings.len();
                self.bind(&mut local.pat, kind);
                if conditional(&local.attrs) {
                    // The proc macro cannot evaluate the plugin's cfg. Never
                    // choose between two different receivers by source order.
                    let (outer, inner) = self.bindings.split_at_mut(before);
                    for (name, kind) in inner {
                        if let Some((_, previous)) = outer.iter().rev().find(|(id, _)| id == &*name)
                            && *previous != *kind
                        {
                            *kind = Binding::Conditional;
                        }
                    }
                }
                guard(self.inferred, start, &local.attrs);
            } else {
                self.visit_stmt_mut(statement);
            }
        }
        self.bindings.truncate(saved);
        let names = std::mem::replace(&mut self.names, outer);
        if self.inferred.len() > start {
            let aliases = names.resolve(block, &mut self.names);
            if !aliases.is_empty() {
                let inner = self.inferred.split_off(start);
                self.inferred.push(quote! {
                    let __sdk_manifest = {
                        #(#[allow(unused_imports, dead_code)] #aliases)*
                        #(#inner)*
                        __sdk_manifest
                    };
                });
            }
        }
    }
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        let start = self.inferred.len();
        visit_mut::visit_expr_mut(self, expr);
        guard(self.inferred, start, attributes(expr));
    }
    fn visit_expr_closure_mut(&mut self, closure: &mut ExprClosure) {
        self.closure(closure, false);
    }
    fn visit_expr_method_call_mut(&mut self, call: &mut ExprMethodCall) {
        let kind = self.receiver(&call.receiver);
        if kind == Binding::Conditional {
            let error = syn::Error::new_spanned(
                &call.receiver,
                "a conditional binding shadows a plugin context or changes its scope; use a distinct name or put the binding and its calls together in a #[cfg(...)] block",
            ).into_compile_error();
            self.inferred.push(error);
            return;
        }
        if kind == Binding::Other {
            return visit_mut::visit_expr_method_call_mut(self, call);
        }
        self.visit_expr_mut(&mut call.receiver);
        lower(call);
        self.declare(call, kind == Binding::Root);
        let takes_ctx = matches!(
            call.method.to_string().as_str(),
            "on_with_ctx"
                | "once_with_ctx"
                | "on_with_ctx_options"
                | "inject"
                | "plugin"
                | "inject_configured"
                | "plugin_configured"
                | "inject_async"
                | "plugin_async"
                | "inject_configured_async"
                | "plugin_configured_async"
        );
        let count = call.args.len();
        for (i, arg) in call.args.iter_mut().enumerate() {
            if i + 1 == count
                && let Expr::Closure(c) = arg
            {
                self.closure(c, takes_ctx);
            } else {
                self.visit_expr_mut(arg);
            }
        }
    }
}

// The manifest is a separate function. Only bring in names needed by
// inferred contracts, since other aliases may depend on block-local items.
#[derive(Default)]
struct ContractNames(BTreeSet<Ident>);

impl VisitMut for ContractNames {
    fn visit_path_mut(&mut self, path: &mut syn::Path) {
        if path.leading_colon.is_none() {
            self.0.insert(path.segments[0].ident.clone());
            if path.segments[0].ident == "Self" {
                path.segments[0].ident = parse_quote!(__SdkSelf);
            }
        }
        visit_mut::visit_path_mut(self, path);
    }
}

impl ContractNames {
    fn resolve(mut self, block: &Block, outer: &mut Self) -> Vec<Item> {
        let mut aliases = Vec::new();
        let mut bound = BTreeSet::new();
        // Items are visible throughout the block. An alias can depend on
        // imports or other aliases declared either before or after it.
        loop {
            let before = self.0.len();
            aliases.clear();
            for stmt in &block.stmts {
                match stmt {
                    Stmt::Item(Item::Type(alias)) if self.0.contains(&alias.ident) => {
                        let mut alias = alias.clone();
                        self.visit_item_type_mut(&mut alias);
                        if !conditional(&alias.attrs) {
                            bound.insert(alias.ident.clone());
                        }
                        aliases.push(Item::Type(alias));
                    }
                    Stmt::Item(Item::Use(import)) => {
                        let mut import = import.clone();
                        let mut names = BTreeSet::new();
                        if self.select(&mut import.tree, None, &mut names, block) {
                            if !conditional(&import.attrs) {
                                bound.append(&mut names);
                            }
                            aliases.push(Item::Use(import));
                        }
                    }
                    _ => {}
                }
            }
            if self.0.len() == before {
                break;
            }
        }
        // A conditional declaration might fall back to the enclosing scope.
        outer.0.extend(self.0.difference(&bound).cloned());
        aliases
    }

    fn select(
        &mut self,
        tree: &mut UseTree,
        parent: Option<&Ident>,
        bound: &mut BTreeSet<Ident>,
        block: &Block,
    ) -> bool {
        let name = match tree {
            UseTree::Path(p) => {
                // An enum defined inside the function cannot supply an
                // imported contract, even through a wildcard import.
                if parent.is_none() && block.stmts.iter().any(|s|
                    matches!(s, Stmt::Item(Item::Enum(e)) if e.ident == p.ident && !conditional(&e.attrs))
                ) {
                    return false;
                }
                let keep = self.select(&mut p.tree, Some(&p.ident), bound, block);
                if keep && parent.is_none() {
                    self.0.insert(p.ident.clone());
                }
                return keep;
            }
            UseTree::Group(g) => {
                g.items = std::mem::take(&mut g.items)
                    .into_iter()
                    .filter_map(|mut item| {
                        self.select(&mut item, parent, bound, block).then_some(item)
                    })
                    .collect();
                return !g.items.is_empty();
            }
            // Only rustc can determine what an external glob introduces.
            UseTree::Glob(_) => return true,
            UseTree::Name(n) if n.ident == "self" => parent.unwrap_or(&n.ident),
            UseTree::Name(n) => &n.ident,
            UseTree::Rename(r) => {
                if parent.is_none() && self.0.contains(&r.rename) {
                    self.0.insert(r.ident.clone());
                }
                &r.rename
            }
        };
        if self.0.contains(name) {
            bound.insert(name.clone());
            true
        } else {
            false
        }
    }
}

// The public form puts options after the callback, as in Cordis. Keep the
// SDK's explicit options-first form usable for an inline callback as well.
fn callback_last(call: &mut ExprMethodCall) -> bool {
    if call.args.len() == 2 && !matches!(call.args.last(), Some(Expr::Closure(_))) {
        let mut args = call.args.iter_mut();
        let first = args.next().unwrap();
        let second = args.next().unwrap();
        std::mem::swap(first, second);
        true
    } else {
        false
    }
}

fn listener(call: &mut ExprMethodCall) {
    let once = call.method == "once";
    callback_last(call);
    let options = call.args.len() == 2;
    let mut context = false;
    if let Some(Expr::Closure(handler)) = call.args.last_mut() {
        match handler.inputs.len() {
            0 => handler.inputs.push(parse_quote!(_)),
            2 => context = true,
            _ => {}
        }
    }
    if options && once {
        let opts = &mut call.args[0];
        *opts = parse_quote!(::plugin_sdk::EventOptions {
            once: true, ..::core::convert::Into::into(#opts)
        });
    }
    call.method = match (options, context, once) {
        (true, true, _) => parse_quote!(on_with_ctx_options),
        (true, false, _) => parse_quote!(on_with_options),
        (false, true, true) => parse_quote!(once_with_ctx),
        (false, true, false) => parse_quote!(on_with_ctx),
        _ => return,
    };
}

fn mount(call: &mut ExprMethodCall) {
    let arity = call.args.len();
    if arity == 0 || arity > 2 {
        return;
    }
    if callback_last(call) {
        let config = &mut call.args[0];
        *config = parse_quote!(::plugin_sdk::PluginConfig::new(#config));
    }
    // A plugin may ignore its configuration or both callback arguments.
    if let Some(Expr::Closure(handler)) = call.args.last_mut() {
        while handler.inputs.len() < arity {
            handler.inputs.push(parse_quote!(_));
        }
    }
    if arity == 1 {
        return;
    }
    if call.method == "inject"
        && let Some(g) = &mut call.turbofish
        && g.args.len() == 1
    {
        g.args.push(parse_quote!(_));
    }
    call.method = format_ident!("{}_configured", call.method);
}

fn lower(call: &mut ExprMethodCall) {
    let method = call.method.to_string();
    match method.as_str() {
        "on" | "once" => listener(call),
        "plugin" | "inject" => mount(call),
        "provide" => {
            match call.args.len() {
                0 => call.method = parse_quote!(reserve_service),
                2 => call.method = parse_quote!(provide_checked),
                _ => {}
            }
            return;
        }
        "effect" => {
            callback_last(call);
        }
        "defer" => {
            if let Some(Expr::Closure(c)) = call.args.last_mut()
                && c.inputs.is_empty()
            {
                c.inputs.push(parse_quote!(_));
            }
        }
        "on_global"
        | "on_with_options"
        | "on_with_ctx"
        | "once_with_ctx"
        | "on_with_ctx_options"
        | "inject_configured"
        | "plugin_configured"
        | "inject_async"
        | "plugin_async"
        | "inject_configured_async"
        | "plugin_configured_async"
        | "defer_async"
        | "waterfall"
        | "waterfall_async" => {}
        _ => return,
    }
    let Some(Expr::Closure(c)) = call.args.last_mut() else {
        return;
    };
    if c.asyncness.take().is_some() {
        let body = &c.body;
        // An explicit async return type describes the future's output,
        // not the boxed future returned by the generated closure.
        c.body = match std::mem::replace(&mut c.output, ReturnType::Default) {
            ReturnType::Default => parse_quote!(async move { #body }),
            ReturnType::Type(_, ty) => parse_quote!(async move {
                let result: #ty = #body;
                result
            }),
        };
    }
    let Some(tail) = async_tail(&mut c.body) else {
        return;
    };
    if method == "effect" {
        // effect_async accepts a concrete Future and owns its cancellation.
        if call.args.len() == 1 {
            call.args.insert(0, parse_quote!("effect"));
        }
        call.method = parse_quote!(effect_async);
        return;
    }
    *tail = parse_quote!(::std::boxed::Box::pin(#tail));
    if matches!(
        method.as_str(),
        "inject" | "plugin" | "inject_configured" | "plugin_configured" | "waterfall" | "defer"
    ) {
        call.method = format_ident!("{}_async", call.method);
    }
}

fn async_tail(expr: &mut Expr) -> Option<&mut Expr> {
    match expr {
        Expr::Async(_) => Some(expr),
        Expr::Block(b) => match b.block.stmts.last_mut()? {
            Stmt::Expr(tail, None) => async_tail(tail),
            _ => None,
        },
        _ => None,
    }
}
