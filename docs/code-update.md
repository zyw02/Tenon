# 插件代码热更新

运行中的 Agent 可以在保留插件 ID、服务地址和会话账本的情况下更换代码。加载器负责识别代码变化和保留可回退版本，微内核负责提交装配、固定调用依赖和回收旧实例。两者共用原有的插件生命周期。

## 更新范围

| 交付物 | 更新方式 | 影响范围 |
| --- | --- | --- |
| 可信 Rust 动态库，Rust ABI 原型 | 插件用宿主发布的同一份 SDK 编译为 `dylib`，按插件选择已审核的制品 | [独立工作区](../native/dylib/README.md)通过内核装配接口与可选 Agent 文本工具接口验证，尚未接入命令行安装协议 |
| 可信 Rust 动态库，C ABI | 以 `cdylib` 构建成独立 `.so`，发布到 `native.trusted_dir` | 多个插件共享宿主进程。按插件独立替换，工具和 Hook 一起切换。仅支持启用了 `native-plugins` 的 GNU/Linux 宿主 |
| Rust 独立可执行文件 | 在构建机或现场编译，发布新二进制。工具声明 `"reload":"program"` | 同一插件的所有服务、工具和 Hook 一起生效。Rust 宿主继续运行 |
| 解释器脚本、插件包描述文件、命令 Hook | 以 `"reload":{"argument":1}` 指定 `args` 中从零开始计数的代码入口。入口和它引用的文件按原目录结构复制 | 对应工作进程。共享文件变化时，依赖它的插件一起更新 |
| DSH 本地模块 | 使用绝对模块路径，声明 `"reloadable":true`。本地依赖使用绝对路径并纳入同一份清单 | 同一 Node 运行时中的 DSH 插件一起重新挂载，避免复用旧模块缓存。仅更换其他工作进程时保留原 DSH 运行时 |
| 静态链接进宿主的 Rust 代码、固定运行库 | 通过 `code_update.externals` 列出需监测的绝对文件路径。内容偏离启动版本或无法读取时返回 `restart_required` | 交由部署系统重启宿主。加载器不会自行退出或启动第二个 Agent |

下文的命令行操作适用于现有 Agent。运行时通过 `install_native`、`install_worker` 或 `install_dsh_plugin` 登记新插件，通过 `reload_code` 更新已装配插件。C ABI 动态库默认参加代码更新，工作进程和 DSH 模块分别通过 `reload` 和 `reloadable` 启用。热更新沿用登记时的槽位和能力声明。改变接口、权限或服务地址需要重新登记和装配。

## 发布与回退

1. **计算影响范围。** 加载器只处理当前装配中的可更新插件。独立文件按内容计算 SHA-256。多文件发布从每个入口沿导入关系查找所有依赖，对比文件路径和摘要。一次发布中，所有受影响的插件共用一个候选装配。内核再根据服务依赖决定哪些使用方需要重新启动。
2. **准备新版。** 加载器在私有目录复制并校验候选文件。新实例从副本启动，接受原有协议、能力和工具目录检查。已上线的版本继续服务。候选启动失败或基准修订过期时，底座撤销候选登记，保留原装配和回退记录。
3. **一次提交。** 内核在同一修订中发布全部新绑定。旧调用使用受理时的代码和依赖，新调用通过新绑定执行。内容未变时复用原实例，不增加修订号。
4. **退役与回退。** 旧实例结束调用并完成清理后退出。加载器另保留上一组成功发布的代码。显式回退从保留副本重建实例，重新核对摘要，再按同一流程提交。失败不消耗回退记录。可更新插件的成员变化时清空旧记录，防止撤下的插件被回退操作重新启用。

回退范围是当前宿主进程内的上一次代码发布。Agent 会话使用原账本。插件私有内存、外部写入和已经执行的命令不会随代码回退。操作方按当前修订选择回退或发布修复版本。重启后从发布目录重新加载，需长期保留的版本应同步更新发布目录。

## 可信 Rust 动态库

