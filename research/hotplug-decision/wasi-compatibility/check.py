"""Reproduce the AIOS SDK system call comparison in an ephemeral test directory."""
from pathlib import Path
import hashlib
import json
import os
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
SDK = ROOT / "native/sdk/src/lib.rs"
SOURCE = HERE / "probe.rs"
CASES = ("compute", "file", "background", "subprocess")
REPETITIONS = 5


def check(condition, details):
    if not condition:
        raise ValueError(details)


def sha(file):
    return hashlib.sha256(file.read_bytes()).hexdigest()


def build(work):
    extra = []
    if os.getenv("WASI_SYSROOT"):
        extra = ["--sysroot", str(Path(os.environ["WASI_SYSROOT"]).resolve())]
    targets = {"linux": [], "p2": ["--target=wasm32-wasip2", *extra],
               "p1t": ["--target=wasm32-wasip1-threads", *extra]}
    export = {}
    for name, flags in targets.items():
        folder = work / name
        folder.mkdir()
        sdk = folder / "libplugin_native_abi.rlib"
        base = ["rustc", *flags, "--edition=2024", "-Dwarnings", "-O", "-Cstrip=symbols"]
        subprocess.run([*base, "--crate-name=plugin_native_abi", "--crate-type=rlib",
                        SDK, "-o", sdk], check=True)
        args = [*base, "--extern", f"plugin_native_abi={sdk}", SOURCE, "--out-dir", folder]
        subprocess.run(args, check=True)
        p = subprocess.run([*args, "--cfg", "export_check", "--crate-type=cdylib"],
                           capture_output=True, text=True)
        errors = [row for row in p.stderr.splitlines() if row.startswith("error:")]
        if name == "linux":
            check(p.returncode == 0, p.stderr)
            export[name] = "ok"
        else:
            check(p.returncode and errors[0] == "error: native plugin SDK requires panic=unwind",
                  p.stderr)
            export[name] = errors[0]
    return export


def sandbox(work, args, expect_exit=False):
    # Only the executable distribution, test programs and fixtures are exposed.
    cmd = ["bwrap", "--unshare-net", "--unshare-pid", "--unshare-ipc", "--unshare-uts",
           "--new-session", "--die-with-parent", "--clearenv", "--ro-bind", "/usr", "/usr",
           "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib",
           "--symlink", "usr/lib64", "/lib64", "--dev", "/dev", "--proc", "/proc",
           "--tmpfs", "/tmp", "--ro-bind", str(work), "/lab", "--chdir", "/lab",
           "--setenv", "HOME", "/tmp", "--setenv", "PATH", "/usr/bin:/bin", *args]
    p = subprocess.run(cmd, text=True, capture_output=True, timeout=12)
    check(bool(p.returncode) == expect_exit, [args, p.returncode, p.stderr])
    return (p.stderr if expect_exit else p.stdout).strip()


def execute(work):
    report = {"rustc": subprocess.check_output(["rustc", "-V"], text=True).strip(),
              "sdk_sha256": sha(SDK), "probe_sha256": sha(SOURCE),
              "sdk_export": build(work), "repetitions": REPETITIONS}
    for name in ("48", "38"):
        exe = work / f"wt{name}"
        shutil.copyfile(os.environ["WASMTIME" + name], exe)
        exe.chmod(0o500)
        version = sandbox(work, ["./" + exe.name, "--version"])
        check(version.startswith("wasmtime " + name + "."), version)
        report[exe.name] = {"version": version, "sha256": sha(exe)}
    data = work / "data"
    data.mkdir()
    (data / "input").write_text("AIOS")
    shutil.copy("/usr/bin/echo", data / "echo")
    grant = ["--dir", "data::data"]
    thread = ["-S", "threads=y", "-W", "threads=y"]
    commands = {
        "linux": ["./linux/probe"],
        "p2-wt48": ["./wt48", "run", *grant, "p2/probe.wasm"],
        "p2-wt38": ["./wt38", "run", *grant, "p2/probe.wasm"],
        "p1t-wt38": ["./wt38", "run", *thread, *grant, "p1t/probe.wasm"],
    }
    trials = []
    for _ in range(REPETITIONS):
        sample = {}
        for name, command in commands.items():
            sample[name] = {}
            for case in CASES:
                result = sandbox(work, [*command, case])
                allowed = (name == "linux" or case in ("compute", "file")
                           or (case == "background" and name == "p1t-wt38"))
                check(result == "ok" if allowed else result.startswith("error Unsupported"),
                      [name, case, result])
                sample[name][case] = result
        no_dir = sandbox(work, ["./wt48", "run", "p2/probe.wasm", "file"])
        check(no_dir.startswith("error NotFound"), no_dir)
        sample["p2-wt48-no-directory"] = no_dir
        unsupported = sandbox(work, ["./wt48", "run", *thread, *grant, "p1t/probe.wasm",
                                     "background"], expect_exit=True)
        check("flag is no longer supported" in unsupported, unsupported)
        sample["p1t-wt48-flag"] = unsupported
        trials.append(sample)
    check(all(r == trials[0] for r in trials), "Mismatch between runs")
    report["observations"] = trials[0]
    return report


if __name__ == "__main__":
    (ROOT / 'target').mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target", prefix="wasi-sdk-") as tmp:
        print(json.dumps(execute(Path(tmp)), indent=2))
