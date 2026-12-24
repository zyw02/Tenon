#!/usr/bin/env python3
"""Build reviewed Rust service, event and Hook dylibs for one process, offline."""
import argparse
from contextlib import contextmanager
import hashlib
import json
import mmap
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess as sp
import sys
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BUNDLED = ROOT / "runtime"
HOME = Path(os.getenv("PLUGIN_SDK_HOME") or os.getenv("AIOS_LAB_HOME") or
            (BUNDLED if BUNDLED.is_dir() else ROOT / "target/dylib-lab")).resolve()
PROGRAM = HOME / "plugin-host"
IMAGES = HOME / "plugins"
ABI = HOME / "libplugin_abi.so"
SDK = HOME / "libplugin_sdk.rlib"
CARGO = Path(os.getenv("PLUGIN_SDK_TARGET") or os.getenv("AIOS_LAB_CARGO_TARGET") or ROOT / "target/dylib-build").resolve()
CONTRACT = HOME / "libplugin_contracts.rlib"
SAMPLES = ("unit-a", "unit-b", "unit-b2", "unit-flow", "unit-guard")
FIXTURES = (*SAMPLES, "rejected", "guard2", "rejected_guard")
FLAGS = ["--edition=2024", "-Cprefer-dynamic", "-Copt-level=3", "-Cpanic=unwind"]
TOOLS = dict(os.environ, RUSTUP_TOOLCHAIN="1.98.1")
ENV = {"LD_LIBRARY_PATH": str(HOME), "LANG": "C.UTF-8"}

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

def compiler_dir(option):
    return Path(sp.check_output(["rustc", "--print", option], cwd=ROOT, env=TOOLS, text=True).strip())

def path_flags(target):
    # Remap paths in rustc metadata as well as code. Nested roots (e.g.
    # target/ inside a checkout) must win. rustc uses the last match.
    cargo_home = ROOT / (TOOLS.get("CARGO_HOME") or Path.home() / ".cargo")
    sysroot = compiler_dir("sysroot")
    roots = [(ROOT, "kernel"), (target, "build"), (cargo_home, "cargo"), (sysroot, "toolchain")]
    paths = {p: label for path, label in roots for p in (path, path.resolve())}
    return [f"--remap-path-prefix={p}=/rust/{paths[p]}" for p in sorted(paths, key=lambda p: len(p.parts))]

def rustc(*args, compiling_sdk=False, remap=()):
    # Only the SDK itself links the private ABI. Plugin sources receive
    # exactly the same crate name as a Cargo dependency on the public SDK.
    deps = ["--extern", f"plugin_abi={ABI}" if compiling_sdk else f"plugin_sdk={SDK}"]
    sp.run(["rustc", *FLAGS, "-L", "dependency=" + str(HOME), "-L", "dependency=" + str(HOME / "metadata"),
            *deps, *args, *remap], check=True, cwd=ROOT, env=TOOLS)

def toolchain():
    return sp.check_output(["rustc", "-vV"], cwd=ROOT, env=TOOLS, text=True)

@contextmanager
def host_environment(target, portable=True):
    # A separate Cargo cache avoids reusing unremapped objects from earlier
    # builds. Local paths in RUSTFLAGS would themselves change crate IDs and
    # the ABI build script's fingerprint. Pass them only to rustc instead.
    if portable:
        target = target / "portable-v1"
    env = dict(TOOLS, RUSTFLAGS="-Cprefer-dynamic", CARGO_TARGET_DIR=str(target))
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    if not portable:
        yield env
        return
    target.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as td:
        wrapper = Path(td) / "rustc-wrapper"
        prior = env.get("RUSTC_WRAPPER")
        command = (shlex.quote(prior) + " ") if prior else ""
        # GCC startup objects can contain a distribution-specific version
        # string. Exclude only .comment at link time, before the linker emits
        # the build ID. All code, Rust metadata and runtime checks stay intact.
        script = Path(td) / "abi.ld"
        script.write_text("SECTIONS { /DISCARD/ : { *(.comment) } } INSERT AFTER .text;\n")
        link = shlex.join(["-Clink-arg=-T", f"-Clink-arg={script}"])
        wrapper.write_text(
            '#!/bin/sh\n'
            'if [ "$CARGO_CRATE_NAME" = plugin_abi ]; then\n'
            f'    set -- "$@" {link}\n'
            'fi\n'
            f'exec {command}"$@" {shlex.join(path_flags(target))}\n', encoding='utf-8')
        wrapper.chmod(0o700)
        env.update(RUSTC_WRAPPER=str(wrapper), CARGO_INCREMENTAL="0")
        yield env

