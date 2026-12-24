"""Fail if a documented ctx method disappears in either Rust build.

Uses the public rustdoc output (after macro expansion) from the two workspaces.
The test complements the executable examples. It cannot prove that two types
or two methods have identical behavior. Also verify that the public SDK root
and prelude both export Get. The same plugin source exercises both lookup
forms in the resident and dynamic hosts (portable.rs and late_init.py).
"""
from pathlib import Path
import argparse
import html
import os
import re
import subprocess

ROOT = Path(__file__).resolve().parents[3]
PHASES = {"Setup", "Call", "Cleanup"}


def surface(directory, name):
    pages = [p for p in (directory / name).rglob("struct.Ctx.html")
             if 'id="implementations-list"' in p.read_text()]
    if not pages:
        raise SystemExit(f"no public rustdoc page for {name}::Ctx under {directory}")
    methods = {}
    for page in pages:
        text = page.read_text().split('id="implementations-list"', 1)[1]
        text = re.split('id="(?:trait-implementations|synthetic-implementations|blanket-implementations)"', text)[0]
        phases = set()
        for ident, markup in re.findall(r'<section id="([^"]+)"[^>]*>(.*?)</section>', text, re.S):
            signature = html.unescape(re.sub(r'<[^>]+>', '', markup))
            if ident.startswith("impl-"):
                phases = PHASES.intersection(re.findall(r"\b\w+\b", signature)) or PHASES
            elif ident.startswith("method."):
                method = ident[7:].split("-")[0]
                for phase in phases:
                    methods[phase, method] = bool(re.search(r"\basync\s+fn\b", signature))
    if not methods:
        raise SystemExit("rustdoc did not expose any inherent methods")
    return methods


def check_get_export(directory):
    # The stable name is the real crate. A pub use in the prelude links to it.
    prelude = (directory / "plugin_sdk/prelude/index.html").read_text()
    if 'id="reexport.Get"' not in prelude or 'href="../trait.Get.html"' not in prelude:
        raise SystemExit("plugin_sdk::prelude no longer exports Get")
    page = (directory / "plugin_sdk/trait.Get.html").read_text()
    text = html.unescape(re.sub(r"<[^>]+>", "", page))
    phases = {p or "Call" for p in re.findall(
        r"impl Get for Ctx<'_(?:, (Setup|Call|Cleanup))?>", text)}
    if "fn get<" not in text or phases != PHASES:
        raise SystemExit(f"plugin_sdk missing Get for {sorted(PHASES - phases)}")


def check(resident, image):
    required = {("Call", x) for x in ("emit", "parallel", "serial", "bail", "waterfall",
            "waterfall_async", "publish", "subscribe", "task_scope", "set", "isolate")}
    required |= {(p, x) for p in ("Setup", "Call") for x in ("inject", "plugin", "on",
            "once", "plugin_async", "inject_async", "effect", "effect_async")}
    required |= {("Setup", x) for x in ("provide", "child", "provide_factory")}
    required |= {(phase, "config_snapshot") for phase in PHASES}
    required |= {(p, x) for p in PHASES for x in ("get_named", "get_group")}
    missing = required - resident.keys() | (resident.keys() - image.keys())
    extra = image.keys() - resident.keys()
    different = {k for k in image.keys() & resident.keys() if image[k] != resident[k]}
    published = set(re.findall(r'^### ctx\.(\w+)$', (ROOT / 'docs/ctx-sdk/ctx.md').read_text(), re.M))
    absent = ({k for _, k in resident.keys() | image.keys()} | {"get"}) - published
    for phase in ("Setup", "Call", "Cleanup"):
        names = sorted(k for p, k in resident.keys() & image.keys() if p == phase)
        print(f"{phase} ({len(names)})", ", ".join(names))
    if missing or extra or different or absent:
        raise SystemExit(f"missing {sorted(missing)}, image-only {sorted(extra)}, "
                         f"async differences {sorted(different)}, undocumented {sorted(absent)}")
    common = resident.keys() & image.keys()
    print(f"Shared inherent ctx methods: {len({m for _,m in common})} names, "
          f"{len(common)} method/phase combinations.")
    print("ctx.get: available via plugin_sdk::prelude::* and plugin_sdk::Get "
          "in Setup, Call and Cleanup (contract keys only during cleanup).")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--doc", type=Path, help="reuse an existing combined cargo doc directory")
    args = parser.parse_args()
    docs = args.doc
    if not docs:
        target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target" / "ctx-surface")).resolve()
        for directory, package in (("sdk", "plugin-sdk"),
                                   ("native/dylib", "plugin-abi")):
            subprocess.run(["cargo", "doc", "--locked", "--offline", "--no-deps",
                            "--all-features", "-p", package, "--target-dir", target],
                           check=True, cwd=ROOT / directory)
        docs = target / "doc"
    check_get_export(docs)
    check(surface(docs, "plugin_sdk"), surface(docs, "plugin_abi"))
