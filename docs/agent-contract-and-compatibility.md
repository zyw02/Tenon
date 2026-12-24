# AIOS Agent 契约与多生态穿刺

## 可以对外讲的结论

**一份 Rust 底座可以运行自己的 Agent，也可以在同一会话中换用 DSH 或 OpenClaw 的原版 Loop。三种 Loop 都经过 Rust 的模型、工具和策略接口。Claude Code 的命令 Hook 可以在其中修改或阻止 DSH 工具调用，原版 DSH 超时插件也能取消 Rust 选中的 OpenClaw 工具。** 使用发行版代码验收插件和 Loop，使用本地 HTTP 模型响应夹具验收请求、结果和历史。 [可复跑穿刺](../agent/tests/native_agent.py) · [原版工具和超时实证](../agent/tests/dsh_composition.rs)

## 跨生态最细能拆到哪一层

**工具拆到单个实现，Hook 拆到一次明确的决策，入口和 Loop 拆到各自的组件。会话、活动轮次与最终提交共享同一个写入权。** 装配可以从不同生态分别选 Gateway、Loop、工具与 Hook。一个生态组件能拆到多细，取决于它依赖哪些宿主行为，以及适配层能否在当前 Agent 上完整兑现这些行为。

| 装配粒度 | 插件发布的角色 | 角色的边界 |
| --- | --- | --- |
| OpenClaw Gateway + DSH 或 OpenClaw Loop | Gateway 发布 `gateway.ingress`。Loop 发布 `loop`。Rust 持有 `session.manager` 与 `turn.coordinator`。 | Gateway 管鉴权、路由、接入和交付。Loop 推进当前轮。Rust 决定模型历史、活动轮次、取消与最终提交。原生 Gateway 可以保有自己的产品历史。 |
| 一个工具、一个 Hook | 工具公布 schema 与运行实现。Hook 声明动作阶段及可施加的效果。 | 同一 Agent 可绑定多个工具和 Hook，每次调用只选中一个工具实现，由派发器执行。Hook 可以返回约定的修改、拒绝或续跑，实际动作由负责该阶段的模块落实。 |
| DSH 会话记录、OpenClaw 展示记录、其他存储 | 分别声明 `session.codec`、`session.store`、`session.archive` 或交付投影。 | 可同时保留多种视图或存储。主会话的写入、轮次顺序、重置和恢复由选中的负责人统一提交。持久化驱动承载已受理的状态，能改变模型所读历史的压缩也要由该负责人提交。 |
| 依赖完整原厂生命周期的 Agent | 整体作为委派 Agent，单独持有原生会话。 | 本 Agent 发出明确的委派请求，接收结果和约定的事件。原厂的 fork、压缩、原生 UI 或恢复留在该会话里。能否把其中工具或 Hook 拆出来，另按其依赖验收。 |

**`ctx.sessions` 唯一是作用域内的规则。** DSH rc.5 的 `@deepseek-ai/dsh-session` 在 Cordis 中注册 `sessions`。同一作用域装第二个 `SessionStore` 直接失败。`ctx.isolate('sessions')` 能让两个原版 Store 同时存在，即便给两个 Store 写入同一个字符串 ID，它们仍各保有一份独立历史。在 AIOS 中两个具名或隔离的提供者也可以同时存在，绑定必须明确。单个会话的权威管理位只绑定一位。现有 Agent 装配拒绝同一槽位的重复提供者，也拒绝把会话管理和轮次提交接到两份不同账本。拒绝后原修订、请求凭据和历史仍可继续使用。 [DSH `sessions` 实测](../agent/tests/dsh_session_ownership.mjs) · [AIOS 装配冲突实测](../agent/tests/composition.rs)

