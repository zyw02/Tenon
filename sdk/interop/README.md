# Rust 插件联调与验证

命令行统一使用 `kernel`。插件只依赖 `plugin-sdk`，使用 `#[plugin]` 声明入口。插件编译、安装和加载均使用同一程序。

- [开发 Rust 插件](../../docs/ctx-sdk/handbook-plugins.md)介绍服务、事件和 Hook 的声明。
- [构建与交付](../../docs/ctx-sdk/handbook-runtime.md)介绍配置、独立构建、安装和换版。
- [运行中新增服务](../../docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务)演示已运行的插件如何通过 `ctx.get(key)?` 调用获准的新增服务。
- [按需启停记忆召回](../../docs/ctx-sdk/handbook-runtime.md#动态启停记忆召回)演示依赖的到达与撤回。
- [应用内嵌入](../../docs/ctx-sdk/handbook-host.md#在应用中嵌入宿主)通过 `plugin_host::Host` 在现有 Tokio 运行时中装配和卸载插件。

## 1　先运行一次

在 GNU/Linux 上使用 Rust 1.98.1 和系统链接器。从源码根目录构建带示例契约的底座。开发自己的插件时使用默认 `prepare`，无需内置这些示例契约。

~~~sh
export PLUGIN_SDK_HOME="$PWD/target/kernel-lab"
cargo fetch --locked
cargo run --locked --bin kernel -- prepare --examples
export PATH="$PLUGIN_SDK_HOME:$PATH"
kernel profile lab
~~~

下列命令用于已审核的本地示例。安装外部制品时，必须从独立可信的审核记录中取得动态库摘要。`--shared` 仅用于通过共享执行条件审核的插件。

~~~sh
for name in unit-a unit-b unit-b2 unit-flow unit-guard; do
  kernel build "$name" || break
  digest=$(sha256sum "dist/$name/$name.so") || break
  kernel install "$name" --profile lab --sha256 "${digest%% *}" --shared || break
done
for name in rejected guard2 rejected_guard; do
  kernel build "$name" --src "sdk/interop/tests/$name.rs" || break
  digest=$(sha256sum "dist/$name/$name.so") || break
  kernel install "$name" --profile lab --sha256 "${digest%% *}" --shared || break
done
kernel console --profile lab
~~~

`lab` 配置下的插件均为手动加载。以下命令直接在控制台中输入。`render`、`source`、`action` 和 `stats` 仅用于本组示例。

| 命令 | 预期结果 |
|---|---|
| `load unit-a` | 产品选用 A。A 声明依赖 catalog，暂时没有提供方，因此等待，尚未调用 A 的 apply |
| `load unit-b` | B 提供 catalog，底座随后启动 A 并发布 report |
| `render 42` | A 通过 ctx 调用 B，返回 Report/item-42 |
| `source` | B 通过可选依赖查到 A，调用 report.title，返回 AIOS |
| `load unit-b2` | 同一插件 directory 更换实现，A 的动态库映射和实例编号均保持不变 |
| `render 42` | 新调用返回 Report/asset-0042 |
| `load rejected` | 新版在 apply 阶段主动报错。再次输入 render 42，仍得到 Report/asset-0042 |
| `remove directory` | 撤销 catalog，底座停用依赖它的 A。此时 render 42 返回 report unavailable |
| `load unit-b` | 重新接入 B1，底座重新启动 A |
| `remove reports` | 撤下 A。B 仍可工作，source 返回 standalone |
| `status` | pid 是宿主进程号。children 列出采样时看到的直接子进程。workers 统计插件工作线程，shared_workers 和 dedicated_workers 分别统计共享与专用线程。mapped 中的 serial 和 inode 标识插件实例与动态库映射 |
| `stop` | 退役全部插件，输出最后的映射和回收状态后退出 |

宿主逐个读取 Linux 的进程记录。`children_scan_ok` 表示这次扫描能否在未过滤的 `/proc` 上完成。扫描失败时 `children` 为 `null`，不影响线程计数。扫描成功时，空数组只表示没有观察到子进程。依赖采样的联调用例要求进程可见性和子进程集合保持稳定，宿主和测试插件都没有启动或回收子进程的任务。

`tests/process.py` 用 `strace` 跟踪整段运行，检查是否创建过子进程，包括扫描间隔内短暂出现的子进程。启用 `hidepid` 时，只要系统允许跟踪宿主，仍可通过跟踪结果独立验证。脚本同时核对诊断结果，扫描成功时要求列表为空，失败时要求返回 `null`。

### 联调事件和 Hook

在新控制台依次执行以下命令。上面的服务测试如果已经执行到 stop，请重新运行 console。

~~~text
load unit-a
load unit-b
load unit-flow
action 42
load unit-guard
action 13
action 14
action 15
stats
action 42
stats
load guard2
action 42
load rejected_guard
action 13
remove guard
action 42
stats
stop
~~~

| 观察点 | 预期结果 |
|---|---|
| 仅装入流程插件，尚未装入审批插件 | action 42 返回 not-approved。流程插件要求显式放行 |
| 装入 unit-guard 后连续执行 13、14、15 | 同步拒绝、异步未获批准、异步 Hook 截止调用。依次返回 denied/v1、not-approved、v1/ready&#124;blocked |
| 第一次 stats | executed=0。请求通知 3 次，一次性监听 1 次，异步评审通知 2 次 |
| 放行 42 | v1/ready&#124;v1/Report/item-42。第二次 stats 显示 executed=1 |
| 换入 guard2 后执行 42 | v2/ready&#124;v2/Report/item-42。流程和服务插件保留原实例，审批插件重新计数 |
| 加载 rejected_guard | 候选初始化失败。随后 13 仍由第二版拒绝，结果为 denied/v2 |
| 撤下 guard 后执行 42 | 返回 not-approved。stats 显示 executed=2;absent，已撤销的监听不再响应 |

**调用关系**　[流程插件](unit-flow/src/lib.rs)只依赖[公共契约](contracts/src/lib.rs)，不引用[审批插件](unit-guard/src/rules.rs)的代码。它通过 ctx 触发通知和审批，在异步 waterfall 的末端调用 report。审批插件只注册事件与 Hook，不提供服务。它用自己的 ctx 访问获准的 report 服务。13、14、15 是示例输入，审批规则和未获批准时的处理由插件决定。

| 业务需要 | 触发方 | 监听方 |
|---|---|---|
| 通知其他插件 | emit 同步通知，parallel 等待所有异步通知完成 | 用 on 持续监听，或用 once 只处理一次 |
| 在操作前征求决定 | bail 同步询问，serial 按顺序异步询问。调用方分别处理有效裁决、无结果和派发错误 | `None`、`Some(false)` 和 JSON `null` 继续询问；零和空字符串是有效结果 |
| 决定是否执行并处理结果 | waterfall 或 waterfall_async 包住实际操作 | 通过 step.next() 继续，最多一次。直接返回则跳过后续步骤 |

**联调前先核对触发位置。** 在契约中声明 before 后，流程插件仍须在实际操作前调用对应接口并处理决定。单独发送 emit 通知不能替代审批。监听异常、未收到批准和明确拒绝都应有约定的处理方式。

**谁启动插件**　产品决定选用哪些插件。联调时由操作员提交 load 命令，产品接入时由装配程序提交目标。底座读入经批准的声明，在作用域内核对服务及依赖。条件满足后，宿主校验制品摘要、ELF 和 SDK 构建标识，加载相应动态库，调用 SDK 生成的工厂。工厂执行插件的 apply，待装配成功后统一发布服务和监听。

**谁触发业务**　A 只认识 catalog 的公开方法，不需要知道 B 的包名、路径、函数地址和内部实现。首次业务请求由控制台的 render 触发。新增同一契约的提供方，消费方可以沿用已有调用。新增一个从未被使用的服务，产品仍需配置调用入口或接入需要它的消费方。拷贝一个 .so 文件不会自动执行其中的业务代码。

## 2　示例插件与构建产物

| 角色 | 维护范围 | 交付内容 |
|---|---|---|
| 契约维护方 | [contracts](contracts/src/lib.rs) | 共同确认服务接口、事件主题、派发方式、Hook 阶段、入参、返回值和版本。样例中的业务约定由参与方维护 |
| 报告插件 A | [unit-a](unit-a/src/lib.rs) | 实现 report，声明必须依赖 catalog |
| 目录插件 B | [unit-b](unit-b/src/lib.rs) 和 [unit-b2](unit-b2/src/lib.rs) | 在同一个插件 ID 下实现两版 catalog。查询 report 是可选操作 |
| 流程插件 C | [unit-flow](unit-flow/src/lib.rs) | 提供 flow 服务，声明并触发事件和 Hook，按批准结果决定是否调用 report |
| 审批插件 D | [unit-guard](unit-guard/src/rules.rs) 和 [第二版入口](tests/guard2.rs) | 不导出服务。通过 ctx 注册通知、审批和包裹调用的监听器 |
| 产品集成方 | [联调宿主](../../host/src/main.rs) 和 [产品 profile](profiles/lab/profile.json) | 引入契约类型、审批制品、提交装配目标、触发更新和回退 |

### 插件作者

开发机准备 Rust 1.98.1 和系统链接器。联调包中的编译器元数据要求同一目标平台和工具链。按需修改对应插件的 `src/lib.rs`，在源码包根目录执行对应的构建命令。各插件共享契约，不依赖其他插件的实现源码。使用仓库源码且未下载过编译依赖时，先运行 `cargo +1.98.1 fetch --locked --manifest-path host/Cargo.toml`，再按第 1 节运行 prepare。

~~~sh
kernel build unit-a
kernel build unit-b
kernel build unit-flow
kernel build unit-guard
~~~

目录插件支持在宿主运行期间独立构建新版本。

~~~sh
kernel build directory-r3 --src sdk/interop/unit-b2/src/lib.rs
~~~

各单位可以在不同源码目录、Cargo 缓存和输出目录下[独立构建](../../docs/ctx-sdk/handbook-runtime.md#不同单位独立构建)。使用同一版源码、目标平台、工具链和构建模式，运行 `kernel sdk-id` 核对兼容标识。

将 `dist/directory-r3/` 目录交给集成方。目录中只有 `directory-r3.so` 和 `plugin.json`。构建工具从插件声明生成清单，`dylib` 字段记录摘要、兼容信息和 Rust 接口声明。这些信息仅用于交付与安装，不进入 ctx 消息信封。

### 产品集成方

将收到的 `directory-r3/` 目录放入 `dist/`，通过受信的评审记录取得动态库的 SHA-256，并将下列命令中的变量替换为已批准的值。

~~~sh
kernel install directory-r3 --profile lab --sha256 "$APPROVED_SHA256"
~~~

在原控制台输入 `load directory-r3` 和 `render 42`。需要退回上一版时，输入 `load unit-b`。每次交付使用不同的制品名，保留原文件供回退。回退代码不会撤销已经提交的外部写入。

### 为已有服务添加新提供方

新插件可以使用全新的 ID。以[第三方提供的目录服务](tests/new_provider.rs)为例，插件 ID 为 extra-directory。它实现 catalog，与 A 没有源码依赖。集成方在当前 profile 的 `profile.json` 中加入 `{"id":"extra-directory","name":"extra","disabled":true}`，然后按上述流程批准制品。示例中先执行 `remove directory` 撤下 B，再执行 `load extra` 选用新提供方。等候 catalog 的 A 会重新激活，`render 42` 返回 Report/extra-42。整个过程无需修改或重编 A 和宿主。

~~~sh
kernel build extra --src sdk/interop/tests/new_provider.rs
kernel install extra --profile lab --sha256 "$APPROVED_EXTRA_SHA256"
~~~

联调宿主每次 load 从 profile 重新核对允许使用的插件 ID。删除条目只限制后续加载。撤下已运行的插件要显式执行 `remove 插件ID`。该示例的进程最多登记 256 个不同 ID，每个 ID 最长 128 字节，换版复用同一个 ID。新增已有契约的实现，或随插件声明引入新的异步服务、事件和 Hook 契约，都可以由运行中的联调宿主装入。未知契约须由现有产品准入流程批准，不会绕过插件 ID 和制品校验。

动态库与宿主具有相同的进程权限，只加载受信代码。集成方独占批准清单和制品目录的写权限。默认每个动态库有专用的生命周期管理线程。审核确认插件满足共享运行条件后，可在 `kernel install` 命令末尾加 `--shared`。四个示例共用一个管理线程。

带事件的插件需要同步传递 Hook 返回值。其回调及相关服务借用本次调用的执行环境，不会在专用线程上隔离运行。无论是否加 `--shared`，此类插件均须支持协作式执行，不得阻塞、在宿主线程留下私有线程局部状态、保留外部唤醒器或启动脱离管理的任务。监听器的权限来自监听方自身。换库期间宿主可短暂使用回收线程。

## 3　编写动态库插件

写动态库时，可以把 [unit-a](unit-a/src/lib.rs) 的入口简化为下面几行。报告插件启动时就需要目录服务，所以保留 `inject(CatalogService)`。宏会从 `ctx.provide` 推导它提供的服务。

~~~rust
#[plugin(name = "reports", inject(CatalogService))]
fn apply(ctx: _) {
    ctx.provide(ReportService, Reports)?;
}
~~~

如果插件可以先启动，调用时才需要另一个动态库提供的服务，直接用 `ctx.get(MemoryService)?`。当前作用域允许查找时，宿主会校验客户端契约和版本。服务暂时不可用，查询返回 `None`。如果一组监听器只在服务就绪时才有用，用 `ctx.inject([MemoryService], |child| { … })?` 挂载，服务撤下时宿主会清理这组监听器。这两种用法都可以省去 `optional(MemoryService)`。

联调示例还演示了另一种情况。`prepare --examples` 把 `ReportService` 等契约编进了宿主。[unit-b](unit-b/src/lib.rs) 用 `optional(ReportService)` 显式绑定这个内置契约。这样目录插件可以先启动，报告插件就绪后，目录插件也可以调用它。

在动态库中，把入口和使用上下文的服务实现放在同一个 `#[plugin]` 内联模块内，即可使用下表中的写法。可直接构建[问候服务](basic/dev.rs)和[记忆召回](basic/recall.rs)。

| Cordis / DSH | Rust 动态库 | 语义 |
|---|---|---|
| 插件的 inject 声明 | `#[plugin(inject(CatalogService))]` | 目录服务就绪后才执行整个插件的 apply。撤回服务会停用插件 |
| `ctx.inject(['memory'], mount)` | `ctx.inject([MemoryService], mount)?` | 服务就绪时只挂载这部分功能，插件的其他功能照常运行 |
| apply(ctx) | apply(ctx) | 每次激活执行一次，支持同步和异步入口。初始化成功后才对外提供服务 |
| `ctx.provide('catalog', store)` | `ctx.provide(CatalogService, store)?` | 在当前作用域登记本实例的实现 |
| ctx.catalog.getLabel(id) | ctx.catalog().get_label(id).await? | 服务键和公开方法名分别为 catalog 和 getLabel。共享契约指定 rename_all = "camelCase" |
| ctx.get('report') | `ctx.get(ReportService)?` 或 `ctx.get("report")?` | 按契约或服务名查找，当前作用域不可见时返回 `None` |
| `ctx.isolate('catalog')` | `ctx.isolate(CatalogService)` | 只隔离指定服务，未提供时不回退到外部实现 |
| `ctx.set('catalog', store)` | `ctx.set(CatalogService, store)?` | 只更新当前挂载提供的单实例服务。在途调用沿用原实现，后续调用使用新实现 |
| `ctx.on(topic, fn)`、`ctx.once(topic, fn)` | `ctx.on(E, handler)?`、`ctx.once(E, handler)?` | 在 apply 中登记，返回可主动撤销的 ListenerDisposer。运行中登记需要 await，返回受插件生命周期管理的 Fiber |
| `ctx.emit`、`ctx.parallel` | `ctx.emit(E, data)?`、`ctx.parallel(E, data).await?` | 同步通知或等待所有异步监听结束，单个监听失败后继续分发，最后汇总错误 |
| `ctx.bail`、`ctx.serial` | `ctx.bail(E, data)?`、`ctx.serial(E, data).await?` | 按顺序同步或异步询问，遇到有效结果停止。无结果、false、JSON null 表示继续，零和空字符串是有效结果 |
| `ctx.waterfall` | `ctx.waterfall(E, data, next)?` 或 `ctx.waterfall(E, data, \|\| async { … }).await?` | 由契约选定同步或异步。每层可改写返回值，省略 next 可跳过后续环节，每层最多调用一次 next |
| `ctx.events.dispatch` | `ctx.events().dispatch(E)?` | 按当次筛选取得回调快照。实际调用时仍检查撤销状态与权限 |

### 事件声明和接入

事件和 Hook 可随插件源码声明，示例宿主通过 `with_incremental_events()` 接纳经批准的新主题。产品也可预先登记已知的强类型契约，通过 `Contracts::add_event` 登记事件，通过 `Contracts::add_hook_phase` 登记指定阶段的 Hook。自定义载荷可直接使用 SDK 导出的 serde，参见[示例契约](contracts/src/lib.rs)的 ReviewRequest。

~~~rust
#[event(topic = "flow/deny", version = "1.0", dispatch = "bail",
        payload = u64, result = String, wire)]
pub struct Deny;
~~~

发布方在业务操作前调用 `ctx.bail::<Deny>(&id)?`，并处理返回值。动态库的 `#[plugin]` 宏可以从入口或内联模块中对上下文的直接调用推导事件声明。跨文件调用可显式声明 `emits(Deny)`。下面的监听方指定了 Hook 阶段，并在回调中取得自己的上下文。

~~~rust
use plugin_contracts::Deny;
use plugin_sdk::prelude::*;

#[plugin(name = "reviewer", hook_phase(Deny, "before"))]
fn apply(ctx: _) {
    ctx.on(Deny, |ctx, id| {
        eprintln!("{} reviewing {id}", ctx.component());
        Ok((*id == 13).then(|| "denied".into()))
    })?;
}
~~~

只需要数据时写 `ctx.on(Deny, |id| …)?`。只监听一次时改用 `ctx.once`。异步事件的闭包可以直接返回 `async move { … }`。Hook 阶段需要与宿主或首个获准监听方的声明一致。先装入发布方不会固定阶段。自定义 reviewer 首次接入时要加入准入名单。

- 监听选项放在回调后面，例如 `ctx.on(Requested, |_| Ok(()), true)?` 把监听器放在队首。全局监听仍需相应权限。像 [unit-guard](unit-guard/src/rules.rs) 这样同时用于内置插件和动态库的源码，可以继续使用显式的 `on_with_ctx` 和 `Box::pin`。
- 用 with_receiver 显式传递当前调用的接收对象，回调内用 receiver 读取。filter 可按插件标识和作用域筛选监听器。跨库建议传递双方共享契约中定义的数据类型，不外传插件对象、函数地址或借用。
- 通过 ctx.publish 和 ctx.subscribe 读写 emit 主题的有界消息历史。订阅者可使用 poll、wait 和 wait_async，异步调用中使用 wait_async。即时通知与消息历史相互独立，Hook 不进入历史。
- 底座可撤销通过 ctx 注册的监听。主动撤销时，启动阶段保留的令牌调用 dispose，运行时新建的 Fiber 调用 dispose 或 dispose_async。插件停用后无需手动清理这些订阅。

动态库服务支持同步和异步方法混用，调用方统一使用 `.await?`。`apply` 可同步或异步。服务和异步监听器共享实例并发额度，默认由宿主自动调节。要求单实例串行时使用 `scheduling = Scheduling::SINGLE`。在 `apply` 中用 `ctx.plugin` 登记子插件，用 `ctx.inject` 按依赖启停局部监听。`ctx.isolate` 限定私有服务的可见范围，`ctx.effect` 将清理操作绑定到所属挂载。[局部挂载与清理](../../docs/ctx-sdk/dylib-api.md#局部挂载与清理)列出了启动和调用阶段的写法。

## 4　替换与撤下

- **兼容换版**。本例中 directory 只提供 catalog。新库先在独立实例中完成初始化，接口、声明和权限关系保持一致后再切换。旧调用完成并释放旧实例后，宿主核实旧映射已经消失。
- **带监听或局部挂载的换版**。宿主通过 `replace_or_select` 判断能否单独更新服务。涉及监听、子插件、私有服务或清理动作时，按完整装配目标一起提交。初始化或装配失败时保留当前绑定。提交成功后，在途回调保留原绑定，后续调用使用新绑定。
- **撤下再装**。必需依赖撤回时，消费方停用。重新提供服务后，底座重新装配消费方。可选依赖撤回不会使消费方整体停用。
- **不兼容变更**。版本、方法、参数个数、Rust 声明签名或声明的服务集合不符时，拒绝直接替换。涉及多个导出服务或依赖关系变化时，应提交完整目标并重新评审。新增异步服务、事件和 Hook 可使用新插件 ID 随声明装入，双方共用新契约源码。需要不兼容的事件或 Hook 形状时，使用新的主题名；卸载插件不会解除已批准的旧主题契约。

## 5　验证与源码构建

可在另一终端执行 `kernel serve --profile lab`，按[命令说明](../../docs/ctx-sdk/handbook-host.md#使用-profile-启动)查询和装卸插件。交互示例使用的 `render`、`action` 等命令请在 `kernel console --profile lab` 中执行。

<!-- repository-only -->
仓库的[验证指南](../../verification/README.md)包含跨目录交付、服务与 Hook 在线换版、失败回退、并发控制、Cordis 行为对照和动态库回收测试。测试驱动位于 `tests/`，不随插件开发源码包交付。
<!-- /repository-only -->
