# 插件清单与运行配置

插件清单声明服务、依赖、事件、Hook 和执行方式。Rust 插件用 `#[plugin]` 声明这些信息。内置构建由宏生成 `plugin_manifest()`，动态库构建自动导出插件声明。

产品在 `profile.json` 选择插件并授予访问权限。`discover` 属于调用方的产品配置，不写入插件清单或 ctx 信封。它同时限制动态库按名和按契约发现增量服务的范围。省略时沿用作用域可见性，空数组关闭发现。`inject` 和 `optional` 声明的服务沿用原绑定。

## 1. 插件声明与清单字段

### 1.1 声明服务和依赖

以 `example.echo` 为例，动态库提供方在入口直接注册服务即可。调用方通常直接查询或挂载局部功能，只有整个插件都需要等待服务时才声明 `inject`。

| 插件角色 | 宏声明 | 运行时行为 |
|---|---|---|
| 服务提供方 | 动态库可省略 `provide(EchoService)` | 在 `apply` 中调用 `ctx.provide::<EchoService>(EchoImpl)` 注册实现。 |
| 必需依赖的调用方 | `inject(EchoService)` | 服务就绪后启动插件。处理请求时通过 `ctx.echo()` 调用服务。 |
| 动态库局部功能 | 对已批准的增量服务无需声明 | `ctx.inject::<EchoService>(...)` 随服务启停，`ctx.get(EchoService)?` 返回当前可用的客户端。 |
| 显式可选依赖的调用方 | `optional(EchoService)` | 服务缺失时仍可启动。处理请求时通过 `ctx.get(EchoService)?` 检查服务是否可用。 |

提供方用 `ctx.provide_checked` 登记服务后，`ctx.get` 可以读到已绑定的实例。即使就绪检查还没通过，强类型查询和对同一绑定的按名查询也能取得客户端。`ctx.inject` 等检查通过才挂载子插件，检查再次失败时会撤下它。若调用方没有绑定该契约，只通过字符串发现服务，宿主只返回已就绪的实例。

### 1.2 插件清单字段

