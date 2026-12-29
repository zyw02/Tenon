#![forbid(unsafe_code)]
//! Direct OpenClaw tool registration without an OpenClaw agent loop or gateway.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use unified_adapter_dsh::{
    DirectToolHost,
    contracts::{ContractDescriptor, MethodDescriptor},
};
use unified_adapter_interop::WorkerSpec;

pub const CORRELATION_TOOL: &str = "generate_correlation_id";

pub const OPENCLAW_REGISTRATION_METHODS: &[MethodDescriptor] = &[
    MethodDescriptor {
        name: "configure",
        sync: false,
    },
    MethodDescriptor {
        name: "unconfigure",
        sync: false,
    },
    MethodDescriptor {
        name: "register",
        sync: true,
    },
    MethodDescriptor {
        name: "unregister",
        sync: false,
    },
];

pub const OPENCLAW_REGISTRATION: ContractDescriptor = ContractDescriptor {
    service: "openclaw.directTool",
    version: 1,
    methods: OPENCLAW_REGISTRATION_METHODS,
};

pub fn default_openclaw_root() -> PathBuf {
    std::env::var_os("AIOS_OPENCLAW_ROOT").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../openclaw-releases"),
        PathBuf::from,
    )
}

/// Root containing the unmodified product plugins used by external integration
/// tests. There is deliberately no source-fixture fallback.
pub fn external_plugin_root() -> Result<PathBuf, String> {
    std::env::var_os("AIOS_OPENCLAW_PLUGIN_ROOT")
        .map(PathBuf::from)
        .ok_or_else(|| {
            "AIOS_OPENCLAW_PLUGIN_ROOT is required for external OpenClaw plugin tests".into()
        })
}

#[derive(Clone, Debug)]
pub struct ExternalPlugin {
    pub id: String,
    pub directory: PathBuf,
    pub manifest_path: PathBuf,
    pub entry: PathBuf,
    pub entry_is_convention: bool,
    pub manifest: Value,
    pub package: Value,
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map_err(|error| format!("cannot parse {} as UTF-8 JSON: {error}", path.display()))
}

