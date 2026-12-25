# 本地检查与回归验证

以下命令均在仓库根目录执行。Rust 版本见 [rust-toolchain.toml](../rust-toolchain.toml)。完整的持续集成步骤见 [CI 配置](../.github/workflows/ci.yml)。

## 工作区与公开接口

```sh
python3 -B verification/check_layout.py
cargo fmt --all --check
cargo clippy --workspace --locked --all-features --all-targets -- -D warnings
cargo test --locked -p "$(cargo pkgid --locked)" --all-targets
cargo test --locked --workspace --all-targets
cargo test --locked --workspace --all-features --all-targets
cargo test --locked --workspace --all-features --doc
cargo run --locked --example assembly_order -- --check
```

`cargo pkgid --locked` 返回仓库根目录对应的内核包标识，供 `cargo test -p` 单独测试内核的默认特性。入口检查区分默认宿主、库、示例和可选工具。装配顺序检查比较不同启停路径在相同目标配置下的服务、设置和监听器。另用[独立消费者](../sdk/consumer/)验证插件只需依赖公开 SDK。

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

用两个独立源码目录验证交付时，在两个目录分别执行 `cargo fetch --locked` 和 `cargo run --locked --bin kernel -- prepare`。设置 `PLUGIN_SDK_HOME` 指向集成方本机的测试 SDK，然后执行以下命令。`AUTHOR_ROOT` 与 `AUTHOR_SDK` 分别指向另一份源码和从该源码构建的 SDK。

```sh
python3 -B sdk/interop/tests/delivery.py --author-root "$AUTHOR_ROOT" --author-sdk "$AUTHOR_SDK"
```

该测试只在临时目录中安装两个经审核的示例版本。安装端清空 `PATH`，验证没有 Rust 工具链时仍能核对标识和安装。检查项包括两文件交付、错误清单与错误制品拒绝、原服务可用性、热替换、回退和卸载。

[跨包测试](native-composition/tests/product_profiles.rs)覆盖配置、服务切换与资源回收。对 Git 来源进行独立检查时，运行 `python3 verification/check_git_consumer.py "file://$PWD" "$(git rev-parse HEAD)"`，该命令读取已提交的源码。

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
- [发布工具](package-sdk.py)。使用 `--source-only --with-compat5 --with-dylib` 导出含宿主、插件示例和 Bridge 的完整源码包。
