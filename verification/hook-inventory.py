#!/usr/bin/env python3
"""Bind the AIOS hook audit to the DSH tag, OpenClaw release, and Claude docs."""
import argparse
import csv
import io
import re
from pathlib import Path
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parent.parent
DSH = ("https://raw.githubusercontent.com/deepseek-ai/deepseek-harness/"
       "9c2670d3bce5275e0d1610272958121af87787bb/docs/event-producer-consumer.md")
CLAUDE = "https://code.claude.com/docs/en/hooks.md"

CLAUDE_STAGES = {
    "SessionStart": ("session.open, context.contributor", "初始化完成后再允许首轮；区分新建和恢复"),
    "Setup": ("原宿主安装流程", "工作区和产品安装事件保留在 Claude 适配器"),
    "InstructionsLoaded": ("context.contributor 观测", "指令文件来源、装载原因及访问授权"),
    "UserPromptSubmit": ("prompt.accept", "运行原生命令配置；支持阻止、取消、当轮文本上下文"),
    "UserPromptExpansion": ("input.expand 扩展", "用户文本展开的独立权限和结果，保留产品扩展"),
    "PreSkillShellCommand": ("skill.catalog 扩展", "技能模板执行前的独立授权，早于 Agent 工具派发"),
    "MessageDisplay": ("ui.surface 扩展", "显示增量、隐藏或替换，执行历史权威独立"),
    "PreToolUse": ("tool.before, policy, approval", "真实工具名与入参；宿主落实拒绝、局部改写和一次审批"),
    "PermissionRequest": ("approval.request", "只在宿主需要审批时触发；决定绑定最终参数，长期规则另授"),
    "PostToolUse": ("tool.after", "成功结果、结果改写、反馈和模型上下文；动作已发生"),
    "PostToolUseFailure": ("tool.after", "派发后的已知失败或中断；独立原生事件选择"),
    "PostToolBatch": ("tool.batch.finished 扩展", "批次封闭后才触发；单个工具完成不足以替代"),
    "PermissionDenied": ("approval.denied 扩展", "审计拒绝、是否可重试与重试次数"),
    "Notification": ("ui.surface", "通知显示和外部渠道送达分别 POST 到对应服务"),
    "SubagentStart": ("agent.delegate.open", "父子身份、类型、可限制注入的子任务上下文"),
    "SubagentStop": ("agent.delegate.before_finish", "父子转录、子任务停止可被阻止或引导续跑"),
    "TaskCreated": ("agent.team.task 扩展", "任务对象与调度生命周期由同一权威持有"),
    "TaskCompleted": ("agent.team.task 扩展", "提交任务完成前阻断"),
    "Stop": ("turn.before_finish", "正式终态提交前决定是否续跑；传 stop_hook_active 和最后回答"),
    "StopFailure": ("turn.failed 观测", "推理或运行失败与正常完成分流"),
    "Interrupt": ("turn.interrupted 观测", "主会话轮次被中断后提供 source、reason 和可选 via；要求 Claude Code 2.1.335"),
    "TeammateIdle": ("agent.team.idle 扩展", "团队成员状态和是否允许进入空闲"),
    "ConfigChange": ("config", "区分文件发生变化和候选配置已经生效"),
    "CwdChanged": ("workspace 扩展", "可信工作目录变更和关联观察路径"),
    "DirectoryAdded": ("workspace 扩展", "目录权限边界与 Hook 观察"),
    "FileChanged": ("workspace 扩展", "观察已授权工作区文件"),
    "WorktreeCreate": ("workspace.branch 扩展", "分支路径由文件系统服务发布并维护生命周期"),
    "WorktreeRemove": ("workspace.branch 扩展", "退役工作区资源"),
    "PreCompact": ("context.compactor", "压缩请求的旧游标及新增指令"),
    "PostCompact": ("context.compactor 观测", "压缩应用成功后的摘要与游标"),
    "PreModelSwitch": ("model.route 扩展", "切换模型前的精确请求和拒绝"),
    "PostModelSwitch": ("model.route 扩展", "切换后、下一次提交前的有界上下文"),
    "SessionEnd": ("session.close", "会话结束原因、关闭提交之后的可用资源"),
    "Elicitation": ("user.interaction 扩展", "MCP 请求结构化用户输入，原始请求及表单/URL 形态"),
    "ElicitationResult": ("user.interaction 扩展", "MCP 响应结果、改写及可核验的来源"),
}
CLAUDE_VERIFIED = {"UserPromptSubmit", "PreToolUse", "PostToolUse", "PostToolUseFailure"}

