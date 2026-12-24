"""Linux/x86_64 integration run. Two Linux kernels, no port exposed to the host.

Requires a bootable kernel with built-in virtio-net, PCI and initramfs support,
qemu-system-x86_64, static busybox, cpio, openssl and a locally built example.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import tempfile
import time

SCRIPT = r"""#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
ip link set lo up
ip link set eth0 up || exit 1
ip addr add 192.0.2.@OCTET@/24 dev eth0
echo "BOOT @ROLE@ $(cat /proc/sys/kernel/random/boot_id) $(uname -r)"
ip -o addr show eth0
@RUN@
echo "EXIT @ROLE@ $?"
sync
poweroff -f
"""

def install_js(tree, dsh):
    repo = Path(__file__).resolve().parents[2]
    for group in ["sdk/cordis", "bridge/cordis", "bridge/verification"]:
        (tree / group).mkdir(parents=True, exist_ok=True)
        for path in (repo / group).glob("*.mjs"):
            shutil.copy(path, tree / group / path.name)
    shutil.copy(dsh / "package.json", tree / "package.json")
    modules = tree / "node_modules"
    modules.mkdir()
    for pkg in ["@deepseek-ai", "@standard-schema", "zod"]:
        shutil.copytree(dsh / "node_modules" / pkg, modules / pkg, symlinks=True)

def initrd(folder, role, binary, busybox, certs, dsh=None, burst=False, guest=None):
    tree = folder / role
    tree.mkdir()
    for name in ["bin", "dev", "proc", "sys", "tmp"]:
        (tree / name).mkdir()
    run = "/node " + role + " tls 192.0.2.1:17443 /cert"
    if dsh is not None and role == "edge":
        binary = shutil.which("node")
        install_js(tree, dsh)
        run = ("AIOS_DSH_ROOT=/ /node /bridge/verification/cordis-peer.mjs"
               " --device 192.0.2.1:17443 /cert")
    elif dsh is not None:
        run = "AIOS_BRIDGE_JS_EVENTS=1 AIOS_BRIDGE_REQUIRE_SKILLS=1 " + run
    if guest is not None and role == "edge":
        # Static Go service binary and the independently built AIOS TLS adapter.
        binary = binary.parent.parent / "aios-worker"
        shutil.copy(guest, tree / "guest")
        (tree / "worker.json").write_text(json.dumps({
            "id": "edge", "peer": "control", "scope": "device", "address": "tls://192.0.2.1:17443",
            "tls": {"ca": "cert/ca.der", "chain": ["cert/edge.der"], "key": "cert/edge.key.der",
                    "peer": "cert/control.der"}, "driver": {"program": "/guest"},
        }))
        run = "/node /worker.json --once && echo PASS edge"
    if burst:
        run = "AIOS_BRIDGE_BURST=1 " + run
    shutil.copyfile(binary, tree / "node")
    (tree / "node").chmod(0o755)
    shutil.copy(busybox, tree / "bin/busybox")
    libs = subprocess.check_output(["ldd", binary], text=True)
    for lib in re.findall(r"(/\S+)\s+\(0x", libs):
        path = tree / lib.lstrip("/")
        path.parent.mkdir(exist_ok=True, parents=True)
        shutil.copy(lib, path)
    shutil.copytree(certs / role, tree / "cert")
    (tree / "init").write_text(SCRIPT.replace("@ROLE@", role).replace("@RUN@", run)
                              .replace("@OCTET@", "1" if role == "edge" else "2"))
    (tree / "init").chmod(0o755)
    output = folder / f"{role}.cpio.gz"
    with output.open("wb") as archive:
        subprocess.run(["bash", "-o", "pipefail", "-c",
                        "find . -print0 | cpio --null -o -H newc --quiet | gzip -1"],
                       cwd=tree, check=True, stdout=archive)
    return output

def demo(options, workspace):
    certs = workspace / "ephemeral"
    subprocess.run(["sh", Path(__file__).with_name("identities.sh"), certs], check=True)
    boot_id = set()
    guests = {}
    roles = ["edge", "control"]
    images = {role: initrd(workspace, role, options.example, options.busybox, certs, options.dsh, options.burst, options.guest)
              for role in roles}
    left, right = socket.socketpair()
    try:
        for idx, (role, dev) in enumerate(zip(roles, [left, right]), start=1):
            console = workspace / f"{role}.log"
            cmd = [options.qemu, "-nodefaults", "-no-reboot", "-display", "none",
                   "-serial", "stdio", "-accel", "tcg", "-cpu", "max", "-m",
                   "640M" if options.dsh and role == "edge" else "384M",
                   "-smp", "1", "-kernel", options.kernel, "-initrd", images[role],
                   "-append", "console=ttyS0 panic=-1 quiet net.ifnames=0 random.trust_cpu=on",
                   "-netdev", f"socket,id=lan,fd={dev.fileno()}",
                   "-device", f"virtio-net-pci,netdev=lan,mac=52:54:00:12:34:0{idx},romfile="]
            if options.bios:
                cmd.extend(["-bios", options.bios])
            if options.firmware:
                cmd.extend(["-L", options.firmware])
            with console.open("w") as out:
                proc = subprocess.Popen(cmd, stdout=out, stderr=subprocess.STDOUT, pass_fds=(dev.fileno(),))
            guests[role] = (proc, console)
            dev.close()
        deadline = time.monotonic() + options.timeout
        while any(proc.poll() is None for proc, _ in guests.values()) and time.monotonic() < deadline:
            if any(proc.poll() is not None and f"EXIT {role} 0" not in log.read_text(errors="replace")
                   for role, (proc, log) in guests.items()):
                break
            time.sleep(0.25)
        for role, (proc, console) in guests.items():
            body = console.read_text(errors="replace")
            boot_id.update(re.findall(r"BOOT \w+ ([\w-]{36})", body))
            assert proc.poll() == 0 and f"EXIT {role} 0" in body and f"PASS {role}" in body, role
            if options.dsh and role == "edge":
                assert "PASS @deepseek-ai/dsh-skill" in body
            if options.dsh and role == "control":
                for name in ["blue", "green"]:
                    assert f"DSH skills.get(item-42) -> {name}" in body
                    assert f"PASS Rust ↔ Cordis {name}: emit, parallel, serial, async waterfall and veto" in body
            if options.burst and role == "control":
                assert "1000 outstanding requests, 1000 live callbacks, 1000 matched responses" in body
        assert len(boot_id) == 2, "guest kernels did not boot independently"
        print("PASS two independent kernel boots and a mutually authenticated round trip")
    finally:
        left.close()
        right.close()
        for role, (proc, console) in guests.items():
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            print(f"--- {role} ---")
            print(console.read_text(errors="replace")[-3500:])

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("example", type=Path)
    parser.add_argument("--kernel", default=f"/boot/vmlinuz-{os.uname().release}")
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--busybox", default=shutil.which("busybox"))
    parser.add_argument("--bios")
    parser.add_argument("--firmware")
    parser.add_argument("--timeout", type=int, default=140)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--dsh", type=Path, help="Use a Node.js edge device with the locked DSH dependencies")
    group.add_argument("--guest",type=Path,help="Use a statically linked AIOS/1 guest behind aios-worker")
    parser.add_argument("--burst", action="store_true", help="verify 1000 concurrent requests and callbacks")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="aios-guests-") as tmp:
        demo(args, Path(tmp))
