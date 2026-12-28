# Cordis 核心机制与 AIOS 十一项设计准则

**十一项作为 AIOS 可组装底座的一级验收标准。** 覆盖范围为论文第 3、4 节的时空可组合性与第 5.1 节的核心运行时。每项都须落实到[可检查的行为](composability-status.md)和[安全性、活性约束](reliability.md#十一项能力的证明)。论文没有规定能力项数，编号由 AIOS 维护。

## SDK 0.4.0 的对照基线

服务查询沿用 `ctx.get(name)`。Rust 的 `Call` 回调传入服务键时取得受当前调用约束的代理，传入契约标记时取得强类型客户端。[对照示例](../sdk/examples/contract_trace.rs)同时检查两种写法的结果和隔离行为，再与原版 Cordis 的 `ctx.get('memory')` 比较。Rust 按名调用需要可编解码的契约，服务不可见返回 `None`，不提供 `strict = false`。动态库默认可以用 `ctx.get(EchoService)?` 和 `ctx.get("example.echo")?` 查询当前作用域内的增量服务，服务不可见时都返回 `None`。`discover` 可进一步限制两种查询。强类型查询的契约由 `kernel build` 自动收集，宿主在装配时校验。目录查询仅供工具使用，普通插件无需枚举服务。

本次发布按 DSH v0.3.0-rc.4 的 @deepseek-ai/cordis 4.2.1 和可选的 cordis-plugin-timer 1.3.1 核对。版本和完整性摘要见[依赖锁](../verification/concurrency/cordis-sdk/package-lock.json)。[兼容范围](ctx-sdk/compatibility.md)逐项列出 Rust 接口、已验证行为和差异。

[原版行为测试](../verification/concurrency/cordis-sdk/contract.test.mjs)对原生 Context 和包装后的宿主各运行同一组 14 项检查。[差分测试](../verification/concurrency/cordis-sdk/compare.test.mjs)分别执行原版插件和 [Rust 插件](../sdk/examples/contract_trace.rs)，比较服务返回、隔离查询、前置监听顺序、`once` 前后的快照长度、回调内可见的监听登记、裁决结果、异步 Hook 跳过 `next()` 时的执行次数和清理记录。另两组核对配置更新、重启与保存通知，以及[对象式注入](../sdk/examples/injection_trace.rs)对 `false`、`0`、空字符串和 `null` 的处理。普通子插件和空依赖挂载继承父级的注入值，局部重新声明同一服务时保留各层拦截配置。

[同宿主调用](../sdk/cordis/tests/local.test.mjs)将 Cordis 直接调用与逐次准入、通道委托对照。同一调用方通过两个派生上下文并发调用中间服务。两个请求都使用中间服务声明的注入配置，各自携带自己的拦截配置。官方 DSH 技能服务和文件工具另经实际通道联调。上述检查只覆盖各自执行的契约。

监听器失败由各运行时的用例分别核对。[Cordis 4.2.1 契约测试](../verification/concurrency/cordis-sdk/contract.test.mjs)让首尾监听器同步抛错，核对中间的 `once` 仍执行且只执行一次。另一个用例让第二个异步监听器先失败，再释放第一个，核对 `parallel` 的错误仍按派发顺序排列。[Rust 的通知测试](../sdk/tests/events.rs)核对首尾失败与中间的单次监听，[快照测试](../sdk/tests/receivers.rs)核对单个回调的错误类型。

[公开接口检查](../verification/concurrency/cordis-sdk/exports.test.mjs)将原包和 SDK 作为同一工程的依赖加载，逐项检查 26 个运行时导出是否指向相同的值，并通过 TypeScript 编译器检查全部 49 个导出符号的声明身份。后者包含运行时名称和纯类型，不与前者相加。源码工程和离线安装的独立工程均已通过。这项检查适用于 JS/TS 的包入口，Rust 通过类型化接口和执行记录单独核对。

服务查找对照同时覆盖直接访问和 ctx.get。依次验证服务缺失、首次登记、原位更新、撤回、重新登记。必需依赖只在服务就绪时收到事件，事件回调中两种访问方式均须读取当时的服务值。用新的隔离标签查询时，原有服务不可见。两端分别运行各自的插件，比较调用结果和清理记录。原生 ctx.get 可查询未声明的服务，Rust 的访问边界见[兼容范围](ctx-sdk/compatibility.md)。

使用 Node.js 24.16 和 Rust 1.97.1 在仓库根目录复跑。

~~~bash
export AIOS_DSH_ROOT="$PWD/verification/concurrency/cordis-sdk"
export NODE_PATH="$AIOS_DSH_ROOT/node_modules"
npm ci --prefix "$AIOS_DSH_ROOT" --ignore-scripts --no-audit --no-fund
npm ci --prefix sdk/cordis --ignore-scripts --no-audit --no-fund
node --test sdk/cordis/tests/*.test.mjs verification/concurrency/cordis-sdk/*.test.mjs \
  verification/concurrency/dsh-contract.test.mjs verification/concurrency/manifest.test.mjs \
  verification/concurrency/envelope.test.mjs
cargo +1.97.1 test --locked -p plugin-sdk --all-features
cargo +1.97.1 test --locked --all-features --test ctx --test extension_contract
cargo +1.97.1 build --locked --manifest-path sdk/Cargo.toml --all-features --examples
node sdk/cordis/examples/roundtrip.mjs "${CARGO_TARGET_DIR:-target}/debug/examples/cordis_bridge"
node sdk/cordis/examples/burst.mjs "${CARGO_TARGET_DIR:-target}/debug/examples/cordis_load" "$AIOS_DSH_ROOT"
~~~

完整的 Agent 联调依赖上层应用。底座的 DSH 插件对照用例见[跨进程验证](../bridge/README.md)。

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

动态库的 `#[plugin]` 内联模块用 `ctx.inject([MemoryService], apply)`、`ctx.on(Recall, handler)` 和 `ctx.serial(Recall, query).await?` 表达 Cordis 的局部挂载、监听和顺序询问。[动态库示例](../sdk/interop/basic/recall.rs)由[宿主命令测试](../host/tests/commands.rs)直接编译和加载。宏只处理静态契约名和可识别的上下文，事件按契约定型。旧式显式泛型仍可用。

[局部依赖对照](../sdk/interop/tests/scoped_reference.mjs)使用同一组服务装入、撤回和恢复操作，比较 Cordis 4.2.1 与最小 Rust 宿主的查询结果。在动态库中，`ctx.inject`、`ctx.isolate` 和私有 `provide`、`set` 共用 `ctx.get` 的已批准增量契约，不需要额外的 `optional`。`ctx.inject` 登记的召回 Hook 随 `memory` 启停，父插件持续可用。两侧均返回 `basic → AIOS → basic → AIOS`。第二组对照覆盖私有实现与公共实现共存、拒绝修改他人的服务、更新私有值与当前挂载提供的服务，以及移除公共服务后的私有访问。另用[四组 Rust 测试](../sdk/interop/tests/scopes.py)检查局部重启、清理与动态库换版。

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

在底座源码根目录执行 Rust 测试。

```sh
cargo +1.97.1 test --locked --offline --test behavior_compare --test composability --test extension_contract --test inline_events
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

跨进程复测见[节点装配与通信](../bridge/README.md)。
