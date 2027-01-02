# context-env-exporter 适配记录

**大白话：插件想在命令子进程里注入 `AIOS_SESSION_ID` 和 `AIOS_SESSION_KEY`，但当前 DSH 只有受管的 `DSH_*` 环境接缝，没有这两个变量的等价入口。**

## 结论

**当前版本尚未适配核心行为：当前宿主缺少允许 AIOS_* 的执行环境贡献契约；已用外部原版插件验证为显式装配失败，不伪造环境变量。**

## 原插件需要的能力

- `resolve_exec_env`：在工具执行前返回 `AIOS_SESSION_ID`、`AIOS_SESSION_KEY` 环境映射。
- `subagent_spawned` / `subagent_ended`：维护父子 Session Key 缓存。
- `api.logger`：输出诊断日志。

原插件只返回环境映射，并不直接写 `process.env`。

## 当前能复用的部分

- 原插件默认导出、注册函数和 `api.logger` 可以加载。
- A 侧能够登记三个 Hook 并持有原回调。
- 已有子进程、Session 和工具生命周期可以作为后续契约的输入。

## 当前版本尚未适配的原因

1. **缺少 `resolve_exec_env` 对应的 DSH/Rust 版本化契约。** 当前 B 的 Hook 桥没有这个事件的映射，因此配置阶段明确报错。
2. DSH 现有 `shellEnv` 是受管 Shell 环境注册表，只允许 `DSH_*` 命名空间；不能直接声明插件要求的 `AIOS_SESSION_ID/AIOS_SESSION_KEY`。
3. DSH `tools/pre-execute` 明确禁止参数改写，不能通过偷偷修改 Bash 命令或冻结参数来模拟环境解析。
4. 直接用另一段代码替换 Bash 执行器会丢失 DSH 原生持久 Shell、后台任务、取消、审计和沙箱语义，因此没有采用这种“看起来能跑”的绕行。
5. `subagent_spawned/subagent_ended` 也尚未建立保留父子身份和缓存清理时序的专属映射。

## 实际反例验证

测试从 `AIOS_OPENCLAW_PLUGIN_ROOT/context-env-exporter` 加载声明的 `dist/index.js`，启动官方 Web B 和 Rust 控制面。预期在配置真实 Hook 时收到包含 `resolve_exec_env` 和 `no versioned DSH mapping` 的错误；失败后 interop socket 全部清理。测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用或功能通过。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test context-env-exporter \
  resolve_exec_env_fails_explicitly_without_an_environment_contract \
  -- --ignored --nocapture
```

## 重新开放该适配所需条件

需要在 DSH 后端或 Rust 控制面增加一个**明确授权的执行环境贡献契约**：输入包含真实 Agent/Session/工具身份，输出允许的环境键值，并在 Shell 创建子进程时原生合并。仅增加一个同名通知事件不构成适配完成。
