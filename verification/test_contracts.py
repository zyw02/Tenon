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
from evidence import Report, Stopped, verdict


def make(mode, *paths):
    return contracts.plan(mode, dict(head="abc", tree="def", base="123", dirty=False,
                                     changes=sorted(paths), fallback=[]))


class Routing(unittest.TestCase):
    def test_first_feedback_never_expands_to_the_merge_plan(self):
        for path in ("README.md", "src/rules.rs", "unknown/new", "verification/contracts.toml"):
            first = make("pr", path)
            self.assertEqual(set(first["required"]), contracts.FAST | {"joint"})
            self.assertEqual(set(first["required"] + first["deferred"]),
                             set(make("merge", path)["required"]))

    def test_representatives_are_compiling_runtime_cases_not_proof_counts(self):
        work = make("merge", "README.md")
        self.assertFalse(work["fallback"])
        self.assertEqual(set(work["representatives"]), set(map(str, range(1, 12))))
        self.assertIn("runtime.baseline.extension_contract", work["required"])
        self.assertIn("runtime.baseline.composability", work["required"])
        self.assertTrue(set(work["representatives"].values()) <= set(work["required"]))
        self.assertNotIn("model.NativeUnload", work["required"])

    def test_unload_must_follow_shared_rule_into_both_proof_roots(self):
        for path in ("native/shared/unload.rs", "native/dylib/src/supervisor.rs"):
            work = make("merge", path)
            self.assertFalse(work["fallback"])
            for key in ("proof.accept-unobservable-native-release", "dylib.proof.skip-owner-join",
                        "model.NativeUnload", "dylib.RustUnload", "dylib.RustUnload.shared",
                        "dylib.RustUnload.unconfirmed-close", "dylib.runtime.trust-dlclose-alone",
                        "dylib.runtime.trust-dlclose-alone.baseline.build", "check", "interop"):
                self.assertIn(key, work["required"])

    def test_all_matching_contracts_are_combined(self):
        work = make("merge", "src/runtime.rs", "sdk/interop/tests/scoped_memory.py")
        self.assertTrue({"activation", "binding", "cleanup", "delivery"} <= work["contracts"].keys())
        self.assertTrue({"model.TaskActivation", "model.StartupWake", "proof.resume-a-stale-future",
                         "runtime.11-poll-a-child-after-the-parent-changed", "check", "interop"}
                        <= set(work["required"]))

    def test_unknown_and_policy_edits_expand_to_the_entire_inventory(self):
        full = set(make("formal")["required"])
        for path in ("src/rules.rs", "new/file", "verification/contracts.toml", "verify",
                     "native/dylib/verification/check.py", "sdk/Cargo.toml", "Cargo.lock"):
            work = make("merge", path, "README.md")
            self.assertTrue(work["fallback"])
            self.assertTrue(full <= set(work["required"]))
        self.assertNotIn("joint", full)  # formal runs the joint test in the runtime baseline
        self.assertIn("runtime.baseline.extension_contract", full)

    def test_model_configs_include_every_negative_search(self):
        for model in contracts.models.MODELS:
            work = make("merge", f"verification/{model}.cfg")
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
                              (b'"TaskActivation"', b'"UnknownModel"'),
                              (b'"resume a stale future"', b'"missing"'),
                              (b'"target_overlay"', b'"not_a_suite"')]:
            with self.assertRaises(ValueError):
                contracts.load_policy(contracts.inventory(), raw.replace(before, after))

    def test_archive_is_unbound_and_never_a_merge_candidate(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            work = contracts.plan("merge", contracts.revision(root, "merge"))
            self.assertTrue(work["fallback"])
            self.assertFalse(work["unselected_formal"])
            with self.assertRaises(Stopped):
                acceptance.execute(root, root, work, Report())

    @unittest.skipUnless(shutil.which("git"), "Git-dependent checkout case")
    def test_git_diff_tracks_both_paths_and_refuses_unmerged_base(self):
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
                rev = contracts.revision(root, "merge", "main")
                self.assertEqual(rev["changes"], ["README.md", "draft", "unknown"])
                self.assertTrue(rev["dirty"])
                (root / "draft").unlink()
                git("switch", "-q", "main")
                (root / "later").touch()
                git("add", ".")
                git("commit", "-qm", "advance main")
                git("switch", "-q", "topic")
                self.assertFalse(contracts.revision(root, "merge", "main")["base"])
                self.assertEqual(contracts.revision(root, "pr", "main")["base"], git("rev-parse", "main~1"))


class Results(unittest.TestCase):
    def test_proof_failure_must_reach_verification(self):
        outcome = "verification results:: 7 verified, 1 errors"
        self.assertEqual(verdict("verus", 1, outcome, None, True), "PASS")
        self.assertEqual(verdict("verus", 1, "compile failed", None, True), "ERROR")
        self.assertEqual(verdict("verus", 0, "verification results:: 0 verified, 0 errors", None, False), "FAIL")
        self.assertEqual(verdict("verus", 1, "error: resource limit exceeded\n"+outcome, None, True), "TIMEOUT")
        self.assertEqual(verdict("verus", 124, outcome, None, True), "TIMEOUT")

    def test_models_require_exact_witness_or_completed_search(self):
        self.assertEqual(verdict("tlc", 12, "Safe is violated", "Live is violated", True), "FAIL")
        self.assertEqual(verdict("tlc", 0, "Safe is violated", "Safe is violated", True), "FAIL")
        self.assertEqual(verdict("tlc", 1, "syntax error", "Safe is violated", True), "ERROR")
        self.assertEqual(verdict("tlc", 0, "Model checking completed. No error has been found.", None, False),
                         "ERROR")

    def test_named_rust_baseline_and_mutation_must_both_run(self):
        failed = "test one ... FAILED\ntest result: FAILED. 0 passed; 1 failed;"
        self.assertEqual(verdict("rust", 101, failed, "one", True), "PASS")
        self.assertEqual(verdict("rust", 101, failed, "two", True), "FAIL")
        self.assertEqual(verdict("rust", 101, "compile failure", "one", True), "ERROR")
        self.assertEqual(verdict("rust", 0, "test result: ok. 0 passed; 0 failed;", ["one"], False), "ERROR")
        self.assertEqual(verdict("rust", 0, "test result: ok. 1 passed; 0 failed;", ["one"], False), "ERROR")

    def test_z3_premises_and_unknown(self):
        expected = ["bound", "sat", "unsat"]
        self.assertEqual(verdict("z3", 0, "bound\nunsat\nunsat", expected, False), "FAIL")
        self.assertEqual(verdict("z3", 0, "bound\nunknown", expected, False), "ERROR")
        self.assertEqual(verdict("z3", 0, "timeout", expected, False), "TIMEOUT")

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
        self.assertEqual(report.finish(make("pr"), "PASS"), "ERROR")


if __name__ == "__main__":
    unittest.main()
