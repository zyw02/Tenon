"""Run the same Profile replicas on a private Ethernet switch with no host interface."""
import asyncio
import lzma
import os
from pathlib import Path
import re
import shlex
import shutil
import socket
import subprocess
import tempfile

from links import Network, NODES, REPLICA


ADDRESSES = (*NODES, "registry")


def ip(name):
    return f"192.0.2.{1 + ADDRESSES.index(name)}"


MAC = {name: bytes.fromhex(f"5254005550{i:02x}") for i, name in enumerate(ADDRESSES, 1)}


def install_runtime(tree, binary, env):
    target = tree / "test"
    shutil.copy(binary, target)
    output = subprocess.check_output(["ldd", binary], text=True, env=env)
    if "not found" in output:
        raise RuntimeError(output)
    for raw in re.findall(r"(/\S+)\s+\(0x", output):
        lib = Path(raw)
        dest = tree / ("runtime/" + lib.name if lib.parent == Path(env["LD_LIBRARY_PATH"])
                       else lib.relative_to("/"))
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(lib, dest)


def initrd(folder, name, binary, env, deploy=None):
    # Do not ship other nodes' signing keys, the CA private key or the
    # other role's plugin. The guest can learn public pins independently.
    archive = folder / f"{name}.cpio.gz"
    with tempfile.TemporaryDirectory(dir=folder) as temp:
        tree = Path(temp)
        for path in ("bin", "dev", "etc", "proc", "sys", "tmp", "state", "runtime"):
            (tree / path).mkdir()
        shutil.copy(shutil.which("busybox"), tree / "bin/busybox")
        install_runtime(tree, binary, env)
        certs = Path(env["PROFILE_CERTS"])
        shutil.copytree(certs / name, tree / "certs" / name)
        for peer in NODES:
            if peer != name:
                dst = tree / "certs" / peer
                dst.mkdir()
                shutil.copy(certs / peer / f"{peer}.der", dst)
        if deploy is None and name != "p1":
            role = "agent" if name.startswith("w") else "controller"
            images = Path(env["PROFILE_IMAGES"])
            dest = tree / "images"
            shutil.copytree(images / "profiles" / role, dest / "profiles" / role)
            for suffix in (".so", ".approved.json"):
                shutil.copy(images / (role + suffix), dest)

        modules = [p for p in os.getenv("ROUTING_GUEST_MODULES", "").split(os.pathsep) if p]
        if name == "p1" and os.getenv("ROUTING_GUEST_BLOCK_MODULE"):
            modules.append(os.environ["ROUTING_GUEST_BLOCK_MODULE"])
        load = []
        for n, path in enumerate(modules):
            src = Path(path)
            data = src.read_bytes()
            if src.suffix == ".xz":
                data = lzma.decompress(data)
            (tree / f"{n}.ko").write_bytes(data)
            load.append(f"insmod /{n}.ko")

        settings = dict(LD_LIBRARY_PATH="/runtime", PROFILE_IMAGES="/images",
                        PROFILE_CERTS="/certs", PROFILE_STORE="/state",
                        PROFILE_NODE=name, PROFILE_INVENTORY="null",
                        PROFILE_DIRECTORY=f"{ip('p1')}:17443", PROFILE_LISTEN=f"{ip(name)}:17443",
                        PROFILE_TIMEOUT_MS="5000")
        init = ["#!/bin/busybox sh", "set -eu", "/bin/busybox --install -s /bin",
                "export PATH=/bin", "mount -t proc proc /proc", "mount -t sysfs sysfs /sys",
                "mount -t devtmpfs devtmpfs /dev", "stty -echo -onlcr",
                'echo "BOOT $(cat /proc/sys/kernel/random/boot_id) $(uname -r) '
                '$(grep -c ^processor /proc/cpuinfo)"',
                *load, "ip link set lo up", "ip link set eth0 up",
                f"ip addr add {ip(name)}/24 dev eth0"]
        if name == "p1":
            init.append("mount -t ext4 /dev/vda /state")
        if deploy is None:
            init += [f"export {k}={shlex.quote(v)}" for k, v in settings.items()]
            init.append(shlex.join(["/test", *REPLICA]) + " || true")
        else:
            init.extend(deploy(tree, name))
        init.append("poweroff -f")
        (tree / "init").write_text("\n".join(init) + "\n")
        (tree / "init").chmod(0o700)
        with archive.open("wb") as out:
            subprocess.run(["bash", "-o", "pipefail", "-c",
                            "find . -print0 | cpio --null -o -H newc --quiet | gzip -1"],
                           cwd=tree, stdout=out, check=True)


