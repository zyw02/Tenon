"""Bridge regressions must actually reject each compiling implementation mutation."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TESTS = [
    ("link.rs", "rules::admit_link(activation, current.activation, current.suspended)",
     "rules::admit_link(activation, activation, current.suspended)", "lib",
     "protocol::tests::a_hello_from_before_suspend_cannot_publish_after_resume"),
    ("product.rs", "if links[id].disabled {", "if false {", "product",
     "disabling_one_peer_retires_grants_and_resumes_only_the_latest_plan"),
    ("transport.rs", "let bound = 1 + node.limits().pending.min(32);", "let bound = 1;", "product",
     "a_local_listener_can_replace_an_authenticated_peer_while_the_old_socket_is_live"),
    ("assembly.rs", ".any(|t| p.private.contains(&t.name))", ".any(|_| false)", "mesh_events",
     "private_topics_cannot_be_reintroduced_with_explicit_grants"),
    ("relay.rs", 'return Ok(reject("unsupported"));\n            };',
     'return Err("unavailable".into());\n            };', "lib",
     "protocol::tests::relay_rejects_bad_method_without_disrupting_other_calls"),
    ("link.rs", "wire.accept(f, event)?", "wire.accept(f, 0)?", "mesh_events",
     "ordered_notice_precedes_next_request_without_stalling_link_io"),
    ("events/paths.rs", "seen.contains(&e.path[0]),", "false,", "mesh_events",
     "five_modes_over_a_diamond_deliver_once_then_failover_and_withdraw"),
    ("events.rs", "Some(&waker)", "None", "mesh_events",
     "a_once_listener_can_call_back_synchronously_and_withdraw_without_a_registry_edit"),
    ("catalog.rs", "|| self.private.contains(&key.service)", "|| false", "product",
     "no_implicit_widening_of_private_or_narrow_grants"),
    ("events/paths.rs", "p.transit\n                    && !known.contains", "false\n                    && !known.contains",
     "synchronous", "a_router_without_application_types_forwards_callbacks_and_revokes_its_routes"),
    ("catalog.rs", "|| base.is_service_isolated(svc.binding.key())", "|| false", "assembly",
     "isolated_services_and_unselected_factories_never_cross_a_link"),
    ("assembly.rs", "self.base.is_service_isolated(i.local),", "false,", "assembly",
     "isolated_services_and_unselected_factories_never_cross_a_link"),
    ("catalog.rs", ".all(|(k, a)| self.methods.get(k) == Some(a))", ".any(|(k, a)| self.methods.get(k) == Some(a))",
     "assembly", "a_subset_export_does_not_satisfy_a_broader_import"),
    ("channel.rs", "if !self.methods.contains(method.as_str()) {", "if false {", "assembly",
     "explicit_alias_limits_methods_and_never_overrides_local_service"),
    ("assembly.rs", "&& old.value == value", "&& true", "assembly",
     "group_update_is_atomic_and_allowed_only_for_local_catalog_entries"),
    ("link/coordinator.rs", "*lock(&self.port.desired) = pending.rows", "drop(pending.rows)",
     "assembly", "remote_mount_registers_and_withdraws_real_dependencies"),
    ("catalog.rs", "s.path.iter().any(|n| n == local || !valid(n))",
     "s.path.iter().any(|n| !valid(n))", "lib",
     "protocol::tests::advertisements_cannot_loop_duplicate_or_take_the_inbox_lease"),
    ("channel.rs", 'payload.get("sequence").is_some()', "false", "lib",
     "protocol::tests::ordered_notifications_cannot_enter_via_the_rpc_inbox"),
    ("channel.rs", "slot.lease,", "frame.lease,", "lib",
     "protocol::tests::false_identity_or_lease_never_fulfils_an_actual_pending_call"),
    ("channel.rs", "f.charge = Some(permit);", "drop(permit);", "lib",
     "channel::tests::blocked_reply_queue_charges_bytes_or_sends_an_explicit_error"),
    ("events.rs", "Some(value) => Decision::Stop(serde_json::to_value(value)?),",
     "Some(value) if serde_json::to_value(&value)?.is_null() => Decision::Continue,\n"
     "                        Some(value) => Decision::Stop(serde_json::to_value(value)?),",
     "events", "emit_is_ordered_one_hop_parallel_waits_and_serial_returns_a_decision"),
    ("transport.rs", "(cert.as_ref() == peer.as_ref()).then_some(id)", "Some(id)", "network",
     "a_valid_ca_does_not_replace_host_or_peer_identity_checks"),
    ("assembly.rs", "if !roots.is_empty() {", "if false {", "assembly",
     "disconnect_with_full_retirement_budget_keeps_the_local_branch_live"),
    ("link.rs", "tokio::try_join!(reader(&wire, rx, &control, &events, &mut jobs), writer)?;",
     "tokio::select! { result = reader(&wire, rx, &control, &events, &mut jobs) => result?, "
     "result = writer => result?, }", "lib",
     "protocol::tests::close_requires_both_markers_and_does_not_execute_trailing_requests"),
]


def run(base, suite=None, test=None):
    cmd = ["cargo", "test", "--offline", "--locked", "--manifest-path", str(base / "Cargo.toml")]
    if suite is None:
        cmd += ["--tests"]
    elif suite == "lib":
        cmd += ["--lib"]
    else:
        cmd += ["--test", suite]
    cmd += ["--", "--color", "never", "--test-threads=1"]
    if test:
        cmd += ["--exact", test]
    return subprocess.run(cmd, text=True, cwd=ROOT, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, timeout=240,
                          env={**os.environ, "CARGO_PROFILE_TEST_DEBUG": "0",
                               "CARGO_TARGET_DIR": str(base / "target")})


def check_all(base):
    for name in ["src", "tests", "verification"]:
        shutil.copytree(ROOT / name, base / name)
    text = (ROOT / "Cargo.toml").read_text()
    for path in ["..", "../sdk"]:
        text = text.replace('path = "' + path + '"', 'path = ' + json.dumps(str((ROOT / path).resolve())))
    (base / "Cargo.toml").write_text(text)
    shutil.copyfile(ROOT / "Cargo.lock", base / "Cargo.lock")
    result = run(base)
    if result.returncode:
        raise RuntimeError(result.stdout)
    for path, old, new, suite, test in TESTS:
        dest = base / "src" / path
        src = dest.read_text()
        if src.count(old) != 1 or f"test {test} ... ok" not in result.stdout:
            raise RuntimeError(f"Missing source marker or unmodified baseline: {old} / {test}")
        try:
            dest.write_text(src.replace(old, new))
            mutant = run(base, suite, test)
        finally:
            dest.write_text(src)
        if (mutant.returncode != 101 or f"test {test} ... FAILED" not in mutant.stdout or
                "test result: FAILED. 0 passed; 1 failed;" not in mutant.stdout):
            raise RuntimeError(f"Unexpected mutation result for {test}\n{mutant.stdout}")
        print(f"Rejected bridge mutation: {path} {test}", flush=True)
    print(f"Rejected {len(TESTS)} compiling bridge mutations.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="aios-bridge-check-") as tmp:
        check_all(Path(tmp))
