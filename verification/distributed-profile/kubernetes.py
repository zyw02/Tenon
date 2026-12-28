"""Run the released Profile host against a disposable Kubernetes control plane.

The local test harness runs real etcd, kube-apiserver and
kube-controller-manager. This test supplies Pod status and starts the actual
kernel CLI hosts as local processes, with a separate TLS link for each pair.
"""

import argparse
from contextlib import ExitStack
from itertools import combinations
from ipaddress import IPv4Address
import json
import os
from pathlib import Path
import shutil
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
import etcd

SERVICE_ACCOUNT = "bridge-endpoints"
NODES = (*std.FRONTS, *std.WORKERS)
SERVICE = "agents"
PORT = "bridge"


def deployment(kubectl, addresses, ca, port, nodes=NODES):
    def create(kind, name, extra, *, labels=None):
        meta = dict(name=name, namespace="lab", labels=labels or {})
        data = dict(apiVersion="v1", kind=kind, metadata=meta, **extra)
        return json.loads(kubectl("create", "-o", "json", "-f", "-", body=json.dumps(data)).stdout)

    create("Service", SERVICE, dict(spec=dict(selector={"app": SERVICE}, ports=[
        dict(name=PORT, port=8443, targetPort=PORT, protocol="TCP")
    ])))
    create("ServiceAccount", SERVICE_ACCOUNT, {})
    kubectl("create", "rolebinding", SERVICE_ACCOUNT, "-n", "lab",
            "--role=endpoint-reader", f"--serviceaccount=lab:{SERVICE_ACCOUNT}")
    reader = f"system:serviceaccount:lab:{SERVICE_ACCOUNT}"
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
    token.write_text(kubectl("create", "token", SERVICE_ACCOUNT, "-n", "lab", "--duration=1h").stdout)
    cluster = dict(kind="explicit", server=f"https://127.0.0.1:{port}",
                   ca_file=str(ca), token_file=str(token))
    uids = {}
    for name in nodes:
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


def reserve(address, nodes=NODES):
    with ExitStack() as stack:
        ports = {}
        for name in nodes:
            sock = stack.enter_context(socket.socket())
            sock.bind((address, 0))
            ports[name] = f"{address}:{sock.getsockname()[1]}"
    return ports


def configure_discovery(config, cluster, directory):
    cluster = cluster.copy()
    for field in ("ca_file", "token_file"):
        local = directory / ("kube-" + field)
        shutil.copyfile(cluster[field], local)
        local.chmod(0o600)
        cluster[field] = str(local)
    network = config["bridge"]
    network["discovery"] = dict(kind="kubernetes", namespace="lab", service=SERVICE,
                                port=PORT, family="ipv4", poll_ms=500, request_timeout_ms=1000,
                                cluster=cluster)
    return network


def check_images(host, roles, info):
    # Host.start also matches the mapped library inodes to the selected rows.
    expected = roles | ({"ingress"} if "controller" in roles else set())
    selected = host.status()["selected"]
    require(set(selected) == host.boots[-1]["images"].keys() == expected, selected)
    require(info["source"]["plugin"] == "bridge.discovery", info["source"])
    require(info["bindings"] == "etcd" and info["directory"], info)
    return selected


