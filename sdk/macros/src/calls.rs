//! Lower direct image SDK calls before collecting the static manifest.
//! Keep the registration, lifetime and dispatch checks in the existing SDK.
use crate::plugin::conditional;
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Expr, ExprClosure, ExprMethodCall, GenericArgument, Ident, Item, Pat, Stmt, Type, parse_quote,
    visit_mut::{self, VisitMut},
};

pub fn expand(block: &mut syn::Block, ctx: &Ident, root: bool, inferred: &mut Vec<TokenStream>) {
    Calls {
        bindings: vec![(
            ctx.clone(),
            if root { Binding::Root } else { Binding::View },
        )],
        inferred,
    }
    .visit_block_mut(block);
}

#[derive(Clone, Copy, PartialEq)]
enum Binding {
    Root,
    View,
    Other,
}

struct Calls<'a> {
    bindings: Vec<(Ident, Binding)>,
    inferred: &'a mut Vec<TokenStream>,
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
                "with_receiver" | "with_timeout" | "isolate" | "filter" | "events"
                | "with_payload_bytes"
                    if self.receiver(&c.receiver) != Binding::Other =>
                {
                    Binding::View
                }
                _ => Binding::Other,
            },
            Expr::Paren(p) => self.receiver(&p.expr),
            Expr::Reference(r) => self.receiver(&r.expr),
            _ => Binding::Other,
        }
    }

    fn bind(&mut self, pat: &Pat, binding: Binding) {
        match pat {
            Pat::Ident(p) => self.bindings.push((p.ident.clone(), binding)),
            Pat::Type(p) => self.bind(&p.pat, binding),
            _ => {}
        }
    }

    fn closure(&mut self, c: &mut ExprClosure, takes_ctx: bool) {
        let saved = self.bindings.len();
        for (index, p) in c.inputs.iter().enumerate() {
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
        let declaration = match call.method.to_string().as_str() {
            "on"
            | "once"
            | "on_global"
            | "on_with_options"
            | "on_with_ctx"
            | "once_with_ctx"
            | "on_with_ctx_options"
            | "subscribe" => quote!(.infer_listener::<#contract>()),
            "emit" | "serial" | "bail" | "parallel" | "waterfall" | "waterfall_async"
            | "publish" | "dispatch" => quote!(.infer_emitter::<#contract>()),
            "provide" | "provide_checked" | "provide_with_handle" | "reserve_service" if root => {
                quote!(.infer_provider::<#contract>(None))
            }
            "provide_named" | "provide_named_with_handle" if root => {
                let Some(Expr::Lit(name)) = call.args.first() else {
                    return;
                };
                quote!(.infer_provider::<#contract>(Some(#name)))
            }
            "provide_factory" if root => match call.args.first() {
                Some(Expr::Path(n)) if n.path.is_ident("None") => {
                    quote!(.infer_provider::<#contract>(None))
                }
                Some(Expr::Call(c))
                    if matches!(&*c.func, Expr::Path(p) if p.path.is_ident("Some"))
                        && matches!(c.args.first(), Some(Expr::Lit(_))) =>
                {
                    quote!(.infer_provider::<#contract>(#c))
                }
                _ => return,
            },
            _ => return,
        };
        self.inferred.push(declaration);
    }
}

impl VisitMut for Calls<'_> {
    fn visit_item_mut(&mut self, _: &mut Item) {}
    fn visit_block_mut(&mut self, block: &mut syn::Block) {
        let saved = self.bindings.len();
        for statement in &mut block.stmts {
            if let Stmt::Local(local) = statement {
                if conditional(&local.attrs) {
                    continue;
                }
                // The initializer still sees the previous binding.
                self.visit_local_mut(local);
                let kind = local
                    .init
                    .as_ref()
                    .map_or(Binding::Other, |i| self.receiver(&i.expr));
                self.bind(&local.pat, kind);
            } else {
                self.visit_stmt_mut(statement);
            }
        }
        self.bindings.truncate(saved);
    }
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        let attrs = match expr {
            Expr::Block(b) => &b.attrs,
            Expr::Try(t) => &t.attrs,
            Expr::Await(a) => &a.attrs,
            Expr::If(i) => &i.attrs,
            Expr::MethodCall(c) => &c.attrs,
            _ => return visit_mut::visit_expr_mut(self, expr),
        };
        if !conditional(attrs) {
            visit_mut::visit_expr_mut(self, expr);
        }
    }
    fn visit_expr_closure_mut(&mut self, closure: &mut ExprClosure) {
        self.closure(closure, false);
    }
    fn visit_expr_method_call_mut(&mut self, call: &mut ExprMethodCall) {
        let kind = self.receiver(&call.receiver);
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
        c.body = parse_quote!(async move { #body });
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
