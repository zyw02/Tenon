"""Keep the public kernel checkout free of alternate host entry points."""
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
ENTRY = "host/src/main.rs"


def main() -> None:
    files = subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT).decode().split("\0")
    entries = [f for f in files if Path(f).name == "main.rs"]
    if any(path.startswith(("agent/", "research/", "sdk/agent-loop/")) for path in files):
        raise SystemExit("Keep application sources and experiments in the companion repositories")
    if entries != [ENTRY]:
        raise SystemExit(f"expected only {ENTRY}, found {entries}")
    # Cargo can also create executables via [[bin]] or src/bin/<name>.rs.
    # The bridge tools and the independent SDK consumer are separate packages.
    for manifest in (
        "Cargo.toml", "sdk/Cargo.toml", "native/Cargo.toml",
        "native/dylib/Cargo.toml", "host/Cargo.toml",
    ):
        metadata = json.loads(subprocess.check_output([
            "cargo", "metadata", "--no-deps", "--locked", "--offline",
            "--format-version", "1", "--manifest-path", manifest,
        ], cwd=ROOT))
        for package in metadata["packages"]:
            if "agent" in package["features"] or any(
                dep["name"] == "aios-agent" for dep in package["dependencies"]
            ):
                raise SystemExit(f"application dependency in {manifest}")
        binaries = [
            (target["name"], str(Path(target["src_path"]).relative_to(ROOT)))
            for package in metadata["packages"]
            for target in package["targets"] if "bin" in target["kind"]
        ]
        expected = [("plugin-host", ENTRY)] if manifest == "host/Cargo.toml" else []
        if binaries != expected:
            raise SystemExit(f"{manifest}: expected {expected}, found {binaries}")
    print(f"plugin-host: {ENTRY}")


if __name__ == "__main__":
    main()