def hosts(work, dist, images, addresses, cluster, uids, store):
    certs = work / "identity"
    subprocess.run(["sh", REPO / "bridge/verification/identities.sh", certs, *NODES],
                   check=True, capture_output=True, timeout=30)
    configs = {}
    for name in NODES:
        config = std.profile(name, addresses, None, certs, store=store, builtin=True)
        network = configure_discovery(config, cluster, certs / name)
        grant = network.pop("peers")[0]
        group = {k: v for k, v in grant.items() if k in ("imports", "exports", "retain_bound_calls")}
        pins = work / f"{name}-trust"
        pins.mkdir()
        network.update(timeout_ms=8000,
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


def set_ready(kubectl, address, name, available=True):
    status = dict(phase="Running", podIP=address, podIPs=[dict(ip=address)],
                  conditions=[dict(type="Ready", status="True" if available else "False")])
    kubectl("patch", "pod", name, "-n", "lab", "--subresource=status", "--type=merge",
            "-p", json.dumps(dict(status=status)))


def exercise(work, dist, images, kubectl, address, ca, port, store):
    addresses = reserve(address)
    cluster, uids, permissions = deployment(kubectl, addresses, ca, port)
    nodes = hosts(work, dist, images, addresses, cluster, uids, store)
    a, b, x, y, z = (nodes[name] for name in NODES)
    stages = []

    def ready(name, available=True):
        set_ready(kubectl, address, name, available)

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
            require(info["links"].keys() == set(opposite)
                    and all(info["links"][n]["incarnation"] == kube[n]["uid"] for n in opposite), info)
            selected = check_images(host, {"controller"} if name in entries else {"agent"}, info)
            processes[name] = dict(boot=host.boots[-1], selected=selected,
                                   source=info["source"], storage=info["bindings"], peers=sorted(info["links"]))
        stages.append(dict(controllers=entries, agents=providers, endpoints=kube, hosts=processes))
        print(f"{len(entries)}C{len(providers)}A", flush=True)

    try:
        for host in (x, y, a):
            host.start()
        a.ready()
        empty = std.view(a, 0)
        require(not live_endpoints(kubectl) and not a.network()["links"], "unready Pods became routes")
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
        # The two EndpointSlice readers poll independently. Keep Y alive
        # until BOTH controllers have removed its link and reject its ID.
        for controller in (a, b):
            std.until(controller.network, lambda info: "w2" not in info["links"],
                      f"{controller.name} to withdraw the still-running w2")
            require(std.instance_map(controller, 2) == {"w1": expanded["w1"], "w3": expanded["w3"]}, expanded)
            std.reject(lambda: controller.request({"Location": expanded["w2"]}), "routing: Unavailable")
        require(y.process.poll() is None and "agent" in y.status()["selected"], "w2 exited during withdrawal")
        y.stop()
        kubectl("delete", "pod", "w2", "-n", "lab", "--grace-period=0", "--force", "--wait=false")
        stage(("c1", "c2"), ("w1", "w3"))
        require(b.request("Lookup", "session", "red-two") == {"Owner": old}, old)
        std.check_edit(b, old, "w1", who="red-two")
        require(std.count(b, expanded["w1"]) == 4 and std.count(b, expanded["w3"]) == 1, expanded)
        for host in (a, b, x, z):
            host.stop()
        return dict(storage="etcd", stages=stages, confirmed_empty=empty, initial_instances=first,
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


MESH_CONTROLLERS = ("c1", "w1")
MESH_AGENTS = ("w1", "w2", "w3")
MESH_NODES = ("c1", *MESH_AGENTS)


def mesh_hosts(work, dist, images, addresses, cluster, uids, store):
    certs = work / "identity"
    subprocess.run(["sh", REPO / "bridge/verification/identities.sh", certs, *MESH_NODES],
                   check=True, capture_output=True, timeout=30)
    configs = {}
    for name in MESH_NODES:
        config = std.profile(name, addresses, None, certs, store=store, fronts=("c1",), builtin=True)
        network = configure_discovery(config, cluster, certs / name)
        if name == "w1":
            config["plugins"].extend([std.row("controller", discover=["fixture.*"]), std.row("ingress")])
            network["issuers"] = [dict(plugin="ingress", service="fixture.ingress", issuer="fixture")]
            for pool in network["pools"]:
                pool["callers"] = ["controller"]
        pools = [pool["name"] for pool in network["pools"]]
        del network["peers"]
        pins = work / f"{name}-trust"
        pins.mkdir()
        network.update(listen=addresses[name], timeout_ms=8000,
                       peer_group=dict(mesh=True, pins=str(pins), capacity=8, server_suffix="test",
                           imports=pools if name in MESH_CONTROLLERS else [],
                           exports=pools if name in MESH_AGENTS else [], retain_bound_calls=True))
        for peer in MESH_NODES:
            # Deliberately allow the new Pod to appear before we approve it.
            if peer != name and peer != "w3":
                cert = (certs / peer / f"{peer}.der").read_bytes()
                (pins / f"{peer}.{uids[peer]}.der").write_bytes(cert)
        require(all(addresses[peer] not in json.dumps(config) for peer in MESH_NODES if peer != name),
                f"preconfigured remote address in {name}")
        configs[name] = config
    return {n: std.Host(work, n, c, dist, images) for n, c in configs.items()}


def established_mesh_dials(nodes, active, addresses):
    """Read only sockets owned by the tested hosts and bounded to mesh listeners."""
    ports = {int(addresses[name].rsplit(":", 1)[1]): name for name in MESH_NODES}
    owners = {}
    for name in active:
        for fd in Path(f"/proc/{nodes[name].process.pid}/fd").iterdir():
            try:
                target = os.readlink(fd)
            except FileNotFoundError:
                continue  # The process closed this descriptor after enumeration.
            if target.startswith("socket:["):
                owners[target[8:-1]] = name
    found = []
    for line in Path("/proc/net/tcp").read_text().splitlines()[1:]:
        fields = line.split()
        if fields[3] != "01" or fields[9] not in owners:
            continue
        peer = ports.get(int(fields[2].rsplit(":", 1)[1], 16))
        if peer is not None:
            found.append((owners[fields[9]], peer))
    return sorted(found)


def exercise_mesh(work, dist, images, kubectl, address, ca, port, store):
    addresses = reserve(address, MESH_NODES)
    cluster, uids, permissions = deployment(kubectl, addresses, ca, port, MESH_NODES)
    nodes = mesh_hosts(work, dist, images, addresses, cluster, uids, store)
    mixed, observer, initial_peer, added_peer = (nodes[name] for name in ("w1", "c1", "w2", "w3"))
    stages = []

    def ready(name, available=True):
        set_ready(kubectl, address, name, available)

    def stage(*names):
        active = set(names)
        controllers = sorted(active.intersection(MESH_CONTROLLERS))
        agents = sorted(active.intersection(MESH_AGENTS))
        require(len(controllers) <= len(agents), (controllers, agents))
        endpoints = std.until(lambda: live_endpoints(kubectl), lambda rows: rows.keys() == active,
                              "the EndpointSlice controller's ready mesh endpoints", seconds=20)
        require(endpoints == {n: dict(uid=uids[n], address=addresses[n]) for n in active}, endpoints)
        hosts = {}
        for name in sorted(active):
            host = nodes[name]
            peers = active - {name}

            def connected(info):
                links = info["links"]
                return (info["directory"] and info["source"]["state"] == "applied"
                        and links.keys() == peers
                        and all(links[n]["ready"] and links[n]["incarnation"] == uids[n] for n in peers))

            info = std.until(host.network, connected, f"{name} to establish its mesh links")
            roles = ({"controller"} if name in controllers else set()) | ({"agent"} if name in agents else set())
            selected = check_images(host, roles, info)
            hosts[name] = dict(boot=host.boots[-1], selected=selected, source=info["source"],
                               storage=info["bindings"], peers={n: info["links"][n] for n in sorted(peers)})
        pairs = list(combinations(sorted(active), 2))
        dials = std.until(lambda: established_mesh_dials(nodes, active, addresses), lambda x: x == pairs,
                          "exactly one established TCP dial from smaller to larger ID for every mesh pair")
        instances = {name: std.instance_map(nodes[name], len(agents)) for name in controllers}
        first = instances[controllers[0]]
        require(first.keys() == set(agents) and all(view == first for view in instances.values()), instances)
        stages.append(dict(controllers=controllers, agents=agents, endpoints=endpoints, hosts=hosts,
                           established_dials=dials, instances=instances))
        print(f"mesh {len(controllers)}C{len(agents)}A {len(dials)} TCP pairs", flush=True)
        return first

    try:
        for host in (initial_peer, mixed):
            host.start()
        mixed.ready()
        require(not live_endpoints(kubectl) and not mixed.network()["links"],
                "unready Pods appeared in the mesh")
        local_only = std.instance_map(mixed, 1)
        require(local_only.keys() == {"w1"}, local_only)
        local = std.create(mixed, "w1", local_only["w1"], key="local-session")
        ready("w1")
        ready("w2")
        first = stage("w1", "w2")
        require(first["w1"] == local["instance"], first)
        remote = std.create(mixed, "w2", first["w2"], key="remote-session")

        observer.start()
        ready("c1")
        require(stage("c1", "w1", "w2") == first, first)
        require(observer.request("Lookup", "local-session", "red-two") == {"Owner": local}, local)
        std.check_edit(observer, local, "w1", who="red-two")
        std.check_edit(observer, remote, "w2", who="red-two")
        require(all(std.count(host, first[name]) == 2 for host in (mixed, observer) for name in first), first)

        added_peer.start()
        added_peer.ready()
        existing = ("c1", "w1", "w2")
        before = {n: nodes[n].network()["source"]["revision"] for n in existing}
        ready("w3")
        std.until(lambda: live_endpoints(kubectl), lambda rows: set(rows) == set(MESH_NODES),
                  "the new ready EndpointSlice member before granting trust", seconds=20)
        seen = {}
        for name in existing:
            info = std.until(nodes[name].network, lambda status: status["source"]["state"] == "applied"
                             and status["source"]["revision"] > before[name], f"{name} to list w3")
            require("w3" not in info["links"], info)
            seen[name] = info["source"]["revision"]
        for host in (observer, mixed):
            require(std.instance_map(host, 2) == first, "discovery alone granted a route")

        def approve_new_pod():
            # Only change the operator's pin directory. Neither the node
            # inventory, the running Profile nor a plugin is restarted.
            certificate = (work / "identity" / "w3" / "w3.der").read_bytes()
            for name in existing:
                path = work / f"{name}-trust" / f"w3.{uids['w3']}.der"
                tmp = path.with_suffix(".staging")
                tmp.write_bytes(certificate)
                tmp.replace(path)

        baseline = std.view(observer, 2)
        growth = std.watch_change(observer, baseline, 3, approve_new_pod)
        expanded = stage("c1", "w1", "w2", "w3")
        after = {n: nodes[n].network()["source"]["revision"] for n in existing}
        require(after == seen, "granting trust must not require a new EndpointSlice update")
        require(all(expanded[n] == i for n, i in first.items()), (first, expanded))
        require({c["instance"] for c in growth[-1]["candidates"]} == set(expanded.values()), growth)

        shrink = std.watch_change(mixed, std.view(mixed, 3), 2, lambda: ready("w2", False))
        require(initial_peer.process.poll() is None and "agent" in initial_peer.status()["selected"],
                "Agent exited before Kubernetes withdrew its route")
        remaining = stage("c1", "w1", "w3")
        require(remaining == {n: expanded[n] for n in ("w1", "w3")}, (expanded, remaining))
        require({c["instance"] for c in shrink[-1]["candidates"]} == set(remaining.values()), shrink)
        rejected = {host.name: dict(
            target=std.reject(lambda: host.request({"Location": remote["instance"]}), "routing: Unavailable"),
            binding=std.reject(lambda: host.request({"Replay": remote}, "remote-session"), "routing: Unavailable"),
        ) for host in (mixed, observer)}
        require(observer.request("Lookup", "remote-session") == {"Owner": remote}, remote)
        std.check_edit(observer, local, "w1", who="red-two")
        new = std.create(observer, "w3", remaining["w3"], key="after-scale", who="red-two")
        std.check_edit(mixed, new, "w3")
        counts = {name: std.count(observer, instance) for name, instance in remaining.items()}
        require(counts == {"w1": 3, "w3": 2}, counts)
        for host in (initial_peer, observer, mixed, added_peer):
            host.stop()
        return dict(mode="mesh", storage="etcd", stages=stages, local_only=local_only,
                    trust_revision=dict(before=before, discovered=seen, approved=after),
                    bindings=dict(local=local, remote=remote, new=new),
                    expanded_watch=growth, withdrawn_watch=shrink, rejected_old=rejected, role_edits=counts,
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True,
                        help="directory with etcd, kube-apiserver, kube-controller-manager and kubectl")
    parser.add_argument("--address", type=IPv4Address, required=True,
                        help="non-loopback IPv4 assigned to this machine for host listeners")
    parser.add_argument("--mesh", action="store_true",
                        help="also place a controller and an Agent on one mesh member")
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    if args.address.is_loopback or args.address.is_multicast or args.address.is_unspecified:
        parser.error("--address must identify a non-loopback unicast interface")
    binaries = args.bin_dir.resolve()
    for name in ("etcd", "kube-apiserver", "kube-controller-manager", "kubectl"):
        if not os.access(binaries / name, os.X_OK):
            parser.error(f"missing executable {name} in --bin-dir")
    require(not args.report.exists(), "choose a new report path")

    os.umask(0o077)
    sdk = lab.cli("sdk-id")
    with TemporaryDirectory(prefix="profile-kube-") as tmp:
        root = Path(tmp).resolve()
        dist, api, work = (root / n for n in ("dist", "api", "hosts"))
        api.mkdir()
        work.mkdir()
        images = {name: lab.build(name, std.SOURCES / f"{name}.rs", dist)
                  for name in ("controller", "ingress", "agent")}
        ports = plane.ports(4)
        plane.certs(api, ports[2])
        with plane.services(api, binaries) as (run, kubectl, processes):
            plane.start(run, kubectl, str(api / "admin.json"), ports,
                        failed=lambda: any(p.poll() is not None for p in processes.values()))
            run_exercise = exercise_mesh if args.mesh else exercise
            # A fresh mTLS store, with its own trust root and data directory,
            # keeps the application namespace out of the control plane.
            with etcd.provision(root / "bindings", binaries / "etcd") as store:
                data = run_exercise(work, dist, images, kubectl, str(args.address),
                                    api / "ca.crt", ports[2], store)
                data["binding_storage"] = store.evidence()
                require(store.process.pid != processes["etcd"].pid, "shared control-plane store")
            for stage in data["stages"]:
                expected = set(stage["controllers"]) | set(stage["agents"])
                hosts = stage["hosts"]
                require(hosts.keys() == expected
                        and len({h["boot"]["pid"] for h in hosts.values()}) == len(expected), hosts)
            data["control_plane"] = {name: child.pid for name, child in processes.items()}
    lab.write_json(args.report, dict(kernel=lab.sha(lab.PROGRAM), sdk=sdk, images=images, **data))


if __name__ == "__main__":
    main()
