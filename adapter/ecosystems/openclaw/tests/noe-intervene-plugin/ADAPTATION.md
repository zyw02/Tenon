# noe-intervene-plugin 适配记录

**大白话：原绝对路径依赖可以显式解决，但当前宿主没有 `before_message_write` 的同步拦截/改写契约，所以核心 Hook 不能使用；本次还附带观察到固定日志目录的权限失败。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件；默认路径不改写原源码中的绝对 import。

## 结论

**当前版本默认仍停在未改写的绝对 import；显式别名越过加载后到达当前未映射的 `before_message_write`。本次环境中还附带观察到原插件固定日志路径因 EACCES 写入失败，但这不是测试的启动错误断言条件；Hook 业务、日志写入及其他能力均未验证，不能宣称已适配或兼容。**

## 已加载/已验证

- manifest 的 BOM 可正常解析。
- 第一轮默认测试 `noe_intervene_absolute_import_is_not_rewritten` 实际运行，观察到的预期失败包含原源码绝对路径 import `/home/cosightprodata/extensions/noe-websocket-channel/index.js`，且失败后 interop socket 已清理。
- 第二轮使用 `AIOS_OPENCLAW_MODULE_ALIASES` 把原绝对路径显式映射到外部 `noe-websocket-channel` 入口，并设置 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 后，测试 `noe_intervene_with_explicit_alias_reaches_message_write_boundary` 实际顺序运行通过，到达当前未映射的 `before_message_write`，且失败后 interop socket 已清理。
- 第二轮同时观察到原插件固定写入 `/home/noe-cosight-pro/src/logs` 因 EACCES 失败；没有修改该路径，也没有声称日志写入成功。
- 默认路径行为没有改变：不设置显式别名时仍按原绝对路径失败。

## 依赖阻塞与 Hook 边界

- 第一轮默认环境加载阶段即停在原源码绝对路径 import，目标文件不存在。
- 显式 `AIOS_OPENCLAW_MODULE_ALIASES` 与 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws` 只解决部署布局和未声明依赖准入，不是默认行为或源码改写。
- 越过加载后，当前宿主缺少 `before_message_write` 的同步拦截/改写契约。

## 缺失契约

- 当前宿主缺少 `before_message_write` 同步拦截与改写消息的契约。
- 原插件固定日志目录 `/home/noe-cosight-pro/src/logs` 在当前环境不可写（EACCES）；没有改写该路径来伪装成功。
- 没有自动改写原绝对 import 路径的默认路径映射/重写契约。

## 未验证

- 其 Hook、日志、DAG abort 文件和 MSB 请求均未运行、未验证。
- 未运行真实外部服务/API。
- 两轮测试通过都只表示观察到了预期边界且资源清理完成，不表示插件功能或日志写入通过。

## 实际反例验证

### 第一轮默认失败

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission noe_intervene_absolute_import_is_not_rewritten -- --ignored --nocapture
```

### 第二轮显式别名与 ws 许可

`tests/second-pass-admission.rs` 的 6 个测试已顺序实际通过；本插件需要按测试设置 `AIOS_OPENCLAW_MODULE_ALIASES`（将原绝对路径显式映射到外部 `noe-websocket-channel` 入口）和 `AIOS_OPENCLAW_ALLOW_UNDECLARED=ws`：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
export AIOS_OPENCLAW_MODULE_ALIASES='{"/home/cosightprodata/extensions/noe-websocket-channel/index.js":"/path/to/noe-websocket-channel/index.js"}'
export AIOS_OPENCLAW_ALLOW_UNDECLARED=ws
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test second-pass-admission noe_intervene_with_explicit_alias_reaches_message_write_boundary -- --ignored --nocapture
```

测试通过仅表示观察到了预期边界且 socket 清理完成，不表示插件可用、Hook 已运行或日志写入成功。
