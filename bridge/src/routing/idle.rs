//! Optional retention for one-way, import-only TLS connections. Count active
//! probes and exchanges, not heartbeat traffic. A new user cannot race an idle
//! close: it joins the next session if closing has already begun.
#[cfg(feature = "tls")]
use std::time::Duration;
use tokio::sync::watch;

#[derive(Clone, Copy, Default)]
struct State {
    users: usize,
    serving: bool,
}

#[derive(Clone)]
pub(super) struct Demand(watch::Sender<State>);

pub(super) struct Hold(watch::Sender<State>);

impl Demand {
    #[cfg(feature = "tls")]
    pub(super) fn new() -> Self {
        Self(watch::channel(State::default()).0)
    }

    pub(super) fn hold(&self) -> Hold {
        self.0.send_modify(|s| s.users += 1);
        Hold(self.0.clone())
    }

    #[cfg(feature = "tls")]
    pub(super) fn supervise(
        self,
        idle: Duration,
        open: impl Fn() -> crate::Supervisor + Send + 'static,
    ) -> crate::Supervisor {
        crate::Supervisor::start(move |stop| async move {
            let mut rx = self.0.subscribe();
            loop {
                tokio::select! { biased;
                    _ = stop.cancelled() => return Ok(()),
                    result = rx.wait_for(|s| s.users > 0) => { result?; }
                }
                let dialer = open();
                self.0.send_modify(|s| s.serving = true);
                loop {
                    tokio::select! { biased;
                        _ = stop.cancelled() => break,
                        r = rx.changed() => r?,
                        _ = tokio::time::sleep(idle), if rx.borrow().users == 0 => {
                            // Serialize with hold(), then close outside the lock.
                            if self.0.send_if_modified(|s| {
                                if s.users != 0 { return false; }
                                s.serving = false;
                                true
                            }) { break; }
                        }
                    }
                }
                self.0.send_modify(|s| s.serving = false);
                dialer.close().await?;
            }
        })
    }
}

impl Hold {
    pub(super) fn serving(&self) -> bool {
        self.0.borrow().serving
    }

    pub(super) async fn ready(&self, port: &crate::link::Port) {
        let mut awake = self.0.subscribe();
        if awake.wait_for(|s| s.serving).await.is_err() {
            return;
        }
        port.wait_for_route().await;
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.send_modify(|s| s.users -= 1);
    }
}
