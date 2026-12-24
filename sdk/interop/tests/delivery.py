"""Exercise the actual two-file delivery boundary, optionally across two source builds."""
import argparse
from copy import deepcopy
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import lab
from scoped_memory import Session


def rejection_checks(app, inbox, name, digest):
    image, path = lab.package_files(inbox, name)
    doc = lab.read(path)

    def snapshot():
        return {file.name: lab.sha(file) for file in app.images.iterdir() if file.is_file()}

    previous = snapshot()

    def reject(message):
        try:
            lab.approve(inbox, name, digest, False, app.images, app.profile)
        except RuntimeError as exc:
            lab.require(message in str(exc), exc)
        else:
            raise AssertionError(f"accepted invalid package: {message}")
        lab.require(snapshot() == previous, "rejection changed installed files or authorizations")

    for key in doc["dylib"]["compatibility"]:
        invalid = deepcopy(doc)
        invalid["dylib"]["compatibility"][key] = "a" * 64
        lab.write_json(path, invalid)
        reject(key + " mismatch")
    lab.write_json(path, dict(doc, package="another-package"))
    reject("package must match")
    lab.write_json(path, dict(doc, provide="forged-service"))
    reject("binding mismatch")
    # Public method names alone cannot distinguish these two signatures.
    invalid = deepcopy(doc)
    invalid["dylib"]["description"]["provide"][0]["signatures"]["greet"] = "bool -> Result<String>"
    lab.write_json(path, invalid)
    reject("binding mismatch")
    lab.write_json(path, dict(doc, dylib=dict(doc["dylib"], shared=True)))
    reject("invalid plugin.json dylib")
    lab.write_json(path, dict(doc, dylib=dict(doc["dylib"], sha256="0" * 64)))
    reject("does not match the approved .so")
    path.write_text('{"id":"one","id":"two"}')
    reject("duplicate JSON field")
    path.unlink()
    reject("expected a regular file")
    lab.write_json(path, doc)
    original = image.read_bytes()
    image.write_bytes(original + b"mismatched package")
    reject("unapproved artifact digest")
    image.write_bytes(original)
    print("Rejected incompatible builds, invalid manifests and modified bytes without changing the installation")


def run(work, author, sdk):
    cli = [sys.executable, "-B", author / "sdk/interop/lab.py"]
    env = dict(os.environ, PLUGIN_SDK_HOME=str(sdk))
    local_id = lab.sdk_id(lab.check_sdk())
    other_id = sp.check_output([*cli, "sdk-id"], env=env, cwd=author, text=True).strip()
    lab.require(local_id == other_id, f"different SDK IDs: {local_id} / {other_id}")
    inbox = work / "received"
    examples = author / "examples"
    print(f"SDK ID {local_id}")
    with Session(work / "integration") as app:
        app.install("welcome", lab.ROOT / "examples/dynamic-assembly/welcome.rs")
        app.rows["greeting"] = dict(id="greeting", name="greeting-v1", disabled=True)
        lab.write_profile(app.images, list(app.rows.values()), app.profile)
        app.send("load welcome")
        # The installation CLI must work on a provisioned target without a
        # compiler, Cargo, objcopy or access to the developer's SDK directory.
        for file in (lab.PROGRAM, lab.SDK, lab.ABI, lab.stdlib(lab.HOME), lab.HOME / "compiler.json", lab.CONTRACT):
            if file.is_file():
                (app.root / file.name).symlink_to(file)
        deploy = {"PLUGIN_SDK_HOME": str(app.root), "PATH": "", "LANG": "C.UTF-8"}
        target = [sys.executable, "-B", lab.HERE / "lab.py"]
        installed_id = sp.check_output([*target, "sdk-id"], cwd=app.root, env=deploy, text=True)
        lab.require(installed_id.strip() == local_id, "target reported a different SDK ID")
        client = None
        for name, src, expected in [
            ("greeting-v1", "greeting-plugin/src/lib.rs", "Hello, Ada!"),
            ("greeting-v2", "dynamic-assembly/greeting_v2.rs", "你好，Ada！"),
        ]:
            with tempfile.TemporaryDirectory(dir=work) as td:
                sp.run([*cli, "build", name, "--src", examples / src, "--dist", td],
                       env=env, cwd=author, check=True, timeout=90)
                package = Path(td) / name
                lab.require({p.name for p in package.iterdir()} == {name + ".so", "plugin.json"},
                            "expected only the library and one manifest")
                # Only these local test sources are pre-reviewed. Never import
                # the developer's runtime, profile or installation records.
                digest = lab.sha(package / (name + ".so"))
                shutil.copytree(package, inbox / name)
            if client:
                rejection_checks(app, inbox, name, digest)
                lab.require(app.send('call welcome render "Ada"')["result"] == "Hello, Ada!",
                            "bad package disrupted the running provider")
            sp.run([*target, "--profile", app.profile, "approve", name, "--dist", inbox,
                    "--sha256", digest], cwd=app.root, env=deploy, check=True, timeout=30)
            row = app.send("load " + name)
            if client:
                lab.require(row["replaced"] and app.identity("welcome") == client, row)
            client = app.identity("welcome")
            lab.require(app.send('call welcome render "Ada"')["result"] == expected, name)
        app.send("load greeting-v1")
        lab.require(app.identity("welcome") == client, "rollback restarted the consumer")
        lab.require(app.send('call welcome render "Ada"')["result"] == "Hello, Ada!", "rollback")
    print("Two-file delivery, calls, replacement and rollback passed in one host with one consumer")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--author-root", type=Path, default=lab.ROOT)
    parser.add_argument("--author-sdk", type=Path, default=lab.HOME)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="plugin delivery ") as tmp:
        run(Path(tmp), args.author_root.resolve(), args.author_sdk.resolve())
