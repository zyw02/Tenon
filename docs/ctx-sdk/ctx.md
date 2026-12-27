# ctx 运行时上下文

`ctx` 是 SDK 传入插件入口和回调的运行时上下文。内置插件和动态库插件都使用 `plugin_sdk::Ctx<'a, P>`。签名以内置构建为例。路由与亲和接口要求常驻构建启用 `wire`，动态库构建启用服务支持。动态库的配置读取、错误类型及返回值见[动态库接口](developer.html#dylib-api)。JavaScript 和 TypeScript 使用 Cordis `Context`。其他接口见 [SDK 接口参考](sdk.md)。

两种构建模式下，`ctx.plugin` 挂载子插件，`ctx.inject` 按依赖启停局部功能，`ctx.isolate` 隔离服务，`ctx.set` 更新实现，`ctx.effect` 登记清理。独立交付时请查阅[阶段和返回值](developer.html#dylib-api--局部挂载与清理)。

**编写动态库时**，在 `#[plugin]` 的入口或内联模块中直接写 `ctx.on(Ping, handler)`、`ctx.emit(Ping, value)` 和 `ctx.inject([MemoryService], apply)`。回调需要调用上下文时，写 `ctx.on(Ping, |ctx, value| …)`。下文的显式泛型和 `on_with_ctx` 等方法仍可用于宏外代码及内置插件。详见[动态库常用写法](developer.html#dylib-api--常用写法)。

跨节点调用沿用本地接口，宿主负责[节点装配](sdk.md#sdk-11)与[事件转发](sdk.md#sdk-12)。

<a id="ctx-01"></a>

## 01　接口索引

| 接口组 | 组成与职责 |
|---|---|
| [上下文与阶段](#ctx-01) | 启动、调用和清理三个阶段 |
| [实例与作用域](#ctx-02) | 身份、配置、元数据、隔离和策略 |
| [服务与属性](#ctx-03) | 提供、查询、替换服务和登记属性 |
| [插件与依赖](#ctx-04) | 挂载子插件，按依赖状态启停局部功能 |
| [事件与 Hook](#ctx-05) | 监听、通知、决策、调用链和消息订阅 |
| [任务与定时器](#ctx-06) | 任务范围、超时、取消和定时执行 |
| [清理与日志](#ctx-07) | 登记清理动作、管理资源和输出日志 |
| [上下文错误](#ctx-08) | 服务、调度、消息及事件错误 |
| [JS / TS 上下文](#ctx-09) | Cordis 的服务、挂载、事件和资源接口 |
| [JS / TS 定时器](#ctx-09) | 可选定时器插件提供延迟、周期、防抖和节流 |

### ctx 类型与方法

| 接口组 | 职责 | 类型与方法 |
|---|---|---|
| [上下文与阶段](#ctx-01) | 启动、调用和清理三个阶段 | `Setup`、`Call`、`Cleanup` |
| [ctx 方法总表](developer.html#ctx--ctx-methods) | 按分类与阶段查找 Rust 接口 | 方法名、用途、可用阶段与调用条件 |
| [上下文错误](#ctx-08) | 服务、调度、消息及事件错误 | `CallError`、`ScheduleError`、`MessageError`、`EmitError` |
| [JS / TS 上下文](#ctx-09) | 本次挂载对象，负责管理插件与资源 | `ctx.fiber` |
| [JS / TS 上下文](#ctx-09) | 解析相对路径时使用的基础地址，可选 | `ctx.baseUrl` |
| [JS / TS 上下文](#ctx-09) | 检查目标是否为 Cordis 上下文 | `Context.is` |
| [JS / TS 上下文](#ctx-09) | 标识根上下文、资源记录、事件筛选、隔离及拦截信息 | `Context.root`、`Context.effect`、`Context.filter`、`Context.isolate`、`Context.intercept` |
| [JS / TS 上下文](#ctx-09) | 派生上下文，隔离特定服务或附加服务策略 | `ctx.extend`、`ctx.isolate`、`ctx.intercept` |
| [JS / TS 上下文](#ctx-09) | 按名称查询、登记和替换服务 | `ctx.reflect`、`ctx.get`、`ctx.provide`、`ctx.set` |
| [JS / TS 上下文](#ctx-09) | 登记计算属性，转发服务成员 | `ctx.accessor`、`ctx.mixin` |
| [JS / TS 上下文](#ctx-09) | 挂载插件或在依赖满足时启用局部功能 | `ctx.registry`、`ctx.plugin`、`ctx.inject` |
| [JS / TS 上下文](#ctx-09) | 安装资源并登记释放操作 | `ctx.effect` |
| [JS / TS 上下文](#ctx-09) | 登记持续或单次监听器 | `ctx.events`、`ctx.on`、`ctx.once` |
| [JS / TS 上下文](#ctx-09) | 发送通知、等待完成、获取决定或控制执行链 | `ctx.emit`、`ctx.parallel`、`ctx.serial`、`ctx.bail`、`ctx.waterfall` |
| [JS / TS 上下文](#ctx-09) | 按名称取得日志对象 | `ctx.logger` |
| [JS / TS 定时器](#ctx-09) | 启用插件后安排一次或周期执行 | `ctx.timer`、`ctx.timeout`、`ctx.interval` |
| [JS / TS 定时器](#ctx-09) | 启用插件后执行防抖或节流 | `ctx.debounce`、`ctx.throttle` |
| [JS / TS 定时器](#ctx-09) | 登记可撤回的延迟或定时回调 | `ctx.setTimeout`、`ctx.setInterval` |


### Ctx<'a, P = Call>

**类型参数**

- `'a` — 上下文的有效期。由上下文借出的客户端受该生命周期约束。
- `P` — 阶段标记。默认值为 `Call`。阶段决定可用方法及接收者类型。

| 阶段 | 典型签名 | 操作范围 |
|---|---|---|
| `Setup` | `&mut Ctx<'_, Setup>` | 启动、服务登记、依赖挂载、资源初始化 |
| `Call` | `&Ctx<'_, Call>` | 服务调用、事件派发、任务控制、运行期挂载 |
| `Cleanup` | `&Ctx<'_, Cleanup>` | 读取实例、配置和元数据，访问清理视图内的服务与日志 |

宿主可按值向异步挂载和清理回调传入上下文。本章用自定义的 `memory` 服务演示插件协作。`ctx.memory()` 由[服务契约宏](sdk.md#sdk-03)生成，`search` 方法由契约作者定义。

### 类型约定

| 类型 | 含义 |
|---|---|
| `ComponentError` | `Box<dyn std::error::Error + Send + Sync>` |
| `Result<T>` / `StartResult` | `std::result::Result<T, ComponentError>` / `Result<()>` |
| `Registration` | `std::result::Result<ListenerDisposer, MessageError>` |
| `Handled<T>` | `std::result::Result<T, EmitError>` |
| `ServiceFuture<'a, T>` | 生命周期受限、可跨线程移动的装箱 Future，输出为 `T` |
| `S` / `E` / `P` | 按签名分别代表服务或依赖组合、事件契约、服务策略 |

方法签名省略模块前缀与实现体。`Context` 在 Rust 签名中表示实例身份。`Duration` 和 `Instant` 分别指 `std::time::Duration` 与 `std::time::Instant`。示例使用 `plugin_sdk::prelude::*` 以及调用方定义的契约类型与回调。

<a id="ctx-02"></a>

## 02　实例、配置与作用域

| 方法 | 可用阶段 | 用途 |
|---|---|---|
| [`ctx.instance_id`](#ctx.instance_id) | Setup · Call · Cleanup | 读取当前激活实例的标识 |
| [`ctx.plugin_instance`](#ctx.plugin_instance) | Setup · Call · Cleanup | 读取插件实例的标识 |
| [`ctx.component`](#ctx.component) | Call | 读取处理方组件名 |
| [`ctx.caller`](#ctx.caller) | Call | 查询直接调用方 |
| [`ctx.scope`](#ctx.scope) | Setup · Call | 读取作用域标识 |
| [`ctx.revision`](#ctx.revision) | Call | 读取装配修订号 |
| [`ctx.fiber`](#ctx.fiber) | Setup · Call · Cleanup | 获取当前插件的挂载句柄 |
| [`ctx.config_snapshot`](#ctx.config_snapshot) | Setup · Call · Cleanup | 读取指定类型的配置快照 |
| [`ctx.config`](#ctx.config) | Setup · Call · Cleanup | 读取当前配置。动态库启动时返回文本 |
| [`ctx.config_text`](#ctx.config_text) | Setup | 获取文本配置 |
| [`ctx.config_as`](#ctx.config_as) | Setup | 将 JSON 配置读成指定类型 |
| [`ctx.extend`](#ctx.extend) | Setup · Call | 附加类型化元数据 |
| [`ctx.meta`](#ctx.meta) | Setup · Call · Cleanup | 读取类型化元数据 |
| [`ctx.isolate`](#ctx.isolate) | Setup · Call | 隔离单项服务 |
| [`ctx.intercept`](#ctx.intercept) | Setup · Call | 附加服务策略 |
| [`ctx.resolve_intercept`](#ctx.resolve_intercept) | Call | 解析本次调用的策略 |

<a id="ctx.instance_id"></a>

### ctx.instance_id

~~~rust
// Setup · Call · Cleanup
pub fn instance_id(&self) -> &Context
~~~

取得本次激活的身份。复制身份不会获得新的访问资格。

**返回值**　当前激活实例的身份引用。

**示例**

~~~rust
let id = ctx.instance_id();
~~~

<a id="ctx.plugin_instance"></a>

### ctx.plugin_instance

~~~rust
// Setup · Call · Cleanup
pub fn plugin_instance(&self) -> &Context
~~~

读取插件实例。

**返回值**　与 `instance_id()` 相同的身份引用。

**示例**

~~~rust
let instance = ctx.plugin_instance();
~~~

<a id="ctx.component"></a>

### ctx.component

~~~rust
// Call
pub fn component(&self) -> &'static str
~~~

读取处理方组件名。识别上游调用方应使用 `caller`。

**返回值**　当前处理服务调用的组件标识。

**示例**

~~~rust
let provider = ctx.component();
~~~

<a id="ctx.caller"></a>

### ctx.caller

~~~rust
// Call
pub fn caller(&self) -> Option<&Context>
~~~

查询直接调用方。

**返回值**　直接调用方的身份引用。无调用方信息时为 `None`。

**示例**

~~~rust
let upstream = ctx.caller();
~~~

<a id="ctx.scope"></a>

### ctx.scope

~~~rust
// Setup
pub fn scope(&self) -> &str

// Call
pub fn scope(&self) -> Option<&str>
~~~

读取作用域标识。

**返回值**　`Setup` 返回所属作用域名称。`Call` 返回已提交调用视图的作用域，未提交时为 `None`。

**示例**

~~~rust
let scope = ctx.scope();
~~~

<a id="ctx.revision"></a>

### ctx.revision

~~~rust
// Call
pub fn revision(&self) -> Option<u64>
~~~

读取装配修订号。

**返回值**　已提交视图的装配修订号，准备或清理视图返回 `None`。

**示例**

~~~rust
let revision = ctx.revision();
~~~

<a id="ctx.fiber"></a>

### ctx.fiber

~~~rust
// Setup · Call · Cleanup
pub fn fiber(&self) -> Option<&Fiber>
~~~

读取局部挂载句柄。

**返回值**　局部登记的句柄引用。没有局部登记时返回 `None`。

**示例**

~~~rust
let local = ctx.fiber();
~~~

<a id="ctx.config_text"></a>

### ctx.config_text

`ctx.config_text() -> String` 在 `Setup` 中返回文本配置。动态库构建读取 profile 的 `config`，内置构建读取宿主传入的 `String`。未提供文本配置时返回空字符串。

<a id="ctx.config_as"></a>

### ctx.config_as

`let config = ctx.config_as::<Config>()?;` 将 JSON 配置读成实现了 `DeserializeOwned` 的类型。类型不匹配时返回错误。动态库的根插件读取 profile 配置，子插件读取本次挂载时解析出的配置。动态库的 `#[plugin]` 入口也可以把配置类型写在 `apply` 的第二个参数上。

内置 SDK 需要启用 `wire`。两种模式都能读取 `plugin_sdk::Value` 和 `String`。字符串 `"123"` 保持为字符串，数字 `123` 仍是数字，空字符串和 `null` 也能区分。没有 JSON 或文本配置时，默认读取空对象 `{}`。直接传入 Rust 结构体时，用 `ctx.config_snapshot::<C>()` 取得对应类型的值。

<a id="ctx.config_snapshot"></a>

### ctx.config_snapshot

两种构建模式均可调用 `ctx.config_snapshot::<C>()`。`Setup` 读取本次启动生效的配置，`Call` 在配置生效后读取相应值，`Cleanup` 按原挂载记录完成清理。配置不存在或类型不匹配时返回 `None`。动态库顶层 profile 使用文本，带类型的局部插件配置由 `PluginConfig<C>` 提供。

<a id="ctx.config"></a>

### ctx.config

下列签名适用于内置插件的三个阶段和动态库的调用、清理阶段。动态库在启动阶段使用 `ctx.config() -> &str` 读取原始配置。两种构建模式共用的插件源码可按配置来源选择 `config_as`、`config_text` 或 `config_snapshot`。

~~~rust
// Setup · Call · Cleanup
pub fn config<C: Send + Sync + 'static>(&self) -> Option<std::sync::Arc<C>>
~~~

读取生效配置。

**参数**

- `C` — 插件配置类型。

**返回值**　当前生效配置的共享引用。类型不匹配或不存在时返回 `None`。

**示例**

~~~rust
let config = ctx.config::<Settings>();
~~~

<a id="ctx.extend"></a>

### ctx.extend

~~~rust
// Setup
pub fn extend<T: Send + Sync + 'static>(&mut self, meta: T) -> Ctx<'_, Setup>

// Call
pub fn extend<T: Send + Sync + 'static>(&self, meta: T) -> Ctx<'_, Call>
~~~

附加类型化元数据。同一类型取最近一层。父视图保持不变。

**参数**

- `T` — 元数据类型。
- `meta` — 附加到派生上下文的元数据值。

**返回值**　包含附加元数据的派生上下文。

**示例**

~~~rust
let child = ctx.extend(TraceId(42));
~~~

<a id="ctx.meta"></a>

### ctx.meta

~~~rust
// Setup · Call · Cleanup
pub fn meta<T: 'static>(&self) -> Option<&T>
~~~

读取类型化元数据。

**参数**

- `T` — 元数据类型。

**返回值**　最近一层匹配类型的值的引用。未找到时返回 `None`。

**示例**

~~~rust
let trace = ctx.meta::<TraceId>();
~~~

<a id="ctx.isolate"></a>

### ctx.isolate

~~~rust
// Setup
pub fn isolate<S: Service>(&mut self, label: Option<ScopeLabel>) -> Ctx<'_, Setup>

// Call
pub fn isolate<S: Service>(&self, label: Option<ScopeLabel>) -> Ctx<'_, Call>
~~~

隔离单项服务。动态库在当前作用域使用宿主已批准的增量服务契约时，无需另写 `optional`。隔离视图不向父级回退查找该服务。内置 Rust 插件通过原有导入键选择隔离实现时，仍保留该导入的注入值和拦截配置。只有局部 `ctx.inject` 重新声明该服务时，才会遮蔽父级注入值。

**参数**

- `S` — 服务契约标记类型。
- `label` — `None` 创建新标签。`Some(label)` 在同一装配中共享指定标签。

**返回值**　只对指定服务生效的隔离上下文。

**示例**

~~~rust
let isolated = ctx.isolate::<MemoryService>(None);
~~~

<a id="ctx.intercept"></a>

### ctx.intercept

~~~rust
// Setup
pub fn intercept<P: ServicePolicy>(&mut self, value: P::Value) -> Ctx<'_, Setup>

// Call
pub fn intercept<P: ServicePolicy>(&self, value: P::Value) -> Ctx<'_, Call>
~~~

附加服务策略。配置按策略合并，不改变清单授权。

**参数**

- `P` — 实现 `ServicePolicy` 的策略类型。
- `value` — 本层的策略值，类型为 `P::Value`。

**返回值**　携带策略值的派生上下文。

**示例**

~~~rust
let child = ctx.intercept::<SearchPolicy>(limits);
~~~

<a id="ctx.resolve_intercept"></a>

### ctx.resolve_intercept

~~~rust
// Call
pub fn resolve_intercept<P: ServicePolicy>(&self) -> Result<P::Value, CallError>
~~~

解析本次调用的策略。内置插件通过 `Manifest::inject_with` 声明的非空注入值排在最前，随后按由外到内的顺序合并各层拦截配置。`false`、`0` 和空字符串都参与合并，`null` 只声明依赖。普通子插件继承注入值。子级 `ctx.inject` 再次声明同一服务时，父级的注入值被遮蔽，各层 `intercept` 仍然生效。

**参数**

- `P` — 实现 `ServicePolicy` 的策略类型。

**返回值**　`P::merge` 合并注入配置和各层策略后的值。

**错误**　`CallError` — 当前调用没有匹配的服务上下文。

**示例**

~~~rust
let limits = ctx.resolve_intercept::<SearchPolicy>()?;
~~~

<a id="ctx-03"></a>

## 03　服务与属性

必需的单服务依赖可在装配时预解析目标。每次调用仍校验服务绑定、就绪状态和权限。远端服务撤回时，将其声明为必需依赖的分支暂停。依赖恢复后重新装配，换绑后需重新获取句柄。

| 方法 | 可用阶段 | 用途 |
|---|---|---|
| [`ctx.get`](#ctx.get) | Setup · Call · Cleanup | 按名称或契约标记查询服务。清理时仅可凭契约标记查询已绑定服务 |
| [`ctx.get_named`](#ctx.get_named) | Setup · Call · Cleanup | 按指定名称获取服务客户端 |
| [`ctx.instances`](#ctx.instances) | Call | 查看获准的服务实例和负载 |
| [`ctx.watch_instances`](#ctx.watch_instances) | Call | 等待同一服务池的可见实例状态变化 |
| [`ctx.at`](#ctx.at) | Call | 取得面向指定实例的客户端 |
| [`ctx.principal`](#ctx.principal) | Call | 读取本次调用中仍然有效的业务身份 |
| [`ctx.with_principal`](#ctx.with_principal) | Call | 获授权的认证插件为此次请求签发身份 |
| [`ctx.affinity`](#ctx.affinity) | Call | 查询、申请、使用、交接或关闭某个键的实例归属 |
| [`ctx.binding`](#ctx.binding) | Call | 读取本跳受保护方法准入时核对的绑定 |
| [`ctx.get_group`](#ctx.get_group) | Setup · Call · Cleanup | 按顺序获取同一服务的多个客户端 |
| [`ctx.provide`](#ctx.provide) | Setup | 登记默认实现 |
| [`ctx.provide_named`](#ctx.provide_named) | Setup | 登记具名实现 |
| [`ctx.provide_factory`](#ctx.provide_factory) | Setup | 按副本构造服务 |
| [`ctx.mixin`](#ctx.mixin) | Setup | 为服务登记可撤销的方法别名 |
| [`ctx.reserve_service`](#ctx.reserve_service) | Setup | 为后续注册服务预留位置 |
| [`ctx.provide_with_handle`](#ctx.provide_with_handle) | Setup | 注册默认服务并获取控制句柄 |
| [`ctx.provide_named_with_handle`](#ctx.provide_named_with_handle) | Setup | 注册具名服务并获取控制句柄 |
| [`ctx.provide_checked`](#ctx.provide_checked) | Setup | 注册服务并单独控制其就绪状态 |
| [`ctx.set`](#ctx.set) | Setup · Call | 替换默认实现 |
| [`ctx.set_named`](#ctx.set_named) | Setup · Call | 替换指定名称的实现 |
| [`ctx.accessor`](#ctx.accessor) | Setup | 登记计算属性 |
| [`ctx.accessor_with_handle`](#ctx.accessor_with_handle) | Setup | 登记可单独撤回的属性 |

<a id="ctx.get"></a>

### ctx.get

导入 `use plugin_sdk::prelude::*;` 即可使用 `ctx.get`。如果只按需导入类型，请同时写 `use plugin_sdk::Get;`。SDK 根据传入的契约标记或字符串选择对应的客户端。插件无需实现 `Get`。查询不占用执行名额，实际调用仍检查权限和服务状态。返回的客户端只在本次调用内有效。

| 写法 | 返回值 | 使用条件 |
|---|---|---|
| `ctx.get("memory")?` | `Option<DynamicService<'_>>` | 启动阶段仅查已装配的绑定。调用阶段可按授权发现新服务。动态库自动生成编解码器，内置模式需启用 `wire` 并为已声明的服务生成 `wire` 契约。 |
| `ctx.get(MemoryService)?` | `Option<MemoryClient<'_>>` | 传入服务宏生成的契约标记。两种模式均支持启动、调用和清理。清理时只访问原实例已经绑定的依赖。 |

**清理时访问依赖。** `defer_async` 可以使用 `ctx.get(MemoryService)?` 查询已绑定的服务并等待其异步方法。`get_named` 和 `get_group` 分别沿用原来的名称和成员顺序。清理时不能通过字符串发现新服务。动态库在初始化完成前回滚时尚未移交依赖，此时应允许服务不可用，并完成本地清理。

**已知接口**　动态库通过 `ctx.get(MemoryService)?` 查询当前可用的服务。对[当前作用域内可见的增量服务](developer.html#handbook-runtime--按需查询服务)，无需另写 `optional(MemoryService)`。缺失或不可见时返回 `None`。若整个插件都依赖此服务，声明 `inject(MemoryService)` 后直接调用 `ctx.memory().search(query).await?`。

**隔离后挂载**　动态库在 `apply` 中登记私有实现后，当前启动视图还看不到它。在同一隔离视图上通过 `inject` 挂载的子插件启动时，`child.get(MemoryService)?` 和 `child.get("memory")?` 都能读取该私有绑定。若在子插件内再次隔离到一个新标签，查询返回 `None`，不会回退到上层服务。内置模式在登记私有实现后可立即通过同一隔离视图访问，见[隔离同名服务](quickstart.md#3-隔离同名服务)。

**按名称查询**　先查调用方声明的默认依赖。可选依赖缺失或被隔离时返回 `None`，不会回退到其他实现。若同一个键对应多个主版本，需传入契约标记。具名实现和组分别使用 `ctx.get_named` 和 `ctx.get_group`。动态库默认可查询作用域内可见的增量服务。宿主可用 `discover` 限定范围，空数组关闭发现。

~~~rust
let Some(memory) = ctx.get("memory")? else {
    return Ok(None);
};
let result = memory.call("search", plugin_sdk::Value::from("project")).await?;
Ok(Some(result))
~~~

方法名使用契约公开名称。参数为 JSON 值，无参数用 `null`，多个参数按顺序放入数组。需要读取版本和方法时可调用 `memory.describe().await?`。完整示例见[已运行的插件如何调用新服务](developer.html#handbook-runtime--已运行的插件如何调用新服务)。

<a id="ctx.get_named"></a>

### ctx.get_named

~~~rust
// Setup · Call · Cleanup
pub fn get_named<S: ClientService>(
    &self,
    name: &'static str,
) -> Result<Option<S::Client<'_>>, CallError>
~~~

精确解析具名实现。未匹配指定名称时不回退到默认绑定。

**参数**

- `S` — 服务契约标记类型。
- `name` — 静态实现名称，须与声明匹配。

**返回值**　指定名称的可选客户端。无匹配绑定时返回 `Ok(None)`。

**错误**　`CallError` — 缺少查询权限、服务接口不匹配或当前视图失效。

**示例**

~~~rust
let cache = ctx.get_named::<MemoryService>("cache")?;
~~~

<a id="ctx.instances"></a>

### ctx.instances

~~~rust
// Call · wire · use plugin_sdk::RoutingExt;
fn instances(&self, pool: &'static str) -> impl Future<Output = Result<Snapshot>> + Send
~~~

通过具名的 `plugin_sdk::routing::DiscoveryService` 查看当前获准的服务实例。常驻 Rust 插件通过 `plugin_sdk::prelude::*` 引入 `RoutingExt`，动态库插件可直接调用 `instances`、`watch_instances` 和 `at`。宿主确定池名、命名空间、允许的调用者和方法。插件可以决定如何选取实例。

**参数**　`pool` 是声明的具名服务池。不要从请求正文读取池名。

**返回值**　`Snapshot` 的 `candidates` 列出观察到的实例，`accepting()` 过滤排空中的实例。`unconfirmed` 保留已连接、尚未完成探测的端点计数。`observation.coverage` 分别记录还在建立连接或确认首份目录的 `connecting`、发送后没有得到有效答复的 `unanswered`，以及在本轮预算内未完成当前授权采样的 `deferred`。只有 `complete()` 为真时，空候选才表示本次获准采样确认没有实例。任何快照的负载数据都不预留执行名额。

**示例**

~~~rust
let view = ctx.instances("workers").await?;
let target = view.accepting().min_by_key(|c| c.running.saturating_add(c.queued));
~~~

<a id="ctx.watch_instances"></a>

### ctx.watch_instances

~~~rust
// Call · wire · use plugin_sdk::RoutingExt;
fn watch_instances(&self, pool: &'static str, previous: Snapshot)
    -> impl Future<Output = Result<Snapshot>> + Send
~~~

等待同一服务池的实例增减、排空或探测确认状态变化。发现插件可用统一的 ctx 事件总线通知本机 Bridge 更新节点清单。业务插件等待的是本次授权范围内的服务快照变化，无需订阅原始节点事件。每次返回一份完整视图。连续变化可能合并，单纯的负载变化不唤醒等待者。重新读取负载时使用 [ctx.instances](#ctx.instances)。

**参数**　`previous` 是之前观察到的完整快照。游标由 `observation` 中的不透明来源和 `revision` 组成，只适用于同一个服务池、发现代理和激活。在新入口、本池重新装配或旧游标落后时，首次读取立即返回最新完整快照，并设置 `observation.resynced`，即使成员看起来相同。监视时使用返回的快照继续等待。没有 `observation` 的旧格式快照仍按成员变化等待。跨节点比较业务实例时使用实例 ID。

**错误**　撤权、取消或超时会结束等待。丢弃等待中的 Future 会撤销本次调用。

**示例**

~~~rust
let budget = ctx.with_timeout(std::time::Duration::from_secs(3));
let mut view = budget.instances("workers").await?;
while view.accepting().next().is_none() {
    view = budget.watch_instances("workers", view).await?;
}
~~~

<a id="ctx.at"></a>

### ctx.at

~~~rust
// Call · wire · use plugin_sdk::RoutingExt;
fn at<S: Contract>(&self, pool: &'static str, instance: &InstanceId)
    -> Result<S::Client<'_>>
~~~

使用异步 `wire` 服务的类型化客户端，显式调用指定实例。`S` 是服务契约标记。服务和发现依赖必须声明同一名字，并由同一代理提供。每次调用独立核对授权，实例 ID 本身不授予访问权。

**错误**　地址不匹配、实例已更换、排空或撤权时拒绝调用。远端执行结果无法确认时返回 `OutcomeUnknown`。宿主不会自动改选或重发。

**示例**

~~~rust
let view = ctx.instances("workers").await?;
let target = view.accepting().next().ok_or("暂时没有可用的实例")?;
let client = ctx.at::<EchoService>("workers", &target.instance)?;
let result = client.echo("hello".into()).await?;
~~~

<a id="ctx.principal"></a>

### ctx.principal

~~~rust
// Call
fn principal(&self) -> Option<&Principal>
~~~

返回调用中经过认证且仍有效的业务身份，包括签发域、主体标识、隔离域和到期时间。没有有效身份时返回 `None`。它与插件挂载身份 [ctx.instance_id](#ctx.instance_id) 分开。业务插件仍须检查主体对目标对象和操作的权限。

<a id="ctx.with_principal"></a>

### ctx.with_principal

~~~rust
// Call · 常驻
fn with_principal(&self, grant: &kernel::InvocationGrant<Principal>,
                  value: Principal) -> Result<Self>
// Call · 动态库
fn with_principal(&self, value: Principal) -> Result<Ctx<'_, Call>>
~~~

认证插件先按产品规则校验外部凭据，再派生仅用于该次请求的上下文。常驻插件提交宿主发放的授权，动态库插件的签发域由宿主按 Profile 授予。缺少授权或身份过期时返回错误。不能用请求参数代替签发授权。普通下游调用、事件和后台任务不会自动逐跳转交身份。

<a id="ctx.affinity"></a>

### ctx.affinity

~~~rust
// Call
fn affinity<S: Contract>(&self, pool: &'static str, key: &str)
    -> Result<Affinity<'_, S>>
~~~

为当前身份的隔离域、具名服务池和业务键创建调用视图。键为 1 到 256 字节的字符串，不含控制字符。插件决定何时创建归属和推荐哪个实例。插件通过 `lookup().await?` 查询已有归属，首次创建时调用 `bind_if_absent(&instance).await?`，并以返回的绑定为准。`release(&binding).await?` 比较完整绑定后关闭后续准入。目录失联或原实例离线时，底座不会自动改投其他实例。

**示例**　任何获准的入口都可以用同一个业务键续接请求。只续接已存在的文档时，无须先枚举实例。

~~~rust
let route = ctx.affinity::<DocumentService>("docs", document_id)?;
let binding = route.lookup().await?.ok_or("文档尚未绑定")?;
route.bound(&binding)?.edit(patch).await?;
~~~

同一个视图也能处理计划内交接。`route.state().await?` 返回 `BindingState`。`Vacant` 表示尚未分配，`Active(b)` 可用，`Draining(b)` 正在等待原绑定的调用结束，`Ready(b)` 可以交接，`Closed` 表示终态。`lookup` 在交接期间返回 `InTransition`，只有 `Vacant` 才返回 `None`。

在已授权的服务池中，`route.prepare_handoff(&old).await?` 冻结原绑定，等原实例确认相关调用结束。应用完成状态恢复准备并在实际存储端阻止旧代次写入后，调用 `route.commit_handoff(&old, &destination).await?` 获得新绑定。目标由插件选择。确认结果丢失时用 `state` 查证。`release` 用于关闭对象，关闭后不能再交接。详见[计划内交接](distributed-routing.md#计划内交接)。

<a id="ctx.binding"></a>

### ctx.binding

~~~rust
// Call
fn binding(&self) -> Option<&Binding>
~~~

受保护的方法在执行端读取本跳准入时核对的键、实例和绑定代次。普通调用返回 `None`。这份记录只描述当前调用。下一跳使用亲和调用时需要重新核对归属。详见[调用身份和强绑定](distributed-routing.md#调用身份和强绑定)。

<a id="ctx.get_group"></a>

### ctx.get_group

~~~rust
// Setup · Call · Cleanup
pub fn get_group<S: ClientService>(
    &self,
    name: &'static str,
) -> Result<Vec<S::Client<'_>>, CallError>
~~~

取得有序客户端组。调用每个成员的方法时单独检查权限和执行额度。

**参数**

- `S` — 服务契约标记类型。
- `name` — `uses_group` 声明的服务组名称。

**返回值**　按宿主装配顺序排列的客户端向量。

**错误**　`CallError` — 缺少查询权限、服务接口不匹配或当前视图失效。

**示例**

~~~rust
let sources = ctx.get_group::<MemoryService>("sources")?;
~~~

<a id="ctx.provide"></a>

### ctx.provide

~~~rust
// Setup
pub fn provide<S: Service>(&mut self, value: impl Into<Box<S::Api>>) -> StartResult
~~~

登记默认实现。服务声明、实例与实现须匹配。登记失败时向上传递错误。

**参数**

- `S` — 服务契约标记类型。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。

**返回值**　成功时返回 `Ok(())`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
ctx.provide::<MemoryService>(Store)?;
~~~

<a id="ctx.provide_named"></a>

### ctx.provide_named

~~~rust
// Setup
pub fn provide_named<S: Service>(
    &mut self,
    name: &'static str,
    value: impl Into<Box<S::Api>>,
) -> StartResult
~~~

登记具名实现。名称须与 `Manifest::provide_named` 声明一致。

**参数**

- `S` — 服务契约标记类型。
- `name` — 静态实现名称，须与声明匹配。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。

**返回值**　成功时返回 `Ok(())`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
ctx.provide_named::<MemoryService>("cache", Store)?;
~~~

<a id="ctx.provide_factory"></a>

### ctx.provide_factory

~~~rust
// Setup
pub fn provide_factory<S: Service>(
    &mut self,
    name: Option<&'static str>,
    factory: impl Fn(usize) -> Result<Box<S::Api>> + Send + Sync + 'static,
) -> StartResult
~~~

按副本构造服务。动态库的工厂返回 `Result<S::Implementation>`，两种模式均可写成 `|index| Ok(Replica(index).into())`。同一插件各副本的编号由底座分配。

**参数**

- `S` — 服务契约标记类型。
- `name` — 实现名称。`None` 指定默认绑定。
- `factory` — 接收副本编号并创建独立服务对象的工厂。

**返回值**　成功时返回 `Ok(())`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
ctx.provide_factory::<MemoryService>(None, make_store)?;
~~~

<a id="ctx.mixin"></a>

### ctx.mixin

`ctx.mixin::<S>(implementation, names)?` 在当前作用域提供服务，并启用契约中以 `#[method(scoped_mixin = "short")]` 声明的别名。使用该方法时，无需再次对同一服务调用 `provide`。名称列表不能为空，不能包含重复或未声明的别名。

~~~rust
let aliases = ctx.mixin::<FormatterService>(Store, &["short"])?;
~~~

调用方按原依赖和权限使用 `ctx.short().await?`。执行 `aliases.dispose()` 后，原服务仍可调用。此操作不会引入新的服务授权。

<a id="ctx.reserve_service"></a>

### ctx.reserve_service

~~~rust
// Setup
pub fn reserve_service<S: Service>(&mut self) -> Result<Provision<S>>
~~~

预留服务登记。预留期间依赖该服务的局部功能可能等待。撤销后句柄不能复用。

**参数**

- `S` — 服务契约标记类型。

**返回值**　未发布服务值的 `Provision<S>`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
let slot = ctx.reserve_service::<MemoryService>()?;
~~~

<a id="ctx.provide_with_handle"></a>

### ctx.provide_with_handle

~~~rust
// Setup
pub fn provide_with_handle<S: Service>(
    &mut self,
    value: impl Into<Box<S::Api>>,
) -> Result<Provision<S>>
~~~

登记并取得控制句柄。清空服务值用 `unset`，永久撤销用 `dispose`。

**参数**

- `S` — 服务契约标记类型。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。

**返回值**　控制该登记的 `Provision<S>`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
let slot = ctx.provide_with_handle::<MemoryService>(Store)?;
~~~

<a id="ctx.provide_named_with_handle"></a>

### ctx.provide_named_with_handle

~~~rust
// Setup
pub fn provide_named_with_handle<S: Service>(
    &mut self,
    name: &'static str,
    value: impl Into<Box<S::Api>>,
) -> Result<Provision<S>>
~~~

取得具名服务控制句柄。句柄仅控制该项登记。名称或声明不匹配时登记失败。

**参数**

- `S` — 服务契约标记类型。
- `name` — 静态实现名称，须与声明匹配。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。

**返回值**　控制该登记的 `Provision<S>`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
let slot = ctx.provide_named_with_handle::<MemoryService>("cache", Store)?;
~~~

<a id="ctx.provide_checked"></a>

### ctx.provide_checked

~~~rust
// Setup
pub fn provide_checked<S: Service>(
    &mut self,
    value: impl Into<Box<S::Api>>,
    check: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<Provision<S>>
~~~

分开控制登记与就绪。就绪检查返回 false 时仍可查询登记值。`notify().await` 触发重新检查。

**参数**

- `S` — 服务契约标记类型。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。
- `check` — 就绪判定函数，返回布尔值。

**返回值**　控制该登记的 `Provision<S>`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
let slot = ctx.provide_checked::<MemoryService>(Store, is_ready)?;
~~~

<a id="ctx.set"></a>

### ctx.set

~~~rust
// Setup
pub fn set<S: Service>(&mut self, value: impl Into<Box<S::Api>>) -> StartResult

// Call
pub fn set<S: Service>(&self, value: impl Into<Box<S::Api>>) -> StartResult
~~~

替换默认实现。只允许同一实例、同一局部登记更新。未登记、过期视图或副本工厂均可导致失败。

**参数**

- `S` — 服务契约标记类型。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。

**返回值**　成功时返回 `Ok(())`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
ctx.set::<MemoryService>(Store)?;
~~~

<a id="ctx.set_named"></a>

### ctx.set_named

~~~rust
// Setup
pub fn set_named<S: Service>(
    &mut self,
    name: &'static str,
    value: impl Into<Box<S::Api>>,
) -> StartResult

// Call
pub fn set_named<S: Service>(
    &self,
    name: &'static str,
    value: impl Into<Box<S::Api>>,
) -> StartResult
~~~

替换指定名称的实现。遵守 `set` 的所有权限制，不自动新建或更新其他名称。

**参数**

- `S` — 服务契约标记类型。
- `name` — 静态实现名称，须与声明匹配。
- `value` — 服务实现，须能转换为 `Box<S::Api>`。

**返回值**　成功时返回 `Ok(())`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
ctx.set_named::<MemoryService>("cache", Store)?;
~~~

<a id="ctx.accessor"></a>

### ctx.accessor

~~~rust
// Setup
pub fn accessor<S: Property>(&mut self, property: Accessor<S::Value>) -> Result<()>
~~~

登记计算属性。声明的 `writable` 与实际 setter 必须一致，否则登记失败。

**参数**

- `S` — 由 `#[accessor]` 生成的属性标记。
- `property` — 属性的 getter 和可选 setter。

**返回值**　成功时返回 `Ok(())`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
ctx.accessor::<Greeting>(Accessor::new(get_greeting))?;
~~~

<a id="ctx.accessor_with_handle"></a>

### ctx.accessor_with_handle

~~~rust
// Setup
pub fn accessor_with_handle<S: Property>(
    &mut self,
    property: Accessor<S::Value>,
) -> Result<Provision<S>>
~~~

登记可单独撤回的属性。

**参数**

- `S` — 由 `#[accessor]` 生成的属性标记。
- `property` — 属性的 getter 和可选 setter。

**返回值**　控制该登记的 `Provision<S>`。

**错误**　`ComponentError` — 登记或更新不符合服务声明、所有权或契约约束。

**示例**

~~~rust
let prop = ctx.accessor_with_handle::<Greeting>(property)?;
~~~

<a id="ctx-04"></a>

## 04　局部挂载与依赖注入

| 方法 | 可用阶段 | 用途 |
|---|---|---|
| [`ctx.registry`](#ctx.registry) | Setup · Call | 查看已登记的直属子插件 |
| [`ctx.child`](#ctx.child) | Setup | 获取子插件的独立挂载位置 |
| [`ctx.plugin`](#ctx.plugin) | Setup · Call | 挂载同步局部插件 |
| [`ctx.plugin_configured`](#ctx.plugin_configured) | Setup · Call | 挂载带配置的同步局部插件 |
| [`ctx.plugin_async`](#ctx.plugin_async) | Setup · Call | 挂载异步局部插件 |
| [`ctx.plugin_configured_async`](#ctx.plugin_configured_async) | Setup · Call | 挂载带配置的异步局部插件 |
| [`ctx.inject`](#ctx.inject) | Setup · Call | 按依赖启停同步局部插件 |
| [`ctx.inject_configured`](#ctx.inject_configured) | Setup · Call | 按依赖启停带配置的同步局部插件 |
| [`ctx.inject_async`](#ctx.inject_async) | Setup · Call | 按依赖启停异步局部插件 |
| [`ctx.inject_configured_async`](#ctx.inject_configured_async) | Setup · Call | 按依赖启停带配置的异步局部插件 |

`Manifest::inject` 声明组件的必需依赖。`ctx.inject` 控制局部挂载的启停。局部挂载继承父级权限和并发预算。方法名的 `_async` 后缀限定启动回调的类型。`Call` 阶段的挂载操作本身均需等待。

<a id="ctx.registry"></a>

### ctx.registry

~~~rust
// Setup
pub fn registry(&self) -> Registry

// Call
pub fn registry(&self) -> Registry
~~~

读取直接子登记快照。新登记需要重新读取。已撤销项被过滤，删除未找到的项返回 `Ok(false)`。

**返回值**　当前登记的直接子登记快照。

**示例**

~~~rust
let count = ctx.registry().size();
~~~

<a id="ctx.child"></a>

### ctx.child

~~~rust
// Setup
pub fn child(&self, id: impl Into<std::borrow::Cow<'static, str>>) -> ChildSlot
~~~

取得独立子插件位置。取句柄本身不执行挂载。调用 `slot.mount(ctx).await?` 或 `slot.unmount(ctx).await?` 时校验创建实例、调用上下文与宿主授权。内置构建返回 `TargetReport`，动态库返回 `ChildReport`，两者均包含 `revision`、`stale_parent` 和 `waiting_for_capacity`。

**参数**

- `id` — 宿主授权的子插件标识。

**返回值**　绑定到当前实例及子插件标识的 `ChildSlot`。

**示例**

~~~rust
let slot = ctx.child("indexer");
~~~

<a id="ctx.plugin"></a>

### ctx.plugin

~~~rust
// Setup
pub fn plugin(
    &mut self,
    apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn plugin(
    &self,
    apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber>
~~~

挂载同步局部插件。父级退出时一并清理。运行期只能从有效的已提交调用挂载。

**参数**

- `apply` — 同步启动函数，接收可变启动上下文并返回 `StartResult`。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.plugin(apply)?;
// Call
let f = ctx.plugin(apply).await?;
~~~

<a id="ctx.plugin_configured"></a>

### ctx.plugin_configured

~~~rust
// Setup
pub fn plugin_configured<C: Send + Sync + 'static>(
    &mut self,
    config: PluginConfig<C>,
    apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn plugin_configured<C: Send + Sync + 'static>(
    &self,
    config: PluginConfig<C>,
    apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber>
~~~

挂载带配置的同步局部插件。

**参数**

- `C` — 插件配置类型。
- `config` — 局部插件的配置与更新策略。
- `apply` — 同步启动函数，接收可变启动上下文并返回 `StartResult`。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.plugin_configured(config, apply)?;
// Call
let f = ctx.plugin_configured(config, apply).await?;
~~~

<a id="ctx.plugin_async"></a>

### ctx.plugin_async

~~~rust
// Setup
pub fn plugin_async(
    &mut self,
    apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn plugin_async(
    &self,
    apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
) -> Result<Fiber>
~~~

挂载异步局部插件。

**参数**

- `apply` — 异步启动函数，接收按值传入的上下文并返回装箱 Future。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.plugin_async(async_apply)?;
// Call
let f = ctx.plugin_async(async_apply).await?;
~~~

<a id="ctx.plugin_configured_async"></a>

### ctx.plugin_configured_async

~~~rust
// Setup
pub fn plugin_configured_async<C: Send + Sync + 'static>(
    &mut self,
    config: PluginConfig<C>,
    apply: impl for<'a> Fn(
        Ctx<'a, Setup>,
        std::sync::Arc<C>,
    ) -> ServiceFuture<'a, StartResult>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn plugin_configured_async<C: Send + Sync + 'static>(
    &self,
    config: PluginConfig<C>,
    apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber>
~~~

挂载带配置的异步局部插件。

**参数**

- `C` — 插件配置类型。
- `config` — 局部插件的配置与更新策略。
- `apply` — 异步启动函数，接收按值传入的上下文并返回装箱 Future。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.plugin_configured_async(config, async_apply)?;
// Call
let f = ctx.plugin_configured_async(config, async_apply).await?;
~~~

<a id="ctx.inject"></a>

### ctx.inject

~~~rust
// Setup
pub fn inject<S: Dependencies>(
    &mut self,
    apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn inject<S: Dependencies>(
    &self,
    apply: impl Fn(&mut Ctx<'_, Setup>) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber>
~~~

按依赖启停同步局部插件。动态库使用与 `ctx.get` 相同的已批准增量契约，直接挂载即可。提供方撤下时撤销局部功能，恢复后重新挂载。`ctx.inject::<()>(apply)` 对应 Cordis 的 `ctx.inject([], apply)`，无需等待服务。单个服务可以写成 `MemoryService` 或 `(MemoryService,)`。

**参数**

- `S` — 单个依赖契约或最多 8 个契约组成的元组。空元组表示无依赖。
- `apply` — 同步启动函数，接收可变启动上下文并返回 `StartResult`。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.inject::<MemoryService>(apply)?;
// Call
let f = ctx.inject::<MemoryService>(apply).await?;
~~~

<a id="ctx.inject_configured"></a>

### ctx.inject_configured

~~~rust
// Setup
pub fn inject_configured<S: Dependencies, C: Send + Sync + 'static>(
    &mut self,
    config: PluginConfig<C>,
    apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn inject_configured<S: Dependencies, C: Send + Sync + 'static>(
    &self,
    config: PluginConfig<C>,
    apply: impl Fn(&mut Ctx<'_, Setup>, &C) -> StartResult + Send + Sync + 'static,
) -> Result<Fiber>
~~~

按依赖启停带配置的同步局部插件。

**参数**

- `S` — 单个依赖契约或最多 8 个契约组成的元组。空元组表示无依赖。
- `C` — 插件配置类型。
- `config` — 局部插件的配置与更新策略。
- `apply` — 同步启动函数，接收可变启动上下文并返回 `StartResult`。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.inject_configured::<MemoryService, _>(config, apply)?;
// Call
let f = ctx.inject_configured::<MemoryService, _>(config, apply).await?;
~~~

<a id="ctx.inject_async"></a>

### ctx.inject_async

~~~rust
// Setup
pub fn inject_async<S: Dependencies>(
    &mut self,
    apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn inject_async<S: Dependencies>(
    &self,
    apply: impl for<'a> Fn(Ctx<'a, Setup>) -> ServiceFuture<'a, StartResult> + Send + Sync + 'static,
) -> Result<Fiber>
~~~

按依赖启停异步局部插件。

**参数**

- `S` — 单个依赖契约或最多 8 个契约组成的元组。空元组表示无依赖。
- `apply` — 异步启动函数，接收按值传入的上下文并返回装箱 Future。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.inject_async::<MemoryService>(async_apply)?;
// Call
let f = ctx.inject_async::<MemoryService>(async_apply).await?;
~~~

<a id="ctx.inject_configured_async"></a>

### ctx.inject_configured_async

~~~rust
// Setup
pub fn inject_configured_async<S: Dependencies, C: Send + Sync + 'static>(
    &mut self,
    config: PluginConfig<C>,
    apply: impl for<'a> Fn(
        Ctx<'a, Setup>,
        std::sync::Arc<C>,
    ) -> ServiceFuture<'a, StartResult>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber, CallError>

// Call
pub async fn inject_configured_async<S: Dependencies, C: Send + Sync + 'static>(
    &self,
    config: PluginConfig<C>,
    apply: impl for<'a> Fn(Ctx<'a, Setup>, Arc<C>) -> ServiceFuture<'a, StartResult>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber>
~~~

按依赖启停带配置的异步局部插件。

**参数**

- `S` — 单个依赖契约或最多 8 个契约组成的元组。空元组表示无依赖。
- `C` — 插件配置类型。
- `config` — 局部插件的配置与更新策略。
- `apply` — 异步启动函数，接收按值传入的上下文并返回装箱 Future。

**返回值**　局部登记的 `Fiber`。依赖未就绪时状态可为 `Pending`。

**错误**　`Setup` 登记失败返回 `CallError`。`Call` 挂载失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let f = ctx.inject_configured_async::<MemoryService, _>(config, async_apply)?;
// Call
let f = ctx.inject_configured_async::<MemoryService, _>(config, async_apply).await?;
~~~

<a id="ctx-05"></a>

## 05　事件与 Hook

**跨节点派发**　Rust 事件契约通过 `#[event(..., wire)]` 提供编解码信息，沿用 `emits` 和 `observes` 声明。宿主按主题、契约版本和派发模式匹配双方授权。远端 `emit` 返回只确认本地发送环节。各语言的同步调用条件和 `next` 约束见[节点事件接口](sdk.md#sdk-12)。

| 方法 | 可用阶段 | 用途 |
|---|---|---|
| [`ctx.on`](#ctx.on) | Setup · Call | 登记持续监听器 |
| [`ctx.once`](#ctx.once) | Setup · Call | 登记单次监听器 |
| [`ctx.on_with_options`](#ctx.on_with_options) | Setup · Call | 指定监听顺序与次数 |
| [`ctx.on_with_ctx`](#ctx.on_with_ctx) | Setup · Call | 向回调传入监听方上下文 |
| [`ctx.once_with_ctx`](#ctx.once_with_ctx) | Setup · Call | 在单次回调中使用上下文 |
| [`ctx.on_with_ctx_options`](#ctx.on_with_ctx_options) | Setup · Call | 指定带上下文的监听选项 |
| [`ctx.on_global`](#ctx.on_global) | Setup · Call | 登记全局监听器 |
| [`ctx.emit`](#ctx.emit) | Call | 同步派发通知 |
| [`ctx.bail`](#ctx.bail) | Call | 依次调用监听器，遇到首个有效决定即返回 |
| [`ctx.serial`](#ctx.serial) | Call | 依次等待异步监听器，遇到首个有效决定即返回 |
| [`ctx.parallel`](#ctx.parallel) | Call | 并发执行并等待所有监听器完成 |
| [`ctx.waterfall`](#ctx.waterfall) | Call | 按顺序执行同步 Hook，支持调用下一步 |
| [`ctx.waterfall_async`](#ctx.waterfall_async) | Call | 按顺序执行异步 Hook，支持调用下一步 |
| [`ctx.publish`](#ctx.publish) | Call | 发布通知并返回消息序号 |
| [`ctx.subscribe`](#ctx.subscribe) | Call | 订阅指定主题的消息 |
| [`ctx.with_receiver`](#ctx.with_receiver) | Call | 携带接收对象 |
| [`ctx.receiver`](#ctx.receiver) | Call | 读取接收对象 |
| [`ctx.receiver_ref`](#ctx.receiver_ref) | Call | 借用尚未确定类型的接收对象 |
| [`ctx.filter`](#ctx.filter) | Call | 筛选事件监听方 |
| [`ctx.events`](#ctx.events) | Call | 查看可接收事件的监听器 |

`Manifest::emits` 声明发布权限，`Manifest::observes` 声明监听权限。契约确定事件派发模式。

| 契约 dispatch | 输入 | 监听器返回 | 派发结果 |
|---|---|---|---|
| `emit` | Payload | `StartResult` | 同步通知 |
| `bail` | Payload | `Result<Option<Value>>` | 首个有效决定 |
| `serial` | Payload | `ServiceFuture<'a, Result<Option<Value>>>` | 逐个等待，首个有效决定 |
| `parallel` | Payload | `ServiceFuture<'a, StartResult>` | 等待所有监听器结束 |
| `waterfall` | Step | `Result<Value>` | 包裹终结函数 |
| `waterfall` 加 `asynchronous = true` | AsyncStep | `ServiceFuture<'a, Result<Value>>` | 异步包裹终结函数 |

<a id="ctx.on"></a>

### ctx.on

~~~rust
// Setup
pub fn on<E: Event>(
    &mut self,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Registration

// Call
pub async fn on<E: Event>(
    &self,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Result<Fiber>
~~~

登记持续监听器。动态库 `#[plugin]` 中可直接写 `ctx.on::<E>(|ctx, input| …)?` 读取监听方身份，详见[动态库常用写法](developer.html#dylib-api--常用写法)。内置构建或宏外代码需要同时接收上下文和输入时使用 `on_with_ctx`。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `handler` — 事件处理器，输入和输出由 `E` 约束。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.on::<Changed>(|_| Ok(()))?;
// Call
let sub = ctx.on::<Changed>(|_| Ok(())).await?;
~~~

<a id="ctx.once"></a>

### ctx.once

~~~rust
// Setup
pub fn once<E: Event>(
    &mut self,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Registration

// Call
pub async fn once<E: Event>(
    &self,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Result<Fiber>
~~~

登记单次监听器。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `handler` — 事件处理器，输入和输出由 `E` 约束。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.once::<Changed>(|_| Ok(()))?;
// Call
let sub = ctx.once::<Changed>(|_| Ok(())).await?;
~~~

<a id="ctx.on_with_options"></a>

### ctx.on_with_options

~~~rust
// Setup
pub fn on_with_options<E: Event>(
    &mut self,
    options: impl Into<EventOptions>,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Registration

// Call
pub async fn on_with_options<E: Event>(
    &self,
    options: impl Into<EventOptions>,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Result<Fiber>
~~~

指定监听顺序、次数和筛选范围。两种阶段都支持布尔简写，`true` 表示前置，`false` 表示追加。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `options` — 可传入 `bool`、`ListenerOptions` 或 `EventOptions`。
- `handler` — 事件处理器，输入和输出由 `E` 约束。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.on_with_options::<Changed>(true, handler)?;
// Call
let sub = ctx.on_with_options::<Changed>(ListenerOptions::default(), handler).await?;
~~~

<a id="ctx.on_with_ctx"></a>

### ctx.on_with_ctx

~~~rust
// Setup
pub fn on_with_ctx<E: Event>(
    &mut self,
    handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
    + Send
    + Sync
    + 'static,
) -> Registration

// Call
pub async fn on_with_ctx<E: Event>(
    &self,
    handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber>
~~~

向回调传入监听方上下文。服务访问遵循监听方自己的权限和隔离标签。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `handler` — 接收监听方调用上下文和契约输入的处理器。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.on_with_ctx::<Changed>(|c, _| { c.logger().info("changed"); Ok(()) })?;
// Call
let sub = ctx.on_with_ctx::<Changed>(|c, _| { c.logger().info("changed"); Ok(()) }).await?;
~~~

<a id="ctx.once_with_ctx"></a>

### ctx.once_with_ctx

~~~rust
// Setup
pub fn once_with_ctx<E: Event>(
    &mut self,
    handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
    + Send
    + Sync
    + 'static,
) -> Registration

// Call
pub async fn once_with_ctx<E: Event>(
    &self,
    handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber>
~~~

在单次回调中使用上下文。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `handler` — 接收监听方调用上下文和契约输入的处理器。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.once_with_ctx::<Changed>(handler)?;
// Call
let sub = ctx.once_with_ctx::<Changed>(handler).await?;
~~~

<a id="ctx.on_with_ctx_options"></a>

### ctx.on_with_ctx_options

~~~rust
// Setup
pub fn on_with_ctx_options<E: Event>(
    &mut self,
    options: impl Into<EventOptions>,
    handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
    + Send
    + Sync
    + 'static,
) -> Registration

// Call
pub async fn on_with_ctx_options<E: Event>(
    &self,
    options: impl Into<EventOptions>,
    handler: impl for<'a> Fn(&'a Ctx<'a, Call>, &'a Input<'a, E>) -> Output<'a, E>
    + Send
    + Sync
    + 'static,
) -> Result<Fiber>
~~~

指定带上下文的监听选项。全局选项只改变筛选，不增加访问权或执行额度。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `options` — 可传入布尔值指定是否前置，或用 `ListenerOptions`、`EventOptions` 控制执行次数、顺序及适用范围。
- `handler` — 接收监听方调用上下文和契约输入的处理器。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.on_with_ctx_options::<Changed>(options, handler)?;
// Call
let sub = ctx.on_with_ctx_options::<Changed>(options, handler).await?;
~~~

<a id="ctx.on_global"></a>

### ctx.on_global

~~~rust
// Setup
pub fn on_global<E: Event>(
    &mut self,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Registration

// Call
pub async fn on_global<E: Event>(
    &self,
    handler: impl for<'a> Fn(&'a Input<'a, E>) -> Output<'a, E> + Send + Sync + 'static,
) -> Result<Fiber>
~~~

登记全局监听器。仍受监听权限与并发限制，不能越过宿主授权。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `handler` — 事件处理器，输入和输出由 `E` 约束。

**返回值**　`Setup` 返回 `ListenerDisposer`。`Call` 异步返回 `Fiber`。

**错误**　启动登记失败返回 `MessageError`。运行期登记失败通过 `ComponentError` 传播。

**示例**

~~~rust
// Setup
let sub = ctx.on_global::<Changed>(handler)?;
// Call
let sub = ctx.on_global::<Changed>(handler).await?;
~~~

<a id="ctx.emit"></a>

### ctx.emit

~~~rust
// Call
pub fn emit<E: Event<Mode = Emit>>(&self, payload: &E::Payload) -> Handled<()>
~~~

同步派发通知。访问、准入或监听器执行失败返回 `EmitError`。不会写入历史。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。

**返回值**　所有通知完成后返回 `Ok(())`。

**错误**　`EmitError` — 主题访问、执行准入或处理器执行失败。

**示例**

~~~rust
ctx.emit::<Changed>(&value)?;
~~~

<a id="ctx.bail"></a>

### ctx.bail

~~~rust
// Call
pub fn bail<E: Event<Mode = Bail>>(&self, payload: &E::Payload) -> Handled<Option<E::Value>>
~~~

同步取得首个决定。`None` 和布尔 `false` 继续派发。数值零与空字符串为有效决定。启用 wire 时 JSON null 和 false 也表示继续。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。

**返回值**　首个有效决定。无有效决定时返回 `Ok(None)`。

**错误**　`EmitError` — 主题访问、执行准入或处理器执行失败。

**示例**

~~~rust
let result = ctx.bail::<Check>(&text)?;
~~~

<a id="ctx.serial"></a>

### ctx.serial

~~~rust
// Call
pub async fn serial<E: Event<Mode = Serial>>(
    &self,
    payload: &E::Payload,
) -> Handled<Option<E::Value>>
~~~

逐个等待异步决定。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。

**返回值**　顺序等待得到的首个有效决定，无决定时返回 `Ok(None)`。

**错误**　`EmitError` — 主题访问、执行准入或处理器执行失败。

**示例**

~~~rust
let decision = ctx.serial::<Review>(&text).await?;
~~~

<a id="ctx.parallel"></a>

### ctx.parallel

~~~rust
// Call
pub async fn parallel<E: Event<Mode = Parallel>>(&self, payload: &E::Payload) -> Handled<()>
~~~

并发等待所有处理器。监听错误按登记顺序汇总为 `EmitError::Aggregate`，完成顺序不影响错误顺序。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。

**返回值**　全部处理器成功完成时返回 `Ok(())`。

**错误**　`EmitError` — 主题访问、执行准入或处理器执行失败。

**示例**

~~~rust
ctx.parallel::<Refresh>(&value).await?;
~~~

<a id="ctx.waterfall"></a>

### ctx.waterfall

~~~rust
// Call
pub fn waterfall<E: Event<Mode = Waterfall>>(
    &self,
    payload: &E::Payload,
    terminal: impl FnOnce() -> Result<E::Value>,
) -> Result<E::Value>
~~~

同步执行处理链。每一层至多调用一次 `step.next()`。省略该调用时跳过内层处理器与终结函数。下层直接返回的调度错误保留原类型，见[错误处理](#ctx-08)。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。
- `terminal` — 所有中间件均继续时执行的终结函数。

**返回值**　包裹链或短路处理器返回的契约值。

**错误**　派发、处理器、终结函数及重复调用 `next` 所产生的错误通过 `ComponentError` 返回。

**示例**

~~~rust
let result = ctx.waterfall::<Transform>(&value, terminal)?;
~~~

<a id="ctx.waterfall_async"></a>

### ctx.waterfall_async

~~~rust
// Call
pub async fn waterfall_async<'t, E: Event<Mode = AsyncWaterfall>>(
    &self,
    payload: &E::Payload,
    terminal: impl FnOnce() -> ServiceFuture<'t, Result<E::Value>> + Send,
) -> Result<E::Value>
~~~

异步执行处理链。每一层至多调用一次 `step.next().await`。下层直接返回的调度错误保留原类型，见[错误处理](#ctx-08)。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。
- `terminal` — 所有中间件均继续时执行的终结函数。

**返回值**　异步包裹链或短路处理器返回的契约值。

**错误**　派发、处理器、终结函数及重复调用 `next` 所产生的错误通过 `ComponentError` 返回。

**示例**

~~~rust
let result = ctx.waterfall_async::<TransformAsync>(&value, terminal).await?;
~~~

<a id="ctx.publish"></a>

### ctx.publish

~~~rust
// Call
pub fn publish<E: Event<Mode = Emit>>(
    &self,
    payload: E::Payload,
) -> std::result::Result<u64, MessageError>
~~~

写入通知历史。仅允许 Emit。访问受限、载荷超限或序号用尽时检查 `MessageError`。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。
- `payload` — 事件契约定义的输入。

**返回值**　当前作用域内该主题的消息序号。

**错误**　`MessageError` — 主题访问受限、类型不匹配或实例已失效。

**示例**

~~~rust
let sequence = ctx.publish::<Changed>(value)?;
~~~

<a id="ctx.subscribe"></a>

### ctx.subscribe

~~~rust
// Call
pub fn subscribe<E: Event<Mode = Emit>>(
    &self,
) -> std::result::Result<MessageSubscription<E>, MessageError>
~~~

取得消息订阅。

**参数**

- `E` — 事件契约，限定载荷、派发模式和返回类型。

**返回值**　接收该主题通知的 `MessageSubscription<E>`。

**错误**　`MessageError` — 主题访问受限、类型不匹配或实例已失效。

**示例**

~~~rust
let messages = ctx.subscribe::<Changed>()?;
~~~

<a id="ctx.with_receiver"></a>

### ctx.with_receiver

~~~rust
// Call
pub fn with_receiver<T: Send + Sync + 'static>(&self, value: T) -> Ctx<'_, Call>
~~~

携带接收对象。对象要求 `Send + Sync + 'static`。父视图保持不变。

**参数**

- `T` — 事件接收对象类型。
- `value` — 事件接收对象。

**返回值**　附带接收对象的派生调用上下文。

**示例**

~~~rust
ctx.with_receiver(session).emit::<Changed>(&value)?;
~~~

<a id="ctx.receiver"></a>

### ctx.receiver

~~~rust
// Call
pub fn receiver<T: 'static>(&self) -> Option<&T>
~~~

读取接收对象。

**参数**

- `T` — 事件接收对象类型。

**返回值**　匹配类型的接收对象引用。缺失或类型不符时返回 `None`。

**示例**

~~~rust
let session = ctx.receiver::<Session>();
~~~

<a id="ctx.receiver_ref"></a>

### ctx.receiver_ref

`ctx.receiver_ref()` 借用本次派发的接收对象，返回 `Option<&(dyn Any + Send + Sync)>`。没有接收对象时返回 `None`。已知类型时使用 `ctx.receiver::<T>()`。接收对象只在当前调用中可借用，不能作为跨进程序列化的数据传递。

<a id="ctx.filter"></a>

### ctx.filter

~~~rust
// Call
pub fn filter(
    &self,
    allow: impl Fn(&Context) -> bool + Send + Sync + 'static,
) -> Ctx<'_, Call>
~~~

筛选事件监听方。全局监听器跳过该筛选。

**参数**

- `allow` — 以监听方身份为输入的筛选函数，返回 true 时保留该监听方。

**返回值**　应用监听方筛选条件的派生上下文。

**示例**

~~~rust
ctx.filter(allow).emit::<Changed>(&value)?;
~~~

<a id="ctx.events"></a>

### ctx.events

~~~rust
// Call
pub fn events(&self) -> Events<'_>
~~~

读取可分发回调。取快照不会消耗 `once` 或占用监听方的执行名额。一次性回调开始执行前就会从新快照消失。旧快照调用时仍检查撤销状态和执行额度。已经撤销的 `waterfall` 回调直接转入下一层。

单独执行 `Callback::emit` 时可逐个处理错误。`ctx.emit` 会继续执行其余监听器并按顺序汇总错误。异步 `waterfall` 处理器可以直接返回，此时连创建下一层 Future 的闭包也不会调用。

**返回值**　绑定到本次调用的 `Events` 视图。

**示例**

~~~rust
let items = ctx.events().dispatch::<Changed>()?;
~~~

<a id="ctx-06"></a>

## 06　任务与定时器

| 方法 | 可用阶段 | 用途 |
|---|---|---|
| [`ctx.task_scope`](#ctx.task_scope) | Setup · Call | 取得受管任务作用域 |
| [`ctx.with_timeout`](#ctx.with_timeout) | Call | 缩短后续调用的超时时间 |
| [`ctx.with_payload_bytes`](#ctx.with_payload_bytes) | Call | 指定本地载荷字节数 |
| [`ctx.replica`](#ctx.replica) | Call | 读取处理副本编号 |
| [`ctx.deadline`](#ctx.deadline) | Call | 读取本地截止时间 |
| [`ctx.cancelled`](#ctx.cancelled) | Call | 读取取消状态 |
| [`ctx.request_id`](#ctx.request_id) | Call | 从信封读取请求标识。内置构建需启用 `wire` |
| [`ctx.timeout`](#ctx.timeout) | Setup · Call | 安排一次回调或等待一段时间 |
| [`ctx.sleep`](#ctx.sleep) | Call | 在调用内等待 |
| [`ctx.interval`](#ctx.interval) | Setup · Call | 安排周期回调或创建节拍器 |
| [`ctx.debounce`](#ctx.debounce) | Setup | 延后执行最后一次输入 |
| [`ctx.throttle`](#ctx.throttle) | Setup | 限制回调触发频率 |

启动阶段的回调定时器需要宿主提供异步执行器。等待触发不占用服务名额。调用阶段的等待保留当前调用的执行名额。

<a id="ctx.task_scope"></a>

### ctx.task_scope

~~~rust
// Setup
pub fn task_scope(&self) -> Result<TaskScope<'static>, CallError>

// Call
pub fn task_scope(&self) -> Result<TaskScope<'_>, CallError>
~~~

取得受管任务作用域。任务的可用期限仍受所属激活或调用约束。

**返回值**　受当前激活或调用约束的任务作用域。

**错误**　`CallError` — 无法从当前视图建立任务作用域。

**示例**

~~~rust
let tasks = ctx.task_scope()?;
~~~

<a id="ctx.with_timeout"></a>

### ctx.with_timeout

~~~rust
// Call
pub fn with_timeout(&self, timeout: std::time::Duration) -> Ctx<'_, Call>
~~~

收紧下游时限。不能延长上游预算。该操作本身不会等待。

**参数**

- `timeout` — 下游调用可用的最长时长。

**返回值**　截止时间受上游预算和指定时长共同约束的派生视图。

**示例**

~~~rust
let child = ctx.with_timeout(std::time::Duration::from_millis(200));
~~~

<a id="ctx.with_payload_bytes"></a>

### ctx.with_payload_bytes

~~~rust
// Call
pub fn with_payload_bytes(&self, bytes: usize) -> Ctx<'_, Call>
~~~

指定本地载荷字节数。各次调用独立计量，跨环境按编码长度计量。载荷和[队列预算](sdk.md#sdk-07)保持不变。

**参数**

- `bytes` — 本跳请求的载荷计量下界，单位为字节。

**返回值**　包含本跳载荷计量信息的派生视图。

**示例**

~~~rust
let child = ctx.with_payload_bytes(body.len());
~~~

<a id="ctx.replica"></a>

### ctx.replica

~~~rust
// Call
pub fn replica(&self) -> usize
~~~

读取处理副本编号。编号用于区分处理对象，不代表副本总数或路由权限。

**返回值**　当前处理副本的槽位编号。

**示例**

~~~rust
let slot = ctx.replica();
~~~

<a id="ctx.deadline"></a>

### ctx.deadline

~~~rust
// Call
pub fn deadline(&self) -> Option<std::time::Instant>
~~~

读取本地截止时间。

**返回值**　本地单调时钟的截止时间。未设置时返回 `None`。

**示例**

~~~rust
let deadline = ctx.deadline();
~~~

<a id="ctx.cancelled"></a>

### ctx.cancelled

~~~rust
// Call
pub fn cancelled(&self) -> bool
~~~

读取取消状态。长计算应在安全点重复检查。取消请求不会强行终止任意用户代码。

**返回值**　已收到取消信号时返回 `true`。

**示例**

~~~rust
if ctx.cancelled() { return Err("cancelled".into()); }
~~~

<a id="ctx.request_id"></a>

### ctx.request_id

~~~rust
// Call
pub fn request_id(&self) -> Option<&str>
~~~

从信封读取请求标识。内置构建需启用 `wire`，动态库构建可直接调用。

**返回值**　传入请求的标识符。无关联信封时返回 `None`。

**示例**

~~~rust
let request = ctx.request_id();
~~~

<a id="ctx.timeout"></a>

### ctx.timeout

~~~rust
// Setup
pub fn timeout(
    &mut self,
    callback: impl FnOnce() -> StartResult + Send + 'static,
    delay: Duration,
) -> Result<Timer>

// Call
pub async fn timeout(&self, delay: Duration) -> Result<()>
~~~

安排一次回调或等待一段时间。启动阶段的定时回调需要宿主异步执行器。到期后等待准入期间仍可撤销。进入回调前句柄即标记为已撤销，回调内调用 `dispose()` 返回 `false`。执行名额保留到回调结束。

**参数**

- `callback` — 仅 `Setup` 接收此参数。定时触发后执行的函数。
- `delay` — 等待时长或触发间隔。

**返回值**　`Setup` 返回可撤销的 `Timer`。`Call` 等待完成后返回 `Ok(())`。

**错误**　时间计算溢出时返回 `ScheduleError::InvalidConfiguration`。调用中等待可能因取消或超过截止时间而失败。

**示例**

~~~rust
// Setup
let timer = ctx.timeout(|| Ok(()), delay)?;
// Call
ctx.timeout(delay).await?;
~~~

<a id="ctx.sleep"></a>

### ctx.sleep

~~~rust
// Call
pub async fn sleep(&self, delay: Duration) -> Result<()>
~~~

在调用内等待。

**参数**

- `delay` — 等待时长或触发间隔。

**返回值**　正常等待结束时返回 `Ok(())`。

**错误**　时间计算溢出时返回 `ScheduleError::InvalidConfiguration`。调用中等待可能因取消或超过截止时间而失败。

**示例**

~~~rust
ctx.sleep(delay).await?;
~~~

<a id="ctx.interval"></a>

### ctx.interval

~~~rust
// Setup
pub fn interval(
    &mut self,
    mut callback: impl FnMut() -> StartResult + Send + 'static,
    delay: Duration,
) -> Result<Timer>

// Call
pub fn interval(&self, delay: Duration) -> Result<Ticks<'_, 'call>>
~~~

安排周期回调或创建节拍器。启动阶段回调不重叠，不补发错过的周期。

**参数**

- `callback` — 仅 `Setup` 接收此参数。定时触发后执行的函数。
- `delay` — 等待时长或触发间隔。

**返回值**　`Setup` 返回 `Timer`。`Call` 返回可逐次等待的 `Ticks`。

**错误**　时间计算溢出时返回 `ScheduleError::InvalidConfiguration`。周期为零时同样返回此错误。

**示例**

~~~rust
// Setup
let timer = ctx.interval(|| Ok(()), delay)?;
// Call
let mut ticks = ctx.interval(delay)?;
ticks.next().await?;
~~~

<a id="ctx.debounce"></a>

### ctx.debounce

~~~rust
// Setup
pub fn debounce<T: Send + 'static>(
    &mut self,
    callback: impl FnMut(T) -> StartResult + Send + 'static,
    delay: Duration,
) -> Result<Scheduled<T>>
~~~

延后执行最后一次输入。每次触发重置等待时间，仅处理最后一次输入。

**参数**

- `T` — 触发值的类型。
- `callback` — 定时任务执行的回调。
- `delay` — 等待时长或触发间隔。

**返回值**　通过 `trigger(value)` 触发的 `Scheduled<T>`。

**错误**　时间计算溢出时返回 `ScheduleError::InvalidConfiguration`。

**示例**

~~~rust
let job = ctx.debounce(callback, delay)?;
~~~

<a id="ctx.throttle"></a>

### ctx.throttle

~~~rust
// Setup
pub fn throttle<T: Send + 'static>(
    &mut self,
    callback: impl FnMut(T) -> StartResult + Send + 'static,
    delay: Duration,
    no_trailing: bool,
) -> Result<Scheduled<T>>
~~~

限制回调触发频率。`no_trailing` 为 false 时保留窗口内最后一次输入。

**参数**

- `T` — 触发值的类型。
- `callback` — 定时任务执行的回调。
- `delay` — 等待时长或触发间隔。
- `no_trailing` — 为 true 时丢弃间隔内的额外触发。

**返回值**　通过 `trigger(value)` 触发的 `Scheduled<T>`。

**错误**　时间计算溢出时返回 `ScheduleError::InvalidConfiguration`。

**示例**

~~~rust
let job = ctx.throttle(callback, delay, true)?;
~~~

<a id="ctx-07"></a>

## 07　清理与日志

| 方法 | 可用阶段 | 用途 |
|---|---|---|
| [`ctx.defer`](#ctx.defer) | Setup | 登记同步清理 |
| [`ctx.defer_async`](#ctx.defer_async) | Setup | 登记异步清理 |
| [`ctx.effect`](#ctx.effect) | Setup · Call | 创建资源并登记清理动作 |
| [`ctx.effect_group`](#ctx.effect_group) | Setup · Call | 建立清理组 |
| [`ctx.effect_async`](#ctx.effect_async) | Setup · Call | 异步创建资源并登记清理动作 |
| [`ctx.get_effects`](#ctx.get_effects) | Setup · Call | 读取资源登记信息 |
| [`ctx.logger`](#ctx.logger) | Setup · Call · Cleanup | 取得作用域日志对象 |
| [`ctx.log_exporter`](#ctx.log_exporter) | Setup | 登记额外日志输出 |

<a id="ctx.defer"></a>

### ctx.defer

~~~rust
// Setup
pub fn defer(
    &mut self,
    cleanup: impl FnOnce(&Ctx<'_, Cleanup>) -> StartResult + Send + 'static,
)
~~~

登记同步清理。清理动作按登记顺序的逆序执行。

**参数**

- `cleanup` — 撤回时执行一次的清理回调。

**返回值**　`()`。登记时不执行回调。

**示例**

~~~rust
ctx.defer(|c| { c.logger().info("stop"); Ok(()) });
~~~

<a id="ctx.defer_async"></a>

### ctx.defer_async

~~~rust
// Setup
pub fn defer_async(
    &mut self,
    cleanup: impl for<'a> FnOnce(Ctx<'a, Cleanup>) -> ServiceFuture<'a, StartResult>
    + Send
    + 'static,
)
~~~

登记异步清理。

**参数**

- `cleanup` — 撤回时执行一次的清理回调。

**返回值**　`()`。清理时等待回调返回的 Future。

**示例**

~~~rust
ctx.defer_async(|_c| Box::pin(async move { Ok(()) }));
~~~

<a id="ctx.effect"></a>

### ctx.effect

~~~rust
// Setup
pub fn effect<U>(
    &mut self,
    install: impl FnOnce() -> Result<U, ComponentError>,
) -> Result<EffectDisposer, ComponentError>
where
    U: FnOnce() -> StartResult + Send + 'static,

// Call
pub fn effect<U>(
    &self,
    install: impl FnOnce() -> Result<U>,
) -> Result<EffectDisposer>
where
    U: FnOnce() -> StartResult + Send + 'static,
~~~

创建资源并登记清理动作。安装失败会返回错误。丢弃句柄仍保留自动清理责任。

**参数**

- `install` — 安装资源并返回清理函数的回调。

**返回值**　可提前撤回资源的 `EffectDisposer`。

**错误**　安装错误通过 `ComponentError` 传播。

**示例**

~~~rust
let handle = ctx.effect(|| Ok(|| Ok(())))?;
~~~

<a id="ctx.effect_group"></a>

### ctx.effect_group

~~~rust
// Setup
pub fn effect_group(&mut self, label: impl Into<String>) -> EffectGroup

// Call
pub fn effect_group(&self, label: impl Into<String>) -> Result<EffectGroup>
~~~

建立清理组。`group.dispose().await` 按逆序释放组内资源。

**参数**

- `label` — 清理组的诊断名称。

**返回值**　`Setup` 直接返回 `EffectGroup`，`Call` 成功时返回 `Ok(group)`。

**错误**　调用视图失效时创建可能失败。

**示例**

~~~rust
// Setup
let group = ctx.effect_group("cache");
// Call
let group = ctx.effect_group("cache")?;
~~~

<a id="ctx.effect_async"></a>

### ctx.effect_async

~~~rust
// Setup
pub async fn effect_async<F, U, R>(
    &mut self,
    label: impl Into<String>,
    install: impl FnOnce() -> F,
) -> Result<EffectGroup>
where
    F: Future<Output = Result<U>> + Send,
    U: FnOnce() -> R + Send + 'static,
    R: Future<Output = StartResult> + Send + 'static,

// Call
pub async fn effect_async<F, U, R>(
    &self,
    label: impl Into<String>,
    install: impl FnOnce() -> F,
) -> Result<EffectGroup>
where
    F: Future<Output = Result<U>> + Send,
    U: FnOnce() -> R + Send + 'static,
    R: Future<Output = StartResult> + Send + 'static,
~~~

异步创建资源并登记清理动作。安装函数在交出清理动作之前负责处理中间步骤的取消。

**参数**

- `label` — 清理组的诊断名称。
- `install` — 安装资源并返回清理函数的回调。

**返回值**　持有异步撤回动作的 `EffectGroup`。

**错误**　安装错误通过 `ComponentError` 传播。

**示例**

~~~rust
let group = ctx.effect_async("watch", install).await?;
~~~

<a id="ctx.get_effects"></a>

### ctx.get_effects

~~~rust
// Setup
pub fn get_effects(&self) -> Vec<EffectInfo>

// Call
pub fn get_effects(&self) -> Vec<EffectInfo>
~~~

读取当前挂载的资源登记信息。读取不执行清理，后续变更需重新读取。

监听器按登记顺序显示为 `ctx.on("事件名")`，包括 `once` 和前置监听。主动撤销或取得一次性回调后，该项立即从新列表消失。运行时通过 `ctx.on(...).await?` 新建的挂载使用返回的 `fiber.get_effects()` 查看。

有效的定时回调分别显示为 `ctx.timeout()`、`ctx.interval()`、`ctx.debounce()` 和 `ctx.throttle()`。一次性回调在获得执行资格后、进入回调前从列表消失。手动撤销、作用域关闭或任务结束也会移除对应项。即使仍持有句柄，已结束的任务也不会再次出现。

重复定时器在等待执行名额时仍可撤销。撤销成功后，排队中的回调不能再启动。已经开始的回调可以完成，执行名额在结束时释放。

**返回值**　当前登记的资源信息列表。

**示例**

~~~rust
let entries = ctx.get_effects();
~~~

<a id="ctx.logger"></a>

### ctx.logger

~~~rust
// Setup · Call · Cleanup
pub fn logger(&self) -> Logger<'_>
~~~

取得作用域日志对象。未设置 `Logging` 时默认从 Info 级别写入标准错误。

**返回值**　以当前组件名为默认名称的 `Logger`。

**示例**

~~~rust
ctx.logger().named("memory").info("ready");
~~~

<a id="ctx.log_exporter"></a>

### ctx.log_exporter

~~~rust
// Setup
pub fn log_exporter(
    &mut self,
    output: impl for<'a> Fn(&LogRecord<'a>) + Send + Sync + 'static,
) -> Result<EffectDisposer>
~~~

登记额外日志输出。输出随所属激活撤回。

**参数**

- `output` — 额外日志输出函数，参数为借用的 `LogRecord`。

**返回值**　用于撤销额外输出的 `EffectDisposer`。

**错误**　缺少作用域日志配置时返回 `ComponentError`。

**示例**

~~~rust
let output = ctx.log_exporter(sink)?;
~~~

<a id="ctx-08"></a>

## 08　上下文错误类型

**Hook 错误传递**　`ctx.waterfall`、`ctx.waterfall_async` 以及单独派发的包裹型回调保留下层直接返回的 `ScheduleError`、`CallError::Scheduling` 和 `EmitError::Admission(CallError::Scheduling)`。若处理器将错误改写为文本，调用方无法恢复原始类型。调度拒绝不代表已完成的子调用被撤销。

**跨节点失败**　断开连接后，旧授权及对应代理失效。若应答丢失，调用结果可能未知。重连会重新装配已确认的目标，不重放业务请求。详见[错误处理](sdk.md#sdk-09)。

| 错误 | 应检查的条件 | 调用方处理 |
|---|---|---|
| `CallError::UndeclaredDependency` | 清单与宿主授权 | 补齐依赖声明或宿主允许的查询范围 |
| `Unavailable` / `InterfaceMismatch` | 实现是否仍可用、双方是否共用 Rust 契约 | 重新取得绑定或统一契约包 |
| `NamedService` | 名称及内部 `error` | 保留实现名并检查内部原因 |
| `Retired` / `Withdrawn` | 装配或组件已退出 | 停止沿用旧视图 |
| `Scheduling(Busy)` / `Scheduling(QueueFull)` | 同步调用、显式快速失败或独立执行环境的额度不足 | 避免立即重试。受管异步服务默认等待原调用 |
| `WouldDeadlock` / `RouteRequired` | 嵌套调用占用或缺少路由凭据 | 检查调用链或宿主路由配置 |
| `Cancelled` / `DeadlineExceeded` | 取消信号和剩余时间 | 停止新增工作，核对已发生的副作用 |
| `MessageError` | 访问、主题类型、生命周期和载荷 | 核对双方声明与大小限制 |
| `EmitError` | `Access`、`Admission`、`Listener`、`DepthLimit`、`Aggregate` | 区分派发前拒绝与监听器内部错误，逐项保留聚合原因 |

`ScheduleError` 既可能经 `CallError::Scheduling` 包装，也可能由定时器直接装入 `ComponentError`。处理错误时按具体类型匹配，避免解析面向人的字符串。

<a id="ctx-09"></a>

## 09　JS / TS 上下文

JavaScript 和 TypeScript 插件从 `apply(ctx)` 接收 Cordis 上下文。服务按名称动态解析，监听、挂载和清理结果归属当前插件实例。以下类型签名沿用 Cordis 的声明方式。

| 对象 | 主要职责 | 直接在 ctx 上调用的示例 |
|---|---|---|
| `ctx.reflect` | 查询、登记服务和属性 | `ctx.get(name)` |
| `ctx.registry` | 挂载插件与管理依赖 | `ctx.inject([name], apply)` |
| `ctx.events` | 监听、派发和处理事件 | `ctx.on(name, listener)` |
| `ctx.fiber` | 管理本次挂载和副作用 | `ctx.effect(install)` |
| `ctx.logger` | 按名称取得日志对象 | `ctx.logger('reader')` |

### 服务发现与动态代理

`ctx.get(name, strict)` 可查询未注入的服务。`strict` 默认 true，仅返回活跃 provider 的值。缺失时返回 `undefined`。传 false 可以查看尚未激活的登记。按属性访问服务时应先声明注入，并遵守作用域解析规则。

`provide` 在当前隔离域登记服务并返回撤回函数。重名或已声明为计算属性时抛错。只有 provider 所属 Fiber 可用 `set` 替换值。`accessor` 定义计算属性，`mixin` 将服务成员转发到上下文。代理绑定所依赖的对象与函数应留在原 JS 运行环境。

~~~ts
get<K extends string & keyof this>(name: K, strict?: boolean): undefined | this[K];
get(name: string, strict?: boolean): any;
set<K extends string & keyof this>(name: K, value: undefined | this[K]): void;
set(name: string, value: any): void;
provide<K extends string & keyof this>(name: K, value: undefined | this[K]): () => void;
provide(name: string, value?: any): () => void;
accessor(name: string, options: Omit<Property.Accessor, 'type'>): void;
mixin<K extends string & keyof this>(name: K, mixins: (keyof this & keyof this[K])[] | Dict<string>): void;
mixin<T extends {}>(source: T, mixins: (keyof this & keyof T)[] | Dict<string>): void;
~~~

### 继承、隔离与策略

`extend` 返回携带元数据的子上下文。`isolate` 只隔离给定名称，传入相同 Symbol 可共享标签。`intercept` 将服务元数据添加到派生上下文。三者都不会修改父级视图。

在 Cordis 4.2.1 中，插件内部派生的隔离视图不会把外层对同名服务的依赖声明带到新标签下。要通过 `ctx.memory` 访问隔离的 `memory`，可先选择隔离视图，再在该视图中挂载声明了 `memory` 依赖的插件。

~~~ts
extend(meta?: {}): this;
isolate(name: string, label?: symbol): this;
intercept<K extends InjectKey>(name: K, config: Context[K] extends {
    [symbols.metadata]: infer T;
} ? T : never): this;
intercept(name: string, config: any): this;
~~~

### 插件挂载与资源归属

`plugin` 挂载函数、类或带 apply 的对象。`inject` 在依赖可用时启用局部回调。两者都返回可等待的 Fiber。`ctx.fiber` 指向当前实例。`ctx.effect` 登记随该实例撤回的副作用。

~~~ts
inject(deps: Inject, callback: Plugin.Function<void>): Fiber & PromiseLike<Fiber>;
plugin<P extends Plugin>(plugin: P, ...args: Spread<GetPluginConfig<P>>): Fiber & PromiseLike<Fiber>;
effect(execute: () => SyncEffect, label?: string): Disposable<Promise<void>>;
effect(execute: () => Effect, label?: string): AsyncDisposable<Promise<void>>;
~~~

### 事件与定时器

`on` 与 `once` 分别登记持续、单次监听。`emit` 同步通知，`parallel` 并发等待，`bail` 与 `serial` 处理同步或异步决定，`waterfall` 由中间件控制后续执行。`ctx.events.dispatch(type, args)` 返回可执行的回调列表。签名中的事件类型由项目对 `Events` 的扩展决定。

~~~ts
parallel<K extends keyof Events>(name: K, ...args: Parameters<Events[K]>): Promise<void>;
parallel<K extends keyof Events>(thisArg: NoInfer<ThisType<Events[K]>>, name: K, ...args: Parameters<Events[K]>): Promise<void>;
emit<K extends keyof Events>(name: K, ...args: Parameters<Events[K]>): void;
emit<K extends keyof Events>(thisArg: NoInfer<ThisType<Events[K]>>, name: K, ...args: Parameters<Events[K]>): void;
serial<K extends keyof Events>(name: K, ...args: Parameters<Events[K]>): Promisify<ReturnType<Events[K]>>;
serial<K extends keyof Events>(thisArg: NoInfer<ThisType<Events[K]>>, name: K, ...args: Parameters<Events[K]>): Promisify<ReturnType<Events[K]>>;
bail<K extends keyof Events>(name: K, ...args: Parameters<Events[K]>): ReturnType<Events[K]>;
bail<K extends keyof Events>(thisArg: NoInfer<ThisType<Events[K]>>, name: K, ...args: Parameters<Events[K]>): ReturnType<Events[K]>;
waterfall<K extends keyof Events>(name: K, ...args: Parameters<Events[K]>): ReturnType<Events[K]>;
waterfall<K extends keyof Events>(thisArg: NoInfer<ThisType<Events[K]>>, name: K, ...args: Parameters<Events[K]>): ReturnType<Events[K]>;
on<K extends keyof Events>(name: K, listener: Events[K], options?: boolean | EventOptions): () => boolean;
once<K extends keyof Events>(name: K, listener: Events[K], options?: boolean | EventOptions): () => boolean;
~~~

安装并启用 `@deepseek-ai/cordis-plugin-timer` 后才有下列定时器方法。延迟单位为毫秒。回调形式返回撤回函数，单参数等待形式返回 Promise 或异步迭代器。防抖、节流返回的可调用对象带 `dispose()`。

~~~ts
setTimeout(callback: () => void, delay: number): () => void;
setInterval(callback: () => void, delay: number): () => void;
timeout(callback: () => void, delay: number): () => void;
timeout(delay: number): Promise<void>;
interval(callback: () => void, delay: number): () => void;
interval<R = any>(delay: number): AsyncIterableIterator<void, R, void>;
throttle<F extends (...args: any[]) => any>(callback: F, delay: number, noTrailing?: boolean): Scheduled<F>;
debounce<F extends (...args: any[]) => any>(callback: F, delay: number): Scheduled<F>;
~~~

### Cordis 与 Rust 接口对照

以下以[动态库示例](developer.html#handbook-runtime--动态启停记忆召回)中的 `memory` 服务为例。按需查询或局部挂载时，作用域内可发现的增量服务无需另写依赖声明。

| Cordis 插件 | Rust 动态库的 `#[plugin]` 内联模块 | 接口说明 |
|---|---|---|
| `ctx.provide('memory', store)` | `ctx.provide(MemoryService, Store)?` | 字符串键对应共享契约，需单独撤回时用带句柄版本 |
| `ctx.memory.search(q)` | `ctx.memory().search(q).await?` | 导入 `MemoryExt`，在声明了启动依赖的插件或 `ctx.inject` 回调中调用 |
| `ctx.get('memory')` | `ctx.get("memory")?` 或 `ctx.get(MemoryService)?` | 前者按名查询，后者返回强类型客户端。不可见时均返回 `None`，不开放 `strict = false` |
| `ctx.inject(['memory'], apply)` | `ctx.inject([MemoryService], apply)?` | 右侧为启动阶段，调用阶段需 await |
| `ctx.isolate('memory')` | `ctx.isolate(MemoryService)` | 两端均有独立服务域，标签类型不同 |
| `ctx.set('memory', other)` | `ctx.set(MemoryService, other)?` | 更新当前挂载自己的单实例实现 |
| `ctx.on('ping', fn)` | `ctx.on(Ping, handler)?` | 事件契约决定派发方式 |
| `ctx.once('ping', fn, true)` | `ctx.once(Ping, handler, true)?` | 优先执行，最多一次 |
| `ctx.emit('ping', id)` | `ctx.emit(Ping, id)?` | 通知借用数据，调用后仍可使用 `id` |
| `await ctx.serial('reader/recall', query)` | `ctx.serial(Recall, query).await?` | 没有处理结果时返回 `None` |
| `ctx.logger('reader')` | `ctx.logger("reader")` | 使用指定名称记录日志 |
| `ctx.registry` | `ctx.registry()` | JS 按插件查询运行对象，Rust 按 UID 查询直接子登记快照 |

原生 JS 调用是否进入 AIOS 通道，取决于宿主为哪个作用域建立了路由。详见[服务调用与通信](sdk.md#sdk-08)。
