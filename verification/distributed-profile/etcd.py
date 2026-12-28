"""Provide an isolated mTLS etcd for CLI binding tests, separate from Kubernetes.

Only the fixture provisions a new authority or stops its storage process.
The tested hosts operate via their normal Bridge Profiles and ctx calls.
"""
from base64 import b64decode, b64encode
from contextlib import contextmanager
from http.client import HTTPSConnection, HTTPException
import json
import shutil
import ssl
import subprocess
import time

from control_plane import ports


def b64(text):
    return b64encode(text.encode()).decode("ascii")


class Etcd:
    prefix = "/lab/affinity"

    def __init__(self, directory, binary, quorum):
        self.root = directory.resolve()
        self.root.mkdir(mode=0o700)
        self.binary = binary.resolve(strict=True)
        size = 3 if quorum else 1
        addresses = ports(2 * size)
        self.ports = addresses[:size]
        self.endpoints = [f"https://127.0.0.1:{p}" for p in self.ports]
        self.peers = [f"https://127.0.0.1:{p}" for p in addresses[size:]]
        self.cluster = ",".join(f"m{i}={url}" for i, url in enumerate(self.peers))
        self.members = [None] * size
        self.quorum = quorum
        self.pids = []
        self.cid = None
        self.authority = b64(self.prefix + "/authority")
        self.openssl("req", "-new", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                     "-nodes", "-days", "1", "-subj", "/CN=binding-lab", "-keyout", "ca.key",
                     "-out", "ca.crt", "-addext", "basicConstraints=critical,CA:TRUE")
        self.issue(self.root, "server", server=True)
        self.issue(self.root, "provision")
        self.tls = ssl.create_default_context(cafile=self.root / "ca.crt")
        self.tls.load_cert_chain(self.root / "provision.crt", self.root / "provision.key")

    def openssl(self, *args):
        subprocess.run(["openssl", *args], cwd=self.root, check=True, capture_output=True, timeout=15)

    def issue(self, directory, name, *, server=False):
        self.openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                     "-nodes", "-subj", f"/CN={name}", "-keyout", directory / (name + ".key"),
                     "-out", "request.csr")
        ext = ("extendedKeyUsage=serverAuth,clientAuth\nsubjectAltName=IP:127.0.0.1,DNS:localhost\n"
               if server else "extendedKeyUsage=clientAuth\n")
        (self.root / "extension").write_text(ext)
        self.openssl("x509", "-req", "-in", "request.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
                     "-CAcreateserial", "-days", "1", "-extfile", "extension", "-out",
                     directory / (name + ".crt"))

    def profile(self, directory):
        # One client key per host. No host is given the storage path or CA key.
        directory = directory.resolve()
        cert = directory / "binding.crt"
        if not cert.exists():
            self.issue(directory, "binding")
            shutil.copyfile(self.root / "ca.crt", directory / "binding-ca.crt")
        return dict(kind="etcd", endpoint=self.endpoints[0], server_name="localhost",
                    ca_file=str(directory / "binding-ca.crt"), certificate_file=str(cert),
                    key_file=str(directory / "binding.key"), prefix=self.prefix,
                    cluster_id=self.cid, timeout_ms=1500)

    def request(self, action, *, member=0, **fields):
        conn = HTTPSConnection("127.0.0.1", self.ports[member], context=self.tls, timeout=2)
        try:
            conn.request("POST", "/v3/kv/" + action, json.dumps(fields),
                         headers={"Content-Type": "application/json"})
            response = conn.getresponse()
            result = json.loads(response.read())
            if response.status != 200 or "header" not in result:
                raise RuntimeError(f"binding etcd {action} failed: {response.status}")
            return result
        finally:
            conn.close()

    @property
    def process(self):
        return self.members[0]

    def start_member(self, i):
        peer, endpoint = self.peers[i], self.endpoints[i]
        with (self.root / "log").open("ab") as log:
            self.members[i] = subprocess.Popen([
                self.binary, f"--name=m{i}", f"--data-dir=data-{i}", "--log-level=warn",
                "--client-cert-auth", "--trusted-ca-file=ca.crt", "--cert-file=server.crt",
                "--key-file=server.key", "--peer-client-cert-auth", "--peer-trusted-ca-file=ca.crt",
                "--peer-cert-file=server.crt", "--peer-key-file=server.key",
                f"--listen-client-urls={endpoint}", f"--advertise-client-urls={endpoint}",
                f"--listen-peer-urls={peer}", f"--initial-advertise-peer-urls={peer}",
                f"--initial-cluster={self.cluster}"], cwd=self.root, stdout=log, stderr=log)
        self.pids.append(self.members[i].pid)

    def start(self):
        for i, member in enumerate(self.members):
            if member is None or member.poll() is not None:
                self.start_member(i)
        self.ready()

    def ready(self):
        deadline = time.monotonic() + 15
        while self.process.poll() is None and time.monotonic() < deadline:
            try:
                states = [self.request("range", key=self.authority, member=i)
                          for i, member in enumerate(self.members) if member.poll() is None]
                state = states[0]
                break
            except (OSError, HTTPException, RuntimeError):
                time.sleep(.05)
        else:
            raise RuntimeError("binding etcd failed to start: " + (self.root / "log").read_text()[-900:])
        current = str(state["header"]["cluster_id"])
        if self.cid is None:
            if state.get("kvs") or int(current) == 0:
                raise RuntimeError("expected a new binding cluster")
            self.cid = current
            self.marker = b64(f"bridge-bindings-v1:{self.cid}")
            self.request("put", key=self.authority, value=self.marker)
        elif any(self.cid != str(s["header"]["cluster_id"]) or s["kvs"][0]["value"] != self.marker
                 for s in states):
            raise RuntimeError("binding authority lost on restart")

    def stop(self):
        for member in self.members:
            if member and member.poll() is None:
                member.terminate()
        for member in self.members:
            if member:
                try:
                    member.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    member.kill()
                    member.wait()

    def crash(self, i):
        member = self.members[i]
        if member.poll() is not None:
            raise RuntimeError("storage exited before fault injection")
        member.kill()
        member.wait(timeout=5)

    @contextmanager
    def outage(self):
        self.crash(0)
        try:
            yield
        finally:
            self.start()

    @contextmanager
    def lose_peer(self, i):
        # All Profiles use m0. With only m0 live a serializable (local)
        # read still proves the endpoint is up, without requiring a quorum.
        def reachable():
            state = self.request("range", key=self.authority, serializable=True)
            if str(state["header"]["cluster_id"]) != self.cid or state["kvs"][0]["value"] != self.marker:
                raise RuntimeError("wrong surviving etcd member")

        self.crash(i)
        try:
            if i == 2:
                self.ready()
            else:
                reachable()
            yield
            reachable()
        finally:
            self.start_member(i)
            self.ready()

    @contextmanager
    def missing_authority(self):
        # Keep the endpoint reachable, withholding only the provisioning
        # marker. Compare data, versions and revisions, including inventories.
        def snapshot():
            result = self.request("range", key=b64(self.prefix + "/"), range_end=b64(self.prefix + "0"))
            if str(result["header"]["cluster_id"]) != self.cid or result.get("more"):
                raise RuntimeError("incomplete binding snapshot")
            return {row["key"]: row for row in result["kvs"]}

        before = snapshot()
        if before.pop(self.authority)["value"] != self.marker or not before:
            raise RuntimeError("missing binding data before authority fault")
        deleted = self.request("deleterange", key=self.authority)
        try:
            if int(deleted["deleted"]) != 1:
                raise RuntimeError("expected to remove exactly one authority marker")
            yield
            if snapshot() != before:
                raise RuntimeError("binding data changed or authority recreated without provisioning")
        finally:
            self.request("put", key=self.authority, value=self.marker)

    def records(self):
        # Both controller commands are blocked in the handoff fixture.
        # Inspect only persisted rows through etcd's read-only range API.
        keys = self.prefix + "/keys"
        result = self.request("range", key=b64(keys + "/"), range_end=b64(keys + "0"))
        return [json.loads(b64decode(row["value"])) for row in result.get("kvs", [])]

    def evidence(self):
        result = self.request("range", key=b64(self.prefix + "/"), range_end=b64(self.prefix + "0"),
                              count_only=True)
        if int(result["count"]) <= 1 or str(result["header"]["cluster_id"]) != self.cid:
            raise RuntimeError("no binding data in the expected etcd namespace")
        return dict(cluster_id=self.cid, members=len(self.members), pids=list(self.pids), keys=int(result["count"]))


@contextmanager
def provision(directory, binary, *, quorum=False):
    if binary is None:
        yield None
        return
    store = Etcd(directory, binary, quorum)
    try:
        store.start()
        yield store
        if any(member.poll() is not None for member in store.members):
            raise RuntimeError("binding storage exited early")
    finally:
        store.stop()
