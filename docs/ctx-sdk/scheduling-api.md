# AIOS 可组装内核并发接口与配置规划

本页包含 DSH 语义和后续扩展。已交付的 Rust 接口与适配器边界见[并发控制](channels.md)。

**并发控制由宿主配置，在内核向插件交付请求时执行。** 普通插件保留服务接口和事件写法，调用方无需显式投递消息，provider 无需自行维护队列、线程池或副本路由。只有需要更高并发、独立副本或特殊执行环境时，才补充声明。

| 调整对象 | 规划内容 | 责任方 |
|---|---|---|
| ctx | 沿用 DSH 的服务、依赖、监听和资源管理入口 | 插件开发者 |
| 插件 SDK | 按原调用方式传递参数、结果、时限和取消信号 | SDK 与生态适配层 |
| 插件 Manifest | 沿用 name、inject、provide、intercept，按需增加 scheduling | SDK、适配器与插件作者 |
| 产品装配配置 | 设置调用通道的执行上限、等待预算、副本范围和扩缩规则 | 产品集成方 |
| 服务容器 | 按实际 provider 分配通道，核验调用资格，公平分配名额并选择副本 | 宿主与内核 |
| 任务与资源管理 | 管理独立任务、可选执行池、超时取消、资源回收和统计 | 宿主与内核 |

## 1. ctx 公共接口

| 用途 | 插件使用的接口 | 并发控制方式 |
|---|---|---|
| 启动与装配 | `apply(ctx, config)`、`inject`、`ctx.inject`、`ctx.plugin` | 等待依赖，绑定当前作用域和插件实例。扩容不重复 apply |
| 登记与访问服务 | `ctx.provide(name, value)`、`ctx.get(name)`、`ctx.set(name, value)` | 普通服务对象直接登记，调用自动通过目标服务的通道 |
| 使用原有服务 | `ctx.tools`、`ctx.llm`、`ctx.agents` | 服务键、方法和参数保持原约定。SDK 在调用时核验绑定 |
| 事件及 Hook 注册 | `ctx.on`、`ctx.once` | 由事件契约决定处理方式，不要求插件另选一套并发 API |
| 同步派发 | `ctx.emit`、`ctx.bail` | 立即取得执行资格或明确失败。保持同步返回和短路行为 |
| 异步派发 | `ctx.parallel`、`ctx.serial` | parallel 等待全部监听方，serial 依次等待并按规则短路 |
| 包裹调用 | `ctx.waterfall` | 保留 next 的控制权和结果回传顺序。同步链保持同步 |
| 作用域与清理 | `ctx.extend`、`ctx.isolate`、`ctx.intercept`、`ctx.effect` | 服务隔离与额度归属随实际绑定确定，停用时归还资源 |

DSH 的 serial 和 bail 将 false、null、undefined 视为继续。0 和空字符串可以终止派发。不能仅因接口同名就直接转换返回值。

## 2. 插件 SDK 与统一插件适配层

SDK 保留原有调用方式，内核负责决定何时把请求交给目标插件。Rust 插件无需主动提交线程或协程。经适配层接入的外部插件无需调用 Rust SDK。

| 接入路径 | 保留的开发接口 | 宿主的处理 |
|---|---|---|
| Rust 服务 | 原有同步方法或 Future | 调用前取得服务名额。异步调用可有界等待，同步调用保持同步返回 |
| DSH | apply、inject、ctx.on、ctx.tools | 适配器将调用关联到已挂载的目标。共享 Worker 的总额和目标插件的限额同时生效 |
| Claude Code | 原有命令 Hook 及 JSON 输入输出 | 根据请求编号分别传递参数、结果和取消。保持单个请求的审批顺序 |

服务容器和跨进程适配器共用内核中的等待队列算法。调用通道只负责受理、排队、交付和回收。需要即时返回的服务调用和 Hook 保留请求与应答，不改用广播。插件直接调用原生态内部对象时，只有实际通过内核的边界调用受控。

