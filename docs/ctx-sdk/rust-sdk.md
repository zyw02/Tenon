# Rust 插件 SDK 与 manifest 接口基线

[AIOS 插件开发规范](README.md)　/　SDK 0.4.0　/　manifest 0.2　/　2026-12-22

**插件作者声明一次能力，在 apply 中登记实现。** SDK 根据声明和共享契约生成 plugin.json、服务客户端和宿主入口。宿主在装配时核对清单、授权和运行条件。插件调用服务时只传业务参数。

清单导出使用 wire 特性下的 plugin_json。已交付的入口、返回值及限制见 [SDK 0.4.0 发布规范](release-api.md)和[并发控制](channels.md)。原版 DSH 插件沿用 DSH v0.3.0-rc.4 的导出和 ctx，适配层负责读取声明。

## 1. 接口分工

| 维护方 | 输入 | 决定的内容 |
|---|---|---|
| 契约维护方 | 共享契约包 | 服务键、方法签名与版本，事件名、参数和派发方式，Hook 可修改的内容及返回规则 |
| Rust 插件作者 | manifest()、Plugin::apply | 提供和依赖哪些服务、收发哪些事件、参与哪些 Hook，以及实际的服务实现和回调 |
| SDK 构建工具 | 插件声明、契约包、Cargo 包信息 | 生成 plugin.json、类型化客户端和进程内入口。二进制兼容信息由独立动态库构建流程管理 |
| 产品集成方 | 装配配置与授权 | 选择实现、指定作用域和权限，分配并发、排队、时限及副本预算 |

**清单声明能力范围，ctx 登记本次实例的实际能力。** 服务需要同时满足清单声明、宿主授权和实例登记才可生效。事件的发布方与监听方分别声明权限，双方无需互相依赖。

## 2. Rust 插件入口

统一入口从 plugin_sdk::prelude 引入。每个逻辑插件提供一份静态声明和一个实例工厂。启动时由宿主调用 apply。

| 接口 | 调用方 | 约定 |
|---|---|---|
| `fn manifest() -> Manifest` | SDK 构建工具 | 同一构建输入生成相同声明。只引用契约和静态元数据，不启动插件、不申请运行资源 |
| `export_plugin!(manifest, factory)` | 插件包入口 | 关联声明函数与无参实例工厂。工厂返回实现 Plugin 的新对象。本版生成进程内 plugin_manifest 和 register 入口 |
| `type Config` | SDK 配置解析器 | 沿用 Config 的含义。无配置时使用 ()。配置不合法时不进入 apply |
| `async fn apply(&self, ctx: &mut Ctx<'_, Setup>, config: &Self::Config) -> Result<()>` | 宿主 | 每次激活执行一次。通过 ctx 登记服务、监听器和清理动作。启动失败时撤销本次登记 |

集成方调用 plugin_json 导出清单并随包交付。目标宿主加载前读取随包提供的清单，校验目标平台、构建标识和契约版本。不得为了查看清单而预先执行待加载动态库中的插件代码。

### 2.1 共享契约包

