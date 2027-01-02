"""Exercise the wiring around verified rules using a private copy of the Rust crate.

Each mutation must compile and fail the chosen public behaviour test. A panic in
the compiler, a build failure or a missing test never counts as a rejection.
"""

import os
from pathlib import Path
import shutil
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
from cargo_workspace import reduce_workspace
from evidence import Report, slug

ROOT = Path(__file__).resolve().parents[1]
EFFECTS = "effects_are_private_until_commit_and_withdraw_only_their_own_contribution"
BASE_CASES = [
    ("1. run synchronous cleanup inside a returning poll", "runtime/reaper.rs",
     "wakes.push(Waker::from(self.clone()));", "let _ = wakes; self.clone().wake();",
     "returning_calls_defer_only_their_own_cleanup_and_never_lose_the_last_wake"),
    ("1. discard the automatic wake after return", "runtime/reaper.rs",
     "move || drop(wakes)", "move || std::mem::forget(wakes)",
     "returning_calls_defer_only_their_own_cleanup_and_never_lose_the_last_wake"),
    ("1. defer an unrelated kernel's sweep", "runtime/reaper.rs",
     "Weak::ptr_eq(kernel, &self.runtime)", "Weak::ptr_eq(kernel, kernel)",
     "returning_calls_defer_only_their_own_cleanup_and_never_lose_the_last_wake"),
    ("1. finish cleanup without waking the waiting host", "runtime/reaper.rs",
     "scope.event_waits.wake_retirement(&mut wakes);", "let _ = &mut wakes;",
     "an_explicit_collector_waits_for_another_cleanup_owner_only_within_budget"),
    ("1. ignore a running collector", "runtime/reaper.rs",
     "&& !budget.is_zero() && state.owner != Some(me)", "&& budget.is_zero() && state.owner != Some(me)",
     "an_explicit_collector_waits_for_another_cleanup_owner_only_within_budget"),
    ("1. abandon pending cleanup", "runtime/reaper.rs",
     "driver.start();", "drop(driver);",
     "abandoning_a_published_switch_hands_cleanup_to_the_managed_reaper"),
    ("2. merge a withdrawn contribution", "resource.rs",
     "if active(id) {", "if active(id) || !active(id) {", EFFECTS),
    ("3. miss a late dependency", "runtime/composition.rs",
     ".any(|choice| changed.contains(choice.id.as_str()))",
     ".all(|choice| changed.contains(choice.id.as_str()))",
     "a_late_factory_automatically_activates_its_waiting_consumers"),
    ("4. bypass the inherited grant", "runtime/admission.rs",
     "std::ptr::eq(issued.as_ptr(), Arc::as_ptr(&now.grant))",
     "issued.strong_count() != 0 || Arc::strong_count(&now.grant) != 0",
     "inherited_handles_cannot_revive_after_scope_reuse_or_interrupted_access"),
    ("5. dispatch old calls against the latest listeners", "service.rs",
     "crate::inline_event::dispatch_admitted::<T>(topic, payload, generation, self)",
     "generation.events_for(self.owner.id).emit::<T>(payload)", EFFECTS),
    ("6. order listeners by activation history", "resource.rs",
     "slot.prepended(), position, registration",
     "slot.prepended(), instance.task_owner.context.activation_revision() as usize, registration",
     EFFECTS),
    ("6. strand descendants after publishing the parent", "runtime/composition.rs",
     "&& self.committed.load(Ordering::Acquire)", "&& false",
     "cancelling_the_waiter_preserves_only_work_due_to_an_already_published_change"),
]

