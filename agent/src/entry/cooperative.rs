//! Cooperative turns retain the same entry admission, ticket, cancellation,
//! transcript checks and settlement as native synchronous turns.
use super::*;
use crate::TurnLoop;
use crate::ports::AsyncPlan;
use aios_kernel::{CallError, ServiceFuture, ServiceOperation, TaskReceipt};

pub(super) fn enqueue(
    ctx: &CallContext<'_>,
    bytes: usize,
    accepted: Arc<Mutex<Option<Work>>>,
    plan: Arc<AsyncPlan>,
) -> std::result::Result<TaskReceipt, CallError> {
    ctx.spawn_async_tracked("agent turn", bytes, move |task| {
        Box::pin(async move {
            let work = accepted
                .lock()
                .expect("accepted turn")
                .take()
                .expect("one dispatch");
            if !work.cancel.load(Ordering::Acquire) {
                task.with_services_async(move |ctx| Box::pin(work.run_async(ctx, plan)))
                    .await?;
            }
            Ok(())
        })
    })
}

impl Work {
    async fn run_async(mut self, ctx: CallContext<'_>, plan: Arc<AsyncPlan>) {
        let identity = self
            .ticket
            .hook_identity(ctx.scope().expect("admitted turn has a scope"));
        let execution = ctx
            .with_operation_async::<Loop, _>(Drive {
                work: &mut self,
                ctx: &ctx,
                identity: &identity,
                plan: &plan,
            })
            .await;
        let status = match execution {
            Ok(Ok(answer)) => TurnStatus::Completed(answer),
            Ok(Err(error)) => TurnStatus::Failed(error.to_string()),
            Err(error) => TurnStatus::Failed(error.to_string()),
        };
        if let Err(error) = self.finish(status, None, None) {
            eprintln!("Unable to record terminal turn: {error}");
        }
    }
}

struct Drive<'a> {
    work: &'a mut Work,
    ctx: &'a CallContext<'a>,
    identity: &'a HookContext,
    plan: &'a AsyncPlan,
}

impl ServiceOperation<Loop, Result<String>> for Drive<'_> {
    fn invoke<'a>(
        self,
        driver: &'a (dyn TurnLoop + 'static),
        _: CallContext<'a>,
    ) -> ServiceFuture<'a, Result<String>>
    where
        Self: 'a,
    {
        Box::pin(async move {
            let work = self.work;
            let Some((Message::User(input), prior)) = work.history.split_last() else {
                return Err("admitted turn has no user input".into());
            };
            let cursor = prior.len();
            let committed = prior.to_vec();
            self.plan.verify_hooks(self.ctx)?;
            let mut ports = TurnPorts::new(
                self.ctx,
                &work.cancel,
                self.identity,
                SessionView::new(&work.ledger, &work.ticket),
                &committed,
                input.clone(),
            );
            ports.async_plan = self.plan;
            ports.prepare_prompt_async(input, &committed).await?;
            let driver = driver.async_loop().ok_or("driver lost async support")?;
            let answer = driver.run_async(&mut ports, &mut work.history).await?;
            ports.verify_final_answer(&answer)?;
            ports.verify_history(&work.history)?;
            work.delivered_in_turn = ports
                .session
                .commit_inbox_projection(cursor, &mut work.history);
            work.steering_denials = ports.session.steering_denials.take();
            work.model_route = ports.observed_model_route();
            Ok(answer)
        })
    }
}
