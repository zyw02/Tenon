# 宿主与跨进程接入

**同一套宿主支持独立运行和嵌入应用。** 两种方式都按 profile 选择插件，由内核处理依赖、启停与资源回收。动态库加载器在当前进程内运行。

| 目标 | 使用入口 | 谁负责启动 |
|---|---|---|
| 开发 Rust 插件 | `plugin-sdk`，实现 `apply` | 宿主装入插件并调用入口 |
| 独立运行底座 | `kernel` 可执行程序 | 操作系统或进程管理器 |
| 在现有应用内装配动态库 | `plugin_host::Host` | 应用提供 Tokio 运行时并负责停机 |
| 仅嵌入内核 | `kernel::KernelBuilder` | 应用自行注册组件并提交装配目标 |

## 源码与构建范围

完整源码的根工作区包含内核、宿主、SDK、声明宏和一个按需测试的插件示例，共用根目录的 `Cargo.lock` 和 `target/`。下表所列的相对路径均从源码根目录开始。

| 目录 | 内容 |
|---|---|
| `src/` | 内核库负责依赖解析、生命周期、事件、服务和资源管理。使用 `cargo build --locked -p kernel --lib` 可单独构建。 |
| `host/src/` | `main.rs` 是唯一的宿主程序入口。`lib.rs` 导出宿主库，`runtime.rs` 管理装配和在线换版。 |
| `sdk/`、`sdk/macros/` | 插件 API、声明宏和示例。插件作者只需依赖 `plugin-sdk`。 |
| `native/dylib/` | 进程内加载器 `DylibLoader` 和私有 ABI，保留独立的链接设置和锁文件。 |
| `native/`、`native/shared/` | cdylib 加载器及两种加载器共用的卸载条件。两种动态库的接口不同。 |
| `bridge/` | 可选的跨进程和跨设备通信，按需单独构建。 |
| `examples/` | [编写插件与动态装配](handbook-plugins.md#运行随附示例)。示例插件不参与默认构建。 |

## 底座进程入口

命令行程序负责解析参数、接收退出信号和处理控制台输入输出。编写插件无需新增 `main`。

### 启动空底座

在 GNU/Linux 下，从完整源码根目录执行以下命令。仓库用 `rust-toolchain.toml` 选择 Rust 1.97.1。默认构建不包含智能体应用和示例契约。

```sh
cargo run --locked
```

无参数启动时，底座不读取当前目录的插件或配置。进程输出 `started` 后在前台常驻，标准输入关闭不影响运行。按 Ctrl+C 或发送 `SIGTERM` 时，底座撤回插件，等待受管资源回收，成功后输出 `stopped` 并退出。

### 使用 profile 启动

从源码根目录执行 `cargo fetch --locked` 和 `cargo run --locked --bin kernel -- prepare`。将生成的运行目录加入当前终端的 PATH。下列命令使用默认的空 profile。

```sh
export PATH="$PWD/target/kernel:$PATH"
kernel serve
```

`serve` 前台常驻。在另一个终端进入同一源码根目录，执行以下命令。管理命令通过本机 Unix 域套接字发给已启动的进程。两端须使用同一操作系统用户、同一插件目录及同一 profile。每个组合只允许一个常驻管理入口。命令不会自动启动第二个底座。

```sh
export PATH="$PWD/target/kernel:$PATH"
kernel status
kernel services
kernel stop
```

若要使用自己的组合，先用 `kernel profile app --file profile.json` 导入配置，再按[构建与安装](handbook-runtime.md#5-构建插件)安装获准版本。启动与管理命令都需指定 `--profile app`。

| 操作 | 命令 |
|---|---|
| 显示配置 | `kernel profile app` |
| 前台常驻 | `kernel serve --profile app` |
| 查询运行状态 | `kernel status --profile app` |
| 查看插件状态和阻塞原因 | `kernel explain [ID] --profile app` |
| 在线加载或替换 | `kernel load NAME --profile app` |
| 撤下指定插件 | `kernel remove ID --profile app` |
| 退出并等待回收 | `kernel stop --profile app` |

`kernel status` 中的 `workers` 是动态库插件的工作线程数，等于共享线程数 `shared_workers` 与专用线程数 `dedicated_workers` 之和。线程列表按任务 ID 取样，同名线程各计一次。宿主用 `/proc/thread-self` 补上扫描时可能漏掉的查询线程。其他线程可能在扫描期间启动或退出，线程数只反映采样时的观察结果。

宿主通过 Linux 的 `/proc` 逐个读取进程记录。扫描成功时，`children_scan_ok` 为 `true`，`children` 列出观察到的直接子进程 PID。空数组 `[]` 只表示本次未观察到子进程，子进程可能在两次采样之间启动并退出。若 `/proc` 限制进程可见范围或扫描失败，`children_scan_ok` 为 `false`，`children` 为 `null`，宿主仍会报告线程数。

`serve` 和 [`dev`](handbook-runtime.md#本地开发与热加载) 都会打开本机管理通道。也可以单独启动 `kernel console --profile app`。控制台与常驻模式共用同一个程序和装配逻辑，直接从标准输入读取 `status`、`load NAME`、`remove ID` 和 `stop` 等命令。关闭标准输入也可停机。

## 在应用中嵌入宿主

已有 Rust 应用可以直接依赖 `plugin-host`，无需再启动一个进程。以下示例假定底座源码与应用目录并列，目录名为 `kernel`。

```toml
[dependencies]
plugin-host = { path = "../kernel/host" }
tokio = { version = "1", features = ["rt", "macros", "time"] }
```

应用负责创建 Tokio 运行时，并在退出前等待 `shutdown()` 完成。宿主库不读取标准输入，也不安装进程信号处理器。

```rust
use plugin_host::{Host, Result};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut host = Host::start(None).await?;
    assert!(host.status().selected.is_empty());
    host.shutdown().await
}
```

`Host::start(None)` 启动空宿主，不接受来自任意目录的装载请求。需要在线装载插件时，启动前用 `PluginSource::trusted` 绑定受控目录和 profile，再将该来源传给 `Host::start(Some(source))`。可在 profile 中将插件标为 `disabled: true`，待需要时显式加载。

```rust
use plugin_host::{Host, PluginSource, Result};
use std::path::Path;

// 调用方须保证目录只能由可信管理员写入，且每项制品均通过审核。
async unsafe fn open_host(directory: &Path) -> Result<Host> {
    let source = unsafe { PluginSource::trusted(directory, "basic")? };
    Host::start(Some(source)).await
}
```

| 宿主库接口 | 用途 |
|---|---|
| `host.status()` | 查看已选插件 ID、当前映射数和累计解除映射数。已选插件可能仍在等待依赖。 |
| `host.inspect_with_policy(id)?` | 同一次读取返回 `(Inspection, policy)`。`policy` 是与 [CLI 预算诊断](handbook-runtime.md#确认运行中的预算)一致的 JSON 对象。仅需版本时可继续调用 `host.inspect(id)?`。 |
| `host.services()` | 查询已就绪的增量服务及其方法签名。 |
| `host.diagnostics()?` | 与 `kernel status` 相同，含简要就绪状态和进程采样。会读取 `/proc`，不读取 Profile 或逐池负载。 |
| `host.explain(Some(id))?` | 与 `kernel explain ID` 相同。传 `None` 查询全部插件。详见[就绪状态和阻塞原因](handbook-runtime.md#定位插件为何没有运行)。 |
| `host.call(key, method, input).await` | 从受信任的宿主入口调用增量服务。插件间调用仍使用各自的 ctx。 |
| `host.load(name).await` | 按制品名称装入或替换已批准的插件。重复装入相同制品和配置不会重复启动。 |
| `host.remove(id).await` | 按插件 ID 撤下插件，重新计算依赖关系。 |
| `host.shutdown().await` | 撤下全部选项并等待受管资源回收。停机后重新使用需创建新的宿主。 |

当 `host.plan(name)` 或 `host.load(name).await` 因启动预算不一致而失败时，使用 `error.downcast_ref::<plugin_host::RestartRequired>()` 取得 `details`。其中的 `changed` 列出变化的设置。配置文件已更新时，带旧令牌的 `load_if` 先返回 `StalePlan`。

**构建要求。** 宿主与插件必须使用配套的 ABI 库、工具链和标准库。独立 Cargo 工程的依赖与链接结果可能不同。先按[独立构建流程](handbook-runtime.md#不同单位独立构建)准备 SDK。嵌入应用时，应使用与目标 SDK 相同的依赖锁文件、路径映射和动态链接参数。

如果目标 SDK 由 `kernel prepare` 生成，给构建嵌入式宿主的 Cargo 命令设置 `PLUGIN_PORTABLE_HOST=1`，使宿主使用与 SDK 相同的 ABI 构建方式。这个变量只对该次构建生效即可。插件作者运行 `kernel build` 时无需设置。装载前核对应用实际链接的 `libplugin_abi.so` 与插件 SDK 中该文件的 SHA-256。宿主控制接口只应向受信任的管理端开放。

**条件换版。** 对管理中的宿主调用 `host.inspect(id)?` 查询安装与当前版本，`let plan = host.plan(name)?;` 生成计划。核对 `plan.current` 和 `plan.candidate` 后调用 `host.load_if(name, &plan.token).await?`。可通过 `downcast_ref` 区分 `plugin_host::StalePlan` 和 `plugin_host::PublishedLoadError`。管理权限保留在宿主侧。见[预检并按条件换版](handbook-runtime.md#预检并按条件换版)。

需要跟踪回收和释放时使用 `host.load_with_receipt(name)`、`host.load_if_with_receipt(name, token)` 或 `host.remove_with_receipt(id)`。等待完成后，成功值为 `(LoadResult, UpdateReceipt)` 或 `(u64, UpdateReceipt)`。按 `UpdateStage` 分别检查 `publication`、`retirement` 和 `release`。原来的三个方法仍返回原类型。

失败时用 `downcast_ref::<plugin_host::PublishedLoadError>()` 判断是否已发布。`RejectedUpdate` 表示本次请求未发布。两者的 `details` 都可按[热更新回执和重试](handbook-runtime.md#热更新回执和重试)读取，`source()` 保留最初的错误。过期计划和需要重启的配置仍分别返回 `StalePlan` 和 `RestartRequired`。只有拿到宿主回执才能确认提交结果，取消等待后用 `host.inspect(id)?` 和 `host.observed_revision()` 分别核对选择和当前作用域修订号。

**并发查询。** `Host::diagnostics` 和 `Host::explain` 都借用 `&self`，同步返回。`explain` 尝试共享安装锁，锁忙时跳过文件比较。文件 I/O、加载器和队列锁仍可能耗时。异步宿主应给这些同步查询安排有界执行资源，避免持有装配写锁等待读取。一次查询使用同一份宿主选择和内核快照。不要按装配版本号长期缓存，原地换版、回收结果、队列负载和磁盘配置都可能独立变化。

**换版要求。** 逐次等待装载、移除和停机操作完成。新版本初始化失败时，原版本继续提供服务。若新版本已经发布，旧版本清理报错，先通过 `host.diagnostics()` 核对当前选择和隔离记录，再决定如何恢复。不要强制卸载仍有调用或任务的动态库。

### 调用和回收的时限

下表列出标准宿主的默认值。各阶段单独计时，整条管理命令可能经历多个阶段。Profile 的 `scheduling.timeoutMs` 只限制服务调用。

| 阶段 | 默认预算与起算点 | 到期后的处理 |
|---|---|---|
| `Host::call`、控制台业务调用和示例命令 | 首次轮询业务入口起 5 秒，进入服务前就确定截止时刻 | 宿主返回 `HostTimeout`，阶段为 `TimeoutStage::Call`。更早到期的服务保留自己的调度错误。操作可能已有副作用，不能自动重放 |
| 动态库启动 | 每个镜像交给执行线程或共享执行器后，等待启动答复 5 秒。打开文件、校验制品等同步准备另计 | 候选启动失败，开始单独清理。启动通道断开保留独立错误 |
| 存量文本工具激活后台作业 | 发起激活时起 5 秒，包括发往执行线程的等待 | 报告激活失败。执行线程在派发每个作业前复查截止时刻，跳过已过期的作业。已派发的作业可能已有副作用 |
| 动态库退出与卸载 | 关闭入口后起算，共用 5 秒，等待退出后仅用剩余时间确认关闭 | 无法确认就隔离，保留镜像及额度。迟到的成功回执不能重新授权 |
| 宿主等待旧版本回收 | 每次进入收集器起 5 秒，等在途工作、逐轮取回回执和复查共用同一个截止时刻 | `TimeoutStage::Retirement` 表示未能在时限内确认回收。以发布回执和当前选择为准，不能据此推断旧版仍生效 |

`Host::call` 在业务成功后保留原值。若要同时检查回收情况，可用 `host.call_with_receipt(key, method, input).await?`，返回 `(Value, CallReceipt)`。两种入口采用相同的业务时限和回收流程。父插件在本次调用中发布子插件变更后，宿主只等待由本次发布替换的旧装配。查询和未改变装配的重复请求无需等其他调用的回收。

即使由另一个调用释放最后一个旧名额，回收回执也归发布变更的调用。业务返回的那次轮询中，宿主先核对业务时限，再交接新的自动回收通知。首次轮询和后续唤醒都由 Tokio 阻塞线程池执行，避免清理独占负责唤醒它的插件工作线程。宿主关闭时丢弃的提交会在释放处接手执行。回收确认有独立的 5 秒预算，逾期可先返回 `Pending`。清理继续进行，镜像在旧工作和清理结束前仍受保护。业务本身逾期仍返回 `TimeoutStage::Call`。

`CallReceipt.retirement` 取值为 `UpdateStage`。没有相关发布时为 `NotApplicable`，确认相关回收完成时为 `Completed`。出现 `Failed`、`Pending` 或 `Unknown` 时，`cleanup_error` 保留首先观察到的错误，可按类型检查 `HostTimeout`。`failed_revision` 记录本次发布所替换的旧装配中首先观察到的失败修订号，未确认时为 `None`。`host.explain(None)` 中的 `last_reclamation_failure` 只保留作用域内最近的失败。请先核对修订号，再查插件隔离状态。不要因为回收异常重放已经成功的调用。

调用和回收同时出错时，`CallCleanupError` 的 `call` 和 `cleanup` 保留两份原因。热更新先检查外层 `PublishedLoadError`，再从错误链读取 `HostTimeout` 的 `stage` 和 `budget`。远端结果未知或传输断开时先核对业务结果。同步执行的原生代码无法被计时器强制中止，需等实际退出才能释放执行资源。

## 内置 Rust 插件

内置插件的注册与启动分为两个阶段。构建内核前，宿主通过 `register` 注册每个插件的声明 `Manifest` 和入口函数 `apply`。构建内核后，宿主通过 `prepare` 指定作用域和要启用的插件 ID，再调用 `commit` 使配置生效。未选用的插件不会随宿主启动。

| 接口 | 用途 |
|---|---|
| `Manifest::new(id).provide::<S>(minor)` | 声明提供服务。 |
| `Manifest::new(id).inject::<S>(minor)` | 声明必需依赖。 |
| `register(&mut builder, manifest, apply)` | 登记插件及其入口。 |
| `kernel.prepare(scope, ids)` / `kernel.commit(candidate)` | 根据插件列表准备新的配置，并在检查通过后应用该配置。 |
| `ctx.inject::<S>(handler)` | 将依赖限制在 `handler` 内。服务不可用时，该部分功能停用，插件的其他功能继续运行。 |

下例在 `app` 作用域中启用两个插件。`store` 提供 `MemoryService`，`reader` 依赖该服务。虽然 `reader` 在列表中排在前面，宿主仍会先启动 `store`。

```rust
let mut builder = KernelBuilder::new();
register(&mut builder, provider::manifest(), provider::apply)?;
register(&mut builder, consumer::manifest(), consumer::apply)?;
let kernel = builder.build();
let candidate = kernel.prepare("app", &["reader", "store"])?;
kernel.commit(candidate)?;
```

运行完整示例 `sdk/examples/memory.rs`。`reader` 调用 `ctx.memory().search("release")` 并输出查询结果 `1.0`：

```sh
cargo +1.97.1 run --locked --manifest-path sdk/Cargo.toml --example memory
```

## 动态库加载器与契约登记

独立宿主和嵌入式 `Host` 均已启用增量契约。经批准的插件可以带入新服务、事件和 Hook，宿主无需为每种插件增加适配分支。直接使用底层加载器、自行从 `Contracts::new()` 创建契约目录时，默认只接受预登记契约。可以分别允许插件声明新服务和新事件，Hook 使用事件选项。

| 接口 | 用途 |
|---|---|
| `Contracts::add` / `add_event` / `add_hook_phase` | 预先登记服务、事件和 Hook 阶段。 |
| `with_incremental_services()` / `with_incremental_events()` | 分别允许已批准的插件声明新服务和新事件。 |
| `Contracts::resolve` / `Plugin::register_async` | 校验插件声明并登记工厂。异步登记允许入口在初始化时调用已装配的服务。 |
| `Contracts::resolve_with_discovery` | 结合镜像契约与调用方的发现策略校验绑定。`None` 沿用作用域可见性，`Some(&[])` 关闭发现。传入编译契约后，修改授权需要重新解析插件。 |
| `Registered::select` / `Deployment::selection` | 为指定作用域选择插件版本，并生成对应的配置项。 |
| `Deployment::replace_or_select` | 替换单项服务，或返回需要随完整装配目标提交的新版本。 |
| `Kernel::set_target_async` | 提交装配目标。初始化成功后发布候选版本，失败则放弃本次变更。 |

示例宿主在支持计时器的 Tokio 运行时中执行异步装配。自定义宿主使用 `register_async`、`set_target_async` 和 `collect_retired_async`，并为定时任务配置 `async_task_executor`。`register` 的同步路径不提供初始化期间的依赖调用。

下面的配置允许插件在宿主启动后引入新的服务、事件和 Hook。

```rust
let contracts = Contracts::new()
    .with_incremental_services()
    .with_incremental_events();
```

**宿主如何接纳新契约。** 示例宿主先核验制品，在 `contracts.staged()` 生成的候选目录中解析声明，注册工厂并提交装配。提交成功后才采用候选目录。自定义宿主应串行提交目录变更，注册成功但提交失败时还需撤销新增的工厂。直接在正式目录上执行 `resolve` 会登记契约，适合已经批准的声明。

**宿主如何更新插件。** 调用 `deployment.replace_or_select(image).await?`。返回 `Replacement::Applied(changed)` 时，服务更新已经结束。返回 `Replacement::Target(next)` 时，保留其他插件的选择，用 `next.selection()` 替换目标插件并提交完整 `Target`。提交成功后保存 `next`。如果新版新增局部插件或清理动作，`next` 可能已经完成初始化，重新调用 `select` 会重复初始化。

**宿主如何调用新服务。** 使用强类型客户端调用 `ctx.echo().send(...)` 时，需要在编译时引用 `Echo`。通用管理入口可以使用 `contracts.services(&kernel, scope)` 查看已就绪的增量服务，再通过 `contracts.call(&kernel, scope, key, method, payload).await` 调用，无需引入业务契约。

自建宿主可用 `contracts.call_with(&kernel, scope, key, method, payload, options)` 传入 `CallOptions::with_deadline` 设置的绝对上界。原有 `contracts.call` 继续使用默认调用选项。两者都执行服务自身的调度预算。

**插件如何获得发现权限。** 动态库默认可发现当前作用域内可见的增量服务，profile 的 `discover` 可进一步限制范围。`kernel` 将授权和安装时读取的契约传给 `Contracts::resolve_with_discovery`，同时支持 `ctx.get("example.echo")?` 和 `ctx.get(EchoService)?`。内置模式下，宿主可以在登记入口前对调用方的声明设置相同授权。下面的 `browser` 使用[通用调用方源码](handbook-runtime.md#通用调用方源码)。

新版 `kernel install` 会保存动态库的契约。在 `profile.json` 中省略 `discover`，新安装的插件可以发现当前作用域内可见的增量服务。旧批准记录没有 `contracts` 字段时，省略 `discover` 仍关闭发现。旧版 `cordis.json` 省略该项以及仅有 `allowed-plugins.json` 时也保持关闭。

对没有 `contracts` 字段的旧记录，显式的 `discover` 列表只允许按名查询。比如，允许访问 `example.echo` 后，可以调用 `ctx.get("example.echo")?`。仅仅把 `EchoService` 编译进动态库并不会给旧插件新增强类型绑定。要用 `ctx.get(EchoService)?` 按需获取服务，先用当前 `kernel check` 核验原包。若原包通过检查并包含该契约，重新 `install`、撤下并加载实例即可。缺少契约或 ABI 不匹配时，须用目标 SDK 重新构建并审核制品。

若要在重新安装后保持关闭，请先设置 `"discover": []`。如需启用新默认，使用 `profile.json` 并通过新版 `kernel install` 重新安装。已加载的插件若授权范围改变，须先撤下再加载。只调整 `discover` 列表的顺序或重复填写同一项，原实例会继续运行。

`kernel check` 和 `kernel install` 会检查插件显式声明的服务，以及所选 profile 允许发现的服务。如果镜像为其中一个服务键编入了互相冲突的契约，宿主会拒绝安装并保留旧制品。关闭发现也会检查显式声明的服务。单个包通过检查后，宿主还会在装配和热加载时检查它与其他插件的契约是否一致。

```rust
use plugin_sdk::{ManifestExt, host};

let mut builder = host::builder();
let manifest = browser::plugin_manifest().allow_discovery(&["example.*".into()])?;
host::register(&mut builder, manifest, browser::apply)?;
```

两种模式下插件都可直接调用 `ctx.get(key)`。已声明的依赖沿用原绑定。动态库的 `discover` 限制未声明服务的发现范围。直接使用 `Contracts::resolve` 或内置 SDK 时，仍需显式授予发现权限。

## 跨进程装配

`bridge` 负责连接运行在不同进程中的节点。各节点管理本地插件，控制端只发送已授权的插件别名和配置。

先在运行插件的节点上安装插件，并配置允许远端启用的插件别名。控制端通过连接发送别名和配置参数，不传输插件代码。远端节点收到配置后，按本地依赖关系启动插件。

远端节点确认收到配置时，服务可能仍在等待依赖。控制端可通过 `Node::watch` 等待目标服务出现在服务目录中。服务可用后，本地插件仍通过 `ctx` 调用。连接断开时，宿主会移除相应的远程服务绑定。重新连接后，宿主不会自动重发中断的请求。

| 接口 | 用途 |
|---|---|
| `bridge/spawn` | 由宿主启动和管理本机子进程。 |
| `listen_local` / `dial_local` | 通过 Unix 域套接字连接同机独立进程。 |
| `listen_tls` / `dial_tls` | 通过双向证书认证连接不同设备。 |
| `Node::deploy` / `Node::unmount` | 启用、更新或撤回对端已开放的插件。 |
| `Node::watch` | 观察连接、服务和待满足的依赖。 |

### 给插件提供实例发现能力

采用标准宿主时，直接在本地 [Profile](distributed-routing.md#用标准宿主按-profile-启动) 中配置 Bridge 的节点发现方式、允许的对端和服务池。`kernel serve` 在同一个内核登记动态库和路由适配器。每个进程独立启动，管理套接字限本地使用。只导入一个无状态服务池时，可以省略身份签发和归属目录。

应用自己组装常驻插件时可使用下面的宿主库接口。

为 `bridge` 启用 `routing` 功能。宿主用 `Pool::<S>::new` 建立具名服务池，声明可调用方法。`Pool::local` 对接本机实现，`consume` 和 `provide` 分别装配跨节点调用的两端，`consume_with_local` 可同时提供本机和远端目标。动态扩缩由宿主从受信成员源获取带修订号的完整清单，再通过 `Network::apply` 提交成员和证书信息。

常驻 Rust 插件声明具名的 `DiscoveryService` 和同名的业务服务。通过 [ctx.instances](ctx.md#ctx.instances) 查询候选，[ctx.watch_instances](ctx.md#ctx.watch_instances) 等待变更，[ctx.at](ctx.md#ctx.at) 调用选中的实例。应用决定用哪个实例和如何保存任务归属，宿主与 SDK 无需接入指定的存储服务。

### 启动两个 Python 工作进程

这是可选的跨语言示例，需要 `bridge` 源码包。示例插件用 Python 编写，仅运行这两个插件时需要 Python 3.11 或更高版本。运行前，请确认 `bridge/examples/assembly.json` 中的 `driver.program` 指向可用的 Python 解释器。

```sh
cargo +1.97.1 run --locked --manifest-path bridge/Cargo.toml \
  --no-default-features --features cli --bin bridge-node -- \
  run bridge/examples/assembly.json --stdio
```

配置中的 `name` 采用 `连接 ID:插件别名` 格式。`database:store` 表示在 `database` 进程启用 `store` 插件，由它提供 `lookup` 服务。`frontend` 进程中的 `format` 插件依赖 `lookup`，只有依赖满足后才能提供 `render` 服务。

| 操作 | 结果 |
|---|---|
| 输入 `status` | 两个进程就绪后，服务目录包含 `lookup` 和 `render`。 |
| 在 `id` 为 `items` 的配置项中添加 `"disabled": true`，保存后输入 `reload` | `store` 停用。`format` 因缺少 `lookup` 而暂停提供 `render`。 |
| 删除该项的 `disabled` 字段，保存后输入 `reload` | `lookup` 恢复后，`format` 自动恢复 `render` 服务。 |
| 输入 `stop` | 关闭节点和工作进程。 |

## 跨进程 Hook

跨进程调用 Hook 时，默认操作仍由调用方执行。两端使用相同的 `wire` 事件契约，分别配置发送和接收权限。监听方注册回调后，调用方才能将相应事件发送给该监听方。

| 模式 | 发送端 / 接收端 |
|---|---|
| 通知 | `send_event` / `receive_event` |
| 并行处理 | `send_parallel` / `receive_parallel` |
| `serial`（异步） | `send_serial` / `receive_serial` |
| `bail`（同步） | `send_bail` / `receive_bail` |
| `waterfall`（异步） | `send_waterfall` / `receive_waterfall` |
| `waterfall`（同步） | `send_sync_waterfall` / `receive_sync_waterfall` |

以下代码分别配置两个 Rust 节点。`caller` 和 `listener` 是节点构建器，二者都引用[事件与 Hook 示例](handbook-plugins.md#4-发布事件与调用-hook)中的 `Wrap` 契约：

```rust
caller.peer("listener").send_waterfall::<Wrap>()?;
listener.peer("caller").receive_waterfall::<Wrap>()?;
```

监听节点调用 `step.next().await?` 时，桥接层请求调用节点执行下一步，并将结果传回监听节点。若监听节点直接返回，调用节点就不会执行默认操作。使用同步远程调用时，Rust 宿主需要 Tokio 多线程运行时。

## Cordis 插件

接入已有的 JS/TS 插件时，宿主先创建 Cordis 运行环境并启用 provider，再通过 `bindChannel` 指定本地提供的方法和允许调用的远程方法，最后在具有相应访问权限的作用域内启用调用方。插件继续使用 Cordis 的 `ctx` 访问服务。

| 接口 | 用途 |
|---|---|
| `createHost()` / `host.activate(plugin)` | 创建宿主并启用插件。 |
| `bindChannel` | 绑定双方可调用的服务和方法。 |
| `routeServices` / `routeLocalServices` | 分别代理跨进程 JSON 服务和同一 JS 环境中的异步服务。 |
| `sendEvents` / `receiveEvents` | 指定允许发送和接收的事件。JS 插件需要等待远程处理结果时，使用 `serial` 或异步 `waterfall`。 |

### 在 JS 与 Rust 之间双向调用服务

按 `sdk/cordis` 的依赖锁文件安装所需的 JS 包后，在 SDK 根目录执行：

```sh
cargo +1.97.1 build --locked --manifest-path sdk/Cargo.toml --features wire --example cordis_bridge
node sdk/cordis/examples/roundtrip.mjs "${CARGO_TARGET_DIR:-target}/debug/examples/cordis_bridge"
```

调用顺序为 `entry.run("AIOS")` → Rust `lookup.run` → JS `memory.search`，返回 `lookup(memory:AIOS)`。

需要对接 Rutis Protocol 5 时，使用 `bridge-compat5`。它支持 JSON 服务、回调和装配操作，不转发原生节点的事件和 Hook。
