#!/usr/bin/env python3
"""Run a private control plane on loopback, with an actual EndpointSlice controller."""
import base64
import contextlib
import json
import os
import socket
import subprocess
import time

NS = "lab"
ROLE = "endpoint-reader"


def ports(count):
    with contextlib.ExitStack() as stack:
        sockets = [stack.enter_context(socket.socket()) for _ in range(count)]
        for sock in sockets:
            sock.bind(("127.0.0.1", 0))
        return [s.getsockname()[1] for s in sockets]


def certs(d, port):
    def ssl(*args):
        subprocess.run(["openssl", *args], cwd=d, check=True, capture_output=True, timeout=30)

    ssl("req", "-newkey", "rsa:2048", "-x509", "-nodes", "-days", "1", "-subj",
        "/CN=isolated-lab", "-keyout", "ca.key", "-out", "ca.crt")
    ssl("genrsa", "-out", "sa.key", "2048")
    ssl("rsa", "-in", "sa.key", "-pubout", "-out", "sa.pub")
    for name, subject in (("server", "/CN=localhost"),
                          ("admin", "/CN=lab-admin/O=system:masters")):
        ssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", subject,
            "-keyout", name + ".key", "-out", name + ".csr")
        ext = "extendedKeyUsage=clientAuth\n"
        if name == "server":
            ext = ("extendedKeyUsage=serverAuth\n"
                   "subjectAltName=IP:127.0.0.1,DNS:localhost,DNS:kubernetes,DNS:api\n")
        (d / "ext").write_text(ext)
        ssl("x509", "-req", "-in", name + ".csr", "-CA", "ca.crt", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "1", "-extfile", "ext", "-out", name + ".crt")
        if name == "server":
            continue
        def pem(file):
            return base64.b64encode((d / file).read_bytes()).decode("ascii")

        (d / (name + ".json")).write_text(json.dumps({
            "apiVersion": "v1", "kind": "Config",
            "clusters": [{"name": "loopback", "cluster": {
                "server": f"https://127.0.0.1:{port}",
                "certificate-authority-data": pem("ca.crt")}}],
            "contexts": [{"name": "local", "context": {"cluster": "loopback", "user": name}}],
            "current-context": "local",
            "users": [{"name": name, "user": {
                "client-certificate-data": pem(name + ".crt"),
                "client-key-data": pem(name + ".key")}}],
        }))


@contextlib.contextmanager
def services(directory, binaries):
    processes = {}
    env = dict(os.environ, KUBECONFIG=str(directory / "admin.json"), NO_PROXY="127.0.0.1,localhost",
               no_proxy="127.0.0.1,localhost", HOME=str(directory))
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
        env.pop(name, None)

    def run(name, *options):
        with (directory / f"{name}.log").open("wb") as log:
            processes[name] = subprocess.Popen([binaries / name, *options], cwd=directory,
                                               env=env, stdout=log, stderr=log)

    def kubectl(*args, check=True, body=None):
        return subprocess.run([binaries / "kubectl", "--request-timeout=5s",
                               "--kubeconfig", directory / "admin.json", *args],
                              input=body, cwd=directory, env=env, capture_output=True,
                              timeout=15, check=check, text=True)

    try:
        yield run, kubectl, processes
        for name, process in processes.items():
            if process.poll() is not None:
                raise RuntimeError(f"{name} exited early")
    except BaseException as error:
        if isinstance(error, subprocess.CalledProcessError) and error.stderr:
            print(error.stderr[-1500:])
        for name in processes:
            print(name, (directory / f"{name}.log").read_text()[-1500:])
        raise
    finally:
        for process in reversed(list(processes.values())):
            if process.poll() is None:
                process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def prepare(kubectl):
    def create(kind, name, extra, version="v1", namespaced=True):
        metadata = {"name": name}
        if namespaced:
            metadata["namespace"] = NS
        body = {"apiVersion": version, "kind": kind, "metadata": metadata, **extra}
        kubectl("create", "-f", "-", body=json.dumps(body))

    create("Namespace", NS, {}, namespaced=False)
    create("Node", "test-host", {}, namespaced=False)
    create("ServiceAccount", "default", {})
    create("Role", ROLE, {"rules": [{"apiGroups": ["discovery.k8s.io"],
           "resources": ["endpointslices"], "verbs": ["list"]}]}, "rbac.authorization.k8s.io/v1")


def start(run, kubectl, config, addresses, failed):
    client, peer, port, management = addresses
    url = f"http://127.0.0.1:{client}"
    peers = f"http://127.0.0.1:{peer}"
    run("etcd", "--data-dir=data", "--log-level=warn", f"--listen-client-urls={url}",
        f"--advertise-client-urls={url}", f"--listen-peer-urls={peers}",
        f"--initial-advertise-peer-urls={peers}", f"--initial-cluster=default={peers}")
    run("kube-apiserver", "--bind-address=127.0.0.1", "--advertise-address=127.0.0.1",
        "--endpoint-reconciler-type=none", f"--secure-port={port}", f"--etcd-servers={url}", "--service-cluster-ip-range=10.96.0.0/24",
        "--authorization-mode=RBAC", "--anonymous-auth=false", "--client-ca-file=ca.crt",
        "--tls-cert-file=server.crt", "--tls-private-key-file=server.key", "--cert-dir=certs",
        "--service-account-issuer=https://kubernetes.default.svc",
        "--service-account-key-file=sa.pub", "--service-account-signing-key-file=sa.key")
    deadline = time.monotonic() + 60
    while kubectl("get", "--raw=/readyz", check=False).returncode:
        if failed() or time.monotonic() > deadline:
            raise RuntimeError("isolated API server did not start")
        time.sleep(0.25)
    prepare(kubectl)
    run("kube-controller-manager", "--bind-address=127.0.0.1", f"--secure-port={management}",
        "--cert-dir=manager", f"--kubeconfig={config}", f"--authentication-kubeconfig={config}",
        f"--authorization-kubeconfig={config}", "--leader-elect=false", "--root-ca-file=ca.crt",
        "--controllers=endpointslice-controller", "--max-endpoints-per-slice=1")
