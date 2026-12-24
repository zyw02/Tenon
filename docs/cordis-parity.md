# Cordis 核心机制与 AIOS 十一项设计准则

**十一项作为 AIOS 可组装底座的一级验收标准。** 覆盖范围为论文第 3、4 节的时空可组合性与第 5.1 节的核心运行时。每项都须落实到[可检查的行为](composability-status.md)和[安全性、活性约束](reliability.md#十一项能力的证明)。论文没有规定能力项数，编号由 AIOS 维护。

## SDK 0.4.0 的对照基线

服务查询沿用 `ctx.get(name)`。Rust 的 `Call` 回调传入服务键时取得受当前调用约束的代理，传入契约标记时取得强类型客户端。[对照示例](../sdk/examples/contract_trace.rs)同时检查两种写法的结果和隔离行为，再与原版 Cordis 的 `ctx.get('memory')` 比较。Rust 按名调用需要可编解码的契约，服务不可见返回 `None`，不提供 `strict = false`。产品可以授权调用方发现尚未声明的增量服务。目录查询仅供工具使用，普通插件无需枚举服务。

本次发布按 DSH v0.3.0-rc.4 的 @deepseek-ai/cordis 4.2.1 和可选的 cordis-plugin-timer 1.3.1 核对。版本和完整性摘要见[依赖锁](../verification/concurrency/cordis-sdk/package-lock.json)。[兼容范围](ctx-sdk/compatibility.md)逐项列出 Rust 接口、已验证行为和差异。

[原版行为测试](../verification/concurrency/cordis-sdk/contract.test.mjs)对原生 Context 和包装后的宿主各运行同一组 14 项检查。[差分测试](../verification/concurrency/cordis-sdk/compare.test.mjs)分别执行原版插件和 [Rust 插件](../sdk/examples/contract_trace.rs)，逐项比较服务返回、隔离查询、一次性和前置监听顺序、裁决结果、Hook 拦截与清理记录。另两组比较配置、重启与保存通知，以及对象式 inject 对 false、0、空字符串和 null 的处理。官方 DSH 技能服务和文件工具另经实际通道联调。这三项结果分别报告，不能由原版行为测试推断所有插件都能在 Rust 中直接运行。

[公开接口检查](../verification/concurrency/cordis-sdk/exports.test.mjs)将原包和 SDK 作为同一工程的依赖加载，逐项检查 26 个运行时导出是否指向相同的值，并通过 TypeScript 编译器检查全部 49 个导出符号的声明身份。后者包含运行时名称和纯类型，不与前者相加。源码工程和离线安装的独立工程均已通过。这项检查适用于 JS/TS 的包入口，Rust 通过类型化接口和执行记录单独核对。

服务查找对照同时覆盖直接访问和 ctx.get。依次验证服务缺失、首次登记、原位更新、撤回、重新登记。必需依赖只在服务就绪时收到事件，事件回调中两种访问方式均须读取当时的服务值。用新的隔离标签查询时，原有服务不可见。两端分别运行各自的插件，比较调用结果和清理记录。原生 ctx.get 可查询未声明的服务，Rust 的访问边界见[兼容范围](ctx-sdk/compatibility.md)。

使用 Node.js 24.16 和 Rust 1.98.1 在仓库根目录复跑。

~~~bash
export AIOS_DSH_ROOT="$PWD/verification/concurrency/cordis-sdk"
export NODE_PATH="$AIOS_DSH_ROOT/node_modules"
npm ci --prefix "$AIOS_DSH_ROOT" --ignore-scripts --no-audit --no-fund
npm ci --prefix sdk/cordis --ignore-scripts --no-audit --no-fund
node --test sdk/cordis/tests/*.test.mjs verification/concurrency/cordis-sdk/*.test.mjs \
  verification/concurrency/dsh-contract.test.mjs verification/concurrency/manifest.test.mjs \
  verification/concurrency/envelope.test.mjs
cargo +1.98.1 test --locked --manifest-path sdk/Cargo.toml --workspace --all-features
cargo +1.98.1 test --locked --all-features --test ctx --test extension_contract
cargo +1.98.1 build --locked --manifest-path sdk/Cargo.toml --all-features --examples
node sdk/cordis/examples/roundtrip.mjs "${CARGO_TARGET_DIR:-sdk/target}/debug/examples/cordis_bridge"
node sdk/cordis/examples/burst.mjs "${CARGO_TARGET_DIR:-sdk/target}/debug/examples/cordis_load" "$AIOS_DSH_ROOT"
~~~

实际工具联调需要将 AIOS_DSH_ROOT 改为完整的 DSH 安装目录，并将 AIOS_NODE 指向 Node 可执行文件。

~~~bash
cargo +1.98.1 test --locked --manifest-path agent/Cargo.toml --features scheduling \
  --test replica_channel --test s3_channel --test channel_composition -- --include-ignored
~~~

### 原版 DSH 多会话验证

[会话驱动](../verification/concurrency/cordis-sdk/live/sessions.mjs)为每个 Agent 创建独立会话，在各自的作用域注册同名、内容不同的技能。官方 Agent Loop 驱动两步推理，官方 dsh-tool-skill 调用 dsh-skill。固定模型响应使每次任务都触发一次工具调用。逐会话核对调用标识、技能内容、最终答复和完成事件。原生路径和底座路径使用相同插件、输入与模型。

[Rust 进程](../verification/concurrency/cordis-sdk/live/main.rs)使用公开 SDK 处理 skills 的 list、snapshot、get 三个异步方法的准入。JS 对象留在原进程。默认使用一次性标识逐次准入，专用通道可在 Rust 授权后由同一宿主执行并发计量。测试端点声明上限 8，产品预算 16，队列容量 1,024。统计从统一提交开始至各自 whenIdle 返回的时延，包含协议与进程间通信，排除进程启动、建会话和事后校验。

~~~bash
live=verification/concurrency/cordis-sdk/live
export AIOS_DSH_ROOT="$PWD/verification/concurrency/experiment-one/dsh"
export NODE_PATH="$AIOS_DSH_ROOT/node_modules"
npm ci --prefix "$AIOS_DSH_ROOT" --ignore-scripts --no-audit --no-fund
cargo +1.98.1 build --locked --manifest-path "$live/Cargo.toml" --release
bridge="${CARGO_TARGET_DIR:-$live/target}/release/aios-cordis-live"
for n in 1 1000; do
  node "$live/sessions.mjs" "$n" direct
  for mode in kernel wire-index local indexed; do
    node "$live/sessions.mjs" "$n" "$bridge" "$mode"
  done
done
~~~

CI 对直接调用、Rust 逐次准入、本地委托三条路径分别开启和关闭作用域索引，每组运行 32 个会话。发布对照还加入上一版 SDK。[对照程序](../verification/concurrency/cordis-sdk/live/compare.py)轮换顺序，按轮比较。另用 --indexed-control 固定事件索引，只改变调用的准入方式。每个进程的峰值 RSS 单独记录。模型响应固定，结果仅代表该调用链，不能推算在线模型时延或生产容量。

### 0.4.0 的测量结果

在相同的 4 vCPU、7.44 GiB 环境下交替运行两个版本。开启作用域索引、每次调用均由 Rust 检查并发额度时，两版的执行上限均为 8，每轮 1,000 个会话全部正确完成。新版在 12 轮中每轮 P95 都更低，中位数从 4.029 秒降至 3.789 秒，降低 6.0%。最晚完成时间从 4.056 秒降至 3.818 秒，降低 5.9%。Rust 进程峰值 RSS 中位数从 6.93 MiB 降至 6.84 MiB。

| 调用方式 | 单会话 ms | P50 秒 | P95 秒 | P99 秒 | 最晚完成 秒 | Node RSS 峰值 MiB | Rust RSS 峰值 MiB |
|---|---:|---:|---:|---:|---:|---:|---:|
| 0.3.0 逐次准入 | 41.61 | 5.265 | 5.693 | 5.730 | 5.735 | 365.98 | 6.91 |
| 0.4.0 逐次准入 | 40.03 | 5.213 | 5.632 | 5.668 | 5.678 | 353.23 | 6.86 |
| 0.3.0 逐次准入＋作用域索引 | 41.10 | 3.742 | 4.029 | 4.053 | 4.056 | 367.02 | 6.93 |
| 0.4.0 逐次准入＋作用域索引 | 40.21 | 3.519 | 3.789 | 3.815 | 3.818 | 356.37 | 6.84 |
| 0.3.0 专用通道委托＋作用域索引 | 32.94 | 3.616 | 3.933 | 3.959 | 3.966 | 386.35 | 4.19 |
| 0.4.0 专用通道委托＋作用域索引 | 33.03 | 3.537 | 3.834 | 3.864 | 3.871 | 386.77 | 4.18 |

逐次准入路径的执行名额占用峰值为 8，等待峰值为 992。两版都逐轮核对 4,000 次请求、4,000 次回调和相应的应答，合计 16,000 条控制消息。1,000 个会话同时提交，不代表技能插件有 1,000 次同时执行的调用。

另用 1,000 个独立作用域访问同一个 DSH 官方技能服务。每个作用域顺序执行 snapshot、list、get、snapshot，核对同名技能的不同内容。4,000 次请求均经过 Rust 逐次准入。最后一条完成时间从 749.02 ms 变为 574.18 ms，降低 23.3%。该项不含 Agent Loop、模型或工具编排。

对 0.4.0 另做 6 轮固定索引的管控开关对照。千会话 P95 中位数为直接调用 3.628 秒、Rust 逐次准入 3.749 秒、专用通道委托 3.707 秒。逐次准入相对直接调用增加 121 ms，6 轮均有额外开销。专用通道委托增加 78 ms，4 轮较慢。委托只适用于可信且独占一条服务通道的宿主，授权后由宿主计量。需要逐次审计或共用额度时使用 Rust 逐次准入。

在 Rust 本地测试中，4 个调用线程共享同一对 reader 和 store 插件。每轮 30 万次查询，吞吐中位数从 245.5 万次/秒提高到 319.5 万次/秒。安装 1,000 个监听组件、只有一个匹配目标主题时，4 线程事件分发吞吐从 148.0 万次/秒提高到 316.5 万次/秒。两项在 12 轮中均有提升。这些吞吐量不代表完整智能体任务的交付能力。

在测试传输层暂缓交付首批回调，确保队列装满。新旧版均在 2,000 次 DSH 服务请求中占用 8 个执行位、1,024 个排队位，明确拒绝 968 个超额请求。主动取消 16 个仍在排队的请求后，原批次完成 1,016 个，再补入的 16 个全部完成。恢复探测成功。在途数、排队数和排队字节归零。此处使用确定性的等待屏障，只验证容量与回收。

先统计每轮的分位数，再对各轮取中位数。记录范围和命令见[复测说明](../verification/concurrency/cordis-sdk/live/README.md)。固定响应模拟模型，不含网络或真实推理。服务调用按准入计量，执行上限保持不变。

### 0.3.0 的测量结果

在同一台 4 vCPU、7.4 GiB 的 Linux 虚拟机上，用 Node.js 24.16.0 和 Rust 1.98.1 对两份离线包各运行六轮。每轮 1,000 个会话均完成，逐次准入路径的 4,000 次服务请求均经 Rust 校验。下表为逐轮指标的中位数。单会话另起进程，每轮只提交一次。

| 配置 | 单会话 | 千会话 P95 | 最后完成 | Node 峰值 RSS | Rust 峰值 RSS |
|---|---:|---:|---:|---:|---:|
| DSH 原生直调 | 34.93 ms | 5.267 s | 5.311 s | 382.98 MiB | — |
| 0.2.0 逐次准入 | 40.02 ms | 5.464 s | 5.501 s | 366.22 MiB | 6.90 MiB |
| 0.3.0 逐次准入 | 39.64 ms | 5.449 s | 5.490 s | 364.53 MiB | 6.92 MiB |
| 0.3.0 逐次准入，开启作用域索引 | 40.68 ms | 3.826 s | 3.851 s | 367.88 MiB | 6.91 MiB |
| 0.3.0 本地委托 | 32.94 ms | 5.316 s | 5.368 s | 383.19 MiB | 4.18 MiB |
| 0.3.0 本地委托，开启作用域索引 | 31.83 ms | 3.696 s | 3.727 s | 385.99 MiB | 4.19 MiB |

主要收益来自跳过无关作用域的通知检查。独立的第二组实验固定开启索引，六轮千会话 P95 中位数分别为直接调用 3.628 秒、逐次准入 3.849 秒、本地委托 3.652 秒。逐次准入保留逐调用审计。本地委托将每轮 16,000 条准入控制消息减至授权和回执各一次，仍在宿主内核对每次调用。完整条件和数据校验见[复测说明](../verification/concurrency/cordis-sdk/live/README.md)。

### 作用域索引与通道委托

[作用域索引](../sdk/cordis/scoped-events.mjs)仅在宿主明确选择的 DSH 通知主题上使用。按原登记顺序合并全局、无标签、本级与祖先的候选项，再交给当前版本的 Cordis 生成回调。保留原生过滤和撤销判断。普通接收者、存在 internal/dispatch 观测、监听器不足 8 个或其他分发方式均走原实现。使用方须保证作用域标签稳定、接收者为未修改的 DSH 载体且过滤器无副作用。索引按 Cordis 4.2.1 的首尾插入和原地撤销规则更新，切换依赖版本须重做[顺序、撤销和父级变化差分](../verification/concurrency/cordis-sdk/scoped-events.test.mjs)。

[通道委托](../sdk/src/channel/local.rs)由宿主在装配期选择。仅可委托独占的同一作用域单实例通道。原生提供者和消费方保留原接口，受管消费方必须挂在代理作用域下。Rust 按插件声明及产品预算计算上限，在同一通道锁内排除其他准入。宿主从一次性授权中读取上限，所有选定方法共用一条有界队列。运行中以 route.load() 观察宿主，Rust 收到终态回执后合并计数。需要 Rust 逐次审计、跨宿主共享、公平分组或多实例路由时保留逐次准入。普通直调、未挂入的插件及内部线程不在代理控制范围内。

## 核心机制对照

按论文[表 2](https://arxiv.org/pdf/2608.25512#page=58)逐组核对核心操作，再用第 4 节的定理检查多个操作组合后的性质。统一 Context、注册表一致性和受管状态边界贯穿各项。单独给每一个接口或生命周期状态编号，会重复计算同一项能力。

| 论文中的对象或操作 | [AIOS 准则](architecture.md#项目设计准则) | 工程要求 |
| --- | --- | --- |
| Context、上下文树、登记集合、实例标识 | 全部，重点为 2、4、7 | 实例、服务、作用域与登记项可以追溯。每个有效地址只有一个提供者，每个活动子插件只有一个直接父实例。 |
| 受管操作、逆操作、累积撤销、恢复 | 1、2 | 退出、失败与取消均回收本实例的受管操作。撤回后的可观察状态保留其他独立操作的结果。 |
| 服务存储、读取与提供、依赖声明、可用提供者、目标视图 | 3、9、11 | 服务按声明解析。依赖未就绪时等待，依赖变化后自动调整，失效访问被拒绝。 |
| 按键隔离、按键叠加元数据 | 4、10 | 可以单独隔离或重定向服务。多个使用方共享一个提供者时，仍可取得各自的有序配置。 |
| 组件实例、父子归属、派生 Context、插入、退役与移除 | 7、8 | 获得授权的插件可递归组装。局部功能能独立等待或恢复，父实例退出会撤下其后代。 |
| 应用函数、生命周期状态、异步过渡、激活开始、迭代、完成、中止与失败 | 1、3、8、11 | 激活期间使用同一组依赖，继续执行前检查输入。过期候选不能发布，已登记的资源必须回滚，失败可以查询。 |
| 已提交视图、退出、卸载和等待下游完成 | 1、3、5、9、11 | 停止新准入。正常换版保留在途调用的视图。旧依赖可用于清理，使用方清理结束后才能释放提供者。 |
| 状态保持与恢复精确性，定理 64、68 及推论 69 | 1、2、4、7、9 | 每次状态变化都保持归属和注册表一致。按受管接口能观察到的结果判断恢复是否完整。 |
| 启停顺序与依赖解析一致性，定理 70、71 | 3、5、11 | 区分准备阶段、已提交调用和清理阶段，分别检查依赖可用性与顺序。调用快照是 AIOS 为支持并发换版增加的要求。 |
| 进展与合流，定理 73、80 | 6 | 分别检查输入稳定后装配能结束，以及相同装配意图、有效输入和有序规则下可观察结果一致。保留宿主有意指定的先后顺序。 |

论文第 5.2 节的配置加载、代码热更新，DSH 的各类事件分发 API，以及不同生态的 Agent 契约单独验收。十一项只判定微内核的组合语义。论文的定理针对其形式模型，AIOS 的证明以本项目实际验证的函数和协议为准。

## 代码热更新

[局部依赖对照](../sdk/interop/tests/scoped_reference.mjs)使用同一组服务装入、撤回和恢复操作，比较 Cordis 4.2.1 与最小 Rust 宿主的查询结果。`ctx.inject` 登记的召回 Hook 随 `memory` 启停，父插件持续可用。两侧均返回 `basic → AIOS → basic → AIOS`。第二组对照覆盖私有实现与公共实现共存、拒绝修改他人的服务、更新私有值与当前挂载提供的服务，以及移除公共服务后的私有访问。另用[四组 Rust 测试](../sdk/interop/tests/scopes.py)检查局部重启、清理与动态库换版。

[单进程服务联调](../sdk/interop/tests/cordis.mjs)用原版 Cordis 4.2.1 和 Rust 动态库分别执行同一组操作。核对必需服务缺失时等待、双向调用、同一提供方更新、撤回后停用、重新挂载和可选服务缺失，共八项可观测结果。Rust 的 get_label 和 get_source 对外保留 getLabel 和 getSource。同一用例还对照 12 项事件与 Hook 结果，涵盖无监听时的应用决策、emit、once、parallel、bail、serial、同步及异步 waterfall、换版和撤销。明确拒绝、未获得同意和未调用 next 均不进入示例中的实际操作。无监听时拒绝执行是流程插件的选择，底座没有预设业务决策。二进制装载、旧库回收和类型校验另行验证。

[动态库事件实现](../native/dylib/src/events.rs)沿用当前运行版本的事件总线。发布者和监听者各自从自己的 ctx 获得调用权限。触发时间由发布者代码确定，hook_phase 校验双方约定的阶段。跨库传递结构化数据。Rust 的 waterfall 和 waterfall_async 分别表达同步和异步回调。原生 JS 的动态对象、框架内部事件和未登记的业务切入点不在这组对照范围内。

论文第 5.2.2 节的算法 8 至 10 归入框架层。两者都要求按代码依赖识别变化，在加载失败时保持原组合可用。

| 更新环节 | Cordis 论文 | AIOS 加载器 |
| --- | --- | --- |
| 识别代码变化 | 区分已改模块与须重启的外部模块 | 单文件按内容比较，多文件按发布清单和摘要核对。声明的固定文件改变时报告需要重启 |
| 确定受影响的入口 | 沿模块导入关系查找需要重载的组件 | 从各入口求出全部可达文件，比较每个入口的文件集合和内容。导入关系来自交付清单，可合并 esbuild 的分析结果 |
| 重新加载与回退 | 备份模块缓存，加载失败时恢复缓存并重新挂载原组件 | 先从独立副本加载新版动态库或启动工作进程，通过原装配事务整组提交。失败时保留原实例。提交后可从上一组副本显式回退 |

AIOS 按插件所用的执行环境确定更新范围。可信 Rust 动态库可以在同一宿主内逐个替换，独立程序更换对应工作进程，共享 Node 模块缓存的 DSH 插件一起重建。静态链接到 Rust 宿主的函数随宿主发布。文件监测、可替换范围和回退期限见[插件代码热更新](code-update.md)。

## 早期 Cordis 4.1.0 行为对照

基线为 DSH 标签 `dsh-v0.2.2-rc.5`（`9c2670d3bce5275e0d1610272958121af87787bb`）下的 `vendor/cordis`，对应 `@deepseek-ai/cordis@4.1.0` 和 `@deepseek-ai/cosmokit@1.9.0`。下表比较 [DSH 的 9 项行为测试](../tests/behavior_compare/cordis.test.mjs) 与 AIOS 的[基础行为](../tests/behavior_compare.rs)、[持续装配](../tests/composability.rs)和[插件自主装配](../tests/extension_contract.rs)。

| 对照项 | DSH Cordis | AIOS |
| --- | --- | --- |
| 事件返回时机 | `emit` 调用同步部分后返回，不等待异步部分。 | `emit` 在返回前完成同步监听。缓冲消息另用 `publish`。 |
| 一次性监听与前插 | 前插监听按逆序先执行，一次性监听只进入一次。 | 顺序一致，递归派发前已取得一次性监听的唯一执行权。 |
| 依赖撤回 | 新查询失效。清理仍可读原依赖，提供者恢复后使用方重启。 | 持续装配自动恢复，故障分支停止新准入，清理保持原依赖。 |
| 单项隔离 | 隔离一个键，其余键继续继承。 | `inherit` 加 `isolate` 隔离指定服务地址，其他地址继续继承。 |
| 提前撤销 | 单项可提前撤销，再次调用和整体退出均不会重复执行。 | 同一登记只允许取走一次撤销动作，且核对发起实例。 |
| 递归挂载与条件启停 | 依赖变化只启停相应子功能。父插件退出时会递归撤回，多个清理回调可并发启动。 | 子插件须获宿主授权。归属关系直接参与启停排序，子组件先完成清理再释放父组件。 |
| 声明约束 | 插件直接访问未声明属性会报错，显式 `ctx.get` 仍能读到已登记的服务。 | 插件按声明获取服务，完整目录查询由宿主持有。父子归属本身不授予服务访问权。 |
| 使用方定制 | 同一服务按上下文和 `inject` 的配置分别返回结果。 | 作用域配置和直接使用方的配置由服务定义合并规则，按这次调用的绑定获取。 |
| 激活时撤回 | 等待中的候选未对外生效，撤回后清理一次。 | 候选保持私有。输入过期时禁止再次执行后续启动步骤或提交，已登记动作逆序回滚。 |

## 当前兼容边界

- 插件可直接使用 `ctx.emit`、`parallel`、`bail`、`serial`、`waterfall` 和 `waterfall_async`。通知、裁决和控制后续执行分别由契约声明。`publish` 单独管理缓冲消息。见[跨库示例](../sdk/interop/tests/public_hooks.py)。
- 内置与动态库均支持异步 `apply`、`plugin`、`inject`、作用域隔离、配置解析和更新、启动及运行时监听、同步和异步清理。独立子插件必须由产品配置授权。`ctx.get` 按契约标记和名称分别解析。清理只允许访问原绑定的类型化依赖。动态库在初始化失败、登记尚未移交时只能执行本地回滚。
- [接口检查](../sdk/interop/tests/context_surface.py)比较公开方法名、上下文阶段和异步声明。[同源测试](../sdk/interop/tests/portable.rs)与[实际动态装载测试](../sdk/interop/tests/late_init.py)分别验证调用结果。接口名称一致不能证明 JS 对象行为、具体 Rust 类型和生命周期完全相同。详见[动态库接口](ctx-sdk/dylib-api.md#局部挂载与清理)。
- 原版插件的异步调用可在消费方挂载前通过 routeServices 绑定到跨语言 JSON 端点，或用 routeLocalServices 只把准入交给 Rust，原生实参、作用域对象和返回值留在 Cordis。后者使用相同的执行额度及排队机制。未选中的调用不自动接入。见[并发验证](ctx-sdk/channels.md)。
- JavaScript 的 Proxy、动态反射、非严格读取、this 和 Symbol 等行为保留在 Cordis 运行时。Rust 使用类型化服务代理和强制授权检查。

## 复跑早期 4.1.0 对照

在 AIOS Kernel 仓库根目录执行 Rust 测试。

```sh
cargo +1.98.1 test --locked --offline --test behavior_compare --test composability --test extension_contract --test inline_events
```

已有上述版本的 Cordis 时，将 `DSH_CORDIS_ENTRY` 设为其 `lib/index.js` 的绝对路径，运行 `node --test tests/behavior_compare/cordis.test.mjs`。也可按以下方式校验官方制品后在 Linux 的 Bubblewrap 环境中运行。

```sh
set -eu
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
base=https://registry.npmjs.org/@deepseek-ai
curl --fail --silent --show-error "$base/cordis/-/cordis-4.1.0.tgz" -o "$scratch/cordis.tgz"
curl --fail --silent --show-error "$base/cosmokit/-/cosmokit-1.9.0.tgz" -o "$scratch/cosmokit.tgz"
printf '%s  %s\n' \
  '089ae33720642a7d527ef05051c80560a1672e34beb8aae174cb1b1d4eb4c5a6ef8b5d9dfb143e21048d94c13967e07ee198ba9f8043927298f78b443dea38ef' "$scratch/cordis.tgz" \
  'e4ed52e77999889c9961cbf1c43d10bf5118eea14f4b16c6c83f026d52ba830ed6f45bdc5d98f66085f56643aac904375eddab1646431c9bf4f95dd99a6a7c08' "$scratch/cosmokit.tgz" \
  | sha512sum -c -
for pkg in cordis cosmokit; do
  dest="$scratch/node_modules/@deepseek-ai/$pkg"
  mkdir -p "$dest/lib"
  for member in package.json lib/index.js; do
    tar -xOzf "$scratch/$pkg.tgz" "package/$member" > "$dest/$member"
  done
done
bwrap --unshare-all --die-with-parent --clearenv --uid 65534 --gid 65534 \
  --ro-bind /usr /usr --ro-bind /lib /lib --ro-bind /lib64 /lib64 \
  --dev /dev --proc /proc --tmpfs /tmp \
  --ro-bind "$scratch/node_modules" /probe/node_modules \
  --ro-bind "$PWD/tests/behavior_compare/cordis.test.mjs" /probe/cordis.test.mjs \
  --chdir /probe --setenv DSH_CORDIS_ENTRY /probe/node_modules/@deepseek-ai/cordis/lib/index.js \
  -- /usr/bin/node --test cordis.test.mjs
```

跨进程验证另见 [Agent 生态接入记录](agent-composition-probe.md)。
