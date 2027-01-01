"""Offline tests for web_workloads (stdlib unittest; PyYAML optional)."""

from __future__ import annotations

import inspect
import copy
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))

import web_workloads  # noqa: E402
from web_workloads import COMPONENTS, prepare  # noqa: E402

try:
    import yaml  # type: ignore
except ImportError:  # pragma: no cover - exercised on hosts without PyYAML
    yaml = None

REPO_ROOT = Path(__file__).resolve().parents[2]
ADAPTER_ROOT = REPO_ROOT / "adapter"
DSH_ADAPTER_ROOT = ADAPTER_ROOT / "ecosystems" / "dsh"
DEFAULT_DSH_ROOT = (
    Path(os.environ["AIOS_DSH_ROOT"])
    if os.environ.get("AIOS_DSH_ROOT")
    else REPO_ROOT.parent / "dsh-releases" / "0.3.0-rc.4"
)
FETCH_URL = "http://127.0.0.1:18080/ok"

EXPECTED_COMPONENT_ORDER = [
    "tool-fs",
    "persistent-bash",
    "tool-schedule",
    "web-fetch-http",
    "tool-todo",
    "tool-registry-native",
    "skill-filesystem",
    "tool-present",
    "tool-ask-user",
    "tool-skill",
]

EXPECTED_REAL_FINAL = {
    "tool-fs": "AIOS_WEB_REAL_READ_DONE",
    "persistent-bash": "AIOS_MANUAL_BASH_FIRST_OK_20261227",
    "tool-schedule": "AIOS_MANUAL_WEB_SCHEDULE_DONE_20261227",
    "web-fetch-http": "AIOS_WEB_REAL_FETCH_DONE",
    "tool-todo": "AIOS_WEB_REAL_TODO_DONE",
    "tool-registry-native": "AIOS_WEB_REAL_TOOL_ROOT_READ_DONE",
    "skill-filesystem": "AIOS_WEB_REAL_SKILL_DONE",
    "tool-present": "AIOS_WEB_REAL_PRESENT_DONE",
    "tool-ask-user": "AIOS_WEB_REAL_ASK_USER_DONE",
    "tool-skill": "AIOS_WEB_REAL_SKILL_LOADER_DONE",
}


def _make_yaml_loader():
    if yaml is None:
        return None

    class Loader(yaml.SafeLoader):
        pass

    def construct_js(loader, suffix, node):
        if isinstance(node, yaml.ScalarNode):
            return loader.construct_scalar(node)
        return suffix

    Loader.add_multi_constructor("tag:yaml.org,2002:js", construct_js)
    Loader.add_multi_constructor("!", construct_js)
    return Loader


YAML_LOADER = _make_yaml_loader()


def load_overlay(text: str) -> list[dict[str, Any]] | None:
    if YAML_LOADER is None:
        return None
    parsed = yaml.load(text, Loader=YAML_LOADER)
    if not isinstance(parsed, list):
        raise AssertionError(f"overlay must be a YAML list, got {type(parsed)!r}")
    return parsed


def top_rows(doc: list[dict[str, Any]], row_id: str) -> list[dict[str, Any]]:
    return [
        item
        for item in doc
        if isinstance(item, dict) and item.get("id") == row_id
    ]


def inserted_rows(doc: list[dict[str, Any]]) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for item in doc:
        if isinstance(item, dict) and isinstance(item.get("insert"), list):
            rows.extend(item["insert"])
    return rows


def all_nested_ids(value: Any) -> set[str]:
    found: set[str] = set()
    if isinstance(value, dict):
        if isinstance(value.get("id"), str):
            found.add(value["id"])
        for child in value.values():
            found.update(all_nested_ids(child))
    elif isinstance(value, list):
        for child in value:
            found.update(all_nested_ids(child))
    return found


def preset_plugin_ids(doc: list[dict[str, Any]], preset_name: str) -> set[str] | None:
    matches = top_rows(doc, f"preset-{preset_name}")
    if not matches:
        return None
    assert len(matches) == 1
    plugins = matches[0]["config"]["plugins"]
    return all_nested_ids(plugins)