fn plugin_manifests(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut pending = vec![root.to_path_buf()];
    let mut manifests = Vec::new();
    while let Some(directory) = pending.pop() {
        let mut entries = std::fs::read_dir(&directory)
            .map_err(|error| format!("cannot list {}: {error}", directory.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot list {}: {error}", directory.display()))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name();
            if name == "openclaw.plugin.json" {
                manifests.push(path);
                continue;
            }
            if name == "node_modules" || name == ".git" {
                continue;
            }
            if entry
                .file_type()
                .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
                .is_dir()
            {
                pending.push(path);
            }
        }
    }
    manifests.sort();
    Ok(manifests)
}

fn declared_entries(manifest: &Value, package: &Value) -> Vec<String> {
    let runtime = package
        .pointer("/openclaw/runtimeExtensions")
        .and_then(Value::as_array);
    if let Some(entries) = runtime {
        return entries
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    if let Some(entry) = manifest.get("entry").and_then(Value::as_str) {
        return vec![entry.to_owned()];
    }
    if let Some(entries) = package
        .pointer("/openclaw/extensions")
        .and_then(Value::as_array)
    {
        return entries
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    package
        .get("main")
        .and_then(Value::as_str)
        .map(|entry| vec![entry.to_owned()])
        .unwrap_or_default()
}

/// Locate one unmodified external plugin by manifest id. Nested duplicate
/// manifests do not create additional plugins; the package-root manifest wins.
pub fn load_external_plugin(root: &Path, id: &str) -> Result<ExternalPlugin, String> {
    if id.is_empty() {
        return Err("an external OpenClaw plugin id is required".into());
    }
    let mut matches = Vec::new();
    for manifest_path in plugin_manifests(root)? {
        let manifest = read_json(&manifest_path)?;
        if manifest.get("id").and_then(Value::as_str) != Some(id) {
            continue;
        }
        let directory = manifest_path
            .parent()
            .ok_or_else(|| format!("{} has no parent", manifest_path.display()))?
            .to_path_buf();
        let package_path = directory.join("package.json");
        let package = if package_path.is_file() {
            read_json(&package_path)?
        } else {
            Value::Null
        };
        matches.push((directory, manifest_path, manifest, package));
    }
    matches.sort_by_key(|(directory, _, _, _)| directory.components().count());
    let (directory, manifest_path, manifest, package) =
        matches.into_iter().next().ok_or_else(|| {
            format!(
                "OpenClaw plugin {id:?} was not found under {}",
                root.display()
            )
        })?;
    let mut entries = declared_entries(&manifest, &package);
    let entry_is_convention =
        entries.is_empty() && package.is_null() && directory.join("index.ts").is_file();
    if entry_is_convention {
        // workspace-isolation ships only a manifest and index.ts. This is an
        // explicit convention attempt, not a fallback for a bad declaration.
        entries.push("./index.ts".into());
    }
    if entries.len() != 1 {
        return Err(format!(
            "OpenClaw plugin {id:?} declares {} runtime entries; this host requires exactly one",
            entries.len()
        ));
    }
    let entry = directory.join(&entries[0]);
    if !entry.is_file() {
        return Err(format!(
            "OpenClaw plugin {id:?} declared entry {} does not exist",
            entry.display()
        ));
    }
    let canonical_directory = directory
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", directory.display()))?;
    let canonical_entry = entry
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", entry.display()))?;
    if !canonical_entry.starts_with(&canonical_directory) {
        return Err(format!(
            "OpenClaw plugin {id:?} entry escapes its package directory"
        ));
    }
    Ok(ExternalPlugin {
        id: id.into(),
        directory: canonical_directory,
        manifest_path,
        entry: canonical_entry,
        entry_is_convention,
        manifest,
        package,
    })
}

pub fn worker_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("node/worker.mjs")
}

pub fn external_plugin_worker_spec(
    node: &Path,
    worker: &Path,
    cwd: &Path,
    openclaw_root: &Path,
    plugin: &ExternalPlugin,
) -> WorkerSpec {
    let mut spec = plugin_worker_spec(node, worker, cwd, openclaw_root, &plugin.entry);
    spec.env.insert(
        "AIOS_OPENCLAW_PLUGIN_DIR".into(),
        plugin.directory.display().to_string(),
    );
    spec
}

pub fn plugin_worker_spec(
    node: &Path,
    worker: &Path,
    cwd: &Path,
    openclaw_root: &Path,
    plugin: &Path,
) -> WorkerSpec {
    WorkerSpec {
        program: node.to_path_buf(),
        args: vec![worker.display().to_string()],
        cwd: Some(cwd.to_path_buf()),
        env: HashMap::from([
            (
                "AIOS_OPENCLAW_ROOT".into(),
                openclaw_root.display().to_string(),
            ),
            ("AIOS_OPENCLAW_PLUGIN".into(), plugin.display().to_string()),
            (
                "DEEPSEEK_API_KEY".into(),
                "unified-adapter-m0-not-a-credential".into(),
            ),
        ]),
        startup_timeout: unified_adapter_dsh::DEFAULT_STARTUP_TIMEOUT,
        pipe_stdio: false,
    }
}

pub async fn start(
    root: impl AsRef<Path>,
    plugin_spec: WorkerSpec,
    provider_spec: WorkerSpec,
    plugin_payload: Value,
) -> unified_adapter_dsh::DshResult<DirectToolHost> {
    DirectToolHost::start(
        root,
        plugin_spec,
        provider_spec,
        &OPENCLAW_REGISTRATION,
        plugin_payload,
    )
    .await
}

pub fn mount_payload() -> Value {
    json!({})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_worker_never_inherits_the_live_model_credential() {
        let spec = plugin_worker_spec(
            Path::new("/node"),
            Path::new("/worker.mjs"),
            Path::new("/work"),
            Path::new("/openclaw"),
            Path::new("/plugin.ts"),
        );
        assert_eq!(
            spec.env["DEEPSEEK_API_KEY"],
            "unified-adapter-m0-not-a-credential"
        );
    }

    #[test]
    fn external_plugin_uses_runtime_entry_and_accepts_a_bom_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let plugin = temp.path().join("plugin-with-versioned-directory");
        std::fs::create_dir_all(plugin.join("dist")).unwrap();
        std::fs::write(plugin.join("index.ts"), "export default {}").unwrap();
        std::fs::write(plugin.join("dist/index.js"), "export default {}").unwrap();
        std::fs::write(
            plugin.join("openclaw.plugin.json"),
            b"\xef\xbb\xbf{\"id\":\"example-plugin\"}",
        )
        .unwrap();
        std::fs::write(
            plugin.join("package.json"),
            r#"{"openclaw":{"extensions":["./index.ts"],"runtimeExtensions":["./dist/index.js"]}}"#,
        )
        .unwrap();

        let selected = load_external_plugin(temp.path(), "example-plugin").unwrap();
        assert_eq!(selected.id, "example-plugin");
        assert_eq!(selected.directory, plugin.canonicalize().unwrap());
        assert_eq!(
            selected.entry,
            plugin.join("dist/index.js").canonicalize().unwrap()
        );
    }

    #[test]
    fn external_plugin_does_not_silently_replace_a_missing_runtime_entry() {
        let temp = tempfile::tempdir().unwrap();
        let plugin = temp.path().join("plugin");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("index.ts"), "export default {}").unwrap();
        std::fs::write(
            plugin.join("openclaw.plugin.json"),
            r#"{"id":"example-plugin"}"#,
        )
        .unwrap();
        std::fs::write(
            plugin.join("package.json"),
            r#"{"openclaw":{"extensions":["./index.ts"],"runtimeExtensions":["./dist/index.js"]}}"#,
        )
        .unwrap();

        let error = load_external_plugin(temp.path(), "example-plugin").unwrap_err();
        assert!(error.contains("dist/index.js"), "{error}");
        assert!(error.contains("does not exist"), "{error}");
    }

    #[test]
    fn package_free_plugin_uses_only_the_explicit_index_convention() {
        let temp = tempfile::tempdir().unwrap();
        let plugin = temp.path().join("workspace-isolation");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("index.ts"), "export default {}").unwrap();
        std::fs::write(
            plugin.join("openclaw.plugin.json"),
            r#"{"id":"workspace-isolation"}"#,
        )
        .unwrap();

        let selected = load_external_plugin(temp.path(), "workspace-isolation").unwrap();
        assert!(selected.entry_is_convention);
        assert_eq!(
            selected.entry,
            plugin.join("index.ts").canonicalize().unwrap()
        );
    }

    #[test]
    fn registration_is_a_dedicated_configuration_and_tool_contract() {
        assert_eq!(OPENCLAW_REGISTRATION.service, "openclaw.directTool");
        assert_eq!(OPENCLAW_REGISTRATION.methods.len(), 4);
        assert!(
            OPENCLAW_REGISTRATION
                .methods
                .iter()
                .all(|method| !method.sync || method.name == "register")
        );
        assert!(
            OPENCLAW_REGISTRATION
                .methods
                .iter()
                .all(|method| { method.name != "call" && method.name != "execute" })
        );
    }
}
