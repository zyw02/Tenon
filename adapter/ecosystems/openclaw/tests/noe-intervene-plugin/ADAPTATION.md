# noe-intervene-plugin 适配记录

## 结论

**manifest 可解析，但停在未改写的绝对路径 import；插件能力均未运行，不能宣称已适配或兼容。**

共同前提：通过 `AIOS_OPENCLAW_PLUGIN_ROOT` 读取外部原版插件，不修改原源码、不复制插件。

## 已加载/已验证

- manifest 的 BOM 可正常解析。
- 测试 `noe_intervene_absolute_import_is_not_rewritten` 实际运行，观察到的预期失败包含原源码绝对路径 import `/home/cosightprodata/extensions/noe-websocket-channel/index.js`，且失败后 interop socket 已清理。

## 依赖阻塞

- 无（加载阶段即停在原源码绝对路径 import，目标文件不存在）。

## 缺失契约

- 不自动改写该绝对 import 路径，也没有对应的主机路径映射/重写契约。

## 未验证

- 其 Hook、日志、DAG abort 文件和 MSB 请求均未运行、未验证。
- 未运行真实外部服务/API。

## 实际反例验证

需设置 `AIOS_OPENCLAW_PLUGIN_ROOT` 指向外部原版插件根目录。13 个 ignored 测试以 `--test-threads=1` 顺序实际运行通过；本插件对应命令：

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
cargo test --manifest-path adapter/ecosystems/openclaw/Cargo.toml --test plugin-admission noe_intervene_absolute_import_is_not_rewritten -- --ignored --nocapture
```

测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用。