**两个产品会话如何对应。** 生产路由由 Rust 保存经授权的映射，将网关实例、原生会话键及可验证的原生代次绑定到 AIOS 会话 ID 与 epoch。DSH Loop 保留当轮原生 Session 用来推进步骤，宿主投影模型可读的历史。OpenClaw 可以保留面向用户的投递记录。涉及模型历史的 reset、fork、compact、resume 必须在同一会话负责人上执行并返回新的代次或游标，旧轮次凭据随世代校验。需要完整 DSH `SessionEvent` 日志、自定义消息投影或 `sessionPersistence` 的插件，必须满足这些依赖才能独立装入，也可以留在完整的 DSH 委派会话。AIOS 普通装配要求保留已发布的会话负责人。不同会话实现接管同一历史需要独立的迁移协议。 [DSH 会话与事件投影](https://github.com/deepseek-ai/deepseek-harness/tree/dsh-v0.2.2-rc.5/packages/core/session) · [OpenClaw 会话管理](https://docs.openclaw.ai/concepts/session#session-lifecycle)

原版 OpenClaw Gateway 与本地入口可以提交到同一个 Rust 会话。Rust、DSH 和 OpenClaw 的 Loop 切换后继续读取该会话的历史。Gateway 的 `chat.history` 展示经 Gateway 投递的轮次。CLI 后端的产品历史和 Rust 历史分别重置。选用 AIOS Agent Harness 时，OpenClaw 的 `sessions.reset` 同时驱动 Rust 会话推进代次。 [Gateway 双入口与重置对拍](../agent/tests/openclaw_gateway.py)

Gateway 在重置前向 Rust 登记 OpenClaw 当前会话代次和上一条重置记录。Rust 拒绝正在执行本地请求的会话，并在准备成功后暂停新请求。OpenClaw 提交新的会话代次和清空历史的记录后，Rust 原子清空模型历史和旧请求索引、推进 epoch。结束通知丢失时，下一个受权的 Gateway 请求可从 OpenClaw 已提交的记录恢复，同一代次只推进一次。当前覆盖保留原生会话 ID 的显式重置。 [Rust 重置协议](../agent/src/entry/gateway_reset.rs) · [OpenClaw 适配](../agent/adapters/openclaw-gateway-harness.mjs)

**OpenClaw Gateway 接归档的 AgentCore 怎么定角色。** 让 AgentCore 独立运行完整 Agent 时，Gateway 把整轮交给 `/v1/turns[/stream]`，AgentCore 持有执行和会话账本。归档版会自己取得 SessionStore 租约并提交事件。接它的 `/v1/chat/completions` 也会执行一次内部 AgentCore turn，使用自己的会话历史和工具目录。若由 AIOS 管同一份历史并动态换 Loop，需在 AgentCore 抽出可独立调用的 Loop，让模型和工具走宿主接口、最终提交交回 AIOS。 [归档 AgentCore 的 Gateway 方案](../../../agentcore/docs/gateway-integration.md) · [AgentCore 的 turn 和 lease](../../../agentcore/crates/agentcore/src/agent.rs)

两条接法都已实测。原版 Gateway 通过测试适配器把两轮交给未修改的归档 AgentCore。同一个 AgentCore 会话又接了一次直接 HTTP 请求，日志里按顺序有三个完成的轮次。前两轮的 `time` 调用由 AgentCore 记录，Gateway 的工具调用数为零。单独调用 AgentCore 的 OpenAI 兼容端点时，请求携带的外部历史和工具定义也没有进入该轮的 AgentCore 日志与工具注册表。已证实的是整轮委派与会话归属，兼容端点没有赋予调用方参与内部工具调度的能力。 [归档 AgentCore 对拍](../agent/tests/openclaw_gateway.py)

给一个插件定角色时，先问它读取哪份状态、是否直接写入、哪些动作需要它授权、卸载后这份状态是否仍要继续使用。将需要写入的动作绑定到唯一负责人。将工具、观察者、上下文贡献等能力按声明接入。插件若依赖无法投影的原生对象和副作用，把它和必需的原生服务放进同一委派运行组，使用独立会话和明确的返回契约。

## 两层各自定什么

| 层 | 应冻结的约定 | 权威 |
| --- | --- | --- |
| Rust 通用底座 | 组件标识和接口版本、提供与依赖、作用域、可见性、启动与回收、事件交付、装配修订、并发更新与故障撤回 | 注册表发布可用能力，服务容器解析依赖，生命周期管理准备候选与回收旧实例。事件总线发通知。作用域及操作授权限定插件获得的能力。 |
| AIOS Agent | 入口、会话、轮次、Loop、上下文、模型六个必需槽。工具、策略、审批、记忆、网关等独立槽按需装配。业务阶段规定输入、返回值和动作所有者。 | 会话与轮次协调器持有执行历史和终态。所绑定的 Loop 推进步骤。Rust 根据当前装配派发模型、工具及 Hook。插件交回建议或结果，业务所有者应用。 |
| 统一插件适配层 | 外部版本、运行形态、提供的槽、依赖、需要的 Hook 行为和字段、能力映射、失败策略。适配器实现协议和作用域投影。 | Rust 选择适配器及其授权。生态自己的加载器和对象可留在原生运行组。Rust 原生能力可以进程内组装，Node 随兼容组件按需启用。切换到纯 Rust 装配时可退掉运行时，也可显式保留空闲 Worker 供下一次装配使用。 |

一个组件可以共同提供多个槽，实例启动与排空各做一次。空间上按 Agent 选择服务，同名工具可在不同 Agent 中绑定不同实现。时间上先准备完整候选，再提交一份新装配；新轮次看到新绑定，已取得执行视图的轮次按已绑定能力收尾。撤回先停止新调用，再等待已有调用，最后清理原生实例。候选握手失败时，仍使用已发布的装配修订。实际取消经执行链传递，可协作执行器退出后才报告已确认超时。 [装配实现](../agent/src/composition.rs) · [DSH 超时与两作用域隔离](../agent/tests/dsh_composition.rs)

HTTP 模型可随装配切换。顶层 `model` 定义默认模型，`models` 声明可选模型，装配用 `model` 字段选择。推理与摘要补全由同一组件提供，已受理轮次固定原绑定，会话继续使用原账本。各模型可用 `api_key_env` 指定凭据环境变量，`AIOS_MODEL_API_KEY` 只作为默认模型的后备值。重启时按 `initial_profile` 恢复配置。 [CLI 装配](../agent/examples/cli/agent.rs) · [换绑验收](../agent/tests/native_agent.py)

[插件代码热更新](code-update.md)沿用同一组槽位、权限和会话所有者。插件的本地代码发生变化时，加载器为原组件选择新的代码副本，通过现有装配接口提交。各插件直接引用的文件和间接依赖共同决定更新范围。

**调用依赖归属。** `agent-entry` 声明并绑定模型、上下文、策略、审批、工具目录、工具、执行器及 Hook。Loop 通过本次调用借用的 `TurnPorts` 使用这些能力。只修改工具或 Hook 时，入口按新装配更新，原 Loop 和会话所有者继续工作。在途调用持有原入口的依赖，新调用使用新绑定。针对这些服务按直接使用方设置策略时，使用方填写 `agent-entry`。Loop 自身需要长期持有的其他服务仍由该组件单独声明。

GNU/Linux 宿主启用 `native-plugins` 后，可将可信 Rust 动态库接到 `tool`、`before_tool`、`guard_tool` 和 `after_tool` 四类接口。一个插件同时提供的工具和 Hook 在同一修订生效，单次调用全程使用同一版实现。适配器拒绝未支持的能力和与登记内容不符的声明。动态库只接收当前操作的数据及取消标志，内核服务句柄留在宿主。

### 已冻结槽位的实现定位

下表沿用 v0.2 的槽位命名与职责。Hook 阶段名字采用本次提出的行为契约，代码里用 Rust 类型和适配方法表达。

| 槽位 | 本次证据及范围 |
| --- | --- |
| `agent.entry`、`session.manager`、`turn.coordinator` | 提交、查询、取消、重置及运行中追加输入。同键同输入返回原凭据，同键异输入冲突。单机账本持久化受理与历史，进程终止后未完成轮次标记为中断。轮次事件游标、跨入口统一认证与多写者接管待实现。 |
| `loop` | Rust、OpenClaw 官方 SDK、DSH 原版 Loop 对同一会话连续换绑，包括双向换绑。DSH 原生会话供当轮使用，跨轮历史从 Rust 投影进模型请求。 |
| `context`、`context.engine`、`model` | 引擎读取已提交历史、当轮输入及已授权工具，可调整模型看到的旧历史并补充上下文。Rust 保留当轮和权威转录。HTTP 模型支持输入预算、文本补全和运行中换绑。 |
| `model.history` | 经授权的换模预检可调用同一会话上次成功轮次的模型生成摘要。Rust 从账本确定旧绑定，插件无法自行指定。 |
| `tool.catalog`、`tool.executor`、`tool.handler` | 独立绑定工具目录、派发与实现。Rust 固定当轮目录，每个模型工具调用只允许派发一次，并核对外部 Loop 返回的模型与工具历史。已接入 DSH、OpenClaw 和 LangChain 工具。 |
| `policy`、`approval` | 对改写后的参数裁决，遇到前置拒绝直接结束调用。支持冻结审批参数及无审批提供者时拒绝。自动化审批测试已有，人工审批界面、永久授权规则和授权审计模型待实现。 |
| `gateway.ingress` | 官方 OpenClaw Gateway 独立装配。CLI 后端提交整轮，Agent Harness 接入活动轮次的文本消息。入口可保留监听并换 Loop，撤 Gateway 后本地仍可续接。 |
| `gateway.lifecycle` | 原版 Gateway 报告就绪、排空和停止。Rust 只向当前 Agent 装配中的插件转发。换绑后新插件收到当前网关端口，旧插件先收到取消信号，再收到停止回调。 |
| `agent.control` | 分别登记命令和按插件命名的会话操作。Rust 检查装配冲突，执行前校验权限并固定会话代际。已通过本地入口调用 OpenClaw 处理器和原版 DSH `/feedback`。原生 Gateway 的控制面派发待接。 |
| `session.store`、`session.codec` | 嵌入式账本保存历史和会话工作目录。原版 DSH 目录插件使用当前世代的操作快照，变更提交给 Rust，卸载和重启后可恢复。DSH/OpenClaw 已完成文本和工具消息投影。完整原生转录与会话写入权迁移待验收。 |
| `session.archive` | 装配可选一个归档目标，与 `context.engine` 独立换绑。Rust 原子提交成功轮次和归档待办，由原版 DSH JSONL 后端追加并 `flush`。按目标与会话世代重试，补齐缺失后缀，已写前缀冲突时拒绝覆盖。 |
| `session.checkpoint`（DSH Loop） | 原版检查点策略在模型请求和顶层工具执行前等待 `ctx.sessions.flush`，写入失败阻止派发。DSH 执行日志按 Rust 轮次归属，模型历史和最终提交由 Rust 持有。 |
| `context.contributor`、`context.compactor`、`memory.reader`、`memory.writer` | 已验收 Hook 的有来源的当轮文本贡献。独立 contributor 插槽、压缩、记忆读写的现有 v0.2 接口继续保留，具备回读和授权语义后再宣称可换绑。 |
| `agent.router`、`channel`、`ui.surface`、`node.directory`、`node.transport`、`node.executor` | 产品按需接入。原版 Gateway 穿刺只确认 Agent 入口及产品历史的链路。 |
| `agent.delegate` | Rust 按父调用授权创建子任务，限定工具、步数和运行时长。执行时使用接纳时绑定的模型、工具、Hook、权限、审批和执行器。前台结果交还调用方，后台结果进入父会话。已验收原版 Lossless Claw、DSH 前台工作流和 DSH 后台文本子任务。 |
| `skill.catalog`、`identity`、`credential`、`sandbox`、`scheduler`、`config`、`artifact`、`telemetry` | 保留各自契约。可信进程、工作区配置和控制台探针证据不能代替这些槽位各自的跨产品验收。 |

DSH 归档插件声明 `session_archive`，配置绝对路径 `root` 和 `compression`，Agent 通过同名装配字段选择插件。归档记录已提交的消息、步骤和工具结果。新装配可补存既有历史，未确认的归档保留到原目标恢复。 [归档验收](../agent/tests/native_agent.py)

配置 DSH Loop Worker 时，在 DSH 安装目录参数之后传入检查点目录的绝对路径，并声明 `loop` 和 `loop_identity`。Worker 在同一个 Cordis 作用域加载原版检查点策略与 JSONL 后端。换 Loop 时，在途轮次沿用已绑定的检查点策略。当前原生检查点覆盖 DSH Loop，跨 Loop 的统一执行前屏障待接入。 [检查点验收](../agent/tests/native_agent.py)

## Hook 埋在拥有动作的组件

每个阶段定义触发者、触发时机、输入字段、返回效果、顺序、失败策略和覆盖范围。观察事件可以广播，调用前改写、阻止、审批、包裹和强制继续由动作所有者等待并执行。

| AIOS 阶段与动作所有者 | DSH 原生埋点 | Claude Code 或 OpenClaw 原生埋点 | AIOS 兑现的行为 |
| --- | --- | --- | --- |
| `session.open` · 会话管理器 | Agent 注册后的 `agent/created`，消费者可串行初始化 | Claude `SessionStart`、OpenClaw `session_start` | 候选契约要求新建和恢复可区分，初始化结果在首个请求前可见。Claude 转录和完整初始化尚未实证。 |
| `session.reset`、`session.close` · 会话管理器 | `session/disposed` 由会话拥有者发布 | OpenClaw `before_reset`、`session_end`，Claude `SessionEnd` | 显式重置时，OpenClaw 先收到旧会话历史，提交后再收到旧、新会话标识。授权插件可在 `session_end` 内限量读取旧转录。 |
| `prompt.accept` · 轮次协调器 | Loop 每一步领取 inbox 后的 `agent/pre-step`；DSH 自带 Claude 桥从中选取首条真人输入 | Claude `UserPromptSubmit`；OpenClaw 的 `before_agent_run` 和 `before_prompt_build` 分别涉及受理和上下文 | 已验收真人提示词进入 Loop 前的拒绝与当轮上下文。DSH 一个带上下文的消息批次比单条 prompt 宽，保留独立的步骤阶段。 |
| `model.before`、`model.around` · 推理调用者 | `system-prompt/assemble` 组输入，`llm/stream` 包裹原生流 | OpenClaw `before_prompt_build` 属于上下文组装 | 原版 DSH Loop 经原生 LlmAdapter 请求 Rust 模型。已验收同一 DSH 运行组的流前检查点，跨 Loop 的流中间件待接。 |
| `model.request` · 模型传输 | DSH 摘要与委派走同一 Rust 传输 | OpenClaw `before_model_request` | 原版 Hook 在 HTTP 发出前改写请求，覆盖三种 Loop、子任务和上下文补全。Rust 固定模型与工具目录，按最终请求检查输入预算。 |
| `model.started`、`model.finished` · 模型传输 | DSH Loop、委派与摘要共用 Rust 模型传输 | OpenClaw `model_call_started`、`model_call_ended` | 用调用 ID 关联实际请求的开始和结束，传递路由、结果、耗时及请求字节数。跨进程异步投递，队列满时记录丢弃。同步请求在传输返回后报告取消。流式指标、上游请求 ID 和独立原生传输仍待接。 |
| `model.route` · 模型绑定 | `agent/request` | OpenClaw `before_model_resolve`、Claude `PreModelSwitch` | 原版 DSH 压缩策略可以拒绝换模后的首次请求。OpenClaw 和 Claude 对应的换模 Hook 待接。 |
| `tool.before` · 工具派发器 | `tools/pre-execute` 位于工具分发前，原生参数不可改写 | Claude `PreToolUse` 能改写、拒绝、请求审批；OpenClaw `before_tool_call` 原生 runner 有参数视图与优先级规则 | 先选择真实绑定，再通过有序 Hook。由适配器收集原生结果，Rust 按最终参数裁决。Claude 的允许不能覆盖 Rust 拒绝。DSH 的调用取消产生工具结果，整轮可以继续。 |
| `approval.request`、`tool.guard` · 审批与工具派发器 | 可选的 `approval/request`，随后可执行 `ctx.tools.guard` 的单调拒绝 | Claude `PermissionRequest` 只在授权流程需要审批时触发；`PreToolUse` 的 ask 是发起审批 | 已验收审批冻结、无审批者时拒绝，以及原生 DSH guard 拒绝 Rust 工具。Claude `PermissionRequest` 原生回调、更新持久授权规则及审批 UI 待实现。 |
| `tool.around` · 工具派发器 | `tools/execute` 带 `next()`，可以收紧当前调用的信号 | Claude command Hook 没有这个阶段。OpenClaw 普通前置 Hook 没有继续执行句柄。 | Rust 只授权当前调用的一次继续。原版 DSH 超时插件读当前工具目录并控制原版 OpenClaw 工具，实际退出后报告超时。任意重复执行、原生重试和未确认退出不会冒充该保证。 |
| `tool.after` · 工具派发器 | `tools/post-execute` 拿规范化结果，可改值、内容或附加上下文 | Claude 的成功 `PostToolUse` 和已知失败 `PostToolUseFailure` 独立。OpenClaw `after_tool_call` 与存历史的 `tool_result_persist` 独立。 | 已验收 Claude 成功结果改写、失败事件、当轮文本上下文。拒绝派发没有成功/失败执行回调。已发生的副作用仍然发生。DSH 原生上下文需要来源保真。 |
| `tool.finished` · 工具结果发布者 | `tools/result` 观察不可变最终结果 | OpenClaw `after_tool_call` 是观察接口，Claude `PostToolBatch` 要等整批封闭 | 原型有单调用成败通知。完整外部原生观察 payload 和批次通知待验。 |
| `turn.before_finish` · Loop | Loop 在提交 `turn/end` 前等待 `agent/turn-stopping`，可再收一条 `steer` | Claude `Stop`、OpenClaw `before_agent_finalize` | 两个生态的 Hook 可参与同一个 DSH 轮次的续跑。修订后的回答作为最终结果提交。 |
| `turn.finished` · 轮次协调器 | `session_turn_events` 向原版 `ctx.sessions` 发布 `session/event` 和 `turn/end` | OpenClaw `agent_end` | Rust 提交终态后通知该轮固定的插件。三种 Loop 共用同一投递路径。DSH 成功轮次提供消息、步骤和工具结果，失败或取消仅提供轮次边界与结束原因。 |
| `turn.stop.requested` · 入口 | 显式停止入口 | OpenClaw `run_stopped` | 本地入口报告首次接受的显式停止。Gateway 依据原版事件，将已受理的会话和 Run ID 映射给当前装配，保留 `client` 或 `channel` 来源。支持批量映射和去重，运行连接关闭后短暂保留关联。仅清除 OpenClaw 排队输入的停止仍待接。 |
| 压缩、委派、产品 UI 和配置 | DSH 由对应服务持有 authority，独立事件派发 | Claude 的 Subagent、Compact、Worktree、Elicitation、Config 等及 OpenClaw 入口与交付 Hooks | 逐个映射到动作所有者。功能缺席时按原生能力声明报告不兼容。 |

**DSH 自带 Claude 桥的启示。** DSH rc.5 已选择七个 Claude 事件来接。它把 `UserPromptSubmit` 落到 `agent/pre-step`，把 `PreToolUse` 和 `PostToolUse` 落到工具流水线，把 `Stop` 落到 `agent/turn-stopping`。其文档也确认 `updatedInput` 不改写真实调用，`transcript_path` 为空，`continue:false` 无整轮停止效果。AIOS 应把改写、权限、上下文、转录和停止分别定义成可测试的行为。 [DSH rc.5 自带桥](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/experimental/hooks-claude-code/README.md) · [DSH 发布版生产者与消费者](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/docs/event-producer-consumer.md) · [Claude Code Hooks](https://code.claude.com/docs/en/hooks) · [OpenClaw 触发范围和失败规则](https://docs.openclaw.ai/plugins/hooks/reference)

DSH 会话观察组按 Agent 装配，可与原版 `sessionProjections`、`tokenMeter` 同组加载。连续观察期间沿用同一个会话对象和递增序号。首次挂载、观测断续或进入新会话世代时，以 Rust 已提交历史为种子，首条回调来自挂载后的轮次。撤下插件时关闭投影。异步投递覆盖已结算轮次。流式事件、失败中的部分执行记录、持久化 flush 和故障重放仍待接入。 [DSH 轮次事件验收](../agent/tests/native_agent.py)

## Key 兼容的裁决规则

**共用公共能力的契约，各生态保留自己的名字和运行语义。** Rust 选择能力的版本、实例和作用域。DSH 看 `ctx.tools`，OpenClaw 用插件 SDK，Claude Code 收到 Hook stdin 并通过配置声明自己的工具及事件，ZeroClaw 的 WASM 插件调用 WIT 接口。跨生态互通以行为可兑现为准。

| 原生接口或字段 | 公共契约与拥有者 | 适配约束 |
| --- | --- | --- |
| DSH `ctx.tools.get/definitions`、OpenClaw `registerTool`、Claude 工具 schema 及名称匹配、ZeroClaw tool-plugin WIT | `tool.catalog` 与绑定声明 | Rust 提供当前 Agent 的目录视图；目录绑定、工具名称、schema 与执行器需要能配对。名称和参数只在显式、有版本的别名与 schema 映射中转换。Claude `Bash` 对 OpenClaw `exec` 时须逐字段核对，拥有同一条命令字符串并不足以等价。 |
| DSH `ctx.tools.execute/register/guard`、OpenClaw AgentTool、Claude Hook 的放行、拒绝和改写 | `tool.handler`、`tool.executor`、`policy`、`approval` | 目录读取权限不授予执行权。由 Rust 受理特定工具意图并开放限次执行。发布工具和原生 guard 独立声明。DSH 运行组里的工具投影可供读取，获取执行权需要宿主续调。 |
| DSH `ctx.agents`、`ctx.agentLoop`、`ctx.sessions`、Claude `session_id`、OpenClaw `sessionKey` 与会话生命周期修订 | `agent.entry`、`session.manager`、`turn.coordinator`、`loop` | 原生 Agent/session 活对象留在其运行时，共享的是可验证的身份、世代、接续和结果。适配器维护各自 ID 投影。重置后旧世代失去提交新历史的权利。 |
| Claude `cwd`、`transcript_path`、`permission_mode`、`prompt_id`、`effort` | 工作区、`session.codec` 与制品、`policy`、轮次标识和 `model` | 官方 2.1.332 的实测字段包含这些值。命令适配器目前给出可信工作目录、可复现的会话标识、工具 ID 和阶段字段。直接读取 Claude 文件转录、依赖权限模式及提示词/effort 投影的插件须等对应字段有可验证实现。 |
| DSH `ctx.llm`、`ctx.systemPrompt`、各生态提示词、记忆和审计接口 | `model`、`context`、`context.contributor`、`memory.reader/writer`、`telemetry` | 保留作用域、来源、权限、保真等级与可回读性。文本贡献已验收，原生结构不能由同名字符串替代。 |
| DSH 内部插件管理 UI、原生调试对象、在地配置或业务服务 | 原生作用域，或有版本的命名空间扩展 | 根据具体插件的依赖安装同组提供者。生产中凡是跨出原生组的读写都要声明和授权；需要但无法兑现的语义在装配时拒绝。 |

一个适配器的验收单位包括生态和版本、原生入口、AIOS 契约版本、触发覆盖范围、必需字段、返回效果、失败时的处置和证据。同名端点或事件只证明存在。命令 Hook 配置里出现当前未实现的事件或处理器类型，AIOS 的候选装配会失败，已有修订保持可用。Claude 当前只验收显式指定的同步 shell 命令配置，顺序由 AIOS 装配定义，支持原生 JSON stdin/stdout。工作区和项目配置需要可信来源。原生 settings 多级发现、并发合并、HTTP、MCP、prompt、agent handler 和权限 UI 各有独立要求。 [Claude 配置适配器](../agent/adapters/claude-settings.mjs) · [原版 Claude 对照](../agent/tests/claude_native_hooks.py)

原生接口清单包括 [138 个 DSH ctx key](dsh-key-inventory.tsv)、[343 个 OpenClaw 插件 API](openclaw-plugin-api-inventory.tsv) 和 [183 个 Hook 或事件](hook-inventory.tsv)。其中 Claude Code 有 35 个事件，DSH 有 105 个事件，OpenClaw 有 43 个 typed Hook。清单记录原生派发方式、AIOS 契约和兼容状态。 [检查脚本](../verification/hook-inventory.py)

## 上下文引擎和会话提交

`context_engine` 独立于 Loop 装配。引擎可替换模型看到的会话前缀并追加提示词。Rust 将当前轮原样拼回模型请求，提交前核对 Loop 返回的历史。引擎可通过 `project_once_per_turn` 约定每轮只组装一次。撤下引擎后，下一轮可继续读取完整会话。 [Rust 契约](../agent/src/context.rs) · [端到端测试](../agent/tests/native_agent.py)

需要写入持久状态的引擎可声明 `context_commit`，并通过 `context.describe` 提供同一存储跨插件代际使用的 `consumer`。Rust 要求该 Agent 使用持久账本，在一次更新中保存成功轮次和待交付消息。引擎通过 `context.commit` 接收 Agent、会话、会话代际、轮次、追加游标及消息，须原子写入业务数据和去重标识，然后返回 `committed` 或 `duplicate`。失败或取消的轮次不进入队列。

Rust 提交后尝试交付。收到回执前退出或交付失败时，持久账本保留记录。同一会话下次使用同一消费者时，Rust 先按轮次交付积压，再开始模型调用。会话重置和引擎换绑保留积压。重试使用相同的消息和标识。

OpenClaw 包通过 `contextProjection` 选择原生引擎，可用 `contextTranscript` 指定 SQLite 投影目录和稳定的消费者标识。适配器先用 OpenClaw SDK 补齐 Rust 已确认的历史，再调用 `bootstrap` 和 `assemble`。当前轮只作为提示词传递，成功后才写入投影。OpenClaw SDK 为 `commitTurn` 提供原生锚点，插件可通过原版增量与回放接口读取同一段转录。恢复时复用锚点和推进标识。投影中的时间记录写入时间，旧历史的原始消息时间尚未纳入 Rust 账本。 [原版适配](../agent/adapters/openclaw-context.mjs) · [SQLite 投影](../agent/adapters/openclaw-transcript.mjs) · [OpenClaw 上下文契约](https://docs.openclaw.ai/concepts/context-engine)

引擎通过 `contextTranscript.maintain` 启用轮次提交后的维护。Rust 收到 `commitTurn` 回执后持久化维护状态。适配器确认当轮转录已写入 SQLite 后调用 `maintain`。进程退出后，同一消费者的替换引擎可重试维护。积压维护要求新引擎具备相同能力。转录改写显式返回 `unsupported`。

上下文引擎可通过 `contextTranscript.complete` 使用 `runtimeContext.llm.complete`。Rust 装配要求 `context_model_completion` 绑定到同一 Agent 的 `model.complete`。所选模型通过 `completion_provider` 启用此服务，可另行设置 `completion_reasoning_effort`。回调只接受当轮绑定的模型，使用 Rust 持有的凭据，提供方返回的用量随结果返回。作用域随引擎调用结束而撤回。补全请求不携带工具，跨 Agent、其他模型、OAuth 和隔离运行时请求在发出推理前被拒绝。取消会阻止交付补全结果，已发出的同步 HTTP 请求由传输层超时约束。 [模型补全契约](../agent/src/model_completion.rs) · [OpenClaw 模型接口](https://docs.openclaw.ai/plugins/sdk-runtime/models)

插件通过 `contextTranscript.compact` 声明压缩，Rust 装配要求模型提供输入预算。CLI 可用 `compact` 压缩指定会话。达到宿主估算上限或收到提供方明确的上下文超限错误时，Rust 尝试压缩一次已提交前缀，清除当轮投影缓存，再重试该次推理。当前用户消息、工具调用和结果继续由 Loop 持有。HTTP 原型通过实际请求的序列化大小估算，并识别提供方的超限错误码。插件报告会话转录换卷时拒绝采用该结果。 [Rust 压缩契约](../agent/src/context.rs) · [OpenClaw 上下文契约](https://docs.openclaw.ai/plugins/architecture-internals/context-engines)

原版 Lossless Claw 1.3.0 可从已装配的 Rust 模型生成摘要，并通过原生 `lcm_grep` 检索。模型请求使用压缩后的前缀，Rust 账本保留原始会话。拆下引擎即可继续读取完整历史。插件返回的线程引导内容用于逐轮模型输入。

原版 `lcm_expand_query` 通过 OpenClaw 的子任务接口启动、等待、读取并释放 Rust 管理的临时子任务。OpenClaw 描述文件用 `delegateTools` 声明包内工具。AIOS 在 Worker 配置用 `delegate_external_tools` 授权其他插件提供的工具，按父调用锁定的工具目录解析。仅委派外部工具的包可用 `toolDelegation: true` 启用子任务接口。外部工具须具备独立调用入口，需要会话工作区或按轮工具工厂的外部工具暂不支持。 [Rust 委派契约](../agent/src/delegation.rs) · [原版子任务接口适配](../agent/adapters/openclaw-delegation.mjs)

子任务的工具走同一套前置改写、审批、拦截、包裹执行和结果处理。工具 Hook 写入的上下文只交给该子任务的下一次模型请求。Rust 为子任务生成独立身份。原版 Lossless Claw 已通过 DSH 工具与 Claude Code Hook 的组合验收。运行中撤下工具和 Hook 时，已受理的调用沿用原装配完成，新子任务按新装配执行。持久子会话、后台运行和子任务启动与结束 Hook 待接入。

DSH 适配器在原版 `ctx.subagents` 注册 `aios` 提供者。原版 `workflow-ptc` 编排前台子任务，并取得并发执行的结果。原版 `subagent` 工具登记后台子任务后立即返回名称。子任务使用接纳时的模型和已授权工具。Rust 保存结果，并在父会话空闲时交给当前装配的 Loop。

后台控制插件可单独装配。原版 `interrupt_agent` 按名称找到当前会话创建的子任务，Rust 拒绝跨会话或旧会话代次的请求。工具在取消请求登记后返回，子任务退出后父会话才收到终态。原版 `list_agents` 沿用 DSH 的筛选规则，仅列出可继续对话的成员。AIOS 的一次性后台子任务可按名称中断。

原版 `wait_agent` 通过 `background_inbox` 等待子任务终态或实时用户输入。Rust 等待期间，子任务仍可调用同一 DSH Worker 里的工具。来自更早已完成轮次的结果，可以在等待轮失败后交给空闲会话。等待受当前 Loop 调用期限约束。

CLI 的 `steer` 用原轮次凭据和去重键追加输入。`follow_steering` 查询排队、已提交、拒绝或未提交。Rust、OpenClaw 和 DSH Loop 都用原轮绑定的提示词 Hook 检查输入，并在下一次推理前接收获准的消息。Rust 在轮次结束前关闭输入，获准消息和回执随轮次历史提交。

OpenClaw Gateway 的 Agent Harness 经消息注入接口把 `chat.send` 附着到已受理的 Rust 轮次。Gateway 在递交时复核消息来源权限，Rust 检查活动轮次和入口归属，按消息标识去重。追加消息在 Rust 提交后同步到 Gateway 的会话历史。保持 Gateway 和会话不动，Rust Loop 换成 DSH Loop 后，新轮次仍可追加消息。当前接入范围为文本消息和轮次取消。附件、跨用户授权、完整渠道和设备控制面，以及 `chat.steerNow` 的工具中断语义仍需单独接入。

重置父会话会取消待处理的子任务，并阻止旧结果进入新历史。宿主重启会把尚在运行的任务标为中断。向子任务发消息、子任务恢复和工作流后台执行仍待接入。

## 按轮次创建工具

OpenClaw 包通过 `turnTools` 声明按轮次创建工具。装配时校验声明的工具名称和冲突。执行时按 Rust 提供的身份创建工具实例，同一轮复用，结束时释放。经原版加载器注册的工具、Hook、上下文引擎和会话操作共用会话标识。会话重置后使用新一代标识。

工具工厂能读取当前 `agentId`、`sessionId`、`sessionKey`、`runId` 和配置。读取工作区、Agent 目录或沙箱字段时显式返回 `unsupported`。

## 插件命令与会话操作

装配配置用 `controls` 指定提供者。命令以名称查找，会话操作以插件和操作 ID 查找。同一 Agent 出现重复地址时拒绝候选装配。本地 CLI 通过 `list_controls` 发现已装配操作，通过 `invoke_control` 调用。权限来自入口的可信授权，调用 JSON 只携带操作地址、会话和参数。会话操作用 OpenClaw 原生校验器验证 JSON Schema。

带会话的操作执行期间，同一会话暂停接纳新轮次和重置。读取同一插件的上下文状态前，Rust 先交付该插件积压的成功轮次。原生处理器的回复和继续执行指令由控制入口返回，继续执行仍由入口提交至 Agent。 [Rust 控制契约](../agent/src/control.rs) · [OpenClaw 适配](../agent/adapters/openclaw-control.mjs)

原版 DSH `/feedback` 通过 `ctx.commands` 注册和执行。Rust 将原生 `command/run`、`feedback/record`、`command/done` 按调用成批写入当前会话代际，提交后才返回命令结果。这些事件只进入会话控制记录。切换到 OpenClaw Loop 后命令仍可用。`/feedback` 与原版 Lossless Claw 的会话操作可在同一会话中使用。撤下 DSH 命令时可以保留 DSH Worker，Lossless Claw 保持运行。依赖附件、完整历史或新轮次的 DSH 命令需要补齐对应契约。 [DSH 适配](../agent/adapters/dsh-control.mjs) · [端到端测试](../agent/tests/native_agent.py)

原版 DSH `/compact` 通过 `agent.control` 使用当前装配的 DSH 上下文引擎。Rust 负责授权、会话代际和独占操作。适配层把已提交的轮次投影为 DSH 原生事件，使用原版压缩引擎选取范围，由 Rust 绑定的模型生成摘要。调用模型前保存压缩开始事件。摘要回执引用持久化的原生事件序号，可定位摘要及其覆盖的历史。DSH 上下文引擎与其他 DSH 插件共用按需启动的 Worker。Rust 和 OpenClaw Loop 可沿用同一投影，换版时沿用消费者 ID 和数据库，撤下引擎后恢复使用 Rust 原始历史。 [DSH 上下文适配](../agent/adapters/dsh-context.mjs)

声明 `context_compaction` 可在输入预算超限或模型拒绝上下文时恢复。Rust 调用原版 DSH 引擎压缩已提交的历史，再至多重试一次模型请求，沿用当前输入和工具结果。运行中撤下组件时，已受理的轮次仍可完成恢复。只需手动压缩时可声明 `context_manual_compaction`。

在 `context_compaction` 的插件配置中启用 `pressure`，原版 DSH 策略在首次推理前按当前模型、输入预算和工具定义评估历史。达到阈值才压缩旧记录并保留近期内容。进程重启后会结清中断的压缩尝试。

同时声明 `context_model_switch` 时，DSH 原版 `agent/request` 按目标模型的预算检查历史。如需压缩，使用会话上次成功轮次的模型生成摘要，旧模型须已配置文本补全。预检失败时不向新模型发请求，会话保留原模型记录，可在同一装配中重试。旧绑定的补全权限仅在本次预检有效。 [端到端验收](../agent/tests/native_agent.py)

OpenClaw 包通过 `allowConversationAccess` 和 `allowModelRequest` 启用原版发送前 Hook。模型选择、凭据和工具目录由 Rust 控制。Hook 可改写 Chat Completions 消息和推理参数，改写仅影响此次发送。该能力可随 Agent 装配启用或撤下。 [原版适配](../agent/adapters/openclaw-hook-operations.mjs)

### ZeroClaw 与 Codex 的接入边界

ZeroClaw 0.9.0 发行版的 ACP 提供 Agent 会话和请求入口，WASM 插件目录提供工具、渠道等 WIT 能力。保留完整 ZeroClaw 原生会话可用作受控委派；要让 AIOS 的 Loop 单独使用其 WASM 工具，需要独立的 WIT Host，逐个提供并收窄文件、网络、配置、状态等导入。Rust 本身的运行时 HookRunner 和原生 WASM 插件的可用 Hook 面需要分别按发行版验收。尚无 ZeroClaw 组件被 AIOS 装配的通过记录。 [官方插件目录与 WIT](https://github.com/zeroclaw-labs/zeroclaw-plugins) · [ZeroClaw HookRunner 议题](https://github.com/zeroclaw-labs/zeroclaw/issues/7338)

Codex 的工具、审批、模型、会话 Hook 有自己的事件字段、覆盖和信任规则。共享 `tool.before` 或 `turn.before_finish` 的动作契约时保留 Codex 自己的配置解析、Hook 回执和支持的工具范围。当前已研究公开契约，尚未把 Codex Hook 作为本次运行验收的一部分。 [Codex Hook 官方说明](https://developers.openai.com/codex/hooks)

## 复跑现场验收

在仓库根目录沿用受控构建目录。Node 24、DSH 0.2.2-rc.5、OpenClaw 2026.12.4 指向已有发行物安装。Claude 对照使用 Claude Code 2.1.332。示例中的模型服务只在回环接口监听，上传凭据和向付费模型发请求都用不着。

```bash
export CARGO_TARGET_DIR="$PWD/target/agent-poc"
export CARGO_INCREMENTAL=0
export CARGO_PROFILE_TEST_DEBUG=0
cargo +1.98.1 build --locked --features provider-http --manifest-path agent/Cargo.toml --bin aios-agent

python3 agent/tests/native_agent.py --agent "$CARGO_TARGET_DIR/debug/aios-agent"
python3 agent/tests/native_agent.py --agent "$CARGO_TARGET_DIR/debug/aios-agent" \
  --node "$AIOS_NODE" --dsh-root "$AIOS_DSH_ROOT" --openclaw-core "$AIOS_OPENCLAW_CORE"
PYTHONDONTWRITEBYTECODE=1 python3 agent/tests/claude_native_hooks.py \
  --claude "$(command -v claude)" --node "$AIOS_NODE" --agent "$CARGO_TARGET_DIR/debug/aios-agent" \
  --dsh-root "$AIOS_DSH_ROOT" --openclaw-core "$AIOS_OPENCLAW_CORE" --openclaw-hook-runner "$AIOS_OPENCLAW_HOOK_RUNNER"
"$AIOS_NODE" agent/tests/dsh_session_ownership.mjs "$AIOS_DSH_ROOT"
cargo +1.98.1 build --locked --manifest-path agent/Cargo.toml --example gateway_host
python3 agent/tests/openclaw_gateway.py "$AIOS_NODE" "$AIOS_OPENCLAW_CLI" \
  "$CARGO_TARGET_DIR/debug/examples/gateway_host" --dsh-root "$AIOS_DSH_ROOT"
python3 agent/tests/openclaw_gateway.py "$AIOS_NODE" "$AIOS_OPENCLAW_CLI" \
  "$CARGO_TARGET_DIR/debug/examples/gateway_host" --harness --dsh-root "$AIOS_DSH_ROOT"
python3 verification/dsh-key-inventory.py --check
python3 verification/hook-inventory.py --check --openclaw-hook-types "$AIOS_OPENCLAW_HOOK_TYPES"
```

归档 AgentCore 的整轮委派对拍使用归档源码、默认 MockLlm 和临时 SQLite。设 `AIOS_ARCHIVED_AGENTCORE_MANIFEST` 为解压项目的 `Cargo.toml`，模型和服务请求均指向本机。

```bash
CARGO_PROFILE_DEV_DEBUG=0 cargo +1.98.1 build --locked -j 2 \
  --manifest-path "$AIOS_ARCHIVED_AGENTCORE_MANIFEST" -p agentcore-cli --bin agentcore
python3 agent/tests/openclaw_gateway.py "$AIOS_NODE" "$AIOS_OPENCLAW_CLI" \
  "$CARGO_TARGET_DIR/debug/examples/gateway_host" --agentcore "$CARGO_TARGET_DIR/debug/agentcore"
```

演示先启动纯 Rust Agent，经真实 HTTP 协议调用 Rust 工具。再把原版 DSH 工具和 Claude Hooks 纳入装配，保留历史，将 Loop 依次从 Rust 切到 OpenClaw、DSH、OpenClaw。验证参数改写、完成后结果改写、派发失败、拒绝、缺少审批和候选失败。最后撤插件，杀掉 Agent 进程，重启读回会话和已提交凭据。请求若已受理但结果未知，恢复为 `interrupted`。现场另有原版 OpenClaw Gateway 和原版 DSH 超时插件的测试命令及依赖。 [装配穿刺与 Gateway 实验](agent-composition-probe.md)

`aios-agent <agent-config.json>` 使用 stdin/stdout JSON 消息，独立于任何外部模型供应商。配置可指定 OpenAI 兼容的 HTTPS Chat Completions URL 与模型名，凭据由运行环境的 `AIOS_MODEL_API_KEY` 提供。测试对端为确定性的本地协议夹具，未核验供应商在线推理、流式输出和推理中即时传输取消。Rust CLI 的单机原型使用文件锁、原子快照持久化和中断状态。持久日志分页、回收策略及多进程并发写入仍需要产品方案。外部 Hook 或插件进程按可信输入运行，独立进程本身没有提供完整沙箱。