以下示例与 [原有 DSH/Cordis 插件兼容示例](README.md#32-接入现有-dshcordis-插件兼容对照)使用同一组名称。服务方法用 Rust 签名表达调用方式。示例中的 run 和 prepare 均为异步方法，text/indexed 是同步通知。

```rust
use plugin_sdk::prelude::*;

#[service(key = "text.normalize", version = "1.0", accessor = "text_normalizer")]
pub trait TextNormalizer {
    async fn run(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String>;
}

#[service(key = "text.index", version = "1.0", accessor = "text_index")]
pub trait TextIndex {
    async fn prepare(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String>;
}

#[event(topic = "text/indexed", version = "1.0", dispatch = "emit", payload = String)]
pub struct TextIndexed;
```

service 宏为每个接口生成服务标记、客户端和 ctx 扩展 trait。以 TextNormalizer 为例，标记为 TextNormalizerService，客户端为 TextNormalizerClient。导入契约包的扩展 trait 后即可使用 ctx.text_normalizer()。访问器名称只在 Rust 代码中使用。适配层始终使用声明中的 text.normalize 和 run。

事件标记 TextIndexed 保留独立的类型身份，事件载荷为 String。两个事件即使使用相同的载荷类型，也不能相互替代。

### 2.2 插件声明与实现

text-index 提供 text.index，依赖 text.normalize，同时发布 text/indexed。下列示例从 text_contracts 引用上一节生成的类型。生成结果见[完整清单](manifest.md#2-从-rust-声明生成清单)。

```rust
use plugin_sdk::prelude::*;
use text_contracts::*;

fn manifest() -> Manifest {
    Manifest::new("text-index")
        .provide::<TextIndexService>(0)
        .inject::<TextNormalizerService>(0)
        .emits::<TextIndexed>()
}

struct IndexPlugin;
struct Indexer;

impl Plugin for IndexPlugin {
    type Config = ();

    async fn apply(&self, ctx: &mut Ctx<'_, Setup>, _: &Self::Config) -> Result<()> {
        ctx.provide::<TextIndexService>(Indexer)?;
        Ok(())
    }
}

impl TextIndex for Indexer {
    async fn prepare(&self, ctx: &Ctx<'_, Call>, text: String) -> Result<String> {
        let result = ctx.text_normalizer().run(text).await?;
        ctx.emit::<TextIndexed>(&result)?;
        Ok(result)
    }
}

export_plugin!(manifest, || IndexPlugin);
```

声明中的 0 是服务次版本。主版本 1 和键名来自服务类型。provider 声明实现 1.0，调用方要求至少 1.0 且主版本相同。构建工具核对所用方法在声明的版本中是否存在。服务处理函数接收的 ctx 由 SDK 绑定，客户端调用 run 时只需传入 text。

## 3. 声明、登记与调用的对应关系

S 为服务标记，E 为事件标记，H 为 Hook 标记。P 为 ServicePolicy，P::Service 指向目标服务，P::Value 是调用方的配置类型。Manifest 的声明方法返回 Self，可串联使用。版本参数为 u16 类型的次版本号。各项操作的返回值见 [ctx 接口规范](developer-api.md#5-rust-sdk)。

| Rust 静态声明 | plugin.json 生成结果 | 插件实际使用 |
|---|---|---|
| `Manifest::new(id)` | id。entry 默认与 id 相同，scope 默认 local | 宿主按逻辑入口挂载，另行分配实例标识 |
| `.name(display_name)`、`.entry(entry)`、`.scope(scope)` | 分别为 name、entry、scope | 声明显示名、逻辑入口和作用域提示。实际范围由宿主核定。支持 Scope::Local 和 Scope::Inheritable |
| `.provide::<S>(minor)` | provide 与 contracts.provide | apply 中用 `ctx.provide::<S>(value)` 登记服务 |
| `.inject::<S>(min_minor)` | inject 与 contracts.inject | 整个插件等待服务就绪，再通过生成的访问器调用 |
| `.inject_with::<P>(min_minor, metadata)` | 对象形式的 inject 与 contracts.inject | 保留该服务的调用方配置，按原顺序参与 intercept 合并 |
| `.intercept::<S>(enabled)` | intercept 中服务键对应的布尔值 | 声明使用该服务的调用方配置。运行时由 `ctx.intercept::<P>(config)` 传入配置 |
| `.uses_optional::<S>(min_minor)` | 只写 contracts.inject | `ctx.get(S)?` 查询一次，或 `ctx.inject::<S>(callback)?` 按依赖启停局部功能 |
| `.provide_named::<S>(name, minor)` | provide 与 contracts.provide 的 name | `ctx.provide_named::<S>(name, value)` |
| `.inject_named::<S>(name, min_minor)`、`.uses_optional_named::<S>(name, min_minor)` | contracts.inject 的 name。仅前者写入顶层 inject | `ctx.get_named::<S>(name)` |
| `.uses_group::<S>(name, min_minor)` | inject 与 contracts.inject，multiple 为 true | 通过 `ctx.get_group::<S>(name)?` 按产品指定顺序取得客户端向量。未配置成员时为空，选定的成员均须可用 |
| `.emits::<E>()`、`.observes::<E>()` | emits、observes 中的 topic 与 version | 按契约发布或监听。订阅同步通知用 ctx.on 或 ctx.once |
| `.hooks::<H>()`、`.hook_phase::<H>(phase)` | hooks 中的 hook、version 和可选 phase | 通过 `ctx.on::<H>(handler)` 参与 Hook。动作 provider 按契约触发 |
| `.mounts(child_id)` | children | 宿主授权后用 ctx.child 取得子插件位置，调用期间用 mount 和 unmount 管理 |
| `.reserves_exclusively(resource_id)` | exclusiveResources | 宿主在激活前核验独占资源，退出时释放 |
| `.scheduling(policy)` | 可选的 scheduling | 控制单个处理对象允许的并发和可复制性。普通服务仍通过 ctx.provide 登记 |

**依赖范围**　顶层 inject 列出的服务尚未就绪时，整个插件等待。仅出现在 contracts.inject 中的服务可以暂时不可用。后者允许插件申请访问，不决定是否持续跟踪依赖。

| 使用方式 | 依赖记录归属 | 依赖撤回和恢复时 |
|---|---|---|
| 顶层 inject 声明必需依赖 | 插件实例 | 停用整个插件。恢复后按有效配置重新启动 |
| ctx.get 查询一次 | 本次查询与调用 | 不建立持续依赖。下次重新解析，不因此重启插件 |
| ctx.inject 登记局部功能 | 该次登记返回的 Fiber | 只撤销局部 ctx 内的监听、服务和清理登记。恢复后重新执行该回调，父插件不重新执行 apply |

SDK 在插件激活时区分后两种用法。不得将每条可选访问声明直接转换为父插件的持续依赖。局部功能只能使用父插件已经声明且获准的能力。挂载其他插件仍须声明 children 并获得宿主授权。

**授权范围由宿主核定。** provider 按共享契约导出方法，调用方按所使用的契约接口声明所需方法。只使用部分方法时，契约包可提供限定了方法范围的客户端。SDK 生成对应的 methods，宿主逐项授权。不能仅凭拿到一个客户端就调用同一服务的其他方法。

## 4. 运行时约定

### 4.1 服务调用与事件派发

| 契约行为 | 调用方式 | 宿主必须保留的行为 |
|---|---|---|
| 同步方法 | 客户端直接返回 Result | 返回前取得结果或明确失败 |
| 异步方法 | 客户端返回 Future | 按请求关联结果、超时和取消。处理方收到本次调用的 ctx |
| 流式方法 | 保留在原运行时或使用专用适配器 | 通用异步 JSON 代理不转发流 |
| emit、parallel | ctx.emit 或 ctx.parallel | emit 同步进入回调，汇总同步错误。parallel 等所有分支完成 |
| bail、serial | ctx.bail 或 ctx.serial | 按序裁决。bail 同步返回，serial 逐个等待 |
| waterfall | ctx.waterfall | 每层决定是否调用 next，接收后续执行结果。同步链保持同步 |
| 可稍后消费的主题 | ctx.publish、ctx.subscribe | 写入历史后返回消息序号，各订阅者独立读取 |

方法名列表只用于核验调用范围。同步、异步和流式行为由共享契约定义。事件和 Hook 同样按名称与版本找到契约。宿主不能从 scheduling.execution 或函数名称推断返回方式。

### 4.2 回调与撤销

| 登记操作 | 回调 | 撤销 |
|---|---|---|
| ctx.inject 和 ctx.plugin | 局部启动 ctx，可选配置。调用时新增登记需等待本次变更生效 | Fiber::dispose_async。只有同步清理时也可用 dispose |
| ctx.on、ctx.once | 事件载荷或中间件参数。使用 on_with_ctx 时另接收调用 ctx | 启动阶段取得 ListenerDisposer，调用阶段等待取得 Fiber |
| ctx.effect | 返回同步清理动作 | EffectDisposer::dispose(ctx)，或由所属挂载自动清理 |
| ctx.effect_async、ctx.effect_group | 异步安装或登记一组同步和异步清理动作 | EffectGroup::dispose().await，自动清理可继续未完成的动作 |
| ctx.defer、ctx.defer_async | 清理动作接收 Cleanup ctx | 仅启动阶段登记，不返回独立句柄 |

撤销后不允许新调用进入。旧调用持有的资源在调用结束后释放。不得把一次调用借用的 ctx 保存到共享服务对象中。

### 4.3 并发声明与服务工厂

含异步服务方法或异步监听器的插件可省略 `scheduling`，默认使用自适应并发。需要顺序处理的插件使用 `Scheduling::SINGLE`，存在硬上限时可声明 Limited。只有能够创建多个等价对象的服务才登记工厂。

| Scheduling 字段 | SDK 取值 | 显式 `Scheduling::default()` |
|---|---|---|
| concurrency | Concurrency::Single、Limited(NonZeroUsize)、Unlimited | Single |
| replication | Replication::Singleton、Stateless、Keyed | Singleton |
| execution | Execution::Local、Async、Cpu、Blocking | Local |

当前通用入口支持 Local、Async，Cpu 和 Blocking 由宿主拒绝。清单生成时将 Limited(n) 写为 {"limited": n}，其余枚举用对应的小写值。n 必须在目标平台可表示且不超过 4,294,967,295。Local 仅支持 Single。选择 Async 不改变服务方法的返回类型。JSON 示例与约束见[插件并发声明](manifest.md#3-插件并发声明)。

| 插件能力 | 清单声明 | 登记方式 |
|---|---|---|
| 含异步入口时自适应 | 省略 scheduling | `ctx.provide::<S>(value)?` |
| 单对象串行 | `scheduling = Scheduling::SINGLE` | `ctx.provide::<S>(value)?` |
| 同一对象最多同时处理 8 项异步调用 | concurrency 为 {"limited": 8}，execution 为 async，replication 默认 singleton | 仍用 `ctx.provide::<S>(value)?` |
| 多个等价对象各自串行 | concurrency 为 single，replication 为 stateless，execution 为 async | `ctx.provide_factory::<S>(None, factory)?` |

下面的声明允许一个对象同时处理最多 8 项异步调用。产品可以进一步降低实际并发上限。

```rust
fn allow_eight_calls(declaration: Manifest) -> Manifest {
    declaration.scheduling(Scheduling {
        concurrency: Concurrency::Limited(std::num::NonZeroUsize::new(8).unwrap()),
        execution: Execution::Async,
        ..Scheduling::default()
    })
}
```

实例工厂创建插件，服务工厂只创建处理对象。服务工厂接收副本序号，返回一个新的服务实现。增加处理对象不重复执行 apply，也不重复登记监听器、定时器或子插件。并发度不等于线程数。插件无需申请线程、选择队列、提交调度任务或自行决定副本数。

服务调用、事件和 Hook 经过内核的交付入口时，由宿主关联调用身份、时限和取消信号。Rust SDK 和统一插件适配层遵守同一套准入规则。外部宿主内部直接调用的对象不自动经过该入口。

## 5. 原型验收条件

| 检查项 | 通过条件 |
|---|---|
| 声明与生成 | 同一次构建生成的服务、版本、方法、依赖和事件与插件类型声明一致。未登记必需的导出服务，候选实例不得生效 |
| 原生与跨宿主调用 | 同一契约在两侧保持原始键名、参数顺序、返回及错误行为。外部插件不增加必填参数 |
| 依赖变化 | 服务从就绪到撤回再恢复。仅使用 ctx.get 的插件和使用 ctx.inject 的父插件各执行一次 apply。局部回调激活两次，中间撤销一次。恢复后同一事件只通知该监听器一次 |
| 事件和 Hook | 未获授权的发布、监听或控制返回 permission_denied。缺少相应派发行为返回 unsupported。裁决不能降级为通知 |
| 监听器异常 | 依次登记 A、B，A 同步抛错。emit 仍须执行 B 一次，并在结束后按派发顺序报告全部同步错误 |
| 生命周期 | 停用后旧客户端不能发起新调用，已接纳的调用按原绑定结束。清理动作至多执行一次，候选失败保留可用的旧绑定 |
| 缺省并发 | 省略插件并发声明时，对同一对象最多同时交付一次。产品也未配置预算时，仍须执行[缺省策略](manifest.md#4-产品运行配置) |
| 并发上限 | 单对象限制 8，产品上限先取 16 再取 4。发出 16 次异步调用并暂时阻止返回，等待容量充足时分别应有 8、4 次进入处理函数，其余排队 |
| 多副本 | 只通过工厂创建新对象。同一实例下多个服务共用额度。副本调整不重复启动插件 |

完整的权限和错误规则见[清单校验](manifest.md#5-格式与组合校验)及[通信协议](protocol.md)。
