# Rust 插件联调与验证

底座进程的入口为 [host/src/main.rs](../../host/src/main.rs)。`lab.py` 调用构建工具并启动同一个 `plugin-host`。常驻运行用 `serve`，交互联调用 `console`。详见[底座进程入口](../../docs/ctx-sdk/handbook-host.md#底座进程入口)。

**开发入口**　所有 Rust 插件都使用 `plugin-sdk`。`lab.py build` 从普通的 `#[plugin]` 入口构建动态库，自动生成一份 `plugin.json`。插件运行不依赖网关、Node.js 或消息中间件。参见[编写插件](../../docs/ctx-sdk/handbook-plugins.md)和[动态库接口范围](../../docs/ctx-sdk/dylib-api.md)。

**构建要求**　宿主、SDK 和插件须使用匹配的目标平台、Rust 工具链和 ABI。运行 `check` 需要完整示例，开发自有插件可用 `prepare --minimal` 跳过示例契约和示例插件。

**调用服务**　业务代码直接使用 `ctx.catalog()`。可选服务通过 `ctx.get(ReportService)?` 获取强类型客户端。服务名来自请求或配置时，直接使用 `ctx.get(key)?`，无需枚举目录。已声明的服务使用原有绑定，未声明的增量服务需由产品配置 `discover` 授权。参见[操作步骤和编译范围](../../docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务)。执行 `python3 sdk/interop/tests/discovery.py` 可验证随机服务键、换版、撤回、权限和编译次数。

**空宿主示例**　按[运行步骤](../../docs/ctx-sdk/handbook-runtime.md#新插件如何调用后装入的服务)准备好最小宿主后，运行 `python3 sdk/interop/late_memory.py`。示例先启动空宿主，再分别构建、装入 [memory](basic/memory.rs) 和 [reader](basic/reader.rs)。二者只共享 [memory_api.rs](basic/memory_api.rs)。`reader` 使用 `ctx.memory().search(query)` 发起调用。该示例还检查必需依赖撤回后调用方的停用与恢复。

**局部功能示例**　沿用 `prepare --minimal` 准备的环境，运行 `python3 sdk/interop/scoped_memory.py`。先启动 [reader](basic/scoped_reader.rs)，再插入、撤下和恢复记忆服务。四次查询依次得到 `basic → AIOS → basic → AIOS`，父插件的实例和映射不变。运行 `python3 sdk/interop/tests/scopes.py` 可检查运行中挂载、隔离服务、单实例更新与清理。安装 `sdk/cordis` 的锁定依赖后，`node sdk/interop/tests/scoped_reference.mjs` 可对照两侧的查询结果。

## 独立运行与嵌入应用

底座进程和宿主库使用同一套 profile、装配与卸载逻辑。应用可直接依赖 `host/`，在现有 Tokio 运行时中调用 `plugin_host::Host`。见[嵌入宿主](../../docs/ctx-sdk/handbook-host.md#在应用中嵌入宿主)。

常规插件换版只需构建、审核并装入对应的插件。需要单独更新宿主程序时，指定待更新的 `PLUGIN_SDK_HOME` 并执行 `python3 sdk/interop/lab.py rebuild-host`。仅当 SDK、ABI 和标准库校验通过时才替换可执行文件。环境变量和重启要求见[更新宿主](../../docs/ctx-sdk/handbook-runtime.md#只更新宿主程序)。

在仓库根目录执行 `cargo fetch --locked` 和 `python3 tools/check_dylib.py`，可在临时运行目录中回归独立宿主、应用嵌入、在线替换与失败回退。

## 1　先运行一次

在 Linux 上从源码构建。准备 Rust 1.98.1、系统链接器和 Python 3.9 或以上版本。运行宿主的环境需可读取 procfs，并能从封存的 memfd 加载动态库。首次构建需要下载锁定的依赖，已有本地缓存时可直接构建。

~~~sh
cargo +1.98.1 fetch --locked --manifest-path host/Cargo.toml
python3 sdk/interop/lab.py prepare
python3 sdk/interop/lab.py check
python3 sdk/interop/lab.py console
~~~

默认运行目录为 `target/dylib-lab/`，其中 `plugins/profiles/lab/profile.json` 是默认 profile。它统一配置插件制品、启停、参数和并发预算。用 `--profile 名称` 选择其他组合。默认 lab profile 保留以下手动联调步骤。

check 在外部向宿主发送测试命令。console 使用 exec 直接进入 Rust 宿主。宿主在自己的进程内加载每个插件。逐行输入下表中的命令即可查看结果。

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
| `status` | pid 是宿主进程号。children 应为空。workers 统计插件工作线程，shared_workers 和 dedicated_workers 分别统计共享与专用线程。mapped 中的 serial 和 inode 标识插件实例与动态库映射 |
| `stop` | 退役全部插件，输出最后的映射和回收状态后退出 |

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
python3 sdk/interop/lab.py build unit-a
python3 sdk/interop/lab.py build unit-b
python3 sdk/interop/lab.py build unit-flow
python3 sdk/interop/lab.py build unit-guard
~~~

目录插件支持在宿主运行期间独立构建新版本。

~~~sh
python3 sdk/interop/lab.py build directory-r3 --src sdk/interop/unit-b2/src/lib.rs
~~~

各单位可以在不同源码目录、Cargo 缓存和输出目录下[独立构建](../../docs/ctx-sdk/handbook-runtime.md#不同单位独立构建)。使用同一版源码、目标平台、工具链和构建模式，运行 `python3 sdk/interop/lab.py sdk-id` 核对兼容标识。

将 `dist/directory-r3/` 目录交给集成方。目录中只有 `directory-r3.so` 和 `plugin.json`。构建工具从插件声明生成清单，`dylib` 字段记录摘要、兼容信息和 Rust 接口声明。这些信息仅用于交付与安装，不进入 ctx 消息信封。

### 产品集成方

将收到的 `directory-r3/` 目录放入 `dist/`，通过受信的评审记录取得动态库的 SHA-256，并将下列命令中的变量替换为已批准的值。

~~~sh
python3 sdk/interop/lab.py approve directory-r3 --sha256 "$APPROVED_SHA256"
~~~

在原控制台输入 `load directory-r3` 和 `render 42`。需要退回上一版时，输入 `load unit-b`。每次交付使用不同的制品名，保留原文件供回退。回退代码不会撤销已经提交的外部写入。

### 为已有服务添加新提供方

新插件可以使用全新的 ID。以[第三方提供的目录服务](tests/new_provider.rs)为例，插件 ID 为 extra-directory。它实现 catalog，与 A 没有源码依赖。集成方在当前 profile 的 `profile.json` 中加入 `{"id":"extra-directory","name":"extra","disabled":true}`，然后按上述流程批准制品。示例中先执行 `remove directory` 撤下 B，再执行 `load extra` 选用新提供方。等候 catalog 的 A 会重新激活，`render 42` 返回 Report/extra-42。整个过程无需修改或重编 A 和宿主。

~~~sh
python3 sdk/interop/lab.py build extra --src sdk/interop/tests/new_provider.rs
python3 sdk/interop/lab.py approve extra --sha256 "$APPROVED_EXTRA_SHA256"
~~~

联调宿主每次 load 从 profile 重新核对允许使用的插件 ID。删除条目只限制后续加载。撤下已运行的插件要显式执行 `remove 插件ID`。该示例的进程最多登记 256 个不同 ID，每个 ID 最长 128 字节，换版复用同一个 ID。新增已有契约的实现，或随插件声明引入新的异步服务、事件和 Hook 契约，都可以由运行中的联调宿主装入。未知契约须由现有产品准入流程批准，不会绕过插件 ID 和制品校验。

动态库与宿主具有相同的进程权限，只加载受信代码。集成方独占批准清单和制品目录的写权限。默认每个动态库有专用的生命周期管理线程。审核确认插件满足共享运行条件后，可在 approve 命令末尾加 `--shared`。四个示例共用一个管理线程。

带事件的插件需要同步传递 Hook 返回值。其回调及相关服务借用本次调用的执行环境，不会在专用线程上隔离运行。无论是否加 `--shared`，此类插件均须支持协作式执行，不得阻塞、在宿主线程留下私有线程局部状态、保留外部唤醒器或启动脱离管理的任务。监听器的权限来自监听方自身。换库期间宿主可短暂使用回收线程。

## 3　开发者看到的接口

~~~rust
#[plugin(name = "reports", inject(CatalogService), provide(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.provide::<ReportService>(Reports)
}
~~~

A 处理调用时执行 `ctx.catalog().get_label(id).await?`。B 通过 `ctx.get(ReportService)?` 查询可选服务。若双方都把对方声明为启动必需项，底座会识别依赖环。需要双向协作时，要先区分启动条件和调用时的可选能力。

| Cordis / DSH | 本次 Rust 动态库联调 | 语义 |
|---|---|---|
| inject | #[plugin] 的 inject | 必需服务就绪后才执行 apply。撤回必需服务会停用消费方 |
| apply(ctx) | apply(ctx) | 每次激活执行一次，支持同步和异步入口。初始化成功后才对外提供服务 |
| ctx.provide('catalog', store) | ctx.provide::<CatalogService>(store) | 在当前作用域登记本实例的实现 |
| ctx.catalog.getLabel(id) | ctx.catalog().get_label(id).await? | 服务键和公开方法名分别为 catalog 和 getLabel。共享契约指定 rename_all = "camelCase" |
| ctx.get('report') | ctx.get("report")? | 按名返回当前调用的服务代理或 None。本例用 optional 声明访问范围，强类型查询可传入 ReportService |
| ctx.set | `ctx.set::<CatalogService>(store)?` | 只更新当前挂载提供的单实例服务。在途调用沿用原实现，后续调用使用新实现 |
| ctx.on、ctx.once | ctx.on::<E>、ctx.once::<E> | 在 apply 中登记，返回可主动撤销的 ListenerDisposer。运行中登记需要 await，返回受插件生命周期管理的 Fiber |
| ctx.emit、ctx.parallel | ctx.emit::<E>、ctx.parallel::<E> | 同步通知或等待所有异步监听结束，单个监听失败后继续分发，最后汇总错误 |
| ctx.bail、ctx.serial | ctx.bail::<E>、ctx.serial::<E> | 按顺序同步或异步询问，遇到有效结果停止。无结果、false、JSON null 表示继续，零和空字符串是有效结果 |
| ctx.waterfall | ctx.waterfall::<E>、ctx.waterfall_async::<E> | 由契约选定同步或异步。每层可改写返回值，省略 next 可跳过后续环节，每层最多调用一次 next |
| ctx.events.dispatch | ctx.events().dispatch::<E>() | 按当次筛选取得回调快照。实际调用时仍检查撤销状态与权限 |

### 事件声明和接入

事件和 Hook 可随插件源码声明，示例宿主通过 `with_incremental_events()` 接纳经批准的新主题。产品也可预先登记已知的强类型契约，通过 `Contracts::add_event` 登记事件，通过 `Contracts::add_hook_phase` 登记指定阶段的 Hook。自定义载荷可直接使用 SDK 导出的 serde，参见[示例契约](contracts/src/lib.rs)的 ReviewRequest。

~~~rust
#[event(topic = "flow/deny", version = "1.0", dispatch = "bail",
        payload = u64, result = String, wire)]
pub struct Deny;
~~~

发布方在 #[plugin] 中声明 `emits(Deny)`，在业务操作之前调用 `ctx.bail::<Deny>(&id)?` 并处理返回值。监听方的最小实现如下。

~~~rust
use plugin_contracts::Deny;
use plugin_sdk::prelude::*;

#[plugin(name = "reviewer", hook_phase(Deny, "before"))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    ctx.on::<Deny>(|id| Ok((*id == 13).then(|| "denied".into())))?;
    Ok(())
}
~~~

普通监听使用 observes，裁决和包裹调用可用 hooks。指定阶段的 Hook 要与产品预登记或首次获准监听声明的阶段一致。发布方和监听方可以分别装入；先装发布方不会替监听方选定阶段。hook_phase 只描述约定，底座不会自动给任意服务插入审批步骤。插件声明定义访问范围，ctx.on 才真正注册回调。自定义 reviewer 首次接入时要加入准入名单。

- 用 on_with_ctx 和 once_with_ctx 取得监听方的 ctx。on_with_options 和 on_with_ctx_options 支持 once、prepend、global。on_global 可跨越接收对象筛选，仍需具备相应权限。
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

~~~sh
python3 sdk/interop/lab.py check --late-build --repeat 128
node sdk/interop/tests/cordis.mjs
~~~

第一条在宿主运行期间分别编译新版目录插件、新提供方和新版审批插件。逐次核对双向调用、审批结果、真实执行次数、异常回退、换版、撤销和库映射。它在临时目录中操作，不会改动随包的准入名单。第二条在 Node.js 上运行随包 Cordis 4.2.1 原版实现，对照同一组服务调用、依赖变化、事件计数和 Hook 结果。Node.js 仅用于对照测试。

**独立制品接入验证**　运行 `python3 native/dylib/verification/late_listener.py`。脚本在临时目录单独构建[第五个插件](../../native/dylib/verification/late_listener.rs)。集成方只接收 `outside.so` 和 `plugin.json`。验证未批准的 ID 无法接入，获准后仅能使用自身权限，撤下后保留原四个插件实例。此检查需要 Rust 1.98.1。同一份监听插件源码也可用普通 SDK 检查。

~~~sh
cargo +1.98.1 check --locked --offline --manifest-path sdk/interop/unit-guard/Cargo.toml --test late_listener
~~~

遇到监听异常时，宿主按派发顺序返回失败插件、主题、主版本和原因。通知型监听器失败后，其余有效监听器仍会收到本次事件。裁决型 Hook 报错时，调用方应向上返回错误。请勿将报错当作批准。

若本机安装了 strace 且允许跟踪自己启动的进程，还可运行 `python3 sdk/interop/tests/process.py`。脚本在外部跟踪 Rust 宿主的完整生命周期，检查有无短暂启动的子进程，区分工作线程、回收线程和独立进程。

在源码环境下重建，或修改共享契约后重建全套联调组件，可执行以下命令。为避免替换正在使用的编译环境，请使用独立目录。

~~~sh
export PLUGIN_SDK_HOME="$PWD/target/my-dylib-lab"
python3 sdk/interop/lab.py prepare
python3 sdk/interop/lab.py check
~~~

常规 Cargo 构建产生项目定义的内置库。独立交付使用本指南的 `build` 命令，插件使用 `plugin_sdk` 入口。构建工具校验配套的 SDK 与 ABI。每个插件只编译一次，构建端从本次制品读取声明，无需运行插件的 `apply`。

## 验证公开 SDK

在源码包根目录执行下列命令。示例先启动一个不含业务契约的宿主，再单独编译、装入插件。`late_init.py` 检查启动、服务调用和停用时的依赖绑定。`optional_init.py` 验证热替换时的可选服务查询、失败回退和清理。`public_hooks.py` 验证同步与异步 `waterfall`、裁决、事件通知和监听插件热替换。`project_name.py` 验证插件项目与底座目录、内部包名相互独立。

~~~sh
export PLUGIN_SDK_HOME="$PWD/target/minimal-host"
python3 sdk/interop/lab.py prepare --minimal
python3 sdk/interop/tests/late_init.py
python3 sdk/interop/tests/optional_init.py
python3 sdk/interop/tests/public_hooks.py
python3 sdk/interop/tests/project_name.py --image
~~~

要检查内置构建及 Rust 公开接口，先拉取 SDK 和宿主清单中锁定的依赖，再执行以下命令。接口检查比较方法名、使用阶段和异步声明，运行测试验证调用结果。`project_name.py` 需要 Python 3.11 及以上版本。

~~~sh
cargo +1.98.1 fetch --locked --manifest-path sdk/Cargo.toml
cargo +1.98.1 test --locked --manifest-path sdk/interop/unit-guard/Cargo.toml --test portable
RUSTUP_TOOLCHAIN=1.98.1 python3 sdk/interop/tests/project_name.py --resident
RUSTUP_TOOLCHAIN=1.98.1 python3 sdk/interop/tests/context_surface.py
~~~

## 验证动态库之间的异步调用

示例的 caller 通过 `ctx.probe().echo(id).await` 调用独立编译的 provider。两份插件均未显式声明并发能力。服务提供方只导出异步方法，每次调用等待 10 毫秒。两份插件只编译一次，测试分别限制子进程的 CPU 亲和性，结束后恢复。控制台操作的外层截止时间保持为 5 秒。

~~~sh
python3 sdk/interop/lab.py prepare --minimal
python3 sdk/interop/tests/default_admission.py
python3 sdk/interop/tests/backpressure.py
python3 sdk/interop/tests/backpressure.py --compare --requests 1000 --rounds 5
~~~

`--compare` 将自动调节与固定为进程可用 CPU 并行度的产品预算交替运行。也可重复传入 `--fixed N`，对照指定的产品预算。所有对照组使用同一对插件，测试参数不会写入宿主的默认配置。

`first` 是首个响应前观察到的同时执行数，`peak` 是整批执行峰值。各请求共用一个开始时间，`p95_ms` 包含发送等待，`batch_ms` 还包含测试控制台的命令往返。`hwm_kib` 是宿主进程的峰值 RSS。若固定对照未能在 5 秒内返回，`parent_timeout` 标识整批超时，`finished_at_provider` 单独记录服务端已完成数。此实验只衡量等待型服务，不代表模型推理或 CPU 密集型计算的耗时。

### 混合服务与监听器的并发验证

先运行 `python3 sdk/interop/lab.py prepare --minimal`，再运行 `python3 sdk/interop/tests/combined_admission.py`。示例在空宿主中独立构建两个动态库。提供方同时实现异步服务、同步状态读取、事件监听及两类 Hook。调用方通过服务、并行通知、顺序裁决和异步 waterfall 发起交错请求。

输出中的 `peak` 是同一实例实际同时处理的请求数。对照组分别检查自动调节、产品指定总额度及插件显式串行。第二组去掉服务，仅保留事件和 Hook，检查监听器能否独立参与调度。
