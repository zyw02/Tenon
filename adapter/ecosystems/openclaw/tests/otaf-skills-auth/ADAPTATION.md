# otaf-skills-auth 适配记录

**大白话：插件想在技能交给模型前按权限删减，但当前宿主只有 Skill 变化通知，没有解析前的过滤决策入口。**

## 结论

**当前版本尚未适配核心的 Skill 鉴权过滤；真实依赖已能加载，但当前宿主缺少 `before_skills_resolve` 对应的过滤/拒绝契约。**

## 已完成的加载工作

- 读取外部原版 `dist/index.js`。
- 原插件声明的 `lru-cache` 在插件目录中没有安装；适配器在默认解析失败后，从 pinned OpenClaw release 解析该已声明依赖。
- 此类回退只允许 `dependencies/optionalDependencies` 中明确声明的包，并记录在 worker 的 `dependencyFallbacks` 快照中。
- `module.registerHooks` 的 resolver 保持同步；Node 24 的同步 hook 不使用 async 返回。
- 原插件的 logger、subagent_spawned 和 subagent_ended 有通用登记/生命周期入口。

## 核心能力为什么尚未适配

原插件通过 `before_skills_resolve`：

1. 读取每个 Skill 的 SKILL.md operation codes；
2. 请求真实 TrustProxy 权限服务；
3. 返回 `filteredSkills` 或 `rejectAll`；
4. 直接改变本轮可用 Skill 集合。

当前 DSH SkillRegistry 有 `skills/change` 通知和 Provider 注册，但适配层没有“在 Skill 解析前异步过滤/拒绝”的版本化契约。普通 `skills/change` 既不能拦截，也不能返回过滤结果。Rust 底座同样没有这套 OpenClaw 专用返回结构。

因此当前配置阶段明确拒绝 `before_skills_resolve`，不假装所有 Skill 已鉴权，也不默认放行后声称成功。

## 实际反例验证

测试只有在真实 `lru-cache` 已成功解析后，才会到达并断言 `before_skills_resolve` 的明确错误；若依赖缺失导致 `Cannot find package`，测试反而失败。启动失败后 socket 全部清理。测试通过仅表示观察到了预期失败且 socket 清理完成，不表示插件可用或功能通过。

```sh
export AIOS_OPENCLAW_PLUGIN_ROOT='/path/to/openclaw插件'
unset RUSTUP_TOOLCHAIN
CARGO_INCREMENTAL=0 cargo test \
  --manifest-path adapter/ecosystems/openclaw/Cargo.toml \
  --test otaf-skills-auth \
  skill_auth_fails_at_the_missing_filter_contract_after_real_dependency_loading \
  -- --ignored --nocapture
```

## 重新开放所需条件

需要一个 Skill 解析前的异步 waterfall/决策契约，保留 Skill 身份、真实 Session/子代理映射、`filteredSkills/rejectAll`、错误策略和撤销路径。真实 TrustProxy 测试还必须单独 opt-in；不能用固定授权结果替代。
