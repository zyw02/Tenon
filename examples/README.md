# 插件开发与动态装配示例

两个示例共用同一个服务接口和一份插件实现。命令从仓库或完整源码包的根目录执行。

| 目标 | 源码入口 | 运行方式 |
|---|---|---|
| 编写插件，验证服务的注册、调用和撤回 | [greeting-plugin](greeting-plugin/README.md) | `cargo test --locked -p greeting-plugin` |
| 在同一进程中装入调用方和提供方，在线更换实现、撤回并恢复依赖 | [dynamic-assembly](dynamic-assembly/README.md) | `cargo fetch --locked` 后执行 `python3 -B examples/dynamic-assembly/run.py` |

示例未加入默认构建。执行 `cargo run --locked` 启动的底座不加载任何示例插件。

服务、事件、Hook 和作用域的完整用法见[插件开发手册](../docs/ctx-sdk/handbook-plugins.md)。