def compile_host(manifest, target, minimal, portable=True):
    options = [] if minimal else ["--features", "examples"]
    with host_environment(target, portable) as env:
        sp.run(["cargo", "build", "--release", "--locked", "--offline", *options,
                "--manifest-path", manifest], cwd=ROOT, env=env, check=True)
        return Path(env["CARGO_TARGET_DIR"]) / "release"

def stdlib(directory):
    files = list(directory.glob("libstd-*.so"))
    require(len(files) == 1, f"expected one Rust shared standard library in {directory}")
    return files[0]

def compiler_std():
    return stdlib(compiler_dir("target-libdir"))

def prepare(minimal=False):
    """Compile the host and a relocatable SDK from the locked workspace."""
    require(HOME != BUNDLED, "set PLUGIN_SDK_HOME to a new build directory to rebuild the supplied runtime")
    HOME.mkdir(parents=True, exist_ok=True)
    built = compile_host(ROOT / "host/Cargo.toml", CARGO, minimal)
    metadata = HOME / "metadata"
    metadata.mkdir(exist_ok=True)
    for src, dst in [(built / "plugin-host", PROGRAM), (built / "deps" / ABI.name, ABI)]:
        shutil.copy2(src, dst)
    std = compiler_std()
    shutil.copy2(std, HOME)
    for pattern in ["libplugin_macros-*.so", "libserde_derive-*.so", "libtokio_macros-*.so",
                    "libbytes-*.rmeta", "libserde*.rmeta", "libtokio-*.rmeta", "libpin_project_lite-*.rmeta",
                    "libitoa-*.rmeta", "libzmij-*.rmeta", "libmemchr-*.rmeta",
                    "libmio-*.rmeta", "libsignal_hook_registry-*.rmeta", "liblibc-*.rmeta", "liberrno-*.rmeta"]:
        for src in (built / "deps").glob(pattern):
            shutil.copy2(src, metadata)
    flags = path_flags(built.parent)
    rustc("--crate-name", "plugin_sdk", "--cfg", "plugin_image", "--crate-type", "rlib",
          HERE.parent / "src/lib.rs", "-o", SDK, compiling_sdk=True, remap=flags)
    if not minimal:
        rustc("--crate-name", "plugin_contracts", "--crate-type", "rlib",
              HERE / "contracts/src/lib.rs", "-o", CONTRACT, remap=flags)
    write_json(HOME / "compiler.json", {"rustc": toolchain(), "hostBuild": "workspace",
               "pathMapping": 1, "std": sha(std), "abi": sha(ABI),
               "sdk": sha(SDK), "contract": None if minimal else sha(CONTRACT)})
    IMAGES.mkdir(exist_ok=True)
    shutil.copytree(HERE / "profiles", IMAGES / "profiles")

def check_sdk(*, building=True):
    require((HOME / "compiler.json").is_file(), "prepare the host and SDK with python3 sdk/interop/lab.py prepare or use the supplied runtime")
    spec = read(HOME / "compiler.json")
    if building:
        require(spec["rustc"] == toolchain(), "use the exact Rust toolchain selected by this SDK")
    std = stdlib(HOME)
    digest = sha(std)
    require(spec.setdefault("std", digest) == digest, "installed Rust shared standard library changed")
    if building:
        local = compiler_std()
        require(local.name == std.name and sha(local) == digest, "compiler standard library mismatch")
    require(ABI.is_file() and SDK.is_file() and spec.get("abi") == sha(ABI)
            and spec.get("sdk") == sha(SDK),
            "SDK build mismatch; prepare a matching runtime once before building plugins")
    if spec["contract"] is not None:
        require(spec["contract"] == sha(CONTRACT), "sample contracts do not match the build")
    return spec

def compatibility(spec):
    compiler = spec["rustc"].splitlines()
    target, = [line.removeprefix("host: ") for line in compiler if line.startswith("host: ")]
    return dict(target=target, rustc=compiler[0], std=spec["std"], abi=spec["abi"],
                sdk=spec["sdk"], contract=spec["contract"])

