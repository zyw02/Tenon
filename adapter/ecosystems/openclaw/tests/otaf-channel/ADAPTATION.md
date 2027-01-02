# otaf-channel 适配记录

**大白话：插件要接入完整的 OpenClaw Channel 消息宿主，当前 DSH Web 没有 `registerChannel` 和配套 runtime，不是只缺一个函数。**

插件 id：`otaf_channel`。

## 结论

**依赖、Channel 入口和完整注册模式已能加载；当前版本/当前宿主明确缺少并失败于未实现的 `registerChannel` 与配套 Channel runtime，Channel 能力未适配、未验证。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- SDK core 映射已生效。
- `channel-lifecycle` -> `channel-outbound` 的真实 `waitUntilAbort` 别名已生效。
- `ws` 以 ESM import 条件通过 Node 同步 resolver 从 pinned release 加载，不再误用 CommonJS 的 require 条件。
- `defineChannelPluginEntry` 返回的真实 `register` 已执行；`registerFull` 读取的 `registrationMode` 明确为 `full`。
- 测试 `otaf_channel_registration_is_not_faked` 实际运行，观察到的预期失败为未实现 `registerChannel`，且失败后 interop socket 已清理。

## 依赖阻塞

- 无（已越过依赖和入口加载，到达 Channel 注册契约边界）。

## 缺失契约

- `registerChannel` 尚未映射到 DSH/Rust 控制面。
- Channel runtime、WebSocket 服务、消息分发和停止语义均未适配。

## 未验证

- Channel 注册、runtime、WebSocket 与 ws 服务行为均未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission otaf_channel_registration_is_not_faked -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
