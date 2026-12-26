# 十一项准则的实现与验收

[项目设计准则](architecture.md#项目设计准则)要求十一项能力同时成立。内核通过 `Kernel::set_target` 保存每个作用域的目标装配，通过统一 `Context` 追踪实例及其登记项。标准版、增强版和精简版的[配置入口](https://git.xiling.dev/Tenon/examples/src/branch/main/src/config.rs)共用这条路径。

| 设计准则 | 底座行为 | 验收方法 |
| --- | --- | --- |
| 1. 卸载时撤销副作用 | [单项操作](../src/effect.rs)可以提前撤销。[组件资源](../src/resource.rs)按登记逆序释放剩余项。同步与异步清理共用一个栈。启动失败也回滚，清理报错继续处理余项。 | 多个调用同时撤销同一项，或连续两次取消等待，撤销动作只执行一次，完成前资源保持占用。清理失败的独占资源保持隔离。 |
| 2. 多插件独立撤销 | [实例 Context](../src/context.rs)区分同名插件、并发候选和同名重建的作用域。服务、监听、Hook 和共享配置按实例登记。 | 交错撤下、重装和清理旧实例，核对其他插件的登记、配置合并结果及替代实例保持有效。 |
| 3. 依赖变化时自动启停或换绑 | [目标装配](../src/runtime/composition.rs)记录缺失的注册、必需依赖和备选顺序。注册变化、健康报告或关键任务失败触发重新解析。 | 补登记后等待方启动，失效后依赖分支撤下，备用实现接管，新健康报告恢复首选实现。旧报告被拒绝。 |
| 4. 不同作用域独立绑定 | 子作用域继承父级服务，允许按服务地址覆盖或隔离，也可按配置类型隔离。父级服务在自己的作用域解析下游依赖。 | 验证三层继承、禁止隔离地址回退。改换父级、解除继承、隔离、本地覆盖和同名重建后，旧授权都不能恢复。 |
| 5. 替换时保持调用内一致 | 一次准入固定服务、配置和调用内同步监听。正常切换允许旧调用完成。故障撤回会拒绝再次进入故障分支。 | 新旧调用并行读取各自的服务、配置和监听。最后的任务或调用离开后触发[回收](../src/runtime/reaper.rs)，父级等待子级释放引用。 |
| 6. 动态装配最终收敛 | [依赖图](../src/assembly.rs)确定启动顺序。相同输入选择相同提供者及监听顺序。重复提交等值配置复用健康实例。 | 比较分步装配与一次装配，核对服务、监听及回调失败前的执行结果。独立算法计算每次健康变更后可运行的全部组件。 |
| 7. 递归组装 | [父子归属](../src/runtime/composition/children.rs)独立于服务声明。父插件只能在宿主授权内控制直接子插件。有效请求随发起实例保留。 | 检查无授权、借用凭据、跨级操作、并发提交、同名换版、重挂载及旧请求与新服务的地址冲突。 |
| 8. 局部功能独立启停 | 子功能拥有自己的依赖、状态和清理动作。未请求的授权不占实例名额，不触发启动。 | 子功能等待登记、依赖失效后恢复，核对父组件和兄弟组件的身份不变。显式关闭后补登记不应使子功能复活。 |
| 9. 依赖访问约束 | [服务调用](../src/service.rs)按声明、接口类型、地址、单项或组以及两端状态检查。归属关系不授予服务访问权。 | 访问未声明的父服务时拒绝。撤回使用方后，再次调用先前取得的服务组成员也被拒绝。清理仍使用原依赖。 |
| 10. 按使用方定制服务 | [服务配置](../src/interception.rs)按作用域和直接使用方依次合并，按声明地址和实际地址分别解析。 | 核对同一服务的别名、服务组、嵌套调用、继承隔离和多层配置。新旧调用各自读到对应修订的值。 |
| 11. 激活过程保持依赖一致 | [准备检查](../src/runtime.rs)和[提交检查](../src/rules.rs)拒绝过期输入。候选在提交前保持私有，失败和取消会回滚。 | 在子插件启动挂起时替换父插件。旧候选不得再次进入启动代码，已登记的动作逆序撤回，服务不可见。 |

## 行为验证

- **监听与定时器撤销（1、2、5、9）。** [并发快照](../tests/inline_events.rs)在一次性监听执行中再次枚举和调用旧快照，检查筛选时撤销、释放捕获对象与资源登记同步消失。[定时器](../sdk/tests/timers.rs)检查多方撤销只有一个成功、排队时撤销、繁忙重试和卸载取消。[局部上下文](../tests/ctx.rs)分别检查作用域关闭、最后一个强引用消失、任务完成、任务报错和执行器放弃任务时的登记状态，也检查一次性任务从列表消失后仍能完成当前回调。
- **按调用解析注入配置（4、8、10）。** [原版对照](../verification/concurrency/cordis-sdk/compare.test.mjs)区分普通子插件、空依赖和同名依赖的重新声明。[受管调用](../sdk/cordis/tests/local.test.mjs)核对并发嵌套调用的注入来源、各自的拦截配置与实际排队数。
- **服务满载时的等待与回收（1、4、5、6、9、11）。** [服务通道](../tests/scheduling.rs)覆盖无缓冲、条数或字节耗尽、同一轮转中的交接与取消、超时、撤权及作用域退出。顶层调用等待共享额度前归还目标名额，避免持有名额阻塞当前调用的下游。[任务组](../tests/task_scope.rs)走同一条准入路径。[SDK 测试](../sdk/tests/channels.rs)检查请求结果、队列峰值和拒绝计数，并保留显式快速失败对照。[JS 专用通道](../sdk/cordis/tests/delegated.test.mjs)检查待发请求的取消、顺序交接、撤权及最终回执。
- **可重入实例的自动调节（1、4、9）。** [自动调节测试](../src/scheduling/service/window.rs)覆盖不同 CPU 并行度、声明上限、处理负载变化和串行下游回退。[双动态库联调](../sdk/interop/tests/backpressure.py)在不同 CPU 亲和性下复用同一对插件，通过逐项校验结果、首批并发和执行峰值，区分机器可用资源与产品显式预算。进程亲和性仅用于测试。插件启动不改系统配置。
- **调节期间的循环等待（1、4、9）。** [等待图](../src/scheduling/waits.rs)按实际调节后的名额判断互等。单元测试让两个服务双向调用，检查扩张后能借助空余名额继续执行、缩减保留必要名额、多次子调用只计一次占用，彻底互等时仍可检测。排空后删除动态容量记录。对应模型见 [CapacityWaits](../verification/CapacityWaits.tla)。
- **跨进程调用（1、4、9）。** [桥接压力用例](../bridge/tests/pressure.rs)分别核对接收方受管等待及显式快速失败。服务配额耗尽与连接在途帧受限各自独立，分别验证取消、后续调用及连接计费归零。

- [分片与通道委托](../tests/local_channel.rs)覆盖准则 1、4、5、9、11。多线程归还和首次入队相遇时，核对名额、等待项、接纳数及唯一通道归属。专用通道接管前要等原生在途清空。
- [副本路由与保序](../tests/replica_routing.rs)覆盖准则 2、4、5、9、10。检查总额度较小、局部交接、撤销未领取的预留、位置复用、新授权与缩容。归属不能因路径变化或复用队列位置而转移。
- [分类调度与回执](../tests/scheduling.rs)覆盖准则 1、2、5、6、9。异步和阻塞任务按来源保序并共用等待预算。检查队首撤销、旧回执与新任务、执行器退出、满载恢复及字节归还。[单来源队列测试](../src/scheduling/blocking/pending.rs)核对作用域、提供方和分组均相同时才复用队列，[任务记录测试](../src/task.rs)核对短名称和长名称均完整保留 UTF-8 内容。[SDK 测试](../sdk/tests/channels.rs)在同一客户端并行调用两次，核对各次计量与宿主分类快照。
- [必需依赖的预解析](../src/service/imports.rs)覆盖准则 3、4、5、9、10。按装配版本建立索引，先检查局部覆盖。调试构建逐次核对索引命中与原查找结果。[作用域测试](../tests/ctx.rs)覆盖调用方、类型、别名、隔离和换版。[调度测试](../tests/scheduling.rs)检查获得名额后被撤销的请求不会进入服务。[原版对照](../verification/concurrency/cordis-sdk/compare.test.mjs)比较直接访问、ctx.get 和 ctx.set 的可观察结果。
- [十一项联合验收](../tests/extension_contract.rs)在同一测试中挂载三层插件，解除单项隔离，制造局部启动失败，在旧调用内换绑服务配置，再撤回子树。对照另一作用域直接装配的归属、服务及调用结果，最后检查全部资源归零。
- [四组件归属枚举](../tests/extension_contract.rs)独立沿父链判定 625 种归属关系。500 种含环的关系全部被拒绝。125 种合法关系在全部 11,664 组默认挂载与健康状态下，逐一核对可运行集合、归属和资源占用。
- [六项基础行为联合验收](../tests/composability.rs)让旧调用保持执行，连续三次改变提供者与子作用域权限，覆盖 216 种变更顺序。每次核对依赖启停、授权、服务、配置和监听，最后核对清理顺序、执行次数及资源占用。
- [四组件依赖图](../tests/assembly_exhaustive.rs)先枚举所有 4,096 张无自环有向图，并用 24 种全排列独立核对。543 张无环图得到字典序最小的合法启动顺序，其余 3,553 张图都报告了图中实际存在的环。
- 固定一个拓扑序，枚举 64 张必需依赖图和 16 × 16 种健康状态转换，共 16,384 组。对照算法枚举所有满足依赖的子集并取并集。实际服务、调用结果和存活实例数均与预期一致。
- [装配顺序实验](../examples/assembly_order.rs)覆盖 288 组装卸组合，合并重复操作后有 96 条独立路径。改动前有 84 组监听顺序不同，10 条独立路径在回调报错时执行了不同的监听。改按目标计划排序后，两类差异均为零。自动与手动装配的服务、共享配置、监听顺序也逐项一致。倒序重提相同选择时，修订号保持不变。
- [内核集成测试](../tests/composability.rs)覆盖父子作用域、晚登记、故障撤回、备选切换、异步回滚、并发启动和等值重载。退役额度为一时，父子作用域连续换绑 120 次。另有长期任务跨越三层作用域和 30 次无关更新，旧装配均可回收。准备、实例和退役名额被占满后，名额释放即可触发待处理的自动装配。
- [跨包验收](../verification/native-composition/tests/product_profiles.rs)使用三个产品配置。公共来源更新时，继承它的产品使用新来源，使用独立来源的产品保留原实例。[Agent 验收](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/composition.rs)还检查模型恢复不会重置会话所有者。

## 框架层代码热更新验收

[独立构建与交付测试](../sdk/interop/tests/delivery.py)按两个源码目录分别准备 SDK，集成方只接收动态库和 `plugin.json`。安装端在无编译命令的环境下校验制品。服务提供方换版和回退后，原调用方实例继续工作。清单、接口签名或 SDK 不匹配时，原有批准记录和运行中的服务保持不变。该项验证覆盖交付与装载边界，内核的依赖解析和切换规则保持不变。

[命令行联调](../sdk/interop/tests/commands.py)验证 `kernel install` 仅写入审核通过的制品，`kernel load` 通过常驻底座已有的装配接口生效。对比换版前后的 PID、调用方实例和映射标识，并检查依赖撤回、恢复及最终卸载。该测试覆盖本机管理入口，沿用现有装配和退役规则。

[运行中登记](../sdk/tests/plugin_assembly.rs)检查必需依赖、作用域、方法别名回收和失败装配。[服务动态库](../native/dylib/tests/services.rs)检查旧调用持有原绑定、取消后回收、错误声明被拒和跨作用域隔离。[独立交付联调](../sdk/interop/README.md)在同一进程内运行服务调用方、提供方、流程插件和纯监听插件。运行 `python3 -B tools/check_dylib.py --repeat 256`。宿主启动后再编译第二版服务与审批插件。每类各切换 256 次，逐次核对 PID、库映射、其他实例编号、执行次数和返回值。撤下审批插件后，发布方收不到批准结果，按示例规则停止执行。

[动态库事件测试](../native/dylib/tests/events.rs)核对同一版本的服务与监听一起提交、旧回调在途时持有原映射、取消后回收、重复 next 不重复执行、快照撤销、筛选、历史消息和声明拒绝。[增量事件与 Hook 测试](../native/dylib/tests/incremental_events.rs)从未登记主题开始，先装发布方，再装纯监听插件，检查不重启发布方、旧调用沿原绑定完成、失败候选撤销及同契约重装，并用相反的声明次序核对准入规则。对应准则与边界见[卸载检查](reliability.md#rust-abi-动态库的卸载)。原版 Cordis 与 Rust 的对照覆盖示例中 8 项服务、12 项事件与 Hook 结果。[第五方独立接入](../native/dylib/verification/late_listener.py)验证用户命令、审批前拒绝、监听方权限、错误归属和撤销后的其他实例连续性。

两个作用域同时装入同一份动态库，分别触发一次性监听。只在第一个作用域新增监听、替换实现和卸载。第二个作用域继续使用原有句柄，原 Hook 返回值、累计通知数和动态库映射均符合预期。独立监听插件的[同一份源码](../native/dylib/verification/late_listener.rs)同时接受普通 SDK 的 Cargo 检查和动态库 SDK 的编译与运行检查。

[热更新](code-update.md)复用准则 1、3、5、6、11，按框架能力单独验收。[导入图对照](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/src/code_update/tests.rs)枚举三个模块含自环的全部 512 张有向图与八种入口集合，共 4,096 组。验证 4,096 个模块组成的环能够结束，连续更新 120 次后只保留当前、上一版和仍被持有的代码。

[五项联调](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/hot_update.py)覆盖现场编译的 Rust 工具、共享依赖整组更新、自动检查与后台准备、上线后故障回退、跨生态插件联合换版。跨生态测试使用 OpenClaw 原生加载器、DSH Cordis 运行时和 Claude Code 命令 Hook 接口加载测试插件。

[进程内动态库测试](../native/tests/lifecycle.rs)直接装载独立构建的 Rust 库，检查同一文件的两次加载相互独立。正常退出依次核对调用返回、后台任务结束、停止回调、实例析构、线程局部变量析构和映射消失。另行制造清理失败、后台任务异常、执行线程退出超时、系统加载器仍持有引用等故障，验证底座拒绝误报卸载成功。

[Agent 动态库联调](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/native_libraries.py)在进程外核对宿主映射、文件描述符、线程数和子进程。覆盖在途调用跨越换版和回退、容量释放后自动重试、动态库与工作进程整组提交、逐个卸载、系统析构超时，以及 OpenClaw Loop 调用 DSH 工具时替换 Rust 权限插件并保留 Claude Code 命令 Hook。

## 工程验收结果

以下为各版本的历史验证记录。应用联调与性能对照已分别移至独立的示例和评测仓库，相关链接需要相应仓库的读取权限。

### 2026-12-24　根工作区、可嵌入宿主与动态库兼容

在 x86_64 GNU/Linux、Rust 1.98.1 下，以 `bbf918d5` 为重构前的对照版本。本次保留内核和 SDK 的对外路径、插件入口与 ABI 源码。原有运行目录的兼容性仍须逐套核验。

- [工作区检查](../verification/check_layout.py)确认唯一宿主入口为 `host/src/main.rs`，默认构建不引入示例插件。默认特性下全工作区通过 394 项，全特性下通过 431 项，文档测试通过 9 项。两种特性配置有重叠，分别计数。
- [独立宿主](../tools/check_dylib.py)在启动后编译新的提供方和监听器，各替换 50 次。调用方实例与映射保持不变，错误候选未覆盖原服务。事件与 Hook 验证覆盖拒绝、放行和异步调用。移除并重新装入后退出，插件映射数为零。
- [嵌入式宿主](../sdk/interop/tests/embedded_host.py)另行运行常规 Cargo 测试中跳过的动态库用例。测试在应用自己的 Tokio 运行时上实际加载两版插件，验证同版重复装载、摘要错误回退、更新、撤回、恢复与停机。
- [宿主单独更新](../sdk/interop/tests/host_upgrade.py)检查不匹配的 ABI 会阻止替换。另用对照版本预先构建动态库，沿用原源码位置、构建位置和工具链更新宿主。除宿主程序外，运行目录 50 份文件摘要不变。原有提供方和监听器各切换 50 次，再与在线构建的新版本各切换 20 次，均无残留插件映射。
- [装配顺序](../examples/assembly_order.rs)覆盖 288 组组合、96 条不同路径，未发现监听顺序或错误时已完成监听器的差异。独立应用仓的集成回归覆盖插件组更新、失败回退、动态库重复装卸和资源清理。

### 2026-12-24　单宿主入口和应用边界

- [入口检查](../verification/check_layout.py)核对底座只有一个宿主程序，入口为 `host/src/main.rs`。[依赖检查](../sdk/interop/tests/project_name.py)核对宿主和进程内加载器在全功能构建下均不依赖 Agent。
- [进程检查](../sdk/interop/tests/host_entry.py)核对空载和按 profile 启动时的 PID、子进程与退出清理。[动态发现](../sdk/interop/tests/discovery.py)核对新增服务只编译新提供方，主程序及已有调用方保持不变。
- 内核全功能测试通过 328 项，SDK 全功能测试通过 101 项，动态库加载器通过 53 项功能测试，另有两项测量用例未计入。加载器在[应用绑定失败](../native/dylib/tests/lifecycle.rs)后撤销候选，保留运行中的版本。应用侧另外核验工具和 Hook 联合换版及异步调用。

### 2026-12-24　混合服务、事件和 Hook 共用实例额度

- [自动判断](../src/scheduling.rs)检查插件接收的服务、事件与 Hook。已识别的混合接口、含同步监听的异步服务和仅提供异步监听的插件，均可免配置调节。显式 single、已有产品限额和未知契约的保守处理保持有效。生命周期历史订阅和只发布事件的声明不改变判断。
- [异步派发](../src/service/dispatch.rs)和服务调用共用名额及[运行时间反馈](../src/scheduling/service/window.rs)。借用名额的回调不重复计时。每次派发仍按事件契约处理，单次 serial 的短路行为不限制其他独立请求。
- [混合动态库联调](../sdk/interop/tests/combined_admission.py)通过两个独立编译的插件直接校验服务、并行通知、顺序裁决、异步 waterfall 及一次性监听。每轮同时提交 48 项，服务与监听共存和仅保留监听两组在途峰值均为 20。配置总额度 3 时两组峰值均为 3，显式 single 的峰值为 1。两轮后活动数均回到 0，插件均可卸载。
- 4 个逻辑 CPU，保持单线程 Tokio 示例入口和插件源码不变。每轮同时放行 1,000 个请求，服务、并行通知、顺序裁决、异步 waterfall 各 250 次，每次等待 2 ms。与仅支持纯异步服务自动并发的上一版相比，最终联调包六轮 P95 中位数从 2,015.58 ms 降至 33.66 ms，最后完成时间中位数从 2,121.34 ms 降至 34.11 ms。宿主峰值 RSS 中位数从 11.60 MiB 增至 14.75 MiB。两版各 6,000 项结果全部正确。该结果只适用于本次插件等待型负载。
- [宿主控制台](../host/src/console.rs)使用单一控制台读线程，避免重复提交阻塞读取时临时增加输入线程。完整宿主在启动后编译新版插件并交替更换 50 次，另用预构建插件交替更换 20 次。服务提供方与监听器各替换 70 次，消费者未重建。两轮各 1,000 次状态查询均只有一个读线程，停止命令和输入关闭均可正常退出。
- [清单回归](../verification/concurrency/tests/sdk_manifest.rs)区分自动生成的异步入口声明和未经分类的手写接口。允许并发的单实例插件仍不能按多副本装配。内置和动态库 SDK 的 79 个 ctx 固有方法、126 种方法与阶段组合及异步声明相符。
- [DSH 兼容性回归](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/verification/concurrency/cordis-sdk/live/sessions.mjs)使用 DSH 0.3.0-rc.4 原有 Agent Loop、工具和技能组件以及固定的模型响应。跨进程调用与本地委托各完成 1,000 个独立会话，每组 4,000 次受管调用无拒绝、取消或过期。该回归只检查功能。
- [模型与假设](reliability.md#异步服务背压与自动并发调节)明确程序集成检查与形式化检查各自的范围。内核全功能测试通过 328 项，SDK 全功能测试通过 100 项，288 种装配组合结果一致。

### 2026-12-24　纯异步服务的默认策略（前一轮）

- [SDK 入口与具名服务](../sdk/tests/auto_admission.rs)检查自动判断、显式串行、产品预算、别名共享、等待取消与运行时装载。[动态库测试](../sdk/interop/tests/default_admission.py)在空宿主中核对实际同时进入同一实例的请求数、连续调用、制品身份和卸载。
- [AsyncAdmission](../verification/AsyncAdmission.tla)检查六类处理器的安全上限、资源预算和排空。[内核用例](../tests/scheduling.rs)覆盖同步与异步接口混用、手动策略优先、事件收发方向及 CPU 起始值。动态库和内置模式沿用已验证的单一服务通道。
- 底座无法从方法签名推断业务状态能否交错更新。要求互斥的异步插件可在提供方声明 `scheduling = Scheduling::SINGLE`。同一实例一次只处理一项请求，不保证不同来源之间的全局先后顺序。委托给 JS 的通道保持授权额度。
- 在 4 个逻辑 CPU 上用两版 SDK 构建相同的调用方和提供方动态库，均省略并发声明。示例宿主的测试入口统一放行 1,000 个独立请求，每个请求经 ctx 调用同一实例并异步等待 2 ms。两版交替运行 6 轮，各 6,000 个结果均正确。P95 时延中位数从 2,173.8 ms 降至 35.3 ms，最后完成时间从 2,286.6 ms 降至 35.9 ms，宿主进程峰值 RSS 从 11.43 MiB 增至 15.44 MiB。同一实例中的并发峰值从 1 增至 256。此结果只代表该插件负载。
- 对照组将等待替换为 10 万次整数乘加，仍使用相同的单线程 Tokio 入口。1,000 个请求的最后完成时间中位数从 214.3 ms 降至 134.4 ms，两版方法内同时执行的峰值均为 1。另用原始控制台一次提交 1,000 次异步调用，固定宿主连续运行 50 轮，每次调用等待 10 ms，全部正确，最后卸载两份动态库后无残留映射。
- 该轮内核全功能测试通过 328 项，插件 SDK 工作区全功能测试通过 100 项。拆分前动态库加载器和应用集成测试合计通过 54 项，另有两项需单独执行的测量用例。装配顺序对照覆盖 288 种组合。内置与动态库入口的 79 个 ctx 固有方法、126 种方法与阶段组合及异步声明相符。

### 2026-12-24　受管异步服务的发送等待和自适应并发（前一轮，插件显式声明可重入）

- 受管异步服务在缓冲区满时保留原调用。发送等待与已缓冲请求共用调度顺序，取消、超时、撤权和实例退出均有回收路径。[服务通道回归](../tests/scheduling.rs)覆盖共享额度不足、服务名额归还和等待中撤销。该轮测试使用显式声明允许并发的插件。
- 可重入异步单实例未设置产品额度时，激活阶段按进程可用并行度起步。只有满载且仍有积压才按处理历时和轮询用时调节。增长前检查可见内存余量。[反馈逻辑](../src/scheduling/service/window.rs)对 1、2、4、19、64 和 256 路起始值进行算例检查。[嵌套等待](../src/scheduling/waits.rs)以实际额度判断闭环，缩减时保留已有调用的推进条件。
- [动态库交接](../native/dylib/src/host.rs)分别在专用线程和共享线程上验证满载、取消、撤销和已交接命令只执行一次。发送等待不保留底层命令发送端。[跨进程回归](../bridge/tests/pressure.rs)在 4 路执行与 996 个缓冲位置耗尽时验证第 1,001 次调用等待、取消和快速失败。显式快速失败只用于对照。
- [插件调用对照](../sdk/interop/tests/backpressure.py)在 Linux 四核条件下，以两份 Rust 动态库同时发起 1,000 次异步调用，每次等待 10 ms，交替执行五轮。固定 16 路与自动调节均全部完成，整批耗时中位数分别为 644.87 ms 和 92.91 ms，宿主峰值 RSS 中位数分别为 10.63 MiB 和 21.00 MiB。另用不挂起的纯计算处理器测试，4 核自动初始额度为 4，峰值在途中位数为 4。本次结果限于相应负载。
- [Cordis 接入](../sdk/cordis/examples/burst.mjs)用 7 种服务路径各跑 3 组，核对 1,000 个同时到达的请求及恢复调用。另以固定模型响应驱动官方 DSH Agent Loop 与技能工具，逐次经宿主及独占委托两条路径各完成 1,000 个会话和 4,000 次服务调用。独占委托沿用授权额度。
- 内核全功能测试 327 项、文档测试 6 项、SDK 工作区 97 项、动态库宿主工作区 54 项均通过。288 种装配组合结果一致，十一项联合测试通过。形式化检查和运行时反例分别统计，见本页末尾及[验证范围](reliability.md#形式化检查及范围)。

### 2026-12-24　统一开发入口与动态库接口

- SDK 工作区通过 97 项测试，动态库宿主工作区通过 53 项测试。将源码包解压至独立目录后，使用同一套插件源码运行[两种构建方式的用例](../sdk/interop/tests/portable.rs)，10 项均通过。各组单独统计，包含交叉覆盖的行为。

- 准则 1、2、3、4、5。插件只通过 [plugin-sdk](../sdk/Cargo.toml) 开发。运行中首次添加新服务时，[宿主检查](../sdk/interop/tests/discovery.py)对比宿主、SDK 和调用方的实例及制品，验证只编译新增提供方。[局部挂载](../sdk/interop/tests/async_features.py)和[子插件](../sdk/interop/tests/children.py)覆盖异步初始化、配置改变、撤回和重新授权。
- 准则 6、7、8。通过 [服务组测试](../sdk/interop/tests/groups.py)检查成员顺序、具名授权、失败回退和清理时的原始绑定。[内核公开接口](../tests/ctx.rs)验证隔离后的组为空，不能按下标取回成员。[动态库调用方](../sdk/interop/tests/group_consumer.rs)同时检查启动、子插件挂载和服务调用时的隔离，外层成员仍按原顺序可用。[真实动态库测试](../sdk/interop/tests/public_hooks.py)覆盖事件、同步与异步 `waterfall`、裁决、替换和撤销。调用方在监听插件替换时保持原实例。
- 准则 9、10、11。两个[调用通道反例](../tests/local_channel.rs)分别禁止让多个任务组重复借用名额、私有服务绕过委托名额。使用[独立插件工厂](../sdk/interop/tests/replicas.py)检验同一份制品可装配 1、3、1 个处理实例。候选未提交前，旧实例的服务仍可用。清理错误阻止卸载，原依赖视图不用于新版本。
- [接口检查](../sdk/interop/tests/context_surface.py)比较 Rust 公开方法名、使用阶段及异步声明，`get` 另外核对根模块和 prelude 的导出，并用[同源插件](../sdk/interop/tests/late_init.rs)调用。签名细节与 JS/TS 兼容边界见[开发手册](ctx-sdk/dylib-api.md)。模型、环境假设与实现范围见[初始化与依赖清理](reliability.md#动态库初始化与依赖清理)。
- 准则 3、5、9、11。[单服务换版](../native/dylib/src/services.rs)区分启动所需的依赖和可选的运行时回调。[独立宿主](../sdk/interop/tests/lab.py)连续替换提供方 8 次，调用方的实例编号和库映射标识均保持不变。[初始化测试](../sdk/interop/tests/optional_init.py)在共享和独立线程两种模式下检查可选服务的到达与撤回、初始化失败回退以及清理动作只执行一次。[注册测试](../tests/ctx.rs)拒绝跨权限、跨注册和过期修订的更新。
- [独立插件工程](../sdk/interop/tests/project_name.py)在临时副本中更换底座包名，校验插件源码和 Cargo 依赖文件不变。独立交付的插件在另一目录使用相同入口完成声明、加载、调用和卸载。

### 2026-12-24　动态库局部挂载

- 准则 1、2、3、6、11。[同一份调用方](../sdk/interop/basic/scoped_reader.rs)分别通过[内置入口](../sdk/interop/tests/portable.rs)和[无业务契约的宿主](../sdk/interop/tests/scoped_memory.py)装配。记忆服务缺失、加入、撤回、恢复时，查询依次为 `basic → AIOS → basic → AIOS`。动态库测试逐次核对父插件的实例和映射，另用[原版运行时](../sdk/interop/tests/scoped_reference.mjs)复核可观察结果。
- 准则 4、5、7、8、9、10。[动态库分支测试](../sdk/interop/tests/scopes.py)覆盖共享和专用线程、有无事件声明四种组合。检查多依赖等待、主动重启、幂等撤销、同名服务隔离、单实例更新、拒绝覆盖其他服务及回收。按名与按契约查询都不能绕过隔离。未使用私有服务的普通调用不分配隔离标签。
- [宿主测试](../native/dylib/tests/services.rs)覆盖首次引入局部清理的换版、候选失败与放弃、清理逆序、重复提交、退回普通服务及在途调用。装配规则和活性前提见[验证范围](reliability.md#动态库局部挂载与服务更新)。以上检查不代表异步初始化、远端代理或任意第三方原生代码具备同样保证。
- Linux x86_64 内核全功能构建通过 319 项测试（含 6 项文档测试），跨包测试通过 3 项。288 组装配顺序对照全部一致。SDK 全功能构建通过 94 项，默认构建通过 70 项，覆盖有重叠。与 Cordis 4.2.1 对照了可选依赖启停、私有服务绑定、跨归属写入拒绝和服务更新的可观察结果。
- 运行中反复装入、撤下 `memory`。共享线程和专用线程分别验证 100 轮。每组 `reader` 和观察插件的实例编号、库映射标识保持不变，依赖分支启动和清理各 100 次，监听处理 100 次。独立分支及私有记忆分支各启动一次。每轮都核对查询返回值和当前映射，停机时插件映射全部释放。这组检查覆盖反复启停，不衡量并发吞吐或内存峰值。

### 统一 SDK 与运行期间新增契约

- [动态库直接挂载和隔离](../native/dylib/tests/fixtures/typed_lookup.rs)与[多服务及私有绑定](../sdk/interop/tests/scoped_feature.rs)覆盖无显式可选依赖时的激活、撤回、恢复和拒绝授权。[开发会话](../host/tests/commands.rs)通过真实编译器验证引用文件变更、编译和启动失败、继续调用旧实例、成功替换与停机清理。
- [作用域内发现](../tests/ctx.rs)验证当前调用不能跨作用域解析服务、枚举自身或读取组成员。[按名称查询](../sdk/tests/lookup.rs)对照 SDK 和内核命名客户端，验证具名依赖、服务组和自身导出都能阻止作用域或通配授权下的回退，同时保留显式默认绑定和其他名称。
- [动态库强类型查询和隔离](../native/dylib/tests/fixtures/typed_lookup.rs)及[装配回归](../native/dylib/tests/services.rs)覆盖无需显式可选依赖的按需读取、局部挂载、撤回、恢复、限制授权和契约冲突。
- [相同源码验证](../sdk/interop/tests/portable.rs)和[动态库验证](../sdk/interop/tests/lab.py)共用插件入口、服务、事件和 Hook 定义。内置和动态库两种构建下均验证审批拒绝与正常执行。新增主题、阶段化 Hook 和服务随批准的插件交付。[Echo](../sdk/interop/basic/echo.rs) 在内置测试宿主和未预编译业务契约的动态库宿主均返回 `hello`。
- [按名发现验证](../sdk/interop/tests/discovery.py)在调用方启动后生成随机契约。提供方调用一次编译器，宿主、SDK 和原调用方的文件摘要、修改时间与 inode 均不变。覆盖专用回调通道、直接调用、同一服务换版、撤回、恢复和默认拒绝。[混合装配](../native/dylib/tests/services.rs)覆盖内置调用方发现及撤回动态库服务。
- [SDK 服务查询](../sdk/tests/lookup.rs)和[动态库查询](../sdk/interop/tests/lookup.rs)对照 `ctx.get(name)` 与 `ctx.get(Service)`。已声明的依赖使用声明的绑定，隔离、缺失或撤回时不会绕过原绑定查询其他提供方。通用调用方可以直接按名查询获准的增量服务，无需先列目录。
- [内核权限测试](../tests/ctx.rs)核对作用域、授权、别名、组成员及在途调用。新服务不会自动成为必需依赖。新增强类型调用仍需编译改动的调用方，工具链或 ABI 变更需重新构建配套制品。

### 2026-12-23　跨进程与跨设备动态装配

[aios-bridge](../bridge/README.md) 按需编进宿主。远端服务通过 SDK 代理参与本地依赖解析，插件继续使用 ctx。产品配置声明连接、装配目标和授权。Rust 核心、原生桥接与外部协议驱动是三个可独立构建的层次。原生路径不需要安装 Rutis 或外部协议驱动。

| 对应准则 | 新增检查 |
| --- | --- |
| 1、2、8 | 断开时撤回当前代次的代理与装配项。在退役额度已满时核对失效分支、独立分支和延迟回收。进程异常退出后恢复已确认的配置。[撤权](../tests/target_overlay.rs) · [进程重启](../bridge/tests/languages.rs) |
| 3、4、6 | 装配目标可先于服务到达。校验本地优先、同名隔离、确定性路由、两侧中继授权、环路拒绝和重连恢复。[装配](../bridge/tests/assembly.rs) · [多路径事件](../bridge/tests/mesh_events.rs) · [共享监听与接管](../bridge/tests/network.rs) |
| 5、9、10 | 旧调用与新调用分属各自授权。验证方法、父请求与回调身份，检查通知顺序、一次性监听器撤回及同步嵌套回调。[帧校验](../bridge/src/protocol/tests.rs) · [同步调用](../bridge/tests/synchronous.rs) · [SDK 回调](../sdk/tests/reverse_identity.rs) |
| 7、11 | 追加代理保留父子授权、隔离项和首选顺序。配置失败保留上次已确认选择。未开放的别名不得阻断其他可用行。[产品配置](../bridge/tests/product.rs) · [独立宿主](../bridge/tests/host.rs) · [十一项联合验收](../tests/extension_contract.rs) |

Linux x86_64 上，节点模块全部特性下通过 50 项测试，关闭默认特性后通过 45 项。两种构建的测试范围重叠。另有 4 组 [JS 事件测试](../bridge/verification/events.test.mjs)和 2 项使用真实 Node.js 子进程的宿主测试。[节点运行时反例](../bridge/verification/mutations.py)分别破坏 24 处实现，均由指定测试检出。[过载测试](../bridge/tests/pressure.rs)单独检查限额、取消、拒绝与恢复。

[语言端点](../bridge/verification/languages.sh)在 Node.js、Bun、Python、Go 和 Swift 上验证进程内外的双向服务调用、配置变更、撤销和进程恢复。每种端点分别作为双向 TLS 的拨号方和监听方。Rust 节点的五种事件模式、过滤与多跳路由另行测试。Python、Go、Swift 的验证限于服务接口。

[双机复测](../bridge/verification/two_guests.py)使用两台独立启动内核的 QEMU 虚拟机，分别连接 Rust、Go、Cordis 与官方 DSH Skill 插件。每轮在一条连接上同时保留 1,000 个请求和 1,000 个反向回调，再放行并逐项匹配结果。早期 Cordis 场景有一次超时。保留原超时条件，最终复测中 Rust、Go 各通过一轮，Cordis 连续通过三轮。该用例验证并发请求关联和资源撤回，不能推导最大吞吐或生产环境时延。

### 2026-12-23　共享额度、实例路由与排队取消

两个插件继续通过 SDK 生成的服务代理调用同一提供方。本次沿用前一版的依赖预解析、授权和调用链。插件声明、ctx 信封及调用方法不变。宿主新增 [execution_resources()](ctx-sdk/channels.md#宿主如何查看任务资源)，可一次读取异步和阻塞任务的执行上限及共享等待预算。[配对实测](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/concurrency/queue-routing.md)将新旧调度实现的差异与负载、实例数和线程数分开核对。

| 相关准则 | 检查方法与范围 |
| --- | --- |
| 额度、授权与独立撤销（1、2、9） | [调度测试](../tests/scheduling.rs)在首次入队与跨线程归还竞态下分别检查一个多路实例和七个固定串行实例。重复 20 轮共 2,560 次，均无额外放行或残留等待。[委托测试](../tests/local_channel.rs)覆盖尚未调用的服务先移交通道、持有在途调用时拒绝移交以及委托结束后恢复。 |
| 作用域、保序和换版（3、4、5、10） | [保序轨迹](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/verification/concurrency/ordered_trace.rs)以相同输入逐步比对两版的实例分配、唤醒、撤回与负载统计。13 种实例规模的 78 组记录逐字节一致，共核对 329,684 步，其中 298 次撤回已预留且尚未领取的名额。此对照只覆盖保序路由。无状态副本并列空闲时允许选择不同的可用副本。换版、撤销和依赖变化另由 [ctx 测试](../tests/ctx.rs)及[联合测试](../tests/extension_contract.rs)检查。 |
| 混合负载与回收（1、2、5、9） | [分类队列](../src/scheduling/blocking/pending.rs)与按来源顺序扫描的参考实现逐步比较。核对取消、混合队首和无可执行任务时的轮转顺序。[SDK 测试](../sdk/tests/channels.rs)核对嵌套调用的字节计量和两类任务合计。三插件循环等待连续 128 轮，每轮 1,000 项中 999 项得到结果，闭合等待环的 1 项收到对应错误，随后三个服务均能再次调用。 |

递归装配、局部启停、装配收敛和激活顺序（6、7、8、11）沿用原有装配测试与联合验收。Linux x86_64 内核全特性测试 307 项、SDK 全特性测试 87 项、JavaScript 对照 80 项及装配顺序 288 组通过。另以 Cordis 4.1.0 和 4.2.1 分别运行 7 项跨生态用例。Windows GNU 和 Wasm 目标只做了内核库编译检查。各测试组有重叠，分别列示。

### 2026-12-22　多插件共享服务与多实例调度

两个独立插件均通过 SDK 生成的代理请求同一文档服务。内核沿用原有准入和调用权限，未扩充 SDK、ctx 信封或插件声明。[对照实测](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/concurrency/shared-services.md)分别报告请求时延、持续吞吐、内存、过载和恢复。[复现步骤](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/verification/concurrency/shared-services/README.md)保留固定的工作线程数、队列容量和副本数。

| 相关准则 | 检查方法 |
| --- | --- |
| 独立撤销与名额释放（1、2、5） | [服务通道](../tests/scheduling.rs)覆盖获准后取消、跨执行器重新轮询、多个副本同时释放。交接前先撤回等待记录，分配后才唤醒。等待者放弃已分配的名额时由内核再次分派。 |
| 组间轮转与调用归属（4、9、10） | [队列对照](../src/scheduling/service/fair.rs)将六万次入队和交错的取消、分派逐步与独立模型核对。[路由测试](../tests/replica_routing.rs)检查已绑定请求改变负载后新请求的分配、保序与缩容。组内按到达顺序执行，取消不消耗轮转次序。 |
| 嵌套调用的进展（1、5、6、9） | [内核用例](../tests/ctx.rs)覆盖多名额互等、同一父调用派生多个等待以及途经不排队的服务。[SDK 用例](../sdk/tests/channels.rs)连续四轮占满两个插件各八个名额，核对每轮仅拒绝闭合等待环的子调用、其余请求完成且名额全部归还。[三个插件互调](../sdk/tests/peer_cycle.rs)通过四个工作线程、十二个副本和一千个请求复核等待解除与连续恢复。调用方须处理拒绝并释放名额。未满上限的弹性副本、外部进程及插件内部锁不在此项保证范围内。 |

### 2026-12-22　Rust SDK 多会话 Agent Loop 与 PTC

| 验收范围 | 机制和验证 |
|---|---|
| 服务归属、依赖更新和撤回 | [会话与任务](https://git.xiling.dev/Tenon/examples/src/branch/main/sdk/agent-loop/tests/workflow.rs)核对千会话双轮历史。仅重新装配 Agent Loop 时会话保留。关闭作用域再装配时，旧会话和旧客户端失效 |
| 授权、调度和生命周期 | [PTC 注册插件](https://git.xiling.dev/Tenon/examples/src/branch/main/sdk/agent-loop/src/registry.rs)在受管调用内驱动脚本和各子调用。[顺序测试](https://git.xiling.dev/Tenon/examples/src/branch/main/sdk/agent-loop/tests/ordered.rs)检查慢请求、窗口复用、乱序完成和顺序交还。[工作流测试](https://git.xiling.dev/Tenon/examples/src/branch/main/sdk/agent-loop/tests/workflow.rs)检查越界访问、队列满、超时与取消时的资源释放 |
| 失败归因 | [waterfall 回归](../sdk/tests/waterfall_control.rs)核对嵌套 Hook 及单个回调的调度错误类型，另用同名文本和插件 panic 验证失败归因 |

本次只修改了 Rust SDK 对受管调度错误的传递，并新增独立示例，内核装配与调度规则未变。既有十一项准则仍按原模型、反例和联合测试验收。应用样本、测量边界及结果见[PTC 对照](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/concurrency/sdk-ptc.md)。

### 2026-12-22　Rust 与跨生态插件的异步调用

| 验收范围 | 机制和验证 |
|---|---|
| 调用归属与访问约束（1、4、9、10、11） | [异步调用链](../src/service/continuation.rs)复用提供方、调用方、装配视图、请求与时限的核对规则。[借用测试](../tests/scheduling.rs)检查并发重复借用、不同请求和取消后的再次调用。异步回调权随调用结束失效，不通过公开信封传递。 |
| 有界等待与进展（1、4、5、9） | [连接队列](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/src/adapter/channel/cooperative.rs)复用同步请求的等待预算。满载时嵌套调用沿用连接名额，仍须服从目标插件并发上限。[反例](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/src/adapter/channel_tests.rs)覆盖单名额、零等待、取消、队头唤醒、独立持有者能释放容量以及真正的循环等待。 |
| 撤销与换版（1、2、5、8、11） | [IPC 测试](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/src/adapter/async_process_tests.rs)检查丢弃 Future、回执前保留名额、父子收尾顺序、断线、无应答和单线程卸载。[产品联调](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/async_ecosystem.py)取消正在执行的工具并切换配置，检查旧处理器停止及新请求结果。 |
| 原有组合行为（全部十一项） | [联合验收](../tests/extension_contract.rs)、[装配顺序对照](../examples/assembly_order.rs)及宿主回归继续执行。模型与反例范围见[可靠性说明](reliability.md#形式化检查及范围)。 |

[回调排队的枚举对照](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/src/adapter/channel/cooperative.rs)固定三个目标，每个允许 1～2 个请求。逐个加入嵌套调用时，独立穷举剩余请求可完成的顺序，和通道的循环等待判定对照。累计核对 5,992 次，其中 288 次没有可行的完成顺序，结论全部一致。该用例只覆盖同一连接、每个等待方持有一个目标名额的情况。

本次内核默认、全功能、文档测试分别通过 168、281、6 项。288 组装配顺序对照一致。Agent 常规用例 45 项，另有 21 项外部依赖用例分组执行。跨包、C ABI 宿主、独立 Rust 动态库宿主分别通过 3、13、28 项。Rust SDK 默认、全功能用例 62、83 项，JS 与互操作用例 80 项。各组有重叠，不合并计数。实际 Agent Loop 组合和逐会话结果另见[跨生态性能对照](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/concurrency/async-ecosystem.md)。

### 2026-12-22　有限异步任务与动态库共享线程

| 验收项 | 边界与证据 |
|---|---|
| 任务归属与资源上限 | [内核调度回归](../tests/scheduling.rs)覆盖异步和阻塞任务共用的条数、字节和作用域预算，取消等待、撤回、执行器丢弃任务、过期和回执次序。[连续满载](../verification/concurrency/tests/residency.rs)在同一进程反复取消、拒绝及重新受理，逐轮核对计数与回收。 |
| 同一实例导出多个接口 | [同步调用回归](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/composition.rs)将插件上限设为 1，分别验证 Node 插件包裹自身工具，以及模型 Hook 在 `next` 内执行请求变换与观测。同一提供方仅占用一个名额，独立请求不得借用。 |
| 会话与外部适配 | [Agent 命令行](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/async_http.py)核对重复提交、满队列、取消、重置、超时、恢复、持久化重开及同步回退。本组历史对照保留了 OpenClaw、DSH、Claude Code 的同步联调。 |
| 进程内动态库加载 | [Agent 集成](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/dylib/tests/agent.rs)验证 1,000 个独立会话共用一个串行工具，另测拒绝授权、审批不可用及在途取消。[共享线程](../native/dylib/tests/shared.rs)验证多实例、换版、旧调用、线程局部状态限制与卸载。实验性 Rust ABI 制品需配套重编。 [动态库并发通道](../native/dylib/tests/scheduled.rs)核对实际服务代理的并发、队列上限、取消、副本路由和整组换版。 |

本轮内核默认、全功能和文档测试分别通过 168、280、6 项，288 组装配顺序对照一致。Agent 常规测试 38 项，外部依赖测试 16 项。跨包、C ABI 宿主、独立 Rust 动态库宿主分别通过 3、13、28 项。各组覆盖有重叠。[资源与交付时延](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/concurrency/async-runtime.md)单独记录。模型、证明与实际运行分别验收。

### 2026-12-22　SDK 0.4.0 调用与回收

- 准则 1、2、5、8、9、11 涉及准入、撤回和回收。[当前实现](../src/runtime.rs)在每个装配版本第一次撤回提供方前设置标识。固定装配视图内，尚未发生撤回时，检查提供方可用性可省去重复加锁。顶层调用仍逐次核对实例、权限与额度。最后一次调用返回时仅通知已退役版本的等待者。
- [GateDrain](../verification/GateDrain.tla) 检查撤回、返回与休眠之间的先后关系。[Verus](../verification/admissions.rs) 核对既有调用的快速检查与完整判断的一致性，以及最后归还和唤醒的条件。[运行时反例](../verification/runtime_mutations.py)故意隐藏撤回标识，要求已准入事件跳过失效监听器的测试捕获它。有限状态假设和证明边界见[可靠性说明](reliability.md)。
- Rust 的[单次解码入口](../sdk/tests/wire_services.rs)与字节入口共用授权、原帧字节计量、取消和在途请求登记。JS 端覆盖[传输提前结束](../sdk/cordis/tests/local.test.mjs)、[帧复用与迟到回调](../sdk/cordis/tests/channel.test.mjs)和[原生分发差分](../verification/concurrency/cordis-sdk/scoped-events.test.mjs)。受控范围仍限于进入底座的调用。
- 本轮内核默认、全功能与文档测试分别通过 168、274、6 项。288 组装配顺序对照一致。Rust SDK 默认与全功能测试分别通过 62、83 项。JS 与互操作测试通过 80 项。[过载测试](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/verification/concurrency/cordis-sdk/live/capacity.mjs)核对 2,000 次请求在相同预算下的执行、排队、拒绝与取消，确认队列回收后可继续受理。不同构建存在重复用例，各组单独计数。

### 2026-12-22　SDK 0.3.0 事件分发与专用通道

- Rust 的[事件路由](../src/resource.rs)按装配版本索引。涉及准则 1、2、4、5、6、8、9 和 11。首次派发建立索引，后续从本次调用固定的版本读取。索引不持有插件实例。实际执行仍校验组件可用性、过滤器、监听撤销与通道名额。[回归测试](../tests/inline_events.rs)覆盖同名不同主版本、撤回、再次装配和在途调用。
- [专用通道](../src/service/local.rs)涉及准则 1、4、5、8、9 和 11。委托前核验通道空闲且不承担共享配额。委托期间原入口拒绝调用，退出时校验回执。失联、超过预算和提前归还均有[内核测试](../tests/local_channel.rs)、[Rust 宿主](../sdk/tests/local_channel.rs)和[JS 宿主](../sdk/cordis/tests/delegated.test.mjs)覆盖。可信宿主必须监听撤回。无法确认工作进程状态时放弃复用该通道。
- [DSH 差分](../verification/concurrency/cordis-sdk/scoped-events.test.mjs)覆盖作用域嵌套、父级变化、订阅顺序、一次性回调、全局监听和不同根的隔离。作用域索引与通道委托均为宿主可选扩展。未改变 ctx 信封 0.1 和插件清单 0.2。
- 本轮内核默认、全功能和文档测试分别通过 167、273、6 项，装配顺序对照 288 组。Rust SDK 默认与全功能分别通过 62、81 项。JS 与互操作测试通过 74 项。不同构建和测试集存在重复用例，分别统计。正式对照条件见[复测说明](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/verification/concurrency/cordis-sdk/live/README.md)。

### 2026-12-21　ctx、Rust 插件 SDK 与 Cordis SDK 0.2.0

- 内核默认配置、全功能配置和文档测试分别通过 166、266、6 项。Rust SDK 默认配置和全功能配置分别通过 62、78 项，独立统计。JS 与互操作测试通过 61 项，含 2 项公开导出检查、14 组分别在原版及 SDK 宿主执行的行为检查、3 组 Rust 与原版直接比对。不同环境中重复运行的用例不合并统计。
- [配置控制](../sdk/tests/fiber_control.rs)、[子登记](../sdk/tests/live_registry.rs)、[服务变更](../sdk/tests/provisions.rs)、[清理](../sdk/tests/effects.rs)及[任务和计时器](../sdk/tests/timers.rs)验证配置接受与重启、失败回滚、就绪通知、运行中挂载、清理中断后恢复、取消安装时删除预留位置，覆盖准则 1、2、3、5、7、8、10、11。
- [服务端点](../sdk/tests/wire_services.rs)和[同一 Cordis 环境下的准入](../sdk/cordis/tests/local.test.mjs)核对双向请求、有效父请求、原对象和异常、超时上界、重复回调与陈旧代理。每个提供方的受管方法共用原服务通道。只对应用方显式绑定的异步入口成立，覆盖准则 1、4、5、9、10。

- [局部装配](../tests/ctx.rs)与 [SDK 作用域测试](../sdk/tests/scopes.rs)核对可选依赖撤回、恢复、父插件保持、显式撤销、隔离查询、旧修订写入和回滚清理。服务代理不允许将客户端保存到当前调用之外。对应准则 1、2、3、4、5、7、8、9、10、11。
- [上下游差分测试](../verification/concurrency/cordis-sdk/compare.test.mjs)实际运行 Cordis 4.2.1 和 Rust SDK，核对五步换绑流程的服务返回、监听顺序、裁决、Hook 及清理记录，另核对配置更新和对象式依赖元数据。语义差异和未覆盖项见[兼容表](ctx-sdk/compatibility.md)。[装配顺序对照](../examples/assembly_order.rs)的 288 种组合中未发现服务、配置或事件顺序差异，对应准则 6。
- [等待图测试](../src/scheduling/waits.rs)枚举四个串行实例的 4,096 张无自环有向图，对每张图的 12 个有序端点分别与传递闭包算法核对，共 49,152 次。另通过 [SDK 通道测试](../sdk/tests/channels.rs)检查回调到自身、两条独立请求互相等待、等待取消、额度回收及过载恢复。2,000 次提交是通道功能验证，未测量完整会话吞吐量。
- [真实适配层](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/replica_channel.rs)使用 DSH 0.3.0-rc.4 的原版工具，在同一个工作进程内测试两个挂载的访问和回收。与[服务通道](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/s3_channel.rs)及[组合场景](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/channel_composition.rs)合计 11 项通过。另用[官方技能服务](../sdk/cordis/examples/burst.mjs)实测 JSON 转发和同宿主原生调用。此处的控制范围仅限实际进入通道的调用。
- [原版 DSH 多会话](cordis-parity.md#原版-dsh-多会话验证)使用固定模型响应、官方 Agent Loop、dsh-tool-skill 和 dsh-skill。原生和受管两条路径各跑 5 轮，每轮 1,000 个独立会话，逐项核对同名技能返回值和最终答复。受管路径每轮 4,000 次服务调用，峰值执行 8 次，排队 992 次，结束后均归零。各轮会话 P95 的中位数为原生 5.35 秒、受管 5.61 秒。该结果包括测试进程间通信，适用于本次 4 vCPU 机器及固定输入。

### 2026-12-19 服务通道与任务组

Agent 宿主在插件激活时自动启用服务通道。[任务组测试](../tests/task_scope.rs)检查普通插件、调用嵌套、上限合并、排队、取消、重新激活和等待退出。1,000 个等待请求中撤回一半，再补入 500 个，存活请求仍按组内先后顺序获得名额。另在一个阻塞池中撤回 750 项排队任务，其余 250 项按序完成。两项检查均核对退出后的计数和载荷归还。

[适配层测试](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/replica_channel.rs)验证原版 DSH 文件工具沿用原登记接口，工具和目录共享额度。[重叠调用](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/channel_composition.rs)检查 DSH 与 Claude Code 的独立取消。[命令行测试](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/native_agent.py)检查同一个内置模型的一个请求等待响应时，另一个请求仍能完成工具调用。

内核默认构建 166 项、全功能构建 256 项、文档测试 6 项通过。288 组装配顺序对照结果一致，跨包测试和清单测试各 3 项通过。配置间存在重复用例，分别计数。

### 2026-12-19 多个服务共享执行额度

[联合准入测试](../tests/joint_scheduling.rs)覆盖上限检查、多个副本指向同一资源、同时归还、等待者撤回、排队期间卸载、换版和作用域间共享额度，对应准则 1、2、4、5、9、10、11。14 项测试包括 1,000 个等待请求的交接和 256 种取消组合。固定副本数的无状态服务和单实例服务可以接入。有状态路由和弹性副本保留原有路径，显式要求联合准入时返回不支持。

默认构建 166 项内核测试、全功能构建 245 项、文档测试 6 项、清单测试 3 项通过。Agent 启用联合准入后通过 32 项常规测试。另执行三个通道测试文件的全部 11 项测试，其中 4 项使用外部环境，其余与常规测试重叠。另有 6 项 Node 适配器及组合测试通过。[原版 DSH 工具与 Rust 服务](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/replica_channel.rs)共享一项本地额度，验证等待、交接、真实文件读取与释放。外部 Worker 自身仍单独检查容量。时延和 CPU 结果见[联合调度对照](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/docs/joint-scheduling-evaluation.md)。

### 2026-12-19 副本路由与共享宿主调度

同一服务的等价副本按在途数选择。有状态服务按宿主签发的标识保持归属与顺序。新标识的首次分配同时选择副本与执行名额。[服务路由测试](../tests/replica_routing.rs)覆盖并发首调、服务别名、继承授权、取消交接、关闭、缩容和换版。对应准则 1、2、4、5、9、10、11。关闭标识不自动迁移已有状态。

[共享宿主队列](../tests/dispatch.rs)分别比较整批最早完成与兼顾其余目标的方案。等长模型中，4,000 组整批调度和 13,944 组双目标调度达到相应下界。[持续到达检查](../tests/dispatch_refill.rs)按同一批初始请求比较两套队列，并在 72 组不同并发上限下检验积压界。另用 16,605 组副本分配对照独立枚举。[原版 DSH 工具](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/replica_channel.rs)在同一进程挂载两次，验证保序、并发准入、返回值及撤回。调用耗时和资源代价单列于[调度与路由设计](dispatch-routing.md)。

默认构建通过 166 项内核测试，全功能构建通过 231 项，另外通过 6 项文档测试、288 组装配顺序对照、3 项跨包测试和 3 项清单测试。两个原生宿主分别通过 13 项和 21 项测试。Agent 通过 37 项默认运行的全功能测试，另外 14 项依赖外部环境的用例按各自指定的依赖分别通过。不同构建的覆盖有重叠。

### 2026-12-18 单进程并发调度

[调度测试](../tests/scheduling.rs)覆盖同一插件多个服务共享额度、跨作用域轮转、超时与取消、独立任务的资源归属、实例扩缩及换版等待。对应准则 1、2、4、5、9、10、11。旧调用保留原视图，未获准执行的独立请求不能使用过期绑定。扩缩不会重新注册插件。另有[并发回收测试](../tests/composability.rs)验证最后一个任务触发自动清理时，显式回收方遵守等待预算，清理只执行一次。

默认配置通过 166 项内核测试，全功能配置通过 188 项，其中调度专项 22 项。文档测试 6 项，跨包测试 3 项，装配顺序对照 288 组。[插件和产品清单接入测试](../verification/concurrency/tests/sdk_manifest.rs)通过 2 项。Agent 开启全部特性并计入外部生态用例后通过 30 项。两组原生宿主分别通过 13 项和 21 项。各构建包含重叠测试，计数不相加。[并发实测](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/concurrency/README.md)单独报告资源增量与交付时延。

### 2026-12-14 Rust ABI 动态库原型

[独立宿主](../native/dylib/README.md)使用内核原有的装配与回收接口。GNU/Linux x86_64 上 21 项测试通过，覆盖作用域隔离、候选失败、撤回、取消、并发换版、任务与回调回收，以及 Agent 文本工具与后置 Hook 的整组切换。单进程运行 32 个插件，连续换版一个插件 10,000 次，其余 31 个实例保持不变。全部停用后插件映射归零，线程数与文件描述符数恢复至初始值，进程 PSS 仍高于初始值。

[验证记录](../native/dylib/results/verification.txt)分别列出执行结果、源码级判定及协议证明、有限状态模型和违规改动。原型尚未替换现有命令行的 C ABI 动态库路径。[资源复测](https://git.xiling.dev/Tenon/benchmarks/src/branch/main/research/assembly-budget/README.md)区分纯底座、含加载器的空载部署与启用单个工具后的占用。

### 2026-12-13 动态库验证

GNU/Linux x86_64 本地通过 1 项映射识别测试和 12 项动态库生命周期测试。动态库由宿主按需启用，默认内核和未启用该功能的 Agent 不引入加载器。ARM64 动态库测试已加入 CI 配置。

同一 release 配置下，仅启用 `provider-http` 的宿主文件为 7,348,880 字节，额外启用 `native-plugins` 后为 7,721,224 字节，增加 372,344 字节。关闭该特性时，启动配置和运行时安装请求均明确返回 `unsupported`。

| 检查 | 观测结果 |
| --- | --- |
| 连续替换 | 64 个独立编译版本在同一宿主内切换，无插件子进程。旧调用跨越升级及回退，工具输出与后续 Hook 始终属于同一实例。无效候选保留原绑定 |
| 独立撤下 | 参数改写插件产生的新参数由另一个库的权限 Hook 拦截。只撤下参数改写插件后，工具恢复执行并保留原计数。撤下工具再装配后，计数重新开始 |
| 重复装卸 | 每轮同时装配 8 个库再全部撤下，共 1,024 轮、8,192 次成功卸载。每轮独立检查进程的映射和文件描述符，未遗留插件库，线程数回到基线 |
| 跨生态协作 | 原版 OpenClaw Loop 调用 DSH 工具，Claude Code 命令 Hook 处理调用。Rust 权限插件换版后阻止执行，撤下后恢复。Loop、DSH 运行时、工具、命令 Hook 和会话所有者的激活修订保持不变，原有工作进程号保持不变 |
| 回归 | 内核 165 项、文档 6 项、跨包 3 项、装配顺序 288 组、Agent 27 项、命令行联调 37 项、原有热更新联调 5 项通过 |

资源测量使用 Rust 1.98.1 的 release 宿主，启用 `provider-http,native-plugins`，去除符号。8 个测试插件各用一个执行线程，不创建额外后台任务。通过 `/proc/<pid>/smaps_rollup` 采集宿主 PSS。仅登记时为 5,019 KiB，装配 8 个库后的中位数为 8,829 KiB。第 1、513 和 1,024 轮卸载后分别为 5,753、6,137 和 6,173 KiB。数据反映本机装卸测试中的进程内存，未覆盖实际业务负载和目标设备。

### 2026-12-12 原有基线

| 检查 | 结果 |
| --- | --- |
| Linux x86_64 | 内核 165 项、文档 6 项、跨包 3 项通过。默认配置和全部特性分别运行，重复用例只计一次。另从独立 Git 快照获取内核并通过 3 项跨包测试。 |
| Linux ARM64 | QEMU 用户态模拟通过同一组 165 项内核、6 项文档和 3 项跨包测试。两种架构的 288 组装卸结果一致。 |
| Agent 宿主 | 27 项测试通过，含 7 项外部依赖测试。使用本地模型响应的原有 37 项命令行联调和新增的 5 项热更新联调通过。 |
| Cordis 对照 | [9 项 DSH Cordis 行为测试](cordis-parity.md#早期-cordis-410-行为对照)通过。表中保留访问权限与清理顺序的差异。 |
| 其他目标 | `wasm32-unknown-unknown` 与 `x86_64-pc-windows-gnu` 通过内核库编译检查。 |

两种架构的精简、标准、增强参考程序均以 musl 静态链接构建，解包后校验文件并启动。精简程序在 x86_64 上为 1,846,448 字节，在 ARM64 上为 1,509,144 字节。x86_64 预热后采样 30 次，精简程序启动至就绪的最大 RSS 为 1,764 KiB，另测 17 次在线换版期间峰值为 1,736 KiB。以上为参考程序数据。ARM64 设备资源占用须在目标机测量。

## 形式化验收结果

| 检查层次 | 验收结果 |
| --- | --- |
| Rust 决策函数与协议证明 | 底座仓库的 Verus 报告 `143 verified, 0 errors`，包含函数、循环和协议证明。覆盖[局部注入遮蔽和拦截顺序](../verification/scope_proof.rs)、按名发现授权、连接代次、远端授权、路由、撤权保持、分片额度守恒、局部交接条件、混合服务与异步监听的默认准入判定、自动窗口增幅与内存放行条件、有限任务上限、调用链借用名额和已选定依赖的预解析等价性。向底座规则及协议的临时副本注入 97 处错误，Verus 全部拒绝。[上层应用的依赖图证明](https://git.xiling.dev/Tenon/examples/src/branch/main/verification/prove_agent.py)独立通过 6 项，检出 3 处错误。 |
| 调度模型的数学核验 | [Z3 核验](../verification/concurrency/theory/README.md)通过 77 组整数命题。每组分别检查前提有解和否定结论无解。范围限于明确给出的代数关系。 |
| 并发状态模型 | 54 份 TLA+ 模型按各自有限配置检查，共计 4,602,764 个不同状态，其中默认异步准入 1,242 个、连接启停 9 个、通知顺序 57 个、监听路径 66 个、运行时恢复 24 个、节点连接 50 个、断开撤权 12 个、异步回调 67 个、嵌套等待 51 个、调用链借用 9,225 个、有限任务调度 8,193 个、分片名额交接 655 个、服务调度 35,975 个、发送等待 2,383 个、副本路由 2,128 个、联合准入 4,637 个、任务组 3,248 个、跨进程请求 229 个、原生执行准入 240 个、专用通道委托 21 个、回收交接 27 个、局部挂载 150 个、挂载控制 996 个、动态库子插件换版 26 个、初始化与清理绑定 33 个、单服务换版 17 个、串行实例等待 37 个、多名额等待 358 个、在途访问与退役唤醒 30 个。42 份模型的 163 组错误变体均得到预期的安全性或活性反例。状态数按模型分别统计后相加。 |
| Rust 运行时反例 | [故障注入](../verification/runtime_mutations.py)覆盖十一项准则。在同一源码快照中分别注入 110 处错误，包含错误地串行执行异步服务、忽略异步监听器、放宽未分类接口的并发限制、忽略可用 CPU 数、将等待误计为拒绝、漏发共享额度通知、按名发现时跳过产品授权、忽略私有服务隔离、用过期修订替换服务、允许已结束的调用继续编辑等反例。每个变体均通过编译并触发指定的公开接口测试失败。十一项联合测试通过。 |

## 适用范围

[论文与 DSH 对照](cordis-parity.md)说明十一项的范围。`set_target` 与 `set_target_async` 负责持续装配。直接调用 `prepare`、`commit`、`reconcile` 的宿主自行决定何时重新装配和回收。Agent 通过扩展预览审核根组件、子插件授权及服务配置。自动更新必须留用宿主指定的状态所有者。若需替换，底座先撤回故障能力并向宿主报告，等待明确的迁移决定。

[形式化验证范围](reliability.md#形式化检查及范围)列出源码证明、协议证明和有限状态检查。装配和回收的进展依赖输入最终稳定、资源足够、启动和清理最终返回、任务响应取消，以及执行器持续调度。锁、引用计数、异步任务和外部宿主之间的完整执行路径仍由测试覆盖。整个运行时的端到端证明尚未完成。

## 本地复测

在仓库根目录执行以下命令。DSH 原版行为的复测方法见 [Cordis 对照](cordis-parity.md)。Verus 使用 Linux x86_64 版本，TLC 使用 Java 17。脚本支持用 `AIOS_VERUS` 和 `AIOS_TLA_JAR` 指向本地工具。

```sh
sh verification/prove.sh --mutations
sh verification/check.sh --mutations
RUSTUP_TOOLCHAIN=1.98.1 python3 verification/runtime_mutations.py
sh bridge/verification/check.sh --mutations
cargo +1.98.1 test --offline --locked --all-features --all-targets
cargo +1.98.1 test --offline --locked --doc
cargo +1.98.1 test --offline --locked -p plugin-sdk --all-features
cargo +1.98.1 run --offline --locked --manifest-path sdk/consumer/Cargo.toml
cargo +1.98.1 run --offline --locked --example assembly_order -- --check
cargo +1.98.1 test --offline --locked --manifest-path verification/native-composition/Cargo.toml --workspace --all-features
```

热更新联调的编译及运行命令见[复测说明](code-update.md#复测)。Agent 默认测试跳过需外部运行环境的用例。按[联调环境说明](https://git.xiling.dev/Tenon/examples/src/branch/main/docs/agent-contract-and-compatibility.md#复跑现场验收)准备依赖后，在 Agent 测试命令末尾增加 `-- --include-ignored`。复测 37 项[命令行验证](https://git.xiling.dev/Tenon/examples/src/branch/main/agent/tests/native_agent.py)时，除 Node、DSH 和 OpenClaw 参数外，另用 `--lossless-root` 指定 Lossless Claw 1.3.0，`--clawhub-echo-root` 指定 ClawHub 的 test-echo 安装目录。模型响应由本地 HTTP 服务提供。
