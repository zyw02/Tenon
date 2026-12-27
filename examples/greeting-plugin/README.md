# 编写第一个服务插件

`greeting` 接收姓名并返回问候语。先用动态库试一次热加载，再用仓库随附的示例查看同一份服务契约如何用于内置测试和独立交付。

## 创建动态库并调用

[准备运行目录](../../README.md#准备运行目录)后，在两个终端中进入同一个空目录，确保两边的 PATH 都能找到同一份 `kernel`。先在第一个终端启动开发宿主。

```sh
kernel new greeting
kernel dev greeting
```

第一个命令创建 `plugins/greeting/Cargo.toml` 和 `plugins/greeting/src/lib.rs`。第二个命令编译并加载插件，随后继续监听源码变化。保持第一个终端运行，等插件加载完成，在第二个终端调用服务。

```sh
kernel call greeting greet '"Ada"' --dev
```

结果是 `Hello, Ada!`。这里的 `--dev` 指向当前项目的开发宿主。外层单引号交给 shell 处理，里面的双引号让 `Ada` 成为 JSON 字符串。

## 服务如何注册

将下面的代码保存到刚创建的 `plugins/greeting/src/lib.rs`。等自动加载完成，再执行同一条调用命令，这次会得到 `你好，Ada！`。

```rust
use plugin_sdk::prelude::*;

#[service("greeting")]
pub trait Greeting {
    async fn greet(&self, name: String) -> Result<String>;
}

struct Chinese;

impl Greeting for Chinese {
    async fn greet(&self, name: String) -> Result<String> {
        Ok(format!("你好，{name}！"))
    }
}

#[plugin]
fn apply(ctx: _) {
    ctx.provide(GreetingService, Chinese)?;
}
```

`#[service("greeting")]` 声明服务键，版本默认是 `1.0`。SDK 为该接口生成 `GreetingService`。宿主加载动态库时调用 `apply`，入口宏从 `ctx.provide` 推导公开服务，无需在 `#[plugin]` 里重复列出。

另一插件引入同一契约后，可以用 `ctx.get(GreetingService)?` 查询当前作用域内可发现的服务。没有可用实现时返回 `None`。如果整个插件都要等问候服务上线才启动，参见[动态装配示例](../dynamic-assembly/README.md)里的 `welcome`。

在第一个终端按 Ctrl+C 停止开发宿主。

## 运行仓库随附的内置测试

下面的文件在仓库的 `examples/greeting-plugin` 目录中。这里的入口同时用于内置测试和动态库构建，因此显式写出两种模式共用的服务声明和上下文类型。

| 文件 | 作用 |
|---|---|
| [src/api.rs](src/api.rs) | 定义服务键和 `greet` 方法。`wire` 让内置模式也生成编解码器，动态库默认生成。 |
| [src/lib.rs](src/lib.rs) | 实现 `Greeting`，用 `#[plugin]` 声明所提供的服务，在 `apply` 中通过 `ctx.provide` 注册实现。 |
| [tests/greeting.rs](tests/greeting.rs) | 在测试进程中启用插件，核对调用结果，再撤销装配并检查服务已经撤回。 |

在仓库根目录运行

```sh
cargo test --locked -p greeting-plugin
```

`publish_call_and_withdraw` 通过表示返回值为 `Hello, Ada!`，撤回后无法再获取服务。

[动态装配示例](../dynamic-assembly/README.md)会把这里的 `src/lib.rs` 原样编译为 Rust 动态库，在运行中切换服务实现。
