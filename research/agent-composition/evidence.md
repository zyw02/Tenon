# DSH、VS Code 与 Codex 的装配方式

[设计建议](README.md)　·　[架构图](architecture.html)　·　[离线校验](verify.py)

## DSH 如何区分产品配置和智能体配置

选取与 AIOS 适配验证一致的 DeepSeek Harness 0.2.2-rc.5，源码标签对应提交 `9c2670d3bce5275e0d1610272958121af87787bb`。在隔离的 DSH_HOME 中使用发行包与 Node.js 24.22.1，分别执行 `dsh --profile <name> --dump-config`。下表记录展开后的顶层声明，包含条件项、组和已禁用项，不能据此推算活跃插件数或进程数。[配置清单](results/dsh-profiles.json)

| Profile | 默认 Bundle，按应用顺序 | 顶层声明 | 声明的 Agent Preset |
| --- | --- | ---: | --- |
| web | base、web-app | 202 | standard、ptc、minimal、cordis |
| sdk | base、sdk-app | 115 | 无 |
| headless | base、headless | 101 | 无 |
| acp | base、acp-app | 101 | 无 |
| sdk-minimal | sdk-minimal | 37 | 无 |

- [Profile 模板](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/util/official-bundles/src/bundles.ts#L10-L26)决定有序组合包列表。[启动器](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/boot/app-boot/src/profile.ts#L1-L20)应用 Bundle 补丁和覆盖项。声明顺序影响配置覆盖，运行时依赖服务的可用性决定激活。
- [base](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/bundle/base/cordis.patch.yml)声明会话、模型、工具、执行器和 Loop 等公共组件。[Web 组合包](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/bundle/web-app/package.json#L49-L57)加载四份 Preset。[Web 补丁](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/bundle/web-app/cordis.patch.yml#L517-L625)禁用若干宿主级工具和 Skill 来源，并引入 Preset 注册表。
- [standard](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/bundle/web-app/presets/standard.patch.yml)有 23 项直接子声明，[minimal](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/bundle/web-app/presets/minimal.patch.yml)有 4 项。分组下还可有多层子插件。Web 中的 minimal Preset 和独立的 sdk-minimal Profile 处于不同层次。
- [Preset 注册表](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/preset/agent-preset-registry/src/index.ts#L96-L169)保留代际和引用计数。[绑定与释放](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/preset/agent-preset-registry/src/index.ts#L245-L305)通过作用域父链接完成。现有 Agent 可保留原组合。[共享 Loop 及恢复边界](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/preset/agent-preset-registry/README.zh.md#L56-L63)说明，重启后按会话保存的 Preset ID 重新解析当前定义。
- [创造模式与组合包](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/preset/agent-preset-registry/README.zh.md#L46-L48)允许通过对话编写 Preset 补丁。[持久化插件配置](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/docs/user/develop/practice/dynamic-cordis.zh.md#L5-L15)作用于当前 Profile，可影响共用该配置的会话。DSH 区分已保存、已生效与需要重启的变更。其[源码和配置热重载](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/boot/hmr/README.zh.md#L10-L12)由独立插件负责。

## VS Code 如何管理大量扩展

使用 VS Code Desktop 1.150.0，提交 `c1c08d4bc39acf595a956a93846b9cd257d466af`，在本地普通窗口加载 1,000 个独立编写的测试扩展。每个扩展贡献一条命令，激活时登记命令并写入进程号。每个命令返回扩展标识和实际执行进程号。测试驱动不计入 1,000 个扩展。复测结果与首轮一致。

| 运行方式 | 执行前激活数 | 执行首条命令后 | 全部调用后 | 实际执行测试扩展的宿主 |
| --- | ---: | ---: | ---: | --- |
| 默认分配　[首次](results/vscode-default.json) · [复测](results/vscode-default-2.json) | 0 | 1 | 1,000 | 1 个，承载 1,000 个扩展 |
| 100 个指定相同的非默认分组　[首次](results/vscode-affinity.json) · [复测](results/vscode-affinity-2.json) | 0 | 1 | 1,000 | 2 个，分别承载 900 和 100 个扩展 |

[扩展清单与激活](https://code.visualstudio.com/api/get-started/extension-anatomy)允许先声明贡献，再在[激活事件](https://code.visualstudio.com/api/references/activation-events)到达时运行代码。[运行位置](https://code.visualstudio.com/api/advanced-topics/extension-host)可为本地、远程或 Web。该版源码按[依赖和分组配置](https://github.com/microsoft/vscode/blob/c1c08d4bc39acf595a956a93846b9cd257d466af/src/vs/workbench/services/extensions/common/extensionRunningLocationTracker.ts#L103-L214)确定归属，[按运行位置创建宿主](https://github.com/microsoft/vscode/blob/c1c08d4bc39acf595a956a93846b9cd257d466af/src/vs/workbench/services/extensions/common/abstractExtensionService.ts#L822-L850)。本次第二组使用实验性配置 `extensions.experimental.affinity`。使用普通窗口是因为扩展开发模式会忽略此配置。

**共享宿主不等于任意代码都可在线卸载。** [canRemoveExtension](https://github.com/microsoft/vscode/blob/c1c08d4bc39acf595a956a93846b9cd257d466af/src/vs/workbench/services/extensions/common/abstractExtensionService.ts#L391-L404)拒绝直接移除已经开始激活的扩展。[语言服务器](https://code.visualstudio.com/api/language-extensions/language-server-extension-guide)等独立服务可能另起进程。这里统计承载样例扩展的宿主，未把编辑器主进程、渲染进程和其他辅助进程算入。

## Codex 如何区分插件包、服务和运行实例

使用官方 Codex CLI 0.177.3 自带的 Rust app-server，创建本地临时插件市场，禁用外网，不登录、不调用模型。调用标准插件安装与查询接口，直接调用本地测试 MCP 工具。两次独立试验结果一致。[第一组](results/codex-1.json)　·　[第二组](results/codex-2.json)

| 测量对象 | 结果 |
| --- | --- |
| 100 个只含 SKILL.md 的插件 | 全部启用，技能目录返回 100 项。加载后及启动空会话后，均未观察到常驻插件子进程 |
| 再安装 1 个声明两个本地 stdio MCP 服务的插件 | 每个服务提供 16 个工具。同一独立会话的 32 次工具调用由两个服务进程处理 |
| 保持同一插件和工具数量，重新启动 app-server，依次创建并保留 1、2、3 个独立会话 | 实际处理过调用并仍存活的 MCP 进程分别为 2、4、6 个。每个会话都调用了全部 32 个工具 |

**计数方法。** 每次工具调用返回进程号，测试核对服务端日志和 Linux 进程树。计数排除独立的服务发现进程、已退出进程和 app-server 自身。第二阶段直接调用工具，避免把额外的目录探测当成业务连接。这里测的是本机 stdio 服务与新建的顶层会话，并未覆盖全部运行模式。技能中如果带有脚本，执行脚本的成本另算。

- [插件清单](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/plugin/src/manifest.rs#L17-L38)可分别描述技能、MCP 服务、应用和 Hook。[技能加载](https://developers.openai.com/codex/skills/)按需要提供内容。声明技能不要求独立进程。
- [内置工具装配](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/core/src/tools/spec_plan.rs#L1505-L1517)按配置登记计划工具等处理器。[工具注册表](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/core/src/tools/registry.rs#L533-L567)用 Rust 对象保存处理器。[动态工具调用](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/core/src/tools/handlers/dynamic.rs#L298-L350)可按调用 ID 登记等待项，发出请求后等待响应或取消。三者都没有要求给每个工具分配一个常驻进程。工具真正执行时仍可能启动命令或访问外部服务。
- [stdio 服务启动器](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/rmcp-client/src/stdio_server_launcher.rs#L1-L16)负责启动配置的命令。[会话 MCP 运行时](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/core/src/session/mcp_runtime.rs)处理会话可用的服务和配置刷新。[HTTP 客户端](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/rmcp-client/src/rmcp_client.rs)连接已有服务。[命令型 Hook](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/hooks/src/engine/command_runner.rs#L281-L307)可在触发时启动外部命令。
- 同一发行包另有[实验性 UI 插件进程](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/plugin-host/src/lib.rs)，[按实例 ID 路由请求并限制并发实例数](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/code-mode-runtime/src/ui/workers.rs#L78-L170)。直接调用该辅助程序，在一个进程内初始化 32 个 JavaScript 实例，满额时新增实例被关闭。释放其中 1 个后创建新实例，其余 31 个实例的计数连续。[试验一](results/codex-ui-1.json)　·　[试验二](results/codex-ui-2.json)。该上限只适用于这个辅助程序。普通市场插件没有统一的 32 个限制。

## 如何复核

在本目录运行 `python3 -B verify.py` 可离线复核所有归档。测试源程序保留在本目录。主机为 x86_64 GNU/Linux，进程在一次性环境运行，测试目录与用户工作目录分离。

- [DSH 数据提取](summarize_dsh.py)读取五个 Profile 的输出和各自生成的 package.json。用 PyYAML BaseLoader 读取声明，保持条件表达式为文本，不执行代码。
- [VS Code 驱动](vscode_probe.py)的参数依次为新测试目录、扩展数、分组扩展数。两组分别使用 `default 1000 0` 和 `affinity 1000 100`。通过 Xvfb 启动正常窗口，指定测试目录下的 user、extensions、workspace。采用官方 Linux x64 发行包，校验 SHA-256 后临时解压，略去与试验无关的内置 Copilot 目录和 TypeScript 语言包中的 TypeScript 依赖。仅测自建命令扩展的激活和分配。
- [Codex 驱动](codex_probe.py)使用独立 HOME、CODEX_HOME 及本地市场，参数为新测试目录和 100。[测试 MCP 服务](codex_mcp.py)仅回传工具名、服务 ID 与进程号。[UI 测试](codex_ui_probe.py)只加载自建计数函数。

以下命令用于已装好相应版本的隔离测试环境。从本目录运行，保持 HOME 独立。将 VSCODE_DESKTOP 指向 Linux 发行包顶层的 code 可执行文件，使用普通用户运行。Codex 测试需要将官方发行包的 `codex` 与 `codex-code-mode-host` 加入 PATH。

```bash
set -eu
lab=$(mktemp -d)
mkdir -p "$lab/dsh/home"
for profile in web headless sdk sdk-minimal acp; do
    DSH_HOME="$lab/dsh/home" dsh --profile "$profile" --dump-config > "$lab/dsh/$profile.out"
done
python3 -B summarize_dsh.py "$lab/dsh" "$lab/dsh-profiles.json"
for count in 0 100; do
    dir="$lab/vscode-$count"
    python3 -B vscode_probe.py "$dir" 1000 "$count"
    xvfb-run -a "$VSCODE_DESKTOP" --disable-gpu --user-data-dir "$dir/user" --extensions-dir "$dir/extensions" "$dir/workspace"
done
python3 -B codex_probe.py "$lab/codex" 100
python3 -B codex_ui_probe.py "$lab/ui.json"
```

VS Code 的测试驱动会在完成后自动退出并写入各自的 `result.json`。Codex 的进程与会话记录在 `codex/report.json`。原始进程号每次运行都会变化，比较时按进程归属和数量判断。
