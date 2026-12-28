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

    def __init__(self, directory, binary):
        self.root = directory.resolve()
        self.root.mkdir(mode=0o700)
        self.binary = binary.resolve(strict=True)
        self.port, self.peer = ports(2)
        self.endpoint = f"https://127.0.0.1:{self.port}"
        self.process = None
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
        return dict(kind="etcd", endpoint=self.endpoint, server_name="localhost",
                    ca_file=str(directory / "binding-ca.crt"), certificate_file=str(cert),
                    key_file=str(directory / "binding.key"), prefix=self.prefix,
                    cluster_id=self.cid, timeout_ms=1500)

    def request(self, action, **fields):
        conn = HTTPSConnection("127.0.0.1", self.port, context=self.tls, timeout=2)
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

    def start(self):
        peer = f"http://127.0.0.1:{self.peer}"
        with (self.root / "log").open("ab") as log:
            self.process = subprocess.Popen([
                self.binary, "--data-dir=data", "--log-level=warn", "--client-cert-auth",
                "--trusted-ca-file=ca.crt", "--cert-file=server.crt", "--key-file=server.key",
                f"--listen-client-urls={self.endpoint}", f"--advertise-client-urls={self.endpoint}",
                f"--listen-peer-urls={peer}", f"--initial-advertise-peer-urls={peer}",
                f"--initial-cluster=default={peer}"], cwd=self.root, stdout=log, stderr=log)
        self.pids.append(self.process.pid)
        deadline = time.monotonic() + 15
        while self.process.poll() is None and time.monotonic() < deadline:
            try:
                state = self.request("range", key=self.authority)
                break
            except (OSError, HTTPException):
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
        elif self.cid != current or state["kvs"][0]["value"] != self.marker:
            raise RuntimeError("binding authority lost on restart")

    def stop(self):
        if self.process is not None and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
                raise

    @contextmanager
    def outage(self):
        if self.process.poll() is not None:
            raise RuntimeError("storage exited before fault injection")
        self.stop()
        try:
            yield
        finally:
            self.start()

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
        return dict(cluster_id=self.cid, pids=list(self.pids), keys=int(result["count"]))


@contextmanager
def provision(directory, binary):
    if binary is None:
        yield None
        return
    store = Etcd(directory, binary)
    try:
        store.start()
        yield store
        if store.process.poll() is not None:
            raise RuntimeError("binding storage exited early")
    finally:
        store.stop()
