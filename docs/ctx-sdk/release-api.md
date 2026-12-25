# 内置构建与接口范围

`plugin-sdk` 的内置模式将插件与宿主一同编译。插件实现契约、声明依赖，并通过 `ctx` 访问服务、派发事件和管理资源。完整接口见 [ctx 运行时上下文](ctx.md)。

独立交付的 `.so` 插件使用[动态库插件接口](developer.html#dylib-api)提供的接口子集。两种装载方式共用契约宏、事件派发和 `ctx` 调用语义，但接口范围、返回值类型和错误类型不同。已有的 JS/TS 插件通过 [Cordis 宿主](../../sdk/cordis/README.md)接入。

[快速入门](quickstart.md)　·　[兼容范围](compatibility.md)　·　[并发控制](channels.md)　·　[跨进程服务调用](protocol.md)　·　[独立接入示例](../../sdk/consumer/src/request_example.rs)

## 1. 从契约到一次调用

服务契约规定服务键、版本、方法和数据类型。下例在契约包中自定义 `memory` 服务。提供方实现契约并登记服务，调用方导入契约生成的访问器后发起调用。

```rust
use plugin_sdk::prelude::*;

#[service(key = "memory", version = "1.0")]
pub trait Memory {
    fn search(&self, query: &str) -> Result<String>;
}

// provider 在 apply 中登记实现。
ctx.provide::<MemoryService>(Store)?;

// 调用方导入 MemoryExt 后调用服务。
let result = ctx.memory().search(query)?;
```

服务方法可以声明一个上下文参数 `ctx`。宿主在调用时传入 provider 的上下文，调用方只传递业务参数。同步方法可以借用参数，异步方法接收具有所有权的参数并返回 `Result`。异步处理器返回的 Future 必须满足 `Send`；接口、插件和配置必须满足 `Send + Sync + 'static`。客户端借自当前 `ctx`，不能保存到本次调用之外。

服务键包含点号等不能直接用作 Rust 方法名的字符时，使用 `accessor` 指定访问器。公开方法名与 Rust 方法名不同时，使用 `#[method(name = "...")]` 指定线上的方法名，Rust 调用仍使用原名：

```rust
#[service(key = "tools", version = "1.0")]
pub trait Tools {
    #[method(name = "getAll")]
    fn get_all(&self) -> Result<Vec<String>>;
}
```

上例对外公开 `tools.getAll`，调用方写 `ctx.tools().get_all()`。

宿主为每次调用检查服务绑定和调用资格，再向 provider 的通道申请执行名额。异步服务代理按每次调用独立计量参数大小。需要查看执行池和队列状态时，宿主可调用 `Kernel::execution_resources()`；相关类型和方法见[并发控制](channels.md)。

## 2. 插件入口与声明

### 2.1 插件声明和运行时登记

`#[plugin]` 用于声明插件 ID、必需依赖、可选依赖和对外提供的服务。以下插件 `reports` 在 `CatalogService` 就绪后执行 `apply`，并登记自己的服务实现：

```rust
#[plugin(name = "reports", inject(CatalogService), provide(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(Reports)
}
```

宏根据声明生成 `plugin_manifest` 和 `register`。宿主可在启动时通过 `host::builder()` 登记插件，也可在运行中通过 `host::PluginBatch::new()` 登记后调用 `install` 或 `install_async` 提交。只有装配目标选中的插件才会启动；登记工厂不会从文件加载新代码。两种构建均支持异步 `apply`、`optional`、`emits`、`observes`、`hooks` 和 `hook_phase` 声明。

动态库插件支持同步和异步 `apply` 入口，服务可同时包含同步和异步方法，跨动态库的代理调用统一使用 `.await?`。插件也可只接收事件。发布方通过 `emits` 声明主题，监听方通过 `observes` 声明通知、通过 `hooks` 或 `hook_phase` 声明参与 Hook 及阶段，并在 `ctx.on` 或 `ctx.once` 中注册回调。具体差异见[动态库插件接口](developer.html#dylib-api)。

事件和 Hook 操作都通过同一个内核上下文派发。宿主校验主题、版本、派发方式、参数和结果签名以及阶段。服务与监听随同一次插件装配提交。示例宿主通过 `Contracts::with_incremental_services()` 和 `Contracts::with_incremental_events()` 接收已批准制品声明的新契约；这两项配置只影响宿主，插件仍使用相同的声明和 `Ctx` 接口。未开启对应选项时，未知契约必须预先登记。

<!-- repository-only -->
参见[示例宿主](../../sdk/interop/README.md)和[加载器接口](../../native/dylib/README.md)。
<!-- /repository-only -->

### 2.2 显式声明与配置

内置插件的入口通常从 `plugin_sdk::prelude::*` 导入接口。插件实现 `Plugin`，声明配置类型 `Config`，并实现 `async fn apply(&self, ctx: &mut Ctx<'_, Setup>, config: &Self::Config) -> StartResult`。

| 声明或入口 | 约定 |
|---|---|
| `Manifest::new(id)` | 插件逻辑标识，与每次挂载产生的运行实例分开管理。 |
| `provide::<S>(minor)`、`provide_named::<S>(name, minor)` | 声明提供的服务，实际实现由同一次 `apply` 中的 `ctx.provide` 或 `ctx.provide_named` 登记。 |
| `inject::<S>(minor)`、`inject_named::<S>(name, minor)` | 声明必需依赖。主版本一致且实现次版本不低于要求时才能绑定。 |
| `uses_optional::<S>(minor)`、`uses_optional_named::<S>(name, minor)` | 允许查询可选依赖，不因该服务单独变化而重启整个插件实例。 |
| `inject_policy::<P>(minor, value)` | 为依赖传入类型化策略值。`P::Service` 指定服务，`P::merge` 定义多个配置的合并方式。 |
| `inject_with::<P>(minor, value)` | 启用 `wire` 后可用。运行时使用依赖策略，同时将配置写入对象式 `inject`。`false`、`0` 和空字符串保留原值；`null` 仍要求服务就绪，合并时跳过。 |
| `name(text)`、`entry(id)`、`scope(scope)` | 设置 `wire` 清单中的显示名、入口和作用域提示。可见范围以宿主授权为准。 |
| `intercept::<S>(enabled)` | 在 `wire` 清单中声明拦截配置。每次调用的实际策略由 `ctx.intercept::<P>` 传入。 |
| `hooks::<E>()`、`hook_phase::<E>(phase)` | 在 `wire` 清单中声明 Hook 及阶段。只允许裁决和包裹型契约。 |
| `uses_group::<S>(name, minor)` | 将一组服务实现声明为有序依赖，由宿主选择成员。 |
| `emits::<E>()`、`observes::<E>()` | 分别声明发布和监听权限。 |
| `scheduling(policy)` | 可选。含异步服务或异步监听的 SDK 插件默认自适应。使用 `.scheduling(Scheduling::SINGLE)` 保证单实例一次处理一项。 |
| `export_plugin!(manifest, factory)` | 生成 `plugin_manifest()` 和 `register(&mut builder)`，使用 `Config::default()`。 |
| `export_plugin!(manifest, factory, config = T)` | 生成接收配置的 `register(&mut builder, config)`，每次激活调用工厂。 |
| `mounts(child)` | 请求随父插件启用独立子插件。宿主还需要通过 `Target::allow_child` 指定配置和归属。 |
| `Plugin::validate(config)` | 可选的同步配置校验，失败时拒绝本次激活。 |
| `host::register_configured` | 将配置交给装配目标管理。`configured_value` 保留等值配置的实例，`configured` 创建新的配置身份。更新成功后，宿主重新取得换绑后的服务句柄。 |
| `host::register`、`host::register_plugin` | 分别登记同步入口和异步 `Plugin`，两者都会启用内核服务通道。 |

## 3. ctx 的阶段与权限

`ctx` 按插件所处的阶段提供不同能力。启动阶段可登记服务和资源，调用阶段可调用其他服务、派发事件和查询本次调用信息，清理阶段可释放资源。完整列表见 [ctx 方法总表](developer.html#ctx--ctx-methods)。

| 接口 | 可用阶段 | 行为 |
|---|---|---|
| `ctx.instance_id()`、`ctx.plugin_instance()` | 启动、调用、清理 | 取得当前挂载身份。`same_instance` 可判断两个标识是否属于同一次激活。 |
| `ctx.get(S)`、`ctx.get_named::<S>(name)` | 启动、调用、清理 | 返回 `Result<Option<客户端>>`。查询不占执行名额；可选服务未绑定返回 `None`，未获授权返回错误。具名查询不会回退到默认服务。 |
| `ctx.get("memory")` | 启动、调用 | 内置构建需启用 `wire`。启动时仅查询已声明的依赖，调用时还可按授权发现新增服务。未找到可见服务时返回 `Ok(None)`。 |
| `ctx.memory()` 等生成的访问器 | 启动、调用、清理 | 直接取得借用客户端，方法调用时重新检查绑定、权限和并发额度。 |
| `ctx.extend(value)`、`ctx.meta::<T>()` | 派生仅限启动和调用，读取也可在清理阶段使用 | 同一类型返回最近添加的值，不修改父级。不同配置项应使用不同的 Rust 类型。 |
| `ctx.intercept::<P>(value)`、`ctx.resolve_intercept::<P>()` | 启动和调用派生，服务方法内读取 | 将本次调用的策略追加在宿主配置之后，按从外到内的顺序交给 `P::merge`。 |
| `ctx.isolate::<S>(label)` | 启动、调用 | 派生指定服务的隔离视图。`None` 创建新标签，`Some(label)` 在同一装配中共享标签。未绑定时不会回退到父级的同名服务。 |
| `ctx.provide::<S>(value)`、`ctx.provide_named::<S>(name, value)` | 启动 | 登记当前实现，返回 `StartResult`。卸载或启动失败时由内核回收。 |
| `ctx.set::<S>(value)`、`ctx.set_named::<S>(name, value)` | 启动、调用 | 只更新同一登记实例和同一局部挂载。同一实例更新后，新调用读取新值，已开始的调用保留原值；未登记、过期调用或副本工厂会报错。 |
| `ctx.provide_factory::<S>(name, factory)` | 启动 | 由工厂按副本编号创建独立处理对象。单个服务对象不会自动复制为多个副本。 |
| `ctx.plugin(apply)` | 启动、调用 | 在当前实例下挂载局部函数，继承当前权限和并发预算。启动阶段直接返回登记结果，调用阶段用 `.await?` 取得 `Fiber`。 |
| `ctx.child(id)` | 启动 | 保存获准的子插件位置。父插件在本次调用中通过 `slot.mount(ctx).await` 或 `slot.unmount(ctx).await` 提交变更。 |
| `ctx.inject::<D>(apply)` | 启动、调用 | 按依赖启停局部功能。`D` 可为单个服务或最多 8 个服务的元组。空元组表示无需等待，返回方式同 `ctx.plugin`。 |
| `ctx.on`、`ctx.once`、`ctx.on_with_options` | 启动、调用 | 接收载荷或中间件参数。启动阶段返回 `ListenerDisposer`，调用阶段返回 `.await?` 取得的 `Fiber`。 |
| `ctx.on_with_ctx`、`ctx.once_with_ctx`、`ctx.on_with_ctx_options` | 启动、调用 | 回调额外接收监听方上下文，使用监听方自己的权限和隔离标签。 |
| `ctx.emit::<E>(&payload)` | 调用 | 按顺序同步通知，继续执行其余有效监听器，最后按派发顺序报告错误。 |
| `ctx.parallel::<E>(&payload).await` | 调用 | 并发通知，等待所有监听器结束，按派发顺序汇总失败。 |
| `ctx.bail::<E>(&payload)`、`ctx.serial::<E>(&payload).await` | 调用 | 分别同步、异步顺序裁决，遇到首个有效决定或错误时停止。 |
| `ctx.waterfall::<E>(&payload, terminal)`、`ctx.waterfall_async::<E>(&payload, terminal).await` | 调用 | 处理器通过 `step.next()` 调用下一层，可以提前返回或修改结果。 |
| `ctx.subscribe::<E>()`、`ctx.publish::<E>(payload)` | 调用 | 只用于 `dispatch` 为 `emit` 的通知。订阅者读取有界消息历史；即时通知不写入历史，裁决和包裹型 Hook 不允许写入历史。 |
| `ctx.effect(install)` | 启动、调用 | 安装成功后返回 `EffectDisposer`，可在所属实例的调用中调用 `dispose(ctx)` 提前释放。 |
| `ctx.defer`、`ctx.defer_async` | 启动 | 登记同步或异步清理动作。清理阶段不能登记新资源。 |
| `ctx.component()`、`ctx.caller()`、`ctx.scope()`、`ctx.revision()` | 调用 | 分别读取组件名、可选的直接调用方、作用域和本次调用的装配修订。 |
| `ctx.deadline()`、`ctx.cancelled()`、`ctx.replica()` | 调用 | 查询本次时限、取消状态和实际处理副本。 |
| `ctx.with_timeout(duration)`、`ctx.with_payload_bytes(bytes)` | 调用 | 派生下游调用上下文。时限只能缩短，可为复杂参数补充本跳的载荷计量。 |
| `ctx.task_scope()` | 启动、调用 | 创建可选的子任务组，共用实例通道和取消树。服务调用无需手动申请名额。 |

### 3.1 局部挂载与配置

顶层 `inject` 约束整个插件，`ctx.inject` 只管理回调中登记的局部功能。依赖撤回后，已经开始的调用按原绑定完成，服务恢复后重新启用局部功能。局部挂载不能替换父插件的静态导出。运行中新增挂载会提交新的装配修订，当前调用仍使用原视图；需要同时发布多项登记时，应放在同一个回调中。

| 接口 | 行为 |
|---|---|
| `ctx.plugin_configured(config, apply)`、`ctx.inject_configured::<D, _>(config, apply)` | 传入 `PluginConfig::new(raw)`，同步回调获得局部启动上下文和生效配置引用。 |
| `ctx.plugin_async`、`ctx.inject_async`、`ctx.plugin_configured_async`、`ctx.inject_configured_async` | 回调接收局部启动上下文，返回 `Box::pin(async move { … })`；带配置时额外接收 `Arc<C>`。启动阶段由异步装配入口驱动。 |
| `ctx.fiber()`、`ctx.config::<C>()` | 取得可选的局部挂载句柄和当前生效配置快照。独立插件由宿主管理，可能没有局部句柄。 |
| `ctx.registry()` | 当前挂载的直接子登记快照。支持 `size`、`keys`、`values`、`entries`、`get(uid)`、`has(uid)` 查询和 `delete(uid).await` 撤销；新登记需重新读取。 |
| `fiber.uid()`、`state()`、`settled().await`、`last_error()` | 查询挂载标识、状态、当前变更的完成情况和最近一次失败原因。等待依赖时可能返回 `Pending`，其他状态为 `Loading`、`Active`、`Failed`、`Disposed`、`Unloading`。 |
| `fiber.config::<C>()`、`raw_config::<C>()`、`effective_config::<C>()`、`resolve_config(raw)` | 前两者读取原始配置，第三个读取生效配置，最后一个运行解析逻辑但不发布配置。 |
| `fiber.update(value).await`、`update_with(value, no_save).await`、`restart().await` | 更新配置或按现有配置重启。`PluginConfig::resolve` 解析配置，`on_update` 返回 `Update::Accept` 或 `Update::Restart`，`on_commit` 在提交后通知。`no_save` 为 `true` 时跳过保存通知。 |
| `fiber.dispose_async().await`、`dispose()`、`is_disposed()` | 永久撤回该登记及子登记。涉及异步资源和清理组时使用 `dispose_async`。已获准的调用持有旧视图直到结束。 |

<!-- repository-only -->
[配置与启停](../../sdk/tests/fiber_control.rs)　·　[运行期挂载](../../sdk/tests/live_registry.rs)　·　[局部依赖](../../sdk/tests/scopes.rs)
<!-- /repository-only -->

### 3.2 服务与属性

| 接口 | 行为 |
|---|---|
| `ctx.reserve_service::<S>()`、`provide_with_handle::<S>(value)`、`provide_named_with_handle::<S>(name, value)` | 启动时预留、登记服务或具名服务，返回可单独撤回的 `Provision<S>`。 |
| `ctx.provide_checked::<S>(value, check)` | 用检查函数判断依赖是否就绪。检查未通过时，登记的值仍可查询，但依赖该服务的局部功能继续等待。 |
| `provision.state()`、`set(value).await`、`unset().await`、`notify().await`、`dispose().await` | 查询 `Reserved`、`Registered`、`Ready` 或 `Disposed` 状态；可赋值、清空值但保留登记、通知就绪条件变化或永久撤销登记。 |
| `ctx.get_group::<S>(name)` | 按装配顺序返回一组借用客户端，每次调用仍校验绑定和权限。 |
| `#[accessor(key="greeting", version="1.0", value=String)]` | 以 `ctx.accessor::<Greeting>(Accessor::new(...))` 登记，通过 `ctx.greeting().get()` 读取。声明 `writable` 并提供 `with_set` 后支持 `set(value)`。 |
| `#[method(name="timesTwo", mixin="double_sample")]` | 保留原契约方法名，并生成 `ctx.double_sample(...)`，两者使用同一代理。 |
| `#[service(rename_all="camelCase", …)]` | 将 `get_label` 等方法公开为 `getLabel`，单个方法的 `name` 优先。Rust 调用仍写 `get_label`。 |
| `#[method(scoped_mixin="label")]`、`ctx.mixin::<S>(value, &["label"])?` | 内置 Rust 插件在登记服务时启用指定别名。返回的 `Mixin` 调用 `dispose` 后只撤销别名，完整服务仍可使用。 |

<!-- repository-only -->
[可撤销服务](../../sdk/tests/provisions.rs)　·　[服务组](../../sdk/tests/groups.rs)　·　[属性与方法别名](../../sdk/tests/accessors.rs)
<!-- /repository-only -->

使用未声明服务的便捷访问器也不能绕过授权。对未列入顶层 `inject` 的可选服务，宿主可在注册后调用 `builder.allow_lookup::<S>("consumer")`。宿主的 `Target::isolate` 控制父级服务继承，与插件内部 `ctx.isolate` 的作用范围不同。

### 3.3 资源、定时器与日志

| 接口 | 行为 |
|---|---|
| `ctx.effect_async(label, install).await` | 等待安装并登记异步清理动作。失败或取消不会留下空登记；安装函数应保证返回清理函数前的中间步骤可取消。 |
| `ctx.effect_group(label)`、`ctx.get_effects()`、`fiber.get_effects()` | 创建清理组或查看资源登记。有效监听项按事件名显示为 `ctx.on("事件名")`，一次性监听在执行前移除。启动阶段直接返回组句柄，调用阶段用 `?` 取出。通过 `group.defer` 和 `defer_async` 登记，各项按逆序执行一次。 |
| `group.info()`、`group.dispose().await` | 查看清理项或提前释放。放弃等待后，后续清理继续原操作。 |
| `ctx.timeout(callback, delay)`、`interval(callback, delay)` | 启动阶段按 `Duration` 安排一次或重复执行，通过 `Timer::dispose` 撤销。宿主须先设置 `builder.async_task_executor`。等待时不占服务执行名额。 |
| `ctx.debounce(callback, delay)`、`throttle(callback, delay, no_trailing)` | 启动阶段登记，通过返回对象的 `trigger(value)` 触发，`dispose()` 停止。 |
| `ctx.timeout(delay).await`、`sleep(delay).await`、`interval(delay)?.next().await` | 在调用中等待，遵守当前调用的取消和时限。在途服务调用仍保留名额。 |
| `ctx.logger()`、`ctx.log_exporter` | 通过 `named` 选择名称，按 `debug`、`info`、`warn`、`error` 输出。通过 `ctx.extend(Logging::new(level, sink))` 设置作用域输出，启动时可登记额外输出。 |

<!-- repository-only -->
[清理与取消](../../sdk/tests/effects.rs)　·　[定时器](../../sdk/tests/timers.rs)　·　[日志](../../sdk/tests/logger.rs)
<!-- /repository-only -->

## 4. 事件与 Hook

事件契约声明 `topic`、`version`、`dispatch` 和 `payload`。裁决及包裹型 Hook 还要声明 `result`，异步 `waterfall` 需增加 `asynchronous = true`。派发方式是契约的一部分，不能由调用方临时改成单向通知。

```rust
#[event(topic = "flow/check", version = "1.0", dispatch = "bail",
        payload = String, result = i32)]
struct Check;

// 监听方在 apply 中登记。Some(0) 是有效决定。
ctx.on::<Check>(|text| Ok(text.is_empty().then_some(0)))?;

// 调用方在服务方法内使用。
let decision = ctx.bail::<Check>(&text)?;
```

发布方和监听方分别通过 `Manifest::emits` 和 `Manifest::observes` 声明权限。异步处理器返回 `Box::pin(async move { ... })`。包裹型 Hook 的 `step.payload` 提供原输入，`step.next()` 每层只能调用一次；不调用 `next()` 时，本层返回值直接返回给调用方。

通过 `ctx.with_receiver(value)` 传入事件接收对象，监听方用 `ctx.receiver::<T>()` 读取。`ctx.filter(predicate)` 可筛选监听方，`EventOptions` 支持 `prepend`、`once` 和 `global`。`ctx.on_global` 跳过接收方筛选，但仍须满足授权和并发限制。`ctx.events().dispatch::<E>()` 返回当前回调的快照，已撤销的回调不会恢复。

启动时和运行中调用 `ctx.on_with_options` 或 `ctx.on_with_ctx_options` 均可传入布尔值、`ListenerOptions` 或包含 `global` 的 `EventOptions`。布尔值只设置 `prepend`。使用默认配置时可直接调用 `ctx.on`。若原代码传入无类型的 `Default::default()`，应明确写为 `ListenerOptions::default()` 或 `EventOptions::default()`。

## 5. 构建与互操作

默认使用类型化调用，不需要 JSON。启用 Cargo 特性 `wire` 后开放以下接口：

| 接口 | 用途 |
|---|---|
| `plugin_json(&manifest, package, version)` | 导出插件清单。保留原服务键和方法名，按单个键或数组输出 `provide`。仅必需依赖写入顶层 `inject`，可选依赖列入 `contracts.inject`。 |
| `policy::plugin(value)`、`policy::product(value)` | 分别解析插件能力和产品预算。插件不能通过清单提高产品额度。 |
| `Envelope::decode`、`encode`、`validate` | 读取、写出和校验消息信封。 |
| `ReceivedEnvelope::decode(bytes)` | 为需要按消息类型分流的宿主解析一次信封。`message()` 提供只读视图，`wire_len()` 保留原始字节数。 |
| `Endpoint::receive_decoded(frame, options)` | 按原有规则检查对端、修订、契约、授权和时限，使用 provider 的同一条并发通道。 |
| `Endpoint::receive_callback_decoded(frame, options, parent)` | 检查反向调用是否属于当前请求的 `Parent`，并继承其时限。 |
| `Endpoint::cancel_decoded(frame)` | 核对对端、修订、请求编号和版本后，向仍在处理的请求发送取消通知。 |
| `request.check_service::<S>()` | 校验请求类型、服务键、方法名及主次版本。实例名和身份仍由宿主绑定。 |
| `event.check_event::<E>()`、`hook.check_hook::<E>(phase)` | 校验消息类型、契约名、版本和 Hook 阶段，拒绝把裁决型 Hook 当作普通通知。 |
| `request.check_cancel(&cancel)` | 核验原发送方、作用域、修订、版本及请求标识。连接身份由宿主验证。 |
| `request.check_response(&reply)` | 校验应答类型、请求编号和契约版本。连接身份、作用域及调用是否已结束由宿主检查。 |

导出时要求方法清单与契约版本一致。重复登记同一绑定、同一服务键混用必需和可选声明、或使用无法映射到宿主的策略时，会返回错误。插件包版本使用三段数字，契约版本使用两段数字。

[插件清单 Schema](manifest.schema.json)　·　[并发 Schema](scheduling.schema.json)　·　[信封 Schema](envelope.schema.json)　·　[provider](examples/plugin.json)　·　[调用方](examples/consumer.json)

### 5.1 双向服务通道

需要双向调用且参数、结果可序列化的契约，在 `#[service]` 中增加 `wire`。宿主从已有服务句柄创建 `Endpoint::<MemoryService>::bind(handle, local, peer, &["search"])`，通过 `grant()` 导出获准的方法和参数个数。远端使用 `Remote::<MemoryService>::new(local, peer, exchange)` 作为本地服务实现。`Exchange` 负责收发消息、关联应答和传递取消请求。

服务契约可以同时包含同步和异步方法，SDK 通过 `WireService::SYNC_METHODS` 标明同步方法。异步方法由 `Exchange::exchange` 处理；同步方法还需要宿主实现 `Exchange::drive`，未实现时会在发送前返回不支持。AIOS 节点宿主在 Tokio 多线程运行时中支持同步回调，单线程宿主应使用异步方法。带 `wire` 的事件可通过 `#[event(..., wire)]` 和原有的 `emits`、`observes` 声明供宿主发现。

JS 宿主通过 `routeServices` 选择受管服务，并在 `route.ctx` 下挂载调用方。本章示例中的插件通过 `ctx.memory.search(query)` 发起查询。Rust 宿主通过 `receive` 接收请求、`cancel` 接收取消申请、`close` 等待退出，并通过 `receive_callback` 检查反向调用的父请求。Rust 调用中可用 `ctx.request_id()` 读取请求编号，JS 使用 `currentCall()` 读取调用信息。

[JS/TS 接入](../../sdk/cordis/README.md)　·　[Rust 端点示例](../../sdk/examples/cordis_bridge.rs)　·　[双向调用示例](../../sdk/cordis/examples/roundtrip.mjs)

### 5.2 同一 JS 宿主的插件互调

同一 JS 运行环境中的两个插件可以通过 `routeLocalServices` 调用。宿主为目标插件绑定一个 `AdmissionService` 端点，端点使用同一连接的 `Remote<AdmissionService>` 回调，只开放 `run` 方法。目标插件的并发声明和产品预算配置在端点所属实例上，同一实例的多个服务应共用该端点。

调用时，JS 保存本次调用的原始对象，向 Rust 提交一次性标识。请求进入通道并取得名额后，Rust 通过原连接回调 JS。JS 校验父请求和标识，执行获准的方法，完成后答复 Rust，再由 JS 将原返回值或异常交给调用方。排队和过载由现有通道处理。该模式适用于异步方法，不能代理同步返回或需要跨请求保存的流。

[宿主装配示例](../../sdk/examples/cordis_load.rs)　·　[受管调用方](../../sdk/cordis/examples/burst.mjs)

### 5.3 可信宿主的专用通道

Rust 宿主在开放调用前，通过 `Endpoint<AdmissionService>::delegate_local(key, version, methods)` 申请独占使用一条通道。宿主根据插件声明和产品预算计算额度；申请失败时，JS 侧不能自行创建同等额度。尚未发出授权且通道可用时，可以继续逐次调用。

| 接口 | 宿主职责 |
|---|---|
| `LocalGrant::grant()` | 通过已认证的宿主连接发送一次授权，绑定插件、作用域、装配版本和方法列表。 |
| `LocalGrant::revoked()` | 与接收回执一同等待。触发后通知持有方停止接收新调用。 |
| `routeLocalServices(ctx, {local, peer, grant, signal, release})` | 在返回的 `route.ctx` 下挂载调用方。所有获准方法共用同一额度。连接丢失或授权撤回时触发 `signal`。 |
| `route.load()`、`route.close()` | 查看当前计数，或停止准入、取消等待、通知运行中的处理器并等待实际结束。`release` 只提交一次最终回执。 |
| `LocalGrant::check_receipt(bytes)`、`drained(bytes)` | 前者只校验，后者消费授权、核对计数并交回通道。回执错误时保留隔离，避免两个执行方重复使用额度。 |
| `LocalGrant::worker_exited()` | 监督端确认工作进程已退出时解除占用。断开连接本身不足以证明执行已经停止。 |

受管宿主在 `LocalGrant` 中指定 `backpressure: true`，允许等待发送。`route.load()` 同时报告 `backpressured` 和 `peakBackpressured`。收回授权前，宿主检查运行数、缓冲数、等待发送数均为零。适用条件、限制和计数方式见[插件并发控制](channels.md)。

### 5.4 事件索引

Rust 宿主在当前装配版本首次分发事件时建立主题索引，版本切换后重建索引。每次分发仍按当前授权和订阅关系执行。JS 适配器的可选索引及启用条件见 [JS 宿主接入](../../sdk/cordis/README.md)。

## 6. 支持边界

- `export_plugin!` 提供进程内 Rust 插件入口。独立动态库插件须使用宿主提供的构建兼容检查；`plugin.json` 不能保证不同 Rust 工具链之间的 ABI 兼容。
- 接入 JS/TS 插件时，适配层须保留服务的返回值和 Hook 的控制语义。需要返回值或 `next()` 的 Hook 不能降级为单向通知。详见[兼容范围](compatibility.md)。
- 只有经过内核通道或接入该通道的适配器调用才受并发控制。内核不会拦截插件自行创建的线程、直接网络请求或原运行时内部的直接调用。