### 2.1 插件使用的接口

| 能力 | 接口 | 适用范围 |
|---|---|---|
| 服务登记 | ctx.provide、ctx.get | 单个服务对象直接登记。可独立复制的服务可选用 ctx.provide_factory |
| 停止信号 | ctx.deadline、ctx.cancelled 或原接口的 signal | 处理器需要提前停止工作时遵循对应契约 |
| 独立消费 | ctx.publish、ctx.subscribe | 允许稍后处理的通知。订阅方各自维护消费进度 |

### 2.2 宿主与适配器的职责

通过内核确认请求来源、目标、时限、载荷大小和取消范围。分组与副本选择属于装配和调度策略。普通服务方法不增加必填参数，插件无需选择队列、申请线程或调用扩缩接口。

### 2.3 服务通道与任务组

AIOS Agent 宿主使用 `KernelBuilder::with_service_channels()`。插件按原方式登记服务和监听器。内核按 provider 实例控制并发，别名和多个服务共用额度。没有并发声明时，同一实例一次接收一个调用。受管异步调用在缓冲区不可用时挂起发送。同步调用不能等待。宿主可显式设置 `builder.service_backpressure(false)`，使通道在缺少等待预算时返回 busy 或 queue_full。可重入异步单实例未设置产品预算时，宿主按可用 CPU 并行度起步，根据负载和内存余量调节名额。

Rust 插件需要将多项工作一并取消或等待时，可以调用 `ctx.task_scope()?`。原有 `ctx.scope()` 仍返回装配作用域。任务组只在首次使用时建立，不启动线程，也没有独立的服务队列。

| 接口 | 行为 |
|---|---|
| StartContext、CallContext、TaskContext 上的 task_scope() | 分别取得本次激活、当前调用或当前任务下的任务组。启动时取得的组在激活提交后使用 |
| child() | 建立子组。父组停止接收工作或取消时，子组一同响应 |
| run(work).await | 取得名额后调用 work，向它提供 TaskSignal。可读取 is_cancelled() 和 deadline()。调用方的异步执行器负责轮询 |
| spawn_blocking(name, bytes, work) | 把有限的阻塞工作提交给宿主已有的共享池。未配置池时返回 unsupported |
| cancel()、join().await、cancel_and_wait().await | 分别请求取消、停止接收新工作并等待退出、取消后等待退出。释放仍有工作的任务组也会请求取消 |
| status()、load() | 前者统计本组及其后代的未完成数、峰值和关闭状态，后者读取 provider 的共享服务通道负载。共享阻塞池另用 Kernel::blocking_load() 查询 |

在服务回调中使用本次调用的 `ctx.task_scope()`。首个子操作可沿用当前名额。并行的其他子操作需要另取名额，存在等待自身的风险时返回 would_deadlock。请勿在回调内等待同一服务的独立入口，或在组内等待包含自身的任务组结束。

任务组取消后，内核唤醒等待中的 Future。执行器需要继续轮询或释放它。阻塞池移除排队工作，运行中的处理器通过 TaskContext 检查取消并退出。只有工作退出后，等待方才能观察到任务组已排空。插件自行创建的线程和外部运行时内部的直接调用仍由对应运行环境管理。

## 3. 插件 Manifest

在 AIOS 描述文件中增加可选的 `scheduling` 对象。原生 DSH 插件由适配层读取模块导出和包元数据，无需修改原包。SDK 对含异步服务或异步监听的插件自动生成并发声明。以下默认值适用于缺少异步类型信息的外部清单。

| 字段路径 | 允许值 | 缺省值 | 约束 |
|---|---|---|---|
| `scheduling.concurrency` | `"single"`、`{"limited": N}`、`"unlimited"` | `"single"` | 单个处理副本同时执行 1 项、最多 N 项或由宿主限定。N 为正整数 |
| `scheduling.replication` | `"singleton"`、`"stateless"`、`"keyed"` | `"singleton"` | 只允许一个处理副本、允许创建多个等价无状态副本，或按授权标识分配副本并保序 |
| `scheduling.execution` | `"local"`、`"async"`、`"cpu"`、`"blocking"` | `"local"` | 分别要求固定线程、可挂起的异步执行、计算资源或阻塞线程池。local 仅允许 single |

