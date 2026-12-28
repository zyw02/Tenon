# 与 Cordis 插件的兼容范围

AIOS 通过适配层接入 Cordis 插件。Rust 和 JS/TS 插件共享服务与事件契约时，需明确参数、返回值、错误和生命周期的处理方式。

## 1. 接口对应关系

下表中的 Rust 简写用于动态库 `#[plugin]` 标注的入口及内联模块。以[动态库示例](developer.html#handbook-runtime--新插件如何调用后装入的服务)中的 `memory` 服务为例。它的 `search` 方法接收 `String`，调用时使用 `.await?`。[内置快速入门](quickstart.md)中的同名方法接收 `&str`，同步调用写作 `ctx.memory().search(query)?`。

| 操作 | Cordis 插件 | Rust 插件 |
|---|---|---|
| 插件入口 | 直接使用原插件导出或 `apply` 函数。 | 两种构建均可用 `#[plugin(name = "reader")]` 声明同步或异步 `apply`。动态库可简写为 `#[plugin]`。 |
| 声明依赖 | 在插件对象中声明 `inject`，加载时等待依赖。 | 在 `#[plugin]` 中声明 `inject(S)`，缺少该服务时整个插件等待。 |
| 局部挂载 | `ctx.plugin` 挂载子插件，`ctx.inject` 按依赖启停。 | `ctx.plugin(apply)?` 和 `ctx.inject([MemoryService], apply)?` 都返回 `Fiber`。作用域内可发现的增量服务无需另写 `optional(S)`。 |
| 隔离与替换 | `ctx.isolate` 选择服务范围，`ctx.set` 更新已提供的值。 | `ctx.isolate(MemoryService)` 只隔离指定服务。`ctx.set(MemoryService, store)?` 更新当前挂载提供的单实例服务。 |
| 资源清理 | `ctx.effect` 登记资源与清理函数。 | `ctx.effect(install)?` 登记同步资源。闭包直接返回异步块时用 `ctx.effect(\|\| async { … }).await?`。 |
| 按名获取服务 | `ctx.get("memory")`，不可见时返回 `undefined`。 | `ctx.get("memory")?`，不可见时返回 `None`。启动时只查已装配的绑定，调用时可按授权发现新服务。内置模式还需启用 `wire` 并生成相应编解码器。 |
| 按契约访问服务 | `ctx.memory.search(query)` | 按需查询用 `ctx.get(MemoryService)?`。声明启动依赖后可直接调用 `ctx.memory().search(query).await?`。 |
| 提供服务 | `ctx.provide("greeting", value)` | 动态库可在 `impl` 上写 `#[service("greeting")]`，再将结构体实例传给 `ctx.provide`。已有共享接口仍用 `ctx.provide(GreetingService, value)?`。 |
| 生命周期 | 插件挂载后失效时，由 Cordis 撤销 Fiber 和资源。 | 宿主在插件撤回后停止提供服务、撤销监听并回收登记。 |
| 事件与 Hook | 使用 `ctx.on`、`ctx.emit`、`ctx.waterfall` 等方法。 | 通过契约声明派发方式后，写 `ctx.on(Ping, handler)?`、`ctx.emit(Ping, value)?` 或 `ctx.waterfall(Wrap, value, next)?`。 |
| 异步服务并发 | 同一服务的多个异步调用可以交错进行。 | 含异步入口的 SDK 插件默认自适应，服务和监听器共享额度。宿主控制在途数，`Scheduling::SINGLE` 保证单实例互斥。详见[并发控制](channels.md)。 |

Cordis 插件在 JS/TS 运行环境中执行。Rust 插件统一使用 `plugin-sdk`，可内置或独立装载。双方以服务键、方法名、参数和返回值约定调用方式。

## 2. 可以保持的语义

以下行为在两边使用相同接口约定时保持一致：

- 服务依赖未满足时暂不启动插件，依赖恢复后重新激活。
- 替换 provider 后，新请求使用新的 provider，已经开始处理的调用继续使用原绑定。
- 撤回 provider 后，依赖该服务的插件暂停，而不是继续调用失效对象。
- 监听器默认按登记顺序执行。布尔选项 `true` 表示前置。`bail` 和 `serial` 在取得有效决定后停止。`waterfall` 处理器跳过 `next()` 时，下一层和最终操作都不会启动。
- `events.dispatch` 可枚举当前监听器。派发一次包含 `once` 的事件后，再次枚举时不会重复列出已触发的单次监听器。
- `inject([])` 无需等待依赖。局部重新声明同一服务时，只遮蔽父级对该服务的注入值，保留外层和当前分支的拦截配置。
- 一次性定时回调开始前即撤销自身。此后资源列表不再列出该项，重复撤销不会再次取消任务。
- `ctx.isolate` 只影响指定的服务和派生作用域，不改变其他调用方的绑定。

这些约定描述的是可观察行为，不代表两套运行环境共用同一个对象、线程或执行器。

## 3. 跨语言调用的限制

以下行为依赖运行环境本身，不能通过通用 JSON 通道保留：

| 差异 | 说明 |
|---|---|
| JS 对象身份与原型链 | Cordis 可以直接访问同一 JS 环境中的对象实例、动态属性和代理。跨语言接口传递 JSON 数据，不能保留对象引用。 |
| 隔离视图中的依赖 | 内置 Rust 插件在同一导入键上切换隔离实现时保留清单注入值。Cordis 4.2.1 插件在内部调用 `isolate` 后，访问同名服务属性需要隔离视图中的依赖声明。 |
| 监听器错误 | 内置 Rust 插件可以逐个处理快照回调的错误。整组 `emit` 和 `parallel` 按派发顺序汇总监听器失败，返回 `EmitError::Aggregate`。Cordis 4.2.1 的 `emit` 只汇总同步抛出的异常。它不等待返回的 Promise，拒绝原因由监听器的日志记录器处理。需要等待异步监听器结束时用 `parallel`。 |
| `this` 与动态属性 | 依赖调用对象、`arguments` 或运行期添加属性的 JS 插件需要保留 JS 执行环境。 |
| 同步返回 | JS 调用 Rust 远端服务时使用异步应答；需要同步返回或直接抛出原生异常的逻辑应留在同一环境，或由适配器实现相应的同步通道。 |
| `next()` 生命周期 | 跨进程的 `waterfall` 通过一次性回调继续下一层。处理器不能保存 `next()` 到原调用结束之后，也不能重复调用。 |
| 定时器调度 | Rust 启动阶段登记的回调在提交后开始计时，执行时共享实例额度。一次性回调到期后可能等待准入。周期回调跳过错过的时刻，避免重叠执行。 |
| 原生插件与文件加载 | AIOS 动态库加载器管理 Rust `.so` 插件；Cordis 仍负责加载和刷新 JS/TS 模块。 |
| 事件索引与执行额度 | 通知索引和受管并发是 AIOS 的可选能力，只影响纳入相应路由的调用，不接管插件自建的线程、网络请求或原运行时的内部调用。 |

## 4. 跨语言部署

同一 JS 环境中的服务可以保留原始对象和异常。需要让 AIOS 控制这些服务的并发时，由宿主通过 `routeLocalServices` 建立代理，并在派生作用域中加载调用方。跨进程调用使用 `routeServices` 和 JSON 编解码，要求契约双方约定参数和返回值。

通用服务通道支持请求、应答和取消，也可以编码事件、Hook 和生命周期消息。需要同步返回、执行 `next()` 或传递流时，适配器必须明确实现相应能力；只声明服务清单不能替代运行时支持。

接入已有插件时，应逐项核对它使用的服务、事件和 Hook。兼容范围按实际使用的契约确定。
