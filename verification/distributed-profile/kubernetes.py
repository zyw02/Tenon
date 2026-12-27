"""Run the released Profile host against a disposable Kubernetes control plane.

The local test harness runs real etcd, kube-apiserver and
kube-controller-manager. This test supplies Pod status and starts the actual
kernel CLI hosts as local processes, with a separate TLS link for each pair.
"""

import argparse
from contextlib import ExitStack
from ipaddress import IPv4Address
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "sdk/interop/tests"))
import lab
from lab import require
import standard as std
import control_plane as plane

SOURCE = "discovery-kubernetes"
NODES = (*std.FRONTS, *std.WORKERS)
SERVICE = "agents"
PORT = "bridge"


def deployment(kubectl, addresses, ca, port):
    def create(kind, name, extra, *, labels=None):
        meta = dict(name=name, namespace="lab", labels=labels or {})
        data = dict(apiVersion="v1", kind=kind, metadata=meta, **extra)
        return json.loads(kubectl("create", "-o", "json", "-f", "-", body=json.dumps(data)).stdout)

    create("Service", SERVICE, dict(spec=dict(selector={"app": SERVICE}, ports=[
        dict(name=PORT, port=8443, targetPort=PORT, protocol="TCP")
    ])))
    create("ServiceAccount", SOURCE, {})
    kubectl("create", "rolebinding", SOURCE, "-n", "lab",
            "--role=endpoint-reader", f"--serviceaccount=lab:{SOURCE}")
    reader = f"system:serviceaccount:lab:{SOURCE}"
    permissions = {}
    for verb, resource, namespace, allowed in (
            ("list", "endpointslices.discovery.k8s.io", "lab", "yes"),
            ("list", "endpointslices.discovery.k8s.io", "default", "no"),
            ("create", "endpointslices.discovery.k8s.io", "lab", "no"),
            ("list", "pods", "lab", "no"), ("list", "secrets", "lab", "no")):
        can = kubectl("auth", "can-i", verb, resource, "-n", namespace,
                      "--as", reader, check=False).stdout.strip()
        require(can == allowed, (verb, resource, namespace, can))
        permissions[f"{verb} {resource} in {namespace}"] = can == "yes"
    token = ca.with_name("bridge-token")
    token.write_text(kubectl("create", "token", SOURCE, "-n", "lab", "--duration=1h").stdout)
    cluster = dict(kind="explicit", server=f"https://127.0.0.1:{port}",
                   ca_file=str(ca), token_file=str(token))
    uids = {}
    for name in NODES:
        _, endpoint = addresses[name].split(":")
        pod = create("Pod", name, dict(spec=dict(nodeName="test-host",
            automountServiceAccountToken=False, containers=[
                dict(name="fixture", image="example.invalid/profile:local",
                     ports=[dict(name=PORT, containerPort=int(endpoint), protocol="TCP")])
            ])), labels=dict(app=SERVICE))
        uids[name] = pod["metadata"]["uid"]
    return cluster, uids, permissions


def live_endpoints(kubectl):
    output = kubectl("get", "endpointslices", "-n", "lab", "-o", "json",
                     "-l", f"kubernetes.io/service-name={SERVICE}")
    found = {}
    for row in json.loads(output.stdout)["items"]:
        require(row["metadata"]["labels"]["endpointslice.kubernetes.io/managed-by"]
                == "endpointslice-controller.k8s.io", row["metadata"])
        ready = [e for e in (row.get("endpoints") or []) if e["conditions"].get("ready")]
        if not ready:
            continue
        port, = [p["port"] for p in row["ports"] if p["name"] == PORT and p["protocol"] == "TCP"]
        for endpoint in ready:
            pod = endpoint["targetRef"]
            address, = endpoint["addresses"]
            require(pod["namespace"] == "lab" and pod["kind"] == "Pod"
                    and pod["name"] not in found, pod)
            found[pod["name"]] = dict(uid=pod["uid"], address=f"{address}:{port}")
    return found


def reserve(address):
    with ExitStack() as stack:
        ports = {}
        for name in ("registry", "p1", *NODES):
            sock = stack.enter_context(socket.socket())
            sock.bind((address, 0))
            ports[name] = f"{address}:{sock.getsockname()[1]}"
    return ports


