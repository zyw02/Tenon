# Rust 原生动态库的装配与热替换

加载器 `DylibLoader` 位于 Cargo 包 `plugin-dylib-host`，是 [kernel](../../host/src/main.rs) 进程内的 Rust 动态库加载器。它校验并加载符合 SDK 与 ABI 约定的可信插件，管理调用和卸载期间的代码存活期。它没有独立的程序入口，也不依赖智能体应用。使用其他 ABI 的动态库需要对应的加载方式。

## 多单位交付的服务、事件与 Hook 插件

插件作者统一从 `plugin_sdk::prelude::*` 导入接口。构建工具选择 dylib 模式，并链接底层 ABI。随库提供的 `kernel` 已启用 `services` 特性。自建宿主在引用 `plugin-dylib-host` 时启用此特性。参见[完整联调步骤](../../sdk/interop/README.md)和[宿主入口](../../host/src/main.rs)。

1. 产品通过 `with_incremental_services`、`with_incremental_events` 允许已批准的插件引入新契约。内置强类型契约仍可用 `add`、`add_event`、`add_hook_phase` 预先登记。示例宿主用 `staged` 复制契约目录，在候选上调用 `resolve` 校验版本、方法、类型、事件派发模式及阶段。通过 `allow_discovery` 为通用调用方授权。
2. 用 `Plugin::register` 将工厂加入构建器或运行中的 PluginBatch。提交包含 `Registered::select` 结果的装配目标。依赖满足后，宿主进入相应库的 apply。通过 ctx 登记的服务由常驻代理转发，插件内部对象不交给其他库持有。
3. 更新同一声明的插件时调用 `Deployment::replace_or_select`。`Replacement::Applied(changed)` 表示单项服务更新已经结束。`Replacement::Target(next)` 要求把 `next.selection()` 纳入完整目标，提交成功后再保存新部署。首次增加局部登记的候选已执行 `apply`，无需再选一次。撤下插件时先移出目标，之后再移除工厂。

单项服务提交后仍可能收到 `ReconcileError::Descendant` 或 `ReconcileError::Reclamation { published: true, .. }`。此时当前服务和再次激活使用的镜像都已更新。调用方应按已发布处理，检查子装配及清理状态。候选启动与撤销同时失败时，保留两次失败的原因，隔离状态以 `DylibLoader::report().live` 中的镜像序号及 `quarantine` 为准。

### 局部挂载和隔离

