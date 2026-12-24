#!/usr/bin/env python3
"""Rebuild or check the AIOS boundary decision for every key in two pinned DSH catalogs."""
import argparse
import csv
import io
import re
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOGS = {
    "rc.5": ("dsh-v0.2.2-rc.5", 110),
    "master": ("da0d9842537f4ce472691d53ad9467eaa5a0b0a8", 137),
}
UPSTREAM = "https://raw.githubusercontent.com/deepseek-ai/deepseek-harness"
PACKAGE = re.compile(r"\[\x60[^\x60]+\x60\]\(\.\./(packages/[^)]+)\)")
KEY = re.compile(r"\x60ctx\.([A-Za-z][\w.]*)\x60")

# A mapping is a boundary decision, not a claim that the entire native key is portable.
CROSSING = {
    "tools": (1, "tool.catalog, tool.handler, tool.executor, hook", "活动绑定的工具元数据、受权派发、协作取消、结果与撤回"),
    "llm": (2, "model", "模型请求、流式输出、工具意图、用量、取消和停止原因"),
    "agents": (2, "agent.entry, session.manager, turn.coordinator", "受理和会话归属；活对象保留在 DSH"),
    "agentLoop": (2, "loop", "固定执行视图、轮次推进和终态提交"),
    "sessions": (2, "session.manager, turn.coordinator", "会话世代、事件游标和写入权"),
    "sessionController": (2, "agent.entry, session.manager", "原生控制转成受权入口，读写与身份分别裁定"),
    "sessionData": (2, "session.manager, session.store", "创建、打开、分支时保留会话身份和写入归属"),
    "sessionPersistence": (2, "session.store, session.codec, session.archive", "有序追加、回读、世代检查和转录保真范围"),
    "systemPrompt": (2, "context, context.contributor", "保留片段来源、工具描述、优先级和预算"),
    "workingDirectory": (2, "session workspace, context.contributor", "Rust 持有会话目录；原生提供者负责验证、回退与上下文"),
    "compaction": (2, "context.engine, agent.control", "按会话代际压缩已提交历史，关联摘要来源和触发轮次，保留当前轮次"),
    "commands": (3, "agent.control", "命令发现、调用授权、结构化结果、会话事件与撤回"),
    "skills": (3, "skill.catalog", "版本化技能元数据和资源，注入走上下文"),
    "schedule": (3, "scheduler", "稳定触发键、任务受理去重与取消"),
    "subagents": (3, "agent.delegate", "预算及权限收窄、子任务身份、前台回传与异步交付"),
    "sandbox": (3, "sandbox", "可证明的隔离、资源限制和实际退出状态"),
    "sandboxPolicy": (3, "policy, sandbox", "策略裁决与隔离执行分别验证"),
    "permissionPresets": (3, "policy", "有权限的裁决与最终参数绑定"),
    "approval": (3, "approval", "一次审批绑定最终参数、调用和有效期"),
    "credentials": (3, "credential", "凭据引用、限定用途和轮换，独立于动作授权"),
    "connection": (3, "gateway.ingress", "协议解码、订阅、会话关联和关闭"),
    "connection.authentication": (3, "identity", "验证连接身份并映射到主体"),
    "typertGateway": (3, "gateway.ingress", "可跨产品的协议接入和事件订阅"),
    "webServer": (3, "gateway.ingress", "显式发布绑定的协议端点，管理连接生命周期"),
    "imConnector": (3, "channel", "平台消息与送达回执；保留原生账号范围"),
    "attachments": (3, "artifact", "带权限、摘要和生命周期的内容引用"),
    "fileUploads": (3, "artifact", "按作用域导入内容和大小检查"),
    "sessionTelemetry": (3, "telemetry", "关联会话事件、脱敏和隔离观测接收端"),
    "otel": (3, "telemetry", "统一追踪关联，保留导出策略"),
    "configEditor": (3, "config", "条件写入、版本和生效发布"),
}
NATIVE_NOTES = {
    "agentTeams": "共享任务图由原生团队服务维护；需要跨产品协作时另验扩展契约",
    "authorization": "原生凭据获取流程；如需跨边界，另定义凭据流程扩展",
    "config": "浏览器侧同步配置只读视图；与公共配置写入职责分别管理",
    "sessionProjections": "原生事件投影及订阅；向公共接口输出时需声明保真和游标",
    "sessionProjectionCache": "保留原生重建和检查点；持久账本写权独立",
    "sessionQuery": "私有索引、排序与搜索游标；有跨生态需求时评审查询扩展",
    "storage": "原生非会话 KV 服务；有跨生态需求时评审同语义扩展",
    "toolEnvironments": "保留原生执行环境选择及其状态",
    "workflowEngine": "保留原生图执行、状态及恢复；有跨生态需求时评审扩展",
}
FIELDS = (
    "key", "rc.5_kind", "rc.5_packages", "master_kind", "master_packages",
    "crosses_in_plan", "stage", "public_behavior", "requirements", "rc.5_verification",
)


