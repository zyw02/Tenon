# OpenClaw 外部插件适配总表

本轮对目标目录的 **23 个插件逐个进行了真实加载/装配尝试**，并新增第二轮隔离补齐依赖或显式别名的边界探测。下表中的“通过”只指明确声明的能力子集或观察到的预期边界，不代表完整 OpenClaw 兼容。所有外部插件均通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 定位，不修改原源码、不复制插件或 `node_modules`。

主验证环境为官方 `dsh --profile web` 和 `standard` preset。离线自动测试使用专属 Web Agent 测试契约和 scripted model；这不等于真实 DeepSeek 或浏览器手工验收。

| 插件 | 当前结果 | 已验证或阻塞位置 | 详细记录 |
|---|---|---|---|
| correlation-id-generator | 直接工具子集通过 | 外部原版的工具注册、真实执行、details、Web、B 重启和清理 | [记录](correlation-id-generator/ADAPTATION.md) |
| dispatch-plugin | 部分通过 | 原 `message_received` 在 DSH pre-step 执行；Gateway 字段不伪造 | [记录](dispatch-plugin/ADAPTATION.md) |
| sessionKey-dispatch | 降级 | 前后工具 Hook 可用；DSH 禁止参数改写，因此 sessionKey 命令注入明确失败 | [记录](sessionKey-dispatch/ADAPTATION.md) |
| frontend-persist-binder | 降级通过 | 真实绑定、dummy 凭证快照、CID 注入和重启 resume；prompt 上下文持久化有差异 | [记录](frontend-persist-binder/ADAPTATION.md) |
| context-env-exporter | 未适配 | 当前 DSH 只有受管 `DSH_*` 环境接缝，缺少在命令子进程注入 `AIOS_SESSION_ID/KEY` 的等价环境贡献契约 | [记录](context-env-exporter/ADAPTATION.md) |
| dag-engine | 部分通过 | 原围栏、直接工具、无 details 结果和三种 Hook；完整 DAG 业务链未验收 | [记录](dag-engine/ADAPTATION.md) |
| workspace-isolation | 部分通过 | 真实越界 read 阻断、允许 read、Session 清理；子代理时序未验收 | [记录](workspace-isolation/ADAPTATION.md) |
| frontend-refresh-trigger | 降级通过 | turn/end 驱动原 Hook 和 detached 脚本；实际 cosight CLI 刻意不提供 | [记录](frontend-refresh-trigger/ADAPTATION.md) |
| model-fault-guard | 未适配 | 当前 DSH 传递 `StreamChunk` 流，缺少 OpenClaw AssistantMessageEventStream 的等价转换与 `push(done)` 注入契约 | [记录](model-fault-guard/ADAPTATION.md) |
| otaf-skills-auth | 未适配 | lru-cache 已真实解析；当前只有技能变化通知，缺少 `before_skills_resolve` 的过滤/拒绝决策入口 | [记录](otaf-skills-auth/ADAPTATION.md) |
| a2a-gateway | SDK 契约阻塞 | 第一轮默认缺 `@a2a-js/sdk`；第二轮在 `/tmp` 隔离补依赖后，当前 pinned SDK 缺少 `withOperatorApprovalsGatewayClient`（不以 `createOperatorApprovalsGatewayClient` 等价替代），Gateway 业务未运行 | [记录](a2a-gateway/ADAPTATION.md) |
| agentloop | 依赖阻塞 | 第一轮默认缺 `@zte/agentloop-sdk`；第二轮无功能测试，`@zte/agentloop-sdk@6.26.30-b5` 公共 npm 404、本地未找到，无法进一步判断业务适配，不等于永远不适配 | [记录](agentloop/ADAPTATION.md) |
| hai-canvas-protocol | 未适配 | SDK core 别名生效；当前 DSH Web 缺少 `registerChannel` 及完整 Channel 消息宿主/runtime，不是只缺一个函数 | [记录](hai-canvas-protocol/ADAPTATION.md) |
| hai-protocol | 未适配 | 当前 DSH Web 缺少 `registerChannel` 及完整 Channel/runtime；另有路由、Hook 和缺失 Skill 目录 | [记录](hai-protocol/ADAPTATION.md) |
| observability-trace-plugin | Hook 边界阻塞 | 第一轮默认缺 OTel 依赖；无 endpoint 时原插件主动 return，不算适配成功；第二轮隔离补 OTel + dummy endpoint 后只到达当前未映射 `gateway_start`，Hook/OTel 导出未验证 | [记录](observability-trace-plugin/ADAPTATION.md) |
| otaf_channel | 未适配 | 真实 Channel 入口、ESM ws 和 full 模式已越过；当前缺少 `registerChannel` 及配套 Channel runtime/生命周期 | [记录](otaf-channel/ADAPTATION.md) |
| plan-act | 宿主配置边界 | SDK 导出迁移门面已生效；当前缺真实 `api.config.plugins`，不能在缺少配置时继续，factory/middleware 未运行 | [记录](plan-act/ADAPTATION.md) |
| task-management | 未适配 | croner 可解析；17 个 `tm.*` 是 Gateway RPC，当前宿主没有注册/调用入口 | [记录](task-management/ADAPTATION.md) |
| uac-auto | runtime 边界阻塞 | 第一轮默认缺 axios；第二轮隔离补 axios 后，当前缺 `api.runtime.state`（`reading 'state'`）；真实 UAC/Gateway 未访问，不能模拟登录续期 | [记录](uac-auto/ADAPTATION.md) |
| http-adapter-plugin | HTTP 路由边界阻塞 | 默认仍不改写绝对 import；显式 `AIOS_OPENCLAW_MODULE_ALIASES` + `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 后到达当前未实现 `registerHttpRoute`；HTTP route/req/res/stream/auth 跨进程契约未实现 | [记录](http-adapter-plugin/ADAPTATION.md) |
| noe-http-plugin | 未适配 | 当前宿主缺少 `registerHttpRoute` 的跨进程请求/响应/流式/auth 契约，路由与外部 HTTP 未验证 | [记录](noe-http-plugin/ADAPTATION.md) |
| noe-intervene-plugin | Hook 边界阻塞 | 默认仍停在未改写的绝对 import；显式别名 + ws 许可后到达当前未映射 `before_message_write`；固定 `/home/noe-cosight-pro/src/logs` 日志写入因 EACCES 失败，未修改路径也未声称成功 | [记录](noe-intervene-plugin/ADAPTATION.md) |
| noe-websocket-channel | HTTP 路由边界阻塞 | 默认禁止静默借用未声明 `ws`；显式 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 只越过加载到达当前未实现 `registerHttpRoute`，HTTP upgrade/service 生命周期未实现 | [记录](noe-websocket-channel/ADAPTATION.md) |

## 测试口径

默认 Rust 回归不依赖外部插件目录，保留已有 fixture 和单元测试。外部测试为显式 ignored；第一轮默认准入运行时设置：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test plugin-admission -- --ignored --nocapture --test-threads=1
```

