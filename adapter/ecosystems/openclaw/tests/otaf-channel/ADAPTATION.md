# otaf-channel 适配记录

插件 id：`otaf_channel`。

## 结论

**部分 SDK 别名生效，但入口语义不匹配并明确失败；Channel 能力未适配、未验证，不能宣称兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- SDK core 映射已生效。
- `channel-lifecycle` -> `channel-outbound` 的真实 `waitUntilAbort` 别名已生效。
- 测试 `otaf_channel_entry_semantics_are_explicit` 实际运行，观察到的预期失败含 `register`，且失败后 interop socket 已清理。

## 依赖阻塞

- 无（已越过后到达宿主入口契约边界）。

## 缺失契约

- 当前通用 worker 要求 `definition.register`，尚未支持 `defineChannelPluginEntry` 的 Channel 入口形态。
- Channel `registerFull`、runtime、WebSocket、ws 服务均未适配。

## 未验证

- Channel 注册、runtime、WebSocket 与 ws 服务行为均未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission otaf_channel_entry_semantics_are_explicit -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
