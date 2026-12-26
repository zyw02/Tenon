"""Exercise both modes of the same host. Run after kernel prepare."""
import json
import os
from contextlib import contextmanager
from pathlib import Path
import select
import signal
import subprocess as sp
import tempfile

import lab


def start(*args, interactive=False, cwd=None):
    return sp.Popen([lab.PROGRAM, *args], stdin=sp.PIPE if interactive else sp.DEVNULL,
                    stdout=sp.PIPE, stderr=sp.PIPE, env=lab.ENV, text=True, cwd=cwd)


def read(proc):
    lab.require(select.select([proc.stdout], [], [], 15)[0], "host startup timed out")
    line = proc.stdout.readline()
    if not line:
        raise AssertionError(proc.communicate(timeout=10))
    return json.loads(line)


@contextmanager
def procfs():
    fd = os.open("/proc", os.O_RDONLY | os.O_DIRECTORY)
    try:
        yield Path(f"/proc/thread-self/fd/{fd}")
    finally:
        os.close(fd)


def visibility(root):
    rows = (root / "thread-self/fdinfo" / root.name).read_bytes().splitlines()
    mount = next(row.split()[1] for row in rows if row.startswith(b"mnt_id:"))
    mounts = (root / "thread-self/mountinfo").read_bytes().splitlines()
    line = next((m for m in mounts if m.startswith(mount + b" ")), b"")
    entry, _, filesystem = line.partition(b" - ")
    info = filesystem.split()
    lab.require(entry.split()[3:5] == [b"/", b"/proc"] and len(info) >= 3
                and info[0] == b"proc", "cannot identify procfs mount")
    options = info[2].split(b",")
    lab.require(all(
        not opt.startswith(b"hidepid=") or opt in (b"hidepid=off", b"hidepid=0")
        for opt in options), "cannot verify child processes with filtered procfs")
    return mount, root.stat().st_ino, options


def check_children(root, pid, parent):
    # Check PPid independently through status. Per-thread lists can miss
    # children when a worker exits while the test walks the host's tasks.
    parents = {}
    for entry in root.iterdir():
        if not entry.name.isdecimal():
            continue
        try:
            rows = (entry / "status").read_bytes().splitlines()
        except (FileNotFoundError, ProcessLookupError):
            try:
                entry.stat()
            except (FileNotFoundError, ProcessLookupError):
                continue
            raise
        fields = dict(row.split(b":", 1) for row in rows if b":" in row)
        lab.require(fields[b"Pid"].strip() == entry.name.encode(), entry)
        parents[entry.name] = str(int(fields[b"PPid"]))
    lab.require(parents.get(pid) == parent, "host missing from process list")
    lab.require(pid not in parents.values(), pid)


def check_resident(root, proc, first):
    # Visibility must remain stable while sampling. Compare both the held
    # mount and the current /proc at the end, including any hidepid changes.
    before = visibility(root)
    status = (root / "self/status").read_bytes().splitlines()
    pids = next((row.split()[1:] for row in status if row.startswith(b"NSpid:")), [])
    # Without CONFIG_PID_NS there is no NSpid field or translation.
    parent = os.readlink(root / "self")
    pid = str(proc.pid)
    if len(pids) > 1:
        fd = os.pidfd_open(proc.pid)
        try:
            fields = (root / "thread-self/fdinfo" / str(fd)).read_bytes().splitlines()
            pid = next(str(int(row.split()[1])) for row in fields if row.startswith(b"Pid:"))
        finally:
            os.close(fd)
    lab.require((root / pid / "exe").samefile(lab.PROGRAM), first)
    for t in (root / pid / "task").iterdir():
        lab.require((t/"comm").read_bytes().rstrip(b"\n") != b"plugin-stdin", t)
    # This fixture stays idle and never starts or reaps children. The
    # separate process.py trace covers transient forks during plugin calls.
    check_children(root, pid, parent)
    with procfs() as current:
        lab.require(visibility(root) == before == visibility(current), "procfs changed during sampling")


def resident(process, sig, loaded):
    with process as proc:
        try:
            first = read(proc)
            lab.require(first["pid"] == proc.pid and first["state"] == "started", first)
            lab.require(first["loaded"] == loaded and len(first["selected"]) == loaded, first)
            with procfs() as root:
                check_resident(root, proc, first)
            lab.require(proc.poll() is None, "stdin EOF terminated a resident host")
            proc.send_signal(sig)
            out, err = proc.communicate(timeout=15)
            lab.require(proc.returncode == 0, (out, err))
            last = json.loads(out)
            lab.require(last["state"] == "stopped" and last["pid"] == proc.pid, last)
            lab.require(last["selected"] == [] and last["loaded"] == 0
                        and last["unmapped"] == loaded, last)
            print("resident", sig.name, first, last)
        finally:
            if proc.poll() is None:
                proc.kill()


def exercise(root):
    lab.check_sdk()
    images, dist = root/"plugins", root/"artifacts"
    # A bare host must never scan the working directory for configuration.
    lab.write_profile(root, [{"id": "bad", "name": "missing"}], "default")
    resident(start(cwd=root), signal.SIGTERM, 0)
    resident(start("--serve", cwd=root), signal.SIGINT, 0)
    resident(sp.Popen([lab.PROGRAM, "serve"],
                      stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.PIPE, text=True, cwd=root,
                      env=dict(os.environ, PLUGIN_SDK_HOME=str(lab.HOME))), signal.SIGTERM, 0)
    rows = [{"id": "echo", "name": "echo-v1"},
            {"id": "idle", "name": "not-installed", "disabled": True}]
    lab.write_profile(images, rows, "test")
    for cmd in [("--serve", images, "--profile", "test"),
                ("--serve", images, "--profile", "../test"),
                ("--serve", images, "--profile", "missing"),
                ("--console",), ("--serve", "--profile", "test")]:
        res = sp.run([lab.PROGRAM, *cmd], stdin=sp.DEVNULL, env=lab.ENV,
                     capture_output=True, timeout=12)
        lab.require(res.returncode != 0 and not res.stdout, (cmd, res))
    digest = lab.build("echo-v1", lab.HERE/"basic/echo.rs", dist)
    lab.approve(dist, "echo-v1", digest, True, images, "test")
    resident(start("--serve", images, "--profile", "test"), signal.SIGTERM, 1)
    for flags in (["--console"], []):
        res = sp.run([lab.PROGRAM, *flags, images, "--profile", "test"],
                     input='call example.echo send "hello"\nstop\n', env=lab.ENV,
                     text=True, capture_output=True, check=True, timeout=15)
        first, reply, last = map(json.loads, res.stdout.splitlines())
        lab.require(first["selected"] == {"echo": "echo-v1"} and reply["result"] == "hello",
                    (first, reply))
        lab.require(first["pid"] == last["pid"] and not last["mapped"] and last["unmapped"] == 1, last)
    # Closing stdin is a normal console stop. A signal must also work when
    # the caller holds the input pipe open.
    for by_signal in (False, True):
        with start("--console", images, "--profile", "test", interactive=True) as proc:
            try:
                first = read(proc)
                if by_signal:
                    proc.terminate()
                else:
                    proc.stdin.close()
                last = read(proc)
                lab.require(first["pid"] == last["pid"] == proc.pid and not last["mapped"], last)
                lab.require(proc.wait(timeout=10) == 0, last)
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("one host: empty and profiled starts, invalid inputs, console call, EOF, INT, TERM and clean unload")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory))
