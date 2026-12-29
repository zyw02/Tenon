# a2a-gateway 适配记录

## 结论

**当前仅验证到依赖解析失败，尚未进入语义适配；不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 能够定位外部原版插件并进入加载流程。
- 测试 `a2a_gateway_dependencies_are_explicit` 实际运行，观察到的预期失败包含 `@a2a-js/sdk`，且失败后 interop socket 已清理。

## 依赖阻塞

- pinned OpenClaw release 中缺少插件已声明的 `@a2a-js/sdk`；`@grpc/grpc-js`、`uuid` 等依赖同样未安装，因此停在依赖解析阶段。

## 缺失契约

- 尚未进入宿主 API 语义边界；`api.on`、`registerGatewayMethod`、`registerTool`、`registerService` 的语义适配均未开始。
- 不能在依赖失败的基础上把业务 API 说成已验证可适配或已证明不可适配。

## 未验证

- Gateway、HTTP、gRPC、工具和服务均未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission a2a_gateway_dependencies_are_explicit -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
