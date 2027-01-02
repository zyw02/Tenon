# a2a-gateway 适配记录

**大白话：依赖可以补齐，但当前 pinned SDK 没有插件需要的审批 Gateway 函数，无法安全执行该调用，Gateway 业务仍不能使用。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 结论

**当前版本缺少审批 Gateway 契约：第一轮默认停在依赖解析；第二轮在 `/tmp` 隔离补齐原声明依赖后，停在当前 pinned SDK 不提供的 `withOperatorApprovalsGatewayClient`，Gateway 业务仍未运行。不能宣称已适配或兼容。**

## 已加载/已验证

- 能够定位外部原版插件并进入加载流程。
- 第一轮默认测试 `a2a_gateway_dependencies_are_explicit` 实际运行，观察到的预期失败包含 `@a2a-js/sdk`，且失败后 interop socket 已清理。
- 第二轮在 `/tmp` 隔离安装原插件声明的依赖，并通过 `AIOS_OPENCLAW_DEPENDENCY_ROOT` 指定该目录后，测试 `a2a_reaches_its_custom_gateway_sdk_boundary` 实际顺序运行通过。
- 第二轮观察到：当前 pinned SDK 不提供原插件自定义声明的 `withOperatorApprovalsGatewayClient`，启动在该 SDK 边界明确失败，且失败后 interop socket 已清理。

## 依赖阻塞与 SDK 契约边界

- 第一轮默认环境中，pinned OpenClaw release 缺少插件已声明的 `@a2a-js/sdk`；`@grpc/grpc-js`、`uuid` 等依赖同样未安装，因此默认停在依赖解析阶段。
- 第二轮隔离补齐依赖后可以越过依赖解析，但当前 pinned SDK 没有原插件需要的 `withOperatorApprovalsGatewayClient`。
- `createOperatorApprovalsGatewayClient` 不是同签名等价物，没有用它替换，也没有伪造审批 Gateway 调用。

## 缺失契约

- 当前 pinned SDK 缺少 `withOperatorApprovalsGatewayClient` 对应的审批 Gateway 函数契约。
- 尚未进入宿主 API 语义边界；`api.on`、`registerGatewayMethod`、`registerTool`、`registerService` 的语义适配均未开始。
- 不能把第一轮依赖失败或第二轮 SDK 边界失败说成业务 API 已证明可适配或永久不可适配。

## 未验证

- Gateway、HTTP、gRPC、工具和服务业务均未运行、未验证。
- 未运行真实外部服务/API。
- 两轮测试通过都只表示观察到了预期边界且资源清理完成，不表示插件功能通过。

## 实际反例验证

### 第一轮默认失败

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission a2a_gateway_dependencies_are_explicit -- --ignored --nocapture
```

### 第二轮隔离补依赖

`tests/second-pass-admission.rs` 的 6 个测试已顺序实际通过；本插件需要额外设置指向 `/tmp` 隔离依赖目录的 `AIOS_OPENCLAW_DEPENDENCY_ROOT`：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export AIOS_OPENCLAW_DEPENDENCY_ROOT='/path/to/isolated-deps'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test second-pass-admission a2a_reaches_its_custom_gateway_sdk_boundary -- --ignored --nocapture
```

测试通过仅表示观察到了预期边界且 socket 清理完成，不表示插件可用或 Gateway 业务已运行。
