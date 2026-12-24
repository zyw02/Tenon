//! The execution engine handles JavaScript and ordinary binding replies only.
//! One isolate per program. The only accepted source is our shipped fixture.
//! This in-process example is not an isolation boundary for untrusted scripts.
use crate::{contracts::*, reentrant};
use plugin_sdk::prelude::*;
use rquickjs::{Context, Function, Runtime};
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

pub fn manifest() -> Manifest {
    reentrant("ptc-runtime").provide::<PtcRuntimeService>(0)
}

pub struct Embedded;
impl Plugin for Embedded {
    type Config = ();
    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, _: &()) -> StartResult {
        ctx.provide::<PtcRuntimeService>(Embedded)
    }
}
plugin_sdk::export_plugin!(manifest, || Embedded);

/// A promise is routed only within its own invocation. JSON is passed as
/// a function argument. Tool output is never evaluated as source code.
const SHELL: &str = r#"
(() => {
  const queue = [], listeners = new Map();
  let next = 0, text = null, status = "pending", failure = null;
  const invoke = (name, args) => new Promise((resolve, reject) => {
    const seq = next++;
    listeners.set(seq, {resolve, reject});
    queue.push({seq, name, args});
  });
  const tools = Object.freeze({
    read: args => invoke("read", args),
    price: args => invoke("price", args)
  });
  const inspect = value => {
    if (typeof value !== "string" || value.length > 16384 || text !== null) throw Error("invalid output");
    text = value;
  };
  globalThis.resumeBindings = json => {
    for (const {seq, result} of JSON.parse(json)) {
      const match = listeners.get(seq);
      if (!match) throw Error("unknown or expired call");
      listeners.delete(seq);
      if ("Err" in result) match.reject(Error(result.Err));
      else match.resolve(result.Ok);
    }
  };
  globalThis.takeStep = () => JSON.stringify({status, text, failure, calls: queue.splice(0)});
  (async () => { __PROGRAM__
  })().then(() => { status = "done"; }, e => { status = "error"; failure = String(e); });
})();
"#;

#[derive(Deserialize)]
struct Step {
    status: String,
    text: Option<String>,
    failure: Option<String>,
    calls: Vec<Binding>,
}

fn advance(vm: &Context, answers: Option<&[Settlement]>) -> Result<Step> {
    vm.with(|js| -> Result<_> {
        if let Some(answers) = answers {
            let resume: Function = js.globals().get("resumeBindings")?;
            resume.call::<_, ()>((serde_json::to_string(answers)?,))?;
        }
        js.drain_jobs().map_err(|_| "JavaScript job failed")?;
        let snapshot: Function = js.globals().get("takeStep")?;
        let step: String = snapshot.call(())?;
        Ok(serde_json::from_str(&step)?)
    })
}

impl PtcRuntime for Embedded {
    async fn run(
        &self,
        order: Order,
        code: String,
        port: mpsc::Sender<Exchange>,
    ) -> Result<String> {
        // Do not expose a generic eval RPC or trust text supplied by a caller.
        if code != order.code()? {
            return Err("program outside fixture allowlist".into());
        }
        let runtime = Runtime::new()?;
        runtime.set_memory_limit(4 << 20);
        runtime.set_max_stack_size(256 << 10);
        let until = Instant::now() + Duration::from_secs(30);
        runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= until)));
        let vm = Context::full(&runtime)?;
        vm.with(|js| js.eval::<(), _>(SHELL.replace("__PROGRAM__", &code)))?;
        let mut answers: Option<Vec<Settlement>> = None;
        loop {
            // Nothing borrowed from QuickJS crosses an await.
            let step = advance(&vm, answers.as_deref())?;
            match step.status.as_str() {
                "done" if step.calls.is_empty() => {
                    return step.text.ok_or("no inspect output".into());
                }
                "error" => {
                    return Err(step
                        .failure
                        .unwrap_or_else(|| "program failed".into())
                        .into());
                }
                "pending" => {
                    let (reply, receive) = oneshot::channel();
                    port.send(Exchange {
                        calls: step.calls,
                        reply,
                    })
                    .await
                    .map_err(|_| "binding owner released")?;
                    answers = Some(receive.await?);
                }
                _ => return Err("invalid program state".into()),
            }
        }
    }
}