本节说明 Agent 命令行的 `native-plugins` 加载器。需要多个实例共享执行线程时，参阅独立的 [Rust ABI 宿主原型](../native/dylib/README.md#执行线程如何分配)。两个加载器使用不同的制品格式和卸载条件。

插件以独立的 `.so` 交付，宿主可按需装卸，无需为每个插件启动子进程。只登记插件时不加载代码。每份已加载的库使用一个执行线程，同一实例的调用顺序执行，多个实例可以并行。插件自行登记的后台任务另计。换版期间，新旧实例会短时共存。宿主在卸载期间临时创建监督线程，限制等待线程退出和系统关闭动态库的时间。

### 接口与信任范围

插件使用 `native/sdk` 实现 `Plugin`，通过 `export!` 导出 C ABI 入口 `aios_native_v1`。插件在库内创建和销毁自身对象。宿主保留所有服务接口和调用结果，只在调用期间借出输入、输出缓冲区和取消标志。双方不交换 Rust 对象、虚函数表或释放函数。Agent 适配器用 JSON 表达业务数据，单次输入和输出各限 1 MiB。

| 宿主操作 | 插件实现 |
| --- | --- |
| 识别、启动、检查能力 | 库的 `ID` 与登记名一致，`start` 接收配置，`describe` 返回的能力集合与登记内容一致 |
| 工具目录与调用 | `tool.list` 返回工具声明，`tool.execute` 接收工具调用并返回结果。可取消工具须响应 `Cancellation` |
| 工具 Hook | `hook.before_tool`、`hook.guard_tool`、`hook.after_tool` 分别对应调用前修改或拦截、执行前裁决、执行后处理。未支持的能力在登记时返回 `unsupported` |
| 停用 | 后台工作通过 SDK 的 `Tasks::spawn` 登记并响应停止信号，全部退出后执行 `stop`，再销毁插件对象 |

只允许经审核的 SDK v1 插件进入宿主进程。发布方须控制发布目录、上级目录和缓存目录的写权限。库及其依赖不得留下脱离 SDK 的线程、信号处理器、跨线程回调或指向库内的全局引用，初始化和析构代码也须遵守。宿主会检查文件摘要、入口、动态依赖及阻止卸载的 ELF 标志。检查无法保证任意原生代码的行为。未经审核或需独立故障隔离的代码使用工作进程，并由部署环境限制权限。

### 卸载判定

| 阶段 | 底座的处理 |
| --- | --- |
| 装配 | 每次加载都创建独立的只读内存文件，复核 SHA-256 并封存内容，再调用 `dlopen`。即使回退时还有旧版调用，相同代码的两次加载也使用不同的文件身份 |
| 切换 | 新版通过启动和接口检查后，内核一次提交服务绑定。新调用进入新版，已接纳的调用使用原工具及后续 Hook。上一版只需保留可回退文件，无需一直运行 |
| 停止 | 内核确认旧实例不再被使用后，通过 `Context` 登记的清理动作关闭调用入口。执行线程处理完已接收的请求，等待 SDK 登记的任务退出并清理实例 |
| 关闭 | 监督线程等待执行线程完全退出，包括线程局部变量的析构。只有插件确认清理成功、线程已退出且只剩加载器持有代码时，才能对该库调用一次 `dlclose` |
| 确认 | `dlclose` 成功后，按设备号和 inode 核对 `/proc/self/maps`。确认该库的代码段及数据段全部消失后，才关闭文件描述符、释放额度并累计成功次数 |

启动失败的候选也执行清理。停止失败、线程退出超时或无法确认映射消失时，加载器保留文件描述符和额度，将异常原因写入 `inspect_code` 并报告 `restart_required`。未能确认线程退出时不调用 `dlclose`。已经发起的 `dlclose` 超时后不重复调用。加载器拒绝为同一插件再加载新版本，直至宿主重启。操作系统释放代码映射后，宿主分配器仍可能保留可复用的内存。

### 构建与装配

在仓库根目录执行以下命令。加载器面向使用 glibc 的 64 位小端 Linux，要求系统支持可执行的 `memfd`、文件封存和读取 `/proc/self/maps`。示例发布目录须预先创建并由可信发布方独占写权限。

```sh
export CARGO_TARGET_DIR="$PWD/target/agent-poc"
export PLUGINS=/srv/aios/native
AIOS_TOOL_VERSION=v1 cargo +1.98.1 build --locked --manifest-path agent/Cargo.toml \
  --features provider-http,native-plugins --bin aios-agent --example native_tool
install -m 0500 "$CARGO_TARGET_DIR/debug/examples/libnative_tool.so" "$PLUGINS/counter.new"
mv -f "$PLUGINS/counter.new" "$PLUGINS/counter.so"
```

将以下字段并入现有配置。示例宿主启动后，`counter` 已登记，只有选中它的装配才加载动态库。

```json
{
  "native": {
    "trusted_dir": "/srv/aios/native",
    "max_image_bytes": 33554432,
    "max_live_per_id": 3,
    "lifecycle_timeout_ms": 5000,
    "plugins": [{"id": "counter", "capabilities": ["tool", "guard_tool"]}]
  }
}
```

运行中也可省略 `plugins`，改用 `{"operation":"install_native","plugin":{"id":"counter","capabilities":["tool","guard_tool"]}}` 登记。控制请求只能指定插件名，加载路径由宿主确定。下列操作中的修订号取自最近一次 `inspect_code`。

1. 提交 `{"operation":"assemble","expected_revision":7,"layout":{"driver":"rust","tools":["counter"],"hooks":["counter"]}}` 启用工具和 Hook。
2. 将 `AIOS_TOOL_VERSION` 改为 `v2`，只构建并发布 `--example native_tool`。提交 `reload_code` 或启用 `code_update.watch_ms`。回退使用 `rollback_code`。部署预编译的库时，运行设备无需源码和编译器。
3. 提交不含该插件的装配。查询 `inspect_code.native.images`，确认对应记录消失后，可用 `{"operation":"uninstall","id":"counter"}` 删除登记。保留登记则可随时再次装配。

上例列出三项默认限制。`max_image_bytes` 限制所有已预留的库文件总字节数，含候选、退役中和隔离中的版本，不包含堆、栈和缓存。`max_live_per_id` 限制同一插件同时保留的版本数，历史更新次数不限。在线换版至少需要两个名额，若还有更早的调用未结束则需要额外名额。启用文件监测后，容量不足的版本会在额度释放后重试。`lifecycle_timeout_ms` 分别限制启动、每次能力检查和停止阶段的等待时间。业务调用使用自身的取消协议，长调用可能延后回收。

## 工作进程与通用更新配置

下列字段并入现有 Agent 配置。入口采用绝对路径，路径上的文件和目录须由可信发布方管理，不接受符号链接。

```json
{
  "workers": [
    {
      "id": "counter",
      "program": "/srv/aios/tools/counter",
      "args": [],
      "capabilities": ["tool"],
      "reload": "program"
    }
  ],
  "code_update": {
    "watch_ms": 1000,
    "cache": "/srv/aios/code-cache",
    "max_bytes": 134217728,
    "max_cache_bytes": 402653184
  }
}
```

将 `counter` 加入装配的 `tools`。独立程序先写入同一文件系统的临时文件，再原子替换入口文件。按需启用自动检查，省略 `watch_ms` 时仅手动更新。自动检查周期为 50 至 3,600,000 毫秒。自动检查发现相同的启动失败版本或刚刚回退的版本时会跳过，操作方可显式重试。

`cache` 指向已有、可执行且仅允许受信用户写入的目录，默认使用系统临时目录。默认每组最多复制 128 MiB，缓存总额默认为单组上限的三倍。总额计算当前版本、回退版本、私有候选和未结束调用持有的文件。额度不足时拒绝候选，保留仍在使用的版本。此额度按当前加载器复制的文件内容计算，插件自行写入的数据和强制终止后遗留的目录由部署环境管理。

仓库中的 `agent/examples/reloadable_tool.rs` 可用于验证 Rust 工具换版。在构建机执行下列命令，将 `TOOLS` 指向已有发布目录。切换 `AIOS_TOOL_VERSION` 后再次构建和发布即可触发自动更新。终端使用预编译制品时无需附带 Rust 源码和编译器。

```sh
export CARGO_TARGET_DIR="$PWD/target/agent-poc"
export TOOLS=/srv/aios/tools
AIOS_TOOL_VERSION=v1 cargo +1.98.1 build --locked --manifest-path agent/Cargo.toml \
  --features provider-http --example reloadable_tool
install -m 0755 "$CARGO_TARGET_DIR/debug/examples/reloadable_tool" "$TOOLS/counter.new"
mv -f "$TOOLS/counter.new" "$TOOLS/counter"
```

按行通过 Agent 控制接口提交 JSON。每次写入使用最近一次查询取得的修订号。

| 请求 | 结果 |
| --- | --- |
| `{"operation":"inspect_code"}` | 返回 `revision`、运行中和已撤下的版本摘要、可回退版本、缓存用量、最近一次加载错误和需重启的文件 |
| `{"operation":"reload_code","expected_revision":7}` | 检查全部已装配的可更新插件。返回提交后的修订号和代码变化的插件 ID。无变化时 `changed` 为空。没有可更新插件时返回 `unsupported` |
| `{"operation":"rollback_code","expected_revision":8}` | 从上一次成功发布的副本恢复，成功后消耗这次回退机会 |
| `{"operation":"inspect"}` | 查询所有组件的激活修订号，包括随依赖变化重新启动的组件 |

## 共享代码的发布清单

多个文件一起升级时，在 `code_update.manifest` 中配置清单的绝对路径。所有可更新的本地入口都位于清单目录下。先写入代码文件，再用发布工具原子替换清单。自动检查以清单声明的摘要为准，未发布的文件修改不会触发更新。

构建输入为一份 JSON 对象，键是文件路径，值是它直接依赖的文件列表。所有路径相对清单目录。共享依赖和循环导入都可表示。单份清单上限为 1 MiB、4,096 个文件和 16,384 条导入关系。

```json
{
  "counter": [],
  "tool.mjs": ["lib/shared.mjs"],
  "hook.mjs": ["lib/shared.mjs"],
  "lib/shared.mjs": []
}
```

```sh
python3 agent/tools/publish_code.py graph.json /srv/aios/tools/release.json
```

也可以在发布目录对可直接运行的 JS 入口执行 esbuild 依赖分析，再将生成的 `inputs` 与描述文件、数据文件和独立二进制的依赖声明合并。下列命令从仓库根目录执行，`graph.json` 仅需列出额外文件与依赖。

```sh
(cd /srv/aios/tools && esbuild tool.mjs hook.mjs --bundle --platform=node --format=esm \
  --outdir=analysis --metafile=inputs.json)
python3 agent/tools/publish_code.py graph.json /srv/aios/tools/release.json \
  --esbuild-metafile /srv/aios/tools/inputs.json
```

运行时动态选择的路径、通过描述文件读取的资源以及原生库依赖需要由发布方明确声明。包内引用应保持相对路径。固定的解释器、宿主 SDK 和按包名解析的 DSH 服务仍由部署环境提供。摘要用于发现内容变化和核对副本，发布权限和来源认证由部署环境负责。

## 复测

```sh
export RUSTUP_TOOLCHAIN=1.98.1
export CARGO_TARGET_DIR="$PWD/target/agent-poc"
cargo build --locked --manifest-path agent/Cargo.toml --features provider-http --bin aios-agent
python3 -B agent/tests/hot_update.py --agent "$CARGO_TARGET_DIR/debug/aios-agent"
```

加上 `--node "$AIOS_NODE" --dsh-root "$AIOS_DSH_ROOT" --openclaw-core "$AIOS_OPENCLAW_CORE"` 运行跨生态更新测试。可再加 `--esbuild /path/to/esbuild` 检查静态导入识别。测试通过本地模型接口执行，不访问外部模型服务。

GNU/Linux 动态库测试独立编译插件并从宿主进程外核对映射、文件描述符、线程和子进程。以下命令沿用上面的工具链和构建目录。

```sh
cargo test --locked --manifest-path native/Cargo.toml --workspace --all-targets
cargo build --locked --manifest-path agent/Cargo.toml --features provider-http,native-plugins \
  --bin aios-agent --example native_tool
python3 -B agent/tests/native_libraries.py --agent "$CARGO_TARGET_DIR/debug/aios-agent" \
  --example "$CARGO_TARGET_DIR/debug/examples/libnative_tool.so" \
  --versions 64 --cycles 128
```

额外传入 `--node "$AIOS_NODE" --dsh-root "$AIOS_DSH_ROOT" --openclaw-core "$AIOS_OPENCLAW_CORE"`，可检查动态库替换与撤下期间，OpenClaw Loop、DSH 工具和 Claude Code 命令 Hook 的调用结果、组件实例及进程号。

复测长时间装卸时，使用 `CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release` 和相同的宿主、特性及示例参数，将脚本中的 `debug` 改为 `release`、`--cycles` 改为 `1024`。为便于比较 PSS，测量期间只启动一份该宿主。
