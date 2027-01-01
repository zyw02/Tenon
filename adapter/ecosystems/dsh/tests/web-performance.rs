//! Opt-in process runner for the external Web performance harness.
//!
//! The Python orchestrator starts this test binary only for the split topology.
//! Native baselines are launched directly as official DSH Node processes and do
//! not load or execute this Rust code.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use unified_adapter_dsh::{
    DshHost, SplitComponent, WebProviderWorkerOptions, default_dsh_root, plugin_worker_spec,
    web_provider_worker_spec,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1800);

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct KillOnDrop(Vec<u32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for pid in self.0.drain(..) {
            let _ = Command::new("kill")
                .args(["-9", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

fn required_env(name: &str) -> TestResult<String> {
    Ok(std::env::var(name).map_err(|_| format!("missing required environment variable {name}"))?)
}

fn component(name: &str) -> TestResult<(SplitComponent, bool)> {
    Ok(match name {
        "tool-fs" => (SplitComponent::ToolFs, true),
        "persistent-bash" => (SplitComponent::ToolBashPersistent, true),
        "tool-schedule" => (SplitComponent::ToolSchedule, false),
        "web-fetch-http" => (SplitComponent::WebFetchHttp, true),
        "tool-todo" => (SplitComponent::ToolTodo, true),
        "tool-registry-native" => (SplitComponent::ToolRegistryNativeWeb, true),
        "skill-filesystem" => (SplitComponent::SkillFilesystem, true),
        "tool-present" => (SplitComponent::ToolPresent, true),
        "tool-ask-user" => (SplitComponent::ToolAskUser, true),
        "tool-skill" => (SplitComponent::ToolSkill, true),
        other => return Err(format!("unsupported benchmark component {other}").into()),
    })
}

fn process_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

async fn wait_for_result(path: &Path, timeout: Duration) -> TestResult<Value> {
    let started = Instant::now();
    loop {
        match tokio::fs::read_to_string(path).await {
            Ok(text) => return Ok(serde_json::from_str(&text)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if started.elapsed() >= timeout {
            return Err(
                format!("timed out waiting for benchmark result {}", path.display()).into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn write_json_atomic(path: &Path, value: &Value) -> TestResult<()> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

/// The scenario itself runs inside B's native benchmark-driver plugin. This
/// process only owns the split lifecycle, waits for its output, and cleans up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "external performance harness split process runner"]
async fn benchmark_split_runner() -> TestResult<()> {
    let component_name = required_env("AIOS_BENCH_COMPONENT")?;
    let (component, configured) = component(&component_name)?;
    let overlay = PathBuf::from(required_env("AIOS_BENCH_OVERLAY")?);
    let home = PathBuf::from(required_env("AIOS_BENCH_HOME")?);
    let work = PathBuf::from(required_env("AIOS_BENCH_WORK")?);
    let control_dir = PathBuf::from(required_env("AIOS_BENCH_CONTROL_DIR")?);
    let host_result = control_dir.join("host-result.json");
    let result_path = control_dir.join("result.json");
    let mount_config: Value = serde_json::from_str(&std::fs::read_to_string(
        control_dir.join("mount-config.json"),
    )?)?;
    let node = std::env::var_os("AIOS_NODE").map_or_else(
        || PathBuf::from("/home/10361094/.config/nvm/versions/node/v24.22.3/bin/node"),
        PathBuf::from,
    );
    let dsh_root = default_dsh_root();
    let requests = control_dir.join("model-requests.jsonl");
    let marker = work.join("marker.txt");
    let interop_root = std::env::var_os("AIOS_BENCH_INTEROP_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| control_dir.join("interop"));
    std::fs::create_dir_all(&interop_root)?;

    let mut provider = web_provider_worker_spec(WebProviderWorkerOptions {
        node: &node,
        dsh_root: &dsh_root,
        overlay: &overlay,
        dsh_home: &home,
        cwd: &work,
        read_path: &marker,
        requests_file: &requests,
        final_text: "AIOS_BENCH_DONE",
    });
    provider.env.insert(
        "DEEPSEEK_API_KEY".into(),
        std::env::var("DEEPSEEK_API_KEY")
            .unwrap_or_else(|_| "unified-adapter-m0-not-a-credential".into()),
    );
    provider.pipe_stdio = true;
    let agent = plugin_worker_spec(
        &node,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("node/worker.mjs"),
        &work,
        &dsh_root,
    );
    assert_eq!(
        agent.env.get("DEEPSEEK_API_KEY").map(String::as_str),
        Some("unified-adapter-m0-not-a-credential")
    );

    let host = if configured {
        DshHost::start_component_configured(&interop_root, agent, provider, component, mount_config)
            .await?
    } else {
        DshHost::start_component(&interop_root, agent, provider, component).await?
    };
    let plugin = host.plugin_worker();
    let provider_snapshot = host.provider_worker().await;
    let mut guard = KillOnDrop(vec![plugin.pid, provider_snapshot.pid]);
    let (stdin, stdout) = host.take_provider_stdio().await?;
    let _stdin = stdin;
    let output = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            println!("B stdout | {line}");
        }
        std::io::Result::Ok(())
    });

    // The Web driver can be ready while A is still mounting. Only this
    // runner observes both the completed assembly and the current B epoch.
    write_json_atomic(
        &control_dir.join("assembled.json"),
        &json!({
            "pid": std::process::id(),
            "providerPid": provider_snapshot.pid,
        }),
    )?;

    let result = wait_for_result(&result_path, DEFAULT_TIMEOUT).await;
    output.abort();
    let _ = output.await;
    let driver_result = match result {
        Ok(value) => value,
        Err(error) => {
            let _ = host.stop_provider().await;
            let _ = host.shutdown().await;
            return Err(error);
        }
    };
    let a = host.describe_plugin().await?;
    let b = host.describe_provider().await?;
    let cleanup = async {
        host.stop_provider().await?;
        host.shutdown().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    }
    .await;
    let cleanup_error = cleanup.err().map(|error| error.to_string());
    let processes_clean = !process_alive(plugin.pid) && !process_alive(provider_snapshot.pid);
    let sockets_clean = !interop_root.join(&plugin.id).exists()
        && !interop_root.join(&provider_snapshot.id).exists();
    if processes_clean && sockets_clean {
        guard.0.clear();
    }
    write_json_atomic(
        &host_result,
        &json!({
            "component": component_name,
            "driverDone": driver_result["done"],
            "plugin": { "id": plugin.id, "pid": plugin.pid, "epoch": plugin.epoch },
            "provider": {
                "id": provider_snapshot.id,
                "pid": provider_snapshot.pid,
                "epoch": provider_snapshot.epoch,
            },
            "mounts": a["mounts"],
            "providerCalls": b["calls"],
            "cleanupError": cleanup_error,
            "processesClean": processes_clean,
            "socketsClean": sockets_clean,
        }),
    )?;
    assert!(
        cleanup_error.is_none(),
        "split cleanup failed: {cleanup_error:?}"
    );
    assert!(processes_clean, "split worker processes remain alive");
    assert!(sockets_clean, "split interop sockets remain");
    Ok(())
}