DSH_STAGES = {
    "agent/created": ("session.open", "等待初始化、作用域的原生活对象与上下文注入"),
    "agent/disposed": ("session.close", "清理发生在各自会话拥有者"),
    "agent/pre-step": ("prompt.accept 与 context 组装", "每步领取 inbox 的消息批次；只在首条人类输入子集对应提示词事件"),
    "agent/turn-stopping": ("turn.before_finish", "串行回调结束后读取是否 steer，避免终态先提交"),
    "agent/request-error": ("model.error", "拥有重试预算的模型或 Loop 决定能否重试"),
    "agent/assistant-stream": ("model.stream", "保序的流观察及取消终态"),
    "system-prompt/assemble": ("context", "保留原生消息来源、作用域及片段顺序"),
    "llm/stream": ("model.around", "有界流、取消与终态；现有 Rust 同步推理不足以直接投影"),
    "approval/request": ("approval.request", "与单次执行参数绑定；DSH 本地审批器负责回填"),
    "tools/pre-execute": ("tool.before", "DSH 不改调用参数；分开处理调用取消与整轮取消"),
    "tools/execute": ("tool.around", "限定当前调用；超时撤回须等待下游确认退出"),
    "tools/post-execute": ("tool.after", "结果投影和副作用事实保留；原生带来源上下文须另验"),
    "tools/result": ("tool.finished", "最终不可变结果和派发身份；完整观察者投影待验"),
    "tools/change": ("tool.catalog.changed", "目录发布修订通知，作用域和绑定由 Rust 控制"),
    "session/event": ("session journal", "事件与游标、作用域、转录保真等级"),
    "session/created": ("session.open", "转译当前已提交身份"),
    "session/disposed": ("session.close", "会话拥有者关闭及历史保留"),
    "session/flush": ("session.checkpoint, session.store", "确认日志已持久化再允许模型或工具派发"),
    "subagent/start": ("agent.delegate.open", "父子关系、子任务类型及作用域"),
    "subagent/end": ("agent.delegate.finished", "子任务完成观察；早于提交的可阻断阶段须另有协议"),
    "compaction/summary-error": ("context.compactor", "压缩报错与重试需要原生能力许可"),
    "user-questions/request": ("user.interaction", "结构化提问、目标和答案关联"),
    "skills/change": ("skill.catalog.changed", "版本、来源和生效状态"),
    "commands/change": ("command.changed", "动态命令接口的可见性"),
    "schedule/resolve-agent": ("scheduler", "触发前目标受理权见 Agent 路由"),
    "schedule/changed": ("scheduler", "观察计划修订和取消结果"),
    "connection/request": ("gateway.ingress", "DSH 原生消息协议可由边缘适配；授权归身份与策略"),
    "session-telemetry/record": ("telemetry", "脱敏、权限和时序；业务恢复读会话账本"),
}
DSH_VERIFIED = {"tools/pre-execute", "tools/execute", "tools/post-execute"}