`plugin-admission` 的 13 个测试顺序实际运行通过，表示“观察到了第一轮默认路径的明确失败并清理资源”，不表示插件功能通过，也不得被第二轮显式注入选项覆盖。各插件记录中列出了真实功能测试或反例的独立命令。

第二轮新增 `tests/second-pass-admission.rs`，所有 6 个测试在设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 及对应选项后顺序实际运行通过：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test second-pass-admission <测试名> -- --ignored --nocapture
```

第二轮按测试分别使用 `AIOS_OPENCLAW_DEPENDENCY_ROOT`（`/tmp` 隔离依赖目录）、`AIOS_OPENCLAW_MODULE_ALIASES`（显式绝对路径映射 JSON）和 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws`（仅测试操作者显式许可）。这些选项只在对应测试中显式设置，默认路径和源码均不改写。6 个测试通过只表示观察到了预期边界并完成清理，不表示插件功能通过，更不代表真实外部服务已运行。

本轮已对 7 个已有功能路径逐一运行真实 DeepSeek：correlation 同时通过 sdk-minimal 和 Web 真实用例，dispatch、sessionKey、dag-engine、frontend-persist-binder、frontend-refresh-trigger、workspace-isolation 各通过对应的 Web 单回合真实用例。全部为 deepseek-flash、reasoning off、512 output tokens。真实外部业务服务和浏览器手工测试仍未运行；未适配/依赖阻塞插件没有通过真实模型来掩盖装配失败。第二轮新增边界探测没有改变这 7 个真实 DeepSeek 通过结论，也没有让其余插件通过真实模型运行。
