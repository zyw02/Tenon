# 编写第一个服务插件

`greeting` 接收姓名并返回问候语。插件只依赖 `plugin-sdk`，由宿主调用 `apply` 注册服务。

| 文件 | 作用 |
|---|---|
| [src/api.rs](src/api.rs) | 用 `#[service]` 定义服务键、接口版本和 `greet` 方法。调用方和提供方只共享这个接口。 |
| [src/lib.rs](src/lib.rs) | 实现 `Greeting`，用 `#[plugin]` 声明所提供的服务，在 `apply` 中通过 `ctx.provide` 注册实现。 |
| [tests/greeting.rs](tests/greeting.rs) | 在测试进程中启用插件，核对调用结果，再撤销装配并检查服务已经撤回。 |

在仓库根目录运行

```sh
cargo test --locked -p greeting-plugin
```

`publish_call_and_withdraw` 通过表示返回值为 `Hello, Ada!`，撤回后无法再获取服务。

[动态装配示例](../dynamic-assembly/README.md)会把这里的 `src/lib.rs` 原样编译为 Rust 动态库，在运行中切换服务实现。
