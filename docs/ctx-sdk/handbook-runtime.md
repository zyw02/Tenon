# 构建、加载与更新插件

用 `kernel` 创建、调试和交付动态库插件。带 `kernel` 前缀的命令在系统终端执行，控制台内直接输入 `load`、`call` 等指令。

## 5. 构建插件

### 本地开发与热加载

将配套的 `kernel` 加入 `PATH`，在项目根目录创建一个问候服务。还没有 SDK 时，先按[准备构建环境](#准备构建环境)生成运行目录。

```sh
kernel new greeting
kernel dev greeting
```

`new` 在 `plugins/greeting/` 创建 Cargo 项目。`dev` 启动临时宿主，自动编译并装入插件。它会自动批准和运行本地代码，**只在信任插件源码、构建脚本和依赖时使用**。

保持第一个终端运行。另开终端，进入同一目录并使用同一份 SDK。等 `kernel services --dev` 列出 `greeting` 后，调用它的 `greet` 方法。

```sh
kernel call greeting greet '"Ada"' --dev
```

首次返回 `{"result":"Hello, Ada!"}`。把 `plugins/greeting/src/lib.rs` 里的 `"Hello"` 改为 `"Hi"` 并保存。等第一个终端报告重新装入后，再执行同一条命令，结果变为 `{"result":"Hi, Ada!"}`。用 `kernel stop --dev` 或在第一个终端按 Ctrl+C 退出。

### 同时调试多个插件

已有 `plugins/reader` 和 `plugins/memory` 两个项目时，运行 `kernel dev reader memory`。两个插件在同一临时宿主中运行，可以按各自的作用域发现服务。保存源码后，`dev` 只重建受改动影响的插件。

把 `--src FILE` 和 `--config JSON` 写在对应的插件名之后、下一个插件名之前。例如，`kernel dev greeting --config '{"prefix":"Hi"}' memory` 只给 `greeting` 传入配置。

也可以在 SDK 源码根目录直接试用[记忆召回示例](#动态启停记忆召回)。启动前先退出上一个开发会话。

```sh
kernel dev reader --src sdk/interop/basic/recall.rs \
           memory --src sdk/interop/basic/memory.rs
```

等两个插件都装入后，在另一终端执行以下命令。示例中的 `memory` 为 `project` 保存了字符串 `AIOS`。撤下 `memory` 后，`ctx.inject` 自动撤销召回 Hook，`reader` 返回自己的默认值 `basic`。重新装入后又能读到 `AIOS`。这两个值都由示例插件定义。

```sh
kernel call reader run '"project"' --dev
kernel remove memory --dev
kernel call reader run '"project"' --dev
kernel load memory --dev
kernel call reader run '"project"' --dev
kernel stop --dev
```

**选择开发会话。** `status`、`explain`、`services`、`manifest`、`load`、`remove`、`call` 和 `stop` 都支持 `--dev`。它只选择使用同一份 SDK、在当前目录启动的唯一开发会话。找不到会话或有多个会话时，命令报错，不会连接正式宿主。多个会话并存时，取目标终端首行 JSON 的 `plugins` 路径作为 `DIR`，改用 `kernel status --plugins "$DIR"` 等命令。`--dev` 不能与 `--plugins` 或 `--profile` 同用。

每个会话使用独立的临时 profile 和批准目录，正常退出时自动清理。开发期间的装卸与热替换不会修改正式安装记录。

### Cargo 项目与单文件入口

`kernel new` 生成的项目会在 `rust-toolchain.toml` 中指定 Rust 1.97.1。进入插件目录后，可直接用 Cargo 检查代码和运行单元测试。把生成的 `.sdk/` 随项目一起提交。它会从 `PLUGIN_SDK_HOME` 或 `PATH` 中的 `kernel` 找到本机 SDK，项目中不会记录开发者机器上的安装路径。若设置 `PLUGIN_SDK_HOME`，请使用绝对路径。

```sh
cargo check --manifest-path plugins/greeting/Cargo.toml
cargo test --manifest-path plugins/greeting/Cargo.toml --lib
kernel build greeting
```

`kernel dev` 和 `kernel build` 优先读取 `plugins/NAME/Cargo.toml` 或 `NAME/Cargo.toml`。可以在清单的 `[dependencies]` 中添加依赖。例如，若已有相邻的 `common` 库，加入 `common = { path = "../common" }` 后，`dev` 也会监听构建用到的 `common` 源码。首次构建需要能从 Cargo 缓存或配置的源取得依赖。

交付时运行 `kernel build` 生成可供宿主核验的动态库和清单。自定义入口路径时，可直接指定插件包的清单，例如 `kernel build greeting-v1 --src plugins/greeting/Cargo.toml`。在多包工作区中，请指向包含插件库目标的成员包。

向服务传递 JSON 时，使用 SDK 导出的标准 `json!` 宏即可生成 `plugin_sdk::Value`。需要解析 JSON 文本时可以用 `plugin_sdk::serde_json::from_str`。

```rust
use plugin_sdk::{Value, json};

let request: Value = json!({"query": "Ada", "limit": 3});
```

插件可在内部使用自己的 `serde_json` 依赖。即使版本号相同，Cargo 单独编译的库与 SDK 中的库也可能产生不同的 Rust 类型。需要跨插件传递的值请用 SDK 提供的类型构造。自定义配置用 [`#[config]`](dylib-api.md#读取配置) 即可。

已有单文件插件可继续指定 Rust 入口。以下示例在 SDK 源码根目录运行，使用[动态库简写](dylib-api.md#动态库简写)。

```sh
kernel dev greeter --src sdk/interop/basic/dev.rs --config '{"prefix":"Hello"}'
```

在另一终端执行 `kernel call greeter greet '" Ada "' --dev`，得到 `Hello, Ada!`。此处 `--config` 已指定前缀，修改源码里的默认前缀不会改变这次调用的结果。

[问候服务和消息处理](../../sdk/interop/basic/dev.rs)

`--config` 接受一个 JSON 值。对象中的重复字段会被拒绝。可以传 `--config '"123"'` 得到字符串，或传 `--config '123'` 得到数字。结构体用法见[读取配置](dylib-api.md#读取配置)。

### 保存修改后发生什么

`dev` 合并连续保存，监听入口和编译器记录的本地输入。Cargo 项目还会跟踪包清单和工作区锁文件。宿主在标准输出上逐行报告 JSON 状态，构建错误写到标准错误。编译失败、接口不兼容或新实例启动被拒时，旧实例继续服务。修改插件 ID 或契约集合时需要重新启动开发会话。

如果 `--src` 指向符号链接，更换链接目标时，`dev` 会重新读取入口和新目录里的模块。首次编译失败时，编译器可能尚未列出所有输入，`dev` 还会检查入口目录和已知路径依赖的 `src` 目录。每轮最多检查 4096 个目录项，跳过隐藏目录、`target`、`node_modules` 和扫描中遇到的符号链接。修复扫描范围外的文件后，可在入口文件中补一行注释并保存，触发重新编译。

为了缩短保存后的等待时间，`dev` 只对会话内的临时插件关闭编译优化，调试断言和整数溢出检查与发布版保持一致。宿主、共享库和并发调度策略不变。测量性能和正式交付时请使用 `kernel build` 生成优化后的插件，再用 `kernel check` 和 `kernel install` 校验和安装。

### 命令速查

| 环节 | 常用命令 | 作用 |
|---|---|---|
| 准备 | `kernel prepare`、`kernel sdk-id` | 从源码构建配套运行目录，查询本机 SDK 兼容标识 |
| 创建 | `kernel new NAME [--dir DIR]` | 创建独立 Cargo 项目，默认目录为 `plugins/NAME/` |
| 导出 | `kernel export-runtime DIR` | 从配套 SDK 导出不含源码的运行包 |
| 本地开发 | `kernel dev NAME [NAME ...]` | 监听文件修改，自动构建并热加载一个或多个插件 |
| 构建 | `kernel build NAME [--src FILE]` | 编译指定插件并生成交付清单 |
| 配置 | `kernel profile NAME --file FILE` | 导入一组插件的运行配置 |
| 校验 | `kernel check NAME --sha256 HASH` | 仅检查制品、声明与本机授权 |
| 安装 | `kernel install NAME --sha256 HASH` | 校验通过后写入本机插件目录，不改变运行中的实例 |
| 启动 | `kernel serve` 或 `kernel console` | 前台常驻或进入交互控制台 |
| 查询 | `kernel status`、`kernel services`、`kernel manifest NAME` | 查看运行状态、可用服务和已安装的插件声明 |
| 诊断 | `kernel explain [ID]` | 查看插件为何没有运行、服务能否使用、当前负载与回收问题 |
| 预检 | `kernel inspect ID`、`kernel plan NAME` | 查询版本并取得条件换版凭据 |
| 退役 | `kernel retire POOL INSTANCE` | 在提供端停止给指定激活分配新归属，并查询仍需处理的绑定数量 |
| 装卸 | `kernel load NAME [--if-plan TOKEN]`、`kernel remove ID` | 在常驻进程中加载、替换或撤下插件 |
| 调用 | `kernel call SERVICE METHOD JSON` | 向正在运行的底座提交一次服务调用 |
| 停机 | `kernel stop` | 等待插件停用和资源回收 |

未指定 `--profile` 时使用 `default` 配置，初始内容为空。使用其他配置时，为安装、启动和后续管理命令指定同一个 `--profile NAME`。

管理命令默认连接已启动的 [`kernel serve`](handbook-host.md#底座进程入口)。管理 [`kernel dev`](#本地开发与热加载) 会话时，加上 `--dev`。

### 并发操作常驻宿主

`serve` 和 `dev` 接受同一用户的本机管理请求。`call` 等待服务时，另一个终端可以用 `status`、`services`、`explain [ID]`、`manifest NAME` 和 `inspect ID` 查看当前状态。`inspect` 尝试取得安装目录的共享锁。安装或修改 Profile 占用该目录时，它立即报告 `plugin directory is busy`。`console` 仍按输入顺序执行命令。

`plan`、`load`、`remove`、`retire` 和 `stop` 按完整请求进入写队列的顺序逐个执行。宿主取得下一条写命令后停止接纳新的管理通道业务调用，等待已接手的调用结束，期间仍可查询。写操作执行时，查询和新的调用会收到忙回执。等待中的 `load --if-plan` 轮到执行时重新核验令牌。

| 每个宿主的限制 | 达到限制后的处理 |
| --- | --- |
| 同时读取 16 条请求，共最多 48 条已接收连接 | 其余连接留在系统监听队列。单条请求最多 1 MiB。读完整请求和发送完整回执分别限时 3 秒，等待命令结果另计 |
| 32 个等候结果或发送回执的普通连接 | 新读完的请求使用剩余连接位置返回忙回执 |
| 查询和调用共用 8 个等候位，最多 16 个在途 `call`，查询逐条处理 | 等候位或调用名额已满时，拒绝相应请求。每个服务仍遵循自己的调度配置 |
| 1 个已接手的写操作，另有 4 个排队位 | 写队列满时拒绝新的写请求 |

使用 `--json` 时，`error.code` 为 `control_busy` 表示宿主尚未执行这条命令。可稍后重试，带令牌的变更仍要检查 `stale_plan`。客户端断开不会取消已接手的变更。`stop` 通过停机检查后，宿主关闭准入，完成清理并释放监听地址后才回执。收到成功回执后，可立即用同一 Profile 重启。停机检查被拒绝时继续服务。SIGINT 或 SIGTERM 会等待已接手的业务调用和写操作结束，未接手的队列项收到忙回执。

`kernel call` 返回成功时，请保存 `result` 中的业务值。若调用发布了子插件变更，宿主只等待这次变更引起的回收。无关调用即使释放了最后一个旧名额，也不会接收这次回收的告警。例如，父插件成功卸载子插件，但子插件的清理回调报错，命令仍以零退出码返回 `{"result":true,"host_cleanup":{"retirement":"failed","failed_revision":2}}`。使用 `--json` 时，读取 `ok: true`、`result.result` 和可选的 `result.host_cleanup`。正常回执省略 `host_cleanup`。

`host_cleanup.retirement` 的 `failed` 表示已观察到回收失败，`pending` 表示等待到期时仍未确认完成，`unknown` 表示等待出错。`pending` 不会中止清理或提前卸载镜像。`failed_revision` 是本次变更中首先观察到回收失败的旧修订号，无法确认时为 `null`。并发回收可能更新 `kernel explain` 的 `last_reclamation_failure.revision`。仅在修订号一致时用这条记录定位插件，再用 `kernel status` 核对隔离状态。请勿因回收告警重发已经成功的业务。历史隔离仍会影响装卸和停机检查。

回收阶段超过等待时限时，即便同步清理在回执发出前刚好结束，也可能收到 `pending`。这时请用 `kernel explain` 查看当前状态。业务本身超时或回执丢失时，先按业务标识核对结果，再决定是否重试。

本机命令开始发送后，如果宿主退出、连接断开或没有返回完整的回执，CLI 会报告 `control command outcome unknown`。它表明操作结果尚未确认。命令行不会自动重发。对 `kernel call` 应按原业务操作 ID 查询结果，对 `kernel retire` 应核对原来的池和激活 ID，其他装卸命令先核对 `kernel status`。连接前就找不到运行中的宿主、宿主明确返回的错误，仍分别报告原来的原因。

### 准备构建环境

插件和底座可以在不同机器上从源码独立构建。双方使用同一版 SDK 源码、依赖锁文件、Rust 1.97.1 和相同的目标平台，系统链接器及运行库须兼容。各自选择源码目录、Cargo 缓存和输出目录，无需容器或共享文件系统。

首次构建只需 Rust 工具链和系统链接器。编译插件时优先使用 `rust-objcopy`，缺少时使用 `llvm-objcopy` 或 GNU `objcopy`。GNU/Linux 底座需能读取 `/proc` 并从 `memfd` 加载动态库。以下命令为第 5 至 7 节的 `basic` 示例准备独立目录。开发自有插件时省去 `--examples`。

~~~sh
export PLUGIN_SDK_HOME="$PWD/target/kernel-basic"
cargo fetch --locked
cargo run --locked --bin kernel -- prepare --examples
export PATH="$PLUGIN_SDK_HOME:$PATH"
kernel sdk-id
~~~

首次构建或切换到新版 SDK 源码时，用上面的 `cargo run` 命令编译当前版本的入口，再由它准备配套的 `kernel`、ABI 库、标准库、SDK 和配置文件。旧版 `kernel` 可能缺少新版编译参数。平时开发插件直接使用已准备好的 `kernel` 即可。

切换到 Rust 1.97.1 时，建议保留原运行目录及其插件，在新目录准备整套运行环境。用新目录的 `kernel sdk-id` 核对目标版本，再用配套的 `kernel build` 重编插件，重新校验和安装。需要回滚时，切回原运行目录和原插件。

若保留多个运行目录，请将目标目录放在 PATH 最前面，并使 `PLUGIN_SDK_HOME` 与该目录一致，或直接取消这个变量。

### 不同单位独立构建

双方首次准备环境时按用途选择同一条构建命令。`prepare` 会初始化运行目录和默认 profile。已部署的底座只需查询现有 SDK 标识，**新增插件、契约或服务时无需重新执行 `prepare`**。

| 开发目标 | 首次构建命令 | 包含内容 |
|---|---|---|
| 开发自有插件 | `cargo run --locked --bin kernel -- prepare` | 底座和 SDK。业务契约随插件交付。 |
| 运行 `basic` 等示例 | `cargo run --locked --bin kernel -- prepare --examples` | 额外编译示例契约库。`basic` 中的 `caller` 使用库中的 `Flow` 契约。插件仍需分别构建和安装。 |

双方各自在本机执行 `kernel sdk-id`，比对 SDK 兼容标识。即使 `kernel --version` 输出相同，构建所用的 ABI 库也可能不同。若 `kernel check` 报告 ABI 不匹配，请用与目标底座配套的 SDK 重新构建插件，并重新审核动态库摘要。标识一致时，仍需在目标机核验服务契约、授权及系统依赖。两种构建模式共存时，用不同的 `PLUGIN_SDK_HOME` 分开存放。

| 环节 | 插件开发机 | 底座所在机器 |
|---|---|---|
| 准备 | 获取相同源码，运行 `cargo fetch --locked` 和所选的 `prepare` 命令 | 首次部署时按相同方式准备，已有环境直接查询 `sdk-id` |
| 交付 | 运行 `build`，交付对应版本的整个目录 | 将目录放在本机接收目录，核对审核记录中的动态库摘要 |
| 装配 | 无需访问目标机的配置和审批记录 | 在 profile 中登记插件，执行 `kernel install`，再用 `kernel load` 装入常驻进程 |

**标识不同如何排查。** 比对两端运行目录中 `compiler.json` 的编译器、共享标准库、ABI、SDK 和示例契约摘要。先确认源码版本、目标平台、构建模式和依赖锁文件，再核对链接器与系统库。构建工具会统一 SDK 记录的本地路径，并在链接 ABI 库时排除编译器写入的版本注释。最终仍逐项核对库文件的完整摘要。不要通过编辑清单或复制批准记录强行安装。若系统工具链存在差异，可在与目标底座配套的 SDK 上只编译该插件。

### 独立插件仓库与运行包

插件团队将已准备好的 `kernel` 放入 PATH，无需检出底座。以下命令在独立的开发目录中运行。指定的项目目录必须尚不存在。工具只创建 Cargo 项目，不初始化或访问 Git。

```sh
kernel new widget --dir widget-project
kernel build widget-a --src widget-project/Cargo.toml --source-id rev-1 --json
# 在 widget-project/src/lib.rs 中修改问候语，保留插件 ID 和服务声明
kernel build widget-b --src widget-project/Cargo.toml --source-id rev-2 --json
kernel export-runtime widget-runtime
```

`--source-id` 是上层提供的可选标识。源码仓库、检出路径和提交之间的映射由调用方保存。标识与声明一起写入[制品清单](manifest.md#13-动态库交付清单)。未指定时保持原有清单格式。向旧版工具交付时省略此选项。

`export-runtime` 只向**新目录**复制宿主、共享标准库、ABI 库、兼容信息和校验需要的预编译 SDK 库。如果准备了示例契约，也会带上对应的契约库。导出目录只含空的 `plugins/`，不带本机授权、启动配置、源码、示例项目或编译用的 `metadata/`。运行端不需要 Rust 或 Cargo。开发机的完整 SDK 可继续编译其他项目。

将运行包和经过独立审核的 `dist/widget-a/`、`dist/widget-b/` 分别交付给部署方。在接收目录运行下列命令。两个摘要取自审核记录。原生插件共享宿主进程，摘要校验无法隔离不可信代码。

```sh
unset PLUGIN_SDK_HOME
K=./widget-runtime/kernel
printf '%s\n' '[{"id":"widget","name":"widget-a","discover":[]}]' > widget.json
"$K" profile default --file widget.json
"$K" install widget-a --sha256 "$APPROVED_A" --no-clobber
"$K" install widget-b --sha256 "$APPROVED_B" --no-clobber
"$K" serve
```

`--no-clobber` 在安装锁内检查目标文件，已有同名版本时拒绝覆盖。保留旧版本时为每次构建使用独立名称。默认安装行为保持不变。运行包支持只读的 `check`，`install` 本身会重复执行完整校验。

### 编译插件

`build` 只构建指定插件及其依赖。第一个参数指定构建名称，`--src` 可指定 Rust 入口或插件包的 `Cargo.toml`。`--dist` 指定输出根目录，默认是 `dist/`。构建工具在独立进程中加载本次生成的动态库并读取声明，不调用 `apply`。构建过程可以执行依赖中的代码和构建脚本，请先确认代码来源可信。

**仅构建服务提供方。** 将 `api.rs` 和 `echo.rs` 放在 `sdk/interop/basic/` 下，执行以下命令。编译器根据 `echo.rs` 中的 `mod api;` 自动引入 `api.rs`。

```sh
kernel build echo-v1 \
  --src sdk/interop/basic/echo.rs --dist target/basic
```

**运行完整示例。** 第 7 节的控制台操作需要 `echo`、`caller` 和 `listener` 三个插件，可执行以下命令分别构建。`caller.rs` 和 `listener.rs` 还会引用同目录下的 `events.rs`。

```sh
for name in echo caller listener; do
  kernel build "$name-v1" \
    --src "sdk/interop/basic/$name.rs" --dist target/basic || break
done
```

### 交付构建文件

**每个版本交付一个目录，内含两个文件。** 例如，开发机将 `target/basic/echo-v1/` 整个目录交给集成方。不同版本使用不同的构建名称，清单互不覆盖。

```text
echo-v1/
├── echo-v1.so
└── plugin.json
```

| 文件 | 用途 |
|---|---|
| `echo-v1.so` | 动态库，包含编译后的插件实现。 |
| `plugin.json` | 由插件声明自动生成。公开字段列出服务、依赖、事件及 Hook。`dylib` 字段保存动态库摘要、兼容信息与装载所需的接口签名。 |

插件作者只在源码中声明一次。构建工具将[清单摘要](manifest.md#13-动态库交付清单)写入动态库，安装时检查两者是否配套。请保留原文件，勿在构建后修改清单或剥离动态库中的节。目标机自行维护 `profile.json` 和安装批准记录。两者均不随插件交付。

## 6. 配置并安装插件

### 配置启动项

示例宿主使用一个 `profile.json` 文件保存一组插件的启动配置，这组配置称为 profile。以下 `basic` 配置指定宿主启动时加载 `echo` 和 `caller`，并允许在运行期间手动加载 `listener`。

[profile.json](../../sdk/interop/profiles/basic/profile.json)

`id` 标识插件，`name` 指定该插件使用的动态库。例如，`id` 为 `echo`、`name` 为 `echo-v1` 时，宿主将为插件 `echo` 加载 `echo-v1.so`。更换动态库时保留 `id`，只修改 `name`。服务键 `example.echo` 由服务契约定义，不用于指定插件或文件。

| 字段 | 说明 |
|---|---|
| `id` | 必填。与显式插件 ID 或默认构建名一致，在同一个 profile 中不能重复。 |
| `name` | 必填。使用 `build` 指定的构建名称，不含 `.so` 后缀。 |
| `disabled` | 默认为 `false`。设为 `true` 时，宿主启动时跳过该插件，仍允许手动加载。 |
| `config` | 传给插件的 JSON 值。用入口第二个参数或 `ctx.config_as::<T>()?` 读取指定类型。`ctx.config_text()` 仍可读取文本。 |
| `discover` | 可选。新安装的动态库在 `profile.json` 中省略此项时可发现当前作用域内可见的增量服务。`[]` 关闭发现。非空数组限定服务键或命名空间，例如 `["example.echo"]` 或 `["example.*"]`。最多 64 项，每项最多 128 字节，不能使用单独的 `*` 或 `null`。 |
| `groups` | 调用方声明的服务组。示例 `[{"service":"format","name":"steps","members":["b","a"]}]` 指定按 b、a 的顺序取得客户端。 |
| `owner` | 独立子插件的父插件 ID。须指向同一 profile 中的插件，禁止循环归属。省略时该插件为根插件。 |
| `scheduling` | 可选。产品指定并发、缓冲和超时预算。未指定时，含异步服务或异步监听的 SDK 插件默认自适应调节。插件显式指定的 `single` 始终生效。详见[插件并发控制](channels.md)。 |
| `adaptiveAdmission` | 可选布尔值，默认 `false`。设为 `true` 时须同时配置 `scheduling` 和单副本范围。允许可重入的异步单实例在指定的并发上限内调节。 |

若要让一个插件控制另一个独立动态库的启停，可为子插件设置 `owner`。以下示例授权 `parent` 管理 `memory`。

~~~json
[
  {"id": "parent", "name": "parent"},
  {"id": "memory", "name": "memory", "owner": "parent"}
]
~~~

宿主先登记子插件的服务和依赖。父插件通过 `ctx.child("memory")` 获取管理句柄，在调用期间请求挂载。父插件停用后，子插件不会自动转成根插件。管理授权与服务访问权限分别校验。父插件可以用 `ctx.get(MemoryService)?` 查询当前可见的记忆服务。

### 按需查询服务

插件引入共享的 `#[service]` 契约后，直接写 `ctx.get(EchoService)?`。无需声明 `optional(EchoService)`。服务在当前上下文不可见时返回 `None`，提供方上线后，下次查询即可取得客户端。服务键来自配置时也可以写 `ctx.get("example.echo")?`。

局部挂载和服务隔离使用同一组契约，在动态库入口中直接写 `ctx.inject([EchoService], apply)` 或 `ctx.isolate(EchoService)`。未获批准的契约不能用于挂载或登记私有实现。默认只需要在 profile 中选择插件。

```json
{ "id": "reader", "name": "reader-v1" }
```

需要限制调用方时再加 `discover`。例如，`"discover": ["example.echo"]` 只允许发现 `example.echo`。`"discover": []` 关闭对未声明服务的发现。限制同时适用于按名和强类型查询，已声明的依赖仍沿用原绑定。

**升级提示**　新版 `kernel install` 会保存动态库的契约。在 `profile.json` 中省略 `discover`，新安装的插件可以发现当前作用域内可见的增量服务。旧批准记录没有 `contracts` 字段时，省略 `discover` 仍关闭发现，显式授权只允许按名查找。旧版 `cordis.json` 省略该项以及仅有 `allowed-plugins.json` 时也保持关闭。若要在重新安装后保持关闭，请先设置 `"discover": []`。如需启用新默认，使用 `profile.json` 并通过新版 `kernel install` 重新安装。已加载的插件若授权范围改变，须先撤下再加载。

`kernel build` 将编入动态库的服务契约随镜像打包。`kernel install` 校验镜像摘要后读取契约。宿主装配时只为授权范围内的增量服务建立默认绑定，并检查版本、方法名、参数个数和签名。宿主会检查发现范围内编入库中的全部契约，即使当前分支没有调用它们。显式声明的同键契约在首次装载和热替换时都要一致，关闭发现也不能跳过校验。已有的显式依赖、具名路由、组和自身导出优先。只声明具名实现时，`ctx.get("memory")` 和 `ctx.get(MemoryService)` 都不会从其他提供方补上默认实现。宿主内置服务仍沿用原声明。

更改授权或已绑定的契约集合时，先撤回调用方，再重新加载。升级 SDK 时，先用 `kernel sdk-id` 比较兼容标识，再用目标宿主的 `kernel check` 核验原包。详见[本次变更需要编译什么](#本次变更需要编译什么)。

### 确认运行中的预算

`kernel profile NAME --file FILE` 校验并保存下次启动使用的配置。标准宿主在启动时按插件 ID 安装服务预算。`disabled: true` 只跳过自动加载，该 ID 的预算仍会保留到进程结束。运行中更换制品或先 `remove` 再 `load` 都沿用这份预算。

例如，在运行中的 `basic` 配置里把 `echo` 的 `maxInFlight` 从 16 调到 2。导入后先查看差异。以下命令假设插件 ID 和构建名均为 `echo`，`jq` 只用于选取输出字段。

```sh
kernel profile basic --file basic.json >/dev/null
kernel inspect echo --profile basic --json | jq '.result.policy'
kernel plan echo --profile basic --json
```

此时 `active.scheduling.maxInFlight` 为 16，`requested.scheduling.maxInFlight` 为 2，`changed` 为 `["scheduling.maxInFlight"]`。`plan` 和普通 `load` 以非零状态退出，`error.code` 为 `restart_required`，`error.details` 与相同配置下的 `inspect` 结果中的 `policy` 一致。当前选择和既有调用保持原样。恢复旧预算后可重新预检。要应用新预算，请安排宿主重启，再次查看 `policy`，确认 `active` 符合预期、`changed` 为空且 `restart_required` 为 `false`。

| `policy` 字段 | 含义 |
|---|---|
| `id`、`admitted` | 插件 ID 和当前配置是否仍允许手动加载。撤销准入后仍能查询并移除已选插件。 |
| `active`、`requested` | 启动时和当前配置中的提供方预算。`scheduling: null` 表示未指定专用预算，实际并发还受插件声明和调节窗口约束。 |
| `active_execution`、`requested_execution` | 启动时和当前配置中的宿主任务池预算。`null` 表示未配置。 |
| `changed`、`restart_required` | 变化字段和应用这些变化是否需要重启。新增或删除整份预算记为 `scheduling`。任务池和桥接配置影响所有插件，分别记为 `execution` 和 `bridge`。诊断只标明桥接是否变化，不回显凭据或业务 `config`。 |

省略 `adaptiveAdmission` 与显式 `false` 等价。副本上下限相同的 `adaptive` 和 `fixed` 统一显示为 `fixed`。其他插件单独改变服务预算，不影响当前 ID 的新预检。`load --if-plan` 先检查整份批准记录和配置文件是否与预检时一致，输入有变会返回 `stale_plan`，即使修改仅涉及其他插件或等价写法也要重新预检。

### 配置宿主级任务预算和跨节点服务

已有数组格式保持有效。若插件需要在 `ctx.task_scope()` 上提交有限的阻塞工作，部署者可以用对象配置开启底座的共享任务池。此配置也适用于单机。以下参数最多允许两个并行阻塞任务，等待队列同时受 12 项和 256 KiB 申报载荷上限约束。

~~~json
{
  "plugins":[{"id":"site-provider","name":"site-provider","config":"north"}],
  "execution":{"blockingWorkers":2,"queueCapacity":12,"queueBytes":262144,"timeoutMs":3000}
}
~~~

`blockingWorkers` 为正整数，`queueCapacity` 和 `queueBytes` 同为零时不设等待队列。可选的 `timeoutMs` 包括排队时间，范围为 1 到 86400000 毫秒。运行中的阻塞代码要主动响应取消，并为自己的系统调用设置时限。工作线程按需创建。用 `kernel status` 下的 `execution` 查看实际线程数、在途数、峰值、排队量与拒绝量。未配置时 `spawn_blocking` 返回 `unsupported`。普通异步调用、定时器和服务并发继续使用原有调度。变更宿主预算后重启进程。

若一个插件的慢 I/O 会占满全池，可在 `execution` 中加 `"blockingWorkersPerProvider":1`。在上面的双线程池中，同一提供方最多占一个线程，另一提供方仍可使用剩下的线程。该值为正整数，不能超过 `blockingWorkers`。省略时单个提供方仍可使用全池。启用后，`kernel status` 在 `execution` 中显示此上限。

上限按提供方所在作用域和组件 ID 计算。多个服务、调用方和热替换时重叠的新旧版本共用这份额度。达到上限的阻塞任务进入原有队列，队列已满或禁用时按原规则拒绝。运行中取消要等任务退出才归还名额。此设置不会降低服务的异步并发上限，也不为各插件预留队列、线程或下游连接。请按实际下游容量和可接受的单插件吞吐选择上限。

同一对象还可选配 `bridge`，按本地授权接入远端服务。见[标准宿主配置](distributed-routing.md#用标准宿主按-profile-启动)。切换到此版本时先比较两端的 `kernel sdk-id`，使用新的工具包重编并重新批准动态库。旧运行目录中的批准摘要不能替代重新校验。

Bridge 内置节点发现。固定部署在 `bridge.discovery` 中配置 `kind: "static"` 和节点清单。Kubernetes 部署配置 `kind: "kubernetes"`，另需上述共享阻塞任务池和指定命名空间的 EndpointSlice 读取授权。两种方式都无需额外安装动态库。参见[两份底座的 Profile 示例](distributed-routing.md#在-bridge-中配置节点发现)。

### 校验并安装插件

在目标机上，`--dist` 指向接收目录。例如接收 `inbox/echo-v1/` 后，先将插件 ID 登记到 `basic` profile。`--sha256` 使用独立审核记录中的动态库摘要。若只需安装，可省略单独的 `check`。

~~~sh
kernel check echo-v1 --profile basic --dist inbox --sha256 "$APPROVED_SHA256"
kernel install echo-v1 --profile basic --dist inbox --sha256 "$APPROVED_SHA256"
~~~

两条命令都核对动态库摘要、清单绑定、SDK 兼容信息和插件 ID 授权，并根据声明核对公开字段。只有 `install` 写入本机安装记录。安装时不执行收到的插件代码。目标机已有配套运行目录时，校验、安装和运行管理均无需编译器或脚本解释器。

默认使用独立执行线程。只有经过额外审核，确认插件符合共享线程的约束后，才可在安装时指定 `--shared`。外部制品不能自行授予这一权限。

以下命令适用于已审阅并在本地构建的示例。若只安装 `echo`，请在配置文件中仅保留 `echo` 条目，并将循环中的 `echo caller listener` 改为 `echo`。

```sh
kernel profile basic --file sdk/interop/profiles/basic/profile.json
for name in echo caller listener; do
  digest=$(sha256sum "target/basic/$name-v1/$name-v1.so") || break
  kernel install "$name-v1" --profile basic \
    --dist target/basic --sha256 "${digest%% *}" || break
done
```

**安装外部插件时**，`--sha256` 的值必须来自独立可信的审核记录。直接对收到的文件计算摘要，无法确认该文件是否为审核通过的版本。动态库加载后与宿主进程拥有相同的权限。

## 7. 启动宿主并验证调用

使用 `basic` 配置启动宿主控制台。以下示例的 `action` 和 `stats` 仅在示例构建的控制台中可用。

```sh
kernel console --profile basic
```

宿主按服务依赖关系安排启动顺序，不要求开发者按顺序排列配置项。示例中，`caller` 声明了 `inject(EchoService)`，因此宿主会等到 `echo` 注册服务后再调用 `caller` 的 `apply`。

`status` 返回的 `selected` 列出宿主当前选择的插件和构建版本，其中可能包含仍在等待依赖的插件。确认服务是否可用，还需实际调用服务并检查结果。

### 定位插件为何没有运行

先看 `status` 的 `readiness.active` 和 `readiness.inactive`。在控制台输入 `explain caller` 可以查看单个插件，省略 ID 列出全部。使用 `serve` 启动的宿主也能在另一个终端查询。

```sh
kernel status --profile basic
kernel explain caller --profile basic --json
kernel explain --profile basic --json
```

`--json` 把诊断结果放在 `result` 中。`result.plugins.caller` 只描述 `caller`，顶层 `active`、`inactive`、`resources` 和最近回收失败仍覆盖整个作用域。未知 ID 会报错。查询不会装入插件、调用服务、重新执行就绪检查或改变 `plan` 的令牌。

| 插件字段 | 为真时的含义 |
|---|---|
| `selected` | 宿主已选定制品，`current` 记录选中时的版本 |
| `registered` | 宿主已登记该插件的工厂 |
| `loaded` | 加载器观察到同 ID 下已映射且尚未进入回收或隔离的镜像 |
| `active` | 本次装配中有仍生效的实例，`activation_revision` 标明它最初激活的版本 |
| `available` | 至少一个服务地址可供宿主查找。只监听事件的插件可以已激活且没有服务。逐项查看 `services[].ready_for_injection` 可判断该地址是否满足依赖注入条件 |

举一个独立的双插件例子。假设 `caller` 依赖服务 `probe`，该服务由插件 `provider` 提供。如果只加载了 `caller`，选中和登记都可能成功。下面摘录 `explain caller` 返回的插件字段。

```json
{
  "selected": true, "registered": true, "loaded": false,
  "active": false, "available": false, "state": "suspended",
  "reason": {
    "kind": "missing_service", "service": "probe",
    "address": "aios.native.incremental@1[probe]",
    "id": null, "action": "select_provider"
  }
}
```

先根据 `reason.service` 和 `reason.address` 查找对应的已批准提供方。能定位到唯一提供方时，`reason.id` 给出插件 ID。`null` 表示无法确定，不能用服务名代替插件 ID。若示例中已安装的构建名为 `provider`，加载它后再次查询，`caller` 应恢复到 `active`。移除该提供方后，`caller` 仍保留选择并再次等待服务。

| 观察结果 | 下一步 |
|---|---|
| `waiting_for_owner`、`not_mounted` | 根据 `reason.id` 检查上级是否已选中、已激活，或是否发起了挂载请求 |
| `suspended` 且 `reason.kind` 为 `waiting_for_component` | 用 `explain` 继续查看 `reason.id` 指向的上游 |
| `standby`、`unregistered` | 查看当前生效的优先项，或核对工厂登记。没有已生效优先项时 ID 为空 |
| `waiting_for_capacity` | 查看 `capacity_blocker` 和 `resources`，检查当前作用域或整个内核的准备名额、实例额度和回收积压。独立分支仍可能运行 |
| `startup_failed`、`failed`、`revoked` | 分别检查启动条件、关键任务和授权状态。恢复授权需要重新履行批准流程 |
| `stale_parent`、`withdrawn` | 检查上级作用域更新和当前可用性，等装配刷新后重新查询 |
| `quarantined: true` | 按 `images[].serial` 区分旧镜像与新镜像。先确认当前版本是否已经发布，安排重启以释放隔离镜像。不要自动重放变更 |

`last_reclamation_failure` 记录最近一次失败的旧装配版本、组件和任务 ID。清理失败与任务失败各最多列出 32 项，超出部分计入 `omitted_failures` 和 `omitted_task_failures`。诊断只输出分类和标识，省略插件私有配置、任务名称和插件原始报错。历史失败可能和健康的新实例同时出现。

**读懂负载。** `load.initial_concurrency` 是激活时的起步值，`concurrency_limit` 是当前窗口，`concurrency_ceiling` 是提供方声明和宿主预算共同允许的上限，`peak_running` 是该池记录的历史峰值。四核进程的自适应上限设为 16 时，空闲窗口可以回到 4，峰值仍可为 16。自动模式没有固定上限时，`concurrency_ceiling` 为 `null`。内存余量和试探结果仍约束实际扩容。`load` 为 `null` 表示没有可采样的服务池。

`running` 包括已交给等待方、尚未开始执行的名额。`queued` 和 `queued_bytes` 统计接收端队列，`backpressured` 统计仍在发送方等待的请求，`waiting_for_quota` 统计等待上层额度的顶层调用。

在 `explain` 的 `load` 中，把 `backpressured` 与 `waiting_for_quota` 相加可以和 `sender_capacity` 比较。把 `backpressured_bytes` 与 `waiting_for_quota_bytes` 相加可以和 `sender_bytes` 比较。上限显示 `null` 表示该维度未配置。`backpressure` 表示是否启用发送端等待策略，`sender_capacity` 为 0 时没有可用的发送等待名额。`rejected_senders` 计入 `rejected`，只统计这两个上限引起的拒绝。`peak_backpressured_bytes`、`peak_waiting_for_quota_bytes` 分别记录峰值，不能相加推断历史最高总量。

计数跟随服务池。原地更换单个服务实现时，宿主可保留同一个池，峰值和累计拒绝数会延续。重新装配并创建新池时，新池从零统计。检查是否排空时看当前占用和等待量，判断一次操作新增的拒绝数时比较同一池的前后快照。

若队列较小、等待字节持续上升，先看入口同时创建的请求数和下游处理速度。仅缩小 `queueBytes` 可能使更多请求转到发送方等待。见[限制发送方积压](channels.md#限制发送方积压)。这些字节按请求载荷计量，进程内存请另查 RSS。

**核对超时。** `timeout_ms` 是该服务池的配置值，上游调用可能更早到期。出现 `deadline_exceeded` 时，请同时核对调用方的时限、服务池的 `expired` 和 `cancelled` 增量以及当时的排队情况。`admitted` 统计名额分配，业务完成数以实际返回结果为准。计数范围见[查看运行状态](channels.md#5-查看运行状态)。

**对照配置和实际运行。** `policy.active` 和 `policy.active_execution` 给出宿主启动预算，`policy.requested` 反映读取到的文件配置。`profile_unavailable` 为真时，检查安装目录锁和配置文件，再重试查询。无法比较预算时 `policy.restart_required` 为 `null`。此时仍可以查看运行版本、已生效预算和负载。

`revision` 对应同一份注册表、装配目标和资源用量。调用数和任务数会随运行变化。`sampling` 标明服务池负载在释放注册表锁后逐池读取，镜像和文件分别采样。原地更新可以保留装配版本号，应同时核对 `current` 和 `images`。这些读数不能充当下一次发布的条件令牌。

### 检查服务和监听器

`services` 列出当前宿主作用域内已就绪的增量服务。用 `call example.echo send "hello"` 可直接调用新服务。`stats` 和 `action` 是完整示例为 `Flow` 提供的专用命令。

| 命令 | 预期结果 |
|---|---|
| `status` | `selected` 中包含 `echo` 和 `caller`，不包含 `listener`。 |
| `stats` | 返回 `hello`，说明 `caller` 能够调用 `echo`。 |
| `action 42` | 返回 `42`。此时尚未注册 Hook 处理器，调用方执行默认操作。 |
| `load listener-v1` | 加载监听插件，注册 `Ping` 和 `Wrap` 的回调。 |
| `action 42` | 监听器向标准错误流写入 `ping: 42`，调用结果为 `[42]`。 |
| `action 0` | 返回 `skip`，不执行 `Echo::send`。 |

### 有归属的实例如何缩容

计划缩容时，在提供端执行 `kernel status`，从 `bridge.handoff_exports` 取出目标池下完整的实例 ID。这个 ID 随激活变化，不能用 Pod 名代替。使用同一个 Profile 和插件目录执行 `kernel retire POOL INSTANCE`。命令关闭该激活的新分配入口，向目录封存实例 ID，然后返回 `retirement.active`、`retirement.draining`、`retirement.ready` 和本机 `bound_calls`。它保留对既有归属的调用，不会卸载插件。

先由应用确认每个对象已交接或确实可以关闭。再次执行同一条命令核对余量。目录确认归属清空后，宿主拒绝这次激活上新到达的绑定核验。必须等三个目录计数和 `bound_calls` 都为零。结果未确认时保持原实例运行并查证。绑定统计只覆盖该池的该激活，普通调用、插件的后台任务和外部写入要按各自的生命周期回收。若同一宿主上还有其他池或插件，也需要分别处理。详见[计划内交接](distributed-routing.md#计划内交接)。

在启用 `handoff` 的导出池中，`load`、`remove` 、管理端的 `kernel stop` 和控制台的 `stop` 会检查即将撤下的激活。`status` 的 `bridge.planned_retirements` 报告池名、实际激活 ID、最近确认的封存回执、在途绑定调用数和阻塞原因。确认零归属后，最后一个绑定调用结束时即可继续原操作。相同配置和制品的重复 `load` 可以继续执行。宿主也会检查依赖变更是否间接撤下受保护的导出或本地权威目录。进程信号、控制台输入关闭和故障清理仍执行终止流程，因此在计划缩容时应先确认宿主允许撤下。

### 检查卸载和依赖恢复

`load` 接受构建名称，`remove` 接受插件 ID。继续在同一控制台中执行以下命令，观察卸载监听器和卸载必需服务对调用方的不同影响。

| 命令 | 预期结果 |
|---|---|
| `remove listener`，再输入 `action 42` | 返回 `42`。卸载监听插件后，调用方恢复默认行为。 |
| `remove echo`，再输入 `stats` | 返回 `flow unavailable`。`caller` 缺少必需服务，暂时无法处理请求。 |
| `load echo-v1`，再输入 `stats` | 返回 `hello`。宿主自动重新启动 `caller`，无需再次手动加载。 |

## 8. 在运行期间新增服务或替换实现

### 本次变更需要编译什么

| 变更 | 需要构建 | 运行中的宿主和其他插件 |
|---|---|---|
| 新增服务，已有通用调用方获授权 | 仅新提供方 | 无需重编，下一次调用可发现新服务 |
| 首次在业务代码中写 `ctx.echo().send(...)` | 新增强类型调用的插件。已有提供方可直接复用 | 未引用该接口的插件和宿主无需重编 |
| 仅修改服务实现，接口不变 | 仅变更的提供方 | 调用方沿用原契约 |
| 为现有主题增加监听或 Hook | 仅新增的监听插件 | 发布方无需重编 |
| 新定义事件或 Hook | 编写或修改相应声明的发布方、订阅方 | 无关插件和已启用增量契约的宿主无需重编 |
| 切换已批准的实现、移除后恢复、修改发现授权 | 无 | 操作控制台或调整 profile 后重新加载相关插件 |
| 仅更新宿主程序，ABI 库完全一致 | 仅重建宿主程序 | 保留已批准的插件、SDK 与 profile，重启宿主后新程序生效 |
| 仅更新 `#[plugin]` 入口的参数或闭包简写，兼容标识不变 | 只在开发机准备新工具。需要使用新语法时再编译相应插件 | 通过 `kernel check` 的原包可继续使用 |
| Rust 工具链或底层 ABI 变化 | 重新构建匹配的宿主、SDK 和动态库 | 按整套运行环境升级 |

`kernel sdk-id` 汇总运行所需的兼容信息。入口宏和编译辅助库各有独立摘要，`kernel build` 和 `kernel dev` 在编译前校验它们。只更新这部分代码不会要求所有作者重编。服务与事件契约生成器、依赖锁文件、工具链或共享库变化时，请重新核对兼容标识。

### 只更新宿主程序

仅当宿主程序本身需要更新时执行 `rebuild-host`。工具按已安装 SDK 的构建规则生成候选程序，保留现有插件和配置。常规插件换版只需 `build`、`install` 和 `load`。

| 变量 | 默认路径 | 作用 |
|---|---|---|
| `PLUGIN_SDK_HOME` | `target/kernel` | 指向已有的受信任运行目录，包含宿主、SDK、插件与审批记录。 |
| `PLUGIN_SDK_TARGET` | `target/dylib-build` | 指定本机的 Cargo 构建缓存，可与插件开发机不同。 |

```sh
kernel rebuild-host
```

该命令核对已安装 SDK 的编译器、制品摘要和本次构建的 ABI 库、共享标准库。校验通过后只替换磁盘上的 `kernel`。运行中的宿主仍使用原程序，需按正常流程停机再启动。校验失败时保留原程序，不会自动修改审批记录。

如确需升级底层 ABI，应在独立运行目录执行 `prepare` 并重新构建、审核插件。保留原运行目录和对应的批准记录、配置与制品。如需回退，切回完整的原目录，避免旧宿主读取新格式的批准记录。

### 新插件如何调用后装入的服务

宿主可以在没有业务插件和业务契约的情况下启动。以自定义的 `memory` 服务为例，先装入提供方 `memory`，再开发调用方 `reader`。两者只需共享 `memory_api.rs` 中的接口定义，宿主和其他插件无需引用或重新编译。

`reader` 导入 `MemoryService` 和 `MemoryExt`，在 `#[plugin]` 中声明 `inject(MemoryService)`，即可在服务方法中写 `ctx.memory().search(query).await?`。`memory()` 由契约宏在编译 `reader` 时生成。撤下 `memory` 后，宿主暂停 `reader`，服务恢复时自动重新启用它。

使用 `sdk/interop/basic/` 下的 `memory.rs`、`reader.rs` 和 `memory_api.rs`。以下命令仅适用于已审阅的本地示例。先导入运行配置，两个插件都按需启用。

~~~sh
printf '%s\n' '[{"id":"memory","name":"memory","disabled":true},{"id":"reader","name":"reader","disabled":true}]' > target/memory.json
kernel profile memory --file target/memory.json
for name in memory reader; do
  kernel build "$name" --src "sdk/interop/basic/$name.rs" || break
  digest=$(sha256sum "dist/$name/$name.so") || break
  kernel install "$name" --profile memory --sha256 "${digest%% *}" || break
done
kernel console --profile memory
~~~

在控制台依次输入 `load memory`、`load reader` 和 `call reader run "project"`，返回 `AIOS`。输入 `stop` 后可继续下一节。

### 动态启停记忆召回

如果只在某次调用中使用记忆服务，直接写 `if let Some(memory) = ctx.get(MemoryService)? { … }`。如果希望记忆服务上线时挂载召回 Hook，撤下时自动清理，用 `ctx.inject`。这两种写法都不需要为作用域内允许发现的增量服务再写 `optional`。

沿用上节的 `memory` 配置。下面的动态库直接使用 `ctx.inject([MemoryService], …)`。服务缺席时 `reader` 仍能响应请求。宿主只启停子插件登记的 `child.on(Recall, …)`。`ctx.serial(Recall, query)` 没有收到结果时，调用方返回 `basic`。

~~~sh
kernel build scoped-reader --src sdk/interop/basic/recall.rs
digest=$(sha256sum dist/scoped-reader/scoped-reader.so)
kernel install scoped-reader --profile memory --sha256 "${digest%% *}"
kernel console --profile memory
~~~

在控制台依次执行 `load scoped-reader`、`load memory`、`remove memory`、`load memory`。每步执行后都用 `call reader run "project"` 查询一次。

| 操作 | 查询结果 | 记忆召回 Hook |
|---|---|---|
| 仅装入 `reader` | `basic` | 等待记忆服务 |
| 装入 `memory` | `AIOS` | 开始处理查询 |
| 撤下 `memory` | `basic` | 自动撤销 |
| 重新装入 `memory` | `AIOS` | 重新启用 |

入口和服务实现位于同一个 `#[plugin]` 内联模块，宏从 `provide`、`on` 和 `serial` 推导服务、监听和触发声明。将以下两份源码放在同一目录，入口为 `recall.rs`。

[记忆服务契约](../../sdk/interop/basic/memory_api.rs)

[动态库调用方与召回 Hook](../../sdk/interop/basic/recall.rs)

同时支持内置构建时，可参考[保留显式声明的跨模式版本](../../sdk/interop/basic/scoped_reader.rs)。

### 已运行的插件如何调用新服务

以下示例先运行通用调用插件 `browser`，再单独构建并装入 `echo`。`browser` 的源码不含 `Echo`、`example.echo` 或 `send` 的定义。服务键、方法名和参数由请求提供。部署方只授权它访问 `example.*` 下的服务。

**第一步，准备独立的示例目录。** 下面的摘要计算只适用于已审核的本地示例源码。使用外部制品时应核对发布方经独立审核提供的摘要。

```sh
export PLUGIN_SDK_HOME="$PWD/target/kernel-discovery"
cargo fetch --locked
cargo run --locked --bin kernel -- prepare
export PATH="$PLUGIN_SDK_HOME:$PATH"
kernel build browser-v1 --src sdk/interop/basic/browser.rs --dist target/discovery
digest=$(sha256sum target/discovery/browser-v1/browser-v1.so)
kernel install browser-v1 --profile discovery --dist target/discovery --sha256 "${digest%% *}"
kernel console --profile discovery
```

`prepare` 已复制下列配置到 `$PLUGIN_SDK_HOME/plugins/profiles/discovery/profile.json`。`echo` 的配置只预留可手动加载的插件 ID，未提供服务契约。新插件 ID 也可以在宿主启动后写入当前 profile 再审批。

[profile.json](../../sdk/interop/profiles/discovery/profile.json)

保持控制台运行，输入 `call demo.browser describe "example.echo"`。此时 `echo` 尚未装入，`ctx.get("example.echo")` 返回 `None`，示例插件据此报告 `service unavailable`。

**第二步，在另一终端新增服务。** 从同一源码根目录执行。`echo.rs` 中的 `mod api;` 会将服务契约编入新插件，无需更改宿主或 `browser`。

```sh
export PLUGIN_SDK_HOME="$PWD/target/kernel-discovery"
export PATH="$PLUGIN_SDK_HOME:$PATH"
kernel build echo-v1 --src sdk/interop/basic/echo.rs --dist target/discovery
digest=$(sha256sum target/discovery/echo-v1/echo-v1.so)
kernel install echo-v1 --profile discovery --dist target/discovery --sha256 "${digest%% *}"
```

**第三步，回到原控制台逐行执行。**

| 控制台命令 | 预期结果 |
|---|---|
| `load echo-v1` | 新增 `echo`，`browser` 仍为原实例 |
| `call demo.browser invoke ["example.echo","send","hello"]` | `{"result":"hello"}`，请求由原有 `browser` 通过自己的 `ctx` 发起 |
| `call demo.browser describe "example.echo"` | 可见版本 `1.0`、方法 `send`、参数个数和签名 |
| `remove echo` | 停止并卸载 `echo` |
| `call demo.browser invoke ["example.echo","send","hello"]` | `service unavailable`，已撤回的服务对新调用不可见 |
| `load echo-v1` | 不编译任何代码即可恢复 |
| `stop` | 退出本示例的宿主 |

`services` 和 `call` 是受信宿主的本地管理命令。插件使用自己的 `ctx`，无权直接读取宿主全量目录。示例 `browser` 允许转发请求，实际产品还应限制调用来源、业务方法及参数，避免把它直接暴露给不受信用户。

**授权与生命周期。** 调用方默认可发现当前作用域内可见且已就绪的增量服务。本例用 `discover` 限制转发范围。`example.*` 不匹配 `examples.secret`。单项精确授权优先选用 `["example.echo"]`。调整已加载调用方的授权时，先执行 `remove browser`，再执行 `load browser-v1`。只改配置文件不会立即撤权。新调用按新装配查找服务，在途调用沿已接纳的装配完成。

### 通用调用方源码

`invoke` 直接通过 `ctx.get(key)?` 取得当前调用的服务代理，再用 `call(method, payload)` 发起调用。已知方法和参数时可直接调用，无需预先查询目录或读取契约。调用沿用底座的并发控制、载荷计量和生命周期管理。

示例还为目录工具提供两个独立操作。`describe` 读取方法和版本。`list` 使用 `plugin_sdk::discovery::keys(ctx)` 列出 `discover` 授权范围内已就绪的增量服务。该列表不含已声明的依赖，不能用它判断 `ctx.get(key)` 能否成功。需要查看宿主目录时使用管理命令 `services`。

[browser.rs](../../sdk/interop/basic/browser.rs)

通用调用方可以转发运行时数据。若需增加业务判断、改变参数含义或触发新的 Hook，仍需在调用方实现相应逻辑。

### 替换实现并回退版本

本节使用第 7 节的 `basic` 示例及其运行目录。只修改方法实现时，保持插件 ID 和接口声明不变，为每个版本指定独立的构建名称，便于回退。

将 `sdk/interop/basic/echo.rs` 复制为同目录下的 `echo_v2.rs`，把 `Ok(text)` 改为 `Ok(text.to_uppercase())`。保持控制台运行，在另一终端进入 SDK 根目录，将相同的运行目录加入 PATH，然后构建并安装新版本。

```sh
export PLUGIN_SDK_HOME="$PWD/target/kernel-basic"
export PATH="$PLUGIN_SDK_HOME:$PATH"
kernel build echo-v2 \
  --src sdk/interop/basic/echo_v2.rs --dist target/basic
digest=$(sha256sum target/basic/echo-v2/echo-v2.so)
kernel install echo-v2 --profile basic \
  --dist target/basic --sha256 "${digest%% *}"
```

回到原控制台，执行以下命令。

| 命令 | 预期结果 |
|---|---|
| `load echo-v2`，再输入 `stats` | 返回 `HELLO`。新请求由新版本处理。 |
| `load echo-v1`，再输入 `stats` | 返回 `hello`。服务已回退到原版本。 |
| `stop` | 停用插件并退出宿主。 |

切换版本时，已开始的调用由原版本继续处理。如果新版本启动失败，原版本继续提供服务。`load` 和 `remove` 只改变当前进程的运行状态。要让更新在下次启动时生效，还需修改 `profile.json` 中的 `name` 或 `disabled`。

**契约约束**　示例宿主要求同一服务键的版本、方法与签名一致，同一事件主题的类型、派发方式和 Hook 阶段一致。卸载插件后仍保留契约登记。

### 预检并按条件换版

沿用[独立插件仓库与运行包](#独立插件仓库与运行包)的例子。在同一接收目录另开终端，查看 ID 对应的版本，然后对**构建名称**执行预检。

```sh
unset PLUGIN_SDK_HOME
K=./widget-runtime/kernel
"$K" inspect widget
"$K" plan widget-b
```

- `inspect` 返回当前选择 `current`、查询时观测到的作用域修订号 `observed_revision`、下次启动的构建名 `startup` 和按名称排序的安装批准记录 `versions`。当前值保留选中时的摘要和来源标识。同名磁盘文件变化不会改写这个值。如果从 profile 中移除仍在运行的插件，仍可查询当前选择，此时 `startup` 为 `null`，新的加载请求会被拒绝。批准记录不代表文件仍然完好，选中也不保证依赖均已就绪。
- `plan` 核对制品摘要、已登记的契约、发现授权和宿主可检查的替换约束，返回 `current`、`candidate`、`action`、`manifest`、`declared_consumers` 和 `token`。操作为 `load`、`replace` 或 `unchanged`。使用方列表只覆盖已选插件中显式声明相同服务键的直接依赖，不包含动态发现、事件、间接依赖或远端调用。预检不执行插件代码，不预留资源。启动、依赖就绪和清理结果以实际运行情况为准。
- 核对当前版本和候选的 `sha256` 后，使用**此次预检**返回的 `token`。要回退到 A，重新预检并选择 A。以下两个变量分别来自两次预检。

```sh
"$K" load widget-b --if-plan "$TOKEN_B"
"$K" call widget greet '"Ada"'
"$K" plan widget-a
"$K" load widget-a --if-plan "$TOKEN_A"
```

宿主在提交时重新核对构建名、批准记录和配置文件的原始内容。即使只改变 JSON 排版，内容也会变化。同一宿主的任何插件选择发生变化，或宿主重启后，旧计划均失效。从 A 切到 B 再回到 A 也一样。重复选择相同输入不会使计划失效。预检凭据只用于检测并发变化，不授予新的操作权限。

自动更新时，先把预检结果与调用方持有的审核记录对照。如果另一位操作者在预检前已经切换了版本，新计划本身仍然有效。以下示例用可选的 `jq` 只接受预期的 A → B，任何一步失败都停止。

```sh
PLAN=$("$K" plan widget-b --json) &&
TOKEN=$(printf '%s\n' "$PLAN" | jq -er --arg a "$APPROVED_A" --arg b "$APPROVED_B" '
  select(.ok).result
  | select(.id == "widget" and .action == "replace")
  | select(.current.name == "widget-a" and .current.sha256 == $a)
  | select(.candidate.name == "widget-b" and .candidate.sha256 == $b)
  | .token') &&
"$K" load widget-b --if-plan "$TOKEN" --json
```

**程序调用。** `new`、`build`、`sdk-id`、`export-runtime`、`profile`、`check`、`install` 和单次运行管理命令均可加 `--json`。标准输出为一个 JSON 对象，包含 `command`、`ok`、`diagnostics` 和成功时的 `result` 或失败时的 `error`。失败退出码非零。Cargo 和单文件构建保留编译器的错误码及源码位置，可读取 `diagnostics[].code.code` 和 `diagnostics[].spans`。没有编译器诊断的错误查看 `error.message`。常驻开发会话沿用原有逐行输出。

#### 热更新回执和重试

`load NAME`、`load NAME --if-plan TOKEN` 和 `remove ID` 共用一份回执。使用 `--json` 时，成功看 `result.receipt`，失败先看 `error.code`，有回执时再看 `error.details`。交互控制台直接输出成功对象，错误行保留 `error` 文本及宿主提供的 `code`、`message` 和 `details`。插件错误文本不能决定是否重发。

| 字段 | 含义 |
|---|---|
| `operation`、`id`、`current`、`registered` | 操作、槽位、回执时的选择以及工厂是否仍登记。撤下后 `current` 为空，注销失败时可能仍有登记。校验尚未确认 ID 时这三项为空。 |
| `published`、`publication` | 本次是否改变选择。`completed` 表示已经发布，`failed` 表示提交前失败，`not_applicable` 表示相同输入没有再次发布。已选版本仍可能等待依赖。 |
| `retirement` | 旧实例回收或本次回收检查的结果。`completed` 表示已确认完成，`pending` 表示仍需等待，`failed` 表示清理失败，`unknown` 表示未能取得确认。没有相关旧实例或回收问题时为 `not_applicable`。 |
| `release`、`remaining_images` | 按本槽位先前的动态库序号确认释放。已全部消失为 `completed`，仍在映射为 `pending`，发生隔离为 `failed`。没有需要撤下的旧镜像为 `not_applicable`。候选撤销失败或既有隔离另见 `errors` 和 `quarantined`。 |
| `revision`、`observed_revision` | 只有取得整批发布的确切修订号才填写 `revision`。快速替换或只收到发布后错误时它可以为空。`observed_revision` 是随后采样的作用域修订号，可能已发生其他变化。 |
| `stage`、`errors`、`unregister_error` | 首个失败阶段、按观察顺序保留的错误来源及原因、注销错误。子装配、回收、释放和注销可同时报错。`diagnostics_error` 仅表示附带状态读取失败。 |
| `restart_required`、`quarantined` | 当前宿主有隔离的镜像时需要重启进程。旧隔离也会列在这里，包括重复选择相同版本的情况。 |

例如，A 换到 B 后旧实例清理失败，`error.code` 为 `published_with_error`。先按 `current.name` 和 `current.sha256` 确认 B，再处理 `errors` 中的清理问题。若 `remove` 已经发布，当前选择应为空。两种情况都不要重复提交原命令。回滚需要独立审核并重新执行 `plan`。

| `error.code` | 自动部署时的处理方式 |
|---|---|
| `compiler_error` | 根据诊断修改源码。前一次成功生成的包保持原样。 |
| `restart_required` | 本次未发布。若 `error.details.changed` 列出启动设置，按[运行中的预算](#确认运行中的预算)核对差异，恢复原配置或按审核结果重启。若有隔离镜像，保存诊断并核对下次启动配置，再重启进程。 |
| `stale_plan` | 本次没有提交。重新查看当前版本和候选，确认后再提交。 |
| `published_with_error` | 选择已经生效。禁止重放。用 `inspect ID` 比对版本、摘要和观测修订号，用 `status` 比对 `mapped[].serial` 与 `remaining_images`。待完成时等待排空，隔离时安排重启。 |
| `outcome_unknown` | 请求已开始发送，未收到有效回执。即使连接已恢复也不自动重发。先查当前选择、修订和映射，再根据实际状态决定是否需要新的计划。 |
| `command_failed` | 有 `published: false` 时本次未发布，先处理拒绝原因和可能的回滚错误。检查隔离与残留登记，确认可以继续后重新预检。没有回执时先查证结果。 |

收到成功回执后无需重发。`publication` 为 `not_applicable` 时保留已有计划。重启会使旧令牌失效，并按启动配置重新选择，运行时的 `load` 和 `remove` 不会改写启动配置。
