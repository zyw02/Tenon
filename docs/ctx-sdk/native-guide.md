# 现有 Rust 接口使用指南

[AIOS 插件开发规范](README.md)　/　仓库接口

插件开发统一使用 [plugin-sdk](handbook-plugins.md)。本页面向宿主开发者，说明 aios-kernel 的底层接口与动态库 ABI。插件作者无需直接引用这些底层模块。

## 接入对照

| 能力 | SDK 0.4.0 与底层接口 |
|---|---|
| 声明与打包 | Manifest::provide、inject、uses_optional、provide_named、inject_named 和 scheduling 都可直接调用。wire 特性提供 plugin_json |
| 服务调用 | 使用 ctx.get 或契约生成的访问器。底层的 with_dependency 系列继续承担单次调用与借用检查 |
| 局部启停 | SDK 注册入口开启可选依赖的局部跟踪，ctx.inject 返回 Fiber。隔离同名服务使用 ctx.isolate |
| 同步通知 | SDK 的事件宏启用按序汇总同步错误。存量普通 Topic 保留原错误处理方式 |
| 并发 | [声明与预算](channels.md)在接收端合并。存量宿主可继续通过 Manifest::scheduled 安装已解析的策略 |
| 动态库 | [原有动态库 SDK](../../native/dylib/sdk/src/lib.rs)沿用 export! 与 start、call、stop。进程内 export_plugin! 不生成跨库 ABI |

内置服务的 Api 要求 Send 和 Sync，异步调用返回的 ServiceFuture 要求 Send。现有动态库入口以可变借用调用单个实例。宿主须分别核验这些约束，不能仅凭清单中的并发数把串行对象改为并发调用。

### 原型复核方法

先在仓库根目录校验 0.1 和 0.2 清单的读取与兼容规则，再核对普通服务、服务工厂与产品预算的组合。清单检查需要 Node.js 和 Ajv 8。

```sh
node --test verification/concurrency/manifest.test.mjs
cargo +1.98.1 test --locked --manifest-path verification/concurrency/Cargo.toml \
  --all-features --test sdk_manifest
```

