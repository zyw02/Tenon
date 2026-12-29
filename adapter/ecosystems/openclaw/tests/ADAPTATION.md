# OpenClaw 外部插件适配总表

本轮对目标目录的 **23 个插件逐个进行了真实加载/装配尝试**。下表中的“通过”只指明确声明的能力子集，不代表完整 OpenClaw 兼容。所有外部插件均通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 定位，不修改原源码、不复制插件或 `node_modules`。

主验证环境为官方 `dsh --profile web` 和 `standard` preset。离线自动测试使用专属 Web Agent 测试契约和 scripted model；这不等于真实 DeepSeek 或浏览器手工验收。

| 插件 | 当前结果 | 已验证或阻塞位置 | 详细记录 |
|---|---|---|---|
| correlation-id-generator | 直接工具子集通过 | 外部原版的工具注册、真实执行、details、Web、B 重启和清理 | [记录](correlation-id-generator/ADAPTATION.md) |
| dispatch-plugin | 部分通过 | 原 `message_received` 在 DSH pre-step 执行；Gateway 字段不伪造 | [记录](dispatch-plugin/ADAPTATION.md) |
| sessionKey-dispatch | 降级 | 前后工具 Hook 可用；DSH 禁止参数改写，因此 sessionKey 命令注入明确失败 | [记录](sessionKey-dispatch/ADAPTATION.md) |
| frontend-persist-binder | 降级通过 | 真实绑定、dummy 凭证快照、CID 注入和重启 resume；prompt 上下文持久化有差异 | [记录](frontend-persist-binder/ADAPTATION.md) |
| context-env-exporter | 未适配 | `resolve_exec_env` 缺少允许 AIOS_* 的执行环境契约 | [记录](context-env-exporter/ADAPTATION.md) |
| dag-engine | 部分通过 | 原围栏、直接工具、无 details 结果和三种 Hook；完整 DAG 业务链未验收 | [记录](dag-engine/ADAPTATION.md) |
| workspace-isolation | 部分通过 | 真实越界 read 阻断、允许 read、Session 清理；子代理时序未验收 | [记录](workspace-isolation/ADAPTATION.md) |
| frontend-refresh-trigger | 降级通过 | turn/end 驱动原 Hook 和 detached 脚本；实际 cosight CLI 刻意不提供 | [记录](frontend-refresh-trigger/ADAPTATION.md) |
| model-fault-guard | 未适配 | OpenClaw AssistantMessageEventStream 与 DSH StreamChunk 没有等价转换契约 | [记录](model-fault-guard/ADAPTATION.md) |
| otaf-skills-auth | 未适配 | lru-cache 已真实解析；`before_skills_resolve` 缺少过滤/拒绝 waterfall | [记录](otaf-skills-auth/ADAPTATION.md) |
| a2a-gateway | 依赖阻塞 | 缺 `@a2a-js/sdk` 等，尚未进入 Gateway/工具/服务语义验证 | [记录](a2a-gateway/ADAPTATION.md) |
| agentloop | 依赖阻塞 | 缺 `@zte/agentloop-sdk` 等，Agent Harness 未验证 | [记录](agentloop/ADAPTATION.md) |
| hai-canvas-protocol | 未适配 | SDK core 别名生效；`registerChannel` 及 Channel runtime 未实现 | [记录](hai-canvas-protocol/ADAPTATION.md) |
| hai-protocol | 未适配 | `registerChannel` 未实现；另有路由、runtime 和缺失 Skill 目录 | [记录](hai-protocol/ADAPTATION.md) |
| observability-trace-plugin | 依赖阻塞 | runtime 入口存在；缺 OTel SDK/exporter/resources，Hook 与 SSE 未验证 | [记录](observability-trace-plugin/ADAPTATION.md) |
| otaf_channel | 未适配 | 真实 Channel 入口、ESM ws 和 full 模式已加载；registerChannel/生命周期未支持 | [记录](otaf-channel/ADAPTATION.md) |
| plan-act | 宿主配置边界 | SDK 导出迁移门面已生效；当前缺真实 api.config.plugins，factory/middleware 未运行 | [记录](plan-act/ADAPTATION.md) |
| task-management | 未适配 | croner 可解析；17 个 `tm.*` Gateway 方法没有对应专属契约 | [记录](task-management/ADAPTATION.md) |
| uac-auto | 依赖阻塞 | 缺 axios；未访问真实 UAC，gateway_start 和续期未验证 | [记录](uac-auto/ADAPTATION.md) |
| http-adapter-plugin | 外部布局阻塞 | 原版绝对路径导入不存在，未擅自改写 | [记录](http-adapter-plugin/ADAPTATION.md) |
| noe-http-plugin | 未适配 | `registerHttpRoute` 的跨进程请求/响应/流式/auth 契约未实现 | [记录](noe-http-plugin/ADAPTATION.md) |
| noe-intervene-plugin | 外部布局阻塞 | manifest BOM 可解析；原版绝对路径导入不存在，Hook 未运行 | [记录](noe-intervene-plugin/ADAPTATION.md) |
| noe-websocket-channel | 依赖声明阻塞 | ws 未在原 package 中声明，禁止从 pinned release 静默借用 | [记录](noe-websocket-channel/ADAPTATION.md) |

## 测试口径

默认 Rust 回归不依赖外部插件目录，保留已有 fixture 和单元测试。外部测试为显式 ignored；运行时设置：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test plugin-admission -- --ignored --nocapture --test-threads=1
```

`plugin-admission` 的通过表示“观察到了预期的明确失败并清理资源”，不表示插件功能通过。各插件记录中列出了真实功能测试或反例的独立命令。

本轮已对 7 个已有功能路径逐一运行真实 DeepSeek：correlation 同时通过 sdk-minimal 和 Web 真实用例，dispatch、sessionKey、dag-engine、frontend-persist-binder、frontend-refresh-trigger、workspace-isolation 各通过对应的 Web 单回合真实用例。全部为 deepseek-flash、reasoning off、512 output tokens。真实外部业务服务和浏览器手工测试仍未运行；未适配/依赖阻塞插件没有通过真实模型来掩盖装配失败。