CALL_EDITOR = "only_the_publisher_observes_a_child_retirement_even_when_a_peer_releases_it"
DISPATCH = "automatic_reaping_coalesces_queued_wakes_and_runs_a_dropped_submission"
EXTENSION_CASES = [
    ("1. lose the automatic cleanup on executor shutdown", "runtime/reaper.rs",
     "self.0.drive();", "let notified = self.0.polling.lock().unwrap().notified; "
     "if !notified { self.0.drive(); }", DISPATCH),
    ("1. enqueue every notification while a cleanup is queued", "runtime/reaper.rs",
     "if !crate::rules::request_poll(&mut state) {",
     "let _ = crate::rules::request_poll(&mut state); if false {", DISPATCH),
    ("5. poll the cleanup directly in the waking worker", "runtime/reaper.rs",
     "dispatch(Box::new(move || drop(job)));", "let _ = dispatch; drop(job);", DISPATCH),
    ("1. adopt an earlier editor's parked cleanup", "runtime/composition.rs",
     "!child_edit || retired.observer.is_none()", "!child_edit || retired.observer.is_none() || true",
     "a_repeated_child_edit_does_not_adopt_parked_cleanup_after_cancellation"),
    ("7. forget the publisher when committing a child change", "runtime/composition.rs",
     ".publish(prepared, request.edit.is_some())", ".publish(prepared, false)", CALL_EDITOR),
    ("5. let a completed call wait on another editor", "runtime/reaper.rs",
     "Arc::ptr_eq(owner, observer)", "Arc::ptr_eq(owner, observer) || true", CALL_EDITOR),
    ("1. acknowledge a child before its old calls drain", "runtime/reaper.rs",
     "Arc::ptr_eq(owner, observer)", "Arc::ptr_eq(owner, observer) && false", CALL_EDITOR),
    ("1. forget a failed child after concurrent reclamation", "runtime/reaper.rs",
     "let _ = observer.failure.set(failure.clone());", "let _ = observer;", CALL_EDITOR),
    ("7. publish a private activation after host permission is withdrawn", "runtime/composition.rs",
     "request.admit(&report)?;\n            report.revision =", "report.revision =",
     "a_withdrawn_host_edit_cannot_publish_a_private_activation_or_change_a_later_edit"),
    ("1. let a different owner dispose an effect", "effect.rs",
     "if !entry.owner.same_instance(ctx.plugin()) {", "if false {",
     "early_effect_disposal_is_instance_local_and_races_only_once"),
    ("7. allow a caller to use another owner's context", "runtime/composition/children.rs",
     "control.belongs_to(self.plugin()),", "true,",
     "a_borrowed_provider_context_grants_no_control_over_its_owner"),
    ("7. break transitive withdrawal", "assembly.rs",
     ".insert(parent, true);", ".insert(parent, false);",
     "parent_withdrawal_cascades_through_owner_edges_without_service_imports"),
    ("7. transfer an old owner's request", "runtime/composition/children.rs",
     "retained.contains(owner),", "true,",
     "repeated_intercepts_on_one_import_preserve_every_layer_in_order"),
    ("7. resolve conflicts against a superseded request", "runtime/composition/children.rs",
     "possible.contains(owner)", "true",
     "a_replaced_owner_cannot_block_its_successors_plan_with_an_obsolete_child"),
    ("8. resurrect a disabled feature", "runtime/composition/children.rs",
     "|e| e.mounted", "|_| true",
     "disabling_a_waiting_child_prevents_late_resurrection"),
    ("8. invalidate startup for an unused grant", "runtime/composition.rs",
     "choice.owner.is_none() || self.report.requested_children.contains_key(&choice.id)",
     "true",
     "an_unused_grant_does_not_invalidate_private_activation_or_start_a_child"),
    ("9. enter from a withdrawn consumer", "service.rs",
     "view.provider_available(consumer.component())?;", "let _ = (view, consumer);",
     "revoked_caller_loses_healthy_dependencies_including_previously_obtained_members"),
    ("10. select the physical address instead of the declared edge", "interception.rs",
     "p.imports(caller.component())?.0.get(&(requested, key))",
     "p.imports(caller.component())?.0.get(&(key, key))",
     "policy_follows_the_declared_edge_across_routing_groups_and_live_updates"),
    ("10. drop an earlier policy layer", "interception.rs",
     "extend_from_slice(layers);\n        }", "extend_from_slice(&layers[1..]);\n        }",
     "repeated_intercepts_on_one_import_preserve_every_layer_in_order"),
    ("11. poll a child after the parent changed", "runtime/startup.rs",
     "scope.check_preparation(self.permit, self.base_revision, self.availability)?;",
     "let _ = self.base_revision;",
     "a_suspended_child_activation_cannot_resume_or_publish_after_the_owner_is_replaced"),
]

