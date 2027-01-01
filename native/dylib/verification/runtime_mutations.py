"""Run only safe negative experiments in a private copy of the host.
Never deliberately jump into an unmapped image or provoke a memory fault.
"""
import os
from pathlib import Path
import shutil
import sys
from tempfile import TemporaryDirectory

LAB = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(LAB.parents[1] / "verification"))
from evidence import Report, slug

CASES = [
    ("drop the admission requirement from static service metadata", "services/metadata.rs",
     "shape.affinity.insert(method.into());", "let _ = method;",
     "preflight", "direct_rustc_keeps_unused_contracts_with_linker_gc"),
    ("reject an admitted call while the previous command drains", "host.rs",
     "Ok(Some((cmd, lane.root.counts.room())))",
     'Err("plugin owner busy".into())',
     "shared_lib", "host::tests::a_full_owner_handoff_waits_for_room_and_skips_cancelled_senders"),
    ("skip rollback of a rejected asynchronous initializer", "owner.rs",
     "if let Err(error) = result {\n            ctx.rollback().await;",
     "if let Err(error) = result {",
     "services", "async_image_transfers_effects_once_and_preserves_rollback_order"),
    ("permit a TLS image on the shared runtime", "gate.rs",
     "    !shared || (!tls && !callbacks)\n}", "    !shared || !callbacks\n}",
     "shared", "shared_tls_job_and_missing_runtime_are_rejected_before_activation"),
    ("drop a pending call without waking the shared actor", "owner.rs",
     "if !self.flag.swap(true, Ordering::AcqRel) {", "if self.flag.swap(true, Ordering::AcqRel) {",
     "shared", "one_lane_yields_and_dropped_waiter_cancels_a_never_ready_plugin"),
    ("skip artifact hash", "image.rs",
     "if sha.finish().as_ref() != sha256 {", "if false && sha.finish().as_ref() != sha256 {",
     "preflight", "refuses_sticky_images_wrong_sdk_and_replaced_bytes_before_execution"),
    ("activate a rejected candidate", "owner.rs",
     "return ctx.drain();",
     "ctx.activate(crate::host::Activation::start(std::time::Duration::from_secs(5))?)?;\n"
     "            return ctx.drain();",
     "lifecycle", "failed_preparation_destroys_candidate_and_leaves_old_tool_live"),
    ("start an expired job after the owner resumes", "owner.rs",
     "activation.check()?;", "let _ = activation;",
     "lib", "host::tests::an_expired_activation_cannot_start_a_job_after_the_owner_resumes"),
    ("give back a service permit before an owner poll exits", "services.rs",
     "execution: ctx.hold_execution(),", "execution: None,",
     "services", "an_expired_owner_poll_keeps_its_service_permit_until_actual_exit"),
    ("enter a late owner poll before caller cancellation", "owner.rs",
     "if deadline.is_some_and(|at| std::time::Instant::now() >= at) {",
     "if false && deadline.is_some_and(|at| std::time::Instant::now() >= at) {",
     "services", "an_expired_owner_poll_keeps_its_service_permit_until_actual_exit"),
    ("accept a missing hook declaration", "lib.rs",
     "if after != declared.hooks {", "if false && after != declared.hooks {",
     "preflight", "rejected_hook_declaration_never_activates_background_work"),
    ("stop before draining jobs", "owner.rs",
     "let jobs = ctx.drain();\n    let stopped = plugin.value.stop();",
     "let stopped = plugin.value.stop();\n    let jobs = ctx.drain();",
     "lifecycle", "old_future_and_post_hook_keep_the_same_revision"),
    ("forget a job error", "owner.rs",
     "Ok(Err(e)) => result = Err(e),", "Ok(Err(_)) => (),",
     "failures", "stop_error_or_job_failure_never_releases_code_or_budget"),
    ("trust dlclose alone", "image.rs",
     "if native_rules::released(ok, evidence.as_ref().ok().copied()) {", "if ok {",
     "failures", "real_arc_and_loader_reference_outlive_withdrawal_without_false_success"),
    ("forget quarantine on retry", "host.rs",
     "State::Quarantined(why) => return Err(why.clone()),", "State::Quarantined(_) => return Ok(()),",
     "lib", "host::tests::a_live_code_lease_blocks_close_even_after_a_clean_join"),
    ("admit an incorrect Hook phase", "events.rs",
     "Direction::Hook => shape.phase.as_deref() != *phase,",
     "Direction::Hook => false,",
     "events", "unapproved_modes_versions_signatures_and_hook_phases_fail_before_loading"),
    ("admit a conflicting incremental Hook phase", "events/incremental.rs",
     "previous if *previous == phase => (),",
     "_ if allow_new => (),\n                    previous if *previous == phase => (),",
     "incremental_events", "rejected_declarations_cannot_pin_a_topic_or_hook_phase"),
    ("forget to attach a Hook", "services/scopes.rs",
     "Action::Listen(reg) => self.bind(&mut view, reg)?,", "Action::Listen(_) => (),",
     "events", "a_denied_or_repeated_next_does_not_repeat_the_operation"),
    ("initialize a scoped candidate twice", "services.rs",
     "return Ok(target(image, Some(candidate)));", "return Ok(target(image, None));",
     "services", "first_local_effect_runs_once_and_unpublished_images_roll_back"),
    ("discard a failed local cleanup", "owner.rs",
     "if let Some(reason) = self.cleanup.get() {",
     "if let Some(reason) = self.cleanup.get().filter(|_| false) {",
     "services", "an_unsuccessful_undo_blocks_unloading_even_if_setup_was_rejected"),
    ("forget the outstanding Hook count", "owner.rs",
     "if hook { Kind::Hook } else { Kind::Future }", "if hook { Kind::Call } else { Kind::Future }",
     "events", "switching_a_mixed_plugin_keeps_the_old_hook_pinned_until_next_finishes"),
]

