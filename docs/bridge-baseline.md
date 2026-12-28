# Bridge 能力对照与分布式扩展

跨进程协作要先解决三件事。插件能调用另一个进程里的服务，事件能到达允许接收的插件，进程退出后，底座能及时撤回原来的服务和权限。云上部署还要解决实例数量和位置随时变化的问题。两部分共用同一个 `ctx`。

对照以 [Rutis Bridge 的公开说明和源码](https://github.com/arcships/rutis/tree/39d2608815042266d891a84106e04150ad07002c/crates/rutis-bridge)为准。这里对照的是插件能完成哪些工作。实现和验证都使用 Kernel 自己的宿主、插件和协议。

## 原生 Bridge 支持什么

标准宿主默认具备 Bridge 的编译能力。只有 Profile 配置了 `bridge`，运行时才启动跨节点连接。本地部署可以省略它，也可用 `--no-default-features` 构建宿主。需要定制传输或接入其他运行时时，可使用嵌入式宿主接口。

| Rutis Bridge 里的能力 | Kernel 怎样实现 | 怎么验证 |
| --- | --- | --- |
| 连接进程、设备和应用自有通道 | 支持子进程管道、Unix 套接字、双向 TLS、WSS 和已认证字节流。应用可以接入 Rust 或 Swift 消息通道。内存通道和网络通道共用装配逻辑。 | [内存通道](../bridge/tests/message_channel.rs)、[原生 WSS](../bridge/tests/websocket.rs)、[Swift 应用](../bridge/verification/SwiftChannel.swift) |
| 在同一连接上双向调用服务 | 两端分别声明允许使用的服务和方法。接口匹配后插件照常通过 `ctx` 调用。授权撤回、服务换代或断线时，旧句柄失效。允许中继时会核对路径并避免循环。 | [装配、同名服务与换代](../bridge/tests/assembly.rs)、[多节点事件](../bridge/tests/mesh_events.rs) |
| 让远端启动指定插件 | 正式宿主按具名对端核对 `start_plugins` 和 `allow_plugins`。另一端只能选择已安装、已批准的插件。本机决定镜像和配置。嵌入式宿主可用 `Node::deploy` 与 `unmount`。 | `--activation`、`--combined` |
| 插件按需建立连接 | 嵌入式宿主用 `ProductBuilder::grant_sessions` 授予指定连接访问 `open`、`run`、`close` 的权限。插件选择已配置的连接和别名，不能改地址和证书。原连接撤回后，旧句柄不能控制新连接。 | [三进程启停](../bridge/tests/sessions.rs) |
| 事件总线 | 原生 Rust 支持 `emit`、`parallel`、`serial`、`bail`，以及同步和异步 `waterfall`。Profile 按主题和方向授权。私有主题留在本机。 | `--events`、[语言运行时](../bridge/tests/language_events.rs) |
| 复杂值、回调、对象与异步结果 | Rust 使用 `WireValue`，JS 使用 `values` 和 `readValue`，显式传递十种扩展值。Rust、JS、Python、Go、Swift 插件都可以发布和使用函数、对象及异步结果的引用。多个等待者可共享一个异步结果。普通 JSON 不会自动变为可调用的对象。 | [值契约与连接上限](../bridge/tests/typed_values.rs)、[跨语言引用](../bridge/tests/references.rs)、[三种语言互调](../bridge/verification/references.sh)、[中继清理](../bridge/tests/relay_grants.rs) |
| 多语言插件与 Cordis | Node.js、Bun、Python、Go、Swift 可作为原生 Bridge 端点。Cordis 绑定生成器从 TypeScript 声明生成 Rust 服务契约，支持同步和异步方法、枚举、品牌类型、可选字段和显式空值。 | [语言测试](../bridge/verification/languages.sh)、[真实插件及生成代码](../bridge/verification/cordis-bindings.test.mjs)、[卸载顺序](../bridge/verification/cordis-unload.test.mjs) |
| 失败、取消和回收 | 请求已经交给传输层后丢失结果，不能当作确定未执行。连接重建不重放写入。插件可显式传回 `ApplicationError`，内部异常和堆栈留在本机。 | [丢回执、半开连接和子进程回收](../bridge/tests/channel_faults.rs)、[错误格式](../sdk/src/channel/fault.rs) |

### 哪些接口需要另外适配

- 节点之间使用 `bridge/1`。通过 WSS 连接时，子协议为 `kernel.bridge.1`。
- 使用 `wire` 契约的插件可以共用本地和远端接口。一条消息必须满足双方协商的帧上限，底层分包不改变这个上限。跨进程会带来时延、超时以及结果未知的情况。纯本地借用、任意语言对象、异常堆栈和进程内指针不能自动透传。生成器对不明确的重载、泛型、回调和活对象拒绝生成，需另行声明权限和接口。详见[绑定范围](../bridge/cordis/BINDINGS.md)。
- JS 可以接收同步 `bail`，从 JS 跨进程发起需要等待结果的裁决时使用 `serial`。用 Cordis 公开接口卸载插件时，Bridge 等待已接纳的监听器和清理逻辑结束。Cordis 自行捕获并只写入日志的清理异常，Bridge 无法从返回值中取得。
- 引用只在授权范围内有效。多个插件要独立释放同一个对象时，应各自持有一份授权。跨不稳定连接时，先用 `reserve` 申请一个暂时不可调用的句柄。收到之后用 `claim` 启用它。首个回执丢失时，预留在一次连接调用超时后到期，后续申请可复用容量。若确认回执丢失，使用同一份句柄确认或释放。直接使用单步 `retain` 时，丢失回执可能占用容量直到对象或连接撤回。

## 怎样验证两份底座能独立工作

用正式的 `plugin-host` 启动两个进程，每份底座各自读取 Profile，各自加载插件。先检查本地调用，再让另一份底座发布同名服务，核对服务清单、按实例调用、双向事件和按权限启停插件。撤回连接后检查旧句柄失效，重新连接后核对实例身份。在完整仓库中运行 `python3 -B verification/distributed-profile.py --combined` 即可复测。

在 Linux 上运行 `sh bridge/verification/references.sh` 可以核对跨语言引用。Python、Go、Swift 分别与 Rust 双向传递引用，然后三种语言再两两互调。发布引用的插件通过 TLS 连接中间节点，使用引用的插件通过 WSS 连接中间节点，两条连接都校验双方证书。每个方向都在原连接上卸载并重新启动插件，检查函数能否回调、多个引用看到的对象状态是否一致、两个等待者能否取得同一份异步结果。测试使用同一台机器上的独立进程。

服务之间传递的普通数据、引用和权限各自有边界。例如，跨进程引用和按需建立连接由宿主授予，启用节点发现并不会自动开启它们。

## 为扩缩容增加了什么

| 部署中的问题 | 底座提供的机制 | 插件或部署人员的选择 |
| --- | --- | --- |
| 新节点怎样加入 | Profile 通过 `bridge.discovery` 配置 Bridge 内置的节点发现。Bridge 启动时先拿全量清单，再按版本跟踪变化。 | 固定清单或 Kubernetes。其他环境也可实现同一份 `NodeSourceService` 契约。 |
| 只有地址，怎样知道哪些服务能用 | 双方先验证身份，再交换获准的服务和事件。底座按服务实例标识记录可到达的位置。本地和远端实例可组成同一个服务池。 | 配置池、服务名、方法、身份和可访问范围。节点发现不扩大权限。 |
| 扩容后如何选实例 | `ctx.instances` 返回候选清单及覆盖情况。`ctx.watch_instances` 基于上一份清单等待变化。`ctx.at` 把请求限定到一个实例。 | 插件决定是否考虑负载、选择哪个实例。只有需要掌握实例变化的插件才需要等待清单。 |
| 换一个入口后如何沿用原来的实例 | 插件可以通过 `ctx` 读取身份、记录键与实例的绑定，并核对绑定版本和实例代次。相同的服务进程重连保留 ID，插件重新启动后获得新 ID。 | 插件定义键的含义和选择实例的规则。Bridge 内置绑定管理，Profile 可选单机内存或通过网络访问独立 etcd，也可沿用已有存储实现。 |
| 缩容后如何避免重复执行 | 计划退出时停止接收新工作，等待在途工作结束，再核对交接条件。旧代次不能通过重连重新写入。 | 插件负责保存业务进度、确认外部写入屏障和决定能否恢复。缺少证据时保持不可用。 |

配置和接口见 [ctx 分布式调用手册](ctx-sdk/distributed-routing.md)。进程隔离、真实 Kubernetes 控制面和虚拟机模拟能检验路由与生命周期。生产集群仍需实测跨机器时延、目录高可用、断网恢复和长期负载。


<!-- repository-only -->
[完整仓库的单机多进程验证说明](../verification/distributed-profile/README.md)列出了每组实验的拓扑、预期结果和报告格式。
<!-- /repository-only -->
