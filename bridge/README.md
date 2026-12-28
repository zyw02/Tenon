# 跨进程与跨设备动态装配

`bridge` 是宿主按需引入的节点模块。每个节点管理一个产品作用域。宿主决定哪些服务能被对端使用、哪些插件可由对端启停。插件仍在本地通过 `ctx` 声明依赖和调用服务。服务上线、换版、撤回或连接中断时，内核重新装配受影响的依赖分支。

在标准动态库宿主中，Profile 决定是否启用 Bridge。单机运行可以省去 `bridge` 配置。跨节点运行时，在 `bridge.discovery` 中选择固定清单或 Kubernetes。Bridge 通过 `ctx` 读取节点清单，按本机批准的身份、服务和事件建立连接。插件开发者无需编写发现逻辑。

Bridge 可按需管理实例绑定。跨机器部署在 `bridge.bindings` 中配置独立的 etcd v3 服务，单机开发可用内存模式。业务底座不参与存储集群投票，无需为绑定单独运行底座或装载动态库。首次分配按键原子写入，后续请求在目标底座核对实例和版本。普通服务调用不访问绑定存储。部署要求见[绑定管理](../docs/ctx-sdk/distributed-routing.md#bridge-内置绑定管理)。

插件通过 `ctx.instances` 查看可用实例，用 `ctx.at` 调用选定的实例。需要跟踪增减时使用 `ctx.watch_instances`。新实例不会接管已有绑定。选择哪一个实例、哪些工作需要绑定、何时可以交接，由插件决定。

[Profile 与节点发现](../docs/ctx-sdk/distributed-routing.md#bridge-如何发现节点和服务实例) · [Rust 示例](examples/node.rs) · [Cordis 与 DSH](verification/cordis-peer.mjs) · [节点协议](../docs/ctx-sdk/node-link.md) · [Rutis 能力对照](../docs/bridge-baseline.md)

本版的 Rust 包名为 `bridge`，可执行文件为 `bridge-node` 和 `bridge-worker`。配置使用 `bridge/spawn`、`bridge/listen`、`bridge/dial`。子进程接收 `BRIDGE_ID`、`BRIDGE_SCOPE`、`BRIDGE_PEER`。Python 入口为 `bridge.py`，Swift 类型为 `Bridge`，Go 模块为 `git.xiling.dev/Tenon/kernel/bridge/go`。节点 Hello 与 TLS ALPN 使用 `bridge/1`。从带项目前缀的版本迁移时，应同步更新通信两端、启动脚本、配置和各语言适配器。握手标识不匹配会拒绝连接。SDK 的 [S3 服务调用信封](../sdk/src/envelope.rs)仍使用 `protocolVersion = "0.1"`，原生动态库入口符号保持原样。

## 宿主入口

| 入口 | 装配与授权 | 传输 |
| --- | --- | --- |
| Rust `NodeBuilder` / `Node` | 嵌入宿主登记本地工厂和业务契约，为每个 peer 显式选择服务、事件及可由其启停的别名。 | Unix Socket、双向 TLS，或启用 `websocket` 后使用 `listen_wss` / `dial_wss`。宿主也可交入自己已认证的流。 |
| Rust `ProductBuilder` 或 `bridge-node` | 由 `NodeConfig` 的连接行和插件行描述产品。对端可请求启停本机预先批准的工厂别名。 | 支持本机管道、Unix Socket、双向 TLS、原生 WSS 及本地注册的连接驱动。 |
| `kernel serve --profile NAME` | 标准动态库宿主按本机批准的 Profile 选择插件、来源、证书、池和目录。`NodeSourceService` 提供节点清单，本地策略决定许可。 | 发现得到的节点默认使用双向 TLS。设置 `bridge.transport` 为 `wss` 后，这组节点使用原生 WSS。独立配置的亲和目录链路使用双向 TLS。 |

原生 WSS 使用 `/bridge` 和 `kernel.bridge.1` 子协议，两端仍校验证书链和配置的对端叶证书。标准宿主的默认 Bridge 构建包含 WSS，关闭宿主的 Bridge 特性时不引入它。

当一组节点需要两两相连时，可以在各自的 Profile 中设置 `bridge.peer_group.mesh`，提供监听地址和服务名后缀。每对节点中 ID 字典序较小的一端发起连接，双方可以在这条连接上按权限收发请求。若所有节点都需要互连，`n` 个节点需要 `n × (n - 1) / 2` 条连接。按角色分组部署时可以只授权真正需要互访的节点。

标准宿主配置见[按 Profile 启动](../docs/ctx-sdk/distributed-routing.md#用标准宿主按-profile-启动)。下面的运行配置用于可选的 Bridge 工具。

## 宿主如何接入已有连接

应用已验证对端身份后，Rust 宿主可把有序字节流交给 `Node::attach_authenticated`。如需断线后重新建立连接，用 `Node::dial_authenticated` 注册一个每次都返回新连接的异步函数。它沿用内置连接的并发上限、超时、暂停和重连规则。底座只重建连接，不重放业务请求。

按消息收发的应用可实现 [`MessageChannel`](src/transport/messages.rs)，再用 `MessageStream::new` 转为字节流。消息可以跨越帧边界，每条至少 1 字节，最多 16 KiB。接收时应在分配缓冲区前限制大小。发送队列满时等待可用空间，取消连接时释放手中的资源。[单消息容量的内存通道](tests/message_channel.rs)展示了背压、生效前取消和连接重建。

## 谁能要求远端启动插件

- 正式宿主在本机 Profile 的具名对端中核对 `allow_plugins` 和 `start_plugins`。对端只能选择本机已经批准的插件。本机保留对镜像和配置的决定权。按连接启动的插件随该连接撤回。
- 嵌入式宿主可用 `ProductBuilder::grant_sessions` 对指定插件所在的连接开放 [`open`、`run`、`close`](src/sessions.rs)。插件只传预先登记的方案名和别名。目标地址、证书和可用参数由宿主确定。断开后旧句柄失效。
- 两种方式均需单独授权。能发现一个服务，不代表可以启停插件。

## 直接运行配置

仓库中的 [bridge-node](src/bin/bridge-node.rs) 可以编排多个运行时。以下示例只用本机管道、Rust 工具链及 /usr/bin/python3（3.11 以上）。从仓库或扩展版离线包根目录执行。

```sh
cargo run --offline --locked --manifest-path bridge/Cargo.toml --no-default-features \
  --features cli --bin bridge-node -- run bridge/examples/assembly.json --stdio
```

[示例配置](examples/assembly.json) 启动两个独立的 Python 进程。database 运行 store 并提供 lookup 服务。frontend 的 format 插件依赖 lookup，满足依赖后才会发布 render 服务。中继进程无需链接任一业务插件。新接入的运行时由本机配置指定可执行文件，网络对端只能选择已开放的插件别名。

在终端输入 `status` 查看各端的连接代次、可用服务和等待依赖。将最后一行的配置由 blue 改为 green，保存文件后输入 `reload`，检查 render 的服务授权号是否更新。停用 items 行后，format 进入等待。恢复 items 后，format 再次启用。输入 `stop` 关闭进程。去掉 `--stdio` 时，Unix 上可用 SIGHUP 重读文件，SIGTERM 或 Ctrl+C 退出。[联调用例](tests/host.rs)使用独立 Rust 消费方核对调用结果及撤回行为。

## 快速复测

在仓库或扩展版离线包的根目录执行。验证环境为 Linux x86_64、Rust 1.98.1（含 rustfmt、Clippy）、Python 3.12、OpenSSL 3 和 Node.js 24。仅运行 Rust 示例可省去 Node.js。离线包已包含锁定的 Cargo 和 npm 依赖，无需另行下载。

```sh
# 纯 Rust，两个进程通过 Unix Domain Socket 通信
sh bridge/verification/check.sh --ipc-only

# 纯 Rust，增加双向认证的 TCP 连接、断开重连与证书检查
sh bridge/verification/check.sh

# 同时验证 Rust 调用 Cordis 和 DSH 插件，以及插件反向调用 Rust
sh bridge/verification/check.sh --dsh

# 已安装对应工具链的机器可按语言选择，省略列表时验证全部五种运行时
sh bridge/verification/languages.sh python node bun go swift

# Python、Go、Swift 与 Rust 双向传递引用，并在三种语言之间逐对转发
sh bridge/verification/references.sh

# 用标准宿主在独立进程中验证发现、弹缩、路由和亲和
python3 -B verification/distributed-profile.py --static --transport wss
```

直接使用源码时，先准备锁文件列出的依赖。纯 Rust 场景跳过两条 npm 命令。

```sh
cargo fetch --locked --manifest-path bridge/Cargo.toml
npm ci --prefix sdk/cordis --ignore-scripts --no-audit --no-fund
npm ci --prefix verification/concurrency/cordis-sdk --ignore-scripts --no-audit --no-fund
```

`--cordis` 只加载 Cordis 示例。`--mutations` 在临时副本中逐一破坏关键规则，核对指定测试能否检出错误。`--guests` 在两台独立启动的 Linux x86_64 虚拟机上复测，要求本机有 QEMU、静态 BusyBox、cpio、可读取且内置 virtio-net 驱动的 Linux 内核。虚拟机之间通过独立虚拟网卡连接，测试全程使用临时证书。详见[双机脚本](verification/two_guests.py)。

## 插件开发

两端共享服务契约。在 `service` 声明上增加 `wire`，参数和结果需支持序列化。SDK 生成类型化客户端和服务端。已有可传输接口无需改动。借用引用和进程内指针留在本地。跨节点调用优先使用异步方法。

```rust
#[service(key = "lookup", version = "1.0", wire)]
trait Lookup {
    async fn label(&self, id: u64) -> Result<String>;
}
```

插件在 Manifest 中声明 `.inject::<LookupService>(0)`，在调用中使用 `ctx.lookup().label(id).await?`。提供方通过 `ctx.provide::<LookupService>(...)` 注册实现。一个可在本机和设备之间切换的插件无需读取主机地址、维护重试队列或自行创建通信线程。

经桥接访问受管异步服务时，提供方暂时没有空闲名额或接收缓冲已满，调用会在原有时限内等待。发送方取消调用时，桥接会通知接收方撤销等待。两端各自限制连接的在途请求数、帧大小和字节数。超出连接限制仍可能在传输阶段失败。调用已发出且执行结果未知时，桥接不自动重放请求。详见[服务饱和与连接边界测试](tests/pressure.rs)。

现有 Rust 同步接口也可标注 `wire`。使用同步远程方法、同步 bail 或同步 waterfall 时，桥接宿主需运行 Tokio 多线程运行时。宿主在调用栈内推进反向调用，单线程运行时在发包前拒绝同步远程请求。同步嵌套上限为 16 层。[同步与异步混合测试](tests/synchronous.rs)覆盖一条连接上的嵌套回调、换版和撤回。

### 哪些值能跨进程传递

普通 JSON 按原样传递。精确小数、大整数、日期时间、二进制等数据需要两边选择同一个契约。Rust 在服务参数或返回值中使用 [`bridge_values::WireValue`](values/src/lib.rs)。JS 可用 [`values`](cordis/values.mjs) 显式构造，用 `readValue` 取回。只有标明这种类型的服务才解释其中的类型标记。

~~~js
import { values, readValue } from './bridge/cordis/values.mjs'

const item = values.record({
  serial: values.bigint(9007199254740993n),
  price: values.decimal('12.3400'),
  bytes: values.bytes(new Uint8Array([1, 2, 3])),
})
const reply = readValue(await echo.typed(item))
~~~

这里的 `echo` 由插件从 `ctx` 取得。精确小数保留字符串和小数位数，二进制数据解码为 `Uint8Array`。数据量仍须满足两边协商的消息上限。参见[Rust 测试](tests/typed_values.rs)和[JS 插件](verification/approved-values.mjs)。

### 什么时候需要显式引用

函数、对象或异步计算留在原进程。需要另一端访问时，嵌入式宿主启用 Rust 的 `references` 特性，向指定节点授予 `share_references`，并配置最多能持有多少份授权。插件在激活时通过 `scope.provide(ctx)` 取得 `Publisher`，随后用 `function`、`object` 或 `future` 发布它允许的操作。JS 插件显式注入 `referenceGrant`，并用 [`references`](cordis/references.mjs) 访问已取得的引用。JS 插件也可以发布，先在批准的插件配置中列出 `referenceOffer`，再通过 [`publishReferences(ctx, signal)`](cordis/publisher.mjs) 绑定当前激活。卸载时该激活的引用全部失效。Bridge 不会把这些权限随节点发现一起开放。

复制句柄仍然共享同一份授权。另一个插件需要独立释放时，先申请再确认。Rust 使用 `reserve` 和 `claim`，JS 辅助函数 `retain()` 已将这两步连在一起。调用结束后显式 `release()`。确认失败且释放也失败时，JS 的 `ReferenceCleanupError.release()` 可再次尝试释放同一个句柄。不要把句柄写入日志或持久化为重启后的服务地址。

多跳传递需要在对应的连接上显式授权 `transit_references`。中继只对记录在原连接、原服务上的子授权执行清理，断开一条支路不会撤销其他支路的授权。名额满时，中继可请发布端核对过期的预留，确认句柄未启用或已经释放后再腾出名额。Rust 单步 `retain` 的成功回执如果永久丢失，就无法通过回执找回新句柄。跨不稳定连接时推荐两步方法。参见[跨进程使用](verification/approved-references.mjs)和[中继断开测试](tests/relay_grants.rs)。

## 产品配置与运行时

已有产品可用 `ProductBuilder::from_kernel(builder)` 引入插件工厂，用 `configured` 登记配置解码逻辑。通过 `NodeConfig::read` 读取配置，调用 `start` 启动。运行中用 `Product::apply` 或 `reload` 更新目标。相同配置复用已有选择。启动失败恢复上次本地目标。各对端分别确认，跨设备更新不具备分布式事务语义。

| 配置 | 含义 |
| --- | --- |
| id、scope、isolate | 节点标识、产品作用域、禁止跨连接共享的本地服务键。未指定 scope 时使用 id。 |
| rows[].id、name、config、disabled | 唯一行标识、插件或连接名称、参数和禁用标记。插件名可写本地工厂名或 `连接行标识:远端别名`。同一别名在同一条连接上只有一份配置。 |
| bridge/spawn | 受监督的本机进程。driver 中的 program、args、cwd、env 均来自本机。相对路径以配置文件目录为准。默认清空继承环境、故障后重启，可用 restart 关闭重启。 |
| bridge/listen 与 bridge/dial | 同机 Unix 套接字使用 address 为 `unix:app.sock` 和对端 uid。跨设备使用 `tls://主机:端口`，tls 包含 ca、chain 数组、key、peer 四项 DER 路径，拨号方另配 server 证书名。 |
| discover、private | 产品连接行默认启用发现。本地已登记的 wire 契约按名称、版本和方法匹配。private 可排除指定服务或事件。直接使用 NodeBuilder 时默认仅开放显式授权项，由 `Peer::discover()` 开启发现。 |
| allow、transit、takeover | 分别控制对端可启停的本地工厂、是否允许中继、同名连接能否接管。默认均关闭。两侧均允许中继时才自动转发。接管前先完成身份及作用域验证，再撤销旧代次。 |

配置热更新支持插件选择、参数、隔离项以及已配置连接的启停。改变节点身份、地址、凭据或授权清单需重新创建产品。查询 `Rollout` 时应分别检查 ready、deferred、suspended 和 errors。未开放的别名记入 `Status.unavailable`，不传给远端。严格的 `Node::deploy` 和 `set_remote_target` 会拒绝包含未知别名的请求。

例如，将示例配置里的 database 连接行设为 `"disabled": true` 并重载。底座撤回数据库进程的服务，frontend 连接保持在线，format 等待依赖。停用期间可以修改 store 的配置。恢复连接时，底座先保存最新目标，再允许对端接入。停用前发起的握手和原服务句柄不能在恢复后使用。已预留的监听地址保持绑定，其他已授权的节点可继续共用该端口。

Rust 宿主也可用 `node.set_peer_enabled("database", false).await?` 临时停用一条连接，用 true 恢复。产品下一次重载时以配置文件为准。拨号器和进程监督者在停用期间不发起新的重试。自定义驱动可监听 `Node::watch` 的 suspended 字段暂停自己的工作。所有驱动的连接在进入节点时都必须通过同一项准入检查。

托管拨号通过 `Status::dial_failure` 报告 `transport`、`authentication` 或 `protocol`。标准宿主的节点状态也提供这一字段。断线、拒绝连接和超时采用配置的指数退避。明确的证书、身份或协议拒绝进入 30–35 秒的探测间隔，修正远端后可在同一代次自行恢复。临时关闭再启用固定 peer，或使动态发现应用一个新的成员连接代次，可立即重新发起拨号。`ReconnectPolicy::ONCE` 把结果交给宿主，宿主可重新启动拨号器。业务服务热更新通过已建立链接的服务目录同步。

### 插件打开批准的会话

嵌入 Product 的宿主可用 `ProductBuilder::grant_sessions` 注册一个具名的 `bridge.sessions` 服务，明确指定唯一的请求者连接和可选计划。每份 `SessionPlan` 指向预先配置的专用 TLS 拨号行，并保存远端别名对应的本地批准配置。将该拨号行的 `config.deferred` 设为 `true`，同时在本地选择服务提供组件。请求者沿用普通的具名服务依赖和方法授权。

`open(plan)` 建立该计划的会话并返回代次句柄，`run(handle, alias)` 请求远端按批准配置装配，返回值说明该行是否已经就绪。`close(handle)` 等待本机撤回连接并清空该会话的期望配置。请求者连接撤回时宿主也执行清理，旧句柄不能操作新会话。被宿主停用的目标会拒绝打开。已在线的会话由当前请求者连接代次拥有，多个插件共用一个外部运行时连接时，应由该运行时按照自己的行授权投影该服务。

请求参数只携带计划名、句柄和别名。目标地址、证书和配置从本地产品策略读取，远端宿主仍检查自己的工厂授权。会话服务只发布给显式授权的请求者。默认的服务发现与中继不发布该接口。

用独立 Cordis 进程和目标节点复测，先安装本页列出的 Cordis 依赖。

~~~sh
AIOS_NODE="$(command -v node)" cargo test --locked --manifest-path bridge/Cargo.toml \
  --test sessions approved_runtime_opens_runs_and_cleans_up_three_process_sessions -- --ignored
~~~

### 非 Rust 运行时

| 端点 | 接入方式 | 范围 |
| --- | --- | --- |
| [Node.js 或 Bun](examples/lang/worker.mjs) | [Cordis 适配器](cordis/index.mjs) | 服务、回调、事件及异步 Hook。可接入 DSH 的 Cordis 实现，也可[从已安装包生成 Rust 绑定](cordis/BINDINGS.md)。 |
| [Python](examples/lang/worker.py) | [asyncio](python/bridge.py) | 服务、反向调用、事件、配置切换及卸载。 |
| [Go](go/cmd/worker/main.go) | [Go 模块](go/bridge.go) | 服务、反向调用、事件、配置切换及卸载。 |
| [Swift](examples/lang/Worker.swift) | [Swift 6](swift/Bridge.swift) | 服务、反向调用、事件、配置切换及卸载。 |

需要跨进程使用函数、对象或异步结果时，插件要声明引用权限。每条连接上，下面三种适配器各自只允许一个插件发布默认的 `bridge.references` 服务。插件决定对象开放哪些属性和方法。发布插件卸载或连接关闭后，旧引用失效。延时任务应响应取消。

| 语言 | 发布引用 | 使用引用 |
| --- | --- | --- |
| [Python](verification/python_references.py) | 设置 `Plugin(..., reference_capacity=64)`，通过 `ctx.publisher` 发布 | 在 `inject` 中声明 `REFERENCE_GRANT`，通过 `Reference(ctx, handle)` 访问 |
| [Go](go/cmd/references-worker/main.go) | 设置 `Plugin.ReferenceCapacity`，通过 `ctx.Publisher()` 发布 | 在 `Inject` 中声明 `ReferenceGrant()`，将句柄解码为 `Reference` |
| [Swift](verification/SwiftReferences.swift) | 将 `swift/References.swift` 与 `swift/Bridge.swift` 一起编译，使用 `Plugin.publishingReferences` 取得 `ReferencePublisher` | 在 `inject` 中声明 `RemoteReference.dependency`，通过 `RemoteReference(ctx, handle: data)` 访问 |

`sh bridge/verification/references.sh` 在 Linux 上启动独立的语言进程。只安装了部分工具链时，可指定 `python`、`go` 或 `swift` 运行对应的 Rust 双向测试。三种工具链齐全时，不带参数运行还会检查三种语言之间的六个方向。每次测试用临时证书连接本机的两个端点与中间的 Rust 节点。中间节点在两条连接上都显式允许转发引用。

宿主可将同一组语言插件放到独立机器上。编译 `cargo build --offline --locked --manifest-path bridge/Cargo.toml --features process --bin bridge-worker`，启动 `bridge-worker worker.json`。配置含 id、peer、scope、address、tls 和 driver，tls.server 存在时主动拨号，否则监听。[示例](verification/worker.py)展示两种方向。身份验证后才启动本地程序。每条运行时连接使用一个进程，可运行多个已登记插件。

## Rust 宿主接入

宿主依赖 `bridge`。只用内核和 SDK 的产品无需依赖本模块。以下配置适用于与 `kernel` 同级的应用，默认启用跨设备通信。应用的 `tls` 特性显式传递给节点模块，确保[完整示例](examples/node.rs)中的条件编译和依赖一致。本机通信可使用 `cargo build --no-default-features` 排除 TLS。

```toml
[features]
default = ["tls"]
tls = ["bridge/tls"]

[dependencies]
bridge = { path = "../kernel/bridge", default-features = false }
plugin-sdk = { path = "../kernel/sdk", features = ["wire"] }
tokio = { version = "1", features = ["macros", "rt", "time", "net"] }
serde_json = "1"
```

如需在独立项目中原样运行示例，将 `bridge/examples/node.rs` 复制为 `src/main.rs`，并将 `bridge/examples/node/` 整个目录复制到 `src/node/`。离线使用时将解压后的 SDK 根目录命名为 `kernel`，并从 SDK 根目录调用 `cargo build --offline --manifest-path ../应用目录/Cargo.toml`，使 Cargo 可以读取包内的依赖来源配置。以下片段仅展示关键设置。

**控制端**本地选用 `lookup` 和 `report`。`report` 依赖 `render`，服务未出现时由内核等待。

```rust
let mut b = NodeBuilder::new("control", "control-app");
// 通过 b.kernel() 注册 lookup、report。
b.peer("edge")
    .expect_scope("device")?
    .export::<LookupService>()?
    .import::<RenderService>("edge.render")?;
let control = b.start(Target::from_ids(&["lookup", "report"])).await?;
```

**设备端**登记 `formatter` 的工厂，只授权控制端按别名 `format` 启停它。配置由本机校验，禁止传入待执行的文件路径或插件二进制。

```rust
let mut b = NodeBuilder::new("edge", "device");
// 通过 b.kernel() 注册 formatter。它依赖 lookup，提供 render。
b.peer("control")
    .expect_scope("control-app")?
    .import::<LookupService>("control.lookup")?
    .export::<RenderService>()?
    .allow_configured("format", "formatter", |v| match v.as_str() {
        Some(color @ ("blue" | "green")) => Ok(color.to_owned()),
        _ => Err("invalid format".into()),
    })?;
let edge = b.start(Target::default()).await?;
```

**建立连接**。每对节点约定一端监听、一端拨号。拨号端自动重连。保留返回的 `Supervisor`，主动停止时调用 `close().await`。监听方向不限制服务调用方向。

```rust
// 设备端。socket_path 位于宿主专用目录。
let listener = tokio::net::UnixListener::bind(socket_path)?;
let server = edge.listen_local("control", listener, control_uid)?;

// 控制端
let client = control.dial_local("edge", socket_path, edge_uid)?;
let state = control.wait_ready("edge").await?;
assert!(!state.rejected && state.plugins.iter().any(|a| a == "format"));
```

跨设备时用 `Tls::new(ca_der, chain_der, key_der)?.trust(peer_id, peer_leaf_der)?` 分别配置两端。每台设备只持有自己的私钥。信任链按叶证书在前的顺序传入。拨号端传入与服务端证书匹配的名称。证书轮换时同步更新对端绑定。

```rust
// 设备端
let listener = tokio::net::TcpListener::bind(listen_addr).await?;
let server = edge.listen_tls(listener, edge_tls)?;
// 控制端
let client = control.dial_tls("edge", device_addr, "edge.example.org", control_tls)?;
let state = control.wait_ready("edge").await?;
```

**在线装配**。初始目录同步后即可更新。确认目标已获接收后，还要核对依赖和本地服务是否就绪。替换后，宿主重新获取句柄。插件通过重新装配后的 `ctx` 获取当前实现。

```rust
let state = control.deploy("edge", "format", json!("blue")).await?;
assert!(state.waiting.is_empty() && state.declined.is_empty());
let report = control.kernel().service::<ReportService>(control.scope())
    .ok_or("report not assembled")?;
assert_eq!(ReportService::bind(&report).read(42).await?, "blue/item-42");

control.deploy("edge", "format", json!("green")).await?;
assert!(ReportService::bind(&report).read(42).await.is_err());
control.unmount("edge", "format").await?;
client.close().await?;
```

## 装配与授权接口

| 使用场景 | 宿主接口及语义 |
| --- | --- |
| 原有装配接入 | `NodeBuilder::from_builder` 接收已有 KernelBuilder 并启用受管服务通道。`start` 后用 `Node::set_target` 调整本地配置，保留活动连接。每个作用域由一个装配入口管理。 |
| 限制可见性 | `export_methods` 选择实例名和方法子集，`import_methods` 要求相应子集，`import_as` 将远端实例绑定到不同本地名称。仅双端批准且接口匹配的能力可用。 |
| 多设备 | 一台设备可以配置多个 `peer`。同地址的本地声明优先。远端候选依次按路径长度、节点标识和代理标识确定顺序。需同时使用多个提供方时分配不同本地名称。 |
| 中继 | 用 `relay` 授权指定服务，或在信任的连接上启用 `transit`。后者允许中继转发未在本地编译的契约。每跳按连接代次、方法和服务授权校验，拒绝环路和超长路径。 |
| 远程选配 | 无配置插件用 `allow_plugin`，有配置用 `allow_configured`。首次连接前用 `Peer::request` 声明目标，运行中使用 `deploy`、`unmount` 或 `set_remote_target` 提交一组配置。 |
| 状态 | `status`、`watch`、`remote_target` 和 `link_load` 分别查询节点状态、订阅最新状态、读取所需配置和查看传输负载。 |
| 事件 | Rust 节点两端按类型成对授权 `send_event/receive_event`、`send_parallel/receive_parallel`、`send_serial/receive_serial`、`send_bail/receive_bail`、`send_waterfall/receive_waterfall` 与 `send_sync_waterfall/receive_sync_waterfall`。启用发现时使用 `#[event(..., wire)]` 及原有 emits、observes 声明。见[监听器路由](tests/mesh_events.rs)。 |

## Cordis 与 DSH

`serveCordisPeer` 接收宿主已认证的 Node.js 流。宿主为每个可装配别名登记 `configure` 配置校验、`activate` 本地插件工厂和 `inject/provide` 方法清单。每个活动别名使用独立的 Cordis 根作用域。同一别名可启动多个互相依赖的插件。原插件继续使用 `ctx.lookup.label(id)` 等写法。

[示例](verification/cordis-peer.mjs)在设备端加载官方 `@deepseek-ai/dsh-skill`，控制端直接调用 `skills.get`，设备端的格式化插件反向调用 Rust 的 `lookup.label`。配置变更时先检查候选，原实例在已接纳的调用结束后释放。JS 端接受 Rust 侧装配请求，支持双向服务与事件。多跳服务与事件由 Rust 节点中继。JS 叶节点会按来源选择一条最短监听路径。JS 端可以接收同步 bail，主动发送只支持 emit、parallel、serial 和异步 waterfall。

显式卸载先撤下服务和入站监听，等已接纳的工作结束后运行应用清理。清理可等待获准的出站事件，卸载确认后该激活的句柄失效。Cordis 用本地日志记录应用清理回调的异常，公开的 `Fiber.dispose()` 只报告清理已经结束。Bridge 回执可报告通道和清理接口实际返回的错误。

宿主可用下列声明为一个 Cordis 根作用域授权事件。JS 发送的 `notice` 需在 Rust 侧配置 `receive_event`，JS 接收的 `policy` 需在 Rust 侧配置 `send_waterfall`。同一主题只允许一个接收根，根内可以有多个监听插件。沿用 Cordis 的 `ctx.on`、`ctx.emit` 等接口，异步 waterfall 监听器要等待 `next()` 的结果。对应[接口声明](cordis/index.d.mts)和[双向事件示例](verification/events.mjs)。

```ts
const topics = {
  sendEvents: [{ name: 'notice', version: '1.0', mode: 'emit' }],
  receiveEvents: [{ name: 'policy', version: '1.0', mode: 'waterfall' }],
} as const
```

## 设计依据与范围

[能力对照与分布式扩展](../docs/bridge-baseline.md)列出了参考的公开设计、Kernel 对应的接口和验证方法。两份底座通过自己的 `bridge/1` 协议交换服务、事件和装配请求。开发、构建和运行都不需要 Rutis。

Bridge 从 Profile 读取固定清单，或按配置查询 Kubernetes 的 EndpointSlice。节点清单只给出连接位置，服务能否跨节点使用还取决于双方的配置。跨节点事务、离线消息持久化、插件包下发和证书自动轮换由部署环境或插件处理。