def runtime_id(label):
    return "dylib.runtime." + slug(label)


def run(report, key, path, suite, name, mutation):
    choice = ["--lib"] if suite in ("lib", "shared_lib") else ["--test",suite]
    if suite in ("shared", "shared_lib"):
        choice = ["--features", "shared-runtime", *choice]
    elif (suite in ("events", "incremental_events", "services")
          or name == "direct_rustc_keeps_unused_contracts_with_linker_gc"):
        choice = ["--features", "services", *choice]
    # Cold compilation is separate from the actual test deadline. A compiler
    # failure must never count as detecting a behavioral counterexample.
    args = ["cargo", "test", "--offline", "--locked", *choice]
    options = dict(cwd=path, env={**os.environ, "CARGO_TARGET_DIR": str(path / "target"),
                                  "CARGO_INCREMENTAL": "1", "CARGO_PROFILE_TEST_DEBUG": "0"})
    report.run(key + ".build", [*args, "--no-run", "--message-format=json"], timeout=600,
               kind="build", rebuild=True,
               phase="mutation-build" if mutation else "baseline-build", **options)
    report.run(key, [*args, "--", "--exact", name, "--test-threads=1", "--color", "never"],
               timeout=120, kind="rust", expected=name if mutation else [name],
               mutation=mutation, **options)


def check(selected=None, report=None):
    report = report or Report()
    count = 0
    # Peer directory preserves the exact same kernel and native guard imports.
    with TemporaryDirectory(dir=LAB.parent,prefix=".rust-negative-") as td:
        lab=Path(td)
        for item in ("Cargo.lock","Cargo.toml"):
            shutil.copyfile(LAB/item,lab/item)
        for item in ("src","sdk","tests",".cargo"):
            shutil.copytree(LAB/item,lab/item,ignore=shutil.ignore_patterns("target"))
        for label, filename, before, after, suite, name in CASES:
            key = runtime_id(label)
            if selected is not None and key not in selected:
                continue
            path = lab / "src" / filename
            body = path.read_text()
            if body.count(before) != 1:
                raise SystemExit(f"invalid edit location {label}")
            run(report, key + ".baseline", lab, suite, name, False)
            try:
                path.write_text(body.replace(before, after))
                run(report, key, lab, suite, name, True)
            finally:
                path.write_text(body)
            count += 1
            print(f"rejected {label}", flush=True)
    print(f"{count} runtime mutations rejected.")


if __name__ == "__main__":
    check()
