"""Keep a checkout or extracted source tree free of alternate host entries and application code."""
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import sys
import tarfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
ENTRY = "host/src/main.rs"
LOCAL_FILES = {"credentials", "credentials.toml", "npmrc", ".npmrc"}
HIDDEN_INPUTS = {".gitignore", "native/dylib/.gitignore", "native/dylib/.cargo/config.toml"}
HIDDEN_INPUTS.update({
    "bridge/plugins/discovery-kubernetes/.gitignore",
    "bridge/plugins/discovery-kubernetes/.sdk/Cargo.toml",
    "bridge/plugins/discovery-kubernetes/.sdk/build.rs",
    "bridge/plugins/discovery-kubernetes/.sdk/lib.rs",
})
INPUTS = "verification/inputs.toml"
BOOTSTRAP = {INPUTS, "verify", "verification/check_layout.py", "verification/suites.sh",
             "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ENTRY, "src/lib.rs"} | HIDDEN_INPUTS
MEMBERS = {
    "kernel": "Cargo.toml",
    "plugin-host": "host/Cargo.toml",
    "greeting-plugin": "examples/greeting-plugin/Cargo.toml",
    "plugin-sdk": "sdk/Cargo.toml",
    "plugin-macros": "sdk/macros/Cargo.toml",
}
ADAPTER_FIXTURES = {
    f"adapter/ecosystems/claude-code/tests/fixtures/{name}/.claude-plugin/plugin.json"
    for name in ("dice-tool", "middleware-probe")
}
ADAPTER_INPUTS = ADAPTER_FIXTURES | {
    "adapter/Cargo.toml", "adapter/Cargo.lock", "adapter/README.md", "adapter/interop/Cargo.toml",
    "adapter/interop/node/test/interop.test.mjs", "adapter/interop/tests/protocol_contract.rs",
    "adapter/interop/tests/public_api.rs",
    "adapter/ecosystems/dsh/Cargo.toml", "adapter/ecosystems/openclaw/Cargo.toml",
    "adapter/ecosystems/claude-code/Cargo.toml",
    "adapter/ecosystems/dsh/tests/fixtures/service-mirror.test.mjs",
    "adapter/ecosystems/dsh/tests/fixtures/mock-llm.test.mjs",
    "adapter/ecosystems/dsh/tests/fixtures/profile-overlay.test.mjs",
    "adapter/ecosystems/dsh/tests/fixtures/tool-root-sync.test.mjs",
    "adapter/ecosystems/dsh/tests/fixtures/red-8x8.png",
    "adapter/ecosystems/dsh/tests/sdk-minimal-fs-local.rs",
    "adapter/ecosystems/dsh/tests/sdk-minimal-read-image.rs",
    "adapter/ecosystems/dsh/tests/sdk-minimal-service-sync.rs",
    "adapter/ecosystems/dsh/tests/sdk-minimal-tool-bash.rs",
    "adapter/ecosystems/dsh/tests/sdk-minimal-tool-registry-native.rs",
    "adapter/ecosystems/dsh/tests/sdk-minimal-tool-fs.rs",
    "adapter/ecosystems/openclaw/tests/correlation-id-generator.rs",
    "adapter/ecosystems/claude-code/tests/dice-tool.rs",
}


def check_user_paths():
    for key, value in os.environ.items():
        if not value or key.lower() not in {"cargo_home", "rustup_home", "npm_config_cache",
                                           "npm_config_userconfig", "npm_config_globalconfig"}:
            continue
        path = (ROOT / value).resolve()
        if path.is_relative_to(ROOT) and not path.is_relative_to(ROOT / "target"):
            raise SystemExit(f"Use {key} under target/ or outside the source tree")
    if "TMPDIR" in os.environ and sys.argv[1:2] != ["--export"]:
        tmp = Path(os.environ["TMPDIR"]).resolve()
        home = Path(os.getenv("CARGO_HOME") or Path.home() / ".cargo").resolve()
        for parent in (tmp, *tmp.parents):
            config = parent / ".cargo"
            if config.resolve() != home and any((config / n).exists() for n in ("config", "config.toml")):
                raise SystemExit(f"Set TMPDIR outside the Cargo project at {parent}")


def metadata(manifest):
    value = json.loads(subprocess.check_output([
        "cargo", "metadata", "--no-deps", "--locked", "--offline",
        "--format-version", "1", "--manifest-path", manifest,
    ], cwd=ROOT))
    if value.get("build_directory", value["target_directory"]) != value["target_directory"]:
        raise SystemExit("Use CARGO_TARGET_DIR without a separate build.build-dir")
    return value


def generated_dir(path):
    # Mirror the checkout's known build directories, not every directory named target.
    parent = path.parent.as_posix()
    if path.name == ".venv" or (parent == "native" and path.name.startswith(".rust-negative-")):
        return True
    if path.name == "target":
        return parent in {".", "adapter", "host", "sdk", "sdk/consumer", "native", "native/dylib",
                          "bridge", "bridge/compat5", "bridge/values",
                          "bridge/plugins/discovery-kubernetes", "verification/concurrency",
                          "verification/native-composition"} or bool(re.fullmatch("sdk/interop/[^/]+", parent))
    if path.name == "node_modules":
        return parent in {"sdk/cordis", "verification/concurrency/cordis-sdk"}
    if path.name == "__pycache__":
        return parent in {"verification", "verification/concurrency", "verification/distributed-profile", "tools"} or any(
            path.is_relative_to(prefix) for prefix in ("bridge", "sdk/interop", "native/dylib")
        )
    return False


def generated_file(path):
    if path.parent == Path("dist"):
        return path.suffix in {".so", ".json"}
    if path.parent.parent == Path("dist"):
        return path.suffix == ".so" or path.name == "plugin.json"
    return False


def snapshot_input(path):
    """Exclude local configuration only when copying, never when counting entries."""
    if path.name in LOCAL_FILES:
        return False
    if path.as_posix() in HIDDEN_INPUTS or path.as_posix() in ADAPTER_FIXTURES:
        return True
    return not any(part.startswith(".") for part in path.parts)


def regular(path, *, deleted=False):
    file = ROOT / path
    if file.is_symlink() or file.resolve() != file:
        raise SystemExit(f"unexpected source symlink: {path}")
    try:
        info = file.lstat()
    except FileNotFoundError:
        if deleted and path.as_posix() not in BOOTSTRAP:
            return None
        raise SystemExit(f"missing source file: {path}") from None
    if not stat.S_ISREG(info.st_mode):
        raise SystemExit(f"expected a regular source file: {path}")
    return path.as_posix()


def sources():
    """Use Git's own ignore rules in a checkout, and filter local caches in loose sources."""
    if (ROOT / ".git").exists():
        # A working tree may contain unstaged deletions. Check redirections
        # first and never relax the index snapshot or a committed archive.
        deleted = set(subprocess.check_output(
            ["git", "ls-files", "--deleted", "-z"], cwd=ROOT,
        ).split(b"\0"))
        data = subprocess.check_output(
            ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"], cwd=ROOT,
        )
        for name in data.split(b"\0")[:-1]:
            source = regular(Path(os.fsdecode(name)), deleted=name in deleted)
            if source is not None:
                yield source
        return

    # Unclassified hidden directories still count for the single-entry check.
    def fail(error):
        raise error

    for base, dirs, files in os.walk(ROOT, onerror=fail):
        parent = Path(base).relative_to(ROOT)
        dirs[:] = [d for d in dirs if not generated_dir(parent / d)]
        for d in dirs:
            if (Path(base) / d).is_symlink():
                raise SystemExit(f"unexpected source symlink: {parent / d}")
        for name in files:
            if not generated_file(parent / name):
                yield regular(parent / name)


def project_path(name, mode, roots):
    path = Path(name)
    if not path.parts or path.is_absolute() or ".." in path.parts:
        raise SystemExit(f"invalid project path: {name}")
    if mode not in (b"100644", b"100755"):
        raise SystemExit(f"not a regular Git file: {name}")
    if path.parts[0] not in roots:
        raise SystemExit(f"unclassified project input: {name} (update project roots in verify)")
    hidden = any(part.startswith(".") for part in path.parts)
    outputs = {"target", "node_modules", "dist", "__pycache__"}
    if (path.name in LOCAL_FILES or (hidden and name not in HIDDEN_INPUTS and name not in ADAPTER_FIXTURES)
            or not outputs.isdisjoint(path.parts)):
        raise SystemExit(f"unexpected project path: {name}")
    return path


def check_inputs(names, roots, read_manifest):
    paths = set(names)
    if INPUTS not in paths:
        raise SystemExit(f"missing project input: {INPUTS}")
    manifest = tomllib.loads(read_manifest().decode("utf-8"))
    required = BOOTSTRAP | set(MEMBERS.values())
    present = {name.split("/", 1)[0] for name in paths}
    if "adapter" in present:
        required.update(ADAPTER_INPUTS)
    if not manifest:
        raise SystemExit("empty verification inputs")
    for directory, names in manifest.items():
        if not isinstance(names, list) or not names or not all(isinstance(n, str) and n for n in names):
            raise SystemExit(f"invalid verification inputs for {directory}")
        required.update((Path(directory) / name).as_posix() for name in names)
    # The adapter workspace is optional as a whole, never file by file.
    missing = required.difference(paths) | (set(roots) - {"adapter"} - present)
    if missing:
        raise SystemExit("missing project input: " + ", ".join(sorted(missing)))


def snapshot(roots, destination):
    """Read the current contents of tracked files, never copying local credentials."""
    indexed = (ROOT / ".git").exists()
    if indexed:
        records = subprocess.check_output(
            ["git", "ls-files", "--stage", "-z"], cwd=ROOT,
        )
        files = []
        for row in records.split(b"\0")[:-1]:
            meta, name = row.split(b"\t", 1)
            mode, _, stage = meta.split()
            if stage != b"0":
                raise SystemExit("resolve conflicting files before verification")
            files.append(project_path(os.fsdecode(name), mode, roots))
    else:
        files = []
        for name in sources():
            if snapshot_input(Path(name)):
                files.append(project_path(name, b"100644", roots))

    destination.mkdir(mode=0o700)
    for path in files:
        # A tracked directory may have been replaced after the index was read.
        # Open every component relative to its parent, never following a link.
        with ExitStack() as stack:
            parent = os.open(ROOT, os.O_DIRECTORY)
            stack.callback(os.close, parent)
            for part in path.parts[:-1]:
                parent = os.open(part, os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
                stack.callback(os.close, parent)
            fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
            source = stack.enter_context(os.fdopen(fd, "rb"))
            mode = os.fstat(fd).st_mode
            if not stat.S_ISREG(mode):
                raise SystemExit(f"not a regular source file: {path}")
            output = destination / path
            output.parent.mkdir(parents=True, exist_ok=True)
            with output.open("xb") as stream:
                shutil.copyfileobj(source, stream)
            output.chmod(0o755 if mode & 0o111 else 0o644)
    check_inputs((p.as_posix() for p in files), roots, (destination / INPUTS).read_bytes)


def export_source(roots):
    """Validate one immutable tree. Publish only after reading back the completed archive."""
    command = ["git", "--no-replace-objects"]

    def git(*args):
        return subprocess.check_output([*command, *args], cwd=ROOT)

    if Path(os.fsdecode(git("rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve() != ROOT:
        raise SystemExit("run source in the project checkout")
    revision = git("rev-parse", "--verify", "HEAD^{commit}").strip().decode("ascii")
    if subprocess.call([*command, "diff", "--no-ext-diff", "--quiet", revision, "--"], cwd=ROOT):
        raise SystemExit("commit tracked changes before exporting")
    expected = {}
    for row in git("ls-tree", "-rz", revision).split(b"\0")[:-1]:
        meta, name = row.split(b"\t", 1)
        mode, _, oid = meta.split()
        path = project_path(os.fsdecode(name), mode, roots)
        expected[f"kernel/{path}"] = (oid.decode("ascii"), mode == b"100755")
    files = sorted(name.removeprefix("kernel/") for name in expected)
    check_inputs(files, roots, lambda: git("cat-file", "blob", f"{revision}:{INPUTS}"))
    check_names(files)
    # Use exactly the permitted roots found in this commit, independent of the working tree.
    archive_roots = sorted({name.split("/", 1)[0] for name in files})
    if not expected["kernel/verify"][1]:
        raise SystemExit("expected executable verify in the commit")

    output = ROOT / "target"
    output.mkdir(exist_ok=True)
    dest = "kernel-source.tar"
    temp = ".kernel-source-" + secrets.token_hex(12)
    with ExitStack() as stack:
        directory = os.open(output, os.O_DIRECTORY | os.O_NOFOLLOW)
        stack.callback(os.close, directory)
        fd = os.open(temp, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=directory)
        try:
            with os.fdopen(fd, "w+b") as stream:
                subprocess.run([*command, "-c", "tar.umask=0022", "archive",
                                "--format=tar", "--prefix=kernel/",
                                revision, "--", *archive_roots], cwd=ROOT, stdout=stream, check=True)
                os.fsync(stream.fileno())
                stream.seek(0)
                with tarfile.open(fileobj=stream, mode="r:") as archive:
                    if archive.pax_headers.get("comment") != revision:
                        raise SystemExit("archive revision differs from the requested commit")
                    for entry in archive:
                        if entry.isdir():
                            if entry.mode != 0o755:
                                raise SystemExit(f"invalid directory permissions: {entry.name}")
                            continue
                        if not entry.isfile() or entry.name not in expected:
                            raise SystemExit(f"invalid archive entry: {entry.name}")
                        oid, executable = expected.pop(entry.name)
                        blob = hashlib.new("sha1" if len(oid) == 40 else "sha256", usedforsecurity=False)
                        blob.update(f"blob {entry.size}\0".encode("ascii"))
                        with archive.extractfile(entry) as data:
                            for chunk in iter(lambda: data.read(65536), b""):
                                blob.update(chunk)
                        if blob.hexdigest() != oid or entry.mode != (0o755 if executable else 0o644):
                            raise SystemExit(f"archive differs from commit: {entry.name}")
                        name = entry.name.removeprefix("kernel/")
                        with archive.extractfile(entry) as data:
                            content = data.read()
                        check_component_name(name, content)
                        if is_manual(name):
                            check_manual(name, content.decode("utf-8"))
                if expected:
                    raise SystemExit(f"missing archive entry: {min(expected)}")
                stream.seek(0)
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            os.replace(temp, dest, src_dir_fd=directory, dst_dir_fd=directory)
        finally:
            try:
                os.unlink(temp, dir_fd=directory)
            except FileNotFoundError:
                pass
    print(f"{revision}\n{digest}  target/{dest}")


def check_names(files):
    entries = [f for f in files if Path(f).name == "main.rs"]
    if any(path.startswith(("agent/", "research/", "sdk/agent-loop/")) for path in files):
        raise SystemExit("Keep application sources and experiments in the companion repositories")
    if entries != [ENTRY]:
        raise SystemExit(f"expected only {ENTRY}, found {entries}")


def check_component_name(name, data):
    forbidden = rb"aios(?:-|_bridge|_kernel|bridge|_native\b)"
    if re.search(forbidden, os.fsencode(name), re.I) or re.search(forbidden, data, re.I):
        raise SystemExit(f"obsolete component prefix in {name}")


def is_manual(name):
    path = Path(name)
    return path.name == "README.md" or (
        name.startswith("docs/ctx-sdk/") and path.suffix in {".md", ".html"}
    )


def check_manual(name, text):
    if re.search(r"\baios[-_ ]kernel\b", text, re.I):
        raise SystemExit(f"{name}: use kernel for the runtime and plugin-sdk for plugin code")


def main() -> None:
    files = sorted(sources())
    check_names(files)
    # Cargo auto-discovers tests. Check the inventory before missing tests can silently disappear.
    check_inputs(files, (), (ROOT / INPUTS).read_bytes)
    for name in files:
        content = (ROOT / name).read_bytes()
        check_component_name(name, content)
        if is_manual(name):
            check_manual(name, content.decode("utf-8"))

    root = metadata("Cargo.toml")
    packages = {p["name"]: p for p in root["packages"]}
    actual = {name: str(Path(p["manifest_path"]).relative_to(ROOT)) for name, p in packages.items()}
    if actual != MEMBERS:
        raise SystemExit(f"unexpected core workspace: {actual}")
    defaults = {name for name, p in packages.items() if p["id"] in root["workspace_default_members"]}
    if defaults != {"plugin-host", "plugin-sdk", "kernel"}:
        raise SystemExit(f"unexpected default packages: {defaults}")
    core = packages["kernel"]
    libraries = [(t["name"], Path(t["src_path"])) for t in core["targets"] if "lib" in t["kind"]]
    if libraries != [("kernel", ROOT / "src/lib.rs")]:
        raise SystemExit(f"unexpected kernel library: {libraries}")
    core_deps = [dep for dep in packages["plugin-sdk"]["dependencies"] if dep["name"] == "kernel"]
    if len(core_deps) != 1 or core_deps[0]["rename"] or core_deps[0].get("path") != str(ROOT):
        raise SystemExit("plugin-sdk must depend directly on the kernel library at the workspace root")
    if any(dep["kind"] is None for dep in core["dependencies"]):
        raise SystemExit("the kernel must build without runtime dependencies")
    demo = packages["greeting-plugin"]
    if any(dep["name"] == demo["name"] for p in packages.values() for dep in p["dependencies"]):
        raise SystemExit("the demonstration plugin must stay independent of the default build")
    if any("example" in t["kind"] or "bin" in t["kind"] for t in demo["targets"]):
        raise SystemExit("the demonstration plugin must be a library with tests")
    host = packages["plugin-host"]
    if any(t["doc"] and "bin" in t["kind"] for t in host["targets"]):
        raise SystemExit("the CLI must leave doc/kernel/index.html to the kernel library")
    if not any("lib" in t["kind"] and Path(t["src_path"]) == ROOT / "host/src/lib.rs"
               for t in host["targets"]):
        raise SystemExit("missing embeddable host library")

    # Cargo reports every member, including siblings of --manifest-path.
    # Check each workspace once. Attribute every target to its actual owner.
    workspaces = [root, metadata("native/Cargo.toml"), metadata("native/dylib/Cargo.toml")]
    if "adapter/Cargo.toml" in files:
        adapter = metadata("adapter/Cargo.toml")
        if Path(adapter["workspace_root"]) != ROOT / "adapter":
            raise SystemExit("adapter must be an independent workspace")
        actual = {Path(p["manifest_path"]).relative_to(ROOT).as_posix() for p in adapter["packages"]}
        for name in ADAPTER_INPUTS:
            if name.endswith("/Cargo.toml") and name != "adapter/Cargo.toml" and name not in actual:
                raise SystemExit(f"missing adapter workspace member: {name}")
        workspaces.append(adapter)
    for workspace in workspaces:
        for p in workspace["packages"]:
            manifest = Path(p["manifest_path"])
            if "agent" in p["features"] or any(
                d["name"].split("-") in (["agent"], ["aios", "agent"]) for d in p["dependencies"]
            ):
                raise SystemExit(f"application dependency in {manifest}")
            binaries = [
                (target["name"], str(Path(target["src_path"]).relative_to(ROOT)))
                for target in p["targets"] if "bin" in target["kind"]
            ]
            expected = [("kernel", ENTRY)] if p["id"] == host["id"] else []
            if binaries != expected:
                raise SystemExit(f"{manifest}: expected {expected}, found {binaries}")
    for location, expected in [
        ("native", "native"), ("bridge", "bridge"), ("bridge/compat5", "bridge-compat5"),
        ("bridge/values", "bridge-values"),
        ("bridge/plugins/discovery-kubernetes", "discovery-kubernetes")
    ]:
        data = metadata(f"{location}/Cargo.toml")
        root_package = str(ROOT / location / "Cargo.toml")
        if not any(p["manifest_path"] == root_package and p["name"] == expected for p in data["packages"]):
            raise SystemExit(f"expected {expected} in {location}")
    print(f"Workspace: {', '.join(sorted(packages))}. Only binary: kernel ({ENTRY}).")


if __name__ == "__main__":
    check_user_paths()
    if sys.argv[1:2] == ["--snapshot"] and len(sys.argv) >= 4:
        snapshot(sys.argv[3:], Path(sys.argv[2]))
    elif sys.argv[1:2] == ["--export"] and len(sys.argv) >= 3:
        export_source(sys.argv[2:])
    elif len(sys.argv) == 1:
        main()
    else:
        raise SystemExit("unexpected layout check arguments")
