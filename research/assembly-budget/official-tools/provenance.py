"""Verify installed packages against the npm cache and the DSH release tag."""
import base64
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile

RELEASE = "0.2.2-rc.5"
TAG = "dsh-v" + RELEASE
COMMIT = "9c2670d3bce5275e0d1610272958121af87787bb"
PACKAGES = {
    "tool-fs": ("fs/tool-fs", "read"),
    "tool-fs-search": ("fs/tool-fs-search", "grep"),
    "tool-skill": ("skill/tool-skill", "skill"),
    "skill-office": ("skill/skill-office", None),
    "base": ("bundle/base", None),
}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def verify():
    modules = Path(os.environ["OFFM"]).resolve()
    repo = Path(os.environ["DSH_SRC"]).resolve()
    cache = Path(os.environ.get("NPM_CACHE", Path.home()/".npm")) / "_cacache/content-v2/sha512"
    lock = json.loads((modules.parent/"package-lock.json").read_text())["packages"]
    def vcs(*args):
        return subprocess.check_output(["git", "-C", repo, *args])
    assert vcs("rev-parse", TAG+"^{commit}").decode().strip() == COMMIT
    registry = vcs("show", COMMIT+":packages/bundle/base/cordis.patch.yml")
    report = {}
    for package, (directory, tool) in PACKAGES.items():
        full = "@deepseek-ai/dsh-" + package
        root = modules / full
        manifest = json.loads((root/"package.json").read_text())
        rec = lock["node_modules/" + full]
        assert manifest["name"] == full and rec["version"] == manifest["version"] == RELEASE
        assert manifest["main"] == "lib/index.js"
        if tool is not None:
            assert f"name: '{full}'".encode() in registry
            assert any(f"name: '{tool}'" in f.read_text() for f in (root/"src").glob("*.ts"))
        assert rec["integrity"].startswith("sha512-")
        digest = base64.b64decode(rec["integrity"][7:]).hex()
        compressed = (cache / digest[:2] / digest[2:4] / digest[4:]).read_bytes()
        assert hashlib.sha512(compressed).hexdigest() == digest
        js = (root/"lib/index.js").read_bytes()
        with tarfile.open(mode="r:gz", fileobj=io.BytesIO(compressed)) as archive:
            for rel in ("lib/index.js", "package.json"):
                assert archive.extractfile("package/"+rel).read() == (root/rel).read_bytes()
            sources = sorted(f for f in (root/"src").rglob("*.ts") if not f.name.endswith(".d.ts"))
            if package == "base":
                sources.append(root/"cordis.patch.yml")
            if package == "skill-office":
                sources.extend(sorted((root/"assets").glob("*/SKILL.md")))
            assert sources
            for file in sources:
                rel = file.relative_to(root).as_posix()
                assert file.read_bytes() == archive.extractfile("package/"+rel).read()
                assert file.read_bytes() == vcs("show", f"{COMMIT}:packages/{directory}/{rel}"), rel
        report[full] = dict(tool=tool, version=RELEASE, sha256=sha(js), integrity=rec["integrity"],
                            sources_checked=len(sources), directory="packages/"+directory)
    return dict(tag=TAG, commit=COMMIT, packages=report, base_sha256=sha(registry))


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("enable Python assertions")
    print(json.dumps(verify(), indent=2))
