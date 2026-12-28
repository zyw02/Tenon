# 用 ctx 发现实例、等待变化和定向调用

常驻和动态库 Rust 插件可以通过同一份服务契约调用本机实现或远端实例。调用方使用 `plugin_sdk::prelude::*`。常驻构建需要启用 `plugin-sdk` 的 `wire` 功能。使用仓库提供的节点适配器时，宿主启用 `bridge` 的 `routing` 功能，装配具名服务池。每个池只向授权插件开放一个服务契约和一组方法。发现与调用不需要数据库、任务目录或固定的注册中心。

## 从插件里选一个实例

以下调用插件按运行中和排队中的任务总数选择实例。`JournalService` 是产品自己的异步 `wire` 服务。`pool` 是宿主预先配置的静态别名。

```rust
use plugin_sdk::prelude::*;
use plugin_sdk::routing::{DiscoveryService, Snapshot};

async fn echo(ctx: &Ctx<'_, Call>, pool: &'static str, text: String) -> Result<String> {
    let view = ctx.instances(pool).await?;
    let selected = view.accepting()
        .min_by_key(|item| item.running.saturating_add(item.queued))
        .ok_or("没有就绪的实例")?;
    ctx.at::<JournalService>(pool, &selected.instance)?.echo(text).await
}
```

`min_by_key` 是这个调用插件自己的选择。插件还可以轮询、查询产品保存的对象归属、调用单独的策略插件，或拒绝无法满足条件的请求。底座不会替调用方选第一个实例。

| 调用 | 结果与范围 |
| --- | --- |
| `ctx.instances(pool).await?` | 本次调用获准访问的候选快照。实例 ID 不含网络地址。空列表表示当前没有观察到可用端点 |
| `view.accepting()` | 过滤正在排空的实例。`running`、`queued` 和 `available` 是采样值，不预留执行名额 |
| `ctx.watch_instances(pool, view).await?` | 等到成员、排空或采样覆盖变化，或在游标落后、来源改变时直接补齐全量。调用超时或取消会结束等待 |
| `ctx.at::<S>(pool, &id)?` | 取得只面向该实例的类型化客户端。调用方直接调用 `S` 的方法。失联、撤权或排空不会改投其他实例 |

### 等待实例上线

```rust
async fn wait_ready(ctx: &Ctx<'_, Call>, pool: &'static str) -> Result<Snapshot> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut view = ctx.instances(pool).await?;
        while view.accepting().next().is_none() {
            view = ctx.watch_instances(pool, view).await?;
        }
        Ok(view)
    }).await?
}
```

