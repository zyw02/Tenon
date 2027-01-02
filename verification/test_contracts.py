"""Regression tests for routing, witness checks and incomplete executions."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import acceptance
import contracts
from evidence import Report, Stopped, coverage, rebuilt_test, verdict


def make(mode, *paths):
    return contracts.plan(mode, dict(head="abc", tree="def", base="123", dirty=False,
                                     changes=sorted(paths), fallback=[]))


class Routing(unittest.TestCase):
    def test_quick_does_not_run_models_or_mutations(self):
        for path in ("README.md", "src/rules.rs", "unknown/new", "verification/contracts.toml"):
            first = make("quick", path)
            self.assertEqual(set(first["required"]), contracts.FAST | {"joint"})
            self.assertEqual(len(first["required"]), 16)
            self.assertNotIn("tlc.java", first["required"])

    def test_representatives_are_compiling_runtime_cases_not_proof_counts(self):
        work = make("affected", "README.md")
        self.assertFalse(work["fallback"])
        self.assertEqual(set(work["representatives"]), set(map(str, range(1, 12))))
        self.assertIn("runtime.baseline.extension_contract", work["required"])
        self.assertIn("runtime.baseline.composability", work["required"])
        self.assertTrue(set(work["representatives"].values()) <= set(work["required"]))
        self.assertNotIn("model.NativeUnload", work["required"])

    def test_only_formal_checks_run_and_the_joint_suite_runs_once(self):
        inventory = set(contracts.inventory())
        for path in ("README.md", "tests/runtime.rs", "host/src/main.rs", "verify"):
            for mode in ("quick", "affected", "formal"):
                checks = set(make(mode, path)["required"])
                self.assertEqual(int("joint" in checks)
                                 + int("runtime.baseline.extension_contract" in checks), 1)
                self.assertFalse({"workspace", "assembly", "check", "interop"} & checks)
                self.assertLessEqual(checks - {"joint"}, inventory)
        self.assertEqual(set(make("affected", "verify")["required"]), inventory)

    def test_unload_must_follow_shared_rule_into_both_proof_roots(self):
        for path in ("native/shared/unload.rs", "native/dylib/src/supervisor.rs"):
            work = make("affected", path)
            self.assertFalse(work["fallback"])
            for key in ("proof.accept-unobservable-native-release", "dylib.proof.skip-owner-join",
                        "model.NativeUnload", "dylib.RustUnload", "dylib.RustUnload.shared",
                        "dylib.RustUnload.unconfirmed-close", "dylib.runtime.trust-dlclose-alone",
                        "dylib.runtime.trust-dlclose-alone.baseline.build"):
                self.assertIn(key, work["required"])

    def test_window_extractions_keep_feedback_and_handoff_checks(self):
        expected = {"model.AsyncAdmission", "model.CreditHandoff",
                    "proof.exceed-one-feedback-round",
                    "runtime.9-charge-a-successful-timed-handoff-as-cancellation"}
        root = HERE.parent / "src/scheduling/service"
        for path in [root / "window.rs", *sorted((root / "window").glob("*.rs"))]:
            with self.subTest(module=path.name):
                work = make("affected", path.relative_to(HERE.parent).as_posix())
                self.assertFalse(work["fallback"])
                self.assertTrue(expected <= set(work["required"]))

    def test_all_matching_contracts_are_combined(self):
        work = make("affected", "src/runtime.rs", "sdk/interop/tests/scoped_memory.py")
        self.assertTrue({"activation", "binding", "cleanup", "delivery"} <= work["contracts"].keys())
        self.assertTrue({"model.TaskActivation", "model.StartupWake", "proof.resume-a-stale-future",
                         "runtime.11-poll-a-child-after-the-parent-changed"}
                        <= set(work["required"]))

    def test_runtime_extractions_preserve_lifecycle_coverage(self):
        expected = {"activation", "binding", "cleanup", "scheduling", "host_retirement"}
        root = HERE.parent / "src"
        for path in [root / "runtime.rs", *sorted((root / "runtime").rglob("*.rs"))]:
            with self.subTest(module=path.name):
                work = make("affected", path.relative_to(root.parent).as_posix())
                self.assertFalse(work["fallback"])
                self.assertLessEqual(expected, work["contracts"].keys())

    def test_no_path_can_orphan_a_declared_case(self):
        policy = contracts.load_policy(contracts.inventory(), contracts.POLICY.read_bytes())
        # Exercise every domain together, without invoking the unknown-path fallback.
        paths = [area["paths"][0].replace("*", "file") for area in policy["contract"].values()]
        work = make("affected", *paths)
        self.assertFalse(work["fallback"])
        self.assertFalse(work["unselected_formal"])
        for key, deps in contracts.inventory().items():
            self.assertLessEqual(deps, set(work["required"]), key)

    def test_documentation_needs_no_tlc_but_a_model_edit_does(self):
        docs = make("affected", "README.md")
        self.assertNotIn("tlc.java", docs["required"])
        self.assertIn("tlc.java", make("affected", "verification/NativeUnload.tla")["required"])
        self.assertNotIn("tlc.java", make("quick", "verification/NativeUnload.tla")["required"])

    def test_history_and_integration_scripts_do_not_weaken_spec_changes(self):
        checklist = make("affected", "docs/composability-status.md")
        self.assertFalse(checklist["fallback"])
        for suite in ("extension_contract", "composability"):
            for label, *_ in contracts.runtime.SUITES[suite]:
                self.assertIn(contracts.runtime.runtime_id(label), checklist["required"])
        listener = make("affected", "native/dylib/verification/late_listener.py")
        self.assertFalse(listener["fallback"])
        self.assertTrue({"dylib.EventSwitch", "dylib.RustUnload"} <= set(listener["required"]))
        for path in ("docs/reliability.md", "docs/architecture.md", "native/dylib/verification/new.py"):
            self.assertFalse(make("affected", path)["unselected_formal"])
        edits = make("affected", "verification/extensions.rs")
        self.assertTrue({"activation", "binding", "cleanup"} <= edits["contracts"].keys())
        self.assertTrue({"model.TaskActivation", "model.StartupWake", "proof.resume-a-stale-future"}
                        <= set(edits["required"]))

    def test_physical_test_and_mutation_sites_override_domain_boundaries(self):
        for suite, cases in contracts.runtime.SUITES.items():
            tested = make("affected", f"tests/{suite}.rs")
            for label, path, *_ in cases:
                key = contracts.runtime.runtime_id(label)
                self.assertIn(key, tested["direct"])
                self.assertIn(key, make("affected", "src/" + path)["direct"])

    def test_unknown_and_policy_edits_expand_to_the_entire_inventory(self):
        full = set(make("formal")["required"])
        for path in ("src/rules.rs", "new/file", "verification/contracts.toml", "verify",
                     "native/dylib/verification/check.py", "sdk/Cargo.toml", "Cargo.lock"):
            work = make("affected", path, "README.md")
            self.assertTrue(work["fallback"])
            self.assertTrue(full <= set(work["required"]))
        self.assertNotIn("joint", full)  # formal runs the joint test in the runtime baseline
        self.assertIn("runtime.baseline.extension_contract", full)

    def test_model_configs_include_every_negative_search(self):
        for model in contracts.models.MODELS:
            work = make("affected", f"verification/{model}.cfg")
            self.assertFalse(work["fallback"])
            self.assertIn("model." + model, work["required"])
            for case in contracts.models.CASES:
                if case[0] == model:
                    self.assertIn(contracts.models.model_id(*case), work["required"])

    def test_ids_are_not_list_offsets_and_collisions_fail(self):
        before = contracts.inventory()
        cases = contracts.models.CASES
        with patch.object(contracts.models, "CASES", list(reversed(cases))):
            self.assertEqual(before, contracts.inventory())
        with patch.object(contracts.models, "CASES", cases + cases[:1]):
            with self.assertRaisesRegex(ValueError, "duplicate"):
                contracts.inventory()

    def test_bad_manifest_is_not_an_empty_success(self):
        raw = contracts.POLICY.read_bytes()
        for before, after in [(b"1. ignore a running collector", b"1. missing"),
                              (b"1. ignore a running collector", b"1. ignore-a-running-collector"),
                              (b'"skip task drain", ', b''),
                              (b'"TaskActivation"', b'"UnknownModel"'),
                              (b'"resume a stale future"', b'"missing"'),
                              (b'"target_overlay"', b'"not_a_suite"')]:
            with self.assertRaises(ValueError):
                contracts.load_policy(contracts.inventory(), raw.replace(before, after))

    def test_archive_has_no_diff_for_affected_selection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            work = contracts.plan("affected", contracts.revision(root, "affected"))
            self.assertTrue(work["fallback"])
            self.assertFalse(work["unselected_formal"])
            with self.assertRaises(Stopped):
                acceptance.execute(root, work, Report())

    @unittest.skipUnless(shutil.which("git"), "Git-dependent checkout case")
    def test_local_diff_tracks_renames_staged_and_unstaged_edits(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
            env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
            with patch.dict(os.environ, env, clear=True):
                def git(*args):
                    return subprocess.check_output(["git", "-c", "user.email=test@example.invalid",
                                                    "-c", "user.name=Test", *args], cwd=root).decode().strip()
                git("init", "-q", "--template=", "-b", "main")
                (root / "unknown").write_text("name")
                git("add", ".")
                git("commit", "-qm", "base")
                git("switch", "-qc", "topic")
                git("mv", "unknown", "README.md")
                git("commit", "-qm", "rename")
                (root / "draft").touch()
                rev = contracts.revision(root, "affected", "main")
                self.assertEqual(rev["changes"], ["README.md", "draft", "unknown"])
                self.assertTrue(rev["dirty"])
                self.assertIsNone(rev["base"])
                self.assertIsNone(rev["tree"])
                self.assertTrue(rev["fallback"])
                (root / "draft").unlink()
                clean = contracts.revision(root, "affected")
                self.assertEqual(clean["base"], git("rev-parse", "HEAD"))
                self.assertFalse(clean["changes"])
                self.assertEqual(clean["tree"], git("rev-parse", "HEAD^{tree}"))
                self.assertIsNone(contracts.revision(root, "affected", "unknown")["base"])
                (root / "README.md").write_text("second")
                first = contracts.revision(root, "affected")
                self.assertEqual(first["changes"], ["README.md"])
                self.assertTrue(first["dirty"])
                with tempfile.TemporaryDirectory() as copy:
                    file = Path(copy) / "README.md"
                    file.write_text("second")
                    self.assertEqual(first, contracts.revision(root, "affected", snapshot=copy))
                    file.write_text("different")
                    mismatch = contracts.revision(root, "affected", snapshot=copy)
                    self.assertEqual(first["changes"], mismatch["changes"])
                    self.assertNotEqual(first["diff_sha256"], mismatch["diff_sha256"])
                git("add", "README.md")
                self.assertEqual(contracts.revision(root, "affected"), first)
                (root / "README.md").write_text("third")
                self.assertNotEqual(contracts.revision(root, "affected")["diff_sha256"], first["diff_sha256"])
                git("add", "README.md")
                git("commit", "-qm", "edit")
                previous = contracts.revision(root, "affected", "HEAD^")
                self.assertEqual(previous["changes"], ["README.md"])
                self.assertFalse(previous["dirty"])


class Results(unittest.TestCase):
    def test_incremental_build_needs_this_crate_and_a_new_test_executable(self):
        root = Path("/crate")
        lib = dict(reason="compiler-artifact", manifest_path="/crate/Cargo.toml", fresh=False,
                   target={"src_path": "/crate/src/lib.rs"}, profile={"test": False})
        test = dict(lib, target={"src_path": "/crate/tests/service.rs"},
                    executable="/target/service", profile={"test": True})
        done = dict(reason="build-finished", success=True)

        def observed(*events):
            return rebuilt_test("\n".join(map(json.dumps, events)), root)

        self.assertTrue(observed(lib, test, done))
        self.assertTrue(observed(dict(test, target=lib["target"]), done))  # --lib
        self.assertFalse(observed(lib, test))
        self.assertFalse(observed(lib, test, dict(done, success=False)))
        self.assertFalse(observed(lib, done, test))
        for missing in (dict(fresh=True), dict(manifest_path="/peer/Cargo.toml"), dict(fresh=None)):
            self.assertFalse(observed(dict(lib, **missing), test, done))
            self.assertFalse(observed(lib, dict(test, **missing), done))
        self.assertFalse(rebuilt_test("{truncated", root))

    def test_failed_test_without_a_rebuild_is_incomplete(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = Report(Path(tmp))
            failed = "test one ... FAILED\ntest result: FAILED. 0 passed; 1 failed;"
            with self.assertRaises(Stopped) as raised, patch("sys.stdout"):
                report.run("runtime.example", [sys.executable, "-I", "-c",
                           f"print({failed!r}); raise SystemExit(101)"], kind="rust", mutation=True,
                           cwd=Path(tmp), rebuild=True, expected="one")
            self.assertEqual(raised.exception.status, "ERROR")
            self.assertFalse(report.rows["runtime.example"]["rebuilt"])
            report.finish(make("formal"), "ERROR")
            self.assertEqual(json.loads((Path(tmp) / "summary.json").read_text())["detected"], 0)

    def test_proof_failure_must_reach_verification(self):
        outcome = "verification results:: 7 verified, 1 errors"
        self.assertEqual(verdict("verus", 1, outcome, None, True), "PASS")
        self.assertEqual(verdict("verus", 1, "compile failed", None, True), "ERROR")
        self.assertEqual(verdict("verus", 0, "verification results:: 0 verified, 0 errors", None, False), "FAIL")
        self.assertEqual(verdict("verus", 1, "error: resource limit exceeded\n"+outcome, None, True), "TIMEOUT")
        self.assertEqual(verdict("verus", 124, outcome, None, True), "TIMEOUT")

    def test_models_require_exact_witness_or_completed_search(self):
        witness = "Error: Invariant Unsafe is violated.\nState 2: Safe is violated"
        self.assertEqual(verdict("tlc", 12, witness, "Unsafe is violated", True), "PASS")
        self.assertEqual(verdict("tlc", 12, witness, "Safe is violated", True), "FAIL")
        self.assertEqual(verdict("tlc", 12, witness, "safe is violated", True), "FAIL")
        self.assertEqual(verdict("tlc", 1, witness, "Unsafe is violated", True), "ERROR")
        self.assertEqual(verdict("tlc", 13, "Error: Temporal properties were violated.",
                                 "Temporal properties were violated", True), "PASS")
        initial = "Error: Invariant Serial is violated by the initial state:\n/\\ width = 4"
        self.assertEqual(verdict("tlc", 12, initial, "Serial is violated", True), "PASS")
        self.assertEqual(verdict("tlc", 12, initial, "DefaultWidth is violated", True), "FAIL")
        done = ("Model checking completed. No error has been found.\n"
                "22 states generated, 9 distinct states found, 0 states left on queue.")
        self.assertEqual(verdict("tlc", 0, done, "Unsafe is violated", True), "FAIL")
        self.assertEqual(verdict("tlc", 0, done, None, False), "PASS")
        self.assertEqual(verdict("tlc", 0, done.replace("0 states left", "1 states left"),
                                 "Unsafe is violated", True), "ERROR")
        self.assertEqual(verdict("tlc", 1, "syntax error", "Safe is violated", True), "ERROR")
        self.assertEqual(verdict("tlc", 0, "Model checking completed. No error has been found.", None, False),
                         "ERROR")

    def test_named_rust_baseline_and_mutation_must_both_run(self):
        failed = "test one ... FAILED\ntest result: FAILED. 0 passed; 1 failed;"
        self.assertEqual(verdict("rust", 101, failed, "one", True), "PASS")
        self.assertEqual(verdict("rust", 101, failed, "two", True), "FAIL")
        self.assertEqual(verdict("rust", 101, "compile failure", "one", True), "ERROR")
        self.assertEqual(verdict("rust", 0, "test result: ok. 0 passed; 0 failed;", "one", True), "ERROR")
        survived = "test one ... ok\ntest result: ok. 1 passed; 0 failed;"
        self.assertEqual(verdict("rust", 0, survived, "one", True), "FAIL")
        self.assertEqual(verdict("rust", 0, "test result: ok. 0 passed; 0 failed;", ["one"], False), "ERROR")
        self.assertEqual(verdict("rust", 0, "test result: ok. 1 passed; 0 failed;", ["one"], False), "ERROR")

    def test_z3_premises_and_unknown(self):
        expected = ["bound", "sat", "unsat"]
        self.assertEqual(verdict("z3", 0, "bound\nunsat\nunsat", expected, False), "FAIL")
        self.assertEqual(verdict("z3", 0, "bound\nunknown", expected, False), "ERROR")
        self.assertEqual(verdict("z3", 0, "timeout", expected, False), "TIMEOUT")

    def test_build_errors_and_conflicting_solver_streams_are_incomplete(self):
        self.assertEqual(verdict("success", 101, "error: could not compile kernel", None, False), "ERROR")
        self.assertEqual(verdict("build", 101, "test a ... FAILED", None, False), "ERROR")
        with self.assertRaises(Stopped) as raised, patch("sys.stdout"):
            Report().run("z3", [sys.executable, "-I", "-c",
                               "import sys; print('unsat'); print('warning', file=sys.stderr)"],
                         kind="z3", expected=["unsat"])
        self.assertEqual(raised.exception.status, "ERROR")

    def test_coverage_never_adds_mutant_proofs_to_positive_obligations(self):
        results = coverage([
            dict(status="PASS", phase="baseline", id="kernel.proof", kind="verus", verified=2),
            dict(status="PASS", phase="mutation", id="proof.edit", kind="verus", verified=1),
            dict(status="PASS", phase="baseline", id="dylib.EventSwitch", kind="tlc"),
            dict(status="TIMEOUT", phase="mutation", id="dylib.EventSwitch.edit", kind="tlc"),
            dict(status="PASS", phase="mutation-build", id="dylib.runtime.edit.build", kind="build"),
        ])
        self.assertEqual(results["kernel"], {"verified": 2, "verus_detections": 1})
        self.assertEqual(results["dylib"], {"model_runs": 1})

    def test_interruption_stops_child_and_leaves_no_detection(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = Report(Path(tmp))
            with self.assertRaises(KeyboardInterrupt):
                report.run("cancel", [sys.executable, "-I", "-c",
                           "import os,signal; os.kill(os.getppid(), signal.SIGINT); signal.pause()"],
                           kind="verus", mutation=True, timeout=5)
            self.assertEqual(report.rows["cancel"]["status"], "CANCELLED")
            self.assertEqual(report.finish(make("formal"), "CANCELLED"), "CANCELLED")
            summary = json.loads((Path(tmp) / "summary.json").read_text())
            self.assertEqual(summary["detected"], 0)
            self.assertTrue(summary["not_run"])

    def test_timeout_has_command_phase_and_limit_but_no_detection(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = Report(Path(tmp))
            for phase in ["baseline", "mutation"]:
                with self.assertRaises(Stopped) as raised:
                    report.run(phase, [sys.executable, "-I", "-c", "import signal; signal.pause()"],
                               mutation=phase == "mutation", timeout=0.08, kind="verus")
                self.assertEqual(raised.exception.status, "TIMEOUT")
            report.finish(make("formal"), "TIMEOUT")
            summary = json.loads((Path(tmp) / "summary.json").read_text())
            self.assertEqual(summary["detected"], 0)
            self.assertEqual([row["phase"] for row in summary["timeouts"]], ["baseline", "mutation"])
            for row in summary["timeouts"]:
                self.assertIn("signal.pause()", row["command"])
                self.assertEqual(row["limit_s"], 0.08)

    def test_missing_or_duplicate_result_cannot_pass(self):
        report = Report()
        report.run("joint", [sys.executable, "-I", "-c", "pass"])
        with self.assertRaises(Stopped):
            report.run("joint", ["not-called"])
        self.assertEqual(report.finish(make("quick"), "PASS"), "ERROR")


if __name__ == "__main__":
    unittest.main()
