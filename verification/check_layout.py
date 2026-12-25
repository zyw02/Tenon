"""Keep the public checkout free of alternate host entries and application code."""
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
ENTRY = "host/src/main.rs"
MEMBERS = {
    "aios-kernel": "Cargo.toml",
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


def main() -> None:
    files = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"], cwd=ROOT,
    ).decode().split("\0")
    entries = [f for f in files if Path(f).name == "main.rs" and (ROOT / f).is_file()]
    if any(path.startswith(("agent/", "research/", "sdk/agent-loop/")) for path in files):
        raise SystemExit("Keep application sources and experiments in the companion repositories")
    if entries != [ENTRY]:
        raise SystemExit(f"expected only {ENTRY}, found {entries}")

    # Keep the product-specific Cargo package out of user-facing instructions.
    for name in files:
        path = ROOT / name
        if path.name != "README.md" and not (
            name.startswith("docs/ctx-sdk/") and path.suffix in {".md", ".html"}
        ):
            continue
        if path.is_file() and re.search(r"\baios[-_ ]kernel\b", path.read_text(), re.I):
            raise SystemExit(f"{name}: use the public CLI or SDK name, not the internal crate")

    root = metadata("Cargo.toml")
    packages = {p["name"]: p for p in root["packages"]}
    actual = {name: str(Path(p["manifest_path"]).relative_to(ROOT)) for name, p in packages.items()}
    if actual != MEMBERS:
        raise SystemExit(f"unexpected core workspace: {actual}")
    defaults = {name for name, p in packages.items() if p["id"] in root["workspace_default_members"]}
    if defaults != {"plugin-host", "plugin-sdk", "aios-kernel"}:
        raise SystemExit(f"unexpected default packages: {defaults}")
    if any(dep["kind"] is None for dep in packages["aios-kernel"]["dependencies"]):
        raise SystemExit("the kernel must build without runtime dependencies")
    demo = packages["greeting-plugin"]
    if any(dep["name"] == demo["name"] for p in packages.values() for dep in p["dependencies"]):
        raise SystemExit("the demonstration plugin must stay independent of the default build")
    if any("example" in t["kind"] or "bin" in t["kind"] for t in demo["targets"]):
        raise SystemExit("the demonstration plugin must be a library with tests")
    host = packages["plugin-host"]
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
    main()
