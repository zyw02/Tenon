# 构建与验证

在源码根目录运行 `./verify`。验证命令使用 Bash 和 Python 3.11+，只构建底座和编写原生插件可直接用 [Rust 命令](../README.md#快速开始)。构建、测试和联调都可以从解压后的源码执行，无需连接代码托管平台。构建产物默认写入 `target/`，测试使用临时插件目录。自定义 `CARGO_TARGET_DIR` 时，请使用 `target/` 下的子目录或源码树外的路径。

| 命令 | 检查范围 |
| --- | --- |
| `./verify pr` | 首轮反馈。两套正向证明、独立整数约束、十一项联合回归，无需 Java 或 Node.js |
| `./verify merge` | 对干净合并候选复核首轮、工作区与 SDK、装配对照、十一项代表反例和受影响的检查 |
| `./verify build` | 从锁定依赖构建底座与 SDK，默认生成 `target/kernel/kernel` |
| `./verify test` | 入口与依赖边界、工作区测试、装配顺序对照 |
| `./verify check` | 包含 test，另查格式、Clippy、全功能构建、文档测试、独立 SDK 使用方、Cordis、Bridge、离线交付和原生加载器 |
| `./verify adapter` | 单独构建和测试可选的插件适配层，覆盖进程通信、DSH、OpenClaw 和 Claude Code |
| `./verify dylib` | 用 Rust 插件验证热替换、卸载、回退、服务、事件、Hook 和独立交付 |
| `./verify interop` | 在 dylib 基础上增加与原版 Cordis 的行为对照 |
| `./verify benchmark` | 在同一进程内通过两个动态库插件发起 1,000 次服务调用 |
| `./verify formal` | Verus 证明、Z3 检查、TLC 模型、内核和动态库的违规改动检出 |
| `./verify all` | 顺序运行 check、interop、formal 和 benchmark，任一失败即退出 |

## 按变更选择检查

形式化验证全部可选。开发者可以直接开 PR，普通 CI 只运行常规构建、测试和联调，不等待证明结果。要先看本次可选的验证范围，用 `--plan`，无需编译或安装证明工具。首轮会列出留待合并检查的项目。执行时可在另一个终端独立运行相关宿主测试。

```sh
git fetch origin
./verify pr --plan
./verify pr
```

需要复核合并候选时，在包含最新主干的干净提交上核对范围。默认基线为本地的 `origin/main`，也可显式指定本轮核验的完整基线提交号。使用合并队列时应当检出队列产生的整棵候选树。

```sh
./verify merge --base origin/main --plan
./verify merge --base origin/main --plan --json
./verify merge --base origin/main
```

- **首轮**始终运行两套 Verus 正向检查、Z3 整数约束及整个 [extension_contract](../tests/extension_contract.rs) 测试集。代码还未提交时也能运行。首轮默认省略 Rust 测试的调试符号，保留调试断言，尊重显式设置的 `CARGO_PROFILE_TEST_DEBUG`。首轮不会启动模型搜索、变异或打包。
- **合并检查**在独立快照内复核首轮、`cargo test --locked --workspace --all-targets` 和装配顺序，先跑对应的未改动测试，再让十一项准则的代表性违规改动逐个通过编译并触发指定行为失败。
- **追加检查**取[行为清单](contracts.toml)所有命中项的并集，补齐依赖的基线。也跟踪反例的实际源码位置、测试文件、重命名前后的路径和模型配置。涉及共享卸载判定时同时选中内核与动态库的证据。涉及宿主、SDK 或交付路径时追加 `check` 和 `interop`。全功能、独立使用方和跨端验收仍由相应集成检查负责。选中 `check` 时，由它执行工作区测试和装配对照，计划的 `included` 字段会列出二者。只有命令成功且日志确认二者完成，才能计入验收。
- **保守处理**对未登记路径、构建与依赖配置、验证调度代码及核心规则等改动，合并检查展开为完整形式化范围并加跑集成检查。无基线时可预览完整计划。执行合并检查必须有可验证的祖先基线和干净的工作树，结束时再次核对提交及基线。源码包可运行 `pr`、`formal` 和 `all`，无法单独证明两次提交之间的差异。
- **完整复验**不按路径删减。主干或候选的完整复查用 `./verify formal`，冻结发布候选用 `./verify all`，后者已经包含前者。发现漏选时对受影响的候选补跑完整检查，增加失败回放用例并修正映射。

Rust 反例只在同一轮的私有目录内复用增量编译产物，内核和动态库分别建目录，退出时清理。每个基线和变异都要求 Cargo 报告重新编译当前库并生成测试程序。动态库把构建和测试分开计时。每条变异仍须实际运行并触发指定测试失败。不会跨轮复用通过记录。

### 阅读结果

`pr`、`merge`、`formal` 会打印本次的独立报告目录，默认在 `target/verify-build/reports/` 下。设置 `CARGO_TARGET_DIR` 时从指定目录起算。入口检查失败时先看终端诊断。

| 文件 | 用法 |
| --- | --- |
| `plan.json` | 查提交、源码树、基线、工作区状态、规则摘要、命中路径、准则编号、必需项、延后项和未选中的全量项 |
| `results.jsonl` | 每行一个命令。按 `id` 查阶段、判据、退出码、时限、耗时及对应的编号日志。Rust 反例在对应编译步骤记录 `rebuilt`，测试另记可提取的编译与测试耗时 |
| `summary.json` | 分内核和动态库汇总已完成的正向证明、整数约束、模型和检出数，单列超时与尚未执行的必需项 |

只在完整命令退出码为 0 时报告该命令的范围通过。首轮通过仅覆盖正向证明、整数约束和联合回归。检查器遇到首个异常即停止，保留已写出的证据。反例必须触发证明义务失败、指定 TLC 违规，或编译成功后指定 Rust 测试失败。编译失败和零测试均不能证明检出。执行器用 `FAIL` 标记语义失败或反例未按预期检出，用 `ERROR`、`TIMEOUT`、`CANCELLED` 区分未完成的原因。单项超时会记录命令、基线或变异阶段及限时，外部强制停止导致的缺失结果同样按未完成处理。应按固定提交和基线重跑入口，编号日志中的临时路径只在当次执行期间有效。

### 维护行为清单

新增性质时，在[可靠性说明](../docs/reliability.md#形式化检查及范围)写清输入前提、生产判定、调用方责任和环境假设。可同步判定的 Rust 规则优先沿用 Verus。需要整数推导时用独立 Z3 检查前提可满足性和结论。需要枚举交错、检查活性时写明 TLA+ 模型边界和公平性条件，再用 TLC 检查。宿主兑现判定的过程用真实行为测试覆盖。

原有各工具脚本只负责自己的用例。`contracts.py` 读取同一批用例与清单，`acceptance.py` 负责选择和运行，`evidence.py` 统一记录并判断输出。修改规则后运行 `python3 -IB verification/test_contracts.py` 和 `./verify check`，新输入同步登记到 `inputs.toml`。模型、反例、测试组或代表用例改名时要更新清单并审查受影响的选择结果。

### 接入与交付检查

可直接对照 [命令入口](../verify) 和 [验证脚本](suites.sh) 定位失败的环节。

| 入口及脚本函数 | 实际检查 |
| --- | --- |
| `check()` → `cordis()` | 用锁定的 Cordis 版本做行为对照，并执行 `sh bridge/verification/check.sh --dsh` 检查跨进程调用。 |
| `check()` → `packages()` | 生成带动态库的 SDK 源码包，另以 `--source-only --with-compat5 --with-dylib` 打包并在解压后启动宿主帮助命令。 |
| `check()` → `packages()` | 解压离线 SDK 包。分别使用全新的 `CARGO_HOME`，以 `--offline --locked` 运行独立使用方和 `peer_cycle` 测试。 |
| `interop --cordis` → `delivery()` | 用 `tools/check_dylib.py --cordis` 验证动态库与 Cordis 行为，再从两个独立源码目录分别构建插件和宿主，验证交付和热替换。 |

### 环境

- 运行底座使用 64 位 GNU/Linux、Bash、Rustup、[Rust 1.98.1](../rust-toolchain.toml) 和系统链接器。加载动态库需要可用的 procfs 和支持可执行密封 memfd 的内核。构建原生插件不需要 Node.js 或 Python。
- 测试驱动使用 Python 3.11+，各项检查还会用到 rustfmt、Clippy、GNU coreutils、tar、cmp 和 unzip。check 和 interop 使用 Node.js 24 和 npm，Bridge 测试还需要 OpenSSL 命令行工具。可用 `PLUGIN_SDK_NODE` 指定 Node 的绝对路径。开发目录已有的 node_modules 不会被清空。
- pr 仅需下述 Verus 和配套 Z3，merge 按计划追加相应工具。formal 使用 Linux x86_64 版 Verus `0.2026.10.04.426d8b0`（含配套 Z3）、Java 17 和 TLC 1.7.4。设置 `AIOS_VERUS` 指向 verus 可执行文件，`AIOS_TLA_JAR` 指向 tla2tools.jar。也可放在 `target/proof-verus/verus-x86-linux/verus` 和 `target/tla2tools.jar`。工具缺失会报错，单项通过不能替代完整验收。

形式化工具需单独准备。以下是原始发行文件的 SHA-256，可在导入内网前核对。将 Verus 解压后保留同目录的 Z3 和配套文件。

```text
624018662868563a7bec0dd07be5e4dd0c3d61124b4b55105765884bf2d4d1a0  verus-0.2026.10.04.426d8b0-x86-linux.zip
936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88  tla2tools.jar
```

### 内网与离线使用

源码目录为只读时，将 `CARGO_TARGET_DIR` 指向独立的可写目录，避开源码目录及其父目录。验证入口在该目录下使用三个专用子目录，`kernel/` 存放 SDK 和可执行文件，`dylib-build/` 和 `verify-build/` 分别存放动态库和其他构建缓存。输出路径及这三个子目录不允许包含符号链接。npm 等工具缓存可与它们并列存放。源码导出仍需可写的 `target/` 目录。

临时工作目录 `TMPDIR` 必须位于源码树之外。请选用本级和上级目录均无项目级 Cargo 配置的路径。检测到此类配置时，验证会在调用 Cargo 前停止。用户级 Cargo 配置仍然生效。将 Cargo、Rustup 的用户目录和 npm 缓存、用户配置放在源码树外或根目录的 `target/` 下。相对路径按源码根目录解析，切换工作目录后仍使用同一份缓存。

验证入口使用本机目标和 Cargo 默认的构建目录结构。请保持用户配置中的 `build.target` 和 `build.build-dir` 未设置。若环境变量 `CARGO_BUILD_TARGET` 指定本机目标，验证时会还原为默认目录结构。

先安装所需工具链。如需内网镜像，在用户级配置（`$CARGO_HOME/config.toml` 和 `~/.npmrc`）中设置。独立交付验证会在临时目录中构建，不会复制项目根目录的镜像配置或凭据。在可访问依赖源的环境中运行 `./verify fetch` 预取锁定的依赖。该命令仅准备 Rust 和 JavaScript 依赖。离线机器还需要对应架构的编译工具、依赖缓存与所选验证项要求的本地工具。

```sh
export VERIFY_OFFLINE=1
./verify build
./verify test
./verify dylib
```

`VERIFY_OFFLINE=1` 使 Cargo 和 npm 仅使用本地依赖，缓存不全时返回错误。跨进程测试仍会使用本机回环网络和 Unix 套接字。测量时单独运行 `./verify benchmark`，查看 `ok`、`p95_ms`、`batch_ms` 和 `hwm_kib`。该用例测量插件间调用，不包含模型推理。

`./verify check` 还会模拟接收方联调。装有 Git 时，脚本在临时仓库打包并解压当前源码。没有 Git 时，使用独立源码副本。预取依赖后，脚本在新目录中离线构建底座和 SDK，运行动态装配示例，检查插件替换时调用方实例是否保持不变，以及卸载后是否仍有插件占用内存。

### 插件适配层

包含 `adapter/` 时，`./verify check` 会自动检查这个独立的 Cargo 工作区。单独验证时运行 `./verify adapter`。底座的默认构建不依赖适配层。未包含适配层的源码仍可运行底座的全部检查，单独指定 `adapter` 会明确提示缺少工作区。

适配层测试需要 Node.js 24.22.3 或更新的 24.x 版本及 npm。脚本在临时目录安装 [锁定的依赖](adapter-env/package.json)，使用 DSH 0.3.0-rc.4 和 OpenClaw 2026.11.1。无需配置个人工作目录。运行 `./verify fetch` 可预取 Rust 和 npm 依赖，之后可用 `VERIFY_OFFLINE=1 ./verify adapter` 离线验证。

检查包括 Rust 格式、Clippy、工作区测试、超过 30 秒的脚本回调及 Node.js 测试。常规验证使用脚本模拟的模型响应，不提供模型密钥，不调用付费模型。新增适配组件时，应同步维护 `verification/check_layout.py` 中的必需文件和测试清单。

### 同步完整源码

在已提交的 Git 工作区用 Git 和 Python 3.11+ 执行 `./verify source`，从当前提交导出 `target/kernel-source.tar`，逐文件核对提交内容和可执行权限后替换旧包，并输出提交号和 SHA-256。请解压到空目录，进入 `kernel/` 后运行上面的命令。导出只包含项目目录中的已提交文件。临时构建在 Git 工作区使用已跟踪文件的当前内容，新增文件需先执行 `git add`。解压目录按源码路径检查，排除构建缓存及本机隐藏配置，保留动态库链接配置。源码文件和父目录不允许使用符号链接。插件开发者使用的精简 SDK 包另由 [package-sdk.py](package-sdk.py) 生成。

`verify` 的 `project` 清单列出允许导出的顶层路径。`adapter/` 是可选工作区。提交中包含该目录时，先检查必需文件，再完整导出已跟踪的适配层源码和隐藏的插件声明。未提交的同名目录不会进入源码包。新增顶层路径需同步更新清单。导出前会核对完整提交树，发现未归类的路径就停止并保留上次的源码包。Git 工作区按 Git 的忽略规则检查未跟踪文件，包括隐藏目录中的额外入口。

构建、测试和 SDK 打包的必需文件列在 [inputs.toml](inputs.toml)。增删或重命名必需文件时同步更新这份清单。导出时从同一提交读取清单和源码，缺少必需文件就停止。清单只用于检查完整性，其他已跟踪的项目文件也会一并导出。

下面列出单独定位失败项时可用的命令。

## 工作区与公开接口

```sh
python3 -B verification/check_layout.py
cargo fmt --all --check
cargo clippy --workspace --locked --all-features --all-targets -- -D warnings
cargo test --locked -p kernel --all-targets
cargo test --locked --workspace --all-targets
cargo test --locked --workspace --all-features --all-targets
cargo test --locked --workspace --all-features --doc
cargo run --locked --example assembly_order -- --check
```

`-p kernel` 单独测试内核库，`--workspace` 覆盖整个工作区。入口检查区分默认宿主、库、示例和可选工具。装配顺序检查比较不同启停路径在相同目标配置下的服务、设置和监听器。另用[独立消费者](../sdk/consumer/)验证插件只需依赖公开 SDK。

## 动态库与应用嵌入

底座在 64 位 GNU/Linux 上运行，需要 procfs 和从密封 memfd 加载共享库的能力。仓库的集成测试驱动使用 Python 3.11 或更高版本。源码包的插件开发、构建、安装和运行只使用 Rust 命令行。

```sh
cargo fetch --locked
python3 -B tools/check_dylib.py --repeat 50
(cd native/dylib && cargo test --locked --workspace --all-features -- --test-threads=1)
cargo test --locked --manifest-path native/Cargo.toml --workspace --all-targets
cargo test --locked --manifest-path verification/native-composition/Cargo.toml --workspace --all-features
```

[动态库检查](../tools/check_dylib.py)使用临时运行目录。[本机控制测试](../sdk/interop/tests/commands.py)在目标端清空 PATH，验证 `kernel` 可独立导入配置、校验和安装插件。在线调用、换版和撤下均由同一个常驻进程处理。动态库检查还会运行公开示例，验证独立编译、增量契约、服务与监听器替换、加载失败回退、依赖恢复、宿主单独更新和实际卸载。还会启用[嵌入式动态库测试](../host/tests/embedding.rs)，该测试在普通 Cargo 运行中因需要配套制品而跳过。

**核对动态库入口宏。** 根工作区仍有五个成员。`plugin-entry` 是 `plugin-sdk` 的路径依赖，由根 `Cargo.lock` 锁定。Cargo 1.98.1 的 `--package` 可以按包 ID 选中已解析的依赖。`kernel prepare` 同时选中宿主与入口宏，这样可以直接复制这次构建的 `release/libplugin_entry.so`。在新目录验证，可排除旧产物的影响。

```sh
(
    set -eu
    scratch=$(mktemp -d)
    export PLUGIN_SDK_HOME="$scratch/sdk" PLUGIN_SDK_TARGET="$scratch/build"
    cargo pkgid --locked --offline --manifest-path host/Cargo.toml -p plugin-entry
    cargo run --locked --offline --bin kernel -- prepare
    cmp "$PLUGIN_SDK_TARGET/portable-v2/release/libplugin_entry.so" "$PLUGIN_SDK_HOME/metadata/libplugin_entry.so"
    "$PLUGIN_SDK_HOME/kernel" rebuild-host
    "$PLUGIN_SDK_HOME/kernel" build greeter --src sdk/interop/basic/dev.rs --dist "$scratch/dist"
)
```

用两个独立源码目录验证交付时，在两个目录分别执行 `cargo fetch --locked` 和 `cargo run --locked --bin kernel -- prepare`。设置 `PLUGIN_SDK_HOME` 指向集成方本机的测试 SDK，然后执行以下命令。`AUTHOR_ROOT` 与 `AUTHOR_SDK` 分别指向另一份源码和从该源码构建的 SDK。

```sh
python3 -B sdk/interop/tests/delivery.py --author-root "$AUTHOR_ROOT" --author-sdk "$AUTHOR_SDK"
```

该测试只在临时目录中安装两个经审核的示例版本。安装端清空 `PATH`，验证没有 Rust 工具链时仍能核对标识和安装。检查项包括两文件交付、错误清单与错误制品拒绝、原服务可用性、热替换、回退和卸载。

验证**更换入口宏后的双向交付**时，选用两份入口宏不同、运行库兼容的现成 SDK，均含 `kernel prepare` 生成的最小宿主和编译元数据。准备双方完整源码和配套的 rustc。进入集成方源码根目录，将上面三个变量设为绝对路径。先逐字节核对运行库和 SDK 相同、入口宏不同，再交换双方角色。每次交付前，测试都会调用两边的 `kernel sdk-id` 并要求结果相同。

```sh
(
    set -eu
    root=$PWD
    sdk=$PLUGIN_SDK_HOME
    cmp "$sdk/libplugin_abi.so" "$AUTHOR_SDK/libplugin_abi.so"
    cmp "$sdk/libplugin_sdk.rlib" "$AUTHOR_SDK/libplugin_sdk.rlib"
    status=0
    cmp -s "$sdk/metadata/libplugin_entry.so" "$AUTHOR_SDK/metadata/libplugin_entry.so" || status=$?
    test "$status" -eq 1
    PLUGIN_SDK_HOME="$sdk" python3 -B sdk/interop/tests/delivery.py --author-root "$AUTHOR_ROOT" --author-sdk "$AUTHOR_SDK"
    cd "$AUTHOR_ROOT"
    PLUGIN_SDK_HOME="$AUTHOR_SDK" python3 -B sdk/interop/tests/delivery.py --author-root "$root" --author-sdk "$sdk"
)
```

[跨包测试](native-composition/tests/product_profiles.rs)覆盖配置、服务切换与资源回收。对 Git 来源进行独立检查时，从当前仓库的已提交版本构建独立使用方。用文件 URI 表示目录，保留中文和空格。

```sh
uri=$(python3 -c 'from pathlib import Path; print(Path.cwd().as_uri())')
python3 -B verification/check_git_consumer.py "$uri" "$(git rev-parse HEAD)"
```

## 可组合性与可靠性

```sh
sh verification/prove.sh --mutations
sh verification/check.sh --mutations
python3 -B verification/runtime_mutations.py
python3 -B native/dylib/verification/check.py --mutations
python3 -B native/dylib/verification/runtime_mutations.py
```

源码级证明、有限状态模型和真实运行时测试分别提供证据。工具依赖、假设与覆盖范围见[可靠性说明](../docs/reliability.md#形式化检查及范围)。实现与测试的对应关系见[十一项验收要求](../docs/composability-status.md)。

## 其他接入方式

- [Cordis SDK 与 TypeScript](../sdk/cordis/README.md)。装好锁定的 JS 依赖后，可为动态库检查添加 `--cordis`。
- [跨进程与跨设备](../bridge/README.md)。运行 `sh bridge/verification/check.sh --dsh` 前按该文档准备参考环境。
- [发布工具](package-sdk.py)。使用 `--source-only --with-compat5 --with-dylib` 导出含宿主、插件示例和 Bridge 的 SDK 源码包。