SCHEDULING_CASES = [
    ("9. extend a parent deadline during image handoff", "service.rs",
     "child.request.options = child.request.options.with_deadline(at);",
     "child.request.options.deadline = Some(at);",
     "deadlines::nested_views_keep_the_earliest_instant_without_affecting_siblings"),
    ("1. charge both handoff and completion for one expiry", "scheduling/timer.rs",
     "pool.record_expiry();", "pool.record_expiry(); pool.record_expiry();",
     "deadlines::queue_and_execution_share_one_absolute_deadline_and_charge_one_expiry"),
    ("1. lose cancellation on a reserved timed wait", "scheduling/service.rs",
     "charge.set(true);", "charge.set(false);",
     "deadlines::a_timed_handoff_counts_a_cancelled_wait_only_before_claim"),
    ("9. charge a successful timed handoff as cancellation", "scheduling/service.rs",
     "charge.set(false);", "charge.set(true);",
     "deadlines::a_timed_handoff_counts_a_cancelled_wait_only_before_claim"),
    ("4. forget expiries while waiting for shared quota", "service.rs",
     ".until_service(options.deadline, pool.as_deref().map(|p| (p, &wait)), work)",
     ".until_service(options.deadline, None, work)",
     "deadlines::scope_capacity_wait_does_not_restart_or_lose_the_request_budget"),
    ("9. accept a handler result after its deadline", "scheduling/timer.rs",
     "let expired = Instant::now() >= deadline;", "let expired = false;",
     "deadlines::a_poll_returning_after_expiry_keeps_its_slot_until_exit_and_cannot_succeed"),
    ("4. widen a provider with an unclassified handler", "rules.rs",
     "!configured && classified && has_async\n}", "!configured && has_async\n}",
     "automatic_admission_covers_mixed_handlers_and_respects_unknowns_and_limits"),
    ("4. ignore async listeners in the admission decision", "scheduling.rs",
     "map(|topic| topic.async_listener)", "map(|topic| topic.async_listener.map(|_| false))",
     "automatic_admission_covers_mixed_handlers_and_respects_unknowns_and_limits"),
    ("4. serialize every SDK provider regardless of service contract", "scheduling.rs",
     "manifest.scheduling_declaration()", "manifest.scheduling",
     "automatic_admission_covers_mixed_handlers_and_respects_unknowns_and_limits"),
    ("9. retain sender bytes after a handoff", "scheduling/service/pressure.rs",
     "pressure.senders.remove(self.bytes);", "pressure.senders.remove(0);",
     "sender_limits_preserve_queue_credit_and_release_charges_before_repoll"),
    ("9. keep a released shared quota charge", "scheduling/service/capacity.rs",
     "state.pressure.unsubscribe(self.bytes);", "state.pressure.unsubscribe(0);",
     "quota_subscriptions_share_sender_limits_without_holding_execution_credit"),
    ("9. exclude parked quota subscribers from the sender budget", "scheduling/service/pressure.rs",
     "self.load.backpressured.saturating_add(self.shared.len())", "self.load.backpressured",
     "quota_subscriptions_share_sender_limits_without_holding_execution_credit"),
    ("9. count a suspended sender as rejected", "scheduling.rs",
     "self.backpressured += 1;", "self.backpressured += 1; self.rejected += 1;",
     "managed_senders_share_one_rotation_and_never_spend_a_second_queue_budget"),
    ("9. report the initial CPU window as the admission ceiling", "scheduling.rs",
     "if self.automatic() {\n            self.per_replica", "if self.automatic() {\n            self.max_in_flight",
     "admission_ceiling_is_independent_of_initial_width_and_respects_both_limits"),
    ("9. collect every pool in a readiness-only request", "runtime/diagnostics.rs",
     ".filter(|_| _sample_loads)", ".filter(|_| true)",
     "scope_observation_keeps_one_revision_without_pinning_an_old_provider"),
    ("9. spend a full adaptive budget at startup", "scheduling.rs",
     "policy.max_in_flight = cpu().get().min(policy.per_replica);",
     "policy.max_in_flight = policy.per_replica;",
     "adaptive_admission_starts_at_cpu_width_and_keeps_the_product_budget"),
    ("4. ignore the host's effective CPU count", "scheduling.rs",
     "std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)",
     "NonZeroUsize::new(std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN).get()+1).unwrap()",
     "default_reentrant_budget_observes_the_process_and_product_overrides_it"),
    ("9. lose the first slot notification on a shared quota", "quota.rs",
     "self.quota.notify_available(wakes);", "let _ = wakes;",
     "saturated_shared_quota_returns_the_service_to_the_caller_that_can_release_it"),
    ("1. strand a caller after its scope closes", "scheduling/service.rs",
     "state.shared.recheck(wakes);", "",
     "retiring_one_scope_wakes_a_sender_waiting_for_another_scopes_budget"),
    ("9. lose a full stripe in the host snapshot", "scheduling/service/shards.rs",
     "load.running += w.used;", "load.running += usize::from(w.used > 0);",
     "striped_credits_reconcile_before_queueing_and_never_create_a_second_budget"),
    ("9. omit a serial reservation from a bitmap snapshot", "scheduling/service/ready.rs",
     "load.running += (value & mask).count_ones() as usize;",
     "load.running += (value & mask).count_ones().saturating_sub(1) as usize;",
     "fixed_replicas_restore_each_slot_once_after_out_of_order_returns"),
    ("4. let one blocking provider take every idle worker", "scheduling/blocking.rs",
     "self.free(&state, blocking) && self.provider_free(&state.providers, &job)",
     "self.free(&state, blocking)",
     "blocking_provider_limit_covers_all_callers_and_skips_capped_heads"),
    ("4. skip the blocking provider budget during promotion", "scheduling/blocking.rs",
     "if !self.provider_free(&state.providers, job) {", "if false {",
     "blocking_provider_limit_covers_all_callers_and_skips_capped_heads"),
    ("1. cancel a different job after cell reuse", "scheduling/blocking.rs",
     ".is_some_and(|s| std::ptr::eq(s, signal))", ".is_some_and(|_| true)",
     "cancelling_a_running_receipt_does_not_remove_a_recycled_waiter"),
    ("9. report a blocking payload as async", "scheduling/blocking.rs",
     "queued_async_bytes: state.async_bytes,", "queued_async_bytes: state.load.queued_bytes,",
     "removing_a_mixed_head_keeps_the_other_class_charged_and_in_order"),
    ("4. allow a different job kind to pass its own head", "scheduling/blocking.rs",
     "free && !state.waiting.contains(&flow) && job.ticket.try_activate()",
     "free && job.ticket.try_activate()",
     "removing_a_mixed_head_keeps_the_other_class_charged_and_in_order"),
    ("9. skip authorization on queue observations", "service.rs",
     "Result<Option<(crate::Load, crate::QueueWait)>, CallError> {\n        self.recheck()?;",
     "Result<Option<(crate::Load, crate::QueueWait)>, CallError> {",
     "queue_wait_is_measured_at_handoff_and_requires_a_live_handle"),
    ("9. omit granted waiters from queue timing", "scheduling/service.rs",
     "self.queue_wait.observe(node.enqueued.elapsed());", "let _ = node.enqueued;",
     "queue_wait_is_measured_at_handoff_and_requires_a_live_handle"),
    ("9. omit direct handoffs from admission counts", "scheduling/service.rs",
     "self.load.admitted = self.load.admitted.saturating_add(1);", "self.load.admitted = self.load.admitted.saturating_add(0);",
     "every_reserved_slot_goes_to_the_selected_waiter_only_once"),
    ("4. reuse an async wrapper under a different deadline", "service/continuation.rs",
     "frame.source.same_dispatch(self.request),", "true,",
     "async_wrapper_loans_require_the_original_dispatch_and_end_on_drop"),
    ("9. overlap two async loans on one serial wrapper", "service/continuation.rs",
     "if flag.swap(true, std::sync::atomic::Ordering::AcqRel) {", "if false {",
     "async_wrapper_loans_require_the_original_dispatch_and_end_on_drop"),
    ("9. lend a wrapper slot to an unrelated provider", "rules.rs",
     "    same_owner && same_caller && same_view && same_request\n",
     "    same_caller && same_view && same_request\n",
     "only_the_same_synchronous_continuation_can_borrow_a_wrapper_slot"),
    ("1. ignore cancellation when a pending task wakes", "task.rs",
     ".is_some_and(|signal| signal.cancelled())",
     ".is_some_and(|signal| false && signal.cancelled())",
     "cancel_pending_future_wakes_only_its_owner_and_disposes_before_handoff"),
    ("9. report every queued blocker as an async job", "scheduling/blocking.rs",
     "queued_async: state.async_queued,", "queued_async: state.load.queued,",
     "mixed_turns_keep_class_limits_and_charge_the_same_byte_budget"),
    ("9. allow a second future in a one-slot window", "rules.rs",
     "        io < window\n", "        io <= window\n",
     "cancel_pending_future_wakes_only_its_owner_and_disposes_before_handoff"),
    ("4. merge unrelated callers on the same channel", "service.rs",
     "self.consumer.component(),\n                            request().options,",
     '"",\n                            request().options,',
     "two_plugins_share_a_channel_fairly_without_request_metadata"),
    ("9. bypass host limits for a late registration", "runtime/startup.rs",
     "self.core.channels.bind(manifest)", "Ok::<_, crate::ScheduleError>(manifest)",
     "a_product_can_bound_unmodified_late_providers_without_an_executor"),
    ("9. ignore the product limit on an explicitly scheduled provider", "scheduling.rs",
     "channel_bound(policy.max_in_flight, self.max_in_flight.get())", "policy.max_in_flight",
     "host_limits_compose_with_provider_limits_and_user_closures_are_values"),
    ("4. merge callers sharing a blocking provider", "runtime/tasks.rs",
     "request.scope.filter(|s| *s != self.scope).map(Arc::from)", "None",
     "shared_blocking_provider_rotates_by_caller_but_owns_every_task"),
    ("1. leak a cancelled byte reservation", "scheduling/service/pressure.rs",
     "load.dequeue(self.bytes);", "load.dequeue(0);",
     "drop_middle_and_timeout_do_not_leak_queue_or_call_permits"),
    ("4. ignore flow classification", "scheduling/service.rs",
     "let group = options.group;", "let group = 0;",
     "a_hot_flow_cannot_take_the_whole_next_round"),
    ("5. keep dispatching to a draining replica", "scheduling/service.rs",
     "self.resize\n            .unwrap_or(self.slots.len())", "self.slots.len()",
     "resizes_all_exports_and_waits_for_a_granted_but_unpolled_call"),
    ("9. grant consumer control of an inherited provider", "service/replicas.rs",
     "if self.grant.is_some() {", "if false {",
     "cancelled_resize_restores_dispatch_and_a_stale_resize_cannot_target_a_successor"),
]
ROUTING_CASES = [
    ("4. return a scarce global credit to the wrong lane", "rules.rs",
     "(active < maximum || width <= active / count)", "(active <= maximum || width <= active / count)",
     "a_global_limit_must_not_be_returned_only_to_the_releasing_lane"),
    ("4. grant priority by recycled cell rather than arrival", "scheduling/routing.rs",
     "let origin = Origin {\n            serial,", "let origin = Origin {\n            serial: id,",
     "recycled_positions_never_overtake_an_older_ordered_head"),
    ("5. route a fresh key using stale occupancy", "scheduling/routing.rs",
     "self.flush();\n        let total = self.tree[1];\n        if room == 0 || total.free == 0 {\n            return None;\n        }\n        let slot",
     "let total = self.tree[1];\n        if room == 0 || total.free == 0 {\n            return None;\n        }\n        let slot",
     "a_fresh_key_sees_active_bound_calls_and_released_slots"),
    ("5. let a new import reuse the previous grant's state", "scheduling/routing.rs",
     "route.scope.as_ref() != scope || !same_grant", "route.scope.as_ref() != scope",
     "imported_key_neither_crosses_scopes_nor_survives_a_new_import"),
    ("4. bind a fresh FIFO on the first available overloaded handler", "scheduling/routing.rs",
     "if pinned.is_some()", "if false && pinned.is_some()",
     "staggered_completions_balance_a_thousand_ordered_calls_without_idle_permits"),
    ("1. allow a copied option to admit new work after close", "scheduling/routing.rs",
     "if !route.open || route.scope", "if route.scope",
     "cancellation_during_handoff_promotes_exactly_one_successor_and_close_drains"),
]
DISPATCH_CASES = [
    ("4. miss two co-dominant serial queues", "transport/dispatch.rs",
     "None => self.ready.next(remaining, phase)?", "None => oldest",
     "tied_serial_bottlenecks_receive_their_mandatory_grants"),
    ("4. let a saturated destination accumulate new work indefinitely", "rules.rs",
     "    first <= low && first > second", "    first > second",
     "a_continuous_capacity_feasible_stream_never_loses_more_than_one_wave"),
    ("4. forget queued work when a target is already busy", "transport/dispatch/balance.rs",
     "busy.iter().take(2)", "busy.iter().take(0)",
     "a_busy_leader_has_demand_but_no_grant_until_it_is_ready"),
    ("4. restart fractional rounding on each new arrival", "transport/dispatch/balance.rs",
     ".map_or(u64::MAX, |old| old.fraction)", ".map_or(u64::MAX, |_| u64::MAX)",
     "sustained_arrivals_do_not_restart_proportional_rounding_or_starve_small_targets"),
    ("4. interrupt a grant window on each arrival", "transport/dispatch.rs",
     "phase != 0 || !p.refresh()", "!p.refresh()",
     "busy_destinations_and_new_arrivals_do_not_interrupt_a_grant_window"),
    ("4. overlook a second target's mandatory grant", "transport/dispatch/balance.rs",
     "if remaining > 1", "if false && remaining > 1",
     "remaining_local_deadlines_and_the_hot_tail_must_both_be_respected"),
    ("4. grant the hot tail instead of its early prefix", "transport/dispatch/balance.rs",
     "self.sent >= self.plan.early", "false",
     "remaining_local_deadlines_and_the_hot_tail_must_both_be_respected"),
    ("4. postpone a fair turn again after arrivals", "transport/dispatch.rs",
     "active.is_none() && !restore_turn", "active.is_none()",
     "a_repeated_change_cannot_renew_a_deferred_turn"),
    ("4. ignore the secondary completion objective", "transport/dispatch.rs",
     "self.balance.then(||", "false.then(||",
     "two_completion_objectives_have_different_optimal_schedules"),
    ("1. permit a stale cancellation on a recycled cell", "transport/dispatch/fifo.rs",
     "*id != ticket.id || *owner != list.identity", "*owner != list.identity",
     "reused_cells_and_replaced_workers_reject_stale_tickets"),
    ("4. let a retired connection cancel a new connection's ticket", "transport/dispatch.rs",
     "if self.identity != Some(ticket.queue)", "if false",
     "reused_cells_and_replaced_workers_reject_stale_tickets"),
    ("4. lose the mandatory opportunity for a saturated target", "transport/dispatch.rs",
     "if self.fair.len() > 1", "if false && self.fair.len() > 1",
     "one_serial_target_cannot_be_left_alone_at_the_end_of_a_frozen_batch"),
    ("4. starve a light destination", "transport/dispatch.rs",
     "prefer_pressure(phase, *rank", "prefer_pressure(1, *rank",
     "a_new_target_gets_a_turn_even_when_busy_targets_are_replenished_forever"),
    ("1. leave a cancelled ticket charged", "transport/dispatch.rs",
     "self.bytes -= bytes;", "self.bytes -= 0;",
     "readiness_and_arbitrary_cancellations_leave_no_stale_priority_entries"),
]
TRANSPORT_CASES = [
    ("1. leak a withdrawn adapter payload", "transport.rs",
     "self.bytes -= bytes;", "self.bytes -= 0;",
     "withdrawal_keeps_turn_and_releases_exactly_one_charge"),
    ("4. block unrelated destinations behind a saturated one", "transport.rs",
     ".find(|key| available(key))", ".find(|key| true)",
     "blocked_target_does_not_prevent_another_target_from_progressing"),
]
JOINT_SCHEDULING_CASES = [
    ("4. disable shared capacity on a competing singleton", "scheduling/joint.rs",
     "pool.attach(Joint {", 'if name == "fixed-a" { return Ok(()); } pool.attach(Joint {',
     "default_selector_and_joint_selector_see_the_same_first_busy_downstream"),
    ("1. retain a cancelled queue head on a physical resource", "scheduling/service.rs",
     "joint.withdraw(wakes);", "let _ = joint;",
     "leaving_a_blocked_queue_does_not_leak_a_subscription_or_an_available_slot"),
    ("9. accept incompatible physical routing declarations", "scheduling/joint.rs",
     "if pool.policy.replicas() != placement.lanes.len() {", "if false {",
     "bad_wiring_is_rejected_during_registration_or_before_activation"),
    ("4. wait recursively for the existing downstream permit", "scheduling/service.rs",
     "if options.inside_joint && state.joint.is_some() {", "if false {",
     "nested_call_cannot_wait_for_its_own_shared_resource"),
]
TASK_SCOPE_CASES = [
    ("4. bypass the product channel for a plain provider", "scheduling.rs",
     "} else if self.require_channel {", "} else if false {",
     "unmodified_provider_is_guarded_without_sdk_or_manifest_changes"),
    ("7. let children ignore their cancelled parent", "scheduling/scope.rs",
     "stack.extend(g.children.iter().copied());", "let _ = &g.children;",
     "cancelling_a_branch_wakes_only_its_descendants_and_join_waits_for_drop"),
    ("4. charge the outer service twice for one operation", "scheduling/scope.rs",
     "if !used.swap(true, Ordering::AcqRel) {", "if false {",
     "nested_work_borrows_once_even_with_a_derived_ctx"),
    ("1. let a plugin task group survive withdrawal", "task.rs",
     "tree.withdraw(wakes);", "let _ = tree;",
     "plugin_withdrawal_seals_its_tree_without_poisoning_the_next_activation"),
    ("4. let an adapter override a plugin's explicit safety limit", "assembly.rs",
     "m.schedule.is_none() && !m.exports.is_empty()", "!m.exports.is_empty()",
     "adapter_can_supply_a_missing_declaration_but_cannot_raise_an_existing_limit"),
]
CTX_CASES = [
    ("9. keep a revoked source handle current", "service.rs",
     "self.recheck().is_ok()", "self.state.strong_count() > 0",
     "checking_a_binding_does_not_pin_it_or_follow_a_reused_name"),
    ("9. pair a named dependency with an unrelated provider", "rules.rs",
     "!shadowed && same_name && same_provider", "!shadowed && same_name",
     "paired_clients_require_the_same_named_provider_and_do_not_retarget_siblings"),
    ("9. pair two service addresses on one provider", "rules.rs",
     "!shadowed && same_name && same_provider", "!shadowed && same_provider",
     "paired_clients_require_the_same_named_provider_and_do_not_retarget_siblings"),
    ("7. borrow imports using another plugin's activation", "service/scoped/provision.rs",
     "if !control.belongs_to(&owner.context) {", "if false {",
     "replacement_only_borrows_its_own_optional_imports_and_rejects_stale_values"),
    ("9. commit a replacement to the wrong service", "service/scoped/provision.rs",
     "&& self.token.ptr_eq(&Arc::downgrade(&offer.token))", "&& true",
     "replacement_only_borrows_its_own_optional_imports_and_rejects_stale_values"),
    ("9. commit an image against a stale optional import", "service/scoped/provision.rs",
     "self.revision == revision", "true",
     "replacement_only_borrows_its_own_optional_imports_and_rejects_stale_values"),
    ("4. drop a private service's named address", "service/scoped.rs",
     "Some(name) => crate::Export::named::<S>(name, minor),", "Some(_) => crate::Export::of::<S>(minor),",
     "named_isolation_shadows_only_the_selected_contract_and_reactivates_local_injection"),
    ("9. expose ungranted names during discovery", "rules.rs",
     "    committed && granted && !declared && !own", "    committed && !declared && !own",
     "discovery_is_granted_per_caller_and_bound_to_one_invocation"),
    ("9. confuse an import name with its selected implementation", "service/imports.rs",
     "target_name: target.name,", "target_name: import.key().name,",
     "required_imports_respect_the_caller_type_isolation_and_admitted_generation"),
    ("4. disable cycle detection for multiplexed providers", "scheduling/waits.rs",
     "if would_cycle(&edges, wait.tickets(), target) {", "if target.capacity == 1 && would_cycle(&edges, wait.tickets(), target) {",
     "peer_waits::capacity_cycle_is_broken_only_when_both_pools_are_exhausted"),
    ("4. count two waits from one permit as two occupied slots", "scheduling/waits.rs",
     "seen.insert(*token);", "seen.insert(seen.len());",
     "peer_waits::sibling_waits_from_one_permit_do_not_count_as_two_blocked_handlers"),
    ("1. orphan an interrupted effect installation", "effect/group.rs",
     "removed = Some(stack.remove(index));", "if false { removed = Some(stack.remove(index)); }",
     "dropping_an_unfinished_installation_removes_only_its_own_entry"),
    ("10. let injection overwrite the outer service intercept", "interception.rs",
     ".splice(..0, layers.iter().cloned());", ".extend_from_slice(layers);",
     "inject_configuration_precedes_intercepts_and_never_crosses_consumers"),
    ("7. withdraw a retained branch on an unrelated publication", "rules.rs",
     "    live != 0 && live == departing", "    live != 0 && departing != 0",
     "replacing_one_registration_cancels_only_its_activation_tasks"),
    ("1. override explicit restart after a config edit", "rules.rs",
     "eligible && (!changed || (updating && accepted))",
     "eligible && (!changed || !updating || accepted)",
     "live_config_retains_only_on_acceptance_and_restart_always_rebuilds"),
    ("10. activate a dependent before the ready notification", "rules.rs",
     "    present && checked && !disposed", "    present && (checked || !checked) && !disposed",
     "checked_provider_is_not_an_activation_edge_until_ready"),
    ("4. allow a cycle between two serial instances", "scheduling/waits.rs",
     "if would_cycle(&edges, wait.tickets(), target) {", "if false {",
     "independent_serial_waits_are_cancelled_or_rejected_before_they_form_a_cycle"),
    ("10. restart a parent on optional SDK dependency changes", "rules.rs",
     "required || !dynamic", "required || dynamic || !dynamic",
     "local_injection_tracks_the_current_binding_not_the_parent_lifetime"),
    ("1. reuse a fiber after switching its dependency", "rules.rs",
     "same_registration && same_sources && !disposed\n}",
     "same_registration && !disposed && (same_sources || !same_sources)\n}",
     "local_injection_tracks_the_current_binding_not_the_parent_lifetime"),
    ("4. permit a retired call to publish a replacement", "service/scoped.rs",
     ".is_some_and(|g| Arc::ptr_eq(g, view))", ".is_some_and(|_| true)",
     "a_draining_call_cannot_replace_a_live_value_after_a_new_commit"),
    ("4. fall through a fresh isolation label", "service/scoped.rs",
     ".or_else(|| bindings.spaces.get(&id))",
     ".or_else(|| bindings.spaces.get(&id)).or_else(|| bindings.services.get(&key).cloned())",
     "an_isolated_missing_service_never_falls_back_to_the_public_provider"),
]
LOCAL_CASES = [
    ("4. return an owner credit before the last external poll exits", "scheduling/service.rs",
     "&& Arc::get_mut(&mut exit).is_none()", "&& Arc::get_mut(&mut exit).is_some()",
     "cancelling_an_owner_call_preserves_the_credit_until_the_last_external_exit"),
    ("9. detach a borrowed owner's execution receipt", "scheduling.rs",
     "external: parent.map(|p| p.external.loan()).unwrap_or_default(),", "external: Default::default(),",
     "cancelling_an_owner_call_preserves_the_credit_until_the_last_external_exit"),
    ("9. use the already lent parent slot for a private call", "service/scoped/edits.rs",
     "view.request.inline = Some(slot);", "let _ = slot;",
     "worker_callbacks_and_private_services_share_one_slot"),
    ("9. create one extra inline permit per owner scope", "scheduling/loan.rs",
     "let slot = guard.slot.as_ref().ok_or(ScheduleError::WouldDeadlock)?;",
     "let slot = &DispatchSlot::default();",
     "multiple_worker_scopes_borrow_one_real_slot_and_die_with_the_call"),
    ("9. admit an owner edit after its call ended", "service/scoped/edits.rs",
     "crate::scheduling::loan::Lending::active(&self.valid).is_err()", "false",
     "owner_thread_edits_require_the_live_invocation_and_its_generation"),
    ("9. leave an unused singleton open during delegation", "scheduling/service/ready.rs",
     "Self::Striped(w) => w.get_or_init(|| Shards::new(policy)).collect(state),",
     "Self::Striped(w) => if let Some(active) = w.get() { active.collect(state) },",
     "delegating_an_unused_service_excludes_the_first_native_call"),
    ("9. delegate before collecting a local stripe", "scheduling/service/local.rs",
     "self.centralize(&mut state);", "",
     "delegation_collects_live_stripes_and_closes_local_entry_until_drain"),
    ("9. bypass an exclusive host", "scheduling/service.rs",
     "if self.delegated() {", "if false {",
     "a_transfer_excludes_native_entry_until_the_worker_drains"),
    ("9. double spend a shared budget", "runtime/admission.rs",
     "self.scope_permit.is_some() || self.kernel_permit.is_some()", "false",
     "scope_and_kernel_call_quotas_require_per_call_admission"),
    ("11. lose the delegated worker wake", "scheduling/service.rs",
     "state.local.as_mut().and_then(|owner| owner.waker.take())",
     "state.local.as_mut().and_then(|_| None::<Waker>)",
     "withdrawal_wakes_the_owner_and_pins_the_original_activation_until_ack"),
]
EVENT_CASES = [
    ("8. hide withdrawn listeners from pinned calls", "runtime/withdrawal.rs",
     ".withdrawals\n                .store(true, std::sync::atomic::Ordering::Release);",
     ".withdrawals\n                .store(false, std::sync::atomic::Ordering::Release);",
     "admitted_dispatch_drains_and_skips_a_later_withdrawn_listener"),
    ("5. merge unrelated topic versions", "resource.rs",
     "table.entry(slot.topic).or_default()", "table.entry(TopicId { major: 1, ..slot.topic }).or_default()",
     "cached_routes_distinguish_versions_and_keep_the_admitted_snapshot"),
    ("8. lose all child subscriptions", "resource.rs",
     ".chain(self.fibers.listeners(id))", ".chain(self.fibers.listeners(id).take(0))",
     "cached_fiber_routes_change_only_for_new_calls_after_transactional_disposal"),
]
OVERLAY_CASES = [
    ("4. lose a private address while adding roots", "runtime/composition.rs",
     "self.isolated.contains(&key)", "false",
     "adding_roots_preserves_child_grants_preferences_and_isolation"),
    ("3. admit a revoked dependency when the late provider arrives", "runtime/composition.rs",
     "scope.availability.revoke(id);", "let _ = id;",
     "revoking_a_waiting_component_also_blocks_late_activation"),
    ("9. grant a withdrawn target on a healthy report", "availability.rs",
     "if *fault == Fault::Revoked {", "if false {",
     "revocation_survives_health_refresh_but_not_a_new_grant"),
    ("11. never release a withdrawn grant after detaching its owner", "availability.rs",
     "crate::rules::keep_hold(*fault == Fault::Revoked, selected(id))", "true",
     "revocation_survives_health_refresh_but_not_a_new_grant"),
]
DIAGNOSTICS_CASES = [
    ("5. report a withdrawn winner for a waiting alternative", "runtime/diagnostics.rs",
     ".filter(|c| c.state == ComponentState::Active)", ".filter(|_| true)",
     "readiness_distinguishes_standby_from_a_refresh_waiting_for_capacity"),
    ("9. report usage from a different revision", "runtime/diagnostics.rs",
     "let usage = scope.usage();", "let mut usage = scope.usage(); usage.revision -= 1;",
     "concurrent_replacement_never_splices_two_revisions_into_one_read"),
]