OPENCLAW_STAGES = {
    "before_model_resolve": "model.route",
    "before_model_request": "model.request",
    "model_call_started": "model.started",
    "model_call_ended": "model.finished",
    "llm_input": "model.request 观测",
    "llm_output": "model.output 观测",
    "agent_turn_prepare": "turn.prepare",
    "before_agent_run": "turn.admit",
    "before_prompt_build": "context",
    "before_agent_reply": "reply.source",
    "before_agent_finalize": "turn.before_finish",
    "agent_end": "turn.finished",
    "run_stopped": "turn.stop.requested",
    "before_compaction": "context.compactor",
    "after_compaction": "context.compactor 观测",
    "before_tool_call": "tool.before",
    "after_tool_call": "tool.after 观测",
    "tool_result_persist": "session journal 结果投影",
    "before_message_write": "session journal 写入策略",
    "session_start": "session.open",
    "session_end": "session.close",
    "before_reset": "session.reset 观测",
    "before_channel_ingress": "channel.ingress 策略",
    "inbound_claim": "channel.ingress 入口所有权",
    "channel_pairing_requested": "identity",
    "message_received": "channel.received",
    "message_sending": "channel.before_send",
    "reply_payload_sending": "channel.reply.payload",
    "message_sent": "channel.delivered",
    "subagent_delivery_target": "agent.delegate 输出路由",
    "subagent_spawned": "agent.delegate.open",
    "subagent_progress": "agent.delegate.progress",
    "subagent_ended": "agent.delegate.finished",
    "gateway_start": "gateway.lifecycle.started",
    "gateway_stop": "gateway.lifecycle.stopping",
    "heartbeat_prompt_contribution": "scheduler, context.contributor",
    "cron_reconciled": "scheduler",
    "cron_changed": "scheduler",
    "skill_changed": "skill.catalog.changed",
    "before_dispatch": "gateway.ingress 路由候选",
    "reply_dispatch": "gateway.ingress 会话回复",
    "before_install": "host@1 安装准入",
    "resolve_exec_env": "sandbox 工作环境扩展",
}


def fetch(location):
    with urlopen(Request(location, headers={"User-Agent": "curl/8.5.0"}), timeout=20) as reply:
        return reply.read().decode()


def checked(rows, declared, source):
    if set(rows) != set(declared):
        raise ValueError(f"{source} audit changed: missing {set(declared) - set(rows)}, stale {set(rows) - set(declared)}")