`single` 限制单个副本的同时执行数。`singleton` 限制副本总数。允许多个副本、每个副本只处理一个请求时，组合使用 `single` 和 `stateless`。

**插件清单片段**

```json
{
  "scheduling": {
    "concurrency": "single",
    "replication": "stateless",
    "execution": "async"
  }
}
```

## 4. 产品装配配置

### 4.1 服务并发与扩缩

产品在目标 provider 的 `scheduling` 配置中指定预算。提供该对象时，前七项必填。发送等待预算按需设置，`policy` 由扩缩策略决定。

| 字段路径 | 类型或取值 | 含义与约束 |
|---|---|---|
| `scheduling.maxInFlight` | 正整数 | 同一实例池全部副本的总并发上限，包括正在排空的调用 |
| `scheduling.queueCapacity` | 非负整数 | 接收端可缓冲的请求数上限 |
| `scheduling.queueBytes` | 非负整数，字节 | 接收端已缓冲请求的计费载荷字节上限。与 queueCapacity 同时为零表示不缓冲，否则两者均须为正 |
| `scheduling.timeoutMs` | 正整数，毫秒 | 从提交开始计算，包含排队和执行。与上游截止时间取较早者 |
| `scheduling.replicas.min` | 正整数 | 允许保留的最少处理副本数 |
| `scheduling.replicas.max` | 正整数 | 允许创建的最多处理副本数，不得小于 min |
| `scheduling.scaling` | `"fixed"`、`"adaptive"`、`"custom"` | 固定数量、使用宿主策略或使用经授权的策略插件。fixed 要求 min 与 max 相等 |
| `scheduling.senderCapacity` | 可选非负整数 | 同一个池中等待发送和等待共享配额的合计数量上限，零表示禁止缓冲区外等待 |
| `scheduling.senderBytes` | 可选非负整数，字节 | 上述等待的计费载荷合计上限，零只允许零字节等待。省略的维度不施加额外限制 |
| `scheduling.policy` | 策略插件标识 | 仅 custom 时必须填写，其他方式禁止填写 |

`singleton` 要求 `min = max = 1`。`keyed` 要求宿主能校验保序标识。S3 配置中的整数最大值为 4,294,967,295。`policy` 长度为 1 至 128，以英文字母或数字开头，其余字符可使用英文字母、数字、点、下划线和连字符。

**产品的 scheduling 对象**

```json
{
  "maxInFlight": 8,
  "queueCapacity": 64,
  "queueBytes": 1048576,
  "timeoutMs": 500,
  "replicas": { "min": 1, "max": 8 },
  "scaling": "adaptive"
}
```

### 4.2 统一插件适配层的请求通道

原有插件无需引入 Rust SDK。单独运行的适配器在 workers 列表的对应项中配置 channel，共用 DSH 运行环境的插件在 dsh.channel 中配置。下例给出共享运行环境的 channel 对象。

```json
{
  "max_in_flight": 8,
  "queue_capacity": 64,
  "queue_bytes": 1048576,
  "plugin_limits": { "guard": 2 }
}
```

| 字段 | 含义 |
|---|---|
| max_in_flight | 一条连接允许同时执行的独立请求数，取值 1 至 4096。示例中的 8 个名额由所有挂载插件共用 |
| queue_capacity、queue_bytes | 允许等待的请求数与序列化载荷总字节数。两者同时为零表示不排队，超出等待预算返回 queue_full |
| plugin_limits | 只用于共享 DSH 运行环境。键为插件装配标识，示例中 guard 最多同时处理两个请求，其他插件各自串行。单项上限不可超过连接总额 |