class Guests(Network):
    """QEMU socket netdev uses length-prefixed Ethernet frames over a socketpair."""
    replicas = NODES
    deploy = None

    def __init__(self, *args):
        super().__init__(*args)
        self.ports = {}
        self.pumps = {}
        self.disk = self.folder / "authority.ext4"
        self.seen_boots = set()

    async def prepare(self):
        for name in ("qemu-system-x86_64", "busybox", "mkfs.ext4", "cpio", "gzip"):
            if not shutil.which(name):
                raise RuntimeError(f"missing guest tool: {name}")
        if not Path(os.getenv("ROUTING_GUEST_KERNEL", "")).is_file():
            raise RuntimeError("set ROUTING_GUEST_KERNEL to the guest Linux kernel image")
        self.disk.touch()
        os.truncate(self.disk, 64 << 20)
        subprocess.run(["mkfs.ext4", "-q", "-F", "-d", self.folder / "volume", self.disk],
                       check=True)
        for name in self.replicas:
            initrd(self.folder, name, self.binary, self.env, self.deploy)

    def address(self, src, dst):
        return f"{ip(dst)}:17443"

    async def pump(self, src, reader):
        try:
            while True:
                header = await reader.readexactly(4)
                size = int.from_bytes(header, "big")
                if not 14 <= size <= 65536:
                    raise ValueError(f"malformed test frame {size}")
                packet = await reader.readexactly(size)
                for dst, writer in list(self.ports.items()):
                    if dst == src or (packet[:6] != MAC[dst] and not packet[0] & 1):
                        continue
                    if (src, dst) in self.blocked:
                        self.affected[src, dst] += size
                        continue
                    writer.write(header + packet)
                    try:
                        await writer.drain()
                    except ConnectionError:
                        pass  # guest removed during forwarding
        except (asyncio.IncompleteReadError, ConnectionError):
            pass

    async def start(self, name):
        host, card = socket.socketpair()
        args = ["qemu-system-x86_64", "-nodefaults", "-display", "none", "-no-reboot",
                "-serial", "stdio", "-accel", "tcg", "-cpu", "max", "-m", "512M", "-smp", "1",
                "-rtc", "base=utc,clock=host", "-kernel", os.environ["ROUTING_GUEST_KERNEL"],
                "-initrd", self.folder / f"{name}.cpio.gz",
                "-append", "console=ttyS0 quiet panic=-1 net.ifnames=0 random.trust_cpu=on",
                "-netdev", f"socket,id=lan,fd={card.fileno()}",
                "-device", f"virtio-net-pci,netdev=lan,mac={MAC[name].hex(':')},romfile="]
        for key, flag in [("BIOS", "-bios"), ("FIRMWARE", "-L")]:
            if path := os.getenv("ROUTING_GUEST_" + key):
                args.extend([flag, path])
        if name == "p1":
            args.extend(["-drive", f"file={self.disk},if=none,id=store,format=raw,cache=writeback",
                         "-device", "virtio-blk-pci,drive=store,romfile="])
        with card:
            child = await asyncio.create_subprocess_exec(
                *args, pass_fds=(card.fileno(),), stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT)
        self.nodes[name] = child
        reader, self.ports[name] = await asyncio.open_connection(sock=host)
        self.pumps[name] = asyncio.create_task(self.pump(name, reader))
        address = await asyncio.wait_for(self.receive(name), 90)
        boot, kernel, cpus = self.boots.pop(name)
        if boot in self.seen_boots or address != self.address(None, name) or cpus != 1:
            raise RuntimeError(f"guest identity mismatch: {name} {boot} {address}")
        self.seen_boots.add(boot)
        self.record("ready", node=name, boot=boot, address=address, kernel=kernel, cpus=cpus)

    async def kill(self, name):
        writer = self.ports.pop(name)
        await super().kill(name)
        writer.close()
        task = self.pumps.pop(name)
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