def inventory(openclaw):
    yield ("ecosystem", "event", "native_dispatch", "owner_or_stage", "behavior_or_boundary", "evidence")
    claude = fetch(CLAUDE).split("## Hook events", 1)[1].split("## Prompt-based hooks", 1)[0]
    claude_events = re.findall(r"^### ([A-Z][A-Za-z]+)\s*$", claude, re.M)
    checked(CLAUDE_STAGES, claude_events, "Claude Code")
    for event in claude_events:
        status = "AIOS 已实测命令子集" if event in CLAUDE_VERIFIED else "公开语义已核对；待适配"
        if event == "PostToolUseFailure":
            status = "AIOS 已实测派发后已知失败；取消和执行状态未知待分别验收"
        if event == "Stop":
            status = "原版 Claude Code 与 Rust、OpenClaw、DSH Loop 实测同一命令配置续跑"
        yield ("claude-code", event, "配置化处理器", *CLAUDE_STAGES[event], status)
    dsh = fetch(DSH)
    declared = dsh.split("<!-- BEGIN GENERATED event-producer-consumer:events -->")[1].split("<!-- END GENERATED")[0]
    events = re.findall(r"^\| `([^`]+)` \| `([^`]+)` \| \[`([^`]+)`", declared, re.M)
    if len(events) != 94:
        raise ValueError(f"DSH declared event count changed: {len(events)}")
    if set(DSH_STAGES) - {event for event, _, _ in events}:
        raise ValueError("DSH event mapping references an undeclared event")
    for event, mode, source in events:
        stage, behavior = DSH_STAGES.get(event, ("DSH 原生作用域", "由原生声明者及派发者管理；需要跨生态时逐项声明"))
        status = "工具配置实证" if event in DSH_VERIFIED else "源码与声明已核对"
        if event == "agent/turn-stopping":
            status = "原版 DSH Loop 接入 Rust 的续跑决策；独立 DSH 插件载入未验收"
        if event == "session/event":
            status = "三种 Loop 的已结算轮次经原版 SessionStore 与 TokenMeter 验收；流式事件与重放待接"
        if event in {"agent/pre-step", "llm/stream", "session/flush"}:
            status = "已验原版 DSH Loop 的检查点策略和 JSONL 耐久边界，跨 Loop 派发待接"
        if event == "tools/execute":
            status = "已验跨生态工具超时，原版 DSH Loop 的检查点失败可阻断工具派发"
        if event in {"session/created", "session/disposed"}:
            status = "已验会话观察投影的种子、会话世代切换和撤回；实时会话全生命周期待映射"
        if event == "system-prompt/assemble":
            status = "已验原版工作目录的会话快照与模型上下文"
        yield ("dsh@0.2.2-rc.5", event, f"{mode} · {source}", stage, behavior, status)
    undeclared = dsh.split("<!-- BEGIN GENERATED event-producer-consumer:undeclared -->")[1].split("<!-- END GENERATED")[0]
    for event in re.findall(r"^\| `([^`]+)`", undeclared, re.M):
        if event == "agent/request":
            yield ("dsh@0.2.2-rc.5", event, "原生 waterfall", "model.route",
                   "按目标预算检查，必要时授权旧模型摘要，失败阻止目标推理",
                   "已验原版换模压缩和失败恢复；其他原生路由回调待接")
            continue
        yield ("dsh@0.2.2-rc.5", event, "框架内部或文档未声明", "DSH 原生作用域", "兼容面须有独立公开契约和权威调用方", "已核对原生事件清单")
    source = openclaw.read_text()
    hooks = source.split("const PLUGIN_HOOK_METADATA=", 1)[1].split(";const", 1)[0]
    model = source.split("const MODEL_HOOK_METADATA=", 1)[1].split(";", 1)[0]
    names = re.findall(r"(?:^|[,{])(\w+):\{", hooks + "," + model)
    checked(OPENCLAW_STAGES, names, "OpenClaw")
    for event, owner in OPENCLAW_STAGES.items():
        status = ("原版 runner 已验收所声明的子集"
                  if event in {"before_agent_run", "before_tool_call", "after_tool_call", "before_agent_finalize"}
                  else "发行包声明已核对")
        if event == "before_reset":
            status = "已验显式重置提交前的旧会话快照；观察失败不否决重置"
        if event == "before_model_request":
            yield ("openclaw@2026.12.4", event, "Plugin API typed hook", owner,
                   "改写实际 HTTP 请求，保留模型、工具授权和账本，检查最终输入预算",
                   "已验三种 Loop、DSH 摘要、前后台委派及 OpenClaw 会话维护")
            continue
        if event in {"model_call_started", "model_call_ended"}:
            yield ("openclaw@2026.12.4", event, "Plugin API typed hook", owner,
                   "实际模型请求按调用 ID 关联，异步投递作用域和传输元数据",
                   "已验三种 Loop、前后台委派、DSH 摘要失败重试及取消；流式指标待接")
            continue
        if event == "agent_end":
            yield ("openclaw@2026.12.4", event, "Plugin API typed hook", owner,
                   "会话账本提交后观察终态、执行记录和原轮次身份；要求会话读取授权",
                   "已验三种 Loop、续跑、拒绝、显式取消、重置和热拔；原生转录锚点待接")
            continue
        if event == "run_stopped":
            yield ("openclaw@2026.12.4", event, "Plugin API typed hook", owner,
                   "按入口接受的显式停止报告会话和 Run ID，保留来源和批量范围",
                   "已验本地停止、原版 Gateway chat.abort、/stop、批量映射和去重；仅清队列待接")
            continue
        if event == "session_end":
            status = "已验显式重置提交后的旧、新会话标识及限时转录读取；其他结束原因待接"
        if event == "gateway_start":
            status = "已验原版 Gateway 就绪后触发；插件换绑时为新实例同步当前网关"
        if event == "gateway_stop":
            status = "已验原版 Gateway 关闭和插件换绑；停止前先撤销启动信号"
        yield ("openclaw@2026.12.4", event, "Plugin API typed hook", owner,
               "映射需核对触发者、覆盖范围和可兑现的效果", status)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--openclaw-hook-types", type=Path, required=True)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    output = io.StringIO()
    rows = list(inventory(args.openclaw_hook_types))
    csv.writer(output, delimiter="\t", lineterminator="\n").writerows(rows)
    path = ROOT / "docs/hook-inventory.tsv"
    if args.check:
        if path.read_text() != output.getvalue():
            raise SystemExit("hook inventory differs from the verified mapping")
    else:
        path.write_text(output.getvalue(), encoding="utf-8")
    print(f"Checked {len(rows) - 1} Claude Code, DSH and OpenClaw hook/event entries")


if __name__ == "__main__":
    main()