省略 channel 时，连接保持串行，最多等待 1024 条请求，排队载荷上限 8 MiB。配置 channel 时前三个字段必填。单独运行的 Claude Code 命令适配器省略 plugin_limits，对应的 max_in_flight 同时约束该适配器。提高上限前，集成方应确认目标插件及其依赖允许并发。上述数值说明配置含义，不代表实测吞吐量。

宿主在连接建立时协商并发能力。对端无法确认时，拒绝启用要求并发的配置。一个请求只占用一个独立请求名额，嵌套回调必须对应正在等待的上游调用。请求进入等待队列后，等待时间计入超时。取消后需要等处理器结束才能归还名额。连接失效时，同一连接上的其他请求也可能失败。

启用异步执行后，宿主在等待跨进程应答时让出 Tokio 工作线程。同步请求和异步请求共用同一连接的在途上限、排队条数与字节预算。每条连接仍有一个读线程和一个写线程。插件无需创建线程池，原有服务调用和 Hook 写法不变。

例如，连接允许 4 个独立请求，超时插件允许 4 路调用，文件插件仅允许 1 路调用。4 个超时 Hook 可以同时等待文件操作。嵌套的工具调用沿用各自父请求的连接名额，文件插件仍逐个处理。等待预算耗尽时返回 `queue_full`，未开放排队时返回 `busy`。

### 4.3 宿主执行配置

以下为独立 Agent 应用的配置示例，字段由应用解释。`blocking_pool` 保留原名，提供有限任务的公共排队预算和阻塞线程上限。启用 `async-http` 构建时，可增加同级的 `async_runtime`。不填写该项时沿用原执行路径。插件 Manifest、ctx 信封和 DSH 的服务调用方式不变。

| 字段路径 | 类型 | 必填 | 含义 |
|---|---|---|---|
| `blocking_pool.workers` | 正整数 | 是 | 阻塞工作线程上限，线程按需创建 |
| `blocking_pool.queue_capacity` | 非负整数 | 是 | 允许等待的异步和阻塞任务合计条数 |
| `blocking_pool.queue_bytes` | 非负整数，字节 | 是 | 等待任务的载荷字节总上限。两个队列上限须同时为零或同时为正 |
| `blocking_pool.timeout_ms` | 正整数，毫秒 | 否 | 从提交到完成的时限，包含排队。与已有时限取较早者 |
| `async_runtime.workers` | 正整数 | 否 | Tokio 工作线程数。省略时采用运行时默认值 |
| `async_runtime.max_in_flight` | 正整数 | 配置异步时必填 | 同时获准的异步任务上限，包括正在等待 I/O 的任务。仍受全局和作用域任务预算约束 |

**宿主配置片段**

```json
{
  "blocking_pool": {
    "workers": 4,
    "queue_capacity": 256,
    "queue_bytes": 8388608,
    "timeout_ms": 30000
  },
  "async_runtime": {
    "workers": 4,
    "max_in_flight": 64
  }
}
```

示例中的 4 个 Tokio 工作线程可轮流推进至多 64 项异步任务。等待的任务共用 256 条、8 MiB 的队列，先达到任一限制即拒绝新增等待。产品的 `maxInFlight` 仍限定目标服务的调用数。单独配置 `async_runtime` 而缺少 `blocking_pool` 时，Agent 拒绝启动。

以下说明示例应用开启 `async-http` 时的行为。该构建包含 `async-ipc`。宿主在装配时检查实际绑定，选定整项任务的执行方式。缺少异步类型信息的服务仍保持串行。默认等待预算沿用宿主的任务排队配置，按 provider 分别计量。插件或宿主给出更小的额度时取较小值，显式零等待仍生效。

