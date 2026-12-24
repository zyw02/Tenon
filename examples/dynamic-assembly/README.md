# 动态装配与在线替换

`welcome` 插件依赖 `greeting` 服务。先装入调用方，再装入服务提供方，随后在线切换实现。整个过程使用同一个 `plugin-host` 进程。

## 运行

使用 64 位 GNU/Linux、Rust 1.98.1、系统链接器和 Python 3.9 或更高版本。在源码根目录执行

```sh
cargo fetch --locked
python3 -B examples/dynamic-assembly/run.py
```

示例脚本为三份本地示例源码准备临时运行目录，只在该目录内批准并装入生成的动态库。退出后自动清理。实际交付时由受信任的审核方独立核对制品摘要，详见[构建与安装](../../docs/ctx-sdk/handbook-runtime.md#6-配置并安装插件)。

## 观察结果

| 控制台操作 | 预期结果 |
|---|---|
| `load welcome` 后执行 `services` | 缺少必需依赖，服务列表为空。 |
| `load greeting-v1` 后执行 `call welcome render "Ada"` | 依赖就绪，返回 `Hello, Ada!`。 |
| `load greeting-v2` 后调用同一方法 | 返回 `你好，Ada！`。调用方的实例编号与动态库映射保持不变。 |
| `remove greeting` 后执行 `services` | 提供方撤回，依赖它的调用方自动停用。 |
| 重新装入 `greeting-v1` | 调用方恢复，再次返回 `Hello, Ada!`。 |
| `stop` | 宿主退出，插件动态库映射数归零。 |

手动操作可执行 `python3 -B examples/dynamic-assembly/run.py --interactive`，逐行输入[控制台命令](commands.txt)。`status` 可查看宿主 PID、已选插件与映射记录。

## 文件与职责

| 文件 | 作用 |
|---|---|
| [profile.json](profile.json) | 允许装入两个插件。两项均设为 `disabled: true`，启动时留空，按命令启用。 |
| [welcome.rs](welcome.rs) | 声明 `inject(GreetingService)`，由 `ctx.greeting().greet(name)` 调用当前实现。 |
| [原实现](../greeting-plugin/src/lib.rs) 和 [greeting_v2.rs](greeting_v2.rs) | 使用相同插件 ID 和[服务契约](../greeting-plugin/src/api.rs)，分别构建为 `greeting-v1` 和 `greeting-v2`。 |
| [run.py](run.py) | 复用 SDK 构建工具，向标准宿主发送命令并检查结果。插件调用由 Rust 宿主在进程内完成。 |
