# 跨进程与跨设备动态装配

`bridge` 是宿主按需引入的节点模块。每个节点管理一个产品作用域。宿主决定哪些服务能被对端使用、哪些插件可由对端启停。插件仍在本地通过 `ctx` 声明依赖和调用服务。服务上线、换版、撤回或连接中断时，内核重新装配受影响的依赖分支。

例如，设备上有格式化插件，控制端有查询服务。控制端可以远程启用该插件，设备在执行过程中又能回调控制端的查询服务。控制端停用插件后，依赖格式化服务的本地组件自动进入等待。控制端的查询服务继续运行。

[可运行的 Rust 示例](examples/node.rs) · [Cordis 与 DSH 示例](verification/cordis-peer.mjs) · [节点协议与异常处理](../docs/ctx-sdk/node-link.md) · [原有 ctx 信封](../docs/ctx-sdk/protocol.md)

通过可选功能 `routing`，常驻 Rust 插件可[发现实例、等待变化和定向调用](../docs/ctx-sdk/distributed-routing.md)。选哪个实例、是否保存任务归属，都由上层插件决定。节点来源也由普通插件通过 `ctx.provide_named::<NodeSourceService>` 提供。宿主用 `Network::follow` 或 `Node::follow_members` 选择允许的来源，独立审查节点身份、池权限和传输配置。详见[节点发现插件](../docs/ctx-sdk/distributed-routing.md#用普通插件发现节点)。

本版的 Rust 包名为 `bridge`，可执行文件为 `bridge-node` 和 `bridge-worker`。配置使用 `bridge/spawn`、`bridge/listen`、`bridge/dial`。子进程接收 `BRIDGE_ID`、`BRIDGE_SCOPE`、`BRIDGE_PEER`。Python 入口为 `bridge.py`，Swift 类型为 `Bridge`，Go 模块为 `git.xiling.dev/Tenon/kernel/bridge/go`。节点 Hello 与 TLS ALPN 使用 `bridge/1`。从带项目前缀的版本迁移时，应同步更新通信两端、启动脚本、配置和各语言适配器。握手标识不匹配会拒绝连接。SDK 的 [S3 服务调用信封](../sdk/src/envelope.rs)仍使用 `protocolVersion = "0.1"`，原生动态库入口符号保持原样。

标准动态库宿主可直接运行 `kernel serve --profile NAME`。它在本机批准的 Profile 中选择来源、证书、池和目录。`Network::follow_plugin` 绑定本机指定根插件提供的 `NodeSourceService`，独立的本地策略把节点清单映射成许可。详见[标准宿主配置](../docs/ctx-sdk/distributed-routing.md#用标准宿主按-profile-启动)。下面的命令用于可选的 Bridge 工具。

## 直接运行配置

AIOS 自带的 [bridge-node](src/bin/bridge-node.rs) 可以编排多个运行时。以下示例只用本机管道、Rust 工具链及 /usr/bin/python3（3.11 以上）。从仓库或扩展版离线包根目录执行。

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

### 非 Rust 运行时

| 端点 | 接入方式 | 范围 |
| --- | --- | --- |
| [Node.js 或 Bun](examples/lang/worker.mjs) | [Cordis 适配器](cordis/index.mjs) | 服务、回调、事件及异步 Hook。可接入 DSH 的 Cordis 实现。 |
| [Python](examples/lang/worker.py) | [asyncio](python/bridge.py) | 服务、反向调用、配置切换及卸载。 |
| [Go](go/cmd/worker/main.go) | [Go 模块](go/bridge.go) | 服务、反向调用、配置切换及卸载。 |
| [Swift](examples/lang/Worker.swift) | [Swift 6](swift/Bridge.swift) | 服务、反向调用、配置切换及卸载。 |

后三种语言的示例使用各自的标准库，提供服务级接入。事件总线接口适用于 Rust 和 Cordis。宿主可将同一组语言插件放到独立机器上。编译 `cargo build --offline --locked --manifest-path bridge/Cargo.toml --features process --bin bridge-worker`，启动 `bridge-worker worker.json`。配置含 id、peer、scope、address、tls 和 driver，tls.server 存在时主动拨号，否则监听。[示例](verification/worker.py)展示两种方向。身份验证后才启动本地程序。每条运行时连接使用一个进程，可运行多个已登记插件。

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

宿主可用下列声明为一个 Cordis 根作用域授权事件。JS 发送的 `notice` 需在 Rust 侧配置 `receive_event`，JS 接收的 `policy` 需在 Rust 侧配置 `send_waterfall`。同一主题只允许一个接收根，根内可以有多个监听插件。沿用 Cordis 的 `ctx.on`、`ctx.emit` 等接口，异步 waterfall 监听器要等待 `next()` 的结果。对应[接口声明](cordis/index.d.mts)和[双向事件示例](verification/events.mjs)。

```ts
const topics = {
  sendEvents: [{ name: 'notice', version: '1.0', mode: 'emit' }],
  receiveEvents: [{ name: 'policy', version: '1.0', mode: 'waterfall' }],
} as const
```

## 设计依据与范围

参考 Rutis 源码提交 f2bc17c7 的[节点方案](https://github.com/arcships/rutis/blob/f2bc17c7a5303a72f8644dda4f812452f0e228a7/docs/guide/nodes.md)、[服务发布和撤回](https://github.com/arcships/rutis/blob/f2bc17c7a5303a72f8644dda4f812452f0e228a7/crates/rutis-bridge/src/session/plugin/services.rs)及[远端装配](https://github.com/arcships/rutis/blob/f2bc17c7a5303a72f8644dda4f812452f0e228a7/crates/rutis-bridge/src/session/plugin/rows.rs)。沿用以连接管理远程服务与装配关系的思路，在 AIOS 内核中将远程依赖注册为受管服务。AIOS 采用独立的 `bridge/1` 传输协议，保留 SDK 0.4.0 和 S3 0.1 的字段。构建和运行均无需安装 Rutis。独立的 Protocol 5 适配器仅用于对接外部服务，不参与上述原生功能。

此版本覆盖已知节点和已登记插件。节点地址、受信身份、工厂和授权由宿主提供。自动发现设备、跨节点事务、离线消息持久化、插件包下发以及证书自动轮换均在范围之外。