| 装配条件 | 执行方式 |
|---|---|
| 支持异步的 Rust、DSH 或 OpenClaw Agent Loop，配合异步模型、工具目录、工具和兼容的 Hook | 由同一 Tokio 运行时推进。等待模型响应、插件名额与跨进程回复时让出线程 |
| 依赖交互审批、会话归档、上下文引擎、会话工作区、委派工具、同步 Hook 或同步模型传输扩展等能力 | 整项任务沿用有界阻塞路径，保留原有授权和回调顺序 |
| 关闭异步配置 | 沿用原执行方式。仅提高 Worker 并发上限不会把同步等待转换为异步等待 |

Rust 服务可按需实现 `AsyncTool`。自定义异步 Hook 通过 `HookProvider::async_hooks` 提供 `AsyncHooks`，仅实现 `subscriptions` 声明的阶段。装配期间确定订阅范围，声明后缺失实现会返回错误。环绕型 Hook 的 `next` 仅对当前调用有效。已有 DSH 工具和 Claude Code 命令 Hook 由适配器处理，外部适配器的并发配置见 4.2。

**核对执行路径。** 提交任务后，查看 `inspect_scheduling` 返回的 `execution`。`active_async` 和 `active_blocking` 是两类执行中的任务数，`queued_async` 和 `queued_blocking` 是等待数，`peak_async` 和 `peak_blocking` 是执行峰值。`blocking_threads` 只统计按需启动的阻塞工作线程，不含 Tokio 线程。

上例用于说明字段。执行 `./verify benchmark` 可查看两个动态库插件间的完成时延。早期应用层千会话对照的等待预算为 4,096 条、32 MiB，无额外的任务超时限制。该测试固定在途上限，单独对照 1、2、4、8 个 Tokio 线程。选择线程数时应同时核对本机时延、CPU 时间和 provider 的承载能力。

## 5. 服务容器

### 5.1 宿主设置调用通道

| 宿主接口 | 返回值 | 作用 |
|---|---|---|
| `ChannelLimits::new(max_in_flight, queue)` | `Self` | 创建产品给单个 provider 的执行上限和等待预算 |
| `ChannelLimits::with_sender_limits(capacity, bytes)` | `Self` | 两个参数均为 `Option<usize>`。设置缓冲区外等待的数量、字节上限 |
| `ChannelLimits::with_timeout(duration)` | `Self` | 收紧通道的等待和执行时限 |
| `KernelBuilder::default_service_channel(limits)` | `&mut Self` | 为没有专用规则的 provider 设置默认通道，覆盖后续动态登记 |
| `KernelBuilder::service_channel(provider, limits)` | `&mut Self` | 为指定 provider 单独配置通道。不同插件可有不同额度 |

