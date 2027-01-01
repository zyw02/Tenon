"""Pure workload and overlay generator for the DSH Web component benchmarks.

Uses only the Python standard library. ``prepare`` creates files on disk and
returns path and validation metadata; it never launches Node, DSH, Rust runners,
or network clients and never opens live API connections.
"""

from __future__ import annotations

import json
import re
import uuid
from pathlib import Path
from typing import Any, Mapping

__all__ = ["COMPONENTS", "prepare"]

COMPONENTS = [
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

_MODES = ("real", "mock")
_ARCHITECTURES = ("native", "split")

# Upstream defaults from the pinned DSH modules / adapter src default_config fns.
_BASH_DEFAULT_CONFIG = {
    "backendType": "shell",
    "timeoutMs": 300_000,
    "maxOutputChars": 16_000,
    "description": (
        "Run commands in a persistent bash shell. State, including the current "
        "directory and exported environment variables, persists across calls "
        "for this agent."
    ),
}
_TODO_DEFAULT_CONFIG = {
    "allowParallelInProgress": True,
    "reminder": {
        "enabled": False,
        "intervalSteps": 64,
        "maxReminderChars": 16 * 1024,
    },
}
_PRESENT_DEFAULT_CONFIG = {"maxFiles": 8}
_ASK_DEFAULT_CONFIG = {"mode": "legacy", "timeout": 120}
_TOOL_SKILL_DEFAULT_CONFIG = {
    "catalogDescriptionMaxLength": 500,
    "excludedSkills": [],
}
_FS_READ_ONLY_CONFIG = {
    "read": True,
    "readImage": False,
    "write": False,
    "edit": False,
    "applyPatch": False,
}

# Deterministic markers/prompts adapted from the real and manual Web tests.
_MANUAL_BASH_ENV_VALUE = "AIOS_MANUAL_BASH_ENV_OK_20261227"
_MANUAL_BASH_FIRST_MARKER = "AIOS_MANUAL_BASH_FIRST_OK_20261227"
_MANUAL_BASH_SECOND_MARKER = "AIOS_MANUAL_BASH_SECOND_OK_20261227"
_SCHEDULE_RRULE = "DTSTART:20991231T000000Z\nRRULE:FREQ=YEARLY"
_MANUAL_SCHEDULE_FINAL = "AIOS_MANUAL_WEB_SCHEDULE_DONE_20261227"
_PRESENT_DESCRIPTION = "Quarterly delivery report"
_REAL_FINAL = {
    "tool-fs": "AIOS_WEB_REAL_READ_DONE",
    "tool-schedule": _MANUAL_SCHEDULE_FINAL,
    "web-fetch-http": "AIOS_WEB_REAL_FETCH_DONE",
    "tool-todo": "AIOS_WEB_REAL_TODO_DONE",
    "tool-registry-native": "AIOS_WEB_REAL_TOOL_ROOT_READ_DONE",
    "skill-filesystem": "AIOS_WEB_REAL_SKILL_DONE",
    "tool-present": "AIOS_WEB_REAL_PRESENT_DONE",
    "tool-ask-user": "AIOS_WEB_REAL_ASK_USER_DONE",
    "tool-skill": "AIOS_WEB_REAL_SKILL_LOADER_DONE",
}
_PRESET_REMOVED_ROW = {
    "tool-fs": ("standard", "tool-fs"),
    "persistent-bash": ("minimal", "persistent-bash"),
    "tool-schedule": ("standard", "tool-schedule"),
    "tool-todo": ("standard", "tool-todo"),
    "skill-filesystem": ("standard", "skill-filesystem"),
    "tool-present": ("standard", "present"),
    "tool-ask-user": ("standard", "tool-ask-user"),
    "tool-skill": ("standard", "tool-skill"),
}
_MOCK_TOKENS = {name: "BENCH_" + name.upper().replace("-", "_") for name in COMPONENTS}


def _json_literal(value: Any) -> str:
    # JSON scalars/arrays/objects are valid YAML flow values.
    return json.dumps(value, ensure_ascii=True)


def _yaml_mapping_lines(mapping: Mapping[str, Any], indent: int) -> list[str]:
    pad = " " * indent
    lines: list[str] = []
    for key, value in mapping.items():
        if isinstance(value, dict):
            if value:
                lines.append(f"{pad}{key}:\n")
                lines.extend(_yaml_mapping_lines(value, indent + 2))
            else:
                lines.append(f"{pad}{key}: {{}}\n")
        else:
            lines.append(f"{pad}{key}: {_json_literal(value)}\n")
    return lines


def _plugin_row_lines(
    row_id: str,
    *,
    name: str | None = None,
    disabled: bool | None = None,
    config: Mapping[str, Any] | None = None,
    extra_config_js: Mapping[str, str] | None = None,
    indent: int = 0,
) -> list[str]:
    pad = " " * indent
    lines = [f"{pad}- id: {row_id}\n"]
    child_pad = " " * (indent + 2)
    if name is not None:
        lines.append(f"{child_pad}name: {_json_literal(name)}\n")
    if disabled is not None:
        lines.append(f"{child_pad}disabled: {'true' if disabled else 'false'}\n")
    if config or extra_config_js:
        lines.append(f"{child_pad}config:\n")
        if config:
            lines.extend(_yaml_mapping_lines(config, indent + 4))
        for key, js_expr in (extra_config_js or {}).items():
            lines.append(f"{' ' * (indent + 4)}{key}: {js_expr}\n")
    return lines


def _insert_rows_yaml(rows: list[Mapping[str, Any]]) -> str:
    rendered: list[list[str]] = []
    for row in rows:
        lines = _plugin_row_lines(
            row["id"],
            name=row.get("name"),
            disabled=row.get("disabled"),
            config=row.get("config"),
            indent=4,
        )
        rendered.append(lines)
    return "- insert:\n" + "".join("".join(r) for r in rendered)


def _remove_preset_row(source: str, row_id: str) -> str:
    """Remove one indented `- id: <row_id>` block and dedent `- insert:` tail."""
    lines = source.splitlines(keepends=True)
    matches = [
        index
        for index, line in enumerate(lines)
        if re.fullmatch(r"[ \t]*- id: " + re.escape(row_id) + r"[ \t]*(?:\r?\n)?", line)
    ]
    if len(matches) != 1:
        raise AssertionError(
            f"preset must contain exactly one target row {row_id!r}, "
            f"found {len(matches)}"
        )
    start = matches[0]
    row_indent = len(lines[start]) - len(lines[start].lstrip(" "))

    end = start + 1
    while end < len(lines):
        line = lines[end]
        if line.strip() == "":
            # Blank lines belong to the removed block only when more indented
            # block content follows; official preset lists have no such gaps.
            look = end + 1
            while look < len(lines) and lines[look].strip() == "":
                look += 1
            if look < len(lines):
                next_indent = len(lines[look]) - len(lines[look].lstrip(" "))
                if next_indent > row_indent:
                    end = look
                    continue
            break
        indent = len(line) - len(line.lstrip(" "))
        if indent <= row_indent:
            break
        end += 1

    removed_text = "".join(lines[start:end])
    if "name:" not in removed_text:
        raise AssertionError(f"removed row {row_id!r} had no name entry")
    remaining = "".join(lines[:start] + lines[end:])

    all_lines = remaining.splitlines(keepends=True)
    insert_lines = [
        index
        for index, line in enumerate(all_lines)
        if line.rstrip("\r\n") == "- insert:"
    ]
    if len(insert_lines) != 1:
        raise AssertionError("preset patch must have exactly one top-level insert list")
    tail = all_lines[insert_lines[0] + 1 :]
    dedented: list[str] = []
    for line in tail:
        if line.strip() == "":
            dedented.append("\n")
        else:
            if not line.startswith("    "):
                raise AssertionError(
                    f"preset insert row lost expected indentation: {line!r}"
                )
            dedented.append(line[4:])
    patch = "".join(dedented)
    if not patch.startswith("- id: preset-") or f"- id: {row_id}\n" in patch:
        raise AssertionError(f"invalid dedented preset patch for row {row_id!r}")
    return patch


def _preset_patch(dsh_root: Path, component: str) -> tuple[str, str]:
    preset_name, row_id = _PRESET_REMOVED_ROW[component]
    preset_file = (
        dsh_root
        / "node_modules/@deepseek-ai/dsh-web-app/presets"
        / f"{preset_name}.patch.yml"
    )
    source = preset_file.read_text(encoding="utf-8")
    patch = _remove_preset_row(source, row_id)
    assert patch.startswith(f"- id: preset-{preset_name}\n")
    return patch, preset_name


def _resolve_adapter_dirs(adapter_root: Path) -> tuple[Path, Path]:
    """Return (node_dir, fixtures_dir) for either adapter/ or dsh adapter root."""
    for base in (
        adapter_root,
        adapter_root / "ecosystems" / "dsh",
        adapter_root / "adapter",
        adapter_root / "adapter" / "ecosystems" / "dsh",
    ):
        node_dir = base / "node"
        fixtures_dir = base / "tests" / "fixtures"
        if (node_dir / "standin-plugin.mjs").is_file() and (
            fixtures_dir / "mock-llm.mjs"
        ).is_file():
            return node_dir, fixtures_dir
    raise FileNotFoundError(
        f"could not find node/standin-plugin.mjs and tests/fixtures under {adapter_root}"
    )


def _skill_config(run_dir: Path) -> dict[str, Any]:
    dsh_home = run_dir / "skill-dsh-home"
    agents_home = run_dir / "skill-agents-home"
    bundled = run_dir / "skill-bundled-skills"
    for directory in (dsh_home / "skills", agents_home / "skills", bundled):
        directory.mkdir(parents=True, exist_ok=True)
    return {
        "providerName": "filesystem",
        "includeDefaultRoots": True,
        "dshHome": str(dsh_home),
        "agentsHome": str(agents_home),
        "customSkillDirs": [],
        "watch": True,
        "watchUsePolling": False,
        "watchStabilityThresholdMs": 200,
        "watchPollIntervalMs": 100,
        "watchMaxProjects": 128,
        "watchFollowSymlinks": True,
        "bundledSkillDir": str(bundled),
    }


def _mock_call(
    component: str, marker_path: Path, fetch_url: str
) -> dict[str, Any]:
    if component == "tool-fs":
        return {
            "name": "read",
            "arguments": {
                "file_path": str(marker_path),
                "offset": 1,
                "limit": 2000,
            },
        }
    if component == "persistent-bash":
        return {
            "name": "bash",
            "arguments": {"command": "printf 'BENCH_PERSISTENT_BASH_OK\\n'"},
        }
    if component == "tool-schedule":
        return {"name": "schedule_list", "arguments": {"limit": 50, "offset": 0}}
    if component == "web-fetch-http":
        return {"name": "web_fetch", "arguments": {"url": fetch_url}}
    if component == "tool-todo":
        return {
            "name": "todo_write",
            "arguments": {
                "todos": [
                    {"content": "Benchmark first task", "status": "in_progress"},
                    {"content": "Benchmark second task", "status": "pending"},
                ]
            },
        }
    if component == "tool-registry-native":
        return {
            "name": "read",
            "arguments": {
                "file_path": str(marker_path),
                "offset": 1,
                "limit": 2000,
            },
        }
    if component in ("skill-filesystem", "tool-skill"):
        return {"name": "skill", "arguments": {"name": "alpha-skill"}}
    if component == "tool-present":
        return {
            "name": "present",
            "arguments": {
                "files": [
                    {"path": "deliverable.txt", "description": _PRESENT_DESCRIPTION}
                ]
            },
        }
    if component == "tool-ask-user":
        return {
            "name": "ask_user_question",
            "arguments": {
                "questions": [
                    {
                        "id": "choice",
                        "header": "Choice",
                        "question": "Which option do you prefer?",
                        "options": [{"label": "Option A"}, {"label": "Option B"}],
                        "multi_select": False,
                    }
                ]
            },
        }
    raise ValueError(f"unsupported component {component!r}")


def _real_prompts(
    component: str, work: Path, fetch_url: str
) -> tuple[list[str], list[list[str]], list[str]]:
    """Return (turn texts, expected tool names per turn, final markers per turn)."""
    marker_path = work / "marker.txt"
    if component == "tool-fs":
        final = _REAL_FINAL[component]
        return (
            [
                f"Use the read tool exactly once to read {marker_path}. "
                "Do not call any other tool or answer from memory. "
                f"After receiving the tool result, reply exactly {final}."
            ],
            [["read"]],
            [final],
        )
    if component == "persistent-bash":
        first_command = (
            f"export AIOS_BASH_MANUAL_STATE='{_MANUAL_BASH_ENV_VALUE}'; "
            f"cd /tmp; printf '{_MANUAL_BASH_FIRST_MARKER}\\n'"
        )
        second_command = (
            f"printf '{_MANUAL_BASH_SECOND_MARKER}:%s:%s\\n' "
            '"$PWD" "$AIOS_BASH_MANUAL_STATE"'
        )
        prompts = [
            (
                "Use the bash tool exactly once to run this exact command:\n"
                f"{first_command}\n"
                "Do not call any other tool. After receiving the bash result, "
                f"reply with exactly {_MANUAL_BASH_FIRST_MARKER} and nothing else."
            ),
            (
                "Use the bash tool exactly once to run this exact command:\n"
                f"{second_command}\n"
                "Do not call any other tool. After receiving the bash result, "
                "reply with the exact single output line and nothing else."
            ),
        ]
        final_two = f"{_MANUAL_BASH_SECOND_MARKER}:/tmp:{_MANUAL_BASH_ENV_VALUE}"
        return prompts, [["bash"], ["bash"]], [_MANUAL_BASH_FIRST_MARKER, final_two]
    if component == "tool-schedule":
        title = "Benchmark schedule verification"
        task_prompt = "Benchmark schedule task; view and delete it immediately."
        prompt = (
            "Perform this exact three-step schedule tool sequence, making one "
            "tool call at a time and waiting for each tool result before the "
            "next call:\n"
            f"1. Call schedule_create exactly once with title={_json_literal(title)}, "
            f"prompt={_json_literal(task_prompt)}, target=\"this_session\", and "
            "rrule set to this exact two-line value (one actual newline between "
            "the two lines, never literal backslash+n characters):\n"
            f"{_SCHEDULE_RRULE}\n"
            "2. Call schedule_view exactly once with id equal to the exact id "
            "returned by schedule_create.\n"
            "3. Call schedule_edit exactly once with id equal to that same task "
            'id and action="delete". Omit all optional patch fields and '
            "expectedUpdatedAt.\n"
            "Do not call schedule_list or any non-schedule tool. After step 3 "
            f"returns deleted=true, reply with exactly {_MANUAL_SCHEDULE_FINAL} "
            "and nothing else."
        )
        return (
            [prompt],
            [["schedule_create", "schedule_view", "schedule_edit"]],
            [_MANUAL_SCHEDULE_FINAL],
        )
    if component == "web-fetch-http":
        final = _REAL_FINAL[component]
        return (
            [
                f"Use the web_fetch tool exactly once to fetch this exact URL: "
                f"{fetch_url}. Do not use any other tool. After receiving the "
                f"fetch result, reply exactly {final}."
            ],
            [["web_fetch"]],
            [final],
        )
    if component == "tool-todo":
        final = _REAL_FINAL[component]
        first = "Benchmark first todo item"
        second = "Benchmark second todo item"
        return (
            [
                "Use the todo_write tool exactly once with exactly these two "
                f"todos and no others: first item content {_json_literal(first)} "
                f'with status "in_progress", second item content '
                f'{_json_literal(second)} with status "pending". Do not call '
                "any other tool or repeat todo_write. After receiving the "
                f"todo_write result, reply exactly {final}."
            ],
            [["todo_write"]],
            [final],
        )
    if component == "tool-registry-native":
        final = _REAL_FINAL[component]
        return (
            [
                f"Use the read tool exactly once to read {marker_path}. "
                "Do not use bash or any other tool. After receiving the tool "
                f"result, reply exactly {final}."
            ],
            [["read"]],
            [final],
        )
    if component == "skill-filesystem":
        final = _REAL_FINAL[component]
        return (
            [
                'Call the skill tool exactly once with name "alpha-skill". '
                f"After receiving its full instructions, reply exactly {final} "
                "and nothing else."
            ],
            [["skill"]],
            [final],
        )
    if component == "tool-present":
        final = _REAL_FINAL[component]
        return (
            [
                'Use the present tool exactly once with files=[{"path":'
                f'"deliverable.txt","description":"{_PRESENT_DESCRIPTION}"}}] '
                "and no other files. Do not call any other tool or repeat "
                f"present. After receiving the present result, reply exactly {final}."
            ],
            [["present"]],
            [final],
        )
    if component == "tool-ask-user":
        final = _REAL_FINAL[component]
        return (
            [
                "Use the ask_user_question tool exactly once with one question "
                "id 'choice', header 'Choice', question 'Which option do you "
                'prefer?\', options=[{"label":"Option A"},{"label":"Option B"}] '
                "and no multi_select. Do not call any other tool. After "
                f"receiving the tool result, reply exactly {final}."
            ],
            [["ask_user_question"]],
            [final],
        )
    if component == "tool-skill":
        final = _REAL_FINAL[component]
        return (
            [
                'Call the skill tool exactly once with name "alpha-skill" and '
                "no other tool. After receiving the skill body, reply exactly "
                f"{final}."
            ],
            [["skill"]],
            [final],
        )
    raise ValueError(f"unsupported component {component!r}")


def _component_overlay_rows(
    component: str, architecture: str, skill_cfg: Mapping[str, Any]
) -> tuple[str, dict[str, Any]]:
    """Return component-specific YAML prefix and A mount-config dict."""
    native = architecture == "native"
    mount_config: dict[str, Any] = {}

    if component == "tool-fs":
        mount_config = dict(_FS_READ_ONLY_CONFIG)
        if native:
            yaml_text = "".join(
                _plugin_row_lines(
                    "tool-fs",
                    disabled=False,
                    config=_FS_READ_ONLY_CONFIG,
                )
            )
        else:
            yaml_text = "".join(
                _plugin_row_lines("tool-fs", disabled=True)
            )
        return yaml_text, mount_config

    if component == "persistent-bash":
        mount_config = dict(_BASH_DEFAULT_CONFIG)
        rows = [
            {
                "id": "pty",
                "name": "@deepseek-ai/dsh-terminal",
            },
            {
                "id": "terminal-bash",
                "name": "@deepseek-ai/dsh-terminal-bash",
                "disabled": False,
                "config": {"timeoutMs": 300_000},
            },
            {
                "id": "persistent-bash",
                "name": "@deepseek-ai/dsh-tool-bash-persistent",
                "disabled": not native,
            },
        ]
        if native:
            rows[2]["config"] = dict(_BASH_DEFAULT_CONFIG)
        return _insert_rows_yaml(rows), mount_config

    if component == "tool-schedule":
        return (
            _insert_rows_yaml(
                [
                    {
                        "id": "tool-schedule",
                        "name": "@deepseek-ai/dsh-tool-schedule",
                        "disabled": not native,
                    }
                ]
            ),
            mount_config,
        )

    if component == "web-fetch-http":
        yaml_text = (
            "".join(_plugin_row_lines("web-fetch-http", disabled=True))
            if not native
            else ""
        )
        return yaml_text, mount_config

    if component == "tool-todo":
        mount_config = dict(_TODO_DEFAULT_CONFIG)
        return (
            _insert_rows_yaml(
                [
                    {
                        "id": "tool-todo",
                        "name": "@deepseek-ai/dsh-tool-todo",
                        "disabled": not native,
                        "config": dict(_TODO_DEFAULT_CONFIG),
                    }
                ]
            ),
            mount_config,
        )

    if component == "tool-registry-native":
        mount_config = {}
        return (
            "".join(
                _plugin_row_lines("tool-registry-native", disabled=not native)
            ),
            mount_config,
        )

    if component == "skill-filesystem":
        mount_config = dict(skill_cfg)
        return (
            "".join(
                _plugin_row_lines(
                    "skill-filesystem",
                    disabled=not native,
                    config=skill_cfg,
                )
            ),
            mount_config,
        )

    if component == "tool-present":
        mount_config = dict(_PRESENT_DEFAULT_CONFIG)
        return (
            _insert_rows_yaml(
                [
                    {
                        "id": "present",
                        "name": "@deepseek-ai/dsh-tool-present",
                        "disabled": not native,
                        "config": dict(_PRESENT_DEFAULT_CONFIG),
                    }
                ]
            ),
            mount_config,
        )

    if component == "tool-ask-user":
        mount_config = dict(_ASK_DEFAULT_CONFIG)
        return (
            _insert_rows_yaml(
                [
                    {
                        "id": "tool-ask-user",
                        "name": "@deepseek-ai/dsh-tool-ask-user",
                        "disabled": not native,
                        "config": dict(_ASK_DEFAULT_CONFIG),
                    }
                ]
            ),
            mount_config,
        )

    if component == "tool-skill":
        mount_config = dict(_TOOL_SKILL_DEFAULT_CONFIG)
        return (
            _insert_rows_yaml(
                [
                    {
                        "id": "tool-skill",
                        "name": "@deepseek-ai/dsh-tool-skill",
                        "disabled": not native,
                        "config": dict(_TOOL_SKILL_DEFAULT_CONFIG),
                    }
                ]
            ),
            mount_config,
        )

    raise ValueError(f"unsupported component {component!r}")


def _build_overlay(
    *,
    component: str,
    mode: str,
    architecture: str,
    dsh_root: Path,
    node_dir: Path,
    fixtures_dir: Path,
    scenario_path: Path,
    control_dir: Path,
    skill_cfg: Mapping[str, Any],
    mock_rules: list[dict[str, Any]] | None,
    mock_final_text: str,
) -> tuple[str, str]:
    real = mode == "real"
    parts: list[str] = []
    preset_name = "minimal" if component == "persistent-bash" else "standard"
    if component in _PRESET_REMOVED_ROW:
        preset_yaml, preset_name = _preset_patch(dsh_root, component)
        parts.append(preset_yaml)

    component_yaml, mount_config = _component_overlay_rows(
        component, architecture, skill_cfg
    )
    parts.append(component_yaml)

    title_provider = "deepseek-official" if real else "mock"
    title_model = "deepseek-flash" if real else "scripted-title"
    parts.append(
        "".join(
            _plugin_row_lines(
                "session-title-llm",
                config={
                    "targetWords": 5,
                    "targetCjkCharacters": 10,
                    "maxInputBytes": 4096,
                    "maxOutputTokens": 64,
                    "timeoutMs": 60000,
                    "provider": title_provider,
                    "model": title_model,
                },
            )
        )
    )
    parts.append(
        "".join(
            _plugin_row_lines(
                "session-log-deepseek",
                config={"enabled": False, "maxBytes": 8_388_608},
            )
        )
    )
    if component in ("tool-ask-user", "tool-skill"):
        parts.append("".join(_plugin_row_lines("api-remotes", disabled=True)))
    if real:
        parts.append(
            "- id: llm-deepseek\n"
            "  config:\n"
            "    thinking: disabled\n"
            "    maxTokens: 512\n"
        )

    driver_path = (fixtures_dir / "web-benchmark-driver.mjs").resolve()
    if not driver_path.is_file():
        raise FileNotFoundError(f"missing benchmark driver fixture: {driver_path}")
    driver_row = [
        f"    - id: web-benchmark-driver\n",
        f"      name: {_json_literal(str(driver_path))}\n",
        "      config:\n",
        f"        scenarioFile: {_json_literal(str(scenario_path))}\n",
        f"        controlDir: {_json_literal(str(control_dir))}\n",
        f"        dshRoot: {_json_literal(str(dsh_root))}\n",
    ]
    tail_rows: list[list[str]] = [driver_row]

    if architecture == "split":
        standin_path = (node_dir / "standin-plugin.mjs").resolve()
        tail_rows.append(
            [
                "    - id: dsh-standin\n",
                f"      name: {_json_literal(str(standin_path))}\n",
                "      config:\n",
                "        worker: !!js process.env.AIOS_INTEROP_WORKER\n",
                "        socketPath: !!js process.env.AIOS_INTEROP_CONTROL\n",
                "        syncSocketPath: !!js process.env.AIOS_INTEROP_SYNC\n",
                "        token: !!js process.env.AIOS_INTEROP_TOKEN\n",
                f"        version: {_json_literal('1')}\n",
            ]
        )

    if not real:
        mock_path = (fixtures_dir / "mock-llm.mjs").resolve()
        tail_rows.append(
            [
                "    - id: mock-llm\n",
                f"      name: {_json_literal(str(mock_path))}\n",
                "      config:\n",
                "        dshRoot: !!js process.env.AIOS_DSH_ROOT\n",
                "        requestsFile: !!js process.env.AIOS_DSH_MOCK_REQUESTS_FILE\n",
                "        script:\n",
                f"          rules: {_json_literal(mock_rules)}\n",
                f"          finalText: {_json_literal(mock_final_text)}\n",
            ]
        )

    insert_lines = "- insert:\n"
    for row_lines in tail_rows:
        insert_lines += "".join(row_lines)
    parts.append(insert_lines)
    return "".join(parts), preset_name


def _validate_count(name: str, value: int) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ValueError(f"{name} must be a non-negative integer, got {value!r}")


def prepare(
    component: str,
    mode: str,
    architecture: str,
    run_dir: str | Path,
    dsh_root: str | Path,
    adapter_root: str | Path,
    fetch_url: str,
    warmup_count: int = 1,
    iteration_count: int = 3,
) -> dict[str, Any]:
    """Materialize one benchmark workload and return paths plus metadata.

    Layout under ``run_dir``:
      work/, home/, control/
      work/marker.txt, work/deliverable.txt, work/.git/,
      work/.dsh/skills/alpha-skill/SKILL.md
      overlay.yml, scenario.json, control/mount-config.json
    """
    if component not in COMPONENTS:
        raise ValueError(f"unsupported component {component!r}")
    if mode not in _MODES:
        raise ValueError(f"mode must be one of {_MODES}, got {mode!r}")
    if architecture not in _ARCHITECTURES:
        raise ValueError(
            f"architecture must be one of {_ARCHITECTURES}, got {architecture!r}"
        )
    if not isinstance(fetch_url, str) or not fetch_url.strip():
        raise ValueError("fetch_url must be a non-empty string")
    _validate_count("warmup_count", warmup_count)
    _validate_count("iteration_count", iteration_count)

    run_path = Path(run_dir).resolve()
    dsh_path = Path(dsh_root).resolve()
    adapter_path = Path(adapter_root).resolve()
    node_dir, fixtures_dir = _resolve_adapter_dirs(adapter_path)

    work = run_path / "work"
    home = run_path / "home"
    control = run_path / "control"
    for directory in (work, home, control, work / ".git"):
        directory.mkdir(parents=True, exist_ok=True)

    marker_text = f"AIOS_BENCH_MARKER_{component.upper().replace('-', '_')}_7F3A9C"
    (work / "marker.txt").write_text(
        f"web benchmark marker for {component}\n{marker_text}\n", encoding="utf-8"
    )
    (work / "deliverable.txt").write_bytes(b"real deliverable contents\n")

    skill_dir = work / ".dsh" / "skills" / "alpha-skill"
    skill_dir.mkdir(parents=True, exist_ok=True)
    skill_md = (
        "---\n"
        "name: alpha-skill\n"
        "description: Alpha loader verification skill\n"
        "---\n\n"
        "# Alpha\n\n"
        "ALPHA_SKILL_BODY_MARKER_5C9A\n"
        "Follow the alpha procedure.\n"
    )
    (skill_dir / "SKILL.md").write_text(skill_md, encoding="utf-8")

    skill_cfg = _skill_config(run_path)
    mock_final_text = f"AIOS_BENCH_MOCK_DONE_{component.upper().replace('-', '_')}"
    mock_rules: list[dict[str, Any]] | None = None
    if mode == "mock":
        token = _MOCK_TOKENS[component]
        mock_rules = [
            {
                "when": token,
                "calls": [_mock_call(component, work / "marker.txt", fetch_url)],
                "finalText": mock_final_text,
            }
        ]
        texts = [f"Scripted benchmark turn {token}: call the target tool once."]
        tools_per_turn = [[_mock_call(component, work / "marker.txt", fetch_url)["name"]]]
        final_markers = [mock_final_text]
    else:
        texts, tools_per_turn, final_markers = _real_prompts(
            component, work, fetch_url
        )

    preset_name = "minimal" if component == "persistent-bash" else "standard"
    run_id = uuid.uuid4().hex[:12]
    turns_per_job = len(texts)

    def make_job(phase: str, index: int) -> dict[str, Any]:
        turns: list[dict[str, Any]] = []
        for turn_index, text in enumerate(texts):
            if mode == "real":
                turn: dict[str, Any] = {
                    "text": text,
                    "provider": "deepseek-official",
                    "model": "deepseek-flash",
                    "reasoningEffort": "off",
                    "maxTokens": 512,
                }
            else:
                turn = {
                    "text": text,
                    "provider": "mock",
                    "model": "scripted-benchmark",
                }
            if component == "tool-ask-user":
                turn["questionAnswerer"] = {"mode": "answer"}
            turns.append(turn)
        return {
            "id": f"bench-{component}-{phase}-{index}-{run_id}",
            "turns": turns,
        }

    scenario = {
        "cwd": str(work),
        "preset": preset_name,
        "warmup": [make_job("warmup", i) for i in range(warmup_count)],
        "iterations": [make_job("iter", i) for i in range(iteration_count)],
    }

    overlay_path = run_path / "overlay.yml"
    scenario_path = run_path / "scenario.json"
    mount_config_path = control / "mount-config.json"

    overlay_yaml, preset_name = _build_overlay(
        component=component,
        mode=mode,
        architecture=architecture,
        dsh_root=dsh_path,
        node_dir=node_dir,
        fixtures_dir=fixtures_dir,
        scenario_path=scenario_path,
        control_dir=control,
        skill_cfg=skill_cfg,
        mock_rules=mock_rules,
        mock_final_text=mock_final_text,
    )
    _, mount_config = _component_overlay_rows(component, architecture, skill_cfg)

    overlay_path.write_text(overlay_yaml, encoding="utf-8")
    scenario_path.write_text(
        json.dumps(scenario, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    mount_config_path.write_text(
        json.dumps(mount_config, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )

    expected_tools = [name for group in tools_per_turn for name in group]
    return {
        "component": component,
        "mode": mode,
        "architecture": architecture,
        "preset": preset_name,
        "provider": "deepseek-official" if mode == "real" else "mock",
        "model": "deepseek-flash" if mode == "real" else "scripted-benchmark",
        "warmup_count": warmup_count,
        "iteration_count": iteration_count,
        "run_dir": str(run_path),
        "work_dir": str(work),
        "home_dir": str(home),
        "control_dir": str(control),
        "work": str(work),
        "home": str(home),
        "control": str(control),
        "overlay": str(overlay_path),
        "overlay_path": str(overlay_path),
        "scenario": str(scenario_path),
        "scenario_path": str(scenario_path),
        "mount_config": str(mount_config_path),
        "mount_config_path": str(mount_config_path),
        "mount_config_value": mount_config,
        "marker_file": str(work / "marker.txt"),
        "marker_text": marker_text,
        "deliverable_file": str(work / "deliverable.txt"),
        "skill_file": str(skill_dir / "SKILL.md"),
        "driver_plugin": str((fixtures_dir / "web-benchmark-driver.mjs").resolve()),
        "standin_plugin": (
            str((node_dir / "standin-plugin.mjs").resolve())
            if architecture == "split"
            else None
        ),
        "mock_plugin": (
            str((fixtures_dir / "mock-llm.mjs").resolve())
            if mode == "mock"
            else None
        ),
        "mock_token": _MOCK_TOKENS[component] if mode == "mock" else None,
        "mock_rules": mock_rules,
        "mock_final_text": mock_final_text if mode == "mock" else None,
        "expected_turns_per_job": turns_per_job,
        "expected_tools": expected_tools,
        "expected_tools_per_turn": tools_per_turn,
        "expected_final_markers": final_markers,
        "final_markers": final_markers,
        "expected_final_marker": final_markers[-1],
        "paths": {
            "run_dir": str(run_path),
            "work": str(work),
            "home": str(home),
            "control": str(control),
            "overlay": str(overlay_path),
            "scenario": str(scenario_path),
            "mount_config": str(mount_config_path),
        },
    }