对照[原型验收条件](rust-sdk.md#5-原型验收条件)时还需单独检查以下行为。上述命令不覆盖这三项。

| 检查对象 | 操作 | 观测点 |
|---|---|---|
| 可选依赖 | 按就绪、撤回、恢复的顺序改变服务。分别直接声明可选依赖和把必需依赖放在子插件上 | 分别记录父插件与局部功能的启动次数，确认恢复后无重复监听 |
| 事件异常 | 对同一事件依次登记两个监听器。第一个返回错误，第二个记录调用次数 | 第二个是否收到事件，调用方能否取得全部同步错误 |
| 并发上限 | 同时发出 16 次异步调用，先让已进入的调用等待。分别检查未配置通道、宿主默认通道和插件显式声明三种路径 | 从 load() 读取 running、queued、ready_replicas。没有服务池时直接统计处理函数进入次数。解除等待后逐个核对结果和名额回收 |

## 1. 内置组件

在宿主项目中引用 [aios-kernel](../../Cargo.toml)。定义服务类型与版本，通过 Manifest 声明服务并注册工厂。调用方只能借用已声明且获授权的依赖。

```rust
use aios_kernel::{AssemblyError, KernelBuilder, Manifest, Service, ServiceId};

struct Limit;
impl Service for Limit {
    const ID: ServiceId = ServiceId { name: "demo.limit", major: 1 };
    type Api = u32;
}

fn register(builder: &mut KernelBuilder) -> Result<(), AssemblyError> {
    builder.register(Manifest::new("limits").provide::<Limit>(0), |ctx| {
        ctx.provide::<Limit>(Box::new(32))
    })?;
    builder.register(Manifest::new("reader").inject::<Limit>(0), |ctx| {
        let limit = ctx.with_dependency::<Limit, _>(|value, _| *value)?;
        assert_eq!(limit, 32);
        Ok(())
    })
}
```

将上述代码保存为 limits.rs，并在文件末尾添加以下入口。

```rust
fn main() {
    let mut builder = KernelBuilder::new();
    register(&mut builder).unwrap();
    let kernel = builder.build();
    let prepared = kernel.prepare("app", &["limits", "reader"]).unwrap();
    kernel.commit(prepared).unwrap();
    let limits = kernel.service::<Limit>("app").unwrap();
    let value = limits.call(|value, _| *value).unwrap();
    println!("{value}");
}
```

在仓库根目录执行以下命令。示例使用 Rust 1.98.1。成功时输出 32。

```sh
export RUSTUP_TOOLCHAIN=1.98.1
export CARGO_TARGET_DIR="$PWD/target/ctx-guide"
cargo build --locked --lib
rustc --edition=2024 limits.rs \
  --extern aios_kernel="$CARGO_TARGET_DIR/debug/libaios_kernel.rlib" \
  -o "$CARGO_TARGET_DIR/limits"
"$CARGO_TARGET_DIR/limits"
```

### 现有 ctx 接口

下例直接使用内核接口。内置组件用 Manifest::provide 和 Manifest::inject 声明服务与必需依赖，用 ctx.with_dependency 访问服务。独立子插件通过 Manifest::mounts 声明，由宿主用 Target::allow_child 授权。使用 [plugin-sdk 0.4.0](release-api.md) 编写同进程插件时，可直接使用生成的服务客户端，并通过 ctx.inject 挂载依赖就绪后才启用的局部功能。

同步事件可在 StartContext 中用 ctx.on 或 ctx.once 登记，在 CallContext 中用 ctx.emit 派发。通过 StartContext::events 取得的事件句柄可以在实例生效后独立派发事件。发布方和监听方须分别在 Manifest 中调用 emits 和 observes 声明权限。内置组件在启动阶段用 ctx.provide 登记服务对象。原有的 provides、requires、publish、publish_named 和 publish_replicas 继续可用。异步主题仍通过 ComponentEvents::publish 发布。

| 入口 | 可用操作 |
|---|---|
| [Context](../../src/context.rs) | scope、component、activation_revision、same_instance。用于识别实例，持有该值不会授予服务访问权 |
| [StartContext](../../src/service.rs) | provide、with_dependency、on、events、defer、spawn_on_activation_async。用于登记服务、监听、清理和待启动的任务 |
| [CallContext](../../src/service.rs) | caller、revision、setting、with_dependency_async、emit、spawn_task_async。按本次调用的装配视图访问依赖 |
| [TaskContext](../../src/task.rs) | is_cancelled、wait、with_services_async。以任务所属实例的身份申请独立调用 |
| [ComponentEvents](../../src/message.rs) | emit 同步执行监听器，publish 写入消息历史，subscribe 和 subscribe_lifecycle 分别订阅主题及生命周期变更 |

宿主可通过 KernelBuilder 的 kernel_call_limit 和 scope_call_limit 设置顶层调用上限。达到上限时立即返回错误。沿本次调用访问依赖时沿用原有额度。异步后台任务需要宿主配置 async_task_executor。参见[共享执行器示例](../../examples/task_scheduling.rs)。

### 内置插件的并发调度

宿主在 aios-kernel 依赖中启用 `scheduling` 后，可为 provider 配置有界调用通道。普通插件原样登记对象。示例只需在上文 main 函数内、builder.build() 之前加入以下宿主配置。

```rust
let limits = aios_kernel::ChannelLimits::new(
    std::num::NonZeroUsize::new(8).unwrap(),
    aios_kernel::QueueLimits::new(64, 1_048_576).unwrap(),
);
builder.service_channel("limits", limits);
```

宿主也可用 `builder.default_service_channel(limits)` 设置未指定专用规则的 provider。服务方法仍使用 `call`、`call_async` 或 `with_dependency_async`。内核按 provider 共享名额，自动区分调用插件。上例没有声明可重入，单个处理对象每次只接收一项工作，8 是产品上限。

多副本服务另行声明可复制性并登记工厂。下面的示例可独立保存为 scheduled.rs。

```rust
use aios_kernel::{Concurrency, KernelBuilder, Manifest,
    QueueLimits, Replication, Service, ServiceId, ServiceSchedule};
use std::{num::NonZeroUsize, time::Duration};

struct Parser;
impl Service for Parser {
    const ID: ServiceId = ServiceId { name: "demo.parser", major: 1 };
    type Api = usize;
}

fn n(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

fn main() {
    let queue = QueueLimits::new(128, 1 << 20).unwrap();
    let policy = ServiceSchedule::new(
        Concurrency::Single, Replication::Stateless, n(1), n(4), queue,
    ).unwrap().with_replica_range(n(1), n(4)).unwrap()
        .with_timeout(Duration::from_secs(2));
    let mut builder = KernelBuilder::new();
    builder.register(Manifest::new("parser").provide::<Parser>(0).scheduled(policy), |ctx| {
        ctx.provide_factory::<Parser>(None, |index| Ok(Box::new(index)))
    }).unwrap();
    let kernel = builder.build();
    kernel.commit(kernel.prepare("app", &["parser"]).unwrap()).unwrap();
    let service = kernel.service::<Parser>("app").unwrap();
    let slot = service.call(|api, ctx| {
        assert_eq!(*api, ctx.replica());
        *api
    }).unwrap();
    assert_eq!(slot, 0);
    assert_eq!(service.load().unwrap().unwrap().ready_replicas, 1);
}
```

```sh
export CARGO_TARGET_DIR="$PWD/target/ctx-guide"
cargo +1.98.1 build --locked --lib --features scheduling
rustc +1.98.1 --edition=2024 scheduled.rs \
  --extern aios_kernel="$CARGO_TARGET_DIR/debug/libaios_kernel.rlib" \
  -o "$CARGO_TARGET_DIR/scheduled"
"$CARGO_TARGET_DIR/scheduled"
```

上例只执行一次同步调用。可运行的[并发示例](../../verification/concurrency/src/scale.rs)会在同一服务已有请求排队时扩容，完成后缩回一个副本。每次进入服务时由宿主选择可用副本。业务代码不需要按用户数量创建线程。

| 开发需求 | 使用方式 |
|---|---|
| 一个处理对象可同时响应多次调用 | 用 `Concurrency::Limited(n)` 和 `Replication::Singleton`，按通常方式 `ctx.provide`。`Unlimited` 仍受宿主总上限限制 |
| 已知单个对象只能串行处理 | 用 `Single`。仅当多个处理对象等价且互相独立时选 `Stateless` 和 `ctx.provide_factory`。同一插件的多个服务共用并发额度，各自提供处理工厂 |
| 同一份状态的操作必须按序执行 | 用 `Replication::Keyed` 和 `ctx.provide_factory`。宿主保留 `service.open_route()?` 返回的授权，通过 `CallOptions::with_route` 传递。插件从 `ctx.route_id()` 读取标识。[保序与回收](scheduling-api.md#54-保序标识的签发与回收) |
| 容量不足时等待 | 宿主使用 `call_async` 或 `call_async_with`，插件沿用异步服务代理。名额用尽时排队，缓冲区已满时挂起原调用。取消等待可释放调用 Future。同步调用无法等待，可返回 `busy` |
| 区分调用来源 | 默认按作用域与直接调用插件区分来源。宿主可通过 `CallOptions` 指定组，或用 `grant_flow` 向本地入口签发分组凭据。入口用 `ctx.with_flow` 传递 |
| 下游调用有自己的载荷与时限 | 用 `ctx.with_payload_bytes` 声明载荷大小，用 `ctx.with_timeout` 缩短时限。字节预算按声明值计量，未声明按 0 计。它不限制插件堆内存 |
| 接收事件 | `ctx.emit` 同步调用监听器。监听器所属插件已声明并发策略时，先申请该插件的处理名额。忙时返回错误，尚未调用的一次性监听仍有效。已执行的其他监听不会回滚 |

**宿主接入**　启用 `scheduling` 后，用 `KernelBuilder::with_service_channels()` 为全部服务和同步监听器开启并发控制，覆盖运行时新增的插件。AIOS Agent 命令行宿主采用该入口。含异步服务或异步监听的 SDK 插件默认自适应。只有同步入口、接收契约不完整或显式声明 `Scheduling::SINGLE` 时，默认保留一个名额。宿主未设置缓冲预算时，受管异步请求默认在发送端等待。旧嵌入程序使用 `KernelBuilder::new()` 且没有任何调度声明或预算时保留直接调用行为。

适配器可在构建前使用 `builder.declare_service_schedule(id, schedule)?` 为已经注册的插件补录原有并发声明。重复声明会被拒绝，产品上限仍然生效。DSH 共享宿主以 plugin_limits 中各插件自己的声明为准。Rust 插件可按需使用[任务组](scheduling-api.md#23-服务通道与任务组)。

[清单接入测试](../../verification/concurrency/tests/sdk_manifest.rs)分别读取普通插件和多副本插件清单。前者直接提供对象并继承产品的通道。后者由示例宿主决定从一个副本扩到八个，完成后缩回一个，全程只登记一次插件。清单解析和扩缩策略都在示例宿主中。运行 `cargo test --locked --manifest-path verification/concurrency/Cargo.toml --all-features --test sdk_manifest` 可复现。

### 统一插件适配层的请求通道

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

### 宿主内部的共享执行池

共享执行池供宿主安排耗时的同步工作，与插件通道的并发上限分别配置。外部插件无需访问执行池。

在仓库根目录执行 `cargo build --locked --manifest-path agent/Cargo.toml --features provider-http,scheduling --bin aios-agent`。将以下字段合并到现有 Agent 配置的顶层。示例允许四个工作线程，等待队列最多容纳 256 个任务，声明载荷合计不超过 8 MiB。

```json
{
  "blocking_pool": {
    "workers": 4,
    "queue_capacity": 256,
    "queue_bytes": 8388608
  }
}
```

可选的 `timeout_ms` 从提交到执行池时开始计时，包含排队。运行中的同步代码需要自行响应取消。`inspect_scheduling` 返回 `blocking_pool` 的运行数、排队数、积压字节、峰值及累计计数。未配置执行池时沿用原任务接口，调度查询返回 `unsupported`。`inspect` 继续只返回装配信息。

需要异步等待模型或工具响应时，使用 `--features async-http` 构建 Agent，保留上述排队预算，按[宿主执行配置](scheduling-api.md#43-宿主执行配置)添加 `async_runtime`。宿主复用 Tokio，插件无需自行启动线程池。任务等待 I/O 时让出工作线程，继续占用在途名额。`inspect_scheduling.execution` 分别报告异步和阻塞任务。若装配包含同步 Hook、交互审批或同步适配器，宿主沿用有界阻塞池执行完整任务。

通过 Rust 原生接口提交新请求时，可用 `submit_notified`，在入口调用返回后等待回执，再用 `follow` 读取最终结果。重复提交同一请求、提交即失败时不生成新回执，按原票据查询状态。命令行继续使用 `submit` 和 `follow`。取消或重置时，尚未执行的工作会从队列撤回。

若登记请求会写入共享存储，可参考[入口服务示例](../../verification/concurrency/entry-policy/src/main.rs)，只对新任务的提交路径设置并发上限。等待入口名额时尚无票据，丢弃等待中的 Future 会移除排队项。提交成功后取消任务须显式请求取消。查询、取消和健康检查应能独立执行。该示例的排队状态仅在当前进程有效。

## 2. Rust 动态库插件

本节适用于 [plugin-abi](../../native/dylib/sdk/src/lib.rs) 和 [plugin-dylib-host](../../native/dylib/src/lib.rs) 的文本工具接口。将下列代码保存为仓库根目录的 echo.rs。

```rust
use plugin_abi::{Context, Plugin, Reply, Request, Result};

struct Echo;
impl Plugin for Echo {
    fn start(ctx: &mut Context<'_>, _: String) -> Result<Self> {
        ctx.after(|reply| {
            reply.text.push('!');
            Ok(())
        });
        Ok(Self)
    }

    async fn call(&mut self, req: Request) -> Result<Reply> {
        Ok(Reply { text: req.text, call_id: req.call_id })
    }
}
plugin_abi::export!(Echo);
```

使用 GNU/Linux x86_64、Rust 1.98.1 和宿主匹配的共享 SDK 构建。以下命令从仓库根目录执行，生成 libecho.so。

```sh
export RUSTUP_TOOLCHAIN=1.98.1
export CARGO_TARGET_DIR="$PWD/target/ctx-guide"
(cd native/dylib && cargo build --locked -p plugin-abi)
rustc --edition=2024 --crate-type=dylib --crate-name=echo \
  -Cprefer-dynamic -Cpanic=unwind \
  --extern plugin_abi="$CARGO_TARGET_DIR/debug/libplugin_abi.so" \
  echo.rs -o "$CARGO_TARGET_DIR/libecho.so"
```

- start 接收插件配置和启动 ctx。`ctx.after` 登记后置回调。专用线程模式支持 `ctx.spawn` 登记能响应 Stop 信号的后台任务。共享线程模式可用 `ctx.timer()` 取得宿主计时器，拒绝插件私有后台任务。这里的文本工具接口只适用于本例。开发服务、事件或 Hook 插件时，请使用 [plugin-sdk 动态库接口](dylib-api.md)，其中包括 `ctx.inject`、`ctx.on` 和 `ctx.emit`。
- call 接收包含 text 与 call_id 的 Request，返回含同一 call_id 的 Reply。同一实例串行处理。默认每个实例一个专用线程。宿主可为经过额外审核且不阻塞的制品启用[共享线程](../../native/dylib/README.md#执行线程如何分配)，让多个实例共用固定数量的执行线程。
- 宿主使用 Host::register 登记插件。该示例登记了后置回调，宿主需启用对应的 After 服务并在调用链中执行它。单独调用工具只返回原文本。
- 宿主核验制品、完成装配后才能调用。退出时先停止后台任务，执行 stop 并销毁实例。构建与加载必须使用相同的 SDK 二进制。

宿主计时器使用与插件配套的 Rust ABI。Agent 命令行的 native-plugins 使用[独立的 C ABI 接口](../../native/sdk/src/lib.rs)。该接口传递方法名、字节缓冲区和取消标志，不能直接加载本节的 Rust 动态库。