def canonical(data):
    return json.dumps(data, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()

def sdk_id(spec):
    return hashlib.sha256(canonical(compatibility(spec))).hexdigest()

def rebuild_host():
    """Replace only the executable. Never migrate approvals across ABI builds."""
    spec = check_sdk()
    require(PROGRAM.is_file(), "no existing plugin-host in PLUGIN_SDK_HOME")
    minimal = spec["contract"] is None
    layout = spec.get("hostBuild", "standalone")
    require(layout in ("workspace", "standalone"), "unknown SDK build layout")
    with tempfile.TemporaryDirectory(dir=HOME) as td:
        stage = Path(td)
        if layout == "standalone":
            # Recreate Cargo's original path boundary for an installed SDK.
            sys.path.insert(0, str(ROOT / "tools"))
            from cargo_workspace import isolated_host
            manifest = isolated_host(stage)
        else:
            manifest = ROOT / "host/Cargo.toml"
        # Reproduce the installed build recipe. Never silently switch an
        # existing deployment to a newly generated ABI.
        require(spec.get("pathMapping") in (None, 1), "unknown SDK path mapping")
        built = compile_host(manifest, CARGO, minimal, portable=spec.get("pathMapping") == 1)
        # Rust symbol names can change even when the SDK source ID matches.
        # Never overwrite the installed host unless the actual ABI matches.
        require(sha(built / "deps" / ABI.name) == spec["abi"],
                "ABI library changed; use the matching SDK release, toolchain and build settings "
                "or prepare a separate SDK and rebuild the plugins")
        candidate = stage / PROGRAM.name
        shutil.copy2(built / PROGRAM.name, candidate)
        sp.run([candidate, "--help"], env=ENV, check=True, stdout=sp.DEVNULL, timeout=15)
        require(check_sdk() == spec, "SDK changed while rebuilding the host")
        candidate.replace(PROGRAM)
    print(f"Updated {PROGRAM}. SDK, plugins, approvals and profiles unchanged. Restart the host to use it.")

def public_manifest(name, desc):
    # An isolated metadata-only check against the product's compiled contract
    # registry. No images exist in this directory and no plugin runs here.
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        set_admission(tmp, [desc["name"]])
        write_json(tmp / (name + ".approved.json"),
                   {"digest":"00" * 32, "shared":False, "description":desc})
        lines = sp.check_output([PROGRAM, tmp], env=ENV, input=f"manifest {name}\nstop\n",
                                text=True, timeout=10).splitlines()
        manifest = json.loads(lines[1])
        require("error" not in manifest, manifest)
        return manifest

def profile_file(directory, name="lab"):
    base = directory / "profiles" / safe_name(name)
    current = base / "profile.json"
    legacy = base / "cordis.json"
    return legacy if not current.exists() and legacy.exists() else current

def allowed_plugins(directory, name="lab"):
    profile = profile_file(directory, name)
    if name != "lab" or profile.exists():
        return {row["id"] for row in read(profile)}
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

# A single, independently approved SHA-256 covers both the code and all
# declaration fields. The public projection alone omits Rust type signatures.
# Exclude only the final library digest itself to avoid a circular reference.
MANIFEST_TAG = b"\x00plugin.manifest.sha256.v1\x00"

def manifest_record(public, native):
    fields = {k: v for k, v in native.items() if k != "sha256"}
    return MANIFEST_TAG + hashlib.sha256(canonical(dict(public, dylib=fields))).digest()

def bind_manifest(image, record):
    # Use the pinned toolchain's objcopy where available. The new section
    # has no SHF_ALLOC flag, adds no resident data and needs no entry point.
    tool = compiler_dir("target-libdir").parent / "bin/rust-objcopy"
    env = TOOLS.copy()
    if tool.is_file():
        lib = str(compiler_dir("sysroot") / "lib")
        env["LD_LIBRARY_PATH"] = os.pathsep.join(filter(None, [lib, env.get("LD_LIBRARY_PATH")]))
    else:
        tool = shutil.which("llvm-objcopy") or shutil.which("objcopy")
        require(tool, "building a Rust plugin requires rust-objcopy or binutils objcopy")
    note = image.parent / "manifest.digest"
    note.write_bytes(record)
    bound = image.parent / "image.with-manifest"
    sp.run([tool, "--add-section", f".plugin.manifest={note}", image, bound], env=env, check=True)
    bound.replace(image)
    return image_digest(image, record)

def image_digest(image, record):
    # The reviewed byte stream must contain exactly one binding. No ELF
    # parser, Rust toolchain or dynamic loading is required on the installer.
    require(image.stat().st_size >= len(record), "plugin.json binding mismatch")
    with image.open("rb") as stream, mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as data:
        pos = data.find(MANIFEST_TAG)
        require(pos >= 0 and data[pos:pos + len(record)] == record
                and data.find(MANIFEST_TAG, pos + 1) < 0, "plugin.json binding mismatch")
        return hashlib.sha256(data).hexdigest()

def approve(folder, name, digest, shared, destination, profile="lab"):
    """An operator supplies a digest from a trusted review, never from the new image itself."""
    source, _ = package_files(folder, name)
    public = package_manifest(folder, name)
    native = public.pop("dylib", None)
    require(isinstance(native, dict) and set(native) == {"description", "compatibility", "sha256"},
            "missing or invalid plugin.json dylib metadata")
    require(re.fullmatch("[0-9a-f]{64}", digest) and sha(source) == digest, "unapproved artifact digest")
    require(native["sha256"] == digest, "plugin.json does not match the approved .so")
    expected = compatibility(check_sdk(building=False))
    submitted = native["compatibility"]
    require(isinstance(submitted, dict) and submitted.keys() == expected.keys(),
            "invalid plugin.json compatibility fields")
    # A plugin built without the optional sample contracts does not depend on them.
    if submitted["contract"] is None:
        expected["contract"] = None
    for field, value in expected.items():
        require(submitted[field] == value, f"incompatible SDK or contract: {field} mismatch")
    desc = native["description"]
    require(isinstance(desc, dict) and desc.get("name") == public.get("id") and
            isinstance(desc.get("name"), str), "invalid plugin.json description")
    require(desc["name"] in allowed_plugins(destination, profile), "unknown slot")
    with tempfile.TemporaryDirectory(dir=destination) as td:
        tmp = Path(td)
        image = tmp / (name + ".so")
        shutil.copyfile(source, image)
        require(image_digest(image, manifest_record(public, native)) == digest, "file changed while copying")
        # Only ask the trusted host to interpret the bound declaration. It never
        # loads the submitted library while generating the public projection.
        manifest = public_manifest(name, desc)
        require(canonical(public) == canonical(manifest), "plugin.json does not match the declaration")
        record = tmp / (name + ".approved.json")
        catalog = tmp / (name + ".plugin.json")
        write_json(catalog, manifest)
        write_json(record, {"digest":digest, "shared":shared, "description":desc})
        # The loader checks the digest of its sealed bytes again before dlopen.
        image.replace(destination / image.name)
        catalog.replace(destination / catalog.name)
        record.replace(destination / record.name)

def describe_local_image(image):
    # Developer side only, never in approval or in the running host. Execute
    # the generated metadata export of our *own* just-built image in a fresh
    # process. No second rustc, no apply, and no plugin objects in this process.
    reader = """
import ctypes as c, sys
lib = c.CDLL(sys.argv[1])
writer = c.CFUNCTYPE(None, c.c_void_p, c.c_size_t)
lib.aios_describe_v1.argtypes = [writer]
lib.aios_describe_v1.restype = None
lib.aios_describe_v1(writer(lambda p, n: sys.stdout.buffer.write(c.string_at(p, n))))
"""
    return json.loads(sp.check_output([sys.executable, "-I", "-c", reader, image.resolve()],
                                     env=ENV, timeout=10))

def build(name, src, destination):
    output, metadata = package_files(destination, name)
    spec = check_sdk()
    src = src.resolve(strict=True)
    destination.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination) as td:
        tmp = Path(td)
        common = ["--extern", f"plugin_contracts={CONTRACT}"] if spec["contract"] else []
        image = tmp / output.name
        rustc(*common, "--crate-type", "dylib", "--crate-name", name.replace("-", "_"), src, "-o", image)
        desc = describe_local_image(image)
        manifest = public_manifest(name, desc)
        native = dict(compatibility=compatibility(spec), description=desc)
        digest = bind_manifest(image, manifest_record(manifest, native))
        native["sha256"] = digest
        manifest["dylib"] = native
        write_json(tmp / metadata.name, manifest)
        output.parent.mkdir(exist_ok=True)
        require(all(p in (output, metadata) and p.is_file() and not p.is_symlink()
                    for p in output.parent.iterdir()),
                f"refusing to mix unrelated files into {output.parent}")
        image.replace(output)
        (tmp / metadata.name).replace(metadata)
    return digest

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
            require(s["pid"] == proc.pid and not s["children"], s)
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
                require(all(t in ("plugin-host", "plugin-stdin") or
                            t.startswith(("aios-dylib-", "aios-rust-join")) for t in threads), row)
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

