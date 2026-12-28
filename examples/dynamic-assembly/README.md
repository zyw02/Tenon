# 动态装配与在线替换

调用方 `welcome` 依赖 `greeting` 服务。本例在一个 `kernel` 进程内先装入调用方，再装入提供方，随后切换实现、撤回服务并恢复。

如果只想修改一行问候语并立即试用，可以先用 [`kernel new` 和 `kernel dev`](../greeting-plugin/README.md#创建动态库并调用)。本例使用仓库内的独立构建产物，演示已安装的两个插件如何协作。

## 读懂调用方

[`welcome.rs`](welcome.rs) 的入口只写出启动条件。

```rust
#[plugin(name = "welcome", inject(GreetingService))]
fn apply(ctx: _) {
    ctx.provide(WelcomeService, Page)?;
}
```

`inject(GreetingService)` 让整个调用方等待问候服务就绪。宿主从 `ctx.provide` 得到它对外提供的服务。若只想在服务可用时执行一项局部功能，可以在入口中用 `ctx.inject([GreetingService], callback)`，其余功能仍能启动。

## 运行

使用 64 位 GNU/Linux、Rust 1.97.1 和系统链接器。首次从源码准备运行目录时，在仓库根目录执行以下命令。已构建的环境只需将相应运行目录加入 PATH。

```sh
cargo fetch --locked
cargo run --locked --bin kernel -- prepare
export PATH="$PWD/target/kernel:$PATH"
```

导入示例配置，分别编译调用方和提供方的两个版本。每个构建目录都包含一个动态库和一份 `plugin.json`。

```sh
kernel profile demo --file examples/dynamic-assembly/profile.json
kernel build welcome --src examples/dynamic-assembly/welcome.rs
kernel build greeting-v1 --src examples/greeting-plugin/src/lib.rs
kernel build greeting-v2 --src examples/dynamic-assembly/greeting_v2.rs
```

下列摘要计算仅用于已在本地审阅并自行编译的示例。接收外部插件时，必须从可信审核记录中独立取得摘要。

```sh
for name in welcome greeting-v1 greeting-v2; do
  digest=$(sha256sum "dist/$name/$name.so") || break
  kernel install "$name" --profile demo --sha256 "${digest%% *}" || break
done
kernel console --profile demo < examples/dynamic-assembly/commands.txt
```

要逐条执行，可启动 `kernel console --profile demo` 并输入[控制台命令](commands.txt)。也可启动 `kernel serve --profile demo`，在另一终端使用 `kernel load welcome --profile demo` 等命令。命令行中用单引号保护 JSON，例如 `kernel call welcome render '"Ada"' --profile demo`。

## 观察结果

| 控制台操作 | 预期结果 |
|---|---|
| `load welcome` 后执行 `services` | 缺少必需依赖，服务列表为空。 |
| `load greeting-v1` 后执行 `call welcome render "Ada"` | 依赖就绪，返回 `Hello, Ada!`。 |
| `load greeting-v2` 后调用同一方法 | 返回 `你好，Ada！`。调用方的实例编号与动态库映射保持不变。 |
| `remove greeting` 后执行 `services` | 提供方撤回，依赖它的调用方自动停用。 |
| 重新装入 `greeting-v1` | 调用方恢复，再次返回 `Hello, Ada!`。 |
| `stop` | 宿主退出，插件动态库映射数归零。 |

使用 `status` 核对底座 PID、已选插件与映射记录。`greeting-v1` 和 `greeting-v2` 是交付包名。两个版本使用相同的插件 ID `greeting` 和同一份服务契约，所以换版时只需加载新包，撤回时使用插件 ID。

## 文件与职责

| 文件 | 作用 |
|---|---|
| [profile.json](profile.json) | 允许装入两个插件。两项均设为 `disabled: true`，启动时留空，按命令启用。 |
| [welcome.rs](welcome.rs) | 声明 `inject(GreetingService)`，由 `ctx.greeting().greet(name)` 调用当前实现。 |
| [原实现](../greeting-plugin/src/lib.rs) 和 [greeting_v2.rs](greeting_v2.rs) | 使用相同插件 ID。原实现与调用方共享[服务契约](../greeting-plugin/src/api.rs)，新实现从公开方法推导出相同契约。两个版本分别构建为 `greeting-v1` 和 `greeting-v2`。 |
| [命令清单](commands.txt) | 通过标准输入重放装配、服务调用、在线换版与卸载。 |
