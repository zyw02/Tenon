"""Prepare standalone source subsets without changing the checkout's workspace."""

from pathlib import Path
import json
import re
import shutil
import subprocess
import tomllib


def reduce_workspace(directory: Path, *, sdk: bool) -> None:
    """Keep only shipped members and prune their lock from the full revision."""
    manifest = directory / "Cargo.toml"
    text = manifest.read_text()
    # Preserve package settings, dependencies and excludes verbatim. Cargo
    # cannot parse a workspace referring to omitted members, even with -p.
    for key, value in (("members", '["sdk"]' if sdk else '[]'),
                       ("default-members", '[".", "sdk"]' if sdk else '["."]')):
        text, count = re.subn(rf"^{key} = \[.*\]$", f"{key} = {value}", text, flags=re.M)
        if count != 1:
            raise ValueError(f"expected a single workspace {key} in {manifest}")
    manifest.write_text(text)

    prune_lock(directory)


def prune_lock(directory: Path) -> None:
    """Ask Cargo to remove omitted members, never to select new packages."""
    lock = directory / "Cargo.lock"

    def pinned():
        return {(p["name"], p["version"], p.get("source"), p.get("checksum"))
                for p in tomllib.loads(lock.read_text())["package"]}

    original = pinned()
    subprocess.run(["cargo", "tree", "--workspace", "--offline", "--depth", "0"],
                   cwd=directory, check=True, stdout=subprocess.DEVNULL)
    if not pinned() <= original:
        raise ValueError("reduced workspace introduced a dependency absent from the release lock")


def isolated_host(directory: Path) -> Path:
    """Build the existing host with the path identity of a standalone host.

    Before the workspace merge, local dependencies outside host/ used an
    absolute Cargo package identity. Recreate that boundary in a temporary
    manifest only. All source files, settings and versions come from the
    current checkout. The caller still checks the complete ABI library digest.
    """
    root = Path(__file__).resolve().parents[1]
    host = root / "host"
    text = (host / "Cargo.toml").read_text()
    for dep in tomllib.loads(text)["dependencies"].values():
        if isinstance(dep, dict) and "path" in dep:
            path = dep["path"]
            text = text.replace(f'path = "{path}"',
                                "path = " + json.dumps(str((host / path).resolve())))
    common = (root / "Cargo.toml").read_text().split("[workspace.dependencies]", 1)[1]
    manifest = directory / "Cargo.toml"
    manifest.write_text(text + '\n[workspace]\nresolver = "3"\n\n[workspace.dependencies]' + common)
    (directory / "src").symlink_to(host / "src", target_is_directory=True)
    shutil.copyfile(root / "Cargo.lock", directory / "Cargo.lock")
    prune_lock(directory)
    return manifest