class GeneratorContractTests(unittest.TestCase):
    def test_public_constants_and_signature(self) -> None:
        self.assertEqual(COMPONENTS, EXPECTED_COMPONENT_ORDER)
        self.assertIsInstance(COMPONENTS, list)
        signature = inspect.signature(prepare)
        params = list(signature.parameters.values())
        self.assertEqual(
            [p.name for p in params],
            [
                "component",
                "mode",
                "architecture",
                "run_dir",
                "dsh_root",
                "adapter_root",
                "fetch_url",
                "warmup_count",
                "iteration_count",
            ],
        )
        self.assertEqual(signature.parameters["warmup_count"].default, 1)
        self.assertEqual(signature.parameters["iteration_count"].default, 3)
        self.assertEqual(params[7].kind, inspect.Parameter.POSITIONAL_OR_KEYWORD)

    def test_invalid_arguments_fail_before_creating_run_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            bad_calls = [
                ("bad", "real", "native", FETCH_URL, 1, 3),
                ("tool-fs", "live", "native", FETCH_URL, 1, 3),
                ("tool-fs", "real", "cluster", FETCH_URL, 1, 3),
                ("tool-fs", "real", "native", "", 1, 3),
                ("tool-fs", "real", "native", FETCH_URL, -1, 3),
                ("tool-fs", "real", "native", FETCH_URL, True, 3),
            ]
            for index, (comp, mode, arch, url, warm, iters) in enumerate(bad_calls):
                run_dir = base / f"bad-{index}"
                with self.assertRaises(ValueError):
                    prepare(
                        comp,
                        mode,
                        arch,
                        run_dir,
                        DEFAULT_DSH_ROOT,
                        ADAPTER_ROOT,
                        url,
                        warmup_count=warm,
                        iteration_count=iters,
                    )
                self.assertFalse(run_dir.exists())


