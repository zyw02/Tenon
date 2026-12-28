#!/usr/bin/env python3
"""Run reviewed Rust images in independently scaled Profile hosts over TCP/TLS."""
import argparse
from functools import partial
import asyncio
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
SUITE = ROOT / "verification/distributed-profile"
sys.path[:0] = [str(ROOT / "sdk/interop/tests"), str(SUITE)]
import lab  # noqa: E402
import etcd  # noqa: E402
import standard  # noqa: E402


def approve(directory, name, rows):
    file = directory.parent / (name + ".json")
    lab.write_json(file, rows)
    lab.cli("profile", name, "--file", file, "--plugins", directory)


def build(work, dist, images_by_name):
    from embedded_host import build_test

    binary = build_test(work, "distributed_profile")
    images = work / "images"
    images.mkdir()
    for role in ("controller", "agent"):
        approve(images, role, [dict(id=role, name=role)])
        lab.approve(dist, role, images_by_name[role], False, images, role)
    approve(images, "broken", [
        dict(id="agent", name="agent"), dict(id="unapproved", name="unapproved"),
    ])

    certs = work / "identity"
    subprocess.run(
        ["sh", ROOT / "bridge/verification/identities.sh", certs, "c1", "c2", "w1", "w2", "p1"],
        cwd=ROOT, check=True,
    )
    run_env = dict(os.environ, LD_LIBRARY_PATH=str(lab.HOME), PROFILE_IMAGES=str(images), PROFILE_CERTS=str(certs))
    return binary, run_env


def provision(path):
    # Only the fixture orchestrator may bootstrap an entirely new volume.
    path.mkdir()
    body = b"[]"
    (path / "bindings.v1").write_bytes(hashlib.sha256(body).digest() + body)


