//! Worker process specifications for the two independently supervised DSH processes.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use unified_adapter_interop::WorkerSpec;

pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Resolve the pinned release relative to this source tree, with an environment
/// override for packaged integration runs.
pub fn default_dsh_root() -> PathBuf {
    std::env::var_os("AIOS_DSH_ROOT").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../dsh-releases/0.3.0-rc.4"),
        PathBuf::from,
    )
}

/// Process A runs only the generic adapter worker and the selected unmodified
/// DSH module loaded after a host mount. `pipe_stdio` leaves SDK/test transport
/// available without mixing it with interop frames.
pub fn plugin_worker_spec(node: &Path, worker: &Path, cwd: &Path, dsh_root: &Path) -> WorkerSpec {
    WorkerSpec {
        program: node.to_path_buf(),
        args: vec![worker.display().to_string()],
        cwd: Some(cwd.to_path_buf()),
        env: HashMap::from([
            ("AIOS_DSH_ROOT".into(), dsh_root.display().to_string()),
            // A never mounts a model provider. Do not inherit a live key when
            // the opt-in real-API test supplies one to the parent test process.
            (
                "DEEPSEEK_API_KEY".into(),
                "unified-adapter-m0-not-a-credential".into(),
            ),
        ]),
        startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        pipe_stdio: true,
    }
}

/// Inputs for process B's official sdk-minimal launch. Keeping these values
/// together prevents model, workspace, and overlay paths from being swapped.
pub struct ProviderWorkerOptions<'a> {
    pub node: &'a Path,
    pub dsh_root: &'a Path,
    pub overlay: &'a Path,
    pub dsh_home: &'a Path,
    pub cwd: &'a Path,
    pub read_path: &'a Path,
    pub requests_file: &'a Path,
    pub final_text: &'a str,
}

/// Process B boots the official sdk-minimal profile with a generated overlay.
/// The overlay selects the split component and an optional test model adapter.
pub fn provider_worker_spec(options: ProviderWorkerOptions<'_>) -> WorkerSpec {
    let ProviderWorkerOptions {
        node,
        dsh_root,
        overlay,
        dsh_home,
        cwd,
        read_path,
        requests_file,
        final_text,
    } = options;
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    WorkerSpec {
        program: node.to_path_buf(),
        args: vec![
            cli.display().to_string(),
            "--profile".into(),
            "sdk-minimal".into(),
            "--patch".into(),
            overlay.display().to_string(),
        ],
        cwd: Some(cwd.to_path_buf()),
        env: HashMap::from([
            ("DSH_HOME".into(), dsh_home.display().to_string()),
            ("AIOS_DSH_ROOT".into(), dsh_root.display().to_string()),
            (
                "DEEPSEEK_API_KEY".into(),
                "unified-adapter-m0-not-a-credential".into(),
            ),
            ("DSH_SYSTEM_PROMPT".into(), "AIOS DSH M0 fixture".into()),
            (
                "AIOS_DSH_MOCK_REQUESTS_FILE".into(),
                requests_file.display().to_string(),
            ),
            (
                "AIOS_DSH_MOCK_READ_PATH".into(),
                read_path.display().to_string(),
            ),
            ("AIOS_DSH_MOCK_FINAL_TEXT".into(), final_text.into()),
        ]),
        startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        pipe_stdio: true,
    }
}

/// Inputs for process B's official Web launch (`dsh-base` + `dsh-web-app`).
/// The test-only Agent driver travels over interop because Web has no SDK stdio.
pub struct WebProviderWorkerOptions<'a> {
    pub node: &'a Path,
    pub dsh_root: &'a Path,
    pub overlay: &'a Path,
    pub dsh_home: &'a Path,
    pub cwd: &'a Path,
    pub read_path: &'a Path,
    pub requests_file: &'a Path,
    pub final_text: &'a str,
}

