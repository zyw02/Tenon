#!/usr/bin/env python3
"""Check AIOS's mapping of the pinned OpenClaw plug-in entry API and its facades."""

import argparse
import csv
import io
import json
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parent.parent
VERSION = "2026.12.4"

# Flat entry operations and metadata. Each exported field must have a destination.
DESTINATIONS = {
    "插件身份与运行上下文": (
        "id name version description source runtimeSource rootDir registrationMode "
        "config pluginConfig logger resolvePath"
    ),
    "原生 SDK 服务": "runtime",
    "遥测与诊断": "metrics registerSecurityAuditCollector",
    "会话管理与轮次协调": (
        "session registerSessionCatalog registerSessionExtension enqueueNextTurnInjection "
        "registerSessionSchedulerJob"
    ),
    "Agent 事件与子任务": "agent registerAgentEventSubscription",
    "轮次临时状态": "runContext",
    "插件生命周期": "lifecycle registerReload registerService registerRuntimeLifecycle",
    "工具发现与调用": "registerTool registerToolMetadata registerAgentToolResultMiddleware",
    "工具授权": "registerTrustedToolPolicy registerDecisionProvider",
    "原生与类型化 Hook": "registerHook on onConversationBindingResolved",
    "Gateway 接入与授权": (
        "registerHttpRoute registerGatewayMethod registerGatewayAccessPolicy "
        "registerGatewayDiscoveryService registerMcpServerConnectionResolver"
    ),
    "渠道与用户交互": "registerChannel registerInteractiveHandler",
    "产品界面与会话控制": (
        "inlineView registerWidgetPresenter registerControlUiDescriptor"
    ),
    "命令与 CLI": "registerCli registerCliBackend registerCommand",
    "受权工作节点": (
        "registerWorkerProvider registerNodeCliFeature registerNodeHostCommand registerNodeInvokePolicy"
    ),
    "产品配置与数据迁移": "registerConfigMigration registerMigrationProvider registerAutoEnableProbe",
    "模型、路由与目录": "registerProvider registerModelCatalogProvider",
    "嵌入与查询": "registerEmbeddingProvider registerWebFetchProvider registerWebSearchProvider",
    "媒体与转录": (
        "registerSpeechProvider registerRealtimeTranscriptionProvider registerRealtimeVoiceProvider "
        "registerMediaUnderstandingProvider registerTranscriptSourceProvider "
        "registerImageGenerationProvider registerVideoGenerationProvider registerMusicGenerationProvider"
    ),
    "连接与版本库操作": "registerRepositoryIntegration",
    "持久存储": "registerStorageProvider",
    "上下文与压缩": "registerContextEngine registerCompactionProvider",
    "执行引擎与会话入口": "registerAgentHarness",
    "记忆与上下文贡献": (
        "registerMemoryCapability registerLearnContribution registerMemoryPromptSupplement "
        "registerMemoryPromptPreparation registerMemoryCorpusSupplement"
    ),
}

FACADES = {
    "session.state": ("OpenClawPluginSessionStateApi", {"registerSessionExtension"}),
    "session.workflow": ("OpenClawPluginSessionWorkflowApi", {
        "enqueueNextTurnInjection", "steerActiveRun", "registerSessionSchedulerJob",
        "sendSessionAttachment", "scheduleSessionTurn", "unscheduleSessionTurnsByTag",
    }),
    "session.controls": ("OpenClawPluginSessionControlsApi", {
        "registerSessionAction", "registerControlUiDescriptor",
    }),
    "agent": (None, {"registerSubagentProfile", "events"}),
    "agent.events": ("OpenClawPluginAgentEventsApi", {
        "registerAgentEventSubscription", "emitAgentEvent",
    }),
    "runContext": (None, {"getRunContext", "setRunContext", "clearRunContext"}),
    "lifecycle": ("OpenClawPluginLifecycleApi", {"registerRuntimeLifecycle"}),
    "lifecycle (inherited)": ("PluginInstanceLifecycle", {
        "signal", "onDispose", "runInBackgroundContext",
    }),
}

RUNTIME_DESTINATIONS = {
    "插件身份与运行上下文": "version capabilities",
    "工具授权": "decisions",
    "产品配置与数据迁移": "config",
    "执行引擎与会话入口": "agent",
    "原生与类型化 Hook": "hooks events",
    "宿主系统服务": "system",
    "媒体与转录": "media tts mediaUnderstanding imageGeneration videoGeneration musicGeneration",
    "嵌入与查询": "webSearch",
    "遥测与诊断": "logging",
    "持久存储": "state",
    "模型、路由与目录": "llm modelConfig modelAuth",
    "Gateway 接入与授权": "gateway",
    "Agent 事件与子任务": "subagent",
    "受权工作节点": "nodes",
    "沙箱与工作区权限": "sandbox",
    "工作树与技能目录": "worktrees skills",
    "渠道与用户交互": "channel",
}

