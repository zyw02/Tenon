use plugin_abi::{Context, Plugin, Reply, Request, Result};
use std::{
    cell::RefCell,
    fs::OpenOptions,
    future::poll_fn,
    io::Write,
    path::{Path, PathBuf},
    task::Poll,
    thread,
    time::{Duration, Instant},
};

fn log(dir: &Path, event: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("events"))
        .unwrap();
    f.write_all(format!("{event}\n").as_bytes()).unwrap();
}
fn wait_for(dir: &Path, event: &str) {
    let until = Instant::now() + Duration::from_secs(8);
    while !dir.join(event).exists() {
        assert!(Instant::now() < until, "fixture barrier timed out: {event}");
        thread::sleep(Duration::from_millis(2));
    }
}
struct Note(PathBuf, &'static str);
impl Drop for Note {
    fn drop(&mut self) {
        if self.1 == "owner-tls" && self.0.join("delay-tls").exists() {
            log(&self.0, "tls-enter");
            wait_for(&self.0, "allow-tls");
        }
        log(&self.0, self.1);
    }
}
thread_local! {
    static FINAL: RefCell<Option<Note>> = const { RefCell::new(None) };
}
struct Traced(PathBuf);

impl Plugin for Traced {
    fn start(ctx: &mut Context<'_>, config: String) -> Result<Self> {
        let dir = PathBuf::from(config);
        log(&dir, "start");
        FINAL.with(|slot| *slot.borrow_mut() = Some(Note(dir.clone(), "owner-tls")));
        let hook = Note(dir.clone(), "hook-drop");
        ctx.after(move |reply| {
            let note = &hook;
            log(&note.0, "hook");
            if reply.text.ends_with(":hold-hook") {
                wait_for(&note.0, "allow-hook")
            }
            reply.text.push_str(concat!("/", env!("VERSION")));
            Ok(())
        });
        let job = Note(dir.clone(), "job-drop");
        ctx.spawn(move |stop| {
            let d = &job;
            FINAL.with(|slot| *slot.borrow_mut() = Some(Note(d.0.clone(), "job-tls")));
            log(&d.0, "job-start");
            while !stop.requested() {
                thread::sleep(Duration::from_millis(1))
            }
            if d.0.join("delay-job").exists() {
                log(&d.0, "job-wait");
                wait_for(&d.0, "allow-job");
            }
            log(&d.0, "job-end");
            if d.0.join("job-error").exists() {
                return Err("job error".into());
            }
            Ok(())
        });
        if dir.join("fail-start").exists() {
            return Err("rejected candidate".into());
        }
        Ok(Self(dir))
    }
    async fn call(&mut self, req: Request) -> Result<Reply> {
        let _future = Note(self.0.clone(), "future-drop");
        log(&self.0, "call");
        if req.text == "panic" {
            std::panic::panic_any(Note(self.0.clone(), "panic-payload-drop"));
        }
        if req.text == "hold" {
            poll_fn(|_| {
                if self.0.join("allow-call").exists() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }
        log(&self.0, "return");
        Ok(Reply {
            text: format!("{}:{}", env!("VERSION"), req.text),
            call_id: req.call_id,
        })
    }
    fn stop(&mut self) -> Result<()> {
        log(&self.0, "stop");
        if self.0.join("fail-stop").exists() {
            return Err("stop error".into());
        }
        Ok(())
    }
}
impl Drop for Traced {
    fn drop(&mut self) {
        log(&self.0, "plugin-drop");
    }
}
plugin_abi::export!(Traced);