宿主先按 provider 选择专用规则或默认规则，再与插件安全上限取较严值。显式 `single` 服务即使获得更大资源预算，也保持单实例串行调用。两种预算都缺失时仍须应用[清单规范的缺省策略](manifest.md#4-产品运行配置)，不得直接绕过通道。

### 5.2 调度策略与请求参数

插件声明和产品配置合并为 `ServiceSchedule`。Rust 原生 Manifest 通过 `schedule: Option<ServiceSchedule>` 关联调度策略。宿主在装配时校验副本范围、并发上限和执行资源。

| Rust 接口 | 返回值 | 作用 |
|---|---|---|
| `Manifest::scheduled(policy)` | `Manifest` | 为插件关联已核准的服务调度策略 |
| `Manifest::service_schedule()` | `Option<ServiceSchedule>` | 读取插件的调度策略 |
| `ServiceSchedule::new(concurrency, replication, replicas, max_in_flight, queue)` | `Result<Self, ScheduleError>` | 设置单副本并发、复制方式、初始副本数、总并发上限和队列预算 |
| `ServiceSchedule::with_timeout(duration)` | `Self` | 设置服务调用时限 |
| `ServiceSchedule::with_replica_range(min, max)` | `Result<Self, ScheduleError>` | 指定可调整的副本范围，初始副本数须落在范围内 |
| `ServiceSchedule::sender_limits()` | `(Option<usize>, Option<usize>)` | 读取生效的发送等待数量、字节上限 |
| `ServiceSchedule::replicas()` | `usize` | 读取初始副本数。运行时数量通过 load 查询 |
| `CallOptions::with_flow(group)` | `Self` | 宿主在请求进入服务前指定调度分组，默认组号为 0 |
| `CallOptions::with_route(&grant)` | `Self` | 宿主传递一次保序授权。复制请求参数不会延长授权寿命 |
| `CallOptions::with_payload_bytes(bytes)` | `Self` | 声明缓冲和发送等待需要计量的载荷字节数 |
| `CallOptions::with_deadline(deadline)` | `Self` | 指定绝对截止时间，重复指定时取最早值 |

`Concurrency` 包含 `Single`、`Limited(N)`、`Unlimited`。`Replication` 区分 `Singleton`、`Stateless` 和 `Keyed`，分别对应插件声明的三种复制方式。执行资源由宿主根据 `execution` 选择。

### 5.3 调用、负载与扩缩

| 接口 | 返回值 | 谁负责、做什么 |
|---|---|---|
| `ServiceHandle::grant_flow(group)` | `Result<FlowGrant, CallError>` | 宿主为本地入口实例签发非零分组凭据，禁止转授给其他实例 |
| `ServiceHandle::open_route()` | `Result<RouteGrant, CallError>` | 宿主为 keyed provider 创建一个保序标识。首次获得执行名额时确定副本 |
| `RouteGrant::id()` | `NonZeroU64` | 读取该标识。数值本身不能作为授权 |
| `ctx.route_id()` | `Option<NonZeroU64>` | 在 Rust 的 CallContext 中读取当前标识。没有指定时返回 None |
| `ctx.replica()` | `usize` | 当前服务实际使用的副本序号，从 0 开始。该序号仅在当前激活内有效 |
| `ServiceHandle::call_with(options, run)` | `Result<R, CallError>` | 同步调用。无可用名额时立即返回 busy |
| `ServiceHandle::call_async_with(options, run).await` | `Result<R, CallError>` | 异步调用。允许排队时等待可用名额，出队时复核权限、绑定和时限 |
| `ServiceHandle::load()` | `Result<Option<Load>, CallError>` | 宿主查询同一插件实例所有服务的合计负载。未绑定调度策略时返回 None |
| `ScalingPolicy::desired(&LoadSnapshot)` | `ScaleDecision` | 经授权的策略插件根据负载提出目标副本总数和理由 |
| `ServiceHandle::resize_replicas(count).await` | `Result<(), CallError>` | 宿主校验策略和资源后，将本地 provider 的全部关联服务调整到指定副本总数 |

`LoadSnapshot` 向策略插件提供目标实例池、装配修订、采样序号、就绪与排空副本数、运行数、排队时延、完成速率、超时率和资源余量。`ScaleDecision` 关联原修订和采样序号。过期决策不得生效。

**调度规则**

- 同一插件实例导出的服务和别名共用并发额度。当每个副本的并发上限为 N 且没有副本正在排空时，服务并发上限为 `min(maxInFlight, ready_replicas × N)`。
- 扩容时先创建新增副本，关联服务一起生效。任一工厂失败时保留原有副本。缩容时先停止向目标副本分配新请求，待已有调用结束后释放。
- 采用 `keyed` 时，同一标识按进入服务通道的顺序执行，同时最多执行一项，服务别名与不同分组共同遵守该约束。扩容接收新标识，缩容涉及仍有归属的副本时返回 busy。现有授权不会自动转交其他副本或新版本。
- 入口与后端服务各自调整副本数。普通插件无权直接修改其他服务的副本数量或资源上限。

### 5.4 保序标识的签发与回收

宿主根据上层传入的业务范围保留 RouteGrant。内核仅核对标识所属的作用域、provider 激活和继承授权。公平分组决定谁获得下一次服务机会，保序标识决定哪些请求共享状态。二者独立使用。

```rust
// service 为已经绑定的 keyed 服务句柄。首次调用前创建一次。
let grant = service.open_route()?;
let options = CallOptions::default().with_flow(7).with_route(&grant);
let slot = service.call_with(options, |_, ctx| ctx.replica())?;
let same = service.call_with(options, |_, ctx| ctx.replica())?;
assert_eq!(slot, same);
drop(grant);
```

释放最后一个授权句柄后，新的请求不能复用旧参数。已入队的请求仍须通过权限、绑定和时限检查。待已接纳的工作结束，内核删除归属记录。插件负责其业务状态的保存与清理。关闭标识不触发业务数据迁移。

每份 CallOptions 当前携带一个标识。经普通入口转发时标识保持不变。新标识由目标服务签发，不得用另一个 provider 的标识代替。直接使用 Rust 句柄的宿主可以通过上述接口调度同一插件的不同副本。原生 DSH 工具通过 `ReplicaChannel::resolve` 与 `dsh::register_tool_replicas` 显式挂载至共享 Worker，支持固定数量的独立工具实例与目录。单实例入口对多副本声明仍返回 unsupported。

## 6. 任务与资源管理

### 6.1 共享线程池与有界队列

| Rust 接口 | 返回值 | 作用 |
|---|---|---|
| `QueueLimits::new(capacity, bytes)` | `Result<Self, ScheduleError>` | 同时设置队列条数和字节上限。`QueueLimits::NONE` 表示禁止排队 |
| `BlockingLimits::new(workers, queue)` | `Self` | 设置阻塞线程上限和公共排队预算 |
| `BlockingLimits::with_async_concurrency(limit)` | `Self` | 增加异步任务的执行上限，参数为 NonZeroUsize |
| `BlockingLimits::with_timeout(duration)` | `Self` | 设置有限任务从提交到结束的时限 |
| `KernelBuilder::blocking_pool(limits)` | `&mut Self` | 由宿主为内核实例配置共享阻塞线程池 |
| `KernelBuilder::async_task_executor(dispatch)` | `&mut Self` | 接入宿主执行器。收到 Future 后须及时调度或释放 |
| `StartContext::has_async_queue()`、`CallContext::has_async_queue()` | `bool` | 同时配置执行器和异步上限时返回 true |
| `CallContext::spawn_async_tracked(name, payload_bytes, task)` | `Result<TaskReceipt, CallError>` | 提交有限异步任务，复用原有取消、截止时间和回执机制 |
| `Kernel::blocking_load()` | `Option<Load>` | 查询有限任务合计负载，兼容旧接口。未配置时返回 None |
| `Kernel::execution_load()` | `Option<ExecutionLoad>` | 同一时刻的总量、两类任务的运行数、等待数、执行峰值和当前阻塞线程数 |
| `Kernel::execution_resources()` | `Option<ExecutionResources>` | 一次读取原有负载、两类执行上限、共享等待预算及各类等待字节。未配置有限任务池时返回 None |

Rust 宿主可从 `plugin_sdk::host` 导入 `BlockingLimits`、`ExecutionLoad` 和 `ExecutionResources`。新快照的 `load` 字段保留原有统计。`queued_async_bytes` 与 `queued_blocking_bytes` 的和等于 `load.total.queued_bytes`。两类任务分别受 `async_limit` 和 `blocking_limit` 限制，共用 `queue_capacity` 条和 `queue_bytes` 字节。上限表示授权，实际调度还要满足执行器、作用域及内核总配额。示例见[宿主如何查看任务资源](channels.md#宿主如何查看任务资源)。

Agent 的 `inspect_scheduling` 保留 `blocking_pool` 汇总字段，新增 `execution`。其中 `active_async` 和 `active_blocking` 之和等于当前运行数，`queued_async` 和 `queued_blocking` 之和等于等待数。`peak_async` 与 `peak_blocking` 可能出现在不同时间。`blocking_threads` 只统计阻塞池的存活线程，进程总线程数须另行采集。

普通服务通道按调用作用域、直接调用插件和授权分组轮流分配名额。共享线程池按作用域、提交任务的插件和分组分配名额。同组按入队顺序分配名额，完成顺序取决于实际耗时。保序通道按标识维护队列，只有前一项已经完成的队首可以参与所在目标的分组轮转。等待中的任务仍归原插件管理，取得执行名额后才计入运行数。

### 6.2 负载与资源统计

| 字段 | 类型 | 定义 |
|---|---|---|
| `ready_replicas` | `usize` | 已就绪的处理副本数，包含当前正在处理请求的副本 |
| `draining_replicas` | `usize` | 已停止接收新工作、等待已有调用结束的副本数 |
| `running` | `usize` | 已分配且尚未归还的执行名额数 |
| `queued` | `usize` | 接收端缓冲区内的请求或任务数 |
| `queued_bytes` | `usize` | 缓冲区内各项的计费载荷字节数之和 |
| `backpressured`、`peak_backpressured` | `usize` | 缓冲区外等待发送的数量与峰值 |
| `waiting_for_quota` | `usize` | 等待共享配额的数量，未占用服务名额 |
| `peak_running` | `usize` | 同时占用执行名额的峰值 |
| `peak_queued` | `usize` | 等待项数量峰值 |
| `peak_queued_bytes` | `usize` | 排队载荷字节数峰值 |
| `admitted` | `u64` | 累计取得执行名额的次数。业务成功数另行统计 |
| `rejected` | `u64` | 调度器因容量不足拒绝的累计次数 |
| `cancelled` | `u64` | 调度器记录的累计取消次数 |
| `expired` | `u64` | 调度器记录的累计超时次数。异步服务的等待、配额重试和执行按同一次操作计量 |

`ServiceHandle::load()` 返回服务负载。`Kernel::blocking_load()` 和宿主查询操作 `inspect_scheduling` 用于查看线程池负载。`Kernel::scope_snapshot(scope)` 中的 `ProviderSnapshot` 另外提供 `backpressured_bytes`、`waiting_for_quota_bytes`、这两项的 `peak_` 峰值以及 `rejected_senders`。作用域另增 `ScopeUsage.queued_tasks`，与记录已占用任务名额的 `managed_tasks` 分开统计。

### 6.3 错误处理

| 调度错误 | 对外错误码 | 触发条件 |
|---|---|---|
| `PermissionDenied` | `permission_denied` | 未获授权，或凭据不属于当前入口实例 |
| `RouteRequired` | `route_required` | 调用 keyed 服务但未携带保序标识 |
| `WouldDeadlock` | `would_deadlock` | 重复申请已持有的独占资源，或新增等待会使一组服务的全部执行名额互相等待 |
| `FactoryFailed` | `replica_factory_failed` | 创建新处理副本失败 |
| `InvalidConfiguration` | `invalid_configuration` | 配置值或组合违反声明约束 |
| `Unsupported` | `unsupported` | 宿主不能满足必需的调度能力 |
| `Busy` | `busy` | 暂无可用名额且不允许排队、扩缩正在进行，或计划移除的副本仍持有状态归属 |
| `QueueFull` | `queue_full` | 发送等待预算已耗尽，或显式快速失败通道、有限任务池、适配器的排队预算已耗尽 |
| `DeadlineExceeded` | `deadline_exceeded` | 已到截止时间。运行中的同步代码仍需响应停止信号 |
| `Cancelled` | `cancelled` | 已确认任务未执行或已结束 |
| `ExecutorUnavailable` | `executor_unavailable` | 无法取得所需的工作线程或计时服务 |

Rust 调用通过 `CallError::Scheduling(ScheduleError)` 返回调度错误。SDK 按通信契约附带 `code`、`message`、`stage` 和 `started`。遇到 `would_deadlock` 时先结束当前等待，避免持有执行名额立即重试。适用范围见[循环等待](channels.md#循环等待)。插件卸载或权限撤回时，应清理其等待项，禁止将旧任务交给同名新实例。