上例使用 Tokio 的单调时钟，最多在本机等五秒。调用方传来的时限和取消信号继续生效。使用其他异步运行时时可以选择相应的本地计时器。`ctx.with_timeout` 适用于需要把更短时限传给下游的场景。[跨节点截止时间](#跨节点截止时间)说明了接收方如何限制预算。

从零扩容时，可能先观察到已获准的端点正在连接，随后才收到部分实例。每次检查自己的就绪条件，再用刚收到的视图继续等待。`view.complete()` 检查本次获准采样的覆盖情况，即使候选为空也能区分已确认的空池和部分结果。状态来自 Profile 已批准的导入和实际探测。清单中未经授权的节点不进入计数。任何一份快照都无法证明全局不存在某个实例。

例如，原有甲、乙两个实例。采样时甲已应答，乙暂时没响应。发布时对每个端点复核授权，会出现三种情况。

| 复核乙时的情况 | 本次候选 | `unconfirmed` | 调用方能知道什么 |
| --- | --- | --- | --- |
| 原授权还有效，探测失败、超时或预算不足 | 甲 | 1 | 乙状态未知。已有位置可以作为线索，发送时仍须验证 |
| 乙的授权已撤销，没有接替者 | 甲 | 0 | 可移除乙的旧位置，原绑定不能改投甲 |
| 同名节点已换连接或导出已换租约 | 甲 | 1 | 新授权还没得到确认。旧连接上的成功答复也不能证明新授权可用 |

快照的 `observation.coverage` 分别列出连接未就绪、探测未应答和本轮未完成的端点数。诊断中的探测失败和延后累计反映实际工作，即使随后撤销授权也会计数。各端点的复核时间可能不同，调用与下一次读取仍可能遇到变化。

`revision` 与 `observation` 中的不透明来源共同构成游标，范围是本机、服务池和代理激活。重复观察相同的成员、排空状态和采样覆盖不会增加修订号。新入口、不同池或落后的游标在第一次读取后收到带 `resynced` 标记的最新全量快照，其中保留本轮采样的覆盖状态。即使成员离开又恢复成原来的集合，也能识别已经观察到的中间修订。缺少来源信息的旧格式视图保持按成员比较的等待方式。负载变化可以通过 `instances` 重新读取。比较多台机器的视图应使用实例 ID。应用需要每条事件时应单独记录事件日志。

插件可从上层取得原实例 ID，直接使用 `ctx.at::<S>`。刚扩出的入口即使本地缓存为空，也能在获准对端中定位目标。实例 ID 是不透明定位符，复制或反序列化它不会授予权限。连接重建时同一个服务激活保留 ID。提供者替换、网关重新激活或进程重启后，旧 ID 不能指向后继实例。一个 ID 对应一个服务池的提供端激活。进程内执行线程和调度副本由原有调度器管理。

插件和存储实现应原样保存整个 `InstanceId`，不要截断、按固定长度解析或从中提取节点地址。Bridge 的新格式保留 128 位随机激活值，附加随激活变化的节点提示，当前共 52 个 ASCII 字符。已有的 32 个十六进制字符组成的 ID 仍能使用。使用定长字段的上层应用在启用新提供端前应改用可变长度字段。提示可以由知道节点名的调用方计算，不承担认证或保密职责。

## 宿主如何装配

声明消费者的依赖。只负责选择的插件可以只声明发现服务。发起调用的插件需要两个同名依赖，二者必须指向同一次安装的同名服务和发现代理。具名地址不匹配、局部遮蔽或两个不同的提供者都会使定向客户端创建失败。

```rust
let manifest = Manifest::new("entry")
    .inject_named::<DiscoveryService>("work", 0)
    .inject_named::<JournalService>("work", 0);
// 继续为 entry 声明自己的输出并通过 host::register 注册。
```

部署时建立服务池。下列装配沿用宿主已有的 `NodeBuilder`。调用宿主、提供宿主分别把 `outbound`、`inbound` 和业务插件纳入自己的 `Target`。

```rust
use bridge::routing::Pool;

let pool = Pool::<JournalService>::new("work", "tenant-a", &["echo"])?;
front.routing_capacity(64)?;
backend.routing_capacity(64)?;
pool.consume(&mut front, "outbound", &["entry"], &[])?;
let drain = pool.provide(&mut backend, "inbound", &[])?;
```

| 部署方式 | 宿主操作 |
| --- | --- |
| 单进程 | 注册普通 `JournalService`，再调用 `pool.local(&mut builder, "outbound", &["entry"])?`。无需成员源和监听端口 |
| 远端 | 按上例分别装配消费和提供端。已知的固定对端可在最后一个参数中声明，动态对端使用空列表和 `routing_capacity` |
| 本机与远端并存 | 在同一宿主注册本地实现，使用 `pool.consume_with_local`。同一快照中可出现两种实例，插件自行取舍 |
| 多个具名实现 | 用 `pool.named_service("fast")?` 固定实现名，并通过 `pool.provider_selection("inbound")` 绑定实际依赖。代理别名和同机被代理的服务地址要分开 |

一个宿主也可以同时导出计数服务和消费格式化服务。普通插件无需知道自己处于哪个业务角色。

### 替换适配器

例如，适配器可以在同一次激活中注册具名的 `DiscoveryService` 和 `RenderService`。前者实现快照与等待，后者通过 `ctx.call_attachment::<InstanceId>()` 读取本次调用的目标，复核实例状态后执行。插件仍通过 `ctx.at::<RenderService>` 发起调用。宿主不需要链接 `bridge`，也可以接入自己的成员源。

自定义适配器属于受信宿主的一部分。底座检查两个依赖是否配对。适配器负责鉴别调用者和对端、校验授权与实例代次、执行撤销，并在调用结束后释放资源。

## Bridge 如何发现节点和服务实例

节点发现和业务实例发现分两步完成。

1. Bridge 先读取完整节点清单。固定清单由 Profile 指定。Kubernetes 环境中，Bridge 定期读取 EndpointSlice，按 Pod 就绪状态更新地址和端口。节点发现与 Bridge 同时启动和停止。
2. 本机按独立的信任配置审查候选节点，连接经过认证的对端，并按作用域、导入导出池、服务及方法检查真实提供者。业务插件通过 `ctx.instances`、`ctx.watch_instances` 获取自己能用的实例，选择后用 `ctx.at` 调用。只有 Pod 地址时还没有可调用的业务实例。

### 需要接入其他发现系统时如何扩展

只有接入其他系统时才需要扩展。旧版 Profile 可继续通过 `bridge.source` 指定本地根插件。下面是一个只依赖 SDK 的固定清单插件。把 `next` 换成外部查询就能接入动态来源。宿主将 `settings` 加入本机 `Target`，也可以先启动空池，稍后再激活它。

```rust
use plugin_sdk::{host, prelude::*};
use plugin_sdk::routing::{NodeRecord, NodeSnapshot, NodeSource, NodeSourceService};

struct Settings;

impl NodeSource for Settings {
    async fn next(&self, _ctx: &Ctx<'_, Call>, after: u64)
        -> Result<Option<NodeSnapshot>>
    {
        if after != 0 {
            return Ok(None);
        }
        let mut peer = NodeRecord::new("render-1", "uid-72");
        peer.address = Some("10.1.2.3:8443".into());
        Ok(Some(NodeSnapshot { revision: 1, nodes: vec![peer] }))
    }
}

fn register(builder: &mut host::KernelBuilder) -> Result<()> {
    host::register(
        builder,
        Manifest::new("settings").provide_named::<NodeSourceService>("cluster", 0),
        |ctx| ctx.provide_named::<NodeSourceService>("cluster", Settings),
    )?;
    Ok(())
}
```

| 输入或返回值 | 发现插件的责任 |
| --- | --- |
| `after == 0` | 重新列取完整视图，首次成功修订必须大于零。空清单也要用 `Some` 明确提交 |
| `after > 0` | 在本次调用超时前返回新全量视图或心跳。修订号属于本次插件激活，允许跳号。平台的游标可以保留在插件内部 |
| `Ok(None)` | 已核实上一个视图仍有效。首次列取和错误恢复期间不能用它代替全量清单 |
| `Err`、超时或无效视图 | 订阅方撤回成员并再次请求全量清单。恢复时接受更高修订，或同一修订且记录相同的清单，允许改变排列顺序 |
| `NodeRecord` | 自己排除本机。节点 ID 唯一，重建后使用新的 `incarnation`，例如 Pod UID。地址只是连接提示，`draining` 可阻止新调用 |

例如某个 Service 横跨三个 EndpointSlice，插件先合并全部分片，再按就绪状态、命名端口和工作负载身份生成快照。若采用 watch 并遇到过期的游标，要重新列取全部分片。不要把 Kubernetes 的 `resourceVersion` 当作可做整数比较的本地修订号。另一种实现可以定期列取，内容无变化时给出心跳。两者对外提供同一契约。

### 装配信任边界和传输

每份参与跨节点通信的底座都可以安装发现插件，读取自己需要的节点清单。选择来源的宿主代码只执行一次。下面的例子假定 `trusted` 是部署方独立提供的受信身份映射，其中含预期的地址、TLS 服务名和 DER 叶证书。发现源没有权力发放这些授权。

```rust
use bridge::routing::{Member, Network};

let network = Network::new(&node, tls, None)?;
let subscription = network.follow("cluster", &["settings", "endpoints"], move |row| {
    let Some(peer) = trusted.get(&row.id) else { return Ok(None) };
    if row.address.as_deref() != Some(peer.address.as_str()) {
        return Err("unexpected address".into());
    }
    Ok(Some(Member::new(&row.id, "services", &row.incarnation)
        .import("work")
        .dial_tls(&peer.address, &peer.server_name, peer.leaf_der.clone())))
})?;
// 保留 subscription 直至这组成员不再需要。
```

`follow` 的第二个参数是允许提供该具名服务的本地主组件列表。目标计划一次选择一个提供者。普通插件可通过服务依赖组合多个上游，再统一输出一份清单。父作用域、远程装配的组件和未授权的同名提供者均不能接管订阅。审查函数同步执行，应该只读本机已有配置。返回 `None` 排除本条，返回错误拒绝整份清单。审查不得修改 ID、代次或取消排空。审查在应用完整快照时运行。仅更换外部信任配置时应触发重新列取或停止原订阅后按新策略重新装配，不能把普通心跳当作授权刷新。池必须提前声明。容量限制在过滤前生效。

提供端可用 `Network::new(&node, tls, Some(listener))?`，在本机审查后构造 `Member::new(&row.id, "frontend", &row.incarnation).export("work").accept_tls(leaf_der)`。每对节点只需一端主动连接。纯消费端可选择 `dial_tls_on_demand`，在最后一个使用者退出后按本地配置的空闲时限断开。接入其他认证流时可以改用 `node.follow_members("cluster", &["settings"], approve)?`，由传输实现鉴别和维护每一条流。

### 热替换、撤销和排空

- `subscription.state()` 或 `subscription.watch()` 可观察 `Waiting`、`Rejected`、`Applied`。`revision` 属于来源，`applied` 是独立递增的本机成员修订。清单应用成功后仍需等待连接、契约和实例探测就绪。
- 例如旧插件停在修订 17，更换来源时关闭旧绑定的新准入，撤回其成员并对新插件从零列取。新插件可从修订 1 开始。旧调用迟到的修订 99 不再有效。卸载后重新装入同名插件也会重新检查实际绑定。
- `next` 的调用上限取自 `node.limits().timeout`。应为列取、网络波动和等待变化预留时间。发现插件要能处理取消。丢弃订阅会立刻关闭准入，`subscription.close().await?` 还会等待清理。停用自动订阅前不允许其他写入者更新该表。
- 如果部署已经在外部维护成员，也可在未订阅时手动提交已授权的完整快照，使用 `network.apply(revision, members).await?` 或 `node.set_routing_members(revision, members).await?`。切换为插件管理前要先清空动态表。未完成的撤销只允许以相同内容和修订继续，或由更高修订覆盖。
- 发现插件可借助 ctx 事件总线提醒 Bridge 读取节点清单。首次接入和恢复应重新读取全量。业务插件等待的是本机可用的服务实例。同一节点上的插件可单独卸载或排空，节点清单保持不变。
- `watch_instances` 先订阅本机变化信号，再读取获准的视图。成员导入、连接、服务通告或排空状态发生变化时，相关池重新核对可见实例。其他调用方列取时发现的变化同样能唤醒等待。通知只触发读取，不能授予调用权限。只改变负载不会结束等待。
- 同一个代理上的等待者共用已完成的采样。复用缓存沿用原采样时间，不延长 50 毫秒的有效期。首位等待者加入或收到通知时，若命中缓存，最迟在该样本到期时安排复查。每次等待只在存续期间保留按需连接，取消或结束后释放，其他调用方的等待继续有效。
- 对端可能停止回包，却没有产生节点或连接事件。每轮完成后仍会安排复查。已连接的端点有未确认项时，约 100 毫秒后复查。只有待连接项时沿用常规间隔，连接就绪或断开会主动唤醒等待。常规间隔取本次等待初始剩余时限的三分之一，限制在 100 至 1000 毫秒内，再应用消费池的 `watch_interval_ms` 上限。没有活动等待时，不为此运行后台探测。
- **复查间隔不等于故障发现耗时。** 从停止回包到看到未确认状态，还要算上探测、排队和调度时间。若现场更重视尽快发现静默故障，可在消费池配置 `"watch_interval_ms": 100`，代价是静默期间更多探测。所有复查均服从调用原有的截止时间。超时后应按业务需要重新读取。
- `Member.draining` 控制本机对该成员的新调用。`Drain::begin()` 在提供端关闭新准入，已获准的调用仍遵循原调度与取消规则。若要保留旧会话，应先由应用停止分配新会话，再决定关闭准入的时间。对已接入强绑定的服务，宿主可在审查成员时调用 `Member::retain_bound_calls_during_drain()`，让排空清单继续放行存量绑定至目标端复核。新绑定、普通定向调用和已撤回成员仍无法通过。`Drain::begin()` 始终在提供端关闭新准入。

### 大服务池中的探测与定位

每个路由代理激活同时最多发出 32 个只读探测。这个额度由实例列表、旧格式 ID 的查找和新格式 ID 的单点查找共用。一次普通采样共用 500 毫秒的探测窗口，冷查一个指定实例 ID 共用 2 秒。两者都受更短的调用时限约束。这两个窗口只限制发起和等待探测的时间。等待前一位采样者、按需连接、结果复核和执行器调度也会影响端到端耗时。按需握手另有同长的等待预算，从加入这轮查询时开始计时，并发观察者不会各自从获得采样锁时重新起算。

超过 32 个对端时，8 个位置轮流给一组对端保留至本轮结束。其余 24 个位置通常按剩余时间和队列长度分配较短的探测时间。下一轮优先处理还没探测的对端。没有积压且上次仅确认了一个对端时，若其授权未变且未轮到这 8 个位置，另用一个位置让它从本轮开始接受完整时长的复核。旧应答不计入本轮结果。成员稳定、轮次持续完成且有足够空闲额度时，每个对端都能轮到较长的窗口。不能合并几次的候选当作当前在线名单。

- 新入口首次遇到带提示的实例 ID 时，Bridge 在本机遍历当前获准的对端名。只唤醒和探测唯一匹配的对端。无匹配、歧义或提示格式损坏时不会广播。对端必须经认证、已导出相应服务，且对只读探测返回的完整 ID 与请求一致。旧格式 ID 在缓存未命中时仍可通过全池探测定位。首次匹配的本机计算量随池大小线性增长。
- 同一获准对端的并发冷查可以合并。不同对端各自等待，池列表与旧格式 ID 继续共用整池扫描。只要有空余探测名额，一个对端长时间无应答就不会占住整个池的查询锁。名额耗尽仍可能等待，超过本轮预算且未发出的探测计入延后数。
- 单点探测只更新该对端的定位。较早开始的列表结束时，若它没有采到并发确认的新连接，会保留该连接上仍有效的定位。单点结果不代替整池列表，保留定位也不增加列表的确认数。公开调用仍需按当前权限复核。
- 已知实例定向调用会复核连接代次、导出授权和排空状态。一次负载采样超时不会抹去仍受相同授权的定位记录。撤权、换连接或换授权后，旧记录不能用于发送业务请求。
- 相同授权下，列表样本至多复用 50 毫秒。查找缺失 ID 时，还要求授权集合非空且每份授权都已确认一个不同的实例。若一次冷查结果不完整，只有在该次查询完成前就已加入、授权完全一致且仍未找到目标的冷查可以共享此次失败。后续新请求会重新探测。Bridge 不按外来 ID 记录失败。
- 宿主可用 `node.routing_stats()` 查看累计的 `probes`、`failed_probes`、`deferred_probes`、`joined_searches`、`locator_hits` 和 `locator_misses`。排查时取两个时刻的差值，区分已发出但失败的探测、因时间不足而推迟的探测以及共享了未完成定位结果的等待者。应用无需依赖这些指标来选路。

远端只接收通过契约协商的 `bridge.routing@2` 调用。发送前复核调用方、命名空间、服务、对端、连接代次和导出授权。接收端复核目标 ID、允许方法和排空状态，通过本地声明的依赖执行。普通导出不能绕过受管地址的限制。业务参数、S3 信封和用户身份字段无需添加底座路由信息。

## 多租户和有状态任务

鉴权后的入口把租户映射到受信的组件与服务池。不能把用户填写的池名或实例 ID 当作授权依据。不同租户可以使用同一个逻辑任务键。提供者有多个租户时，业务数据的存储和访问控制仍由应用负责。

例如，一个多租户应用可以提供两条调用路径。直接调用只发现并选择业务实例。需要按任务键续接时，产品额外部署一个普通索引插件，以租户隔离的首次写入决定归属。每个入口都使用相同的 `ctx` 接口查询它，再向目标实例发送类型化调用。两个入口同时为同一键给出不同建议时，应用使用索引插件返回的同一个结果。遇到同一插件实例内的并发请求，示例入口按服务池合并尚未完成的发现，只共享这一轮的候选视图。首个等待者若被取消，其他调用者可以用自己的 `ctx` 继续发现。已完成的视图不会复用于下一轮。每条业务调用仍由请求自己的上下文授权和执行。替换选路插件不需要重建连接。该示例的索引和执行记录驻留在各自进程内，进程丢失后无持久恢复承诺。

| 场景 | 机制和上层责任 |
| --- | --- |
| 成员变化或探测超时 | 快照反映可见范围。应用决定是否等待、降级或拒绝 |
| 目标离线或已排空 | 调用明确失败。上层可按业务安全条件安排迁移或恢复 |
| 已经提交给传输层但无法确认结果 | 返回 `OutcomeUnknown`。底座不重发。应用凭操作 ID 对账和去重 |
| 需要跨故障保存执行权、历史或副作用 | 由应用选择协调方式、恢复点和持久化介质，并在写入点验证权限。仅靠实例发现无法保证恰好执行一次 |

一次定向调用在本地排队期间就过期，可以明确返回调度错误。已进入定向路由后，超时或取消可能抢在应答之前返回。此时调用方应按结果未知处理。绑定申请和关闭也可能已提交却没有收到回执。用同一隔离域和同一键查询归属，查询失败时继续保持未知，避免另选实例重复执行。业务写入另需按业务操作 ID 对账。外部计时器丢弃 future 同样无法证明目标端没有执行。

### 在插件里区分失败原因

普通调用继续使用 `.await?`。需要按原因处理时，在同一次调用的 `.await` 之前加 `.classified()`。常驻和动态库 Rust 插件都可使用以下写法。每次调用持有自己的结果，并发复用客户端也不需要读取共享的“上次错误”。

```rust
use plugin_sdk::prelude::*;
use plugin_sdk::routing::{Classified, Snapshot};

async fn list(ctx: &Ctx<'_, Call>, pool: &'static str) -> Classified<Snapshot> {
    ctx.instances(pool).classified().await
}
```

`Err(failure)` 的 `failure.kind` 供程序判断，`failure.message` 用于诊断。`FailureKind` 允许将来扩展，匹配时保留兜底分支。同样可以分类的调用还包括 `ctx.watch_instances`、亲和对象的 `state`、`lookup`、`bind_if_absent`、`prepare_handoff`、`commit_handoff`、`release`，以及通过 `ctx.at` 或 `bound` 获得的客户端异步方法。创建客户端、检查身份和参数等同步步骤仍用原有的 `Result`。

`failure.termination()` 描述等待因何结束，例如 `DeadlineExceeded`、`Cancelled` 或 `Rejected`。`failure.execution()` 给出这次失败的执行证据。只有经过验证且在准入或排队阶段明确确认未执行的回执给出 `ConfirmedNotStarted`。其他失败返回 `Unknown`。旧传输只报告 `OutcomeUnknown` 时，精确结束原因可能没有保留，此时返回 `Unspecified`。按这两个结果分别决定如何反馈和对账。

常驻客户端可以在创建时核对本机配对的依赖。镜像客户端构造阶段检查名称和显式身份条件，宿主在实际调用时核对配对的依赖。两者都在调用方法时重新验证目标、授权和绑定，客户端构造成功不承诺业务准入。

| `FailureKind` | 当前尝试提供的信息 |
| --- | --- |
| `Route(reason)` | 无权限、契约不支持、找不到可用路由或目标正在排空 |
| `Affinity(reason)` | 身份或归属校验失败、目录不可用、绑定过期或已关闭 |
| `Busy`、`QueueFull`、`DeadlineExceeded`、`Cancelled` | 调度或等待状态。不能据此推断另一笔业务操作是否执行 |
| `NotStarted` | 对端在本次应答中明确报告尚未开始 |
| `OutcomeUnknown` | 可能已执行。申请和关闭按原键查证，业务写入按业务操作 ID 查证 |
| `Other` | 没有更具体的可靠分类。普通文本即便与系统错误完全相同，也不能证明是否执行 |

分类操作既不重试，也不改投其他实例。动态库在提交前被取消和提交写入后丢失回执有不同含义。后者按结果未知处理。普通 `.await` 保留原有错误类型，动态库仍可收到字符串，常驻 Rust 仍可通过 `downcast_ref` 检查底层错误。插件若自行把结果转成字符串，下一跳不能从文字恢复类别。线上的 `request_id` 只关联本次请求、应答和取消，当前 SDK 从进程内计数器生成它。跨入口重试或持久对账需要业务自己生成并传递稳定的操作 ID。

断链和撤下服务有先后顺序。连接刚断时，已经发出的写入仍可能没有回执。目录依赖已撤销时，若入口或执行端尚未发出目录请求，在解析该依赖时就返回 `AffinityError::Unavailable`。这条拒绝只描述当前尝试，不代表先前未知的写入未执行。受管方法不会仅凭调用方出示的旧绑定放行。已获准的普通调用依然可以独立运行。

## 调用身份和强绑定

业务插件通过 `ctx` 声明依赖和调用意图。先选实例时用 `instances` 和 `at`，需要延续既定归属时用 `affinity`。两种路径都返回同一个服务契约生成的客户端。宿主负责 Profile、节点、连接、发现订阅和排空，同一份业务插件在本地与跨进程用例中使用相同的调用代码。

身份和亲和性支持受管进程内调用，以及装了 Bridge 的不同宿主。身份注入从宿主授予认证插件的 `ServiceHandle::grant_invocation::<Principal>()` 开始。认证插件先验证外部凭证，再用 `ctx.with_principal(&grant, principal)` 派生本次请求。业务插件通过 `ctx.principal()` 读取经验证的业务主体。每次业务调用仍由相应插件做对象与操作权限检查。

`Principal` 含签发域、业务主体标识、隔离域和到期时间。签发权与入口插件的一次激活关联，同名替换后宿主重新发放。普通请求字段和可写元数据无法签发身份。默认只传一跳，普通下游服务、后台任务和事件不会自动继承。常驻插件和动态库插件共用 SDK 的转交逻辑。比如认证插件把派生请求交给编辑插件，编辑插件无需签发权，调用 `ctx.at` 或亲和操作时，由 SDK 向成对授权的路由代理转交可委托的原身份。接收端重新准入，上游的 `ctx.binding()` 不随身份转交。远端只有具名获准且认证过的对端才能参与身份传递。双方约定 `Pool::principal_issuer`，端点重新检查签发域、隔离域和有效期。由部署配置选择可以代表该签发域的对端。

使用 `Pool::affinity("documents", "directory", "issuer")` 为服务启用归属。第一个值是所有副本共享的逻辑目标，第二个是宿主装配的具名 `BindingStoreService` 依赖，第三个是受信签发域。该配置也启用请求身份。使用亲和性的调用插件声明同名的业务服务、`DiscoveryService` 和 `AffinityControlService` 依赖。服务用 `#[method(affinity)]` 标明需要绑定的异步方法。

```rust
let route = ctx.affinity::<DocumentService>("docs", document_id)?;
let binding = route.lookup().await?.ok_or("document has no binding")?;
route.bound(&binding)?.edit(patch).await?;
```

首次创建可依据 `ctx.instances` 和插件自己的选取规则调用 `route.bind_if_absent(&candidate.instance)`。以返回的绑定为准。候选实例先检查自己是否可接收新绑定，再由绑定提供者裁决。相同隔离域、带主版本的服务地址、逻辑目标与亲和键只有一个有效归属。审批、续接和取消可只查询已有绑定。绑定提供者不可用时返回错误。受保护调用由目标端读取当前记录并对照提交的键、实例及归属代次，业务插件可以用 `ctx.binding()` 定位本跳已校验的对象。旧对端只有普通 `exchange` 授权时无法接受需要身份的请求。应用数据沿原有服务通道发送，绑定目录只处理归属。

Bridge 可以直接管理绑定。多份底座应读取同一份记录，存储必须保证同一键的并发申请只有一个结果，关闭时比较完整的绑定和版本。也可以通过 `BindingStoreService` 接入已有的存储实现。确认关闭的键需保留关闭记录，用新键创建新的业务对象。撤销或替换绑定提供者时应保留记录，无法恢复的提供者应以不可用状态启动。`release` 关闭后续亲和准入。目标端对权威目录的读取是这次亲和准入的时间点。已经读到有效绑定的调用仍可排队，并按本地调度、时限、取消和权限检查执行。关闭生效后才读取归属的调用会被拒绝。失联时调用返回失败，启用[故障恢复](#带写入屏障的显式故障恢复)的应用可以随后提交证据并显式恢复。缩容先用 `Drain::stop_new_bindings()` 停止新增归属，在候选列表中标为排空，仍可继续调用已经绑定的对象，最后用 `Drain::begin()` 关闭新调用准入。

<!-- repository-only -->
[独立进程用例](../../bridge/tests/routing/affinity.rs)提供最小的宿主装配、双租户文档服务和仅供验收的内存目录。测试使用双向 TLS，覆盖并发绑定、扩缩容、旧实例 ID 重用尝试和目录中断。
<!-- /repository-only -->

```sh
cargo test --locked --manifest-path bridge/Cargo.toml --all-features --test routing affinity:: -- --nocapture
```

## 计划内交接

考虑两个入口分别收到文档请求。入口 A 已把文档交给实例 1。入口 B 扩出来后，只要读到 `Active` 就继续调用 1，无需知道 A 在哪里。发现新的实例 2 不会改变文档归属。等部署方准备移走 1，应用才决定哪些文档交给 2。任务执行器、编辑器等服务可以共用这个过程。

| 步骤 | 上层插件或部署方 | 宿主和路由适配器 |
| --- | --- | --- |
| 1. 停止新分配 | 提供端执行 `kernel retire POOL INSTANCE`，应用从自己的业务索引找出待处理的键 | 关闭此激活的新分配，目录永久封存该 ID。既有绑定仍可调用 |
| 2. 冻结一个键 | 受权入口调用 `route.prepare_handoff(&old)` | 向原实例发送请求。比较完整绑定后把 `Active` 改为 `Draining`，阻止同一绑定的新调用。等早先调用退出后才写 `Ready` |
| 3. 准备业务数据 | 保存进度、建立新实例可读的恢复点，并让旧代次的延迟写入在存储端失效 | 此时两边都不能通过该绑定接新请求。目录不读取或搬运业务数据 |
| 4. 选择并提交 | 可以由另一入口根据 `ctx.instances(pool)` 选择可用目标，调用 `route.commit_handoff(&old, &id)` | 目标端复核权限和本次激活。目录以 `Ready(old)` 为条件写入 `Active(new)`，代次加一。并发提交至多一个成功 |
| 5. 续接与下线 | 任一入口查证新绑定，再调用 `bound`。部署方复查退役余量及其他插件工作 | 旧绑定不能再用于执行、提交或关闭新代次。宿主不会自动停进程 |

单独迁移一个键可以跳过步骤 1。以下片段中，`documents` 是业务插件自己的存储接口，`destination` 是插件已选好的实例 ID。业务写入与代次检查必须在同一存储事务内完成。

~~~rust
let route = ctx.affinity::<DocumentService>("docs", document_id)?;
let old = route.lookup().await?.ok_or("document has no owner")?;
route.prepare_handoff(&old).await?;
documents.checkpoint_and_fence(&old).await?;
let current = route.commit_handoff(&old, &destination).await?;
route.bound(&current)?.edit(patch).await?;
~~~

不要在该键自己的绑定调用中等待它排空。由拥有调用权限的独立入口发起交接。等待范围包括在权威查询返回前已登记的请求、排队中的绑定调用和动态库方法本身。原调用方放弃等待后，仍在执行的方法继续占用这个位置。已发给别的系统的写入、插件另起的后台任务或自行派生的子工作需要应用自己约束。

### 出错后的处理

准备或提交回执丢失时，先按相同的身份范围和键查 `route.state().await?`。如果丢失的是退役回执，须在原提供端对**同一个激活 ID** 重跑 `kernel retire POOL INSTANCE`。单个键的状态无法说明整个实例是否已封存。权威读只能说明读取时的状态，仍在传输的请求可能随后提交。

| 读到的状态 | 如何处理 |
| --- | --- |
| `Vacant` | 还没有绑定。只在业务确实允许新建时申请 |
| `Active(b)` | 按目录返回的完整绑定续接。若代次已前进，丢弃原代次操作。不能从归属推断先前业务写入是否成功 |
| `Draining(old)` | 可对同一绑定再次发起准备。原激活无法证明自己已排空时，保持阻断。重启、探测超时和发现同名实例都不能充当证明 |
| `Ready(old)` | 可以在原进程已退出后完成交接。先核对业务恢复点。允许选择尚未退役且仍接收分配的原激活，恢复时也会取得新代次 |
| `Closed` | 不可再用这个键。`release` 只能关闭匹配的活动绑定。它不会等待已获准的调用退出，也不能替代交接 |

`lookup` 和 `bind_if_absent` 对两种过渡状态均返回 `InTransition`。`Stale` 表示条件与当前记录不一致，`Retired` 表示目录已封存目标，`Exhausted` 表示无法再增加代次，`Unavailable` 表示当前无法确认。未拿到有效回执的写请求按 `OutcomeUnknown` 处理。禁止通过缩短超时、重用已关闭的键或把目录读失败解释成空记录来接管。

业务请求超时后，调用方还要单独对账。以文档编辑为例，入口先保存操作 ID。业务服务把编辑结果和回执写入同一个事务，并按租户、服务、逻辑目标、文档键和操作 ID 查重。查到回执时核对调用者和完整的操作内容。相同操作返回原结果，内容或身份不符则拒绝。换实例后仍沿用原操作 ID。若暂时查不到回执，旧请求可能还在路上，只有业务存储能原子查重时才可用相同 ID 重发。内核不会自动重放写请求。

### 绑定管理与计划交接

节点清单记录底座的地址，绑定记录保存键与服务实例的对应关系。Bridge 根据 [Profile](#bridge-内置绑定管理) 装配绑定接口。内置绑定存储支持计划交接。需要在故障后强制接管时，选用能够验证业务恢复证据的存储实现。

交接默认关闭。嵌入式装配在 `Pool::affinity(...)` 后选择 `allow_handoff()?`。Profile 在受权的调用池及提供池分别设置 `"handoff": true`，仅能给已启用身份与绑定的池使用。调用池中获准的插件都能发起交接，应把调用权限限制到需要的插件，应用另做业务鉴权。独立目录的 `serve.clients` 只给执行交接的提供方身份添加 `"handoff": true`。入口侧通过路由发送交接请求，不需要目录的交接权限。挂载式目录使用 `local`。同一目录插件须实现 `BindingStoreService` 和 `BindingHandoffService`。 动态库在入口的 `#[plugin(provide(...))]` 中显式声明受选的目录或节点源契约，使构建产物保留对应的服务描述。

目录的 `lookup`、`claim`、`close`、`advance` 和 `seal` 要共享一致的原子边界。`seal` 先永久封存完整激活 ID，再按同一快照返回仍归它的 `active`、`draining`、`ready` 数量。首次分配与接管都必须检查封存记录，覆盖封存前发出、封存后才到达的写入。目录在事务内读取当前状态，使用 `BindingState::advance(&expected, &step, destination_sealed)` 判断能否变更并持久化结果。原激活负责 `Freeze` 和 `Quiesce`，目标负责 `Activate`。不得向普通业务插件开放这些目录接口。目录信任得到此授权的宿主，部署方须防止把它授予无关节点。

退役余量按激活汇总，包含仍在等待提交的 `Ready`。`bound_calls` 是随后采样的本机调用数量，含正在核验的请求。两者不构成全宿主的原子快照，也不含业务键清单、普通调用或外部任务。封存失败时本机不会重新开放。对同一激活重跑退役命令查证。目录故障恢复需要保留绑定、关闭记录及封存记录。这里只约定一致性语义，存储引擎由插件决定。

当封存回执中的三个余量全部为零时，提供端先永久关闭该激活的绑定核验入口，再统计在途调用。已经登记的请求仍在计数中。后到的旧绑定会在查询目录前被拒绝。即使再次收到先前的非空回执，入口也不会重开。四项全为零后，这个激活的绑定工作才算结束。嵌入式宿主调用 `drain.retire(&id)?` 后，向同一权威目录请求封存，核对返回的完整实例 ID，再调用 `drain.confirm_retirement(&report)?` 获取在途数。单独停止本机新分配无法提供这个保证。

### 正式宿主的计划下线

在提供池启用 `"handoff": true` 后，`kernel remove`、会替换选中镜像的 `kernel load` 以及管理端的 `kernel stop` 和控制台的 `stop` 会检查当前导出激活。先用 `kernel retire POOL INSTANCE` 封存新分配，再由业务插件关闭或交接现有归属。宿主只在该激活的封存余量与本机绑定调用都清零后放行相应变更。依赖变更若会间接重启仍受保护的导出，也通过同一份装配计划检查。

`kernel status` 的 `bridge.planned_retirements` 列出实例 ID、最近一次确认的封存回执、本机在途数量和阻塞原因。原因是 `retirement_required`、`seal_unconfirmed`、`bindings_remain` 或 `bound_calls_remain` 时，变更会被拒绝。新加载的激活要独立退役。宿主使用内核正常清理路径回收受管任务和镜像。部署方应在发送终止信号之前完成计划下线，信号、崩溃和强制退出仍按故障处理。

每个导出激活只服务一个授权命名空间。一个进程或业务镜像可以承载多个池，各池的激活分别登记在途调用。授权、目录和业务恢复规则随各池的 Profile 装配。

### 版本与启用顺序

先升级目录并保留记录，再升级提供端和入口。普通查询、调用与首次分配使用 `bridge.routing@2.0`。交接还要求当前直连授权声明 `2.1` 和对应方法。旧入口无法理解过渡状态，应等待或返回失败。新旧版本只能各自装载匹配自身 SDK 的动态库。升级 SDK 后重新构建、检查并批准镜像，检查对 `BindingState` 和 `AffinityError` 的穷举匹配。启用交接之前先验证各方权限和目录的恢复能力，保留过渡记录期间不能回退到不认识这些状态的目录实现。

### 带写入屏障的显式故障恢复

应用能验证恢复点和旧写入屏障时，可以从该键的 `Active(old)` 或 `Draining(old)` 显式转移到另一个可接收的激活。`Ready(old)` 继续用计划内的 `commit_handoff`。

~~~rust
let route = ctx.affinity::<JournalService>("journal", &key)?;
let current = route.recover(&old, &destination, &evidence_ref).classified().await?;
~~~

1. 应用在实际写入点持久化对旧代次的限制。恢复点必须覆盖截至该屏障的已接受写入，并已供指定目标读取。`evidence_ref` 是长度上限为 512 字节的申请凭据引用。授权目录应核对完整旧归属及后继代次，并确认本次指定目标处于证据授权范围内。
2. Bridge 校验池、租户、服务和部署身份，把请求送到选定的完整激活。目标核对它仍是当前已就绪且接收新分配的激活，并通过同一份目录提交请求。调用中断或目标在核对之后故障时，调用方按回执和权威状态查证。
3. 同一个目录插件通过 `BindingRecoveryService` 提供操作。它从受信的持久状态验证配置的权威标识和连续性。可用不回退的持久状态或独立保留的单调水位。身份名称和正常连通本身不能证明历史延续。发现空目录、旧备份、决议不明或见证不可用时，拒绝恢复，保留现有状态。
4. 插件在与查询、首次分配、关闭、交接和封存相同的原子边界里比较完整旧归属、当前目标封存记录和验证过的证据。`BindingState::recover(&request, destination_sealed)` 只计算允许的后继，插件在通过上述核验后用它提交 `Active(successor)`。准备好的旧调用可能还在运行，写入屏障应在其真正产生副作用时拒绝旧代次。调用方收到 `OutcomeUnknown` 后先查 `route.state()`。链接超时、探测失败或目录返回空记录均不触发自动恢复。

在授权的消费与提供池中同时配置 `"handoff": true` 和 `"recovery": "authority-id"`。同一个权威标识来自部署配置和目录的持久状态。独立目录只对可执行恢复的提供端同时配置 `directory.clients` 的 `"handoff": true` 和 `"recovery": true`。`connect` 仅在本机有启用恢复的提供池时导入目录恢复契约。挂载式 `local` 在同一批准的目录插件绑定该服务。嵌入式宿主使用 `Pool::allow_handoff()?.allow_recovery(authority)?`。恢复调用单独协商 `bridge.routing@2.2`。普通调用继续使用 `2.0`，计划交接继续使用 `2.1`。

## 用标准宿主按 Profile 启动

默认构建的 `plugin-host` 提供 `kernel` 命令。每份 `kernel serve` 进程只启动一份内核。普通数组配置沿用本机路径。对象配置中的 `plugins` 使用相同的插件行，`bridge` 选择跨进程装配，`execution` 可独立启用受管阻塞任务。只需要本机宿主时可用 `cargo run --locked -p plugin-host --no-default-features --bin kernel -- prepare` 构建，遇到含 `bridge` 的配置会报错。

### 在 Bridge 中配置节点发现

在 Profile 的 `bridge.discovery` 中选择 `static` 或 `kubernetes`。两种方式都无需另外构建、安装或加载动态库。旧配置的 `bridge.source` 与 `bridge.discovery` 互斥。

以下两份 Profile 使用固定清单。第一份底座装入 `reader`，第二份装入 `site-provider`。`reader` 以 `inject_named(SiteLabelService, "labels")` 声明依赖。修改固定清单后，重新导入 Profile 并重启相应的宿主。需要自动跟踪就绪状态时可使用 Kubernetes。

<!-- repository-only -->
示例见[查询插件](../../verification/distributed-profile/fixtures/reader.rs)和[标签插件](../../sdk/interop/tests/site_provider.rs)。另有[单机测试](../../verification/distributed-profile/standard.py)用独立的注册进程模拟租约到期。
<!-- /repository-only -->

~~~json
{
  "plugins": [
    {"id":"reader","name":"reader"}
  ],
  "bridge": {
    "id":"reader1","scope":"lab",
    "discovery":{"kind":"static","nodes":[{"id":"worker1","incarnation":"w1","address":"127.0.0.1:7701"}]},
    "timeout_ms":5000,
    "tls":{"ca":"ca.der","certificate":"self.der","key":"self.key.der"},
    "peer_group":{"pins":"pins","capacity":16,"server_suffix":"test","imports":["labels"]},
    "pools":[{"name":"labels","namespace":"site","service":"site.labels","methods":["lookup"],"callers":["reader"]}]
  }
}
~~~

~~~json
{
  "plugins": [
    {"id":"site-provider","name":"site-provider","config":"north"}
  ],
  "bridge": {
    "id":"worker1","scope":"lab",
    "discovery":{"kind":"static","nodes":[{"id":"reader1","incarnation":"r1"}]},
    "listen":"127.0.0.1:7701",
    "tls":{"ca":"ca.der","certificate":"self.der","key":"self.key.der"},
    "peer_group":{"pins":"pins","capacity":16,"exports":["labels"]},
    "pools":[{"name":"labels","namespace":"site","service":"site.labels","methods":["lookup"],"provider":"site-provider"}]
  }
}
~~~

每个节点使用独立的可信插件目录。先准备证书、密钥和对端公钥证书，再用 `kernel profile live --file live.json --plugins DIR` 导入配置。对每个本地制品执行 `kernel check` 和 `kernel install`，启动 `kernel serve --profile live --plugins DIR`。安装和管理命令使用相同的 `--profile` 与 `--plugins`。查询端就绪后可从另一终端执行 `kernel call site.reader read 45 --profile live --plugins DIR`。查询插件通过 `ctx.instances("labels")` 和 `ctx.at::<SiteLabelService>(...)` 调用对端，返回 `["north-45"]`。

### 在 Kubernetes 上自动跟随扩缩容

将上例 `bridge.discovery` 的值替换为以下对象。`bridge.id` 使用本 Pod 的名称，`port` 使用 Service 的端口名。每个 Pod 都要有自己的证书，`peer_group` 仍按本地授权确认对端的 Pod 名称和 UID。

~~~json
{
  "kind":"kubernetes",
  "namespace":"lab", "service":"workers", "port":"bridge",
  "family":"ipv4", "poll_ms":500, "request_timeout_ms":1000,
  "cluster":{"kind":"in-cluster"}
}
~~~

在 Profile 顶层开启共享阻塞任务池，例如 `"execution":{"blockingWorkers":2,"queueCapacity":12,"queueBytes":262144,"timeoutMs":3000}`。将 Bridge 的查询时限设得比轮询间隔和请求时限之和更长。Bridge 用受管任务读取 API，不创建私有线程。Pod 的 ServiceAccount 只需目标命名空间下 `discovery.k8s.io` 的 `endpointslices` 资源的 `list` 权限。Bridge 每轮读取挂载的令牌和 CA。集群外的测试可用 `{"kind":"explicit","server":"https://127.0.0.1:6443","server_name":"kubernetes","ca_file":"/run/kube/ca.crt","token_file":"/run/kube/token"}` 指定 API。

Bridge 按 Service 选择 EndpointSlice，只接受所选地址族和命名端口。Pod 名称标识节点，UID 区分同名 Pod 的不同运行周期。未就绪的节点退出候选，仍能服务的终止中节点进入排空。一次读取的所有分页必须具有相同的资源版本。超时、页码重复、清单不完整时不发布部分结果。Bridge 根据来源的有效期决定何时撤回路由。证书的签发、分发和轮换仍由部署环境负责。

### 从地址到可调用实例

1. Bridge 通过内部的 `NodeSourceService` 调用 `next(0)` 获取全量清单，随后按版本跟踪变化。首次读取或恢复时必须返回完整清单。新节点无需等待其他节点重新发布上线通知。
2. 本地配置决定信任。`peer_group` 的 `capacity` 限制一份清单中的节点数，范围为 1 到 4096。`pins` 目录由独立的部署方管理。示例中查询端需要 `pins/worker1.w1.der`，提供端需要 `pins/reader1.r1.der`，内容为对端 DER 叶证书。文件名两段均为 1 到 63 字节的单个小写 DNS 标签。相对路径以插件目录为基准。缺失的凭据跳过该节点，非法清单撤下整个来源视图。工作负载代号在清单刷新期间应保持稳定。重建工作负载时换代，并为新代号签发独立证书。
3. 默认由配置了 `server_suffix` 的节点发起连接，另一端用 `listen` 监听。如果每份底座都需要发起和接受连接，在组内各份 Profile 上设置 `peer_group.mesh: true`，并同时配置 `bridge.listen` 和 `bridge.peer_group.server_suffix`。每对节点按 ID 的字典序确定由谁连接，较小的一端主动连接较大的一端。例如 `a`、`b`、`c` 三个节点相互授权时，连接为 `a → b`、`a → c`、`b → c`。一条连接可双向调用，权限仍由各自的配置决定。发起连接时校验服务名 `<节点名>.<后缀>`。节点清单给出当前可连接的 `IP:端口`，应先按本地策略过滤地址。双方检查信任链、确切证书、作用域与池权限。`peer_group` 在新快照和等待期间重新检查信任目录，正常间隔一秒。长轮询期间的复核共用该请求的截止时间。复核超时会撤回旧清单并重新请求全量。单个订阅最多保留一个在途的文件读取任务，挂载本身仍需设置 I/O 超时。信任文件变更到本地撤回之间有检测和处理延迟。撤权按本地生效点判断，已准入的调用可继续完成。应将凭据以原子替换方式发布。
4. 固定成员可用 `peers` 数组替代 `peer_group`。每项写 `id`、`certificate` 和允许的 `imports` 或 `exports`。拨号端改用完整的 `server` 名称。节点地址仍取自清单。固定成员的凭据随宿主启动读取。两种成员配置互斥。
5. 每个池绑定一个异步 `wire` 服务。`callers` 列出本地可以使用这个池的插件，`provider` 指定哪个本地插件开放服务。两者至少指定一个。两者都填时，同一次查询可以看到本地和远端实例。配置了 `callers` 的池可选填 `watch_interval_ms`，取值为 100 至 1000 的整数，默认上限 1000。该参数只影响本机静默复查，不改变网络契约。宿主从本地已批准的镜像声明提取契约，核对方法、版本、签名及亲和要求。服务池名只在本地授权给声明了同名依赖的调用插件。即使 `discover` 配置允许同一命名空间，也不能绕过具名池、身份要求或内部目录。
6. 对端完成握手并公布服务后，插件通过 `ctx.instances` 查询本次调用可见的实例。节点名、连接代次、服务实例 ID 和键的绑定各有独立的生命周期。`kernel status` 中的 `bridge.source` 表示来源状态，内置方式下的 `plugin` 字段为内部组件名 `bridge.discovery`，`revision` 表示本机成员表版本，`links` 列出连接与服务，`directory` 表示绑定接口已装配，`bindings` 显示内置存储类型。实际读写能否成功以每次操作的结果为准。不要用一次就绪观察替代每次调用的准入检查。

滚动替换同名节点时，单看本机的连接就绪或目录可查，仍可能碰到另一端撤销旧连接。可以在部署侧读取两端的 `kernel status`。动态成员的 `bridge.links[节点名].incarnation` 是本机已接受的工作负载代号，`draining` 是该成员的排空标志，`epoch` 标识本机的一次连接。检查目标成员的代号与预期一致，再检查连接和所需通告。其他成员变化也会推进整表修订。排空可以保留原连接，仅重连也可以保留原节点代号。宿主可用 `node.routing_links()` 读取同一份成员表中各自对应的连接状态，不复制证书。状态采样不保证请求到达时仍可用。写入遇到 `OutcomeUnknown` 时，按业务键核对结果，避免盲目补发。

节点和业务插件可以独立上线、下线。标准宿主的 `peers` 和 `peer_group` 都从节点源获取清单。成员获准接入时可能还没有装载对应的服务插件，也可能刚刚撤下它。当前没有服务通告的节点不贡献实例。最后一个提供者退出后，`ctx.instances(pool)` 返回空候选，`ctx.watch_instances` 能观察到这个变化。调用旧实例会得到 `Unavailable`，待确认数另见 `unconfirmed`。

存在同名通告却没有兼容的主版本、调用方法或必要的身份保护能力时，不能向其发送业务请求。若全池只有不兼容的通告且没有待确认的应答，查询返回 `Unsupported`。使用 Bridge 的常驻 API 明确指定固定提供方列表时，也保留原先对缺失通告的 `Unsupported` 诊断。任何情况下都不能借节点在线绕过服务授权。

### 跨底座调用、事件和插件启停

普通服务按池开放。没有亲和要求时，只需指定服务和实例 ID，无需配置绑定存储。一个池同时配置 `callers` 和 `provider` 时，本地实例和远端实例一起出现在 `ctx.instances` 中。同一个本地服务对外开放后，其他底座看到的仍是同一个实例 ID。开始排空、结束绑定和挂起新请求时，两条路径共用同一份状态。

**连接。** 两端默认使用双向认证的 TLS。需要 WebSocket 时，在两端的 `bridge` 中选择 `"transport":"wss"`。节点清单仍使用 `IP:端口`。Bridge 核对证书后，通过 `/bridge` 升级连接，协商 `kernel.bridge.1`。这两个传输方式使用同一套节点授权和实例路由。目录连接仍使用单独的 TLS 配置。状态中的 `dial_failure` 区分能确认的网络、身份和协议问题。证书或协议错误会降低重试频率。只有断连而没有足够信息时，不能从这个字段推断证书失效。

**事件。** 在 `peers` 的每个条目或 `peer_group` 上列出允许的方向。例如一端设置 `"events":{"send":["probe/notify"]}`，另一端设置 `"events":{"receive":["probe/notify"]}`。两边的插件都需要声明一致的事件名、类型、版本和模式。Bridge 只转发获准的事件，不会把收到的同一事件发回原连接。只有事件的 Profile 可以省略服务池。`kernel status` 的 `listener_count` 表示对端公布的监听器数量。同步事件和同步服务需要网络 I/O 在等待回复时继续运行，正式宿主按同一份 Profile 选择执行器。嵌入式宿主可先 `HostStartup::read`，检查 `uses_bridge()` 后在有计时器和 I/O 的 Tokio 多线程运行时上 `start().await`。

**按需启动已安装的插件。** 只有具名 `peers` 能授予这项权限。假设第二份底座已经安装了 `site-provider`，希望第一份底座连入后才加载它。两端保留前面的服务池和发现配置，用下列对应的 `peers` 替换各自的 `peer_group`。

~~~json
[{"id":"worker1","certificate":"pins/worker1.w1.der","server":"worker1.test",
  "imports":["labels"],"start_plugins":["site-provider"]}]
~~~

~~~json
[{"id":"reader1","certificate":"pins/reader1.r1.der",
  "exports":["labels"],"allow_plugins":["site-provider"]}]
~~~

第二份底座在本机核实制品和配置，第一份底座只能选择已准许的插件 ID。节点清单本身不授予启动权。插件只能由一条具名连接管理。发现、认证、目录、需要交接保护的服务和拥有子插件的行不能交给该连接启停。断开时撤销这条连接的插件和服务。重连时按新连接重新申请，不能沿用旧 ID。

检查 `bridge.activated_plugins` 可见已经激活的插件及对应节点。`links` 中的 `plugin_catalog` 是对端开放的清单，`unavailable_plugins` 是没有获准的请求项，`waiting_plugins` 包含仍在等待依赖的插件或配套服务，`selection_rejected` 表示请求遭到拒绝。要判断是否能接收服务请求，仍需检查服务清单。最终准入前被撤销的候选不会发布。已完成准入的候选如果遇到断连，走正常撤销流程。插件初始化过程中执行的外部操作仍需插件自行清理。

### 分开设置业务时限与连接保活

长请求可以跨过多个心跳周期。需要独立设置时，在双方 Profile 的 `bridge` 对象中配置 `liveness`。例如，保留 12 秒的调用和握手预算，每 500 毫秒发一次心跳，连续 4 秒读不到一个完整帧就终止该连接。

~~~json
{
  "timeout_ms": 12000,
  "liveness": {"heartbeat_ms": 500, "idle_ms": 4000}
}
~~~

- `heartbeat_ms` 和 `idle_ms` 必须成对填写，取整数毫秒，`1 ≤ heartbeat_ms < idle_ms ≤ 86400000`。建议为网络延迟和工作负载抖动预留余量。心跳越密，空闲流量越多。静默时限过短会导致误断连。
- `idle_ms` 也限制一次完整帧写入的耗时。读到部分字节、发送心跳或完成一个本地任务都不能重新开始本帧的读取计时。正常的业务帧和心跳回复都能维持连接。断连会中断这条连接上尚未结束的调用，已提交的写入仍可能执行。
- 只设置 `liveness` 时，保留默认的 30 秒调用预算和 5 秒握手预算。只设置 `timeout_ms` 时仍按原规则，调用与握手使用该值，心跳间隔为它的四分之一，静默时限为三倍，最多一天。两者都不设置时，心跳间隔 10 秒，静默时限 35 秒。请求本身的截止时间与插件的调度设置仍然生效。
- 通过 `kernel status` 的 `bridge.timing` 核对四个实际值。连接时限对该节点的连接生效。消费池的 `watch_interval_ms` 单独控制有等待者时多久复查服务。它不发送心跳，不决定何时关闭连接。

### 跨节点截止时间

调用方在本机用单调时钟限制等待，写入连接队列前再次检查原截止时间。Bridge 收到带期限的 S3 请求时，按接收方墙钟计算绝对期限的剩余时间，扣除 Profile 的 `bridge.deadline_clock_skew_ms`，再将结果与接收方 `timeout_ms` 上限取较早者，固定为本机单调时间。配置值为 0 到 86400000 的整数毫秒。直接装配 Bridge 时可用 `NodeBuilder::deadline_clock_skew` 设置同一个量。排队、回调和下游调度可进一步缩短期限。收到时已无剩余时间，Bridge 在准入前拒绝。写入连接后碰到超时，调用方仍可能收不到目标执行的回执。

严格的跨节点预算需要部署方保证任意通信两端在相关时段内的墙钟差不超过配置值，包括校时偏差和时钟跳变。余量的代价是时钟一致时也会提前结束一部分短请求。未配置时保留零余量；在时钟偏差未知或超出配置时，只保证本机的单调等待和接收方本地上限。S3 仍使用既有绝对期限字段。混合版本部署中，只有实施该规则的接收节点会扣减余量。

例如，隔离一条静默链路后，`ctx.watch_instances` 可能先返回 `unconfirmed` 增加，此时 `links` 里仍可暂时看到 `ready`。等连接过期后，同一端点可能从视图中撤下。按新视图和原有身份继续核对即可。两次观察都不能授权把旧绑定指向另一个实例。

### Bridge 内置绑定管理

入口插件在获准的服务里验证用户，调用 `ctx.with_principal` 生成仅本次调用有效的上下文。`issuers` 中的每一项声明 `plugin`、该插件自己的 `service` 和允许的 `issuer`。双方的 `pools` 需约定相同的 `namespace`、`issuer` 和逻辑 `target`。`target` 是长期稳定的业务对象类别。每次请求的对象键由插件给出。

跨机器部署时，在需要亲和性的底座上启用 `execution`，例如在 Profile 顶层设置 `"execution":{"blockingWorkers":2,"queueCapacity":12,"queueBytes":262144,"timeoutMs":3000}`。按下面的示例配置各份底座的 `bridge`。每份底座使用自己的证书和密钥。普通服务池省略 `target`，不访问绑定存储。

~~~json
{
  "bindings": {
    "kind": "etcd",
    "endpoint": "https://10.20.0.12:2379",
    "server_name": "bindings.internal",
    "ca_file": "/etc/bridge/binding-ca.pem",
    "certificate_file": "/etc/bridge/client.pem",
    "key_file": "/etc/bridge/client.key",
    "prefix": "/product/production",
    "cluster_id": "1234567890123456789",
    "timeout_ms": 1500
  }
}
~~~

1. 准备独立的 etcd v3 服务，开启 HTTPS JSON 网关和双向 TLS。使用支持 `/v3/kv/txn` 的端点，证书需满足网关自身的连接要求。不要使用 Kubernetes 控制面的 etcd。业务底座通过网络访问绑定记录，不挂载共享盘，也不加入 etcd 的成员组。业务请求由两份底座直接传输。
2. `endpoint` 使用明确的 IP 和端口。多节点部署宜使用只指向同一集群健康成员的稳定虚拟 IP。Bridge 每次请求连接这个地址，不维护备用地址列表。`server_name` 用于校验证书，省略时按 IP 校验。三份凭据均使用本机 PEM 文件的绝对路径。这组证书独立于底座之间的身份凭据。
3. 从可信端点的 `etcdctl endpoint status -w json` 中读取 `Status.header.cluster_id`，按完整的十进制数字填写字符串。避免经过浮点数转换。使用独立的 `prefix`，所有参与同一组绑定的底座必须使用相同的集群与前缀。仅在首次部署、已确认前缀全新且为空时，由管理员用部署凭据写入标记。例如将环境变量 `CID` 设为真实集群编号后执行 `etcdctl put /product/production/authority "bridge-bindings-v1:$CID"`。不要给记录设置租期。标记丢失时先核查数据完整性，禁止清空重建。
4. 只允许受信任的 Bridge 读取标记和读写该前缀下的 `keys/`、`instances/`。当前客户端仅使用双向 TLS，不发送登录令牌。若网关无法按客户端证书限制路径权限，应在受信任的接入层实施访问控制。Bridge 在每次事务中核对标记，并校验响应中的集群编号。写入同时比较绑定和涉及的实例记录版本，一起更新绑定、计数与退役状态。仅在确认比较冲突后重新读取，最多尝试 16 轮，整个操作共用 `timeout_ms` 的预算。
5. 若标记不符、存储失联或无法确认事务结果，依赖绑定的操作返回错误。插件可用 `state()` 核对结果。Bridge 不会改用内存或自行重放结果未知的写入。`kernel status` 的 `bridge.bindings` 显示存储类型。部署必须保证数据不回退，不得单独删除或恢复部分键。标记无法检测同一集群内的数据回滚。切换后端前应排空已有绑定，配置切换不会迁移数据。

单进程开发可以只配置 `"bindings":{"kind":"memory"}`，每个池同时指定本地 `provider` 和 `callers`，不配置 TLS、监听、对端和发现。重启底座后内存记录清空。单机多进程回归保留 `{"kind":"shared-file","path":"/srv/test-volume"}`，仅限固定清单和回环网络。测试夹具预先在专用目录中建立内容为 `[]` 的 `bindings` 文件，依赖目录锁、原子替换和同步落盘，快照上限 16 MiB。

内置实现支持计划交接，不能指定 `recovery`。插件负责业务数据及其恢复。与内核分开构建 Bridge 时，网络存储需要启用 `etcd` 特性。标准宿主启用 Bridge 时已包含此特性。

### 接入已有的绑定存储

原有的 `bridge.directory` 配置继续兼容，不能与 `bridge.bindings` 同时使用。采用外部实现时，必须保证同一键的读取与条件更新按同一顺序生效。所有底座使用同一份存储，业务插件继续使用 `ctx.affinity`。

| `bridge.directory` 配置 | 用途 |
| --- | --- |
| `{"kind":"local","plugin":"store"}` | 本机插件通过 `ctx.provide::<BindingStoreService>` 实现目录。各副本必须访问具备原子条件写语义的同一权威数据源 |
| `{"kind":"connect","id":"d1","server":"d1.test","address":"127.0.0.1:7702","certificate":"d1.der"}` | 入口和提供端都通过独立的双向 TLS 链路访问目录节点 |
| `{"kind":"serve","listen":"127.0.0.1:7702","plugin":"store","clients":[{"id":"reader1","certificate":"reader1.der"}]}` | 独立目录节点导出本机的存储插件。为所有允许的入口和提供端逐一配置客户端证书 |

新入口收到同一会话后，先用 `ctx.affinity::<S>(pool, key)?.lookup().await?` 查已有绑定，再用 `bound(&binding)` 调用。无需预先枚举所有实例。真实执行端再次核对身份、当前实例和绑定。只有首次申请时才由插件提议候选并调用 `bind_if_absent`。接到不同的获胜实例时以目录结果为准。若需要让排空实例继续服务原绑定，连接两端的成员权限都应配置 `retain_bound_calls`，提供端仍可停止准入。

原实例丢失时旧绑定不会改投新实例。业务数据复制、归属迁移、再分配和请求去重由上层负责。目录不可用时拒绝受保护调用。写入结果未知时先查业务或目录状态，宿主不会自动重发。网络授权、宿主任务预算和受保护契约的变更需要重新启动宿主。兼容镜像可在线替换，受保护角色换版会取得新的激活身份。重新应用同一镜像不产生新实例。

<!-- repository-only -->

### 复测标准宿主与嵌入式宿主

在仓库根目录执行以下命令。首次准备时使用独立的运行目录，避免覆盖现有部署。

~~~sh
export PLUGIN_SDK_HOME="$PWD/target/profile-kit"
cargo run --locked -p plugin-host --bin kernel -- prepare
python3 -B verification/distributed-profile.py --standard --repeat 3 --report target/profile-runs
python3 -B verification/distributed-profile.py --handoff --repeat 3 --report target/profile-handoff
python3 -B verification/distributed-profile.py --standard-guests --report target/profile-vms
~~~

[单机实验](../../verification/distributed-profile/README.md)列出了完整条件和故障场景。需要在已有应用里嵌入动态库时，`ProfileAssembly::prepare` 可向应用自己的构建器注册普通插件配置。应用负责其节点和执行预算，使用 `Contracts::add_routed` 接入具名依赖。`Host::start` 则负责托管含 `bridge` 或 `execution` 的配置。

<!-- /repository-only -->

## 从节点配置启动发现与路由

Bridge 产品宿主可用 `NodeConfig::read` 读取本地节点配置，再用 `ProductBuilder::start_with` 注册路由池与发现源工厂，由配置行选择工厂。需要具名导入映射时，宿主可用 `ProductSelections::selection` 安装该工厂的解码函数，并返回带指定依赖的 `ComponentSelection`。配置行与工厂 ID 的对应关系在装配前校验。同一个对端的连接权限由一处声明，重复定义会被拒绝。

发现源的实现可以在本机通过 `ctx.publish` 通知清单更新。以事件驱动的来源可在实现 `NodeSource::next` 时先订阅，再读当前全量，收到通知或发现订阅历史缺口时重新读取全量。通知只唤醒读取。Bridge 继续通过 `Network::follow` 绑定经授权的来源，按修订号检验完整视图并应用本机信任规则。来源换代时从 `next(0)` 开始，仍需在规定时间内确认清单有效。

<!-- repository-only -->
[多进程验收](../../bridge/tests/routing/affinity.rs)用磁盘节点配置启动驻留 Rust 插件，驱动只更新各进程的模拟上游清单。源插件实际使用 `ctx` 事件通道，成员变化由 Bridge 订阅应用。动态库宿主的 `profile.json` 入口和Kubernetes 控制面分开验收。

## 复测

- [仅依赖 SDK 的本地适配器](../../sdk/tests/routing.rs)验证从空池开始等待、过滤排空实例与定向调用。渲染示例检查发现和等待不继承上游身份，显式选定的渲染服务收到认证主体，但收不到编辑服务的准入凭据。
- [受控时钟测试](../../bridge/tests/routing.rs)固定两个可见实例，在同一采样窗口连续查询 16 个不同的无效 ID，断言只探测两次且业务执行次数为零。新增第三个实例或超过窗口必须重新探测。另让一个对端超时后恢复，验证可以立即定向调用。
- [独立进程亲和测试](../../bridge/tests/routing/affinity.rs)让文档服务在原节点名下重启，随后向旧 ID 发起 16 次请求。测试核对每次结果并输出实际探测和复用次数。真实时间可能跨过多个采样窗口。
- [节点源的替换和撤销](../../bridge/tests/routing/source.rs)覆盖丢失心跳、修订回退、错误恢复及授权检查。[两个订阅实现](../../bridge/tests/routing/inventory.rs)演示同一契约下的长轮询和定时列取。
- [两端互调](../../bridge/tests/routing/membership.rs)验证同一宿主既消费也提供服务。
- [独立进程的宿主](../../bridge/tests/routing/cluster.rs)和[应用插件](../../bridge/tests/routing/application.rs)演示多租户场景。

只验证 SDK 接口时可运行 `cargo test --locked -p plugin-sdk --features wire --test routing`。接入节点适配器后运行以下检查。

```sh
sh bridge/verification/routing.sh
sh bridge/verification/routing.sh --docker --load 1 1000 2000 --ingress-limit 16
sh bridge/verification/routing.sh --docker --load 1 1000 2000 --ingress-limit 16 --entry-width 8 \
  --guests c1 c2 c3 c4 w1 w2 w3 w4 w5 p1
```

第二条命令需要 Linux、Docker、OpenSSL、Python 3.11 以上和 Rust 1.98.1。脚本创建私有网络、独立测试客户端、HAProxy、故障注入代理和动态增减的应用容器。应用使用各自的证书和进程空间。测试驱动把真实容器清单发布到私有测试目录。每个应用通过自己的发现插件独立订阅。观察某个副本回退、卸载和更换发现插件时，其他副本仍可继续工作。测试覆盖零实例启动、两侧独立弹缩、权限隔离、换策略、慢探测、响应丢失、取消、断链、同名重启和跨入口续读。入口故障后先按当时的三个存活入口检查续读。再缩掉一个入口，按最新的两个入口重读同一游标。测试代码单独编译，不随库运行。

第三条命令还需 Linux x86_64 的 QEMU、静态 BusyBox、GNU cpio、可启动的 Linux 内核、SeaBIOS 和 virtio 网络支持。可用 `ROUTING_GUEST_KERNEL`、`ROUTING_GUEST_BIOS`、`ROUTING_GUEST_FIRMWARE`、`ROUTING_GUEST_MODULES` 指定内核、固件和按装载顺序用冒号分隔的模块。每个指定应用独立启动内核。所有虚拟机仍共享同一台物理宿主，测量范围不包括真实云平台的调度和跨可用区网络。

`--load` 是同时发起的用户会话数。`--ingress-limit` 是负载均衡器对每个入口的后端连接上限。省略时不设置这个上限。排队时间计入用户时延。先单独测无状态调用，再测首次写入和换连接续读。输出为逐行 JSON，只有全部断言和资源清理通过才会打印 `passed`。

`--entry-width` 通过宿主原有的 `service_channel` 限制每个入口中每个租户插件的并行处理数，默认 32。示例在共享四核的全虚拟机环境里使用 8，控制集中到同一上游的并发。入口先接收连接，再由各插件的独立队列处理。这个值与负载均衡器的连接上限分别生效。例如，若多个入口共享一个索引，可以用 `--entry-width 32 --index-width 8` 只给各入口上的各租户索引代理另设并发额度。直接调用不经过索引。两个值都是该测试应用的部署选择。省略 `--index-width` 时不单独约束索引代理。

`channels` 记录各插件实际读取的额度、本批等待后获得执行权的调用数 `queued` 和自激活以来最长等待 `peak_wait_us`。启用索引专用额度时，`red.index`、`blue.index` 分别记录对应代理的发现与方法调用。后两项排队指标不包含负载均衡器的排队。`shared_discoveries` 统计同一入口、同一租户内加入他人正在等待的视图并取得结果的次数。

对每批 `N` 次直接调用，`observed` 中的入口接收、应答和提供端执行次数都应为 `N`，写入为零。对 `N` 个有状态会话，接收和应答都应为 `2N`，提供端写入尝试和提交都应为 `N`。`switched` 仅统计两次请求实际经过不同入口的会话。独立内核测试还记录启动 ID 和时钟偏差，让一个入口的时钟落后约七秒，实测偏差必须大于应用的五秒本地等待预算。

虚拟机模式会记录 QEMU 用户态 TCP 转发库的 `forwarder_sha256`。某些版本的 libslirp 在端口转发时使用长度为 1 的监听队列。一次不限制后端连接的对照中，1,000 个并发请求有 45 个在进入插件前超时，两侧入口转发器的 `ListenOverflows` 都增长。复现时可查看失败日志里的 `load_failure.network`，结合以上三处请求计数定位丢失位置。如果 QEMU 动态链接 `libslirp.so.0`，可用 `ROUTING_GUEST_SLIRP` 为该实验指定兼容的库文件。对照组只把转发监听队列调到 4,096。这个选项仅影响模拟器，不改变插件、底座、客户端超时或系统安装的库。
<!-- /repository-only -->
