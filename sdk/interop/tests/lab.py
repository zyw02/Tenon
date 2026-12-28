"""Integration test fixtures. All SDK operations use the actual kernel CLI."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import tempfile

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
BUNDLED = ROOT / "runtime"
HOME = Path(os.getenv("PLUGIN_SDK_HOME") or
            (BUNDLED if BUNDLED.is_dir() else ROOT / "target/kernel")).resolve()
PROGRAM = HOME / "kernel"
IMAGES = HOME / "plugins"
ABI = HOME / "libplugin_abi.so"
SDK = HOME / "libplugin_sdk.rlib"
CARGO = Path(os.getenv("PLUGIN_SDK_TARGET") or ROOT / "target/dylib-build").resolve()
CONTRACT = HOME / "libplugin_contracts.rlib"
SAMPLES = ("unit-a", "unit-b", "unit-b2", "unit-flow", "unit-guard")
FIXTURES = (*SAMPLES, "rejected", "guard2", "rejected_guard")
ENV = {"LANG": "C.UTF-8"}

def require(ok, message):
    if not ok:
        raise RuntimeError(str(message))

def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()

def write_json(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

def read(path):
    def unique_fields(pairs):
        fields = dict(pairs)
        require(len(pairs) == len(fields), f"duplicate JSON field in {path}")
        return fields
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_fields)

def safe_name(name):
    require(isinstance(name, str) and re.fullmatch("[a-zA-Z][a-zA-Z0-9_-]{0,79}", name), "invalid artifact name")
    return name

def stdlib(directory):
    files = list(directory.glob("libstd-*.so"))
    require(len(files) == 1, f"expected one Rust shared standard library in {directory}")
    return files[0]


def cli(*args):
    output = sp.run([PROGRAM, *args], env=dict(os.environ, PLUGIN_SDK_HOME=str(HOME)),
                    text=True, capture_output=True, timeout=120)
    require(output.returncode == 0, output.stderr or output.stdout)
    return output.stdout.strip()

def check_sdk():
    cli("sdk-id")
    return read(HOME / "compiler.json")

def build(name, src, destination):
    cli("build", name, "--src", src, "--dist", destination)
    image, _ = package_files(destination, name)
    digest = sha(image)
    require(package_manifest(destination, name)["dylib"]["sha256"] == digest, name)
    return digest

def approve(folder, name, digest, shared, destination, profile="lab"):
    cli("install", name, "--sha256", digest, "--dist", folder, "--profile", profile,
        "--plugins", destination, *(["--shared"] if shared else []))

def profile_file(directory, name="lab"):
    base = directory / "profiles" / safe_name(name)
    current = base / "profile.json"
    legacy = base / "cordis.json"
    return legacy if not current.exists() and legacy.exists() else current

def allowed_plugins(directory, name="lab"):
    profile = profile_file(directory, name)
    if name != "lab" or profile.exists():
        data = read(profile)
        return {row["id"] for row in (data["plugins"] if isinstance(data, dict) else data)}
    return read(directory / "allowed-plugins.json")

def write_profile(directory, rows, name="lab"):
    file = profile_file(directory, name)
    file.parent.mkdir(parents=True, exist_ok=True)
    write_json(file, rows)

def set_admission(directory, ids):
    write_profile(directory, [dict(id=name, name=name, disabled=True) for name in sorted(ids)])

def package_files(folder, name):
    package = folder / safe_name(name)
    require(not package.is_symlink(), "plugin package directory cannot be a symlink")
    return package / (name + ".so"), package / "plugin.json"

def package_manifest(folder, name):
    image, path = package_files(folder, name)
    for file in (image, path):
        require(file.is_file() and not file.is_symlink(), f"expected a regular file: {file}")
    manifest = read(path)
    require(isinstance(manifest, dict) and manifest.get("package") == name,
            f"plugin.json package must match {name}")
    return manifest

def fixtures():
    # Only the reviewed sources in this kit, never a downloaded plugin folder.
    for name in FIXTURES:
        src = HERE / name / "src/lib.rs" if name in SAMPLES else HERE / f"tests/{name}.rs"
        with tempfile.TemporaryDirectory() as td:
            stage = Path(td)
            digest = build(name, src, stage)
            approve(stage, name, digest, True, IMAGES)

def check_profile():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        for name in ("unit-a", "unit-b"):
            for suffix in (".so", ".approved.json"):
                shutil.copyfile(IMAGES / (name + suffix), root / (name + suffix))
        write_profile(root, [
            {"id": "reports", "name": "unit-a", "scheduling": {
                "maxInFlight": 1, "queueCapacity": 16, "queueBytes": 65536,
                "timeoutMs": 3000, "replicas": {"min": 1, "max": 1}, "scaling": "fixed"
            }},
            {"id": "directory", "name": "unit-b", "config": "configured"},
            {"id": "guard", "name": "unit-guard", "disabled": True}
        ], "product-test")
        output = sp.check_output([PROGRAM, root, "--profile", "product-test"],
                                 input="render 42\nstop\n", text=True, env=ENV, timeout=15)
        start, render, stop = map(json.loads, output.splitlines())
        require(start["selected"] == {"reports": "unit-a", "directory": "unit-b"}, start)
        require(render.get("result") == "Report/configured-42", render)
        require(not stop["mapped"], stop)
        print("Profile startup | two selected plugins, dependency resolved and unloaded")

def probe(repeat, late_build=False):
    """Every result is checked on its first request. Do not mask failures with retries."""
    import select
    with tempfile.TemporaryDirectory() as td:
        test = Path(td)
        for f in IMAGES.iterdir():
            if f.name.endswith(".approved.json") or (
                    f.suffix == ".so" and f.stem in FIXTURES):
                if late_build and f.name.startswith(("unit-b2.", "guard2.")):
                    continue
                shutil.copyfile(f, test / f.name)
        ids = [name for name in allowed_plugins(IMAGES) if name != "extra-directory"]
        set_admission(test, ids)
        for name in ("bad-digest", "bad-method", "bad-image"):
            origin = "unit-a" if name == "bad-image" else "unit-b"
            case = read(IMAGES / "unit-b.approved.json")
            shutil.copyfile(IMAGES / (origin + ".so"), test / (name + ".so"))
            if name == "bad-digest":
                case["digest"] = "00" * 32
            elif name == "bad-method":
                case["description"]["provide"][0]["signatures"]["getLabel"] = "String -> Result<String>"
            else:
                case["digest"] = sha(test / (name + ".so"))
            write_json(test / (name + ".approved.json"), case)
        # Use a valid but mismatched Hook mode to reach the typed contract check.
        for field, value in (("phase", "after"), ("version", "2.0"), ("mode", "serial"),
                             ("signature", "String -> String")):
            candidate = read(IMAGES / "unit-guard.approved.json")
            before = next(h for h in candidate["description"]["hooks"] if h["topic"] == "flow/deny")
            before[field] = value
            # No library: the resident contract check must fail before opening a file.
            write_json(test / f"bad-{field}.approved.json", candidate)
        proc = sp.Popen([PROGRAM, test], stdin=sp.PIPE, stdout=sp.PIPE, text=True, env=ENV)
        def run(message="", error=None):
            if message:
                proc.stdin.write(message + "\n")
                proc.stdin.flush()
            require(select.select([proc.stdout], [], [], 15)[0], f"timeout: {message}")
            row = json.loads(proc.stdout.readline())
            if error is not None:
                require(error in row.get("error", ""), (message, row))
            else:
                require("error" not in row, (message, row))
            return row

        def state(row, count):
            s = row.get("state", row)
            require(s["pid"] == proc.pid and s["children_scan_ok"] and s["children"] == [], s)
            live = {v["id"]: v for v in s["mapped"] if not v["quarantine"]}
            ids = {v["inode"] for v in live.values()}
            require(len(live) == len(s["mapped"]) == count and ids == set(s["proc_inodes"]), s)
            return live

        def expect(command, answer):
            row = run(command)
            require(row.get("result") == answer, (command, row, answer))

        def late_events(ids):
            publisher, listener = "site-event-publisher", "site-event-listener"
            set_admission(test, [*ids, publisher, listener])
            with tempfile.TemporaryDirectory() as staging:
                stage = Path(staging)
                for name in (publisher, listener):
                    source = HERE / "tests" / (name.replace("-", "_") + ".rs")
                    digest = build(name, source, stage)
                    approve(stage, name, digest, False, test)

            # Load before asking for manifests: load itself must admit the new topics.
            base = state(run(f"load {publisher}"), 1)
            expect("render 42", "Report/site-event-42")
            live = state(run(f"load {listener}"), 2)
            require(live[publisher] == base[publisher], "listener admission restarted the publisher")
            manifest = run(f"manifest {listener}")
            require([event["topic"] for event in manifest["observes"]] == ["site/notice"] and
                    manifest["hooks"] == [{"hook": "site/wrap", "version": "1.0", "phase": "around"}],
                    manifest)
            # The Hook checks the notification payload before wrapping awaited next().
            expect("render 42", "Observed/42/Report/site-event-42")
            expect("render 43", "Observed/43/Report/site-event-43")
            require(state(run(f"remove {listener}"), 1) == base, "listener removal restarted the publisher")
            expect("render 43", "Report/site-event-43")
            state(run(f"remove {publisher}"), 0)
            run("render 43", "report unavailable")
            print("New event and phased async Hook compiled after startup | same host PID | dispatch and withdrawal verified")

        def hooks():
            flow = run("manifest unit-flow")
            guard = run("manifest unit-guard")
            require(set(x["topic"] for x in flow["emits"]) == {
                "flow/requested", "flow/review", "flow/deny", "flow/approve",
                "flow/label", "flow/execute", "flow/counts"}, flow)
            require(not guard.get("provide") and len(guard["observes"]) == 2 and
                    len(guard["hooks"]) == 5 and {"hook":"flow/deny","version":"1.0","phase":"before"}
                    in guard["hooks"], guard)
            base = state(run("load unit-flow"), 3)
            # The publisher refuses to execute in the absence of an explicit approval.
            expect("action 42", "not-approved")
            expect("stats", "executed=0;absent")
            previous = state(run("load unit-guard"), 4)
            expect("action 13", "denied/v1")
            expect("action 14", "not-approved")
            expect("action 15", "v1/ready|blocked")
            expect("stats", "executed=0;v1;requested=3;once=1;reviewed=2")
            expect("action 42", "v1/ready|v1/Report/item-42")
            expect("stats", "executed=1;v1;requested=4;once=1;reviewed=3")
            print("4 dylibs in one process | emit/once/parallel + bail/serial + both waterfall modes")
            print("3 blocked requests -> 0 executions | 1 approved request -> 1 execution")
            for field in ("phase", "version", "mode", "signature"):
                run("load bad-" + field, "incompatible event contract")
            run("load rejected_guard", "guard self-check failed")
            require(state(run("status"), 4) == previous, "failed activation evicted a handler")
            expect("action 13", "denied/v1")
            expect("stats", "executed=1;v1;requested=5;once=1;reviewed=3")
            print("4 incompatible Hook contracts and a failed listener startup rejected | v1 still active")
            if late_build:
                with tempfile.TemporaryDirectory() as staging:
                    stage = Path(staging)
                    digest = build("guard2", HERE / "tests/guard2.rs", stage)
                    approve(stage, "guard2", digest, True, test)
                print("Guard v2 independently compiled after v1 already handled requests")
            for i in range(repeat):
                image, version = ("guard2", "v2") if i % 2 == 0 else ("unit-guard", "v1")
                row = run("load " + image)
                current = state(row, 4)
                require(row["replaced"] and row["state"]["workers"] == 1, row)
                require(all(current[k] == v for k, v in base.items()), "unrelated plugin restarted")
                require(previous["guard"]["inode"] != current["guard"]["inode"], "old listener still mapped")
                require(not run("load " + image)["replaced"], "duplicate listener")
                expect("action 13", "denied/" + version)
                expect("action 42", f"{version}/ready|{version}/Report/item-42")
                expect("stats", f"executed={i+2};{version};requested=2;once=1;reviewed=1")
                previous = current
            require(state(run("remove guard"), 3) == base, "listener withdrawal disrupted providers")
            expect("action 42", "not-approved")
            expect("stats", f"executed={repeat+1};absent")
            state(run("remove flow"), 2)
            run("action 42", "flow unavailable")
            print(f"{repeat} listener changes | no stale listener or duplicate next | withdrawal verified")

        try:
            baseline = run()
            state(baseline, 0)
            pending = run("load unit-a")
            state(pending, 0)
            require(not pending["state"]["report"], pending)
            repeated = run("load unit-a")
            state(repeated, 0)
            require(not repeated["replaced"] and repeated["state"]["selected"] == pending["state"]["selected"],
                    "duplicate request while waiting for dependencies")
            run("render 42", "report unavailable")
            print(f"PID {proc.pid} | A waits for catalog, no plugin image started")
            row = run("load unit-b")
            first = state(row, 2)
            require(row["state"]["workers"] == row["state"]["shared_workers"] == 1, row)
            require(run("render 42")["result"] == "Report/item-42" and run("source")["result"] == "AIOS", "initial calls")
            print("A -> B1 = Report/item-42 | B1 -> A = AIOS | 0 child processes, 1 shared plugin worker")
            require(not run("load unit-b")["replaced"], "duplicate activation")
            if late_build:
                with tempfile.TemporaryDirectory() as staging:
                    digest = build("unit-b2", HERE / "unit-b2/src/lib.rs", Path(staging))
                    approve(Path(staging), "unit-b2", digest, True, test)
                print("B2 independently compiled and installed after the first call")
            for key, error in (("bad-method", "incompatible"), ("bad-digest", "SHA-256 mismatch"),
                               ("bad-image", "does not match"), ("rejected", "self-check failed")):
                run("load " + key, error)
                require(state(run("status"), 2) == first, "failed replacement changed live images")
                require(run("render 42")["result"] == "Report/item-42", "rollback")
            print("4 candidates rejected | old service still active")
            previous = first
            for n in range(repeat):
                name, answer = ("unit-b2", "Report/asset-0042") if n % 2 == 0 else ("unit-b", "Report/item-42")
                row = run("load " + name)
                live = state(row, 2)
                require(live["reports"] == first["reports"] and row["state"]["workers"] == 1, row)
                threads = row["state"]["threads"]
                require(threads.count("plugin-stdin") == 1, row)
                require(all(t in (PROGRAM.name, "plugin-stdin") or
                            t.startswith(("plugin-dylib-", "plugin-join")) for t in threads), row)
                require(live["directory"]["inode"] != previous["directory"]["inode"], "old library remained mapped")
                require(run("render 42")["result"] == answer and run("source")["result"] == "AIOS", "after replacement")
                if n == 0:
                    print(f"A -> B2 = {answer} | A inode {first['reports']['inode']} retained | "
                          f"B inode {previous['directory']['inode']} -> {live['directory']['inode']}")
                previous = live
            print(f"{repeat} successful provider changes, consumer instance unchanged")
            state(run("remove directory"), 0)
            run("render 42", "report unavailable")
            if late_build:
                # This ID did not exist in the product allowlist at launch.
                require("extra-directory" not in ids, "use an unmodified test allowlist")
                with tempfile.TemporaryDirectory() as staging:
                    stage = Path(staging)
                    digest = build("extra", HERE / "tests/new_provider.rs", stage)
                    try:
                        approve(stage, "extra", digest, True, test)
                    except RuntimeError as error:
                        require("unknown slot" in str(error), error)
                    else:
                        raise RuntimeError("unapproved plugin id was accepted")
                    set_admission(test, [*ids, "extra-directory"])
                    approve(stage, "extra", digest, False, test)
                activated = run("load extra")
                live = state(activated, 2)
                require(activated["state"]["shared_workers"] == activated["state"]["dedicated_workers"] == 1,
                        activated)
                require("extra-directory" in live and run("render 42")["result"] == "Report/extra-42", live)
                set_admission(test, ids)
                run("load extra", "unapproved plugin id")
                state(run("remove extra-directory"), 0)
                print("New plugin ID admitted after host startup, resolved by A, then withdrawn")
            if late_build:
                state(run("remove reports"), 0)
                original_host = sha(PROGRAM)
                set_admission(test, [*ids, "site-consumer", "site-provider"])
                with tempfile.TemporaryDirectory() as staging:
                    stage = Path(staging)
                    for name, source in (("site-consumer", "site_consumer.rs"),
                                         ("site-provider", "site_provider.rs"),
                                         ("site-provider-next", "site_provider.rs")):
                        digest = build(name, HERE / "tests" / source, stage)
                        approve(stage, name, digest, False, test)
                alternate = test / "site-provider-next.approved.json"
                write_json(alternate, dict(read(alternate), config="updated"))

                manifest = run("manifest site-consumer")
                require(manifest["inject"] == ["site.labels"], manifest)
                require(manifest["contracts"]["inject"] == [
                    {"key": "site.labels", "methods": ["lookup"], "minVersion": "1.0", "multiple": False}
                ], manifest)
                state(run("load site-consumer"), 0)
                run("render 42", "report unavailable")
                invalid = read(test / "site-provider.approved.json")
                invalid["description"]["provide"][0]["signatures"]["lookup"] = "bool -> Result<String>"
                write_json(test / "site-incompatible.approved.json", invalid)
                run("load site-incompatible", "incompatible incremental service contract")
                state(run("status"), 0)
                original = state(run("load site-provider"), 2)
                require(run("render 42")["result"] == "Report/site-42", "new contract call")
                replacement = state(run("load site-provider-next"), 2)
                require(replacement["site-consumer"] == original["site-consumer"] and
                        replacement["site-provider"]["inode"] != original["site-provider"]["inode"],
                        "incremental service replacement changed consumer or kept the old library")
                require(run("render 42")["result"] == "Report/updated-42", "new contract replacement")
                state(run("remove site-provider"), 0)
                run("render 42", "report unavailable")
                state(run("load site-provider"), 2)
                require(run("render 43")["result"] == "Report/site-43", "incremental service reactivation")
                state(run("remove site-provider"), 0)
                state(run("remove site-consumer"), 0)
                require(sha(PROGRAM) == original_host, "incremental contracts changed the host binary")
                print("New service contract compiled after startup | same host PID and binary | mismatch rejected | replacement, withdrawal and reactivation verified")
                late_events(ids)
                require(sha(PROGRAM) == original_host, "incremental events changed the host binary")
                set_admission(test, ids)
                state(run("load unit-a"), 0)
            state(run("load unit-b"), 2)
            require(run("render 42")["result"] == "Report/item-42", "reattachment")
            hooks()
            state(run("remove reports"), 1)
            require(run("source")["result"] == "standalone", "optional dependency")
            end = run("stop")
            state(end, 0)
            require(end["bytes"] == 0 and proc.wait(timeout=10) == 0, end)
            print("B removed and reinstalled | optional dependency absent | 0 remaining plugin mappings")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdin.close()
            proc.stdout.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixtures", action="store_true", help="install audited test fixtures in a temporary test kit")
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument("--late-build", action="store_true")
    args = parser.parse_args()
    require(args.repeat > 0, "repeat must be positive")
    if args.fixtures:
        require(os.environ.get("PLUGIN_SDK_HOME"), "specify a private test kit")
        fixtures()
    check_profile()
    probe(args.repeat, args.late_build)