def catalog(revision, expected):
    with urllib.request.urlopen(f"{UPSTREAM}/{revision}/docs/capability-seams.md", timeout=15) as raw:
        text = raw.read().decode()
    entries = {}
    for line in text.splitlines():
        if not line.startswith("| "):
            continue
        columns = line.split("|")
        match = KEY.fullmatch(columns[1].strip())
        if match:
            name = match.group(1)
            packages = PACKAGE.findall(columns[3]) + PACKAGE.findall(columns[4])
            if not packages:
                inline = columns[3].strip()
                if re.fullmatch(r"`[\w-]+`", inline):
                    packages = [inline.strip("`") + " (upstream unlinked)"]
            if name in entries or not packages:
                raise ValueError(f"{revision}: duplicate key or missing package: {name}")
            entries[name] = (columns[2].strip().strip("\x60"), ", ".join(packages))
    if len(entries) != expected:
        raise ValueError(f"{revision}: expected {expected} keys, parsed {len(entries)}")
    return entries


def inventory():
    release, main = (catalog(*metadata) for metadata in CATALOGS.values())
    unknown = (CROSSING.keys() | NATIVE_NOTES.keys()) - (release.keys() | main.keys())
    if unknown:
        raise ValueError(f"Unrecognized mapping keys: {sorted(unknown)}")
    output = io.StringIO()
    writer = csv.writer(output, delimiter="\t", lineterminator="\n")
    writer.writerow(FIELDS)
    for name in sorted(release.keys() | main.keys()):
        stage, public, requirement = CROSSING.get(name, ("native", "", "按插件依赖装载原生提供者；接入前对拍该 key 的原生行为"))
        verification = "待按选定插件验证"
        if name == "tools":
            verification = "已验证选定行为：查询、协作取消、原生处理器发布与动态撤回；其余操作待验收"
        elif name == "commands":
            verification = "已验原版 /feedback 与 /compact 的受权调用、持久化、与 OpenClaw Loop 组装及热撤回；附件和启动轮次的命令待接"
        elif name == "compaction":
            verification = "已验原版手动压缩、溢出恢复、主动压力、中断恢复及换模预检；换模时按新预算检查并用旧模型摘要"
        elif name == "tokenMeter":
            verification = "已验原版压缩阈值和三种 Loop 结算后的会话计量；上游实际用量统计待接"
        elif name == "sessions":
            verification = "已验原版工作目录和三种 Loop 结算后会话观察；Rust 持有公共历史和写入权"
        elif name in ("agentLoop", "agents"):
            verification = "原版 Loop 及轮次临时会话已验；Rust 持有公共历史；可恢复 DSH 原生转录和活对象转译待验"
        elif name == "llm":
            verification = "原版 Loop 经原生 LlmAdapter 使用 Rust 模型；原版换模压缩已接入，流与用量映射待验"
        elif name == "systemPrompt":
            verification = "原版 Loop 的文本投影和原版工作目录贡献已验；完整来源与预算待验"
        elif name == "workingDirectory":
            verification = "已验原版工作目录的投影、变更、重启恢复与来源标记"
        elif name == "sessionPersistence":
            verification = "已验原版 JSONL 的提交后归档，以及 DSH Loop 在推理和工具派发前的检查点；主会话写入权迁移待接"
        elif name == "sessionProjections":
            verification = "已验原版工作目录及 TokenMeter 投影，含三种 Loop 的结算事件；其他原生投影逐项验收"
        elif name == "subagents":
            verification = "已验原版 workflow 前台委派、subagent 后台文本委派、interrupt_agent 按名中断及 wait_agent 等待终态或用户输入；会话续接与插件间消息待接"
        elif name == "workflowEngine":
            verification = "原版 workflow-ptc 已验前台流程经 ctx.subagents 并发启动 Rust 子任务；后台作业待接"
        if name not in release:
            verification = "该发布版无此 key；主线仅列入盘点"
        writer.writerow([
            f"ctx.{name}", *release.get(name, ("", "")), *main.get(name, ("", "")),
            "按公共契约接入" if public else "随 DSH 留在原生运行组", stage, public,
            NATIVE_NOTES.get(name, requirement), verification,
        ])
    return output.getvalue()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="compare with the checked-in inventory")
    args = parser.parse_args()
    path = ROOT / "docs/dsh-key-inventory.tsv"
    result = inventory()
    if args.check:
        if path.read_text() != result:
            raise SystemExit("DSH key inventory differs from the pinned catalogs or boundary decisions")
    else:
        path.write_text(result)
    print("DSH inventory: 110 rc.5 keys, 137 master keys, 138 distinct keys")


if __name__ == "__main__":
    main()
