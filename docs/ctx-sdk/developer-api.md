# ctx 与插件 SDK 接口规范

[AIOS 插件开发规范](README.md)　/　S3 接口基线　/　DSH v0.3.0-rc.4

**DSH 插件沿用原来的 ctx。Rust SDK 对同一组操作提供类型化接口。** 服务键、事件名、方法名、参数含义、同步与异步边界、返回值和错误行为共同构成兼容要求。AIOS 的可选能力单独列出。

| 开发任务 | 标准入口 | 约定 |
|---|---|---|
| 声明和挂载插件 | apply、inject、provide、ctx.plugin、ctx.inject | [插件启动与依赖](#1-插件启动与依赖) |
| 提供和使用能力 | ctx.provide、ctx.get、ctx.set、ctx[服务键] | [服务与作用域](#2-服务与作用域) |
| 通知、裁决和包裹调用 | ctx.on、ctx.once、ctx.emit、ctx.parallel、ctx.serial、ctx.bail、ctx.waterfall | [事件与-hook](#3-事件与-hook) |
| 登记和释放资源 | ctx.effect、ctx.fiber、ctx.logger、可选 timer 服务 | [生命周期与资源清理](#4-生命周期与资源清理) |
| 编写原生插件 | Plugin、Ctx、Fiber、服务客户端、事件与 Hook 类型 | [Rust SDK](#5-rust-sdk) |
| 使用附加能力 | 只读调用信息、具名服务、工厂、清理和主题订阅 | [AIOS 可选扩展](#6-aios-可选扩展) |

第 1 至 4 节规定 DSH 插件侧的接口。第 5、6 节说明 Rust 对应写法和可选扩展。实际发布的 Rust 方法及签名见 [SDK 0.4.0 接口规范](release-api.md)。静态声明与运行时操作的关系见 [Rust SDK 与 manifest 接口基线](rust-sdk.md)。插件通过扩展 Context 声明服务，通过扩展 Events 声明事件。ctx.tools、ctx.agents、ctx.agentLoop、ctx.llm 等服务按需装配，各自的方法和事件由对应契约包定义。

## 1. 插件启动与依赖

### 1.1 插件入口与声明

DSH 插件支持函数、含 apply 方法的对象和类三种入口。宿主分别调用 plugin(ctx, config)、plugin.apply(ctx, config) 或 new Plugin(ctx, config)。适配层保留原入口，插件无需新增参数、替换导出名或重写插件包。

| 原名 | 类型或形式 | 行为 |
|---|---|---|
| name | string，可选 | 插件显示名。不能据此推断服务键或唯一实例标识 |
| Config | StandardSchemaV1，可选 | 依赖满足后同步校验并转换配置。校验失败时抛出 ValidationError，不执行入口。该版本不支持异步校验 |
| inject | string[] 或服务键到元数据的映射，可选 | 每个键均为启动依赖。数组形式等价于将每个键映射到 null。对象中的 false 或 null 不表示依赖可选 |
| provide | string 或 string[]，可选 | 声明提供的服务名。只有实际登记对象后，才有可供调用的服务 |
| intercept | `Record<string, boolean>`，可选 | 按服务名声明插件使用哪些服务的调用方配置。这里的布尔值与 ctx.intercept 调用时传入的配置内容分别处理 |
| apply | apply(ctx, config) | 对象插件的入口。config 是当前可用的配置。异步初始化须等待完成，入口返回的清理动作由所属挂载管理 |

类插件保留 @Inject(name, config?)。用于类时声明启动依赖，用于方法时只在该方法所需依赖可用时执行。实现 Service 子类时，通过 super(ctx, name) 登记服务。

### 1.2 按依赖范围选择接口

| 插件需求 | 写法 | 服务缺失或撤回时 |
|---|---|---|
| 整个插件需要该服务 | inject = ['tools'] 或 inject = { tools: null } | 缺失时等待。撤回时停用依赖方，恢复后按有效配置重新启动 |
| 仅一项功能需要该服务 | ctx.inject(deps, callback) | 只停用回调所登记的功能。恢复或换绑后重新激活 |
| 仅查询此刻可用的服务 | ctx.get(name) | 未取得服务值时返回 undefined。查询本身不建立持续依赖 |
| 挂载另一个插件 | ctx.plugin(plugin, config?) | 子插件按自身依赖启停。父插件退出时一并撤回 |

ctx.inject 等价于按给定 inject 挂载一个以 callback 为入口的子插件。回调使用收到的局部 ctx 登记服务、监听器和资源，确保局部功能停用时可以单独清理。

```ts
import type { Context } from '@deepseek-ai/cordis'
import type {} from './contract.js'

export function apply(ctx: Context) {
  ctx.inject(['text.normalize'], local => {
    local.on('text/indexed', async text => {
      const value = await local['text.normalize'].run(text)
      local.logger.debug('normalized length: %d', value.length)
    })
  })
}
```

本例使用[共享类型声明](README.md#321-共享类型声明-contractts)。text.normalize 暂不可用时，插件本身仍可启动，该监听器随服务的可用状态登记或撤回。

### 1.3 挂载结果

ctx.plugin 和 ctx.inject 返回 `Fiber & PromiseLike<Fiber>`。Fiber 代表一次挂载，记录该挂载的状态、依赖和清理动作。同一插件的多次挂载各有自己的 Fiber。

| 接口 | 含义 |
|---|---|
| await handle、await fiber.await() | handle 是 ctx.plugin 或 ctx.inject 的返回值。等待当前加载或卸载过程结束，取得 fiber。配置或启动失败时抛出错误。依赖未满足时可以停在 PENDING |
| fiber.state | PENDING 等待依赖、LOADING 启动中、ACTIVE 已生效、FAILED 启动失败、UNLOADING 正在清理、DISPOSED 已撤销 |
| fiber.update(config, noSave?) | 更新配置。noSave 为 true 时抑制保存通知。等待依赖期间可保留原始配置，激活时再解析 |
| fiber.restart() | 按当前配置重新启动这次挂载并等待结果 |
| fiber.dispose() | 撤销挂载，等待清理结束。撤销后，依赖恢复不会重新激活该挂载 |

## 2. 服务与作用域

### 2.1 服务登记与访问

| DSH 接口 | 返回及行为 |
|---|---|
| ctx.provide(name, value?) | 登记服务并返回撤销函数。可以先登记再赋值。函数作为服务值原样保留。相同绑定范围内重复登记同名服务报错 |
| ctx.set(name, value) | 更新本次挂载已登记的值。未登记或属于其他挂载时抛错。修改值本身不等同于撤回并重新挂载 provider |
| ctx.get(name, strict = true) | 返回服务值或 undefined。默认只读取已激活 provider 的服务。传入 false 时可读取已登记但尚未激活的值 |
| ctx.tools、ctx['text.normalize'] | 按当前作用域和已声明的依赖访问服务。点号属于键名时使用完整字符串。直接属性访问保留原有依赖检查 |
| ctx.accessor(name, { get, set? }) | 定义计算属性。保留读写回调的 this 和实参，属性随所属挂载撤回 |
| ctx.mixin(source, members) | 将服务或对象的指定成员映射到 ctx。members 可为成员名数组，或从源成员名到 ctx 属性名的映射 |

DSH 支持用 ctx.get 查询未列在 inject 中的服务。AIOS 独立校验访问权限。未授权时明确拒绝，禁止通过非严格查询、缓存的服务引用或别名绕过授权。取得服务值不代表取得调用尚未就绪服务的权限。

### 2.2 作用域与调用方配置

| DSH 接口 | 在派生 ctx 中改变什么 | 保持不变的内容 |
|---|---|---|
| ctx.extend(meta?) | 继承当前 ctx，为派生 ctx 增加属性 | 父级 ctx 的属性、登记和授权 |
| ctx.isolate(name, label?) | 为指定键选择独立绑定范围。省略 label 时创建新标识，使用同一 symbol 可共享该范围 | 其他服务键的绑定。新范围缺少实现时不得回退到父插件已注入的同名服务 |
| ctx.intercept(name, config) | 为下级调用方叠加该服务的配置 | 原服务实现、父级及其他分支的配置 |

服务通过 `this[Service.resolveIntercept]()` 读取调用方配置。先取 inject 中该键的元数据，再从根到当前作用域依次合并 intercept 配置。默认浅合并，后者覆盖同名项。服务可以通过 Service.mergeIntercept 自定义合并规则。派生作用域不得扩大宿主授予的权限。

### 2.3 原生对象与扩展点

| 名称 | 用途 |
|---|---|
| Context.is(value)、ctx[Context.root]、ctx.baseUrl | 判断 ctx、访问根 ctx、读取可选的模块解析基址 |
| ctx[Context.isolate]、ctx[Context.intercept]、Context.filter、Context.effect | 绑定范围、调用方配置、事件过滤和清理动作诊断使用的 symbol |
| ctx.registry、ctx.reflect、ctx.events | 查询插件挂载记录、解析属性和服务、派发事件。服务查询使用 ctx.get，ctx.registry 按插件入口管理挂载 |
| ctx.fiber、ctx.fiber.runtime | 当前挂载及共享同一插件入口的运行记录。JavaScript 运行时还提供 ctx.runtime，TypeScript 使用已声明的 ctx.fiber.runtime |
| Service.init、Service.check、Service.invoke | 类实例初始化、可用性判断、可调用服务的函数体 |
| Service.metadata、Service.mergeIntercept、Service.resolveIntercept | 调用方配置的类型、合并与解析 |
| Service.extend、Service.tracker | 派生服务对象及跟踪调用关联 |

这些名称保留 DSH 的原生含义。符号、函数、对象身份和 Proxy 行为由原宿主维护。适配器只能将契约明确规定的数据和操作映射到其他宿主，不能把上述对象直接序列化为普通字段。

## 3. 事件与 Hook

监听器统一通过 ctx.on 或 ctx.once 登记。事件的发布方依照契约选择派发方式。通知、需要结果的裁决、允许控制后续执行的 Hook 有不同的完成条件。

### 3.1 监听与撤销

| 接口 | 约定 |
|---|---|
| ctx.on(name, listener, options?) | 持续监听，返回该次登记的撤销函数 |
| ctx.once(name, listener, options?) | 在首次进入回调前撤销登记。递归触发时最多执行一次 |
| options | 布尔值是 prepend 的简写。对象支持 prepend 和 global。prepend 将监听器放到队首，global 跳过 ctx 过滤，仍须通过宿主授权 |
| ctx.events.dispatch(type, args) | 解析接收对象和事件名，返回绑定后的回调列表。调用方负责逐个执行。解析会从 args 移除接收对象和事件名 |

事件名可为字符串或 symbol。五种派发方法均保留 (name, ...args) 和 (thisArg, name, ...args) 两种形式。thisArg 作为监听器的 this，并通过 thisArg[Context.filter] 参与过滤。

默认按登记顺序处理。派发过程中已撤销且尚未执行的监听器会被跳过，waterfall 继续进入下一层。撤销登记不会中断已进入的回调。宿主必须等这些回调真正结束后再回收关联资源。

### 3.2 派发、返回与异常

| 派发方式 | 返回时机及结果 | 失败行为 |
|---|---|---|
| ctx.emit(name, ...args) | 同步依次调用监听器，返回 void，不等待其 Promise | 继续通知剩余监听器，最后把同步异常汇总为 AggregateError。返回的 Promise 被拒绝时由对应监听器的日志记录 |
| ctx.parallel(name, ...args) | 并行调用，全部结束后完成 `Promise<void>` | 等待所有分支结束，再按派发顺序汇总异常为 AggregateError |
| ctx.serial(name, ...args) | 依次等待每个结果，遇到首个有效结果立即返回。全部继续则完成为 undefined | 抛错或拒绝时停止，返回的 Promise 被拒绝 |
| ctx.bail(name, ...args) | 同步取得首个有效结果，无结果返回 undefined。不会等待 Promise | 同步异常立即向调用方抛出 |
| ctx.waterfall(name, ...args, next) | 每层决定是否调用 next()，返回最外层的结果。保留同步值或 Promise | 同一层重复调用 next() 抛错。外层可以按契约处理内层错误 |

**短路规则**　serial 和 bail 仅将 null、undefined、false 视为继续。0 和空字符串均为有效结果。waterfall 由处理器是否调用 next() 决定后续动作，不能用返回值真假替代。

**Hook 权限**　由动作 provider 规定触发时机、可修改的参数、能否阻止执行以及返回值的处理方式。已有 signal 字段按原契约传递。例如 DSH 的 [tools/execute](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/packages/core/tools/src/events.ts) 向监听器传入 exec 和 next。包装调用时仅允许修改 exec.signal，退出时须恢复。provider 应将取消传到实际执行方，并保留原调用方的取消能力。

**同步边界**　同步返回的接口必须在返回前完成契约要求的工作。宿主不得改为后台投递后立即报告成功。若插件必需的同步回调、返回值或 next() 控制权无法保留，装配时返回 unsupported。

## 4. 生命周期与资源清理

### 4.1 登记和撤销

ctx.provide、ctx.on、ctx.once、ctx.plugin 和 ctx.inject 创建的登记由所属挂载管理。对自行申请的资源，插件使用 ctx.effect(install, label?) 将申请和清理放在一起。

| 操作 | 完成条件 |
|---|---|
| ctx.effect(install, label?) | 立即执行 install，收集清理函数。支持返回清理函数、解析为清理函数的 Promise，以及产生清理函数的同步或异步可迭代对象 |
| await ctx.effect(asyncInstall, label?) | 等待异步安装完成，取得撤销函数。此时资源仍然有效 |
| await dispose() | 调用对应 effect 的撤销函数并等待清理。提前撤销和随插件自动清理共用这一登记，清理动作最多执行一次 |
| ctx.fiber.getEffects() | 获取各项登记的 label 和 children，供诊断资源归属使用 |

**释放顺序**　同一个 effect 收集的清理函数按逆序执行。不同登记的清理按登记的逆序启动，异步清理可能同时进行。有严格先后要求的操作应放在同一清理流程中依次等待。provider 须等依赖方完成清理后再释放相应资源。

**失效处理**　已撤销的挂载不得创建新登记。自动清理遇到错误时须保留诊断信息。AIOS 宿主只有在确认调用、任务和回调均不再引用旧代码后，才可释放对应的原生动态库。

### 4.2 配置与日志

| 接口 | 用途 |
|---|---|
| ctx.fiber.rawConfig、ctx.fiber.effectiveConfig | 分别表示原始输入与最近一次激活或更新所用的配置。停用后仍可能读到后者，是否运行以 fiber.state 为准 |
| ctx.fiber.resolveConfig(config) | 解析候选配置，不发布此次变更。ValidationError.is(error) 判断校验错误，error.issues 保留具体问题 |
| ctx.logger(name?)、ctx.logger.debug/info/warn/error | 获取命名日志对象，或按级别直接记录日志 |
| ctx.logger.exporter(exporter) | 登记日志输出器，返回撤销函数 |

### 4.3 可选定时器

timer 插件登记 ctx.timer，并将下列方法映射到 ctx。依赖这些方法的插件用 inject 声明 timer。delay 单位为毫秒。

| 接口 | 返回与清理 |
|---|---|
| ctx.timeout(callback, delay) | 返回撤销函数。到期执行一次 |
| ctx.timeout(delay) | 返回 `Promise<void>`。到期完成，提前清理时拒绝 |
| ctx.interval(callback, delay) | 返回撤销函数。定期调用，不等待上一次回调的 Promise |
| ctx.interval(delay) | 返回异步迭代器。退出迭代时释放定时器 |
| ctx.throttle(callback, delay, noTrailing?) | 返回节流后的函数。noTrailing 为 true 时关闭末次补调。调用其 dispose() 停用 |
| ctx.debounce(callback, delay) | 返回防抖后的函数。调用其 dispose() 停用 |
| ctx.setTimeout(callback, delay)、ctx.setInterval(callback, delay) | 保留上游已弃用的别名，供存量插件使用 |

## 5. Rust SDK

[发布接口](release-api.md)列出各阶段允许的操作、返回值和示例。SDK 按启动、调用和清理阶段区分可用接口，对应 Setup、Call 和 Cleanup。服务键和方法名均以共享契约为准。

| 操作 | 启动时 | 运行期间 |
|---|---|---|
| 服务查询与调用 | ctx.get(S)? 或 ctx.memory().search(query)? | 同左。异步方法使用 .await? |
| 局部挂载 | ctx.plugin(apply)?、ctx.inject::<S>(apply)? | 在相同方法后使用 .await? 取得 Fiber |
| 监听与撤回 | ctx.on::<E>(handler)?、ctx.once::<E>(handler)? 返回 ListenerDisposer | 通过 .await? 取得 Fiber。撤回用 dispose_async().await |
| 登记服务 | ctx.provide::<S>(value)? 直接登记。需要单独撤回时使用 provide_with_handle | 同一登记者可用 ctx.set::<S>(value)? 更新。预留、清空或通知就绪变化使用 Provision |
| 受管资源 | ctx.effect 返回 EffectDisposer。ctx.defer 和 defer_async 仅登记清理 | ctx.effect 归属本次挂载。effect_async 和 effect_group 支持异步撤回 |

局部挂载配置使用 PluginConfig，支持配置解析、更新判定和保存通知。Fiber 可通过 state()、settled().await、restart().await、update(value).await 及 dispose_async().await 管理。未满足依赖时保持 Pending。局部挂载以外的独立插件由宿主装配，相关示例见[作用域和配置](release-api.md#31-局部挂载与配置)。

## 6. AIOS 可选扩展

### 6.1 身份和本次调用

| 接口 | 结果 | 适用阶段 |
|---|---|---|
| ctx.instance_id() | &Context，当前激活实例身份 | 启动、调用、清理 |
| ctx.scope() | 启动为 &str，调用为 Option<&str> | 启动、调用 |
| ctx.config::<C>() | Option<Arc<C>>，当前生效配置快照 | 启动、调用、清理 |
| ctx.caller()、ctx.revision() | 直接调用方 Option<&Context> 和修订 Option<u64> | 调用 |
| ctx.request_id() | Option<&str>，wire 特性启用且存在来路标识时有值 | 调用 |
| ctx.deadline()、ctx.cancelled() | Option<Instant> 和 bool，分别读取截止时间及当前取消状态 | 调用 |

原版 DSH 插件沿用各服务既有参数与 signal。JS 适配层还可用 currentCall() 读取本次请求标识、取消信号和可选时限。DSH 的 ctx.config 服务仍保留原服务键。Rust 的同名本地方法只读取配置快照，若契约键同名可另设访问器，或用 ctx.get(S)。

### 6.2 服务组、并发与消息

- 同一服务的具名实现使用 ctx.provide_named 和 ctx.get_named。按宿主指定顺序查询组成员用 ctx.get_group::<S>(name)?。客户端仅在本次 ctx 借用期间有效。
- ctx.provide_factory::<S>(name, factory) 返回 StartResult。工厂接收副本编号，普通插件仍使用 ctx.provide。并发声明和产品预算见[并发控制](channels.md)。
- ctx.publish::<E>(payload) 返回 Result<u64, MessageError>，序号表示已经写入历史。ctx.subscribe::<E>() 返回 Result<MessageSubscription<E>, MessageError>，通过 poll()、wait(duration) 或 wait_async().await 读取。仅支持 emit 模式的通知。
- [同一 JS 运行环境中的调用](../../sdk/cordis/README.md)通过 routeLocalServices 管理选定的异步服务。跨进程 JSON 方法由 routeServices 和 Endpoint 接入。两种方式都不向业务参数追加调度字段。

## 7. 兼容性判定

下表为适配层的兼容性要求。具体 Rust 入口返回类型化错误，原版 Cordis 抛出原生异常。通用服务通道当前的错误映射见[信封与错误码](protocol.md)。

| 情况 | 处理要求 |
|---|---|
| 可选服务未绑定 | DSH 返回 undefined，Rust 返回 Ok(None) |
| 必需依赖尚未就绪 | 挂载保留在等待状态。调用已不可用的依赖时报告 dependency_unavailable |
| 插件所需行为无法提供 | 装配时返回 unsupported，禁止静默忽略、伪造成功或改为另一种派发方式 |
| 访问未获授权或授权已撤回 | 返回 permission_denied。通过旧客户端、派生 ctx 或别名调用同样受限 |
| 旧绑定已退出 | 失效客户端报告 binding_retired。新调用按当前有效绑定重新解析 |
| 配置校验失败、监听失败或 Hook 违反约定 | 保留原生错误。跨宿主分别关联 invalid_configuration、listener_failed、hook_protocol_error |

同一插件在兼容宿主上应具有相同的服务可见范围、依赖启停、调用结果、Hook 顺序、失败行为和撤销结果。服务和事件的业务内容由各自契约定义。完整错误字段见[通信协议与错误处理](protocol.md)。

上游依据　[插件与依赖](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/cordis/src/registry.ts) · [挂载与清理](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/cordis/src/fiber.ts) · [ctx](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/cordis/src/context.ts) · [服务访问](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/cordis/src/reflect.ts) · [服务配置](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/cordis/src/service.ts) · [事件派发](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.3.0-rc.4/vendor/cordis/src/events.ts)
