"""Prove a running, contract-agnostic caller can use a newly built provider."""
import json
from pathlib import Path
import os
import secrets
import shlex
import shutil
import select
import subprocess
import tempfile
import time

import lab


def check(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def exercise(folder, direct):
    directory = folder / "plugins"
    stage = folder / "stage"
    profile = "discovery"
    # Match the caller's own export. The allowlist must not mask a missing exclusion.
    rows = [{"id": "browser", "name": "browser-v1", "discover": ["example.*", "demo.browser"]}]
    lab.write_profile(directory, rows, profile)
    source = lab.HERE / "basic/browser.rs"
    if direct:
        # The same author API must also work when ctx is borrowed in a
        # service that emits events (including Hooks).
        text = source.read_text().replace(
            '#[plugin(name = "browser", provide(BrowserService))]',
            '#[event(topic = "browser/list", version = "1.0", dispatch = "emit", payload = u64, wire)]\n'
            'pub struct List;\n#[plugin(name = "browser", provide(BrowserService), emits(List))]'
        ).replace('plugin_sdk::discovery::keys(ctx)', 'ctx.emit::<List>(&1)?; plugin_sdk::discovery::keys(ctx)')
        source = folder / "direct.rs"
        source.write_text(text)
    else:
        # An unconfigured provider also dispatches inline. Select Local
        # only for the owner-thread fixture, leaving the SDK default intact.
        text = source.read_text().replace(
            'provide(BrowserService))]', 'provide(BrowserService), scheduling = Scheduling::default())]')
        source = folder / "owner.rs"
        source.write_text(text)
    # Record the real compiler invocations, including any accidental rebuild
    # of a consumer. Ignore version and target-directory queries.
    trace = folder / "rustc.args"
    trace.touch()
    wrapper = folder / "rustc"
    real = shutil.which("rustc")
    check(real, "missing rustc")
    wrapper.write_text(
        f'#!/bin/sh\nif [ "$1" = --edition=2024 ]; then printf "%s\\n" "$*" >> {shlex.quote(str(trace))}; fi\n'
        f'exec {shlex.quote(real)} "$@"\n')
    wrapper.chmod(0o700)
    original = os.environ["PATH"]
    os.environ["PATH"] = str(folder) + os.pathsep + original

    def compiles():
        return trace.read_text().splitlines()

    def install(name, source):
        before = len(compiles())
        digest = lab.build(name, source, stage)
        # Only the reviewed sources made by this local test are self-approved.
        lab.approve(stage, name, digest, True, directory, profile)
        actual = compiles()[before:]
        check(len(actual) == 1 and "--crate-type dylib" in actual[0] and
              str(source.resolve()) in actual[0], actual)

    try:
        install("browser-v1", source)
        spec = lab.package_manifest(stage, "browser-v1")["dylib"]["description"]
        check(bool(spec.get("emits")) == direct, spec)
        if not direct:
            check(spec["scheduling"]["execution"] == "local", spec)
        stable = [lab.PROGRAM, lab.ABI, lab.SDK, directory / "browser-v1.so"]
        def fingerprint():
            return [(lab.sha(p), p.stat().st_ino, p.stat().st_mtime_ns) for p in stable]
        frozen = fingerprint()
        with subprocess.Popen([lab.PROGRAM, directory, "--profile", profile],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True, env=lab.ENV) as host:
            def command(line="", error=None):
                if line:
                    host.stdin.write(line + "\n")
                    host.stdin.flush()
                check(select.select([host.stdout], [], [], 15)[0], f"timeout: {line}")
                row = json.loads(host.stdout.readline())
                check((error in row.get("error", "")) if error else ("error" not in row), (line, row))
                state = row.get("state", row)
                if "pid" in state:
                    check(state["pid"] == host.pid and state["children_complete"] and state["children"] == [], state)
                return row

            def call(method, data=None, error=None):
                line = "call demo.browser " + method + " " + json.dumps(data)
                return command(line, error).get("result")

            def check_caller(client):
                # An owner sends its reply before dropping its last call guard.
                # Identity is invariant throughout. Counters must settle to idle.
                deadline = time.monotonic() + 5
                while True:
                    active = [m for m in command("status")["mapped"] if m["id"] == client["id"]]
                    check(len(active) == 1 and active[0]["serial"] == client["serial"]
                          and active[0]["inode"] == client["inode"] and not active[0]["quarantine"],
                          ("caller changed identity", client, active))
                    if active[0]["outstanding"] == [0, 0, 0, 0, 1]:
                        return
                    check(time.monotonic() < deadline, ("caller did not drain", active))
                    time.sleep(0.005)

            try:
                baseline = command()
                client, = baseline["mapped"]
                check_caller(client)
                check(call("list") == [], "a new caller should not see itself")
                # Neither the key nor the method existed when the host and
                # browser were built. This also rules out fixed demo handlers.
                suffix = secrets.token_hex(5)
                key = f"example.note_{suffix}"
                method = f"copy_{suffix}"
                call("describe", key, "service unavailable")
                provider = folder / "unknown.rs"
                echo = (lab.HERE / "basic/echo.rs").read_text()
                # The dylib build supplies the codec without an author flag.
                api = (lab.HERE / "basic/api.rs").read_text().replace(", wire)]", ")]")
                provider.write_text((echo.replace("mod api;", "mod api {\n" + api + "\n}")
                                     .replace("example.echo", key).replace("fn send(", f"fn {method}(")))
                rows.append({"id": "echo", "name": "provider", "disabled": True})
                lab.write_profile(directory, rows, profile)
                start = time.monotonic()
                install("provider", provider)
                elapsed = time.monotonic() - start
                check(len(compiles()) == 2, compiles())
                # Preview and an invalid approval must not reserve a new
                # contract or plugin id. The legitimate first load still works.
                bad = lab.read(directory / "provider.approved.json")
                bad["description"]["provide"][0]["version"] = "9.0"
                # Preview an internally consistent v9 contract, then reject only the digest.
                bad["contracts"] = bad["description"]["provide"]
                bad["digest"] = "00" * 32
                lab.write_json(directory / "bad.approved.json", bad)
                (directory / "bad.so").write_bytes((directory / "provider.so").read_bytes())
                command("manifest bad")
                command("load bad", "SHA-256 mismatch")
                check(call("list") == [], "rejected candidate became visible")
                command("load provider")
                check(call("list") == [key], "late registration was not visible")
                check(call("describe", key)["methods"] == {method: 1}, "wrong descriptor")
                payload = "hello  world  你好"
                check(call("invoke", [key, method, payload]) == payload, "incorrect payload")
                check(command(f'call {key} {method} "a  b"')["result"] == "a  b", "JSON whitespace lost")
                call("invoke", [key, "missing", 0], "unknown service method")
                call("invoke", [key, method, False], "invalid type")
                # An adjacent namespace is never covered by example.*.
                private = folder / "private.rs"
                private_key = "examples.secret"
                private.write_text(provider.read_text().replace(key, private_key)
                                   .replace('name = "echo"', 'name = "other"'))
                rows.append({"id": "other", "name": "private", "disabled": True})
                lab.write_profile(directory, rows, profile)
                install("private", private)
                command("load private")
                check({s["key"] for s in command("services")["services"]} ==
                      {key, private_key, "demo.browser"}, "admin catalog")
                check(call("list") == [key], "unauthorized service leaked into the caller catalog")
                call("invoke", [private_key, method, "no"], "service unavailable")
                call("invoke", ["demo.browser", "list", None], "service unavailable")
                # A compatible update modifies only the provider's image.
                provider.write_text(provider.read_text().replace("Ok(text)", "Ok(text.to_uppercase())"))
                install("provider-v2", provider)
                command("load provider-v2")
                check(call("invoke", [key, method, "abc"]) == "ABC", "failed hot update")
                command("remove echo")
                check(call("list") == [], "withdrawn provider still visible")
                call("invoke", [key, method, 1], "service unavailable")
                command(f'call {key} {method} "old"', "service unavailable")
                command("load provider")
                check(call("invoke", [key, method, "abc"]) == "abc", "failed reactivation")
                check_caller(client)
                check(fingerprint() == frozen, "host, SDK or original caller changed")
                count = len(compiles())
                # A new configuration replaces the caller without recompilation.
                # Both inline and owner callbacks retain the registered policy.
                rows[0]["config"] = "second activation"
                lab.write_profile(directory, rows, profile)
                check(command("load browser-v1")["replaced"], "caller was not replaced")
                check(call("list") == [key], "replacement changed the authorized catalog")
                call("describe", "demo.browser", "service unavailable")
                call("invoke", ["demo.browser", "list", None], "service unavailable")
                check(call("invoke", [key, method, "ok"]) == "ok", "lost the approved provider")
                # A profile edit must not silently transfer new authority to
                # an existing activation. Rebinding only the caller is enough.
                rows[0]["discover"] = [private_key, key]
                lab.write_profile(directory, rows, profile)
                command("load browser-v1", "discovery grants changed")
                check(call("list") == [key], "profile edited the current activation")
                command("remove browser")
                command("load browser-v1")
                check(call("list") == sorted([key, private_key]), "missing approved name")
                for selected in (key, private_key):
                    check(call("invoke", [selected, method, selected]) == selected, "wrong binding")
                command("remove browser")
                rows[0]["discover"] = ["*"]
                lab.write_profile(directory, rows, profile)
                command("load browser-v1", "expected an exact service name")
                command('call demo.browser list null', 'service unavailable')
                rows[0]["discover"] = []
                lab.write_profile(directory, rows, profile)
                command("load browser-v1")
                check(call("list") == [], "an empty allowlist must disable discovery")
                call("invoke", [key, method, "no"], "service unavailable")
                check(len(compiles()) == count, "runtime operations triggered a rebuild")
                check(not command("stop")["mapped"], "retired libraries still mapped")
                check(host.wait(10) == 0, "host did not exit cleanly")
                print(f"{'borrowed' if direct else 'owner'} ctx | PID {host.pid} | {key}.{method} | "
                      f"one rustc for new provider ({elapsed:.2f}s incl. approval), zero for host/SDK/caller | "
                      "stable caller serial and inode | rejected, replaced, removed, restored, reauthorized, denied")
            finally:
                if host.poll() is None:
                    host.kill()
    finally:
        os.environ["PATH"] = original


def declared(folder):
    """Compare ctx.get(name) and ctx.get(Marker) without a catalog grant."""
    plugins = folder / "plugins"
    stage = folder / "stage"
    profile = "lookup"
    lab.write_profile(plugins, [
        {"id": pid, "name": name, "disabled": True}
        for pid, name in [("reports", "unit-a"), ("directory", "unit-b"),
                          ("echo", "echo"), ("lookup", "lookup-owner")]
    ], profile)

    def install(name, source):
        digest = lab.build(name, source, stage)
        lab.approve(stage, name, digest, True, plugins, profile)

    for unit in ("unit-a", "unit-b", "unit-b2"):
        install(unit, lab.HERE / unit / "src/lib.rs")
    install("echo", lab.HERE / "basic/echo.rs")
    fixture = lab.HERE / "tests/lookup.rs"
    for mode, execution in [("owner", "Local"), ("inline", "Async")]:
        source = folder / f"{mode}.rs"
        source.write_text(f'const EXECUTION: Execution = Execution::{execution};\n'
                          f'include!({json.dumps(str(fixture), ensure_ascii=False)});\n')
        install(f"lookup-{mode}", source)
        read = "call demo.lookup read null"
        commands = [f"load lookup-{mode}", read, "load unit-b", "load unit-a", read,
                    "load echo", read, "load unit-b2", read, "remove echo", read,
                    "remove directory", read, "load unit-b", read, "stop"]
        response = subprocess.run([lab.PROGRAM, plugins, "--profile", profile],
                                  input="\n".join(commands) + "\n", stdout=subprocess.PIPE,
                                  text=True, check=True, timeout=30, env=lab.ENV)
        rows = [json.loads(line) for line in response.stdout.splitlines()]
        check(len(rows) == len(commands) + 1, rows)
        for command, result in zip(commands, rows[1:]):
            check("error" not in result, (mode, command, result))
        actual = [row["result"] for row in rows if "result" in row]
        check(actual == [[None, None], ["item-42", None], ["item-42", "typed"],
                         ["asset-0042", "typed"], ["asset-0042", None], [None, None],
                         ["item-42", None]], (mode, actual))
        check(not rows[-1]["mapped"], "old images leaked")
        print(f"{mode} ctx | name, marker and legacy imports agree | declared catalog + "
              "plugin-defined echo | optional, updated, removed, restored, unauthorized")


if __name__ == "__main__":
    for direct in (False, True):
        with tempfile.TemporaryDirectory() as td:
            exercise(Path(td), direct)
    if lab.check_sdk()["contract"]:
        with tempfile.TemporaryDirectory() as td:
            declared(Path(td))
