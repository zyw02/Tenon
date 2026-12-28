//! Lower direct image SDK calls before collecting the static manifest.
//! Keep the registration, lifetime and dispatch checks in the existing SDK.
use crate::plugin::{Target, check_binding};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::BTreeSet;
use syn::{
    Block, Expr, ExprClosure, ExprMethodCall, GenericArgument, Ident, Item, Pat, ReturnType, Stmt,
    Type, UseTree, parse_quote, parse_quote_spanned,
    spanned::Spanned,
    visit_mut::{self, VisitMut},
};

pub(super) fn expand(
    block: &mut syn::Block,
    arguments: impl IntoIterator<Item = (Ident, Binding)>,
    owner: Option<&Type>,
    inferred: &mut Vec<TokenStream>,
    target: Target,
) {
    let bindings: Vec<_> = arguments.into_iter().collect();
    if !bindings.iter().any(|(_, kind)| *kind != Binding::Other) {
        return;
    }
    let start = inferred.len();
    let mut calls = Calls {
        target,
        named_mount: false,
        bindings,
        values: Vec::new(),
        scopes: Vec::new(),
        scope_start: 0,
        inferred,
        names: ContractNames::default(),
    };
    calls.visit_block_mut(block);
    if calls.named_mount {
        block.stmts.insert(
            0,
            parse_quote!(
                #[allow(unused_imports)]
                use ::plugin_sdk::__callback::{CallMount as _, SetupMount as _};
            ),
        );
    }
    if let Some(ty) = owner
        && calls.names.idents.iter().any(|name| name == "Self")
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
    Isolated(usize),
    View,
    Events,
    Other,
    Conditional,
}

struct Calls<'a> {
    target: Target,
    named_mount: bool,
    bindings: Vec<(Ident, Binding)>,
    // Index by binding, not spelling. A shadowing pattern hides the value
    // even when its own type is unknown.
    values: Vec<(usize, syn::TypePath)>,
    scopes: Vec<(Binding, syn::TypePath)>,
    scope_start: usize,
    inferred: &'a mut Vec<TokenStream>,
    names: ContractNames,
}

fn contract_path(call: &ExprMethodCall) -> Option<&syn::TypePath> {
    call.turbofish
        .as_ref()?
        .args
        .iter()
        .find_map(|arg| match arg {
            GenericArgument::Type(Type::Path(p)) => Some(p),
            _ => None,
        })
}

// plugin_manifest cannot evaluate apply's initializers. Only carry a type
// that is written in the source; rustc resolves its associated contract.
fn literal_type(expr: &Expr) -> Option<syn::TypePath> {
    match expr {
        Expr::Struct(s) if s.attrs.is_empty() => Some(syn::TypePath {
            qself: s.qself.clone(),
            path: s.path.clone(),
        }),
        Expr::Group(g) => literal_type(&g.expr),
        Expr::Paren(p) => literal_type(&p.expr),
        _ => None,
    }
}

fn local_type(local: &syn::Local) -> Option<syn::TypePath> {
    let (pat, ty) = match &local.pat {
        Pat::Type(p) => (&*p.pat, Some(&*p.ty)),
        pat => (pat, None),
    };
    if !matches!(pat, Pat::Ident(p) if p.by_ref.is_none() && p.subpat.is_none()) {
        return None;
    }
    match ty {
        Some(Type::Path(ty)) => Some(ty.clone()),
        None | Some(Type::Infer(_)) => literal_type(&local.init.as_ref()?.expr),
        _ => None,
    }
}

