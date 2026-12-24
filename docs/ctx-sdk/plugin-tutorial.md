# Rust 插件开发与 profile 装配指南

Rust 插件统一使用 `plugin-sdk`。本例将目录服务和报告插件以动态库模式交付，在同一个 `tutorial` profile 中装配。宿主启动后，先替换目录实现，再装入使用新标签服务的报告插件，最后为报告挂接和撤回预览 Hook。

| 接入场景 | 文档 |
|---|---|
| 独立交付 `.so` 并在线换版 | 本指南和[动态库接口范围](dylib-api.md) |
| 已运行的插件调用后加入的服务 | [按名发现与最小构建示例](handbook-runtime.md#已运行的插件如何调用新服务) |
| 插件与宿主一同编译 | [内置模式快速入门](quickstart.md)和[接口规范](release-api.md) |
| 接入现有 DSH JS/TS 插件 | [Cordis 兼容接口](compatibility.md) |

<!-- repository-only -->
多个进程或设备共同装配时，使用 [`aios-bridge` 的 `NodeConfig`](../../bridge/README.md)。
<!-- /repository-only -->

## 1. 准备宿主和 SDK

示例宿主的运行要求：GNU/Linux、可读的 procfs、允许从封存的 memfd 加载动态库。源码构建使用 Rust 1.98.1、系统链接器和 Python 3.9 或更高版本。插件与宿主必须使用相同的目标平台和配套工具链。以下命令在 SDK 源码根目录执行。

从源码开始时：

```sh
export PLUGIN_SDK_HOME=target/dylib-lab
cargo +1.98.1 fetch --locked --manifest-path host/Cargo.toml
python3 sdk/interop/lab.py prepare
python3 sdk/interop/lab.py sdk-id
```

`prepare` 构建宿主、SDK、共享契约和示例制品。重建会备份现有运行目录并初始化默认 profile；运行中的产品配置不要写入构建输出。若 SDK 已附带 `runtime/`，跳过构建，将 `PLUGIN_SDK_HOME` 指向 SDK 根目录下的 `runtime/`。

## 2. 服务契约与插件实现

示例的[共享契约](../../sdk/interop/contracts/src/lib.rs)已经定义 `catalog@1.0` 和 `report@1.0`。契约包维护方统一服务键、版本、方法名和数据类型。插件之间只依赖契约，不引用彼此的实现：

```text
宿主 render 42 → report.render(42) → ctx.catalog().get_label(42)
                    reports 消费 catalog         directory 提供 catalog
```

[provider 实现](../../sdk/interop/tutorial/directory.rs)通过 `#[plugin]` 生成入口和声明。`apply` 读取产品配置并登记实现，业务调用由 `impl Catalog` 处理：

```rust
#[plugin(name = "directory", provide(CatalogService), optional(ReportService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let config = ctx.config_text();
    let prefix = config.trim();
    let prefix = if prefix.is_empty() {
        "tutorial"
    } else {
        prefix
    };
    ctx.provide::<CatalogService>(Directory(prefix.to_owned()))
}
```

[报告插件 `unit-a`](../../sdk/interop/unit-a/src/lib.rs) 声明 `inject(CatalogService)` 和 `provide(ReportService)`，在 `render` 方法里通过 `ctx.catalog().get_label(id).await?` 调用目录。调用方不绑定 provider 制品名。目录的 `get_source` 方法可以用 `ctx.get(ReportService)?` 反查报告，但声明为 `optional`，不会导致两个插件互相等待启动。

若报告需要改用新服务，provider 和调用方共同定义[标签接口与预览主题](../../sdk/interop/tutorial/contract.rs)。示例宿主在装入插件时读取这些声明，无需预先编译业务接口。自定义宿主的接纳选项见[宿主装载与生命周期](dylib-api.md#4-宿主装载与生命周期)。

| 插件 | 声明与职责 |
|---|---|
| [标签服务 `labels`](../../sdk/interop/tutorial/labels.rs) | `provide(LabelStoreService)`，实现 `labels.lookup` 服务的 `lookup` 方法。 |
| [报告插件 `reporter`](../../sdk/interop/tutorial/reporter.rs) | 仍提供 `report`，改为依赖 `LabelStoreService`。在 `render` 中显式调用 `ctx.waterfall_async::<WrapReport>`，把标签查询和报告生成放在终点闭包内。 |
| [预览插件 `preview`](../../sdk/interop/tutorial/preview.rs) | 通过 `hook_phase(WrapReport, "around")` 声明阶段，在 `apply` 中调用 `ctx.on`。它可以调用 `step.next().await?` 后添加前缀，也可以直接返回，跳过标签查询。 |

报告插件不依赖预览插件。没有监听器时，`waterfall_async` 直接执行终点闭包。详见[事件与 Hook API](dylib-api.md#3-事件与-hook)。

## 3. 构建并交付制品

```sh
python3 sdk/interop/lab.py build tutorial-directory-v1 \
  --src sdk/interop/tutorial/directory.rs \
  --dist target/tutorial-dist
```

交付 `target/tutorial-dist/tutorial-directory-v1/` 整个目录，其中只有 `tutorial-directory-v1.so` 和 `plugin.json`。清单由构建工具根据插件声明生成。**插件 ID** `directory` 在源码中声明，用于依赖管理和 `remove`。**制品名** `tutorial-directory-v1` 用于版本选择、审批和 `load`。兼容的新版保持 ID 不变，使用新的制品名。

在不同机器上联调时，双方按[独立构建步骤](handbook-runtime.md#不同单位独立构建)准备 SDK 并比对 `sdk-id`。本例依赖示例契约，两端均使用完整的 `prepare`。

## 4. profile 配置与制品审批

将[教程 profile](../../sdk/interop/tutorial/profile.json)放到运行目录。以下命令应在 `prepare` 之后执行：

```sh
mkdir -p "$PLUGIN_SDK_HOME/plugins/profiles/tutorial"
cp sdk/interop/tutorial/profile.json "$PLUGIN_SDK_HOME/plugins/profiles/tutorial/profile.json"
```

`profile.json` 的顶层是 JSON 数组，每个条目对应一个插件。

| 字段 | 含义 |
|---|---|
| `id` | 插件 ID，必须与声明匹配；同一个 profile 不可重复。 |
| `name` | 启动时选用的制品名；控制台以后可 `load` 同一 ID 的其他已批准制品。 |
| `config` | 传给动态库的参数。JSON 字符串原样传入，对象、数组等序列化成 JSON 文本；插件在 `apply` 解析并校验。 |
| `disabled` | 默认 `false`。`true` 表示启动时不选用，但这个 ID 仍在 profile 的准入列表里，可以手动 `load`。 |
| `scheduling` | 产品分配的执行预算，不是插件能力声明。示例将报告插件总并发设为 1、等待队列最多 16 项、等待字节预算设为 64 KiB、时限设为 3 秒，固定一个副本。详见[并发配置](dylib.md#sdk-13-scheduling)。 |

这里 `directory` 使用刚构建的制品，`reports` 使用 `prepare` 已批准的 `unit-a`，其余插件按需手动启用。宿主按依赖装配，不按数组行顺序启动。批准前应检查制品来源、SDK 和摘要：

```sh
# 以下摘要用于已审阅的本地示例。外部交付须从独立可信的审核记录取得摘要。
APPROVED_SHA256=$(sha256sum target/tutorial-dist/tutorial-directory-v1/tutorial-directory-v1.so | awk '{print $1}')
python3 sdk/interop/lab.py --profile tutorial approve tutorial-directory-v1 \
  --dist target/tutorial-dist --sha256 "$APPROVED_SHA256"
```

`--profile` 是全局选项，置于 `approve` 或 `console` 前。进程内插件与宿主共享权限，仅加载受信代码，并限制审批记录和运行目录的写权限。

## 5. 运行时装配与换版

```sh
python3 sdk/interop/lab.py --profile tutorial console
```

按表中顺序提交命令。宿主启动时输出初始状态，随后每条命令返回一条 JSON 记录：

| 命令 | 预期结果 |
|---|---|
| `status` | `selected` 显示 `tutorial-directory-v1` 和 `unit-a`；`catalog`、`report` 均为 `true`。 |
| `render 42` | `Report/demo-42`，其中 `demo` 来自 profile 的 `config`。 |
| `source` | `AIOS`，由可选的报告服务返回。 |
| `load unit-b2`，再 `render 42` | `Report/asset-0042`。目录服务换版，报告插件实例继续运行。 |
| `load tutorial-directory-v1`，再 `render 42` | 回退到 `Report/demo-42`。回退并不撤销业务插件已经写出的外部数据。 |
| `remove directory`，再 `render 42` | `report unavailable`。`reports` 仍是选中目标，但必需依赖撤回后暂不可用。 |
| `load tutorial-directory-v1`，再 `render 42` | 报告插件自动恢复，返回 `Report/demo-42`。 |

保持控制台运行。在另一终端进入同一 SDK 根目录，将 `PLUGIN_SDK_HOME` 设为与控制台相同的运行目录。按第 4 节的审批规则构建并批准已审阅的示例插件：

```sh
for name in reporter labels preview; do
  python3 sdk/interop/lab.py build "$name-v1" --src "sdk/interop/tutorial/$name.rs" \
    --dist target/tutorial-dist || break
  digest=$(sha256sum "target/tutorial-dist/$name-v1/$name-v1.so") || break
  python3 sdk/interop/lab.py --profile tutorial approve "$name-v1" \
    --dist target/tutorial-dist --sha256 "${digest%% *}" || break
done
```

回到原控制台。`reports` 和 `reporter` 提供相同的 `report` 服务，因此先撤回原 provider，再选择新 provider。随后装入或撤回预览插件时，无需替换报告插件。

| 命令 | 预期结果 |
|---|---|
| `remove reports`，再 `load reporter-v1` | `reporter` 已选中，等待 `labels.lookup`。 |
| `load labels-v1`，再 `render 42` | 依赖就绪，自动激活 `reporter`，返回 `Report/item-42`。 |
| `load preview-v1`，再 `render 42` | 预览插件包裹原调用，返回 `Preview/Report/item-42`。 |
| `render 0` | 预览插件直接返回 `Preview/empty`，不执行标签查询。 |
| `remove preview`，再 `render 42` | 恢复为 `Report/item-42`。 |
| `render 0` | 恢复标签查询，返回 `Report/item-0`。 |
| `stop` | 退役插件后退出；示例正常停止时 `mapped` 为空。 |

`load` / `remove` 是当前进程的操作，不会写回 profile。要让新版在下次启动时生效，修改对应行的 `name`。示例宿主在 `load` 时重读该 profile，读取 ID 准入和该行的 `config`，但文件不会自动触发重装配，`scheduling` 也只在启动时应用。删除配置行不会卸载正在运行的插件；需显式 `remove`。

## 6. 故障诊断

| 现象 | 首先检查 |
|---|---|
| `unknown slot` 或 `unapproved plugin id` | profile 是否是正确的那个、运行目录是否一致，以及 `id` 是否和生成声明里的插件 ID 完全一致。 |
| 找不到 `.approved.json` | `name` 是否写成了具体制品名，而不是插件 ID；该制品是否已批准到这个运行目录。默认启用的行在启动前就要批准。 |
| `incompatible SDK or contract` | 用当前宿主配套的 SDK、目标平台和工具链重新构建，检查共享契约是否匹配。 |
| `report unavailable` | 检查 `status` 中的 `selected`、`catalog` 和 `report`。如果已选择 `reports` 但 `catalog` 为 `false`，先恢复目录服务。 |
| `incompatible plugin interface` | 同一 ID 的新制品声明须与当前宿主首次登记的声明一致。`remove` 保留已登记契约。对契约改版使用审核后的新 ID，或重启宿主，按新版契约重新装配消费者和提供者。 |
| `restart_required` / `quarantine` | 查看 `status` 的 `mapped` 和 `outstanding`。内核未能确认旧库安全退役；不要把隔离当成卸载成功。 |

[动态库模式](dylib-api.md) · [内置模式](release-api.md) · [动态库开发与交付](dylib.md)