def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--profile", help="named profile for the host or approval")
    sub = p.add_subparsers(dest="action", required=True)
    prep = sub.add_parser("prepare", help="build a fresh host and SDK once")
    prep.add_argument("--minimal", action="store_true", help="skip sample plugin images and their development contract library")
    check = sub.add_parser("check", help="exercise the shipped images or build from source if absent")
    check.add_argument("--repeat", type=int, default=5)
    check.add_argument("--late-build", action="store_true", help="build replacements and new service, event and Hook contracts after host startup")
    sub.add_parser("rebuild-host", help="rebuild just the executable when the installed SDK and ABI still match")
    sub.add_parser("console", help="start the interactive host")
    sub.add_parser("serve", help="start the resident host, optionally with --profile NAME")
    sub.add_parser("sdk-id", help="print the installed SDK compatibility ID for comparison between machines")
    package = sub.add_parser("build", help="write NAME/NAME.so and NAME/plugin.json under --dist")
    package.add_argument("name")
    package.add_argument("--src", type=Path)
    package.add_argument("--dist", type=Path, default=ROOT / "dist")
    add = sub.add_parser("approve", help="admit reviewed local bytes by an independently approved digest")
    add.add_argument("name")
    add.add_argument("--dist", type=Path, default=ROOT / "dist")
    add.add_argument("--sha256", required=True)
    add.add_argument("--shared", action="store_true", help="additional review for shared worker execution")
    args = p.parse_args()
    if args.action == "sdk-id":
        print(sdk_id(check_sdk(building=False)))
        return
    if args.action == "rebuild-host":
        rebuild_host()
        return
    if args.action == "serve":
        require(PROGRAM.is_file(), "prepare the host with python3 sdk/interop/lab.py prepare --minimal")
        command = [str(PROGRAM), "--serve"]
        if args.profile is not None:
            command.extend([str(IMAGES), "--profile", safe_name(args.profile)])
        os.execve(PROGRAM, command, ENV)
    if args.profile is None:
        args.profile = "lab"
    if args.action == "prepare" or (args.action in ("check", "console") and not PROGRAM.is_file()):
        require(HOME != BUNDLED, "set PLUGIN_SDK_HOME to a build directory outside the supplied runtime")
        HOME.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=HOME.parent) as td:
            staged = Path(td) / "stage"
            # A failed compilation must never leave new SDK bytes next to
            # old plugin builds. Keep the previous runtime usable on failure.
            stage = "_minimal" if getattr(args, "minimal", False) else "_stage"
            sp.run([sys.executable, __file__, stage],
                   env=dict(os.environ, PLUGIN_SDK_HOME=str(staged)), check=True)
            if HOME.exists():
                require(HOME.is_dir() and ((HOME / "compiler.json").is_file() or not any(HOME.iterdir())),
                        f"destination is not a private runtime directory: {HOME}")
                # Preserve previous operator approvals and the matching SDK.
                old = Path(tempfile.mkdtemp(prefix=HOME.name + "-previous-", dir=HOME.parent))
                HOME.rename(old / "runtime")
                print(f"previous runtime: {old / 'runtime'}")
            staged.rename(HOME)
        print(f"runtime: {HOME}")
        print(f"SDK ID: {sdk_id(check_sdk(building=False))}")
    if args.action == "check":
        require(args.repeat > 0, "repeat must be positive")
        require(CONTRACT.is_file(), "check uses sample plugins; use a separate PLUGIN_SDK_HOME with a full prepare")
        check_profile()
        probe(args.repeat, args.late_build)
    elif args.action == "console":
        print("status | services | call SERVICE METHOD JSON | load NAME | remove ID | manifest NAME | stop"
              if not CONTRACT.is_file() else
              "status | services | call SERVICE METHOD JSON | load unit-a | load unit-b | render 42 | source | load unit-flow | "
              "load unit-guard | action 13 | action 42 | stats | load guard2 | action 42 | "
              "remove guard | load unit-b2 | remove flow | remove directory | remove reports | stop",
              file=sys.stderr, flush=True)
        os.execve(PROGRAM, [str(PROGRAM), "--console", str(IMAGES), "--profile", safe_name(args.profile)], ENV)
    elif args.action == "build":
        name = safe_name(args.name)
        src = args.src or HERE / name / "src/lib.rs"
        digest = build(name, src, args.dist.resolve())
        image, manifest = package_files(args.dist, name)
        print(f"{image}  SHA-256 {digest}\n{manifest}")
    elif args.action == "approve":
        approve(args.dist.resolve(), args.name, args.sha256, args.shared, IMAGES, args.profile)
        print("Approved locally. In the running host use: load " + args.name)

if __name__ == "__main__":
    try:
        if sys.argv[1:] in (["_stage"], ["_minimal"]):
            require(not HOME.exists(), "staging directory already exists")
            minimal = sys.argv[1] == "_minimal"
            prepare(minimal)
            if not minimal:
                fixtures()
        else:
            main()
    except (RuntimeError, OSError, sp.SubprocessError, ValueError, KeyError, TypeError) as e:
        sys.exit(f"AIOS: {e}")
