//! An initializer borrows the candidate's imports, a deferred cleanup borrows
//! the retiring generation's imports. Neither has a discovery grant. Each
//! port is dropped at the callback boundary with its borrowed view.
use super::{Call, Ctx, Import, Imports, Invocation, Proxy, Result, ReturnPath, request};
use tokio::sync::mpsc;

pub(super) struct Bootstrap<'ctx, 'imports> {
    ctx: Ctx<'ctx, Call>,
    imports: &'imports Imports,
    rx: mpsc::Receiver<Invocation>,
}
pub(super) type Path = Option<Box<ReturnPath>>;

impl<'ctx, 'imports> Bootstrap<'ctx, 'imports> {
    pub fn build(
        view: Ctx<'ctx, Call>,
        imports: &'imports Imports,
    ) -> Result<(Path, Option<Self>)> {
        if imports.is_empty() {
            return Ok((None, None));
        }
        let mut bindings = Vec::with_capacity(imports.len());
        let mut groups = Vec::new();
        for (&id, import) in imports {
            if let Import::Group(contract) = import {
                groups.push(contract.members(&view)?);
            } else {
                bindings.push((id.to_owned(), import.present(&view)?));
            }
        }
        let (tx, rx) = mpsc::channel(1);
        Ok((
            Some(Box::new(ReturnPath {
                info: request::info(&view),
                cancellation: None,
                bindings,
                groups,
                host_lookups: vec![],
                discovered: vec![],
                tx: Some(tx),
                control: None,
            })),
            Some(Self {
                ctx: view,
                imports,
                rx,
            }),
        ))
    }
    pub async fn drive<F: Future>(server: Option<Self>, start: F) -> F::Output {
        let Some(server) = server else {
            return start.await;
        };
        let Self { ctx, imports, rx } = server;
        super::returns::drive(
            rx,
            || ctx.return_window(&[]),
            start,
            |request| Self::serve(&ctx, imports, request),
        )
        .await
    }

    async fn serve(ctx: &Ctx<'_, Call>, imports: &Imports, request: Invocation) {
        let Invocation::Request {
            sent_at,
            scopes,
            service,
            method,
            payload,
            options,
            mut result,
        } = request
        else {
            // Other activation work belongs to the publication batch.
            return;
        };
        let base = service.split_once('#').map_or(service.as_str(), |(s, _)| s);
        if scopes.iter().any(|(shape, _)| shape.key == base)
            || !imports.contains_key(service.as_str())
        {
            let _ = result.send(Err("undeclared or unbound lifecycle dependency".into()));
            return;
        }
        if options.principal.is_some() {
            let _ = result.send(Err("cannot issue identity during setup".into()));
            return;
        }
        let scoped = ctx.with_transport_start(sent_at);
        let op = super::returns::borrowed(&method);
        tokio::select! {
            biased;
            _=result.closed()=>(),
            answer=Proxy::import_request(imports,None,&scoped,&service,op,payload,options)=>{
                let _=result.send(answer.map_err(super::classify::classify));
            }
        }
    }
}
