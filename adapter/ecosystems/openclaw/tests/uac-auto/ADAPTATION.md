# uac-auto 适配记录

**大白话：插件要读 `api.runtime.state` 并依赖真实 UAC/Gateway，当前宿主缺少 runtime state，不能用模拟登录续期来假装可用。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 结论

**当前版本缺少 `api.runtime.state`：第一轮默认停在 `axios` 依赖解析；第二轮隔离提供 `axios` 后，原插件读取 `api.runtime.state` 时 runtime 缺失（`reading 'state'`）。真实 UAC 未访问，不能宣称已适配或兼容。**

## 已加载/已验证

- 能够定位外部原版插件并进入加载流程。
- 第一轮默认测试 `uac_auto_axios_dependency_is_explicit` 实际运行，观察到的预期失败包含 `axios`，且失败后 interop socket 已清理。
- 第二轮在隔离环境通过 `AIOS_OPENCLAW_DEPENDENCY_ROOT` 提供 `axios` 后，测试 `uac_reaches_runtime_state_after_axios_is_supplied` 实际顺序运行通过，观察到原插件读取 `api.runtime.state` 时 runtime 缺失（错误包含 `reading 'state'`），且失败后 interop socket 已清理。

## 依赖阻塞与 runtime 边界

- 第一轮默认环境中，插件声明 `axios`，但 pinned OpenClaw release 中未安装，因此停在依赖解析阶段。
- 第二轮隔离提供 `axios` 后越过依赖解析，但当前宿主没有提供 `api.runtime.state`。
- 没有伪造 runtime state，也没有以模拟登录或续期结果冒充真实 UAC 行为。

## 缺失契约

- 当前宿主缺少 `api.runtime.state` 契约。
- `gateway_start`、UAC 网络访问、状态文件与定时续期均未适配。

## 未验证

- `gateway_start`、UAC 网络、状态文件与定时续期均未运行、未验证。
- 未访问真实 UAC，也未运行真实外部服务/API；不能把依赖失败或 runtime 边界说成业务 API 已证明不可适配。

## 实际反例验证

### 第一轮默认失败

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission uac_auto_axios_dependency_is_explicit -- --ignored --nocapture
```

### 第二轮隔离提供 axios

`tests/second-pass-admission.rs` 的 6 个测试已顺序实际通过；本插件需要额外设置指向隔离 `axios` 依赖目录的 `AIOS_OPENCLAW_DEPENDENCY_ROOT`：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export AIOS_OPENCLAW_DEPENDENCY_ROOT='/path/to/isolated-deps'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test second-pass-admission uac_reaches_runtime_state_after_axios_is_supplied -- --ignored --nocapture
```

测试通过仅表示观察到了预期边界且 socket 清理完成，不表示插件可用、真实 UAC 已访问或登录续期已运行。