def run(work, options):
    dist = work / "dist"
    if not (options.embedded or options.partitions or options.guests or options.fanout):
        if options.combined:
            import combined
            images = combined.build(dist)
        elif options.activation:
            import activation
            images = activation.build(dist)
        elif options.events:
            import events
            images = events.build(dist)
        elif options.static or options.static_plugin:
            import static_source
            images = static_source.build(dist, plugin=options.static_plugin)
        else:
            images = standard.build(dist)
        if options.standard_guests:
            from standard_guests import exercise as guests
            asyncio.run(guests(work, dist, images, options.report))
            return
        if options.combined:
            exercise = combined.exercise
        elif options.activation:
            exercise = activation.exercise
        elif options.events:
            exercise = events.exercise
        elif options.static or options.static_plugin:
            exercise = partial(static_source.exercise, transport=options.transport, plugin=options.static_plugin)
        elif options.asymmetric:
            from asymmetric import exercise
        elif options.handoff or options.recovery:
            if options.recovery:
                from recovery import exercise
            else:
                from handoff import exercise
            images["agent-owner"] = lab.build("agent-owner", standard.SOURCES / "agent_owner.rs", dist)
        else:
            exercise = standard.exercise
        for i in range(options.repeat):
            folder = work / f"trial-{i+1}"
            folder.mkdir()
            if not options.static:
                exercise(folder, dist, images, options.report, i+1)
                continue
            with etcd.provision(folder / "storage", options.etcd_bin, quorum=options.etcd_quorum) as store:
                exercise(folder, dist, images, options.report, i+1, store=store)
            if options.transport == "tls":
                from handoff import mounted
                steps = []
                with etcd.provision(folder / "transfer-storage", options.etcd_bin) as store:
                    hosts = mounted(folder / "transfer", dist, images,
                                    lambda step, **data: steps.append(dict(step=step, **data)),
                                    builtin=True, store=store)
                    if options.report:
                        lab.write_json(options.report / f"static-handoff-{i+1}.json",
                                       dict(hosts=hosts, steps=steps, sdk=lab.cli("sdk-id"),
                                            binding_storage=store.evidence() if store else "shared-file",
                                            application_journal="shared handoff-only test fixture",
                                            kernel=lab.sha(lab.PROGRAM)))
                print("PASS built-in Bridge: planned handoff and close on four hosts", flush=True)
                static_source.memory(folder, dist, images, options.report, i+1)
        return
    images = {name: lab.build(name, standard.SOURCES / f"{name}.rs", dist)
              for name in ("controller", "agent")}
    binary, env = build(work, dist, images)
    store = work / "store"
    provision(store)
    env["PROFILE_STORE"] = str(store)
    subprocess.run(
        [binary, "--include-ignored", "--skip", "replica", "--nocapture"],
        env=env, cwd=ROOT, check=True, timeout=180,
    )
    if options.partitions or options.guests or options.fanout:
        from partitions import exercise
        for mode, enabled in (("process", options.partitions), ("guest", options.guests),
                              ("fanout", options.fanout)):
            if not enabled:
                continue
            folder = work / mode
            folder.mkdir()
            provision(folder / "volume")
            asyncio.run(exercise(mode, binary, env, folder, options.report))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--standard", action="store_true", help="launch real kernel serve processes (default)")
    mode.add_argument("--combined", action="store_true",
                      help="share bidirectional services, events and plugin activation on one link")
    mode.add_argument("--activation", action="store_true",
                      help="request preapproved plugins on a named peer, then disconnect")
    mode.add_argument("--events", action="store_true",
                      help="test per-peer event grants and replacement in the standard host")
    mode.add_argument("--static", action="store_true",
                      help="exercise Bridge's built-in static inventory without a discovery plugin")
    mode.add_argument("--static-plugin", action="store_true",
                      help="check existing discovery-static deployments and hot replacement")
    mode.add_argument("--asymmetric", action="store_true",
                      help="vary controller and worker plugin counts independently of live hosts")
    mode.add_argument("--handoff", action="store_true",
                      help="retire exact exports and transfer fenced application state over TLS")
    mode.add_argument("--recovery", action="store_true",
                      help="verify fenced recovery and directory rollback refusal")
    mode.add_argument("--standard-guests", action="store_true",
                      help="launch kernel serve in six isolated Linux QEMU guests")
    mode.add_argument("--embedded", action="store_true", help="run the embedded typed host instead")
    parser.add_argument("--etcd-quorum", action="store_true",
                        help="test loss and recovery of a three-member majority with --static --etcd-bin")
    parser.add_argument("--etcd-bin", type=Path,
                        help="with --static, use a disposable mTLS etcd for Bridge bindings")
    parser.add_argument("--transport", choices=("tls", "wss"), default="tls",
                        help="peer link transport with --static or --static-plugin (default: tls)")
    parser.add_argument("--repeat", type=int, default=1, help="independent standard host trials")
    parser.add_argument("--partitions", action="store_true",
                        help="interrupt request, response and directory links on loopback")
    parser.add_argument("--guests", action="store_true",
                        help="repeat the fault scenario in five private QEMU guests")
    parser.add_argument("--fanout", action="store_true",
                        help="scale to 65 TLS providers and stall 64 response paths")
    parser.add_argument("--report", type=Path, help="directory for JSON observations")
    with tempfile.TemporaryDirectory(prefix="distributed-profile-") as directory:
        args = parser.parse_args()
        embedded = args.embedded or args.partitions or args.guests or args.fanout
        if args.etcd_quorum and args.etcd_bin is None:
            parser.error("--etcd-quorum requires --static --etcd-bin")
        if args.etcd_bin is not None and (
                not args.static or not args.etcd_bin.is_file() or not os.access(args.etcd_bin, os.X_OK)):
            parser.error("--etcd-bin requires --static and the path to an executable etcd")
        static = args.static or args.static_plugin
        if args.transport == "wss" and (not static or embedded):
            parser.error("--transport wss requires the standard host with --static or --static-plugin")
        if (args.repeat < 1 or ((embedded or args.standard_guests) and args.repeat != 1)
                or (embedded and (args.standard or args.combined or args.activation or args.events or static
                                  or args.asymmetric or args.standard_guests or args.handoff or args.recovery))):
            parser.error("use --repeat N (N > 0) with the standard host and separate embedded tests")
        if args.report:
            args.report.mkdir(parents=True, exist_ok=True)
        run(Path(directory), args)
