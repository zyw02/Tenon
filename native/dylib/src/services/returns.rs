//! Multiplex callbacks within the borrowing invocation. A port is a transport,
//! never a source of service permits. The parent owns all child futures so
//! cancelling it also removes in-flight return calls from their channels.
use super::{Call, Ctx, Invocation, Operation, Proxy, child, mpsc, request};
use futures_util::{StreamExt, stream::FuturesUnordered};
use kernel::InvocationLease;

pub(super) fn borrowed(method: &Operation<String>) -> Operation<&str> {
    match method {
        Operation::Typed(name) => Operation::Typed(name),
        Operation::Member(name, index) => Operation::Member(name, *index),
        Operation::Call(name) => Operation::Call(name),
        Operation::Routed(name, selection) => Operation::Routed(name, selection.clone()),
        Operation::Route(query) => Operation::Route(*query),
        Operation::Describe => Operation::Describe,
    }
}

pub(super) async fn drive<F, Work>(
    mut rx: mpsc::Receiver<Invocation>,
    capacity: impl Fn() -> usize,
    parent: F,
    handle: impl Fn(Invocation) -> Work,
) -> F::Output
where
    F: Future,
    Work: Future<Output = ()>,
{
    tokio::pin!(parent);
    let mut calls = FuturesUnordered::new();
    let mut window = capacity();
    let mut reading = true;
    let mut editing = false;
    loop {
        tokio::select! {
            biased;
            done = &mut parent => return done,
            Some(edit) = calls.next(), if !calls.is_empty() => {
                if edit { editing = false; }
            }
            next = rx.recv(), if reading && !editing && calls.len() < window => {
                // Re-read when filling the last place. A previous batch
                // may have changed downstream capacity after its first
                // completion. Drain naturally when the new bound is lower.
                if calls.len() + 1 == window {
                    window = capacity();
                }
                let Some(request) = next else {
                    reading = false;
                    continue;
                };
                // Edits remain ordered. Poll earlier callbacks while an
                // edit is pending, so they can still release their permits.
                let edit = matches!(request, Invocation::Child{..} | Invocation::Mount{..});
                editing = edit;
                let work = handle(request);
                calls.push(async move {
                    work.await;
                    edit
                });
            }
        }
    }
}

impl Proxy {
    pub(super) async fn return_call(
        &self,
        ctx: &Ctx<'_, Call>,
        lease: Option<&InvocationLease<'_>>,
        request: Invocation,
    ) {
        match request {
            Invocation::Child {
                grant,
                enabled,
                mut result,
            } => {
                tokio::select! {
                    biased;
                    _ = result.closed() => (),
                    value = child::edit(ctx, grant, enabled) => { let _ = result.send(value); }
                }
            }
            Invocation::Wait {
                until,
                deadline,
                mut result,
            } => {
                tokio::select! {
                    biased;
                    _ = result.closed() => (),
                    value = request::wait(ctx, until, deadline) => { let _ = result.send(value); }
                }
            }
            Invocation::Mount {
                scopes,
                child,
                mut result,
            } => {
                tokio::select! {
                    biased;
                    _ = result.closed() => (),
                    value = self.mount(ctx, scopes, child) => {
                        let _ = result.send(value.map_err(|e| e.to_string()));
                    }
                }
            }
            Invocation::Request {
                scopes,
                sent_at,
                service,
                method,
                payload,
                options,
                mut result,
            } => {
                let keys = match self.scope.keys(&scopes) {
                    Ok(keys) => keys,
                    Err(error) => {
                        let _ = result.send(Err(error.to_string().into()));
                        return;
                    }
                };
                let scoped = match lease {
                    Some(lease) => Ctx::from_invocation(lease.isolate_keys(&keys)),
                    None => ctx.isolate_keys(&keys),
                }
                .with_transport_start(sent_at);
                tokio::select! {
                    biased;
                    _ = result.closed() => (),
                    value = Self::import_request(
                        &self.imports, self.scope.issuer.as_deref(), &scoped, &service, borrowed(&method), payload, options,
                    ) => {
                        let _ = result.send(value.map_err(super::classify::classify));
                    }
                }
            }
        }
    }
}