impl Calls<'_> {
    fn provided_type(&self, expr: &Expr) -> Option<syn::TypePath> {
        if let Expr::Path(p) = expr {
            let index = self
                .bindings
                .iter()
                .rposition(|(id, _)| p.path.is_ident(id))?;
            return self
                .values
                .iter()
                .rev()
                .find_map(|(i, ty)| (*i == index).then(|| ty.clone()));
        }
        literal_type(expr)
    }

    // A marker in the first position names a type, just like the type
    // parameter in the explicit form. Never consume an expression that
    // would otherwise run code, or reinterpret a local value as a type.
    fn marker<'a>(&self, expr: &'a Expr) -> Option<&'a syn::ExprPath> {
        let Expr::Path(p) = expr else { return None };
        if !p.attrs.is_empty()
            || p.path.is_ident("self")
            || self.bindings.iter().any(|(id, _)| p.path.is_ident(id))
        {
            return None;
        }
        Some(p)
    }

    fn contract_argument(&self, call: &mut ExprMethodCall, name: &str) {
        if call.turbofish.is_some() {
            return;
        }
        let arity = match name {
            "on" | "once" | "inject" => 2..=3,
            "provide" => 1..=3,
            "isolate" | "emit" | "parallel" | "bail" | "serial" => 1..=2,
            "set" | "accessor" | "publish" | "intercept" | "get_named" | "get_group" => 2..=2,
            "waterfall" | "mixin" | "provide_named" | "set_named" => 3..=3,
            "subscribe" | "dispatch" | "service" => 1..=1,
            _ => return,
        };
        if !arity.contains(&call.args.len()) {
            return;
        }
        let first = &call.args[0];
        if self.target == Target::Author
            && name == "provide"
            && call.args.len() == 1
            && let Some(ty) = self.provided_type(first)
        {
            call.turbofish = Some(parse_quote!(::<<#ty as ::plugin_sdk::__Provided>::Service>));
            return;
        }
        call.turbofish = if name == "inject"
            && let Expr::Array(deps) = first
            && deps.attrs.is_empty()
        {
            let Some(paths) = deps
                .elems
                .iter()
                .map(|e| self.marker(e))
                .collect::<Option<Vec<_>>>()
            else {
                return;
            };
            // The SDK already implements Dependencies for tuples, including ().
            Some(match paths.as_slice() {
                [dep] => parse_quote!(::<(#dep,)>),
                _ => parse_quote!(::<(#(#paths),*)>),
            })
        } else if let Some(path) = self.marker(first) {
            Some(parse_quote!(::<#path>))
        } else {
            return;
        };
        call.args = std::mem::take(&mut call.args)
            .into_pairs()
            .skip(1)
            .collect();
        match name {
            "isolate" if call.args.is_empty() => {
                call.args.push(parse_quote!(::core::option::Option::None));
            }
            "isolate" => {
                let label = &mut call.args[0];
                *label = parse_quote!(::core::convert::Into::into(#label));
            }
            "emit" | "parallel" | "bail" | "serial" | "waterfall" => {
                // Event handlers borrow the payload. A notification with
                // no data has the unit payload. publish instead takes ownership.
                if let Some(value) = call.args.first_mut() {
                    if !matches!(value, Expr::Reference(_)) {
                        *value = parse_quote!(&(#value));
                    }
                } else {
                    call.args.push(parse_quote!(&()));
                }
            }
            _ => {}
        }
    }

    fn receiver(&mut self, expr: &Expr) -> Binding {
        match expr {
            Expr::Path(p) => self
                .bindings
                .iter()
                .rev()
                .find(|(name, _)| p.path.is_ident(name))
                .map_or(Binding::Other, |(_, kind)| *kind),
            Expr::MethodCall(c) => match c.method.to_string().as_str() {
                "events" if c.args.is_empty() => match self.receiver(&c.receiver) {
                    Binding::Root | Binding::Isolated(_) | Binding::View => Binding::Events,
                    other => other,
                },
                "extend" | "intercept" => self.receiver(&c.receiver),
                "isolate" => match self.receiver(&c.receiver) {
                    owner @ (Binding::Root | Binding::Isolated(_)) => {
                        let Some(path) = contract_path(c) else {
                            return Binding::View;
                        };
                        self.scopes.push((owner, path.clone()));
                        Binding::Isolated(self.scopes.len() - 1)
                    }
                    other => other,
                },
                "with_receiver" | "with_timeout" | "filter" | "with_payload_bytes" => {
                    match self.receiver(&c.receiver) {
                        Binding::Root | Binding::Isolated(_) | Binding::View => Binding::View,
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

    // A callback may be the tail of a capture block. Visit its initializer
    // statements normally and bind a context only in the returned closure.
    fn context_callback(&mut self, expr: &mut Expr) {
        let start = self.inferred.len();
        match expr {
            Expr::Closure(c) => self.closure(c, true),
            Expr::Paren(p) => self.context_callback(&mut p.expr),
            Expr::Group(g) => self.context_callback(&mut g.expr),
            Expr::Block(b) if b.label.is_none() => self.block(&mut b.block, true),
            _ => return self.visit_expr_mut(expr),
        }
        guard(self.inferred, start, attributes(expr));
    }

    fn block(&mut self, block: &mut syn::Block, callback_tail: bool) {
        let saved = self.bindings.len();
        let depth = self.scopes.len();
        let scope_start = self.scope_start;
        // An inner import or item can shadow the type of an outer value
        // or isolate::<Type>. Do not resolve it under different bindings.
        let shadowed = block
            .stmts
            .iter()
            .any(|stmt| matches!(stmt, Stmt::Item(_) | Stmt::Macro(_)));
        let outer_values = shadowed.then(|| std::mem::take(&mut self.values));
        let value_count = self.values.len();
        if shadowed {
            self.scope_start = depth;
        }
        let start = self.inferred.len();
        let outer = std::mem::take(&mut self.names);
        let len = block.stmts.len();
        for (index, statement) in block.stmts.iter_mut().enumerate() {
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
                if self.target == Target::Author
                    && !conditional(&local.attrs)
                    && let Some(ty) = local_type(local)
                {
                    self.values.push((before, ty));
                }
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
            } else if callback_tail
                && index + 1 == len
                && let Stmt::Expr(tail, None) = statement
            {
                self.context_callback(tail);
            } else {
                self.visit_stmt_mut(statement);
            }
        }
        self.bindings.truncate(saved);
        self.values.truncate(value_count);
        if let Some(values) = outer_values {
            self.values = values;
        }
        self.scopes.truncate(depth);
        self.scope_start = scope_start;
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

    fn declare(&mut self, call: &ExprMethodCall, owner: Binding) {
        let Some(contract) = contract_path(call) else {
            return;
        };
        let mut contract = contract.clone();
        let mut needed = ContractNames::default();
        needed.visit_type_path_mut(&mut contract);
        let root = owner == Binding::Root;
        let mut private = Vec::new();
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
                if root || matches!(owner, Binding::Isolated(_)) =>
            {
                let mut binding = owner;
                while let Binding::Isolated(index) = binding {
                    if index < self.scope_start {
                        return;
                    }
                    let (parent, mut path) = self.scopes[index].clone();
                    needed.visit_type_path_mut(&mut path);
                    private.push(path);
                    binding = parent;
                }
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
        if needed.borrowed {
            return;
        }
        self.names.idents.append(&mut needed.idents);
        let next = quote!(__sdk_manifest #declaration);
        // Setup::put routes only the isolated keys privately. Resolve keys in
        // the image so aliases and different Rust types for one service agree.
        let next = if private.is_empty() {
            next
        } else {
            quote! {
                if [#(<#private as ::plugin_sdk::services::Contract>::KEY),*]
                    .contains(&<#contract as ::plugin_sdk::services::Contract>::KEY)
                { __sdk_manifest } else { #next }
            }
        };
        self.inferred.push(quote!(let __sdk_manifest = #next;));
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
    fn visit_expr_assign_mut(&mut self, expr: &mut syn::ExprAssign) {
        visit_mut::visit_expr_assign_mut(self, expr);
        // A reassignment (possibly conditional) can replace the whole view.
        if let Expr::Path(p) = &*expr.left
            && let Some((_, binding)) = self
                .bindings
                .iter_mut()
                .rev()
                .find(|(name, _)| p.path.is_ident(name))
            && matches!(binding, Binding::Root | Binding::Isolated(_))
        {
            *binding = Binding::View;
        }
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
        self.block(block, false);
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
        // Resolve inner isolate calls first. Chained and named views must
        // infer exactly the same public and private service declarations.
        self.visit_expr_mut(&mut call.receiver);
        let kind = self.receiver(&call.receiver);
        if kind == Binding::Conditional {
            let error = syn::Error::new_spanned(
                &call.receiver,
                "a conditional binding shadows a plugin context or changes its scope; use a distinct name or put the binding and its calls together in a #[cfg(...)] block",
            ).into_compile_error();
            self.inferred.push(error);
            return;
        }
        if kind == Binding::Events && call.method == "dispatch" {
            // A snapshot does not authorize the caller to emit the event.
            self.contract_argument(call, "dispatch");
        }
        if matches!(kind, Binding::Other | Binding::Events) {
            if let Some(generics) = &mut call.turbofish {
                self.visit_angle_bracketed_generic_arguments_mut(generics);
            }
            for arg in &mut call.args {
                self.visit_expr_mut(arg);
            }
            return;
        }
        let name = call.method.to_string();
        // Keep the existing explicit path for generic and already boxed
        // handlers. Named shorthand is provided by the prepared facade.
        let author = self.target == Target::Author && call.turbofish.is_none();
        if name != "dispatch" {
            self.contract_argument(call, &name);
        }
        lower(call, &name, author);
        self.named_mount |=
            matches!(name.as_str(), "inject" | "plugin") && call.method == "__sdk_mount";
        self.declare(call, kind);
        let takes_ctx = matches!(
            call.method.to_string().as_str(),
            "on_with_ctx"
                | "once_with_ctx"
                | "on_with_ctx_options"
                | "defer"
                | "defer_async"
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
            if takes_ctx && i + 1 == count {
                self.context_callback(arg);
            } else {
                self.visit_expr_mut(arg);
            }
        }
    }
}

// The manifest is a separate function. Only bring in names needed by
// inferred contracts, since other aliases may depend on block-local items.
#[derive(Default)]
struct ContractNames {
    idents: BTreeSet<Ident>,
    borrowed: bool,
}

impl VisitMut for ContractNames {
    fn visit_lifetime_mut(&mut self, lifetime: &mut syn::Lifetime) {
        // A helper's lifetime parameter is not in scope in plugin_manifest.
        self.borrowed |= lifetime.ident != "static" && lifetime.ident != "_";
    }

    fn visit_path_mut(&mut self, path: &mut syn::Path) {
        if path.leading_colon.is_none() {
            self.idents.insert(path.segments[0].ident.clone());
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
            let before = self.idents.len();
            aliases.clear();
            for stmt in &block.stmts {
                match stmt {
                    Stmt::Item(Item::Type(alias)) if self.idents.contains(&alias.ident) => {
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
            if self.idents.len() == before {
                break;
            }
        }
        // A conditional declaration might fall back to the enclosing scope.
        outer.idents.extend(self.idents.difference(&bound).cloned());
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
                    self.idents.insert(p.ident.clone());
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
                if parent.is_none() && self.idents.contains(&r.rename) {
                    self.idents.insert(r.ident.clone());
                }
                &r.rename
            }
        };
        if self.idents.contains(name) {
            bound.insert(name.clone());
            true
        } else {
            false
        }
    }
}

fn tail_expr(expr: &mut Expr) -> Option<&mut Expr> {
    match expr {
        Expr::Paren(p) => tail_expr(&mut p.expr),
        Expr::Group(g) => tail_expr(&mut g.expr),
        Expr::Block(b) => {
            if b.label.is_some() {
                return None;
            }
            match b.block.stmts.last_mut()? {
                Stmt::Expr(tail, None) => tail_expr(tail),
                _ => None,
            }
        }
        _ => Some(expr),
    }
}

fn callback(call: &mut ExprMethodCall) -> Option<&mut ExprClosure> {
    match tail_expr(call.args.last_mut()?)? {
        Expr::Closure(c) => Some(c),
        _ => None,
    }
}

// The public form puts options after the callback, as in Cordis. Keep the
// SDK's explicit options-first form usable for an inline callback as well.
fn callback_last(call: &mut ExprMethodCall) -> bool {
    if call.args.len() == 2 && callback(call).is_none() {
        let mut args = call.args.iter_mut();
        let first = args.next().unwrap();
        let second = args.next().unwrap();
        std::mem::swap(first, second);
        true
    } else {
        false
    }
}

fn named_callback(call: &mut ExprMethodCall) -> Option<&mut Expr> {
    let arg = call.args.last_mut()?;
    matches!(tail_expr(arg), Some(Expr::Path(_))).then_some(arg)
}

fn listener(call: &mut ExprMethodCall, author: bool) {
    let once = call.method == "once";
    callback_last(call);
    let options = call.args.len() == 2;
    let mut context = false;
    if let Some(handler) = callback(call) {
        match handler.inputs.len() {
            0 => handler.inputs.push(parse_quote!(_)),
            2 => context = true,
            _ => {}
        }
    } else if author
        && let Some(event) = contract_path(call).cloned()
        && let Some(handler) = named_callback(call)
    {
        // A path can name a function in another module. Let Rust determine
        // its arity and whether it returns a future from the event contract.
        *handler = parse_quote_spanned!(handler.span()=> {
            let __sdk_listener = #handler;
            move |ctx, input| {
                #[allow(unused_imports)]
                use ::plugin_sdk::__callback::Response as _;
                ::plugin_sdk::__callback::Listener::<#event, _, _>::call(
                    &__sdk_listener, ctx, input
                ).into_response()
            }
        });
        context = true;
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

fn mount(call: &mut ExprMethodCall, author: bool) {
    let arity = call.args.len();
    if arity == 0 || arity > 2 {
        return;
    }
    if callback_last(call) {
        let config = &mut call.args[0];
        *config = parse_quote!(::plugin_sdk::PluginConfig::new(#config));
    }
    if author && let Some(handler) = named_callback(call) {
        let span = handler.span();
        if arity == 1 {
            call.args
                .insert(0, parse_quote!(::plugin_sdk::PluginConfig::new(())));
        }
        if call.method == "plugin" {
            call.turbofish = Some(parse_quote!(::<()>));
        }
        call.method = Ident::new("__sdk_mount", span);
        return;
    }
    // A plugin may ignore its configuration or both callback arguments.
    if let Some(handler) = callback(call) {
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

fn lower(call: &mut ExprMethodCall, method: &str, author: bool) {
    match method {
        "inject" | "provide" | "on" | "once" if call.turbofish.is_none() => return,
        "logger" if call.args.len() == 1 && call.turbofish.is_none() => {
            let receiver = &call.receiver;
            call.receiver = parse_quote!(#receiver.logger());
            call.method = parse_quote!(named);
            return;
        }
        "throttle" if call.args.len() == 2 => {
            call.args.push(parse_quote!(false));
            return;
        }
        "on" | "once" => listener(call, author),
        "plugin" | "inject" => mount(call, author),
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
            if author && let Some(f) = named_callback(call) {
                *f = parse_quote_spanned!(f.span()=> {
                    let __sdk_cleanup = #f;
                    move |ctx| ::plugin_sdk::__callback::Task::<::plugin_sdk::Cleanup, (), _>::run(
                        __sdk_cleanup, ctx, ()
                    )
                });
                call.method = parse_quote!(defer_async);
                return;
            }
            if let Some(c) = callback(call)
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
    let Some(c) = callback(call) else {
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
    let Some(tail @ Expr::Async(_)) = tail_expr(&mut c.body) else {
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
        method,
        "inject" | "plugin" | "inject_configured" | "plugin_configured" | "waterfall" | "defer"
    ) {
        call.method = format_ident!("{}_async", call.method);
    }
}
