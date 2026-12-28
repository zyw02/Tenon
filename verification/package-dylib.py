#!/usr/bin/env python3
"""Package the independent Rust plugin exercise. Never include an arbitrary target tree."""
from __future__ import annotations
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shutil
import subprocess
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

SDK = runpy.run_path(str(Path(__file__).with_name("package-sdk.py")))
ROOT = SDK["ROOT"]

def assemble(destination: Path, runtime: Path) -> None:
    SDK["stage"](destination, dylib=True)
    out = destination / "runtime"
    out.mkdir()
    profile = runtime / "plugins/profiles/lab/profile.json"
    if not profile.is_file():
        profile = runtime / "plugins/profiles/lab/cordis.json"
    if not profile.is_file():
        profile = runtime / "plugins/allowed-plugins.json"
    deps = [runtime / "kernel", runtime / "libplugin_abi.so", runtime / "libplugin_sdk.rlib",
            runtime / "libplugin_contracts.rlib", runtime / "compiler.json",
            profile]
    std, = runtime.glob("libstd-*.so")
    deps.append(std)
    for target in ("unit-a", "unit-b", "unit-b2", "unit-flow", "unit-guard", "guard2",
                   "rejected", "rejected_guard"):
        deps.extend(runtime / "plugins" / (target + suffix)
                    for suffix in (".so", ".approved.json", ".plugin.json"))
    for p in (runtime / "metadata").iterdir():
        if not re.fullmatch(r"libplugin_entry\.so|libplugin_author\.rlib|lib(?:plugin_macros|serde_derive|tokio_macros)-[0-9a-f]+\.so|lib(?:serde|serde_json|serde_core|tokio|pin_project_lite|itoa|zmij|memchr|bytes|libc|mio|signal_hook_registry|errno|socket2)-[0-9a-f]+\.rmeta", p.name):
            raise ValueError(f"unexpected dev metadata {p.name}")
        deps.append(p)
    for src in deps:
        if src.is_symlink() or not src.is_file() or not src.resolve().is_relative_to(runtime):
            raise ValueError(f"bad input {src}")
        target = out / src.relative_to(runtime)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, target)
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    for name in ("COPYRIGHT-library.html", "COPYRIGHT.html", "licenses"):
        source = sysroot / "share/doc/rust" / name
        target = out / "licenses" / name
        target.parent.mkdir(exist_ok=True)
        if source.is_file():
            shutil.copyfile(source, target)
        else:
            shutil.copytree(source, target)
    compiler = json.loads((out / "compiler.json").read_text())
    for key, name in [("abi", "libplugin_abi.so"), ("sdk", "libplugin_sdk.rlib"),
                      ("contract", "libplugin_contracts.rlib")]:
        if hashlib.sha256((out / name).read_bytes()).hexdigest() != compiler[key]:
            raise ValueError("mixed SDK and runtime")
    env = os.environ.copy()
    for k in ("PLUGIN_SDK_HOME", "PLUGIN_SDK_TARGET", "AIOS_LAB_HOME", "AIOS_LAB_CARGO_TARGET", "NODE_PATH"):
        env.pop(k, None)
    env["PLUGIN_SDK_HOME"] = str(out)
    subprocess.run(["python3", "-B", ROOT / "sdk/interop/tests/lab.py"], cwd=destination, env=env, check=True)
    subprocess.run(["node","sdk/interop/tests/cordis.mjs"], cwd=destination, env=env, check=True)
    SDK["checksums"](destination)

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output",type=Path)
    parser.add_argument("--runtime",type=Path,required=True)
    args = parser.parse_args()
    dest = args.output.resolve()
    dest.parent.mkdir(parents=True,exist_ok=True)
    for target in [dest, Path(str(dest)+".zip"), Path(str(dest)+".zip.sha256")]:
        if target.exists():
            raise FileExistsError(target)
    with TemporaryDirectory(dir=dest.parent, prefix=".kit-") as scratch:
        staged = Path(scratch) / dest.name
        assemble(staged, args.runtime.resolve(strict=True))
        archive = Path(str(staged)+".zip")
        with ZipFile(archive,"w",compression=ZIP_DEFLATED) as bundle:
            for p in sorted(staged.rglob("*")):
                if p.is_file():
                    item = ZipInfo(p.relative_to(staged.parent).as_posix(), (2026, 12, 23, 0, 0, 0))
                    item.create_system = 3
                    item.external_attr = (0o100755 if os.access(p, os.X_OK) else 0o100644) << 16
                    bundle.writestr(item, p.read_bytes(), compress_type=ZIP_DEFLATED)
        with ZipFile(archive) as bundle:
            if bundle.testzip() is not None:
                raise ValueError("damaged bundle")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        staged.rename(dest)
        archive.rename(dest.parent / archive.name)
        (dest.parent / (archive.name+".sha256")).write_text(f"{digest}  {archive.name}\n")
        print(f"{digest}  {archive.name}")

if __name__ == "__main__":
    main()
