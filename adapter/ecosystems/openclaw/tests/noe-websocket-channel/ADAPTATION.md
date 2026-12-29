# noe-websocket-channel 适配记录

## 结论

**因未声明的 `ws` 依赖明确失败，未做静默替换；WebSocket Channel 能力未适配、未验证，不能宣称兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 能够定位外部原版插件并进入加载流程。
- 测试 `noe_websocket_undeclared_ws_is_not_silently_substituted` 实际运行，观察到的预期失败包含 `ws`，且失败后 interop socket 已清理。

## 依赖阻塞

- 源码 `import ws`，但 `package.json` 未声明该依赖，本地也未安装 `ws`。
- 虽然 pinned OpenClaw release 中存在 `ws`，但未声明依赖不得静默回退，因此明确失败。

## 缺失契约

- 尚未进入宿主语义边界；routes、upgrade、`registerService`、连接表均未适配。

## 未验证

- routes、upgrade、`registerService` 与连接表行为均未运行、未验证。
- 未运行真实外部服务/API；不能把依赖失败说成业务 API 已证明不可适配。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission noe_websocket_undeclared_ws_is_not_silently_substituted -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