def hosts(work, dist, images, addresses, cluster, uids):
    certs = work / "identity"
    subprocess.run(["sh", REPO / "bridge/verification/identities.sh", certs, "p1", *NODES],
                   check=True, capture_output=True, timeout=30)
    volume = work / "volume"
    volume.mkdir()
    lab.write_json(volume / "bindings", [])
    configs = {"p1": std.profile("p1", addresses, volume, certs)}
    for name in NODES:
        config = std.profile(name, addresses, volume, certs)
        config["execution"] = std.EXECUTION
        config["plugins"][0] = std.row(SOURCE, config=dict(namespace="lab", service=SERVICE,
            port=PORT, local=name, family="ipv4", poll_ms=500, request_timeout_ms=1000,
            cluster=cluster))
        network = config["bridge"]
        grant = network.pop("peers")[0]
        group = {k: v for k, v in grant.items() if k in ("imports", "exports", "retain_bound_calls")}
        pins = work / f"{name}-trust"
        pins.mkdir()
        network.update(source=SOURCE, timeout_ms=8000,
                       peer_group=dict(**group, pins=str(pins), capacity=8))
        if name in std.FRONTS:
            network["peer_group"]["server_suffix"] = "test"
        opposite = std.WORKERS if name in std.FRONTS else std.FRONTS
        for peer in opposite:
            cert = (certs / peer / f"{peer}.der").read_bytes()
            (pins / f"{peer}.{uids[peer]}.der").write_bytes(cert)
        serialized = json.dumps(config)
        require("inventory" not in serialized
                and all(addresses[peer] not in serialized for peer in NODES if peer != name),
                f"preconfigured remote address in {name}")
        configs[name] = config
    return {n: std.Host(work, n, c, dist, images) for n, c in configs.items()}


def exercise(work, dist, images, kubectl, address, ca, port):
    addresses = reserve(address)
    cluster, uids, permissions = deployment(kubectl, addresses, ca, port)
    nodes = hosts(work, dist, images, addresses, cluster, uids)
    a, b, x, y, z = (nodes[name] for name in NODES)
    stages = []

    def ready(name, available=True):
        status = dict(phase="Running", podIP=address, podIPs=[dict(ip=address)],
                      conditions=[dict(type="Ready", status="True" if available else "False")])
        kubectl("patch", "pod", name, "-n", "lab", "--subresource=status", "--type=merge",
                "-p", json.dumps(dict(status=status)))

    def stage(entries, providers):
        active = set(entries) | set(providers)
        require(len(entries) <= len(providers), (entries, providers))
        kube = std.until(lambda: live_endpoints(kubectl), lambda rows: rows.keys() == active,
                         "the EndpointSlice controller's ready endpoints", seconds=20)
        require(kube == {n: dict(uid=uids[n], address=addresses[n]) for n in active}, kube)
        processes = {}
        for name in sorted(active):
            host = nodes[name]
            opposite = providers if name in entries else entries
            info = host.ready(*opposite)
            require(info["links"].keys() == {"p1", *opposite}
                    and all(info["links"][n]["incarnation"] == kube[n]["uid"] for n in opposite), info)
            status = host.status()
            roles = {"controller", "agent"} & set(status["selected"])
            require(roles == ({"controller"} if name in entries else {"agent"})
                    and SOURCE in status["selected"], status["selected"])
            processes[name] = dict(boot=host.boots[-1], selected=status["selected"],
                                   source=info["source"], peers=list(opposite))
        stages.append(dict(controllers=entries, agents=providers, endpoints=kube, hosts=processes))
        print(f"{len(entries)}C{len(providers)}A", flush=True)

    try:
        for host in (nodes["p1"], x, y, a):
            host.start()
        a.ready()
        empty = std.view(a, 0)
        require(not live_endpoints(kubectl) and set(a.network()["links"]) == {"p1"}, "unready Pods became routes")
        for host in (x, y, a):
            ready(host.name)
        stage(("c1",), ("w1", "w2"))
        first = std.instance_map(a, 2)
        old = std.create(a, "w1", first["w1"], key="session")

        b.start()
        ready(b.name)
        b.ready("w1", "w2")
        std.check_edit(b, old, "w1", who="red-two")
        require(std.instance_map(b, 2) == first and std.count(b, first["w1"]) == 2, first)
        stage(("c1", "c2"), ("w1", "w2"))

        z.start()
        growth = std.watch_change(b, std.view(b, 2), 3, lambda: ready(z.name))
        stage(("c1", "c2"), ("w1", "w2", "w3"))
        expanded = std.instance_map(b, 3)
        require(all(expanded[n] == first[n] for n in first), expanded)
        new = std.create(b, "w3", expanded["w3"], key="new", who="red-two")
        std.check_edit(b, old, "w1", who="red-two")
        require(std.count(b, first["w1"]) == 3 and std.count(b, expanded["w3"]) == 1
                and std.count(b, expanded["w2"]) == 0, expanded)

        # Remove readiness while the original Agent process and its TLS pin
        # still exist, so the withdrawal must come from Kubernetes.
        removal = std.watch_change(b, growth[-1], 2, lambda: ready(y.name, False))
        require(y.process.poll() is None and "agent" in y.status()["selected"], "lost the live Agent")
        require(std.instance_map(b, 2) == {"w1": expanded["w1"], "w3": expanded["w3"]}, expanded)
        std.reject(lambda: b.request({"Location": expanded["w2"]}), "routing: Unavailable")
        y.stop()
        kubectl("delete", "pod", "w2", "-n", "lab", "--grace-period=0", "--force", "--wait=false")
        stage(("c1", "c2"), ("w1", "w3"))
        require(b.request("Lookup", "session", "red-two") == {"Owner": old}, old)
        std.check_edit(b, old, "w1", who="red-two")
        require(std.count(b, expanded["w1"]) == 4 and std.count(b, expanded["w3"]) == 1, expanded)
        for host in (a, b, x, z, nodes["p1"]):
            host.stop()
        return dict(stages=stages, confirmed_empty=empty, initial_instances=first,
                    expanded_instances=expanded, bindings=dict(session=old, new=new),
                    role_edits={"w1": 4, "w3": 1}, expanded_watch=growth, withdrawn_watch=removal,
                    role_permissions=permissions)
    except Exception:
        for name, host in nodes.items():
            stderr = host.folder / "stderr"
            if stderr.exists() and stderr.stat().st_size:
                print(f"{name}: {stderr.read_text()[-1200:]}", file=sys.stderr)
        raise
    finally:
        for host in nodes.values():
            host.kill()


