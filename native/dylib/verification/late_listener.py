"""Black-box test of an independent team's public build, approval and runtime workflow."""
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import subprocess as sp
import sys
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else HERE.parents[2]
LAB = ROOT / "sdk/interop/lab.py"
BUNDLE = ROOT / "runtime"
SOURCE = Path(os.getenv("PLUGIN_SDK_HOME") or os.getenv("AIOS_LAB_HOME") or (BUNDLE if BUNDLE.exists() else ROOT / "target/dylib-lab"))

def require(ok, details):
    if not ok:
        raise RuntimeError(details)


def run(folder):
    # Author and integrator get private copies of the same SDK/contract.
    # No dependency on the other teams' source, target trees or checkout paths.
    author = folder / "author"
    runtime = folder / "integrator"
    dist = folder / "export"
    author.mkdir()
    allowed = ("plugin-host", "libplugin_abi.so", "libplugin_sdk.rlib",
               "libplugin_contracts.rlib", "compiler.json")
    for name in allowed:
        shutil.copyfile(SOURCE / name, author / name)
        shutil.copymode(SOURCE / name, author / name)
    for item in SOURCE.glob("libstd-*.so"):
        shutil.copyfile(item, author / item.name)
    shutil.copytree(SOURCE / "metadata", author / "metadata")
    shutil.copytree(SOURCE, runtime)
    plugin = folder / "outside.rs"
    shutil.copyfile(HERE / "late_listener.rs", plugin)
    active = runtime / "plugins"

    def tool(home, *args, expect_error=False):
        result = sp.run([sys.executable, str(LAB), *args], cwd=folder, text=True,
                        env=dict(os.environ, PLUGIN_SDK_HOME=str(home)), timeout=60, capture_output=True)
        require((result.returncode != 0) == expect_error, (result.stdout, result.stderr))
        return result.stderr + result.stdout

    with sp.Popen([runtime / "plugin-host", active], stdin=sp.PIPE, stdout=sp.PIPE, text=True,
                  env={"LD_LIBRARY_PATH": str(runtime), "LANG":"C.UTF-8"}) as proc:
        def command(line="", expect_error=False):
            if line:
                proc.stdin.write(line + "\n")
                proc.stdin.flush()
            require(select.select([proc.stdout], [], [], 10)[0], f"timeout: {line}")
            row = json.loads(proc.stdout.readline())
            require(("error" in row) == expect_error, (line, row))
            state = row.get("state", row)
            if "pid" in state:
                require(state["pid"] == proc.pid and not state["children"], state)
            return row

        try:
            command()
            for name in ["unit-a", "unit-b", "unit-flow", "unit-guard"]:
                command("load " + name)
            original = command("status")
            require(len(original["mapped"]) == 4, original)
            require(command("action 13")["result"] == "denied/v1", "missing original hook")
            tool(author, "build", "outside", "--src", plugin, "--dist", dist)
            package = dist / "outside"
            require(list(dist.iterdir()) == [package], list(dist.iterdir()))
            require({p.name for p in package.iterdir()} == {
                "outside.so", "plugin.json"}, list(package.iterdir()))
            plugin.unlink()
            # This exact in-tree test source was reviewed locally. Production
            # approvals require the expected digest from the release authority.
            digest = hashlib.sha256((package / "outside.so").read_bytes()).hexdigest()
            args = ("approve", "outside", "--dist", dist, "--sha256", digest)
            require("unknown slot" in tool(runtime, *args, expect_error=True), "unknown ID accepted")
            profile_path = active / "profiles/lab/profile.json"
            if not profile_path.exists():
                profile_path = active / "profiles/lab/cordis.json"
            if profile_path.exists():
                profile = json.loads(profile_path.read_text())
                profile.append({"id": "reviewer", "name": "outside", "disabled": True})
                profile_path.write_text(json.dumps(profile))
            else:
                policy = active / "allowed-plugins.json"
                ids = json.loads(policy.read_text())
                policy.write_text(json.dumps(ids + ["reviewer"]))
            tool(runtime, *args)
            shutil.rmtree(author)
            shutil.rmtree(dist)
            new = command("load outside")["state"]
            require(new["dedicated_workers"] == 1 and new["shared_workers"] == 1, new)
            require(len(new["mapped"]) == 5, new)
            require(command("action 13")["result"] == "reviewer/blocked", "prepend not observed")
            refusal = command("action 97", expect_error=True)
            require("reviewer" in refusal["error"] and "approval handler unavailable" in refusal["error"],
                    refusal)
            for sample, topic, error in [(98, "flow/requested", "notification"),
                                         (99, "flow/review", "parallel")]:
                failure = command("action " + str(sample), expect_error=True)
                require(f"listener in reviewer failed for {topic}@1: reviewer {error} error"
                        in failure["error"], failure)
                if sample == 98:
                    require(failure["error"].index("reviewer notification error") <
                            failure["error"].index("secondary notification error"), failure)
            # Earlier notification errors did not skip the original listeners.
            require(command("stats")["result"] == "executed=0;v1;requested=5;once=1;reviewed=1",
                    "unexpected delivery counts after failed notification")
            require(command("action 42")["result"] == "v1/ready|v1/Report/item-42", "failed to resume")
            after = command("remove reviewer")["state"]
            require(after["mapped"] == original["mapped"] and
                    after["proc_inodes"] == original["proc_inodes"], after)
            require(command("action 13")["result"] == "denied/v1", "stale callback")
            require(command("action 99")["result"] == "v1/ready|v1/Report/item-99", "stale observer")
            end = command("stop")
            require(not end["proc_inodes"] and end["bytes"] == 0 and proc.wait(timeout=10) == 0, end)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    print("External author -> 3 files -> live approval -> 5 dylibs, no inherited grants, "
          "both kinds of notification errors isolated, original 4 instances retained")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="aios-late-listener-") as tmp:
        run(Path(tmp))
