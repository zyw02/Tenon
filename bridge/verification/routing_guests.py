"""Optional independent Linux boots inside the private routing test networks.

Only the sealed container runs QEMU. User networking forwards its service port
within that container's namespace. No host port, TAP, KVM or privileged mode.
"""
import hashlib
import lzma
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile


INIT = r"""#!/bin/busybox sh
set -e
/bin/busybox --install -s /bin
export PATH=/bin HOME=/tmp
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
stty -echo -onlcr
echo "GUEST $(cat /proc/sys/kernel/random/boot_id) $(uname -r)"
@CLOCK@
@MODULES@
ip link set lo up
ip link set eth0 up
ip addr add 10.0.2.15/24 dev eth0
ip route add default via 10.0.2.2
for param in $(cat /proc/cmdline); do
    case "$param" in relay=*) echo "${param#relay=} faults" >/etc/hosts;; esac
done
echo 'nobody:x:65534:65534:nobody:/tmp:/bin/sh' >/etc/passwd
echo 'nogroup:x:65534:' >/etc/group
@EXPORT@
su -p -s /bin/sh nobody -c @COMMAND@ || true
poweroff -f
"""

LAUNCH = """#!/bin/sh
set -eu
relay=$(python3 -c 'import socket; print(socket.gethostbyname("faults"))')
exec /vm/loader --library-path /vm/lib /vm/qemu -nodefaults -no-reboot -display none \\
    -serial stdio -accel tcg -cpu max -m 384M -smp 1 -rtc base=utc,clock=host \\
    -L /vm/firmware -bios /vm/bios -kernel /vm/kernel -initrd /guest.gz \\
    -append "console=ttyS0 quiet panic=-1 net.ifnames=0 random.trust_cpu=on relay=$relay" \\
    -netdev "user,id=lan,hostfwd=tcp::$1-:$1" -device virtio-net-pci,netdev=lan,romfile=
"""


def libraries(binary):
    linked = subprocess.check_output(["ldd", binary], text=True)
    if "not found" in linked:
        raise RuntimeError(f"missing shared libraries for {binary}")
    return [Path(p) for p in re.findall(r"(/\S+)\s+\(0x", linked)]


def copy(src, dest, mode=0o444):
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dest)
    dest.chmod(mode)


class Guests:
    """Prepare one read-only emulator and a private initramfs per incarnation."""
    def __init__(self, temp):
        if os.uname().machine != "x86_64":
            raise RuntimeError("the guest test requires Linux x86_64")
        self.root = temp / "vm"
        self.root.mkdir(mode=0o755)
        qemu = shutil.which("qemu-system-x86_64")
        self.busybox = shutil.which("busybox")
        if not (qemu and self.busybox and shutil.which("cpio")):
            raise RuntimeError("provide QEMU, static BusyBox and GNU cpio on PATH")
        copy(qemu, self.root / "qemu", 0o555)
        # Optional simulator-only setting for TCP burst tests. The guest
        # and every application continue to use their original libraries.
        forwarding = os.getenv("ROUTING_GUEST_SLIRP")
        self.forwarder_sha256 = None
        for lib in libraries(qemu):
            if lib.name.startswith("ld-linux"):
                copy(lib, self.root / "loader", 0o555)
            else:
                target = self.root / "lib" / lib.name
                if lib.name == "libslirp.so.0":
                    copy(forwarding or lib, target)
                    self.forwarder_sha256 = hashlib.sha256(target.read_bytes()).hexdigest()
                else:
                    copy(lib, target)
        if forwarding and not self.forwarder_sha256:
            raise RuntimeError("this QEMU does not link libslirp.so.0 dynamically")
        copy(os.environ.get("ROUTING_GUEST_KERNEL", f"/boot/vmlinuz-{os.uname().release}"),
             self.root / "kernel")
        copy(os.environ.get("ROUTING_GUEST_BIOS", "/usr/share/seabios/bios-256k.bin"), self.root / "bios")
        firmware = Path(os.environ.get("ROUTING_GUEST_FIRMWARE", "/usr/share/qemu"))
        for name in ("kvmvapic.bin", "linuxboot.bin", "linuxboot_dma.bin"):
            copy(firmware / name, self.root / "firmware" / name)
        for folder in [self.root, self.root / "lib", self.root / "firmware"]:
            folder.chmod(0o555 if folder != self.root else 0o755)
        launcher = self.root / "start"
        launcher.write_text(LAUNCH)
        launcher.chmod(0o555)
        self.modules = [Path(p) for p in os.getenv("ROUTING_GUEST_MODULES", "").split(os.pathsep) if p]

    def launch(self, name, identity, files, command, env):
        archive = self.root.parent / (identity + ".cpio.gz")
        with tempfile.TemporaryDirectory(dir=self.root.parent) as tmp:
            tree = Path(tmp)
            for sub in ("bin", "dev", "etc", "proc", "sys", "tmp"):
                (tree / sub).mkdir()
            copy(self.busybox, tree / "bin/busybox", 0o555)
            for src, dst in files.items():
                path = tree / dst.lstrip("/")
                if src.is_dir():
                    shutil.copytree(src, path)
                    path.parent.chmod(0o755)
                else:
                    copy(src, path, 0o555)
                    for lib in libraries(src):
                        copy(lib, tree / lib.relative_to("/"), 0o555)
            load = []
            for i, module in enumerate(self.modules):
                content = module.read_bytes()
                if module.suffix == ".xz":
                    content = lzma.decompress(content)
                (tree / f"{i}.ko").write_bytes(content)
                load.append(f"insmod /{i}.ko")
            # The caller and provider get different credentials. Never
            # publish these values in the kernel command line or boot log.
            exports = "\n".join(f"export {k}={shlex.quote(v)}" for k, v in env.items())
            # Lag one guest beyond the product's five-second local
            # readiness budget. This changes only that guest's clock.
            clock = 'date -u -s "@$(($(date +%s) - 7))" >/dev/null' if name == "c1" else ""
            script = INIT.replace("@CLOCK@", clock).replace("@MODULES@", "\n".join(load))
            script = script.replace("@EXPORT@", exports)
            (tree / "init").write_text(script.replace("@COMMAND@", shlex.quote(shlex.join(command))))
            (tree / "init").chmod(0o700)
            for folder in tree.rglob("*"):
                if folder.is_dir():
                    folder.chmod(0o755)
            tree.chmod(0o755)
            with archive.open("wb") as out:
                subprocess.run(["bash", "-o", "pipefail", "-c",
                                "find . -print0 | cpio --null --owner=0:0 -o -H newc --quiet | gzip -1"],
                               cwd=tree, check=True, stdout=out)
        archive.chmod(0o444)
        port = "7443" if not name.startswith("c") else "8080"
        return ["/bin/sh", "/vm/start", port], {self.root: "/vm", archive: "/guest.gz"}