def build_source(manifest, dist):
    # Resolve and compile the external Cargo graph through the released CLI.
    # A cold compilation can exceed the single-file fixture helper's deadline.
    source = ["--src", manifest.resolve()] if manifest else ["--standard"]
    subprocess.run([lab.PROGRAM, "build", SOURCE, *source, "--dist", dist],
                   env=dict(os.environ, PLUGIN_SDK_HOME=str(lab.HOME)), check=True, timeout=1800)
    image, _ = lab.package_files(dist, SOURCE)
    digest = lab.sha(image)
    require(lab.package_manifest(dist, SOURCE)["dylib"]["sha256"] == digest, SOURCE)
    return digest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True,
                        help="directory with etcd, kube-apiserver, kube-controller-manager and kubectl")
    parser.add_argument("--address", type=IPv4Address, required=True,
                        help="non-loopback IPv4 assigned to this machine for host listeners")
    parser.add_argument("--plugin", type=Path,
                        help="optional explicit Cargo.toml for a development build")
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    if args.address.is_loopback or args.address.is_multicast or args.address.is_unspecified:
        parser.error("--address must identify a non-loopback unicast interface")
    binaries = args.bin_dir.resolve()
    for name in ("etcd", "kube-apiserver", "kube-controller-manager", "kubectl"):
        if not os.access(binaries / name, os.X_OK):
            parser.error(f"missing executable {name} in --bin-dir")
    if args.plugin and not args.plugin.is_file():
        parser.error("provide an existing --plugin Cargo.toml")
    require(not args.report.exists(), "choose a new report path")

    os.umask(0o077)
    sdk = lab.cli("sdk-id")
    with TemporaryDirectory(prefix="profile-kube-") as tmp:
        root = Path(tmp).resolve()
        dist, api, work = (root / n for n in ("dist", "api", "hosts"))
        api.mkdir()
        work.mkdir()
        images = {name: lab.build(name, std.SOURCES / f"{name}.rs", dist)
                  for name in ("controller", "ingress", "agent", "store")}
        images[SOURCE] = build_source(args.plugin, dist)
        ports = plane.ports(4)
        plane.certs(api, ports[2])
        with plane.services(api, binaries) as (run, kubectl, processes):
            plane.start(run, kubectl, str(api / "admin.json"), ports,
                        failed=lambda: any(p.poll() is not None for p in processes.values()))
            data = exercise(work, dist, images, kubectl, str(args.address), api / "ca.crt", ports[2])
            data["control_plane"] = {name: child.pid for name, child in processes.items()}
    lab.write_json(args.report, dict(kernel=lab.sha(lab.PROGRAM), sdk=sdk, images=images, **data))


if __name__ == "__main__":
    main()
