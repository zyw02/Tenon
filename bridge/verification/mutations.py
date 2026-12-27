"""Bridge regressions must actually reject each compiling implementation mutation."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TESTS = [
    ("channel.rs", ".checked_sub(clock_skew)", ".checked_sub(clock_skew.saturating_sub(clock_skew))",
     "lib", "channel::tests::expired_remote_budget_returns_negative_admission_receipt"),
    ("routing/handoff.rs", "if local.closed {", "if false {", "lib",
     "routing::handoff::tests::empty_seal_prevents_late_reads_but_preserves_earlier_pins"),
    ("routing/handoff.rs", "        local.groups.values().map(|v| v.calls).sum()\n",
     "        local.groups.values().map(|v| v.calls.saturating_sub(1)).sum()\n", "lib",
     "routing::handoff::tests::empty_seal_prevents_late_reads_but_preserves_earlier_pins"),
    ("routing/handoff.rs", "if !local.closed {", "if true {", "lib",
     "routing::handoff::tests::empty_seal_prevents_late_reads_but_preserves_earlier_pins"),
    ("rules.rs", "&& heartbeat < idle", "&& heartbeat <= idle", "lib",
     "protocol::tests::link_limits_keep_full_timer_precision_and_independent_deadlines"),
    ("rules.rs", "&& request <= ceiling", "&& request <= idle", "lib",
     "protocol::tests::link_limits_keep_full_timer_precision_and_independent_deadlines"),
    ("link.rs", "wire.limits.idle,\n            Frame::read", "wire.limits.timeout,\n            Frame::read", "lib",
     "protocol::tests::incomplete_input_and_local_pings_cannot_extend_the_read_deadline"),
    ("routing/members.rs", "m.incarnation.clone(),", "m.id.clone(),", "routing",
     "membership::link_diagnostics_follow_incarnation_and_drain_independently"),
    ("routing/consumer.rs", "let mut notified = self.changes.receiver_count() == 0;",
     "let mut notified = false;", "routing",
     "fanout::watch_reconciles_a_silent_link_then_recovers_without_a_catalog"),
    ("routing/consumer.rs", "let due = last + interval.min(self.watch_interval);",
     "let due = refresh.sampled_at.unwrap_or(last) + interval.min(self.watch_interval);",
     "routing", "fanout::staggered_watchers_reuse_the_latest_completed_probe"),
    ("routing/mod.rs", "if ready {", "if false {", "routing",
     "fanout::quiet_watch_joins_one_round_and_wakes_for_last_offer"),
    ("catalog.rs", "            && !refreshed", "            && true", "routing",
     "membership::same_lease_remote_drain_wakes_a_cached_observer"),
    ("rules.rs", "} else if budget >= 3000 {\n        1000",
     "} else if budget >= 3000 {\n        100", "routing",
     "fanout::quiet_watch_joins_one_round_and_wakes_for_last_offer"),
    ("routing/consumer.rs", "None if self.peers.is_empty() => return Ok(GrantObservation::Absent),",
     "None if self.peers.is_empty() => return Err(RouteError::Unsupported.into()),", "routing",
     "fanout::a_connected_dynamic_member_can_lose_its_last_provider"),
    ("routing/consumer/inspect.rs", "unanswered.retain(|_, (old, _)| revalidate(old).is_some());",
     "unanswered.retain(|_, _| true);", "routing",
     "fanout::withdrawn_unanswered_member_cannot_keep_a_locator"),
    ("routing/consumer/inspect.rs", "GrantObservation::Serving(_) => replacements += 1,",
     "GrantObservation::Serving(_) => replacements += 0,", "routing",
     "fanout::a_live_replacement_stays_unconfirmed_until_its_own_probe"),
    ("routing/consumer/inspect.rs", "self.inspector.searches.for_peer(focus)",
     "self.inspector.searches.for_peer(None)", "routing",
     "silent_cold_target_does_not_block_another_target_or_a_list"),
    ("routing/consumer/inspect.rs", "name == target || Arc::strong_count(search) > 1",
     "Arc::strong_count(search) > 1", "routing", "directed_probes_are_scoped_and_preserve_other_locators"),
    ("routing/consumer/inspect.rs", "slots: Semaphore::new(FANOUT)",
     "slots: Semaphore::new(FANOUT + 1)", "routing",
     "fanout::list_and_directed_lookups_share_one_fanout_limit"),
    ("routing/consumer/inspect.rs", "!sampled && self.still_exported(node, old)",
     "false", "routing", "fanout::an_older_list_cannot_erase_a_newly_confirmed_connection"),
    ("routing/consumer/inspect.rs", "let long = reserved + usize::from(early.is_some());",
     "let long = reserved;", "routing", "fanout::lone_responder_is_rechecked_early_but_never_assumed_live"),
    ("routing/locator.rs", "if matches.next().is_some() {", "if false {", "lib",
     "routing::locator::tests::tagged_locators_narrow_only_to_a_unique_import"),
    ("routing/consumer/inspect.rs", "if focus.is_some_and(|target| target != peer) {", "if false {",
     "routing", "directed_probes_are_scoped_and_preserve_other_locators"),
    ("routing/consumer/inspect.rs", "known.append(&mut seen);", "*known = seen;",
     "routing", "directed_probes_are_scoped_and_preserve_other_locators"),
    ("routing/consumer/inspect.rs", "joined < *finished", "true", "routing",
     "fanout::simultaneous_cold_misses_share_a_round_without_caching_absence"),
    ("routing/consumer/inspect.rs", "rules::next_probe(self.full, self.total, self.total - self.reserved)", "self.full", "routing",
     "fanout::slow_but_live_peers_each_get_a_full_window"),
    ("routing/consumer/inspect.rs", "rules::next_probe(self.start, self.total - self.reserved, deferred)", "self.start", "routing",
     "fanout::deferred_peers_lead_the_next_round_and_never_count_as_absent"),
    ("routing/consumer/inspect.rs", "Some(end.min(now + share))", "Some(now + self.window)", "routing",
     "fanout::silent_prefix_cannot_consume_one_probe_window_per_batch"),
    ("routing/source.rs", "view, &mut published, status, deadline)",
     "view, &mut published, status, Instant::now() + Duration::from_secs(30))", "lib",
     "routing::source::tests::blocked_pin_refresh_cannot_extend_a_pending_source_deadline"),
    ("routing/source.rs", "!providers.contains(provider)", "false", "routing",
     "source::replace_or_remove_the_source_without_replacing_the_business_plugin"),
    ("routing/source.rs", "last.as_ref(),", "None,", "routing",
     "source::stale_incomplete_or_conflicting_reports_never_authorize_a_peer"),
    ("routing/source.rs", "member.draining |= record.draining;", "member.draining = false;", "routing",
     "source::stale_incomplete_or_conflicting_reports_never_authorize_a_peer"),
    ("routing/source.rs", "|| !seen.insert(&record.id)", "|| !seen.insert((&record.id, seen.len()))", "routing",
     "source::stale_incomplete_or_conflicting_reports_never_authorize_a_peer"),
    ("routing/source.rs", "member.id != record.id || member.incarnation != record.incarnation", "false", "routing",
     "source::stale_incomplete_or_conflicting_reports_never_authorize_a_peer"),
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
    ("routing/consumer.rs", "!self.callers.contains(caller.component())", "false", "routing",
     "explicit_route_uses_the_declared_method_and_never_falls_back"),
    ("rules.rs", "requested && same_instance && !draining\n}", "requested && same_instance\n}",
     "routing", "explicit_route_uses_the_declared_method_and_never_falls_back"),
    ("routing/provider.rs", "Ok(Err(_)) => Reply::Unknown,",
     "Ok(Err(_)) => Reply::Rejected(RouteError::Unavailable),", "routing",
     "ambiguous_execution_is_never_replayed_or_treated_as_rejection"),
    ("routing/consumer.rs", "if cursor_changed || !next.same_members(&previous) {",
     "if cursor_changed || next != previous {",
     "routing", "membership::watch_skips_load_until_drain"),
    ("routing/members.rs", "!rules::membership_update(table.revision, pending, revision, same)",
     "false", "routing", "membership::one_plugin_local_and_remote_with_two_simultaneous_directions"),
    ("routing/provider.rs", "peak_queue_wait_us: micros(waits.longest),", "peak_queue_wait_us: 0,",
     "routing", "queue_timing_counts_only_granted_waiters_across_connections"),
    ("routing/provider.rs", "&& node.route_visible(source)", "&& true", "routing",
     "membership::named_service_and_ordinary_sibling_remain_independent"),
    ("events.rs", "Some(value) => Decision::Stop(serde_json::to_value(value)?),",
     "Some(value) if serde_json::to_value(&value)?.is_null() => Decision::Continue,\n"
     "                        Some(value) => Decision::Stop(serde_json::to_value(value)?),",
     "events", "emit_is_ordered_one_hop_parallel_waits_and_serial_returns_a_decision"),
    ("transport.rs", ".get(peer.as_ref())", ".values().next()", "network",
     "a_valid_ca_does_not_replace_host_or_peer_identity_checks"),
    ("transport.rs", "|| self.peers.by_leaf.contains_key(&leaf)", "", "network",
     "peer_pins_are_one_to_one_and_snapshot_local"),
    ("assembly.rs", "if rules::forget_link(", "if true || rules::forget_link(", "assembly",
     "remote_mount_registers_and_withdraws_real_dependencies"),
    ("assembly.rs", "if !roots.is_empty() {", "if false {", "assembly",
     "disconnect_with_full_retirement_budget_keeps_the_local_branch_live"),
    ("link.rs", "tokio::try_join!(reader(&wire, rx, &control, &events, &mut jobs), writer)?;",
     "tokio::select! { result = reader(&wire, rx, &control, &events, &mut jobs) => result?, "
     "result = writer => result?, }", "lib",
     "protocol::tests::close_requires_both_markers_and_does_not_execute_trailing_requests"),
]


AFFINITY_TESTS = [
    ("routing/consumer/inspect.rs", "_active: if locate.is_none() { waking } else { Vec::new() },",
     "_active: Vec::new(),", "routing",
     "cluster::on_demand_mtls_reuses_a_busy_link_and_reopens_after_idle"),
    # The on-demand TLS fixture is built only with the real CLI host.
    ("routing/members.rs", ".filter(|e| focus.is_none_or(|peer| peer == e.member.id))", "",
     "routing", "cluster::on_demand_mtls_reuses_a_busy_link_and_reopens_after_idle"),

    ("rules.rs", "!draining || (retain_bound && bound_call)\n}",
     "!draining || retain_bound\n}", "routing",
     "affinity::affinity_survives_process_scale_and_refuses_retargeting"),

    ("rules.rs", "same_key && same_instance && offered > 0 && live == offered\n}",
     "same_key && same_instance && offered > 0\n}", "routing",
     "affinity::local_affinity_protects_both_typed_entry_points"),

    ("routing/affinity.rs", ".map_err(|_| AffinityError::Unavailable)?", "?", "routing",
     "affinity::revoked_store_before_reconciliation_is_unavailable"),

    ("routing/provider.rs", "self.flights.quiesce(&expected).await;", "", "routing",
     "affinity::handoff_fences_a_delayed_read_and_never_reuses_a_generation"),
    ("routing/provider.rs", ".then(|| self.flights.pin(&binding))",
     ".then(|| self.flights.pin(&binding)).filter(|_| false)", "routing",
     "affinity::handoff_fences_a_delayed_read_and_never_reuses_a_generation"),
    ("routing/provider.rs", "BindingState::Draining(b) | BindingState::Ready(b) if b == binding",
     "BindingState::Draining(b) if b == binding", "routing",
     "affinity::handoff_fences_a_delayed_read_and_never_reuses_a_generation"),
    ("routing/provider.rs", "matches!(phase, Phase::Commit(_)) && !self.accepting()",
     "false", "routing", "affinity::handoff_rejects_ungranted_pools_and_sealed_destinations"),
    ("routing/consumer.rs", "if !self.pool.handoff {", "if false {", "routing",
     "affinity::handoff_rejects_ungranted_pools_and_sealed_destinations"),
]


def run(base, suites, test=None, features="routing"):
    cmd = ["cargo", "test", "--offline", "--locked", "--features", features,
           "--manifest-path", str(base / "Cargo.toml")]
    for suite in suites:
        cmd += ["--lib"] if suite == "lib" else ["--test", suite]
    options = dict(text=True, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                   env={**os.environ, "CARGO_PROFILE_TEST_DEBUG": "0",
                        "CARGO_TARGET_DIR": str(base / "target")})
    # Each suite starts with an empty target directory. Budget the one-time
    # cold build separately so it cannot consume the runtime watchdog.
    if test is None:
        build = subprocess.run([*cmd, "--no-run"], timeout=900, **options)
        if build.returncode:
            return build
    cmd += ["--", "--color", "never", "--test-threads=1"]
    if test:
        cmd += ["--exact", test]
    return subprocess.run(cmd, timeout=240, **options)


def check_all(base, affinity_only=False):
    for name in ["src", "tests", "verification"]:
        shutil.copytree(ROOT / name, base / name)
    text = (ROOT / "Cargo.toml").read_text()
    for path in ["..", "../sdk", "values"]:
        text = text.replace('path = "' + path + '"', 'path = ' + json.dumps(str((ROOT / path).resolve())))
    (base / "Cargo.toml").write_text(text)
    shutil.copyfile(ROOT / "Cargo.lock", base / "Cargo.lock")
    features = "routing,cli" if affinity_only else "routing"
    tests = AFFINITY_TESTS if affinity_only else TESTS
    for path, old, _, _, test in tests:
        if (base / "src" / path).read_text().count(old) != 1:
            raise RuntimeError(f"Missing or ambiguous source marker: {path} / {test}")
    # Run the selected native suites. A blanket --tests would also launch
    # other language runtimes that exercise no control in this checker.
    result = run(base, sorted({case[3] for case in tests}), features=features)
    if result.returncode:
        raise RuntimeError(result.stdout)
    passed = set(result.stdout.splitlines())
    for _, _, _, suite, test in tests:
        if f"test {test} ... ok" not in passed:
            raise RuntimeError(f"Missing unmodified baseline: {suite} / {test}")
    for path, old, new, suite, test in tests:
        dest = base / "src" / path
        src = dest.read_text()
        try:
            dest.write_text(src.replace(old, new))
            mutant = run(base, [suite], test, features)
        finally:
            dest.write_text(src)
        if (mutant.returncode != 101 or f"test {test} ... FAILED" not in mutant.stdout or
                "test result: FAILED. 0 passed; 1 failed;" not in mutant.stdout):
            raise RuntimeError(f"Unexpected mutation result for {test}\n{mutant.stdout}")
        print(f"Rejected bridge mutation: {path} {test}", flush=True)
    print(f"Rejected {len(tests)} compiling bridge mutations.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--affinity", action="store_true", help="check affinity and on-demand TLS with the CLI host")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="bridge-check-") as tmp:
        check_all(Path(tmp), affinity_only=args.affinity)
