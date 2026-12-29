# uac-auto 适配记录

## 结论

**当前仅验证到依赖解析失败，尚未进入语义适配；不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- 能够定位外部原版插件并进入加载流程。
- 测试 `uac_auto_axios_dependency_is_explicit` 实际运行，观察到的预期失败包含 `axios`，且失败后 interop socket 已清理。

## 依赖阻塞

- 插件声明 `axios`，但 pinned OpenClaw release 中未安装，因此停在依赖解析阶段。

## 缺失契约

- 尚未进入宿主语义边界；`gateway_start`、UAC 网络访问、状态文件与定时续期均未适配。

## 未验证

- `gateway_start`、UAC 网络、状态文件与定时续期均未运行、未验证。
- 未访问真实 UAC，也未运行真实外部服务/API；不能把依赖失败说成业务 API 已证明不可适配。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission uac_auto_axios_dependency_is_explicit -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
