# noe-websocket-channel 适配记录

**大白话：未声明的 `ws` 可以通过显式许可补上，但当前宿主仍没有实现 `registerHttpRoute`、HTTP upgrade 和 service 生命周期，WebSocket Channel 仍不能使用。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 结论

**当前版本默认仍因未声明的 `ws` 依赖明确失败，未做静默替换；显式许可 `ws` 后只能越过加载到达当前未实现的 `registerHttpRoute`，WebSocket upgrade/service 生命周期未实现、未验证，不能宣称兼容。**

## 已加载/已验证

- 能够定位外部原版插件并进入加载流程。
- 第一轮默认测试 `noe_websocket_undeclared_ws_is_not_silently_substituted` 实际运行，观察到的预期失败包含 `ws`，且失败后 interop socket 已清理。
- 第二轮设置 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 后，测试 `noe_websocket_with_explicit_ws_reaches_http_route_boundary` 实际顺序运行通过，到达当前未实现的 `registerHttpRoute`，且失败后 interop socket 已清理。
- 第二轮只证明测试操作者显式补依赖后能够越过加载，不代表 WebSocket upgrade、service 或 Channel 功能可用。

## 依赖阻塞与 HTTP 路由边界

- 第一轮默认环境中，源码 `import ws`，但 `package.json` 未声明该依赖，本地也未安装 `ws`。
- 虽然 pinned OpenClaw release 中存在 `ws`，但未声明依赖不得静默回退，因此默认明确失败。
- 显式 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 只是测试操作者的显式准入，不是静默替换或默认行为。
- 越过加载后，当前宿主没有实现 `registerHttpRoute`。

## 缺失契约

- 当前宿主缺少 `registerHttpRoute` 的真实适配。
- 尚未进入宿主语义边界；HTTP upgrade、`registerService`、连接表均未适配。
- 显式 `ws` 准入只解决加载依赖，不提供 WebSocket upgrade 或 service 生命周期。

## 未验证

- routes、upgrade、`registerService` 与连接表行为均未运行、未验证。
- 未运行真实外部服务/API；不能把依赖失败或显式准入边界说成业务 API 已证明不可适配。
- 两轮测试通过都只表示观察到了预期边界且资源清理完成，不表示插件功能通过。

## 实际反例验证

### 第一轮默认失败

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission noe_websocket_undeclared_ws_is_not_silently_substituted -- --ignored --nocapture
```

### 第二轮显式 ws 许可

`tests/second-pass-admission.rs` 的 6 个测试已顺序实际通过；本插件需要额外设置 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws`：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export AIOS_OPENCLAW_ALLOW_UNDECLARED=ws
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test second-pass-admission noe_websocket_with_explicit_ws_reaches_http_route_boundary -- --ignored --nocapture
```

测试通过仅表示观察到了预期边界且 socket 清理完成，不表示插件可用或 WebSocket 服务已运行。