`ctx.plugin` 和 `ctx.inject` 将子插件登记到现有内核的生命周期管理模块。在 `apply` 内同步登记，在调用期异步登记。局部依赖来自声明的 `optional` 或 `inject`。`ctx.effect` 的清理动作由对应挂载持有。`ctx.isolate` 可在同一实例中为指定服务选择独立实现。`ctx.set` 只修改本次挂载已提供的单实例服务，在途调用结束前保留原值。参见[插件接口](../../docs/ctx-sdk/dylib-api.md#局部挂载与清理)。

启动时可能登记只在稍后执行的回调。服务插件两种线程模式都在装入前检查可识别的 TLS 与退出回调。服务回调、子插件和清理动作均须在相应映射释放前销毁。宿主不会把调用期间借出的内核引用交给插件保存。

### 事件与回调

- 声明、示例和验收命令见[联调指南](../../sdk/interop/README.md)。纯监听插件可以只声明 observes、hooks 或 hook_phase。它通过同步 apply 注册回调。调用阶段可用 ctx.on 动态登记和撤销。
- [事件适配器](src/events.rs)向现有的底座事件总线注册常驻回调，使用监听方的 ctx 重新校验每次调用。发送方只决定发出哪个事件与如何使用返回值。将 Hook 登记为 before 并不会为任意操作自动增加审批。发布方需要显式触发并处理结果。
- 为了让同步裁决和 next 跨库返回，带事件声明的服务和监听回调在调用方的执行线程上运行，使用当前调用的资源名额。切换实例的工作线程模式不改变这条派发路径。批准制品前必须确认插件可协作执行，不使用私有线程局部状态、不阻塞、不遗留独立任务、指针或唤醒器。加载器对两种方式均检查可检测的 TLS 和退出回调。
- 通过实例引用保护回调对象、筛选函数和接收对象的析构。同步调用和异步 Future 在执行期间另登记调用及 Hook 引用。撤销后不再向已移除的监听分发新事件。回调完成或取消后方可归还名额，清理完毕且不存在代码引用后才允许卸载。覆盖在途换版、拒绝、重复 next、作用域筛选、动态撤销与错误声明的[回归测试](tests/events.rs)使用独立编译的 Rust 动态库。

服务调用复用现有受管通道。返回调用由宿主用本次调用的 ctx 执行，只能访问声明且获授权的依赖。同一进程中的库传递有所有权的数据，不传递内核引用。该路径无需 RPC 工作进程。宿主和各库的构建条件见下文。

## 存量文本工具的底层 ABI

以下接口仅供旧工具宿主维护。新插件使用[统一开发入口](../../docs/ctx-sdk/handbook-plugins.md)。

[示例](tests/fixtures/echo.rs)直接实现 [Plugin](sdk/src/lib.rs)，用 `async fn call` 处理请求，用 `Context::after` 声明后置回调，用 `Context::spawn` 登记可协作停止的任务。最后一行 `plugin_abi::export!(Echo)` 生成 Rust 工厂入口。无需手写 C 接口或序列化帧。

[宿主](src/lib.rs)通过 `Host::register` 向 `KernelBuilder` 注册具名工具和可选回调。登记阶段不加载代码。装配配置为 `Artifact`，由宿主指定路径、审核过的 SHA-256 和配置。配置相同且绑定未变化时内核继续使用原实例。更换制品后按相同插件名提交新目标。回退需要重新选择保存的旧制品，旧实例私有内存与外部写入不会自动恢复。

应用需要把旧文本工具接入自有服务契约时，可通过 `Host::register_with_ports` 在上层绑定受管的调用和回调代理。动态库句柄、激活和回收仍由加载器管理。使用统一 SDK 的插件直接声明所提供的服务、事件和 Hook。

## 执行线程如何分配

默认模式为每个活跃实例保留一个专用线程。编译 `shared-runtime` 后，宿主可以让多个可信插件实例共用少量线程。[随库宿主](../../host/src/runtime.rs)允许使用一个共享工作线程。安装时只给通过额外审核的制品指定 `kernel install ... --shared`。可通过 `kernel status` 的 `dedicated_workers` 和 `shared_workers` 观察实际分配。

**工作线程数和服务并发数分别统计。** 实例工作线程负责启动、退出和处理交给它的命令。已移交给宿主的 [`ctx.defer` 回调](src/services/effects.rs)由宿主清理栈执行。服务调用在哪个线程执行，取决于[派发条件](sdk/src/services.rs)与[调用路径](src/services.rs)。

- 默认提供的服务、声明 `Execution::Async` 的服务和带事件声明的插件使用调用方的执行线程。多个请求等待 I/O 时可以交错推进。一个共享工作线程也能对应多个在途请求。
- 无事件声明且使用 `Execution::Local` 的普通服务将请求交给实例工作线程，按顺序处理。私有覆盖等需要在本次调用内完成的操作仍可直接执行。
- [命令行宿主](../../host/src/process.rs)使用 Tokio 单线程运行时。直接派发的处理器在轮询期间做长时间计算会拖慢其他请求。增加服务名额不会增加执行线程。显式预算和插件声明的并发上限始终有效，详见[异步服务背压与自动并发调节](../../docs/reliability.md#异步服务背压与自动并发调节)。

### 共享线程的使用条件

1. 宿主使用 `Host::with_shared_runtime(lanes)` 设置线程上限。首次装配时才创建线程，线程上最后一个实例退出后释放。每个线程使用一个 Tokio 单线程运行时和 LocalSet。实例固定在同一线程上，支持持有 Rc 等非 Send 状态。
2. 宿主仅为通过额外审核的制品调用 `unsafe Artifact::allow_shared()`。审核覆盖插件及其依赖，要求回调能及时返回或挂起，禁止插件私有线程、后台作业、线程局部状态及退出回调，禁止将唤醒句柄交给外部长期持有。加载前检查 ELF 中可识别的限制项，发现后台任务声明时拒绝候选。静态检查无法代替代码审核。
3. 插件可通过 `Context::timer()` 获取宿主计时器。`ToolPort::call_async` 和 `HookPort::after_async` 等待本地任务的应答。实例逐条处理交给它的命令，等待外部事件时同线程的其他实例可以继续执行。服务通道管理排队和授权，实例入口只有一个用于交接的缓冲位置。前一次调用取消后，执行线程可能仍在处理原命令。此时已获准的异步调用保留原命令并等待空位。执行线程取走命令后唤醒一名等待者，撤下实例则唤醒所有尚未交接的调用。阻塞插件会影响同一线程上的其他实例。专用模式只能隔离交给实例工作线程的操作，直接派发的回调仍须及时返回或挂起。

本次[实验性 dylib SDK](sdk/src/lib.rs)增加了宿主计时器，构建指纹随之改变。原型宿主与相应 Rust 动态库需配套重编。对外插件 SDK 的 ctx 消息和 Manifest 保持原格式。

## 装配边界

- **构建一致性。** 宿主与插件使用匹配的目标平台、编译器、ABI 相关选项、共享标准库、分配器和异常处理策略。不同单位可使用[独立构建流程](../../docs/ctx-sdk/handbook-runtime.md#不同单位独立构建)。`prepare` 对源码、缓存、输出和工具链路径做映射，并在链接 `libplugin_abi.so` 时剔除 `.comment` 节，避免 GCC 版本注释改变构建标识。可执行代码、Rust 元数据和运行库依赖仍参与库文件校验。`sdk-id` 汇总实际库文件的兼容信息。仅凭同一份源码或同一 Rust 版本无法判定 ABI 兼容。校验仍要求 ABI 库、SDK、标准库和已引用的示例契约摘要匹配。直接嵌入宿主时，使用配套 SDK 的构建规则并核对应用链接的 ABI 库。
- **审核范围。** `unsafe Artifact::approved` 是发布方承诺。摘要需要来自可信清单。对原生插件、初始化函数、析构函数和所有依赖进行审核，固定运行库搜索路径，禁止绕过上下文遗留线程、线程局部对象、全局指针、信号处理器和回调。摘要与构建标记只能核对制品，无法证明任意原生代码安全。未经审核的候选代码应在另行限制权限的进程或沙箱中运行。
- **平台范围。** 已在 x86_64 GNU/Linux 验证。要求可读的 procfs、可执行的封存 memfd 和 glibc 加载器。[加载器](src/image.rs)校验摘要、ELF 元数据、SDK 标记及允许的库依赖，拒绝固定驻留、非预期搜索路径与不支持的原生依赖。设备专用库需单独审核并明确加载策略。

### 路由契约与旧镜像

当前 SDK 将 `#[method(affinity)]` 的约束写入 ELF 的 `.aios.contracts` 节。`aios.v2` 对每个方法明确记录 `ordinary` 或 `affinity`。宿主在执行镜像前检查静态契约，装配时还会核对实际声明与 Profile 授权。缺少方法标记或混用两种记录格式会导致检查失败。只读工具 `read_contracts` 可查看 `aios.v1`，旧格式缺少亲和信息，不能据此批准镜像。

SDK 预置的节点源、绑定存储契约只随插件清单中的相应声明写入镜像。不同具名依赖即使用不同类型别名引用同一契约，也只保留一份相同的编译记录。插件源码中定义的服务即使没有在清单中使用，仍保留原有的完整性和数量检查。编译记录只供检查，插件实际拥有的权限取决于装配声明和宿主授权。

本次还调整了宿主与动态库之间的调用回执，支持每次调用独立的 [错误分类](../../docs/ctx-sdk/distributed-routing.md#在插件里区分失败原因)。升级时核对 `kernel sdk-id`，用配套 SDK 重新构建插件，按新摘要检查、审批并安装。已有的 `.await?` 调用方式保留。Bridge 的网络帧与 S3 信封不因这一变化升级。不同构建的兼容性仍须核对具体服务和方法契约。

## 何时可以卸载

`DylibLoader::new(bytes, count, duration)` 沿用相同的启动、工具激活和退役预算。需要分开控制时，宿主可用 `new_with_timeouts(bytes, count, ImageTimeouts { startup, activation, retirement })`。三个时长都必须为正且能在单调时钟中表示。启动等待从镜像交给执行方后开始，工具激活从投递前开始。执行线程在派发每个后台作业前检查同一个截止时刻。到期后丢弃尚未派发的作业，已经派发的作业仍需协作退出。退役阶段的线程退出和关闭确认共用一次计时。若等待超时，`loader.retirement_timeout(mapping.serial)` 保留 `ImageStage::Join` 或 `ImageStage::Close` 及原始退役预算。监督通道断开和插件主动报错分别保留具体原因。

1. 内核固定一次调用的装配版本。候选通过检查后整组切换，旧版不再接受新调用。失败时清理候选，保留原有健康组合。
2. [执行方](src/owner.rs)独占插件对象和借用它的 Future。宿主仅发布代理，跨线程返回拥有所有权的文本和调用 ID。调用方取消等待会通知执行方。取消在轮询边界生效，阻塞调用需要插件配合退出。走执行方线程的 SDK 服务在投递时携带当前执行名额的退出凭证。超时或取消只结束调用方的等待，处理器退出且 Future 销毁后才可交接原名额。
3. 内核允许清理后，关闭旧实例入口，等待已接纳的工作结束，通知后台任务停止并等待退出。清除回调、停止插件、销毁对象。专用模式等待线程退出及线程局部析构完成。共享模式等待[该版本的本地任务](src/shared.rs)退出，其他插件可以继续占用同一线程。
4. [监督模块](src/supervisor.rs)复查调用、Future、回调、任务、实例五项计数，并取得唯一剩余的所有权。清理成功且未超时才签发一次关闭许可。只有系统关闭成功且按设备号和 inode 在进程映射表中确认该库全部映射消失，才归还额度。
5. 超时、任务失败、残留引用或无法确认映射消失时，保留制品和额度，隔离对应插件 ID，返回 `restart_required`。迟到的成功通知不能撤销隔离。监督线程无法强行终止卡住的插件或系统加载器。进程崩溃后的重启与恢复须由外部监督组件负责。

`Host::new` 分别限制同时保留的制品总字节数、每个插件名的实例数和启动或清理等待时间。制品额度只覆盖文件大小，进程的堆、线程栈、共享运行库及后台任务另计。插件映射消失和进程内存回落是两个不同的观测指标。

## 复测

从本目录运行，Cargo 会读取本工作区的 [配置](.cargo/config.toml)。从其他目录使用 `--manifest-path` 时须显式设置 `RUSTFLAGS=-Cprefer-dynamic`。环境需安装 Rust 1.97.1 和操作系统链接器。以下命令使用已缓存的依赖。

```sh
export RUSTUP_TOOLCHAIN=1.97.1 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets --all-features -- -D warnings
AIOS_DYLIB_SWAPS=10000 cargo test --release --offline --locked --workspace --all-features -- --test-threads=1 --nocapture
AIOS_DYLIB_LANES=2 AIOS_DYLIB_SWAPS=10000 cargo test --release --offline --locked --all-features --test scale -- --test-threads=1 --nocapture
for lanes in 0 2; do
  AIOS_DYLIB_LANES="$lanes" AIOS_DYLIB_BURSTS=10 cargo test --release --offline --locked --all-features --test parallel -- --test-threads=1 --nocapture
done
python3 -B verification/check.py --mutations
python3 -B verification/runtime_mutations.py
```

形式化验证需要项目指定的 Verus 与 TLC 1.7.4，以及 Java 17。可分别通过 `AIOS_VERUS` 和 `AIOS_TLA_JAR` 指定程序与 JAR 路径。负向用例使用临时副本，要求命中指定错误或行为断言，单纯编译失败不算检出。

## 验证结果与范围

当前[运行时反例](verification/runtime_mutations.py)还覆盖三种时限错误，分别是延迟激活过期作业、执行线程退出前归还服务名额，以及调用方尚未再次轮询时越过截止时刻进入插件。

早期专用线程模式的[验证记录](results/verification.txt)单独保留。下表记录仓库拆分前在 Linux x86_64 环境的验证结果。应用集成测试现由上层工程维护。优化构建和全功能构建包含相同用例，计数不相加。两种模式的对照数据仅适用于所述工具链、平台和示例。

| 类型 | 历史结果 | 验证范围 |
| --- | --- | --- |
| 源码与归纳证明 | Verus 通过 9 项，检出 12 项违规改动 | 检查[共享线程准入与关闭许可](src/gate.rs)、[共享卸载条件](../shared/unload.rs)及[卸载协议](verification/unload.rs)。协议允许任意有限计数，清理操作正常完成时存在有限的退出步骤 |
| 有限状态检查 | 5 个调用方，专用线程 16,550 个状态，共享线程 16,358 个状态，共检出 9 项违规改动 | [时序模型](verification/RustUnload.tla)检查取消、执行方退出、旧版准入、一次关闭、超时和迟到确认。放开未经登记的回调时可构造反例 |
| 服务与监听联合切换 | 2 个调用方、2 个版本，19,560 个不同状态，检出 7 项违规改动 | [装配切换模型](verification/EventSwitch.tla)检查原子发布、失败保留旧版、回调持有版本、取消回收、拒绝后不执行、next 最多一次及拒绝候选不改写契约 |
| 局部挂载和换版 | 26 个不同状态，检出 5 项违规改动 | [局部挂载模型](../../verification/ImageBranches.tla)检查首次登记与换版互斥、在途调用和回收顺序。此模型也计入内核的 69 份时序模型 |
| 运行时 | 全功能工作区通过 63 项，另有 2 个单独运行的负载测试，检出 18 项可编译的违规改动 | 包含真实动态库、并发换版、嵌套注入、清理失败后拒绝卸载、不同作用域、取消挂起任务、实际未解除的映射及 Agent 集成 |
| 优化构建 | [服务](tests/services.rs) 11 项、[事件及 Hook](tests/events.rs) 5 项、[增量事件](tests/incremental_events.rs) 2 项和[调度](tests/scheduled.rs) 5 项，不含单独测量的两项 | 核对在途换版、拒绝、错误回退、一次性监听、作用域隔离、服务调度及映射回收 |
| [规模验证](tests/scale.rs) | 32 个实例采用专用线程与共享两个线程分别换版 10,000 次，其余 31 个实例未重建 | 逐次核对旧调用和新请求的版本。全部停用后插件映射为零，线程数与文件描述符数恢复到装配前水平 |
| [并行调用](tests/parallel.rs) | 每批同时提交 1,024 个调用，每项都执行工具和后置 Hook | 逐项校验调用标识、执行实例和返回结果，各实例并发峰值为 1，调用结束后不留排队项 |

源码级检查覆盖调用放行及回收的关键判断，未证明 Rust ABI 稳定性、原生插件行为、系统加载器、全部并发实现或进程权限隔离。可在仓库根目录执行 `./verify benchmark` 测量双插件调用的时延与内存占用。