SUITES = {"diagnostics": DIAGNOSTICS_CASES, "target_overlay": OVERLAY_CASES, "local_channel": LOCAL_CASES, "inline_events": EVENT_CASES, "ctx": CTX_CASES, "composability": BASE_CASES, "extension_contract": EXTENSION_CASES,
          "replica_routing": ROUTING_CASES, "dispatch": DISPATCH_CASES,
          "scheduling": SCHEDULING_CASES, "transport": TRANSPORT_CASES,
          "joint_scheduling": JOINT_SCHEDULING_CASES, "task_scope": TASK_SCOPE_CASES}
REQUIRED = set(range(1, 12))
JOINT = "all_eleven_hold_across_a_partial_start_a_replacement_and_a_withdrawal"


def runtime_id(label):
    return "runtime." + slug(label)


def run(report, key, directory, suite, expected, *, mutation=False):
    command = ["cargo", "test", "--offline", "--locked", "--test", suite]
    feature = {"replica_routing": "scheduling", "task_scope": "scheduling", "dispatch": "transport",
               "joint_scheduling": "joint-scheduling"}.get(suite, suite)
    if suite == "scheduling":
        command[2:2] = ["--features", "queue-metrics"]
    elif feature == "local_channel":
        command[2:2] = ["--features", "ctx,scheduling,contract-metadata"]
    elif feature in ("ctx", "inline_events"):
        command[2:2] = ["--features", "ctx,scheduling"]
    elif feature in ("scheduling", "transport", "joint-scheduling"):
        command[2:2] = ["--features", feature]
    options = dict(cwd=directory, env={**os.environ, "CARGO_TARGET_DIR": str(directory / "target"),
                                       "CARGO_INCREMENTAL": "1", "CARGO_PROFILE_TEST_DEBUG": "0"})
    report.run(key + ".build", [*command, "--no-run", "--message-format=json"], timeout=900,
               kind="build", rebuild=True,
               phase="mutation-build" if mutation else "baseline-build", **options)
    command += ["--", "--test-threads=1", "--color", "never"]
    if mutation:
        command += ["--exact", expected]
    report.run(key, command, timeout=120, kind="rust", expected=expected,
               mutation=mutation, **options)


