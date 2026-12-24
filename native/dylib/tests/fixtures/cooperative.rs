use plugin_abi::{Context, Plugin, Reply, Request, Result, Timer};
use std::{cell::Cell, rc::Rc, time::Duration};

struct Echo {
    timer: Timer,
    n: Rc<Cell<usize>>,
    name: String,
    thread: std::thread::ThreadId,
}

#[cfg(tls_fixture)]
thread_local! { static VALUE: Cell<u64> = const { Cell::new(0) }; }

impl Plugin for Echo {
    fn start(ctx: &mut Context<'_>, config: String) -> Result<Self> {
        #[cfg(tls_fixture)]
        if config == "tls" {
            // Preserve an actual TLS address in optimized builds. A write
            // with no observable reader can disappear entirely at opt-level 3.
            VALUE.with(|v| std::hint::black_box(v).set(1));
        }
        if config == "job" {
            ctx.spawn(|_| panic!("private work should not be activated"));
        }
        if config == "hook" {
            ctx.after(|r| {
                r.text.push_str("/after");
                Ok(())
            });
        }
        Ok(Self {
            timer: ctx.timer().ok_or("missing shared timer")?,
            n: Rc::new(Cell::new(0)),
            name: config,
            thread: std::thread::current().id(),
        })
    }
    async fn call(&mut self, req: Request) -> Result<Reply> {
        // Rc deliberately makes both the plugin and its suspended future !Send.
        let n = self.n.clone();
        n.set(n.get() + 1);
        match req.text.as_str() {
            "pending" => std::future::pending().await,
            "pause" => self.timer.sleep(Duration::from_millis(150)).await,
            "panic" => panic!("shared fixture panic"),
            _ => (),
        }
        assert_eq!(std::thread::current().id(), self.thread);
        Ok(Reply {
            text: format!("{}:{}:{}:{}", self.name, env!("VERSION"), req.text, n.get()),
            call_id: req.call_id,
        })
    }
    fn stop(&mut self) -> Result<()> {
        assert_eq!(std::thread::current().id(), self.thread);
        if self.name == "failed-stop" {
            return Err("stop refused".into());
        }
        Ok(())
    }
}
plugin_abi::export!(Echo);