@unittest.skipIf(
    not (DEFAULT_DSH_ROOT / "node_modules/@deepseek-ai/dsh-web-app/presets/standard.patch.yml").is_file(),
    f"pinned DSH presets not found under {DEFAULT_DSH_ROOT}",
)
class PrepareMatrixTests(unittest.TestCase):
    def assert_driver_valid_turn(self, turn: dict[str, Any]) -> None:
        self.assertIsInstance(turn, dict)
        for field in ("text", "provider", "model"):
            self.assertIsInstance(turn.get(field), str)
            self.assertTrue(turn[field])
        if "reasoningEffort" in turn:
            self.assertIsInstance(turn["reasoningEffort"], str)
            self.assertTrue(turn["reasoningEffort"])
        if "maxTokens" in turn:
            self.assertIs(type(turn["maxTokens"]), int)
            self.assertGreater(turn["maxTokens"], 0)
        if "questionAnswerer" in turn:
            qa = turn["questionAnswerer"]
            self.assertIsInstance(qa, dict)
            self.assertEqual(qa["mode"], "answer")
            self.assertEqual(set(qa), {"mode"})

    def assert_scenario(
        self, info: dict[str, Any], scenario: dict[str, Any], work: Path
    ) -> None:
        component = info["component"]
        mode = info["mode"]
        self.assertEqual(set(scenario), {"cwd", "preset", "warmup", "iterations"})
        self.assertEqual(scenario["cwd"], str(work))
        self.assertTrue(os.path.isabs(scenario["cwd"]))
        expected_preset = "minimal" if component == "persistent-bash" else "standard"
        self.assertEqual(scenario["preset"], expected_preset)
        self.assertEqual(len(scenario["warmup"]), info["warmup_count"])
        self.assertEqual(len(scenario["iterations"]), info["iteration_count"])

        jobs = scenario["warmup"] + scenario["iterations"]
        ids = [job["id"] for job in jobs]
        self.assertEqual(len(ids), len(set(ids)), "job ids must be fresh/unique")
        for job in jobs:
            self.assertEqual(set(job), {"id", "turns"})
            self.assertIsInstance(job["id"], str) and self.assertTrue(job["id"])
            self.assertIsInstance(job["turns"], list)
            if mode == "real":
                expected_turns = 2 if component == "persistent-bash" else 1
            else:
                expected_turns = 1
            self.assertEqual(len(job["turns"]), expected_turns)
            self.assertEqual(expected_turns, info["expected_turns_per_job"])
            for turn in job["turns"]:
                self.assert_driver_valid_turn(turn)
                if mode == "real":
                    self.assertEqual(turn["provider"], "deepseek-official")
                    self.assertEqual(turn["model"], "deepseek-flash")
                    self.assertEqual(turn["reasoningEffort"], "off")
                    self.assertEqual(turn["maxTokens"], 512)
                else:
                    self.assertEqual(turn["provider"], "mock")
                    self.assertEqual(turn["model"], "scripted-benchmark")
                    self.assertIn(info["mock_token"], turn["text"])
                if component == "tool-ask-user":
                    self.assertEqual(turn["questionAnswerer"], {"mode": "answer"})
                if component in ("skill-filesystem", "tool-skill") and mode == "real":
                    self.assertIn("alpha-skill", turn["text"])
                    self.assertIn("skill tool", turn["text"])

            if mode == "real":
                if component == "persistent-bash":
                    self.assertIn("export AIOS_BASH_MANUAL_STATE=", job["turns"][0]["text"])
                    self.assertIn("cd /tmp", job["turns"][0]["text"])
                    self.assertIn('"$PWD" "$AIOS_BASH_MANUAL_STATE"', job["turns"][1]["text"])
                elif component == "tool-schedule":
                    text = job["turns"][0]["text"]
                    self.assertIn(
                        "DTSTART:20991231T000000Z\nRRULE:FREQ=YEARLY", text
                    )
                    self.assertNotIn(
                        "DTSTART:20991231T000000Z\\nRRULE:FREQ=YEARLY", text
                    )
                    for tool in ("schedule_create", "schedule_view", "schedule_edit"):
                        self.assertIn(tool, text)
                elif component == "web-fetch-http":
                    self.assertIn(FETCH_URL, job["turns"][0]["text"])
                elif component == "tool-present":
                    self.assertIn("deliverable.txt", job["turns"][0]["text"])
                    self.assertIn("present", job["turns"][0]["text"])
                elif component == "tool-ask-user":
                    self.assertIn("choice", job["turns"][0]["text"])
                    self.assertIn("Option A", job["turns"][0]["text"])

    def assert_common_overlay(
        self,
        info: dict[str, Any],
        overlay_text: str,
        doc: list[dict[str, Any]] | None,
        scenario: dict[str, Any],
    ) -> None:
        component = info["component"]
        mode = info["mode"]
        arch = info["architecture"]
        control = info["control_dir"]

        self.assertIn("web-benchmark-driver.mjs", overlay_text)
        self.assertNotIn("web-driver-plugin.mjs", overlay_text)
        self.assertIn("scenarioFile:", overlay_text)
        self.assertIn("controlDir:", overlay_text)
        self.assertIn("dshRoot:", overlay_text)

        self.assertIn("- id: session-title-llm", overlay_text)
        self.assertIn("- id: session-log-deepseek", overlay_text)
        self.assertIn("maxBytes: 8388608", overlay_text)

        if arch == "native":
            self.assertNotIn("standin", overlay_text)
            self.assertNotIn("service-mirror", overlay_text)
            self.assertNotIn("AIOS_INTEROP", overlay_text)
        else:
            self.assertIn("node/standin-plugin.mjs", overlay_text)
            self.assertIn("- id: dsh-standin", overlay_text)
            for var in (
                "AIOS_INTEROP_WORKER",
                "AIOS_INTEROP_CONTROL",
                "AIOS_INTEROP_SYNC",
                "AIOS_INTEROP_TOKEN",
            ):
                self.assertIn(f"!!js process.env.{var}", overlay_text)

        if mode == "real":
            self.assertNotIn("mock-llm", overlay_text)
            self.assertIn("- id: llm-deepseek", overlay_text)
            self.assertIn("thinking: disabled", overlay_text)
            self.assertIn("maxTokens: 512", overlay_text)
        else:
            self.assertIn("mock-llm.mjs", overlay_text)
            self.assertIn("rules:", overlay_text)
            self.assertIn(
                "requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE",
                overlay_text,
            )
            self.assertNotIn("- id: llm-deepseek", overlay_text)

        if doc is None:
            return

        title_rows = top_rows(doc, "session-title-llm")
        self.assertEqual(len(title_rows), 1)
        title_cfg = title_rows[0]["config"]
        self.assertEqual(
            title_cfg,
            {
                "targetWords": 5,
                "targetCjkCharacters": 10,
                "maxInputBytes": 4096,
                "maxOutputTokens": 64,
                "timeoutMs": 60000,
                "provider": "deepseek-official" if mode == "real" else "mock",
                "model": "deepseek-flash" if mode == "real" else "scripted-title",
            },
        )
        log_rows = top_rows(doc, "session-log-deepseek")
        self.assertEqual(len(log_rows), 1)
        self.assertEqual(
            log_rows[0]["config"], {"enabled": False, "maxBytes": 8388608}
        )

        driver_rows = [
            row
            for row in inserted_rows(doc)
            if row.get("id") == "web-benchmark-driver"
        ]
        self.assertEqual(len(driver_rows), 1)
        driver = driver_rows[0]
        self.assertTrue(driver["name"].endswith("web-benchmark-driver.mjs"))
        self.assertTrue(os.path.isabs(driver["name"]))
        self.assertEqual(
            driver["config"]["scenarioFile"], info["scenario_path"]
        )
        self.assertEqual(driver["config"]["controlDir"], control)
        self.assertEqual(
            Path(driver["config"]["dshRoot"]), DEFAULT_DSH_ROOT.resolve()
        )
        self.assertTrue(os.path.isabs(driver["config"]["dshRoot"]))

        standins = [r for r in inserted_rows(doc) if r.get("id") == "dsh-standin"]
        if arch == "split":
            self.assertEqual(len(standins), 1)
            scfg = standins[0]["config"]
            self.assertEqual(scfg["worker"], "process.env.AIOS_INTEROP_WORKER")
            self.assertEqual(scfg["socketPath"], "process.env.AIOS_INTEROP_CONTROL")
            self.assertEqual(scfg["version"], "1")
        else:
            self.assertEqual(standins, [])

        if mode == "real":
            llm_rows = top_rows(doc, "llm-deepseek")
            self.assertEqual(len(llm_rows), 1)
            self.assertEqual(
                llm_rows[0]["config"], {"thinking": "disabled", "maxTokens": 512}
            )
            self.assertEqual(top_rows(doc, "mock-llm"), [])
        else:
            self.assertEqual(top_rows(doc, "llm-deepseek"), [])
            mock_rows = [r for r in inserted_rows(doc) if r.get("id") == "mock-llm"]
            self.assertEqual(len(mock_rows), 1)
            mcfg = mock_rows[0]["config"]
            self.assertEqual(mcfg["dshRoot"], "process.env.AIOS_DSH_ROOT")
            self.assertEqual(
                mcfg["requestsFile"], "process.env.AIOS_DSH_MOCK_REQUESTS_FILE"
            )
            script = mcfg["script"]
            self.assertIsInstance(script["rules"], list)
            self.assertEqual(len(script["rules"]), 1)
            rule = script["rules"][0]
            self.assertEqual(rule["when"], info["mock_token"])
            self.assertEqual(len(rule["calls"]), 1)
            self.assertEqual(
                info["mock_rules"][0]["calls"][0], rule["calls"][0]
            )
            self.assertEqual(info["expected_tools"], [rule["calls"][0]["name"]])
            self.assertEqual(rule["finalText"], info["mock_final_text"])
            for job in scenario["warmup"] + scenario["iterations"]:
                self.assertIn(rule["when"], job["turns"][0]["text"])

    def assert_component_specifics(
        self,
        info: dict[str, Any],
        overlay_text: str,
        doc: list[dict[str, Any]] | None,
        mount_config: dict[str, Any],
    ) -> None:
        component = info["component"]
        native = info["architecture"] == "native"
        if doc is None:
            return

        preset_map = {
            "tool-fs": ("standard", "tool-fs"),
            "persistent-bash": ("minimal", "persistent-bash"),
            "tool-schedule": ("standard", "tool-schedule"),
            "tool-todo": ("standard", "tool-todo"),
            "skill-filesystem": ("standard", "skill-filesystem"),
            "tool-present": ("standard", "present"),
            "tool-ask-user": ("standard", "tool-ask-user"),
            "tool-skill": ("standard", "tool-skill"),
        }
        if component in preset_map:
            preset_name, removed_row = preset_map[component]
            ids = preset_plugin_ids(doc, preset_name)
            self.assertIsNotNone(ids)
            self.assertNotIn(removed_row, ids)
            self.assertIn("- insert:\n", overlay_text)
        else:
            self.assertEqual(top_rows(doc, "preset-standard"), [])
            self.assertEqual(top_rows(doc, "preset-minimal"), [])

        ins = inserted_rows(doc)
        ins_by_id = {
            row["id"]: row for row in ins if isinstance(row, dict) and "id" in row
        }

        if component == "tool-fs":
            ro = {
                "read": True,
                "readImage": False,
                "write": False,
                "edit": False,
                "applyPatch": False,
            }
            rows = top_rows(doc, "tool-fs")
            self.assertEqual(len(rows), 1)
            if native:
                self.assertEqual(rows[0]["disabled"], False)
                self.assertEqual(rows[0]["config"], ro)
            else:
                self.assertEqual(rows[0]["disabled"], True)
            self.assertEqual(mount_config, ro)
            self.assertIn("tool-fs-search", preset_plugin_ids(doc, "standard"))
        elif component == "persistent-bash":
            ids = preset_plugin_ids(doc, "minimal")
            self.assertIn("persistent-shell", ids)
            self.assertIn("terminal-pwsh", ids)
            self.assertIn("pty", ins_by_id)
            self.assertEqual(ins_by_id["pty"]["name"], "@deepseek-ai/dsh-terminal")
            self.assertIn("terminal-bash", ins_by_id)
            self.assertEqual(
                ins_by_id["terminal-bash"]["config"], {"timeoutMs": 300000}
            )
            pb = ins_by_id["persistent-bash"]
            self.assertEqual(pb["disabled"], not native)
            if native:
                self.assertEqual(pb["config"]["backendType"], "shell")
                self.assertEqual(pb["config"]["timeoutMs"], 300000)
                self.assertEqual(pb["config"]["maxOutputChars"], 16000)
                self.assertIn("persists across calls", pb["config"]["description"])
            else:
                self.assertNotIn("config", pb)
            self.assertEqual(mount_config, pb.get("config", mount_config))
            self.assertEqual(mount_config["timeoutMs"], 300000)
        elif component == "tool-schedule":
            row = ins_by_id["tool-schedule"]
            self.assertEqual(row["disabled"], not native)
            self.assertEqual(mount_config, {})
        elif component == "web-fetch-http":
            rows = top_rows(doc, "web-fetch-http")
            if native:
                self.assertEqual(rows, [])
            else:
                self.assertEqual(len(rows), 1)
                self.assertEqual(rows[0]["disabled"], True)
        elif component == "tool-todo":
            cfg = ins_by_id["tool-todo"]["config"]
            self.assertEqual(ins_by_id["tool-todo"]["disabled"], not native)
            self.assertEqual(cfg["allowParallelInProgress"], True)
            self.assertEqual(
                cfg["reminder"],
                {"enabled": False, "intervalSteps": 64, "maxReminderChars": 16384},
            )
            self.assertEqual(mount_config, cfg)
        elif component == "tool-registry-native":
            rows = top_rows(doc, "tool-registry-native")
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["disabled"], not native)
            self.assertEqual(mount_config, {})
        elif component == "skill-filesystem":
            self.assertIn("tool-skill", preset_plugin_ids(doc, "standard"))
            rows = top_rows(doc, "skill-filesystem")
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["disabled"], not native)
            cfg = rows[0]["config"]
            self.assertEqual(cfg, mount_config)
            self.assertTrue(cfg["watch"])
            self.assertEqual(cfg["customSkillDirs"], [])
            self.assertTrue(os.path.isabs(cfg["dshHome"]))
            self.assertTrue(os.path.isabs(cfg["agentsHome"]))
            self.assertTrue(os.path.isabs(cfg["bundledSkillDir"]))
            self.assertTrue(os.path.isdir(Path(cfg["dshHome"]) / "skills"))
            self.assertTrue(os.path.isdir(Path(cfg["agentsHome"]) / "skills"))
            self.assertEqual(os.listdir(cfg["bundledSkillDir"]), [])
        elif component == "tool-present":
            self.assertNotIn("@deepseek-ai/dsh-tool-present", preset_plugin_ids(doc, "standard"))
            row = ins_by_id["present"]
            self.assertEqual(row["name"], "@deepseek-ai/dsh-tool-present")
            self.assertEqual(row["disabled"], not native)
            self.assertEqual(row["config"], {"maxFiles": 8})
            self.assertEqual(mount_config, {"maxFiles": 8})
        elif component == "tool-ask-user":
            row = ins_by_id["tool-ask-user"]
            self.assertEqual(row["disabled"], not native)
            self.assertEqual(row["config"], {"mode": "legacy", "timeout": 120})
            self.assertEqual(mount_config, {"mode": "legacy", "timeout": 120})
            remotes = top_rows(doc, "api-remotes")
            self.assertEqual(len(remotes), 1)
            self.assertEqual(remotes[0]["disabled"], True)
        elif component == "tool-skill":
            self.assertIn("skill-filesystem", preset_plugin_ids(doc, "standard"))
            row = ins_by_id["tool-skill"]
            self.assertEqual(row["disabled"], not native)
            self.assertEqual(
                row["config"],
                {"catalogDescriptionMaxLength": 500, "excludedSkills": []},
            )
            self.assertEqual(mount_config, row["config"])
            remotes = top_rows(doc, "api-remotes")
            self.assertEqual(len(remotes), 1)
            self.assertEqual(remotes[0]["disabled"], True)

    def test_all_40_combinations(self) -> None:
        mock_tokens: set[str] = set()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for component in COMPONENTS:
                for mode in ("real", "mock"):
                    for architecture in ("native", "split"):
                        with self.subTest(
                            component=component,
                            mode=mode,
                            architecture=architecture,
                        ):
                            run_dir = root / f"{component}-{mode}-{architecture}"
                            info = prepare(
                                component,
                                mode,
                                architecture,
                                run_dir,
                                DEFAULT_DSH_ROOT,
                                ADAPTER_ROOT,
                                FETCH_URL,
                            )
                            work = run_dir / "work"
                            home = run_dir / "home"
                            control = run_dir / "control"
                            for directory in (work, home, control, work / ".git"):
                                self.assertTrue(directory.is_dir(), str(directory))
                            self.assertTrue((work / "marker.txt").is_file())
                            self.assertTrue((work / "deliverable.txt").is_file())
                            self.assertTrue(
                                (work / ".dsh/skills/alpha-skill/SKILL.md").is_file()
                            )
                            self.assertEqual(Path(info["work_dir"]), work.resolve())
                            self.assertEqual(Path(info["home_dir"]), home.resolve())
                            self.assertEqual(Path(info["control_dir"]), control.resolve())
                            self.assertEqual(Path(info["overlay_path"]), run_dir.resolve() / "overlay.yml")
                            self.assertEqual(Path(info["scenario_path"]), run_dir.resolve() / "scenario.json")
                            self.assertEqual(
                                Path(info["mount_config_path"]),
                                control / "mount-config.json",
                            )

                            overlay_text = Path(info["overlay_path"]).read_text(encoding="utf-8")
                            scenario = json.loads(
                                Path(info["scenario_path"]).read_text(encoding="utf-8")
                            )
                            mount_config = json.loads(
                                Path(info["mount_config_path"]).read_text(encoding="utf-8")
                            )
                            doc = load_overlay(overlay_text)

                            self.assertEqual(info["component"], component)
                            self.assertEqual(info["mode"], mode)
                            self.assertEqual(info["architecture"], architecture)
                            self.assertEqual(info["warmup_count"], 1)
                            self.assertEqual(info["iteration_count"], 3)
                            self.assertEqual(len(info["final_markers"]), info["expected_turns_per_job"])
                            if mode == "real":
                                if component == "persistent-bash":
                                    self.assertEqual(
                                        info["expected_final_markers"],
                                        [
                                            "AIOS_MANUAL_BASH_FIRST_OK_20261227",
                                            "AIOS_MANUAL_BASH_SECOND_OK_20261227:/tmp:AIOS_MANUAL_BASH_ENV_OK_20261227",
                                        ],
                                    )
                                else:
                                    self.assertEqual(
                                        info["expected_final_markers"],
                                        [EXPECTED_REAL_FINAL[component]],
                                    )
                            else:
                                self.assertEqual(
                                    info["expected_final_markers"],
                                    [info["mock_final_text"]],
                                )
                            self.assertTrue(info["expected_tools"])
                            self.assertIsInstance(info["expected_tools_per_turn"], list)

                            self.assert_scenario(info, scenario, work.resolve())
                            if mode == "mock":
                                self.assertEqual(
                                    info["mock_token"],
                                    "BENCH_" + component.upper().replace("-", "_"),
                                )
                                mock_tokens.add(info["mock_token"])
                            self.assert_common_overlay(info, overlay_text, doc, scenario)
                            self.assert_component_specifics(
                                info, overlay_text, doc, mount_config
                            )
            self.assertEqual(len(mock_tokens), 10)

    def test_native_and_split_share_model_and_prompts(self) -> None:
        shared_row_ids = {
            "session-title-llm",
            "session-log-deepseek",
            "api-remotes",
            "llm-deepseek",
            "mock-llm",
            "web-benchmark-driver",
            "preset-standard",
            "preset-minimal",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for component in COMPONENTS:
                for mode in ("real", "mock"):
                    native_info = prepare(
                        component, mode, "native", root / f"{component}-{mode}-n",
                        DEFAULT_DSH_ROOT, ADAPTER_ROOT, FETCH_URL,
                    )
                    split_info = prepare(
                        component, mode, "split", root / f"{component}-{mode}-s",
                        DEFAULT_DSH_ROOT, ADAPTER_ROOT, FETCH_URL,
                    )
                    n_mount = json.dumps(native_info["mount_config_value"]).replace(
                        native_info["run_dir"], "<RUN_DIR>"
                    )
                    s_mount = json.dumps(split_info["mount_config_value"]).replace(
                        split_info["run_dir"], "<RUN_DIR>"
                    )
                    self.assertEqual(n_mount, s_mount)
                    n_scenario = json.loads(Path(native_info["scenario_path"]).read_text())
                    s_scenario = json.loads(Path(split_info["scenario_path"]).read_text())
                    self.assertEqual(n_scenario["preset"], s_scenario["preset"])
                    self.assertEqual(
                        Path(n_scenario["cwd"]).name,
                        Path(s_scenario["cwd"]).name,
                    )
                    n_turns = json.loads(
                        json.dumps(n_scenario["iterations"][0]["turns"])
                        .replace(n_scenario["cwd"], "<WORK>")
                    )
                    s_turns = json.loads(
                        json.dumps(s_scenario["iterations"][0]["turns"])
                        .replace(s_scenario["cwd"], "<WORK>")
                    )
                    self.assertEqual(n_turns, s_turns)

                    if YAML_LOADER is not None:
                        n_doc = load_overlay(Path(native_info["overlay_path"]).read_text())
                        s_doc = load_overlay(Path(split_info["overlay_path"]).read_text())

                        def shared(doc):
                            out = []
                            for item in copy.deepcopy(doc):
                                if item.get("id") in shared_row_ids:
                                    out.append(item)
                                elif "insert" in item:
                                    kept = [
                                        r for r in item["insert"]
                                        if r.get("id") in shared_row_ids
                                    ]
                                    if kept:
                                        out.append({"insert": kept})
                            return out

                        n_shared = (
                            json.dumps(shared(n_doc))
                            .replace(native_info["work_dir"], "<WORK>")
                            .replace(native_info["run_dir"], "<RUN_DIR>")
                        )
                        s_shared = (
                            json.dumps(shared(s_doc))
                            .replace(split_info["work_dir"], "<WORK>")
                            .replace(split_info["run_dir"], "<RUN_DIR>")
                        )
                        self.assertEqual(n_shared, s_shared)

    def test_fresh_job_ids_and_custom_counts_and_adapter_root_forms(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            seen: set[str] = set()
            for adapter_root in (ADAPTER_ROOT, DSH_ADAPTER_ROOT, str(ADAPTER_ROOT)):
                run_dir = root / f"custom-{len(seen)}"
                info = prepare(
                    "tool-todo",
                    "mock",
                    "split",
                    str(run_dir),
                    str(DEFAULT_DSH_ROOT),
                    adapter_root,
                    FETCH_URL,
                    warmup_count=2,
                    iteration_count=5,
                )
                scenario = json.loads(Path(info["scenario_path"]).read_text())
                self.assertEqual(len(scenario["warmup"]), 2)
                self.assertEqual(len(scenario["iterations"]), 5)
                for job in scenario["warmup"] + scenario["iterations"]:
                    self.assertNotIn(job["id"], seen)
                    seen.add(job["id"])
            info0 = prepare(
                "web-fetch-http", "real", "native", root / "w0",
                DEFAULT_DSH_ROOT, ADAPTER_ROOT, FETCH_URL,
                warmup_count=0, iteration_count=1,
            )
            scenario0 = json.loads(Path(info0["scenario_path"]).read_text())
            self.assertEqual(scenario0["warmup"], [])
            self.assertEqual(len(scenario0["iterations"]), 1)


class RowRemovalTests(unittest.TestCase):
    def test_generic_removal_dedents_and_removes_nested_config(self) -> None:
        source = (
            "# comment\n"
            "- insert:\n"
            "    - id: preset-standard\n"
            "      config:\n"
            "        plugins:\n"
            "          - id: keep-a\n"
            "            name: pkg-a\n"
            "            config:\n"
            "              keptNested: true\n"
            "              items:\n"
            "                - deep\n"
            "          - id: target\n"
            "            name: pkg-target\n"
            "            config:\n"
            "              removedNested: true\n"
            "          - id: keep-b\n"
            "            name: pkg-b\n"
        )
        patch = web_workloads._remove_preset_row(source, "target")
        self.assertTrue(patch.startswith("- id: preset-standard\n"))
        self.assertNotIn("- id: target\n", patch)
        self.assertIn("    keptNested: true", patch)
        self.assertNotIn("removedNested", patch)
        self.assertIn("- id: keep-a\n", patch)
        self.assertIn("- id: keep-b\n", patch)
        self.assertIn("- deep\n", patch)
        self.assertFalse(patch.endswith("\n\n\n"))

    def test_generic_removal_asserts_exactly_one_row(self) -> None:
        base = (
            "- insert:\n"
            "    - id: preset-minimal\n"
            "      config:\n"
            "        plugins:\n"
            "              - id: persistent-bash\n"
            "                name: pkg\n"
        )
        self.assertIn("- id: preset-minimal\n", web_workloads._remove_preset_row(base, "persistent-bash"))
        with self.assertRaises(AssertionError):
            web_workloads._remove_preset_row(base, "missing-row")
        dup = base + "              - id: persistent-bash\n                name: other\n"
        with self.assertRaises(AssertionError):
            web_workloads._remove_preset_row(dup, "persistent-bash")


if __name__ == "__main__":
    unittest.main()
