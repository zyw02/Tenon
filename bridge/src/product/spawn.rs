//! A dedicated child stdio pair authenticates both ends by possession.
//! No shell, no command supplied by a remote peer, no inherited secrets.
use super::*;
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommandSpec {
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: PathBuf,
    #[serde(default = "yes")]
    restart: bool,
}
impl CommandSpec {
    pub(super) fn parse(v: &Value, dir: &Path) -> Result<Self> {
        let mut spec: Self = serde_json::from_value(v.clone())?;
        spec.program = dir.join(spec.program).canonicalize()?;
        spec.cwd = dir.join(spec.cwd).canonicalize()?;
        if !spec.program.is_file()
            || !spec.cwd.is_dir()
            || spec
                .env
                .keys()
                .any(|k| !name(k) || k.contains('=') || k.starts_with("AIOS_BRIDGE_"))
        {
            return Err("invalid child command".into());
        }
        Ok(spec)
    }
    pub(super) fn start(self, node: Node, id: String) -> Supervisor {
        Supervisor::start(move |stop| async move {
            let mut delay = Duration::from_millis(200);
            let mut control = node.watch(&id)?;
            loop {
                let activation = tokio::select! {biased;
                    _=stop.cancelled()=>return Ok(()),
                    active=control.wait_for(|s|!s.suspended)=>active?.activation,
                };
                let start = tokio::time::Instant::now();
                let result = self.run(&node, &id, &stop, activation).await;
                if stop.is_cancelled() {
                    return result;
                }
                if control.borrow().activation != activation {
                    delay = Duration::from_millis(200);
                    continue;
                }
                if let Err(e) = &result {
                    node.0.port(&id)?.failure(e.to_string());
                }
                if !self.restart {
                    return result;
                }
                if start.elapsed() > node.limits().idle {
                    delay = Duration::from_millis(200);
                }
                tokio::select! {
                    _=stop.cancelled()=>return Ok(()),
                    _=control.wait_for(|s|s.activation!=activation)=>{
                        delay=Duration::from_millis(200);
                        continue
                    },
                    _=tokio::time::sleep(delay)=>{}
                }
                delay = (delay * 2).min(Duration::from_secs(15));
            }
        })
    }
    pub(super) fn child(&self, id: &str, peer: &str, scope: &str) -> Result<tokio::process::Child> {
        Ok(Command::new(&self.program)
            .args(&self.args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(&self.env)
            .env("AIOS_BRIDGE_ID", id)
            .env("AIOS_BRIDGE_PEER", peer)
            .env("AIOS_BRIDGE_SCOPE", scope)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?)
    }
    async fn run(
        &self,
        node: &Node,
        id: &str,
        stop: &CancellationToken,
        activation: u64,
    ) -> Result<()> {
        let mut control = node.watch(id)?;
        let mut child = self.child(
            id,
            node.id(),
            node.0.port(id)?.policy.scope.as_deref().unwrap_or(id),
        )?;
        let channel = tokio::io::join(
            child.stdout.take().ok_or("no child stdout")?,
            child.stdin.take().ok_or("no child stdin")?,
        );
        let result = async {
            let link = tokio::select! {biased;
                _=stop.cancelled()=>return Ok(()),
                _=control.wait_for(|s|s.activation!=activation)=>return Ok(()),
                v=node.attach_authenticated(id,channel)=>v?,
            };
            let finish = link.finish.clone();
            let wait = link.wait();
            tokio::pin!(wait);
            tokio::select! {
                result=&mut wait=>result,
                _=stop.cancelled()=>{finish.cancel();wait.await}
            }
        }
        .await;
        match timeout(node.limits().handshake, child.wait()).await {
            Ok(status) => {
                if !status?.success() {
                    return result.and(Err("child exited unsuccessfully".into()));
                }
            }
            Err(_) => {
                child.kill().await?;
                return result.and(Err("child did not exit before deadline".into()));
            }
        }
        result
    }
}