def check(selected=None, report=None) -> None:
    report = report or Report()
    covered = set()
    with tempfile.TemporaryDirectory(prefix="runtime-negative-") as tmp:
        scratch = Path(tmp)
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copyfile(ROOT / name, scratch / name)
        shutil.copytree(ROOT / "src", scratch / "src")
        (scratch / "tests").mkdir()
        # Copy the inputs up front. A long run must not compile a later
        # version of a test against the original implementation snapshot.
        for suite in SUITES:
            path = Path("tests") / f"{suite}.rs"
            shutil.copyfile(ROOT / path, scratch / path)
        reduce_workspace(scratch, sdk=False)
        for suite, cases in SUITES.items():
            chosen = [case for case in cases if selected is None or runtime_id(case[0]) in selected]
            if not chosen:
                continue
            names = {case[-1] for case in chosen}
            if suite == "extension_contract":
                names.add(JOINT)
            run(report, f"runtime.baseline.{suite}", scratch, suite, sorted(names))
            for label, name, original, incorrect, test in chosen:
                dest = scratch / "src" / name
                source = dest.read_text()
                if source.count(original) != 1:
                    raise SystemExit(f"{label}: update mutation after changing {name}")
                try:
                    dest.write_text(source.replace(original, incorrect))
                    run(report, runtime_id(label), scratch, suite, test, mutation=True)
                finally:
                    dest.write_text(source)
                covered.add(int(label.partition(".")[0]))
                print(f"Rejected runtime mutation: {label}", flush=True)
    if covered != REQUIRED:
        raise SystemExit(f"runtime counterexamples do not match the design requirements: {sorted(covered)}")
    print(f"Checked all {len(covered)} requirements and their joint regression.")


if __name__ == "__main__":
    check()
