# 可选的 Protocol 5 服务适配器

AIOS 原生的跨进程及跨设备通信由 [aios-bridge](../README.md) 实现。两个节点均使用 AIOS 时，直接配置 aios-bridge/listen、aios-bridge/dial 或本机 aios-bridge/spawn 即可。

本目录是独立的 Rust 源码项目。只有已经部署 Protocol 5 服务端、需要保持互通的产品才引入该驱动。驱动在 AIOS 宿主内完成 WebSocket 握手、协议转换、服务引用和调用回调管理。它不链接 Rutis，不加载外部框架的动态库，也不启动外部宿主。无需把对端程序装在本机。

## 接入

在已有的 AIOS 宿主中引入本 crate，沿用宿主的 SDK 服务声明和工厂。配置文件中的连接行由下面的注册操作启用。默认的 aios-node 不编译这个驱动。

```rust
use aios_bridge_compat5::{bridge::{NodeConfig, Product, ProductBuilder, Result}, register};

async fn start(mut builder: ProductBuilder, path: &str) -> Result<Product> {
    register(&mut builder)?;
    builder.start(NodeConfig::read(path)?).await
}
```

控制节点通过专用 CA 验证设备证书。下例中设备标识为 edge，设备上的插件入口 paint 在本地称为 format，AIOS 按插件别名下发配置。调用方还需在本地声明实际消费的服务契约。入口可以是对方已经安装的插件标识。

```json
{
  "id": "control",
  "rows": [
    {
      "id": "edge",
      "name": "aios-compat5/dial",
      "config": {
        "driver": {
          "address": "wss://edge.test:7443/rutis",
          "ca": "identity/ca.der",
          "token_file": "identity/secret",
          "plugins": {"format": "paint"}
        }
      }
    },
    {"id": "display", "name": "edge:format", "config": "blue"}
  ]
}
```

- 监听方使用 aios-compat5/listen，地址的主机部分填写绑定 IP。将 ca 换为 chain 证书路径数组及 key 私钥路径，均为 DER 文件。拨号方可用 server 明确预期的证书名，例如连接 IP 地址时校验 edge.test。
- 每条连接独立配置本地凭据文件，限制文件读取权限。地址必须明确端口，禁止在地址中包含凭据或查询参数。ws 仅接受回环 IP。wss 使用 TLS 1.3 及 Bearer 认证，子协议为 rutis.5。原生 AIOS 的双向证书认证另见[节点协议](../../docs/ctx-sdk/node-link.md)。
- 本地授权给对端的插件写在连接行 config.allow 中。driver.plugins 是本端可以请求对方运行的别名映射。两种权限各自配置。
- 收到插件装配回执时，远端服务可能尚未注册。可用 Node::watch 等待目标服务出现，并按 epoch 和 lease 区分重连和替换。见[完整互调与撤回示例](tests/peer.rs)。

## 验证和边界

在源码树或含适配器的离线包根目录运行。在 Unix 上，TLS 用例使用 OpenSSL 临时生成证书。

```sh
cargo test --offline --locked --manifest-path bridge/compat5/Cargo.toml
```

默认测试以两个独立的 AIOS 端点验证 WS、WSS、反向调用、配置失败回滚、旧句柄撤回、重复连接和卸载。另有一个默认忽略的外部端点测试，供已经部署兼容对端的团队按需使用。需指定 AIOS_TEST_WS 和 AIOS_TEST_TOKEN_FILE，可选 AIOS_TEST_CA、AIOS_TEST_PLUGIN、AIOS_TEST_LISTEN 与 AIOS_TEST_ROLLBACK。对端契约和测试数据见 [peer.rs](tests/peer.rs)。

只映射 JSON 数据、服务方法、调用所需的引用与异步返回值，以及装配、更新和撤回。每个服务名使用一个未命名的主版本。原生节点的事件转发、命名实例及多主版本选择不经此适配器映射。插件二进制、任意远端对象、二进制分块和非 JSON 类型均不在互通范围。