/// Boot the official `web` profile without opening a browser or claiming a
/// fixed listener port. Stdout is not an SDK transport in this profile.
pub fn web_provider_worker_spec(options: WebProviderWorkerOptions<'_>) -> WorkerSpec {
    let WebProviderWorkerOptions {
        node,
        dsh_root,
        overlay,
        dsh_home,
        cwd,
        read_path,
        requests_file,
        final_text,
    } = options;
    let cli = dsh_root.join("node_modules/@deepseek-ai/dsh/lib/bin.js");
    WorkerSpec {
        program: node.to_path_buf(),
        args: vec![
            cli.display().to_string(),
            "--profile".into(),
            "web".into(),
            "--patch".into(),
            overlay.display().to_string(),
            "--no-open".into(),
            "--port".into(),
            "0".into(),
        ],
        cwd: Some(cwd.to_path_buf()),
        env: HashMap::from([
            ("DSH_HOME".into(), dsh_home.display().to_string()),
            ("AIOS_DSH_ROOT".into(), dsh_root.display().to_string()),
            (
                "DEEPSEEK_API_KEY".into(),
                "unified-adapter-m0-not-a-credential".into(),
            ),
            ("DSH_TELEMETRY_MODE".into(), "DISABLED".into()),
            (
                "AIOS_DSH_MOCK_REQUESTS_FILE".into(),
                requests_file.display().to_string(),
            ),
            (
                "AIOS_DSH_MOCK_READ_PATH".into(),
                read_path.display().to_string(),
            ),
            ("AIOS_DSH_MOCK_FINAL_TEXT".into(), final_text.into()),
        ]),
        startup_timeout: Duration::from_secs(120),
        pipe_stdio: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_uses_official_profile_and_private_stdio() {
        let root = Path::new("/release");
        let spec = provider_worker_spec(ProviderWorkerOptions {
            node: Path::new("/node"),
            dsh_root: root,
            overlay: Path::new("/tmp/overlay.yml"),
            dsh_home: Path::new("/tmp/home"),
            cwd: Path::new("/tmp/work"),
            read_path: Path::new("/tmp/work/marker.txt"),
            requests_file: Path::new("/tmp/requests.jsonl"),
            final_text: "done",
        });
        assert!(spec.args[0].ends_with("@deepseek-ai/dsh/lib/bin.js"));
        assert_eq!(&spec.args[1..3], ["--profile", "sdk-minimal"]);
        assert_eq!(spec.env["DSH_HOME"], "/tmp/home");
        assert_eq!(spec.cwd.as_deref(), Some(Path::new("/tmp/work")));
        assert!(spec.pipe_stdio);
    }

    #[test]
    fn web_provider_uses_official_profile_and_ephemeral_listener() {
        let spec = web_provider_worker_spec(WebProviderWorkerOptions {
            node: Path::new("/node"),
            dsh_root: Path::new("/release"),
            overlay: Path::new("/tmp/web.yml"),
            dsh_home: Path::new("/tmp/web-home"),
            cwd: Path::new("/tmp/web-work"),
            read_path: Path::new("/tmp/web-work/marker.txt"),
            requests_file: Path::new("/tmp/web-requests.jsonl"),
            final_text: "done",
        });
        assert_eq!(&spec.args[1..3], ["--profile", "web"]);
        assert!(spec.args.windows(2).any(|args| args == ["--port", "0"]));
        assert!(spec.args.iter().any(|arg| arg == "--no-open"));
        assert!(!spec.pipe_stdio);
        assert_eq!(spec.startup_timeout, Duration::from_secs(120));
        assert_eq!(spec.env["DSH_TELEMETRY_MODE"], "DISABLED");
        assert_eq!(
            spec.env["DEEPSEEK_API_KEY"],
            "unified-adapter-m0-not-a-credential"
        );
    }

    #[test]
    fn plugin_worker_has_no_profile_or_native_provider_arguments() {
        let spec = plugin_worker_spec(
            Path::new("/node"),
            Path::new("/adapter/worker.mjs"),
            Path::new("/tmp/work"),
            Path::new("/release"),
        );
        assert_eq!(spec.args, ["/adapter/worker.mjs"]);
        assert!(spec.pipe_stdio);
        assert_eq!(
            spec.env["DEEPSEEK_API_KEY"],
            "unified-adapter-m0-not-a-credential"
        );
        assert!(!spec.args.iter().any(|arg| arg == "--profile"));
    }
}
