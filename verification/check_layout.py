"""Keep a checkout or extracted source tree free of alternate host entries and application code."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
ENTRY = "host/src/main.rs"
MEMBERS = {
    "kernel": "Cargo.toml",
    "plugin-host": "host/Cargo.toml",
    "greeting-plugin": "examples/greeting-plugin/Cargo.toml",
    "plugin-sdk": "sdk/Cargo.toml",
    "plugin-macros": "sdk/macros/Cargo.toml",
}


def metadata(manifest):
    return json.loads(subprocess.check_output([
        "cargo", "metadata", "--no-deps", "--locked", "--offline",
        "--format-version", "1", "--manifest-path", manifest,
    ], cwd=ROOT))


def generated(parent, name):
    # Only prune build products at their known roots in an unpacked tree.
    return (
        (name == "target" and (parent / "Cargo.toml").is_file())
        or (name == "node_modules" and (parent / "package.json").is_file())
        or (name == "dist" and parent == ROOT)
        or (name.startswith(".rust-negative-") and parent == ROOT / "native")
        or name == "__pycache__"
    )


def sources(*, tracked_only=False):
    """Check the working files, including new code before it has been committed."""
    if (ROOT / ".git").exists():
        paths = subprocess.check_output(
            ["git", "ls-files", "--cached", "-z",
             *([] if tracked_only else ["--others", "--exclude-standard"])], cwd=ROOT,
        )
        yield from (os.fsdecode(name) for name in paths.split(b"\0") if name)
        return

    # The source exporter rejects tracked files in these output directories.
    def fail(error):
        raise error

    for base, dirs, files in os.walk(ROOT, onerror=fail):
        dirs[:] = [d for d in dirs if not generated(Path(base), d)]
        for d in dirs:
            if (Path(base) / d).is_symlink():
                raise SystemExit(f"unexpected source symlink: {Path(base) / d}")
        parent = Path(base).relative_to(ROOT)
        yield from ((parent / name).as_posix() for name in files)


def snapshot(roots, destination=None):
    """Copy working files from the index or an unpacked tree, excluding private configuration."""
    allowed = {".gitignore", "native/dylib/.gitignore", "native/dylib/.cargo/config.toml"}
    if destination:
        destination.mkdir(mode=0o700)
    for name in sources(tracked_only=True):
        path = Path(name)
        if path.parts[0] not in roots:
            continue
        if path.is_absolute() or ".." in path.parts:
            raise SystemExit(f"invalid project path: {name}")
        hidden = any(part.startswith(".") for part in path.parts)
        reserved = any(generated((ROOT / p).parent, p.name) for p in path.parents if p != Path("."))
        if (hidden and name not in allowed) or reserved:
            if not destination:
                raise SystemExit(f"unexpected path in source export: {name}")
            continue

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
                raise SystemExit(f"not a regular source file: {name}")
            if destination:
                output = destination / path
                output.parent.mkdir(parents=True, exist_ok=True)
                with output.open("xb") as stream:
                    shutil.copyfileobj(source, stream)
                output.chmod(0o755 if mode & 0o111 else 0o644)


def main() -> None:
    files = sorted(sources())
    entries = [f for f in files if Path(f).name == "main.rs" and (ROOT / f).is_file()]
    if any(path.startswith(("agent/", "research/", "sdk/agent-loop/")) for path in files):
        raise SystemExit("Keep application sources and experiments in the companion repositories")
    if entries != [ENTRY]:
        raise SystemExit(f"expected only {ENTRY}, found {entries}")

    # Keep product-specific names out of the developer commands and examples.
    for name in files:
        path = ROOT / name
        if path.name != "README.md" and not (
            name.startswith("docs/ctx-sdk/") and path.suffix in {".md", ".html"}
        ):
            continue
        if path.is_file() and re.search(r"\baios[-_ ]kernel\b", path.read_text(), re.I):
            raise SystemExit(f"{name}: use kernel for the runtime and plugin-sdk for plugin code")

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
    for workspace in [root, metadata("native/Cargo.toml"), metadata("native/dylib/Cargo.toml")]:
        for p in workspace["packages"]:
            manifest = Path(p["manifest_path"])
            if "agent" in p["features"] or any(d["name"] == "aios-agent" for d in p["dependencies"]):
                raise SystemExit(f"application dependency in {manifest}")
            binaries = [
                (target["name"], str(Path(target["src_path"]).relative_to(ROOT)))
                for target in p["targets"] if "bin" in target["kind"]
            ]
            expected = [("kernel", ENTRY)] if p["id"] == host["id"] else []
            if binaries != expected:
                raise SystemExit(f"{manifest}: expected {expected}, found {binaries}")
    print(f"Workspace: {', '.join(sorted(packages))}. Only binary: kernel ({ENTRY}).")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--snapshot"] and len(sys.argv) >= 4:
        snapshot(set(sys.argv[3:]), Path(sys.argv[2]))
    elif sys.argv[1:2] == ["--check-export"]:
        snapshot(set(sys.argv[2:]))
    elif len(sys.argv) == 1:
        main()
    else:
        raise SystemExit("unexpected layout check arguments")