EVIDENCE = {
    "registerTool": "已验原版加载器注册静态和按轮次创建的工具，工作区授权和 v2 工厂待接",
    "api.runtime.llm.complete": "已验上下文引擎内绑定模型的直接文本补全、授权和撤回；隔离运行时待接",
    "api.runtime.agent.session.getSessionEntryAsync": "已验原版加载器检查当前父工具所拥有的临时子会话",
    "api.runtime.subagent.run": "已验 Lossless Claw 启动 Rust 子任务并调用原版 DSH 工具，沿用已装配的工具 Hook、授权及撤回；持续后台运行待接",
    "api.runtime.subagent.waitForRun": "已验原版 Lossless Claw 等待当前父工具启动的子任务结果",
    "api.runtime.subagent.getSessionMessages": "已验读取当前父工具已完成的受权子任务转录",
    "api.runtime.subagent.deleteSession": "已验原版 Lossless Claw 释放临时会话并清理检索授权",
    "registerContextEngine": "已验原版注册、转录提交与维护恢复及 Lossless Claw 压缩；上下文引擎的子任务生命周期回调待接",
    "registerCommand": "已验本地入口调用原生处理器、会话定位及运行时撤回，渠道原生命令派发待验",
    "session.controls.registerSessionAction": "已验会话操作注册、作用域、原生 Schema 校验和调用结果",
    "on": "已验证原版插件注册工具 Hook 后参与 AIOS 派发；全量见 hook-inventory.tsv",
    "lifecycle.onDispose": "已验证 Rust 换绑排空后经原版注册表释放调用",
    "registerAgentHarness": "已验证拆出的 Loop；注册、恢复和重置契约待验",
    "registerGatewayMethod": "已验证原版 Gateway 接入；第三方网关方法的注册契约待验",
}


def members(body, indentation):
    declaration = re.compile(
        rf"^{' ' * indentation}(?:/\*[^\n]+\*/ )?(?:readonly )?([A-Za-z]\w*)\??(?=[:<(])",
        re.M,
    )
    return set(declaration.findall(body))


def type_body(source, name):
    declaration = re.search(
        rf"^type {re.escape(name)} = [^\n]*?\{{\n(.*?)^\}};", source, re.M | re.S,
    )
    if declaration is None:
        raise ValueError(f"Missing declaration: {name}")
    return declaration[1]


def require_same(name, actual, expected):
    if actual != expected:
        raise ValueError(f"{name}: new {sorted(actual - expected)}, stale {sorted(expected - actual)}")


def inline_namespace(body, name, indentation):
    indent = ' ' * indentation
    return re.search(
        rf"^{indent}(?:readonly )?{re.escape(name)}\??: \{{\n(.*?)^{indent}\}};",
        body, re.M | re.S,
    )


def runtime_paths(body, prefix, indentation):
    for name in sorted(members(body, indentation)):
        path = f"{prefix}.{name}"
        yield path
        if nested := inline_namespace(body, name, indentation):
            yield from runtime_paths(nested[1], path, indentation + 2)


def runtime_inventory(source):
    owners = {name: owner for owner, group in RUNTIME_DESTINATIONS.items() for name in group.split()}
    core = type_body(source, "PluginRuntimeCore")
    app = type_body(source, "PluginRuntime")
    require_same("PluginRuntime", members(core, 2) | members(app, 2), set(owners))
    paths = [path for body in (core, app) for path in runtime_paths(body, "api.runtime", 2)]
    paths.extend(runtime_paths(type_body(source, "PluginRuntimeChannel$1"), "api.runtime.channel", 2))
    paths.extend(runtime_paths(type_body(source, "NativeSubagentRuntime"), "api.runtime.subagent.native", 2))
    return [(path, owners[path.split(".")[2]], EVIDENCE.get(path, "原生运行时接口已盘点；操作语义待验"))
            for path in sorted(paths)]


def inventory(package):
    version = json.loads((package / "package.json").read_text())["version"]
    if version != VERSION:
        raise ValueError(f"Expected OpenClaw {VERSION}, got {version}")
    candidates = [path.read_text() for path in (package / "dist").glob("channel-core-*.d.ts")]
    source, = [candidate for candidate in candidates if "\ntype OpenClawPluginApi = {" in candidate]
    entry = type_body(source, "OpenClawPluginApi")
    grouped = {name: owner for owner, group in DESTINATIONS.items() for name in group.split()}
    require_same("OpenClawPluginApi", members(entry, 2), set(grouped))
    rows = [(f"api.{name}", owner, EVIDENCE.get(name, "入口已盘点；兑现该契约待验"))
            for name, owner in sorted(grouped.items())]
    for facade, (type_name, expected) in FACADES.items():
        if type_name is None:
            body = re.search(rf"^  {facade}: \{{\n(.*?)^  \}};", entry, re.M | re.S)[1]
            actual = members(body, 4)
        else:
            actual = members(type_body(source, type_name), 2)
        require_same(facade, actual, expected)
        path = facade.removesuffix(" (inherited)")
        owner = "产品界面与会话控制" if path == "session.controls" else grouped[path.split(".")[0]]
        rows.extend((f"api.{path}.{name}", owner, EVIDENCE.get(f"{path}.{name}", "原生子接口已盘点；操作语义待验"))
                    for name in sorted(actual))
    return rows + runtime_inventory(source)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--openclaw-root", type=Path, required=True)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    rows = inventory(args.openclaw_root)
    output = io.StringIO()
    writer = csv.writer(output, delimiter="\t", lineterminator="\n")
    writer.writerow(("OpenClaw 2026.12.4", "AIOS 对接职责", "验证范围"))
    writer.writerows(rows)
    path = ROOT / "docs/openclaw-plugin-api-inventory.tsv"
    if args.check:
        if path.read_text() != output.getvalue():
            raise SystemExit("OpenClaw API inventory differs from the pinned declarations and mapping")
    else:
        path.write_text(output.getvalue(), encoding="utf-8")
    print(f"Checked {len(rows)} OpenClaw entry, facade and runtime members ({VERSION})")


if __name__ == "__main__":
    main()
