# AIOS Agent 动态组装穿刺

本篇记录原型演进的首批实验。最新的独立 Rust Agent、DSH Loop、跨生态 Hook 与持久化证据见 [AIOS Agent 契约与多生态穿刺](agent-contract-and-compatibility.md)。

## 结论

DSH 的能力清单值得用来核对 Agent 的模块边界。直接沿用该清单和它的运行语义，无法完整兼容 OpenClaw、Claude Code 和 LangChain。DSH 的内核业务约定包含进程内 `ctx` 对象、作用域、会话日志投影、工具分发状态和 Hook 输入输出。跨生态组装需要 AIOS 定义独立的业务契约，并由每个适配器声明可以兑现的行为。穿刺沿用现有 Agent v0.2 槽位定义，先实现可运行的一条路径。 [DSH 能力清单](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/docs/capability-seams.md)

| 生态 | DSH 原语直接套用时的限制 | 本次验证 |
| --- | --- | --- |
| DSH | 包可以依赖原生 Agent、会话、工具注册表和作用域。仅转发事件名称无法重建依赖对象。部分 around Hook 还会替换取消信号。 | 真正加载 DeepSeek Cordis 4.1.0。用原生方式注册 `tools/pre-execute`、`tools/execute`、`tools/post-execute`，分别验证拒绝、跨进程 `next()` 和结果改写。含原生服务依赖的 DSH 插件需要额外映射。 [DSH 声明](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/core/tools/src/events.ts) |
| OpenClaw | 插件挂在 OpenClaw 的 Agent 生命周期和工具策略上。工具参数修改、拦截、审批、上下文装配和 Gateway 会话语义由源宿主执行。 | 用官方 2026.12.4 Gateway 和公开 SDK 的 `runAgentLoop` 分开接入。保留 Gateway 的原协议和产品历史，AIOS 装配 Loop、调用工具和保持执行历史。OpenClaw 原生插件 SDK 全量对接尚无验收。 [工具 Hook](https://docs.openclaw.ai/plugins/hooks/tool-policy) · [CLI 后端](https://docs.openclaw.ai/plugins/cli-backend-plugins) |
| Claude Code | DSH 已自行写了实验性桥。其文档明确列出只支持部分命令 Hook。`PreToolUse` 的 `updatedInput` 会记录提示，但实际参数不修改，还有原生事件和处理器类别未覆盖。这一项就足以排除完全兼容。 | 执行原生 stdin/stdout 格式的 `PreToolUse` 命令，验证改写真的到达 LangChain 工具、退出码 2 拒绝，以及 `ask` 在没有审批者时阻断。AIOS 保留本地授权裁决。 [DSH 兼容限制](https://github.com/deepseek-ai/deepseek-harness/blob/da0d9842537f4ce472691d53ad9467eaa5a0b0a8/packages/experimental/hooks-claude-code/README.md#known-limitations-and-deferred-work) · [Claude Code Hook](https://code.claude.com/docs/en/hooks#pretooluse) |
| LangChain | `BaseTool` 的普通输入输出能对接。部分工具和中间件依赖 LangGraph 注入的 `state`、`store` 或 `Command`，它们可以改图状态或改变下一节点。DSH 工具结果不具备这些语义。 | 用实际的 LangChain Core 1.9.2 执行 `@tool`。适配器拒绝已识别的隐式运行态、图命令、独立 artifact 和直接结束回合模式。图状态、中间件全生态及持久 checkpoint 未验收。 [工具](https://docs.langchain.com/oss/python/langchain/tools) · [中间件](https://docs.langchain.com/oss/python/langchain/middleware/custom) |

## Rust Agent 原语

- **入口、会话和轮次。** `agent.entry` 受理、查询、取消。 `session.manager` 管会话世代，`turn.coordinator` 管受理去重、活动轮次和唯一终态。穿刺中后两个槽由同一内存账本提供。Loop 不持有入口或网络连接。已有受理键重试返回原 Ticket，同键异正文拒绝。当前同一会话只有一个活动轮次，忙时由入口拒绝，新世代能取消旧轮次。 [实现](../agent/src/entry.rs)
- **工作流与能力。** `loop` 只推进轮次。 `context` 负责模型输入，`model` 负责推理。 `tool.catalog` 和 `tool.handler` 通过同名的作用域绑定配对。`tool.executor` 负责受权派发，`policy` 与 `approval` 针对最终参数判定。原生 Rust Loop 和 OpenClaw Loop 走同一组模型、工具和 Hook 接口。 [实现](../agent/src/ports.rs)
- **Hook 的决定由动作所有者落实。** 观察事件没有改写权。决策能放行、改写、拒绝、请求审批或取消。模型与工具链支持有返回值的包裹，`next()` 可省略，最多调用一次。工具执行前先跑全部决策，再按最终参数审批。一个插件的放行无法覆盖其他插件的否决。执行后的结果改写和观察发生在工具调用之后。需要重试、图跳转或恢复等行为时，应另行明确能力、作用域和执行权。 [实现](../agent/src/ports.rs)
- **统一适配。** 每个适配器在内核登记组件，声明提供的工具、Loop 和 Hook 类型。准备阶段按协议版本启动进程并校验自报能力。在一个组件实例中可以登记多个槽。外部 Loop 只能调用宿主授予的模型和工具方法，around Hook 只能就当前请求调用 `next`。确认撤回并排空后，适配器请求子进程清理再回收，异常进程按超时回收，已退出的进程由内核故障通道撤回服务。原生 Rust 的装配无须子进程。 [注册与映射](../agent/src/adapter.rs) · [进程通信](../agent/src/adapter/process.rs)

## 动态组装

1. **登记工厂。** 运行中的底座用 `adapter::install` 登记新插件。此时它可被选择，已有 Agent 的可见能力保持原样。
2. **声明目标。** `AgentLayout` 逐 Agent 选择 Loop、工具目录/执行器和按序 Hook。多个槽来自同一组件时只启动一次。保留会话账本与作用域，切换 Loop 时原会话身份和历史随账本继续。
3. **准备候选。** 读取已发布的注册表快照并检查版本、名称、组装关系和容量。准备阶段启动新增或改变的组件。插件声明和握手不一致时，候选失败，当前入口和修订号继续服务。
4. **一次发布。** 对已有 Agent，以快照为基准提交完整目标装配。并发变更按内核的陈旧快照检查处理。提交后的请求使用新视图。已进入执行的调用使用借用的旧服务视图，直至完成。仅取得 Ticket 而尚未取得执行视图的请求，在旧入口退役后可能得到显式失败终态。故障撤回可以阻止旧视图的新依赖调用。
5. **退役与注销。** 已撤下的组件从新视图立即消失。等旧调用排空后做清理、回收子进程，最后注销工厂。旧调用还持有插件时注销会被拒绝。
6. **Gateway 单独装配。** Gateway 的监听器和进程在独立作用域，访问宿主配置锁定的 Agent 入口。切换 Loop 时，Gateway 继续监听同一端口，下一轮解析到新的入口服务。卸载 Gateway 后，同一 Agent 还能经本地入口续接原会话。 [装配实现](../agent/src/composition.rs) · [Gateway](../agent/src/gateway.rs)

CLI 支持用 `install_worker` 或 `install_dsh_plugin` 登记组件，再以 `assemble` 提交目标装配和当前修订号。Rust 在发布前校验工具目录和组件配对，同名工具会使候选失败。组件撤下并排空后可用 `uninstall` 注销。运行时登记和装配保存在进程内，会话账本独立持久化。 [CLI 实现](../agent/examples/cli/agent.rs) · [运行时装配测试](../agent/tests/native_agent.py)

## 穿刺验收与范围

- 内核新增 `once` 和 `prepend`，验证递归事件下的一次性和插队顺序。服务注入、失败传播、可观察作用域仍以 AIOS 自己的行为约定为准。组合型决策 Hook 走 Agent 层的类型化调用。 [Cordis 对拍](cordis-parity.md)
- 用运行中登记的 Python 工具完成实际调用，再卸载并注销。另一个用例在模型等待时撤掉工具，证明旧轮次仍用旧工具完成，新轮次只看到新装配。单进程的 Hook 回调也实际重入该进程提供的工具。 [装配测试](../agent/tests/composition.rs)
- OpenClaw 官方 Loop 在同一内核用 DSH Hook 包住 Python 工具。Claude Code 命令 Hook 在 Rust Loop 中改写真实 LangChain 工具参数并阻断执行。四种生态也在同一轮对拍，OpenClaw Loop 执行，Claude Code 改写入参，DSH 包裹调用并改写结果，LangChain 实际执行工具。Gateway 的原生 `agent` RPC 第一轮到 Rust Loop，第二轮经同一 Gateway 到 OpenClaw Loop，`chat.history` 读回两轮。卸载后端口释放，本地入口在原会话完成第三轮。 [原生 Gateway 验收](../agent/tests/openclaw_gateway.py)

有意保留的穿刺边界包括内存会话、脚本模型、单会话单活动轮次、文本与 JSON 工具、可信本地进程、同步调用及有限等待。Gateway 是正式 OpenClaw 发行版进程，通过支持的 CLI 后端接口转入 AIOS。这个结果证明 Gateway 和 Loop 能独立装配及换绑。它不等于已经裁剪 Gateway 的所有原生内部模块，也不代表已复现所有控制面、流式事件、取消、故障恢复或生产资源指标。进程适配独立在 `aios-agent`，没有给纯内核增加生产依赖。

## DSH 原生工具生态的跨宿主验证

同一套 Rust 槽位承载 DSH、OpenClaw 和 Claude Code 插件行为。适配器在原生一侧保留各自的加载方式，在 Rust 一侧发布统一接口。这次在 Agent crate 中落地 `tool.catalog`、`tool.handler` 和独立可绑定的 `tool.executor`、`policy`、`approval`。替换派发或最终参数策略时可以保留原工具实例。Rust 授予特定调用的 `next` 权限，适配器只能沿该调用继续派发。 [工具契约和派发](../agent/src/ports.rs) · [装配](../agent/src/composition.rs)

| 验证路径 | 行为与判据 |
| --- | --- |
| 原版 DSH 超时插件控制 OpenClaw 官方 `exec` | Rust 将活动工具目录投影到真正的 DSH `ToolsService`。原版插件读取 `ctx.tools.get` 的配置，经带调用身份的控制帧向 Rust 发出取消，再传入 OpenClaw 工具的 `AbortSignal`。用运行中的 shell 及其子进程校验退出，然后才接受 DSH 的 `TOOL_TIMEOUT`。同时验证调用方主动取消能清理 OpenClaw 进程。 |
| 运行时重新装配 | 短、长时限分别由 Rust 选中，插件按当前配置改变行为。运行中登记新 DSH 插件实例，再换绑和撤回。校验 DSH Runtime 激活修订保持一致，退役插件能注销，另一个 Agent 的并行工具调用及修订保持有效。 |
| OpenClaw Loop 消费 DSH 工具 | 从 DSH npm 发行版挂载原样的 `load_workspace_dependencies` 工具，使用原生工具注册及执行器。OpenClaw Loop 调用它，Claude Code command Hook 使用原生 stdin/stdout 格式重写实参，拒绝时阻断派发。测试数据只提供原生工具所需的可读路径，不执行其中的程序。 |
| 跨生态 Hook 组合 | OpenClaw Worker 使用对应发行版的原生 Hook runner，保留前置处理器各自读取原始参数的行为。OpenClaw 请求审批并冻结参数时，后续 Claude Code Hook 试图修改参数会被 Rust 拒绝。只开放兼容的单次授权，原生审批回调及持久授权选项需要独立适配。 |
| DSH 前台工作流 | 在同一会话换绑 Rust、OpenClaw 和 DSH Loop 后运行原版 `workflow`。原版 `ctx.subagents` 选中 `aios` 提供者，并发创建的两个子任务都调用获准的 Rust 工具，再将结果交给工作流。 |
| DSH 后台子任务 | 原版 `subagent` 在 DSH Loop 中先返回名称。换绑 OpenClaw Loop 后，子任务仍使用原装配授权的 Rust 工具，父会话用新 Loop 处理结果。分别验证原版 `interrupt_agent` 按名中断、跨会话拒绝、重启通知和重置隔离。 |
| DSH 收件箱 | OpenClaw Loop 调用原版 `wait_agent`，子任务仍可调用同一 DSH Worker 的工具。子任务终态和实时用户输入都能唤醒等待。 |
| 运行中追加输入 | Rust、OpenClaw 和 DSH Loop 在工具执行后或结束前接收输入。运行中换绑后，仍用原轮绑定的 Claude Hook 审查这一输入。另验去重与中断回执。 |

DSH 适配器为每个绑定创建独立的 Cordis Context，可通过 `dependencies` 挂载原生提供者。`working_directory` 同时绑定工具和模型上下文。Rust 按会话世代持有目录，适配器为每次操作创建可供原版插件使用的 DSH Session，投影目录并运行原版校验、回退和提示词组装。变更写入 Rust 后才返回成功。工具切换到 OpenClaw Loop、卸载重装和宿主重启后，目录仍可恢复。原生对象和事件限于已适配的工作目录行为。 [DSH Runtime](../agent/adapters/dsh-runtime.mjs) · [会话验收](../agent/tests/native_agent.py)

## OpenClaw 插件包装配

经 OpenClaw 安装器获取插件后，AIOS 的 Worker 用原版加载器读取包清单、校验配置并登记能力。Rust 将工具和 Hook 绑定到目标 Agent，负责派发、切换和撤回。工具声明依赖工作区或插件注册了未支持的 Hook 时，候选失败。插件调用尚未投影的宿主接口时会收到显式错误。 [适配器](../agent/adapters/openclaw-package.mjs) · [原版工具契约](https://docs.openclaw.ai/plugins/agent-tools)

Worker 通过 `install_worker` 登记，参数为 `openclaw-package.mjs`、OpenClaw 2026.12.4 安装根目录和插件描述文件。描述文件包含原生 `id`、已安装包路径 `root`，以及可选的 `config`、`optionalTools` 和 `allowConversationAccess`。实测同一插件的工具可由 Rust Loop 和 DSH Loop 调用，Hook 可拦截原版 DSH 工具。换绑新版配置后，旧实例执行原版清理。 [端到端测试](../agent/tests/native_agent.py)

原版 Lossless Claw 1.3.0 通过 `--lossless-root` 纳入 CLI 验收。测试覆盖接管已有会话、生成摘要、上下文超限恢复，以及撤下引擎后读取 Rust 原始会话。原版 `lcm_expand_query` 通过 Rust 管理的临时子任务检索原文。配置 `AIOS_DSH_ROOT` 时用 DSH Loop 驱动子任务，验证其调用原版 DSH 工具时，Claude Code 命令 Hook 能改写参数、拒绝执行和处理结果。运行中撤下工具和 Hook 后，Lossless Claw 保持运行，已受理的子任务正常完成，新子任务失去调用权。 [端到端测试](../agent/tests/native_agent.py)

ClawHub 上的 `@ntbtmn/openclaw-test-plugin@0.1.2` 可通过 OpenClaw CLI 安装，2026.12.4 的原版加载器因清单缺少 `contracts.tools` 拒绝工具注册。AIOS 保留原版错误并拒绝发布候选。复跑时可用 `--clawhub-echo-root` 指向该安装目录。 [ClawHub 发布记录](https://clawhub.ai/ntbtmn/plugins/openclaw-test-plugin)

## 生态契约清单

| 清单 | 盘点范围 |
| --- | --- |
| [DSH ctx key](dsh-key-inventory.tsv) | rc.5 的 110 个与固定主线提交的 137 个，合计 138 个不同的 key。逐项记录所属上游包、公共职责和版本验收状态。 |
| [OpenClaw 插件入口](openclaw-plugin-api-inventory.tsv) | 2026.12.4 发行版的 `OpenClawPluginApi` 入口和子接口共 98 项，`api.runtime` 的服务和子接口共 245 项。 |
| [Hook 与事件](hook-inventory.tsv) | DSH、OpenClaw、Claude Code 合计 182 项。按原生触发点记录公共动作和验证状态。 |

全量兼容还需逐项验证市场插件依赖、Hook 行为和原生能力。目录列出了当前验证范围。

## 对 Rutis 的取舍

沿用 Rutis 证明过的做法，在需要时托管真实的原生插件运行时，让跨进程调用带上监听器归属、调用身份及可返回结果的 continuation。Rutis 对运行时的管理和 Cordis 分发覆盖比本次穿刺更广，值得继续对照。它的 DSH 挂载使用 DSH 自身的 Loop，`rutis-agent` 的工具接口虽能运行时注册，历史版本的注册表仍没有单项撤回 API，执行器也缺 DSH 同名的 `tools/execute` 触发点。AIOS 这次把工具、Hook 和 Loop 纳入同一个有代次的装配，验证撤回、跨生态包裹和会话续接。 [Rutis DSH 挂载](https://github.com/arcships/rutis/blob/be06650/crates/rutis-dsh/Cargo.toml#L49-L71) · [Rutis 工具表](https://github.com/arcships/rutis/blob/be06650/crates/rutis-agent/src/tools/mod.rs#L88-L125) · [Rutis 执行器](https://github.com/arcships/rutis/blob/be06650/crates/rutis-agent/src/driver.rs#L183-L218)

## 复跑

从仓库根目录运行。Rust 使用 1.98.1。基础装配测试只调用 Python 3 标准库进程。首次准备 Rust 依赖时，可先运行 `cargo +1.98.1 fetch --locked --manifest-path agent/Cargo.toml`。

```sh
export CARGO_INCREMENTAL=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0
export CARGO_TARGET_DIR="$PWD/target/agent-poc"
cargo +1.98.1 test --locked --offline --test inline_events --test behavior_compare
cargo +1.98.1 test --locked --offline --manifest-path agent/Cargo.toml --test composition
```

全组穿刺另需 Node 24、OpenClaw 2026.12.4、DSH 0.2.2-rc.5 对应的 DeepSeek Cordis 4.1.0，以及 Python 可导入 LangChain Core 1.9.2 的安装目录。环境变量均使用绝对路径。原生 OpenClaw `exec` 用例需要对应平台的官方 `@openclaw/proc-safe` 原生依赖，支持进程回收。此组不访问模型服务。

```sh
export AIOS_NODE=/path/to/node
export AIOS_DSH_ROOT=/path/to/dsh-npm-project
export AIOS_OPENCLAW_CORE=/path/to/openclaw/dist/plugin-sdk/agent-core.js
export AIOS_LANGCHAIN_PYTHONPATH=/path/to/langchain-core-dependencies
# 2026.12.4 发行包，文件名可能随发行版改变
export AIOS_OPENCLAW_EXEC=/path/to/openclaw/dist/bash-tools-YUHzkrQX.mjs
export AIOS_OPENCLAW_HOOK_RUNNER=/path/to/openclaw/dist/hooks-CV9dAfJu.mjs
cargo +1.98.1 test --locked --offline --manifest-path agent/Cargo.toml -- --include-ignored
python3 verification/dsh-key-inventory.py --check
python3 verification/openclaw-api-inventory.py --check --openclaw-root /path/to/openclaw
cargo +1.98.1 build --locked --offline --manifest-path agent/Cargo.toml --features provider-http --bin aios-agent
python3 agent/tests/native_agent.py --agent "$CARGO_TARGET_DIR/debug/aios-agent" \
  --node "$AIOS_NODE" --dsh-root "$AIOS_DSH_ROOT" --openclaw-core "$AIOS_OPENCLAW_CORE"
cargo +1.98.1 build --locked --offline --manifest-path agent/Cargo.toml --example gateway_host
python3 agent/tests/openclaw_gateway.py "$AIOS_NODE" /path/to/openclaw/openclaw.mjs \
  "$CARGO_TARGET_DIR/debug/examples/gateway_host"
```