下表说明 `plugin_json` 导出的可移植清单。独立动态库的构建与加载见[动态库构建与接口边界](developer.html#dylib-api)。

| 路径 | 类型与缺省 | 来源及约束 |
|---|---|---|
| manifestVersion | 必填字符串，固定为 "0.2" | SDK 生成。独立于插件版本、服务契约版本和通信协议版本 |
| id | 必填字符串 | Manifest::new(id) 指定的稳定插件标识。首字符为英文字母，最长 128 个字符，其余可含英文字母、数字、点、下划线和连字符 |
| version | 必填字符串，主.次.修订 | AIOS 插件包版本。按当前 Schema 使用三段非负整数 |
| package | 必填非空字符串 | 独立动态库取 `build` 指定的构建名。内置构建可用 Cargo 包名。外部插件保留原插件包名 |
| entry | 必填非空字符串 | 逻辑入口，Rust 默认取 id。SDK 导出宏将入口关联到实例工厂 |
| scope | 必填，local 或 inheritable | SDK 默认写入 local。inheritable 允许获授权的子作用域继承 |
| name | 可选字符串 | 插件显示名。宿主以 `id` 识别插件 |
| provide | 可选字符串或数组 | 插件提供的服务键。具体实现由 `ctx.provide` 在启动时登记 |
| inject | 可选数组或对象 | 启动必需的服务键。对象值可携带调用方配置，值为 `null` 仍表示必需依赖 |
| intercept | 可选对象 | 以服务键为键、布尔值为值。与 `inject` 中的调用方配置分开声明 |
| contracts.provide[]、contracts.inject[] | 可选数组 | SDK 从共享契约生成服务版本与方法范围。缺省时必须能从可信契约记录解析所需接口 |
| emits[]、observes[] | 可选数组 | 每项包含 topic、version，分别声明允许发布和监听的事件 |
| hooks[] | 可选数组 | 每项包含 hook、version，可含 phase。声明参与的扩展点及阶段 |
| children[]、exclusiveResources[] | 可选标识符数组 | 分别声明允许申请挂载的子插件和需要独占的资源。省略表示未声明 |
| scheduling | 可选对象 | 声明处理对象的并发能力、可复制性和执行环境。缺省规则见第 3 节 |
| dylib | 动态库交付时必填 | 仅由 `build` 写入交付清单。其他插件沿用原有字段 |

插件包的 `version` 使用三段数字。构建工具遇到不符合格式的版本时应报错，不得直接截断原包版本。

### 1.3 动态库交付清单

交付目录为 `<构建名>/`，包含 `<构建名>.so` 和一份 `plugin.json`。插件作者只需维护源码中的声明。运行配置和授权由目标机管理。

| 字段 | 生成与校验规则 |
|---|---|
| `dylib.sourceId` | 可选的来源标识，由 `kernel build --source-id ID` 写入，长度为 1 到 128 个 ASCII 字母、数字或 `._-:+@`。调用方提供标识，底座不读取源码仓库，也不验证来源声明的真实性。 |
| `dylib.sha256` | 对应最终交付的动态库。安装时同时核对动态库内容和独立审核记录中的摘要。 |
| `dylib.compatibility` | 包含目标平台 `target`、编译器 `rustc`，以及共享标准库 `std`、ABI 库 `abi`、SDK `sdk` 和示例契约库 `contract` 的摘要。`prepare --examples` 生成的 SDK 会附带契约库摘要，普通 `prepare` 生成的 SDK 将 `contract` 设为 `null`。仅编译时使用的入口宏不写入制品兼容字段。 |
| `dylib.description` | 保留服务方法签名、依赖、事件和 Hook 等原始声明。目标机据此解析接口，核对清单的公开字段。 |

构建工具先将清单内容的摘要写入动态库的 `.plugin.manifest` 节，再计算最终动态库的 SHA-256 并填入 `dylib.sha256`。清单摘要覆盖除 `dylib.sha256` 外的所有字段。更改方法签名、版本或声明后应重新构建。

安装工具在装载前核对清单与动态库的对应关系，通过后生成本地批准记录。宿主对外查询的插件清单仅返回公开字段。`dylib` 不进入业务调用的 ctx 信封。

## 2. 从 Rust 声明生成清单

### 2.1 生成结果

示例插件 `text-index` 提供 `text.index` 服务。它调用 `text.normalize`，成功后发布 `text/indexed` 事件。SDK 根据这些声明生成以下清单：

```json
{
  "manifestVersion": "0.2",
  "id": "text-index",
  "version": "1.1.0",
  "package": "text-index",
  "entry": "text-index",
  "scope": "local",
  "provide": "text.index",
  "inject": ["text.normalize"],
  "contracts": {
    "provide": [
      { "key": "text.index", "version": "1.0", "methods": ["prepare"] }
    ],
    "inject": [
      { "key": "text.normalize", "minVersion": "1.0", "methods": ["run"], "multiple": false }
    ]
  },
  "emits": [
    { "topic": "text/indexed", "version": "1.0" }
  ]
}
```

发布方在 `emits` 中声明事件。监听方在 `observes` 中声明相同的 `topic` 和 `version`，并通过 `ctx.on` 或 `ctx.once` 登记回调。

### 2.2 服务契约与依赖判定

服务契约字段及依赖判定规则如下：

| 路径 | 必填性及含义 |
|---|---|
| contracts.provide[].key、contracts.inject[].key | 必填。原始服务键。导出项的 key 必须出现在顶层 provide 中 |
| contracts.provide[].version | 必填，主.次。provider 实现的契约版本 |
| contracts.inject[].minVersion | 必填，主.次。主版本一致，provider 次版本不低于此值 |
| contracts.provide[].methods、contracts.inject[].methods | 必填非空数组。方法名唯一，消费端要求的方法必须包含在提供端实现的范围内 |
| contracts.provide[].name、contracts.inject[].name | 可选。区分同键、同主版本下的具名实现，不改变服务键 |
| contracts.inject[].multiple | 可选布尔值，默认 false。为 true 时按产品配置解析有序服务组 |

插件是否因依赖缺失而延迟启动，只由顶层 `inject` 决定，依赖项中不另填 `required`。局部功能和单次查询可以共用同一项访问声明，宿主根据实际使用的 `ctx` 接口确定依赖归属。

| 需求 | 顶层 inject | contracts.inject | 运行时 |
|---|---|---|---|
| 整个插件必须依赖 | 含该键 | 记录版本和可用方法 | 未就绪时等待，恢复后激活 |
| 查询当前是否可用 | 不含该键 | 记录版本和可用方法 | ctx.get 返回可用客户端或空值。查询不触发父插件重启 |
| 仅局部功能依赖 | 不含该键 | 记录版本和可用方法 | ctx.inject 将依赖记在局部 Fiber 上，其他功能继续运行 |

同一键的多个具名依赖共享启动条件，不能把其中一部分设为必需、另一部分设为可选。具名服务与同名服务组不得混用。

对象形式的 inject 为不同服务保留调用方配置。只有部分键携带配置时，将其他必需键写为 null。以下为声明片段。

```json
{
  "inject": {
    "tools": null,
    "text.normalize": { "trim": true }
  }
}
```

### 2.3 哪些约定必须由契约包提供

清单只保存装配所需的信息，方法的调用规则和扩展点行为仍由契约包定义：

| 清单引用 | 契约包提供 | 装配检查 |
|---|---|---|
| 服务键、版本和方法名 | 参数顺序、输入输出类型、同步或异步返回、流式结果、错误及取消规则 | 同名方法的调用行为必须兼容 |
| 事件名和版本 | 载荷类型，emit、parallel 或允许独立消费的主题语义 | 不得用写入队列成功代替监听完成 |
| Hook 名、版本和阶段 | 触发方、参数、可修改范围、短路值、next 与返回行为 | 只能在已授权阶段介入，无法保留控制行为时拒绝装配 |

同一原名和版本必须解析到明确的契约。指向不同签名或派发规则的记录不得互相覆盖。清单不重复存储方法体、回调或派发代码。

## 3. 插件并发声明

Rust 插件源码可以省略 `scheduling`。当 SDK 能识别全部接收契约，且插件包含异步服务、异步事件监听或异步 Hook 时，导出的清单自动写入 `async`、`singleton`、`unlimited`。要求单实例串行时，在 `#[plugin(...)]` 中指定 `scheduling = Scheduling::SINGLE`，清单对应 `async`、`singleton`、`single`。

外部清单只有方法名，缺少可判断同步或异步的接口声明。下表列出直接解析清单中 `scheduling` 对象时的字段默认值。

| 可选字段 | 允许值 | 缺省与含义 |
|---|---|---|
| concurrency | single、{"limited": N}、unlimited | 默认 single。单副本一次处理一项、最多同时处理 N 项，或服从宿主总额 |
| replication | singleton、stateless、keyed | 默认 singleton。单副本、可复制无状态副本、按授权标识保序分配 |
| execution | local、async、cpu、blocking | 默认 local。保留固定执行环境、异步执行、计算执行或阻塞执行。local 仅允许 single |

`concurrency` 约束一个处理对象同时处理的调用数，`replication` 约束处理对象的数量。省略 `execution` 时按 `local` 校验，因此使用 `limited` 或 `unlimited` 时必须同时声明兼容的执行环境。并发数 `N` 的范围为 1 至 4,294,967,295。

以下清单片段声明[同一对象可以安全并行执行](channels.md#1-声明-provider-能力)，实际名额由宿主分配。省略 replication 时只有一个处理对象。

```json
{
  "scheduling": {
    "concurrency": "unlimited",
    "execution": "async"
  }
}
```

下列声明允许创建多个等价对象，每个对象依次处理请求。插件须登记独立的服务工厂。仅允许同一对象处理多个并发请求时，继续使用 ctx.provide 即可。

```json
{
  "scheduling": {
    "concurrency": "single",
    "replication": "stateless",
    "execution": "async"
  }
}
```

## 4. 产品运行配置

示例宿主在 `profile.json` 中按插件 ID 配置装配关系。`owner` 指定有权启停该插件的父插件，`groups` 指定调用方服务组及其成员顺序，`discover` 限定运行时可发现的服务。三项均由产品控制，不写入插件的 `plugin.json`。

产品按 provider 配置调用通道。宿主先选该 provider 的专用预算，没有专用预算时采用产品默认预算，再与插件声明的安全上限取较小值。

未配置产品预算时，自适应插件按可用 CPU 并行度分配起始名额，再根据等待占比和内存余量调节。受管异步调用在名额用尽时等待。无法满足调用约定时返回 `unsupported`，不能因为缺少配置而跳过准入检查。

下例演示如何给第 3 节的可复制插件配置产品预算，数值仅作格式示例。该设置与插件清单分开保存，不能写入 `plugin.json`。

```json
{
  "maxInFlight": 8,
  "queueCapacity": 64,
  "queueBytes": 1048576,
  "timeoutMs": 500,
  "replicas": { "min": 1, "max": 8 },
  "scaling": "adaptive"
}
```

| 字段 | 配置规则 |
|---|---|
| maxInFlight | 整个实例池同时处理的请求上限。排空中的调用继续占用额度 |
| queueCapacity、queueBytes | 接收端等待缓冲区的条数和载荷字节上限。两者同时为零时由调用方等待发送，否则必须同时为正 |
| senderCapacity、senderBytes | 独立可选的非负整数。缓冲区外等待发送和等待共享配额的合计条数、载荷字节上限。省略表示该维度没有额外限制，超限返回 queue_full |
| timeoutMs | 等待和执行共用的时限，单位为毫秒，不能延长上游时限 |
| replicas.min、replicas.max | 最少和最多处理副本数，均为正整数，min 不超过 max。singleton 要求两者均为 1 |
| scaling、policy | fixed 使用固定数量，min 与 max 相等。adaptive 采用宿主策略。custom 要求 policy 指定授权的策略插件，其他方式禁止填写 policy |

单个处理对象可同时处理 N 项请求、当前有 R 个就绪副本且无排空任务时，所有副本合计最多接收 min(maxInFlight, R × N) 项并发请求。服务别名和多个调用方共用这一额度。

插件不需要声明线程数、协程数或消息队列。产品预算由宿主配置，外部插件的并发能力由适配层依据契约和宿主授权确认。未确认可以重入时，同一处理对象串行执行。同步调用无法立即执行时返回 busy。产品可以收紧插件允许的并发范围，不能强制将单个服务对象复制为多个副本。

## 5. 格式与组合校验

宿主按以下顺序核验清单。JSON Schema 只检查结构和部分字段组合；依赖、契约、授权和工厂还须分别检查。

| 阶段 | 核验项 | 异常处理 |
|---|---|---|
| 读取 | 按 `manifestVersion` 选择对应的字段规则，不能在同一份清单中混用不同格式 | 未知版本返回 unsupported。混写或字段非法返回 invalid_configuration |
| 解析契约 | 核对键、名称、主次版本、可用方法、事件和 Hook 的返回规则。重复或冲突声明不得按后项覆盖前项 | 冲突返回 invalid_configuration。必需行为无对应实现返回 unsupported |
| 核验授权 | 核对发布、访问、监听、介入、子插件和独占资源。未授权不能解释为可选依赖缺失 | 拒绝越权操作并返回 permission_denied |
| 核验资源 | 校验副本范围、工厂、执行环境及产品预算。检查 min ≤ max、fixed 数量固定、singleton 只有一个副本 | 配置矛盾返回 invalid_configuration。宿主不支持必需模式返回 unsupported |
| 激活并提交 | 核对 apply 实际登记的服务和声明。必需依赖暂不可用时保留等待状态，不能发布不完整的候选 | 启动失败撤销候选登记。已有可用绑定不被失败候选替换 |

校验清单时，先注册[并发配置规则](scheduling.schema.json)，再加载[插件清单规则](manifest.schema.json)。产品预算单独按并发配置中的 `product` 定义校验。

[provider](examples/plugin.json) · [只调用服务的调用方](examples/consumer.json) · [多副本插件](examples/replicated-plugin.json) · [产品预算](examples/product-scheduling.json) · [SDK 接口](sdk.md)
