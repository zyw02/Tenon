# 跨进程装配与远程 Hook

在多个进程中部署插件时，每个节点独立管理插件实例。`bridge` 交换已授权的服务和监听目录，将远端服务绑定为本地代理。插件继续通过 `ctx` 解析依赖和发起调用。

使用标准动态库宿主时，可[直接按 Profile 配置 Bridge 的节点发现和传输](distributed-routing.md#用标准宿主按-profile-启动)。下文同时介绍嵌入式宿主和独立 Bridge 工具。

## 1. 选择连接方式

| 部署方式 | 接入点 | 连接与身份 |
|---|---|---|
| 宿主管理子进程 | `bridge/spawn` | 使用专用标准输入输出管道，程序和参数由本地配置指定。 |
| 同一设备上的独立进程 | `listen_local`、`dial_local` | Unix 域套接字，校验对端用户身份。 |
| 跨设备节点 | `listen_tls`、`dial_tls` | TCP 与 TLS 1.3 双向证书认证，节点身份绑定到证书。 |
| WebSocket 网络 | `listen_wss`、`dial_wss` | 同样验证双方证书。原生节点使用路径 `/bridge` 和子协议 `kernel.bridge.1`。 |
| 应用已有连接 | `attach_authenticated`、`dial_authenticated` | 应用负责认证和保密。消息通道用 `MessageStream` 适配。 |

`bridge-node` 读取节点配置对象，其中 `rows` 同时包含连接和插件选择。单进程宿主的 `profile.json` 则是插件条目数组。两种配置由不同的宿主读取。

## 2. 启动两个工作进程

以下示例需要带 `bridge` 模块的源码包和 Python 3.11 或更高版本。在源码根目录执行，确认 `bridge/examples/assembly.json` 中的 `driver.program` 指向部署环境的 Python 解释器。

```sh
cargo +1.98.1 run --locked --manifest-path bridge/Cargo.toml \
  --no-default-features --features cli --bin bridge-node -- \
  run bridge/examples/assembly.json --stdio
```

`database` 进程中的 `store` 提供 `lookup`。`frontend` 进程中的 `format` 依赖 `lookup` 并提供 `render`。路由进程转发两者之间的请求和应答。

```text
frontend:format  →  router  →  database:store
                 lookup.label(id)
```

示例配置中的两条插件选择如下。`name` 的冒号左侧是连接行 ID，右侧是该连接开放的插件别名。

```json
[
  {"id":"items","name":"database:store","config":"item"},
  {"id":"card","name":"frontend:format","config":"blue"}
]
```

| 操作 | 预期状态 |
|---|---|
| 输入 `status` | 查看连接状态、服务目录和等待依赖的插件。 |
| 在 `items` 行增加 `"disabled": true`，保存后输入 `reload` | `lookup` 撤回，`format` 等待依赖，`render` 暂不可用。 |
| 删除 `disabled`，将 `items.config` 改为 `asset`，再次输入 `reload` | `lookup` 恢复，`format` 自动激活，后续查询使用新配置。 |
| 输入 `stop` | 停止节点及其管理的工作进程。 |

控制端可通过 `Node::deploy` 和 `Node::unmount` 启停对端已授权的插件别名。程序、工厂及动态库由执行节点管理。下发配置时，远端装配回执表示已处理目标；调用服务前应通过 `Node::watch` 确认服务已就绪。重连后恢复已确认的配置，不重放中断的业务请求。

## 3. 在另一进程插入 Hook

以报告预览为例，`reports` 节点生成报告，`preview` 节点对结果添加预览前缀。使用普通 Rust SDK 时，双方在共享契约包中定义 `WrapReport`，使用 `wire` 和异步 `waterfall`，并在启动前分别授权。下列代码是两个节点构建器的配置片段：

```rust
// reports 节点：允许将该 Hook 派发到 preview
reports.peer("preview").send_waterfall::<WrapReport>()?;

// preview 节点：允许接收 reports 发来的该 Hook
preview.peer("reports").receive_waterfall::<WrapReport>()?;
```

报告插件声明 `emits`，在 `render` 中调用 `ctx.waterfall_async`。预览插件声明接收权限，以 `ctx.on` 登记回调。节点建立连接后，监听器随插件激活、停用或换版更新目录。

1. 报告节点将载荷和本次调用关联信息发给预览节点，终点闭包保留在报告节点。
2. 预览节点调用 `step.next().await` 时，桥接层通过一次性凭据反向请求报告节点执行下一步。直接返回则跳过下游。
3. 报告节点将执行结果传回预览节点；预览节点处理结果后向原调用方返回最终值。

无监听时，异步 `waterfall` 继续执行原链。必须取得明确许可的操作应使用必需服务依赖，并由调用方检查裁决。`emit` 只确认本地发送，等待远端处理完成应使用 `parallel` 或带返回结果的派发模式。

**契约发现。** Rust 端点在节点启动时收集 `wire` 编解码器和授权，连接后可动态发现、绑定和撤回匹配的远程实现。中继节点可以转发自身未编译的业务类型。端点若需调用全新的强类型接口，则须先提供对应的契约和编解码器。在本地装入插件不会自动授予跨节点访问权限。

## 4. 运行时和协议选择

| 端点 | 支持范围 |
|---|---|
| Rust 原生节点 | 服务、反向回调、通知、裁决和包裹调用。同步远程方法、同步 `bail` 与同步 `waterfall` 需要 Tokio 多线程运行时。 |
| Node.js / Bun 上的 Cordis 插件 | 双向服务、事件和异步 Hook。通过 `sendEvents`、`receiveEvents` 授权主题。JS 可接收 `bail`，主动发起跨端裁决时使用 `serial`。 |
| Python、Go、Swift 端点 | 双向服务、事件、配置更新和撤回。 |

原生节点使用 `bridge/1`。Profile 决定连接哪些节点、哪些服务可以跨节点使用，以及能否启动另一份底座上已安装的插件。

## 5. 插件需要公开哪些错误

插件可以用 `ApplicationError` 明确返回可对外公开的名称、错误码、消息和 JSON 数据。Rust 插件可用 `RemoteError::application()` 读取错误。错误名和错误码各限 1 至 128 个英文字母、数字、点、短横线或下划线。消息不能为空，整个 JSON 上限为 8 KiB。普通异常、堆栈和超限数据不会以业务错误的形式传到另一端。

业务错误表示插件已执行。请求被拒绝、执行前过期、发送后失去回执有各自的处理规则。对写入操作，只有确定尚未执行时，才可直接重新发起。结果未知时应先向业务系统核对执行记录。
