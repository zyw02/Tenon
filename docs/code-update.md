# 插件代码热更新

## 更新范围

`kernel` 运行在单个进程中。它调用 [Rust 动态库加载器](../native/dylib/README.md) 管理每个已加载插件的实例和代码映射。加载器按插件声明处理服务、事件和 Hook。工具、模型、会话等业务接口由提供方与调用方约定。

Rust 插件应使用与宿主配套的工具链、SDK 和 ABI 构建。仅有 `.so` 后缀不能证明兼容。原生插件与宿主共享进程，只应装载已审核并获授权的制品。需要进程隔离时可使用[跨进程装配](../bridge/README.md)。

## 发布与回退

开发机可用 `kernel new NAME --dir DIR` 在独立目录创建 Cargo 项目。部署方只需配套的[运行包和插件制品](ctx-sdk/handbook-runtime.md#独立插件仓库与运行包)。运行端无须检出底座或插件源码。

1. 批准新制品并核对摘要、接口声明、版本和授权。开启增量契约后，宿主可接收此前未预登记的能力。
2. 在候选装配中解析依赖并执行初始化。候选准备失败时撤销本次登记，保留原有服务。
3. 新版本生效后，后续调用按新绑定执行。旧版本完成已经受理的调用后进入清理流程。
4. 需要回退时，重新选择已批准的旧制品并提交装配目标。外部写入和插件的内部状态需要应用自行处理。

**多方同时更新。** 用 `kernel inspect ID` 找出当前选择，通过 `kernel plan NAME` 取得候选摘要和本次计划。核对当前值和目标值后执行 `kernel load NAME --if-plan TOKEN`。宿主在同一管理请求中检查计划并提交。选择改变后，旧计划即使指向同名制品也不能覆盖新的选择。进程重启后以 profile 为准。参见[条件换版与错误处理](ctx-sdk/handbook-runtime.md#预检并按条件换版)。

## 卸载判定

撤销服务绑定后，加载器等待旧调用、回调和受管任务结束，清理实例并检查剩余引用。只有满足卸载条件才释放代码映射。无法确认清理完成时，保留相应映射和资源记录。详细条件见[卸载规则](../native/dylib/README.md#何时可以卸载)。

## 复测

在 GNU/Linux 上，使用新建的工作目录构建不预置示例契约的宿主。以下命令验证空宿主启动、运行中新增服务、调用与撤销。

```sh
export PLUGIN_SDK_HOME="$(mktemp -d)"
cargo +1.97.1 fetch --locked --manifest-path host/Cargo.toml
cargo run --locked --bin kernel -- prepare
python3 sdk/interop/tests/commands.py
python3 sdk/interop/tests/host_entry.py
python3 sdk/interop/tests/discovery.py
python3 sdk/interop/tests/late_memory.py
python3 sdk/interop/tests/public_hooks.py
```

多插件协作、在线换版与失败回退的复测步骤见[插件联调指南](../sdk/interop/README.md)。
