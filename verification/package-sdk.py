"""Package auditable SDK sources or add locked dependencies for offline use."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
from cargo_workspace import reduce_workspace

ROOT = Path(__file__).resolve().parents[1]
VERSION = tomllib.loads((ROOT / "sdk/Cargo.toml").read_text())["package"]["version"]
NAME = f"plugin-sdk-{VERSION}"
CORDIS = Path("sdk/cordis")
CORDIS_TESTS = "verification/concurrency/cordis-sdk"
BRIDGE_FILES = (
    "bridge/Cargo.toml", "bridge/Cargo.lock", "bridge/README.md",
    "bridge/src/**/*.rs", "bridge/examples/**/*.rs", "bridge/examples/assembly.json", "bridge/tests/*.rs",
    "bridge/cordis/*.mjs", "bridge/cordis/*.d.mts",
    "bridge/examples/lang/*.mjs", "bridge/examples/lang/*.py", "bridge/examples/lang/*.swift",
    "bridge/go/go.mod", "bridge/go/**/*.go", "bridge/python/*.py", "bridge/swift/*.swift",
    "bridge/verification/*.py", "bridge/verification/*.sh",
    "bridge/verification/*.mjs", "bridge/verification/*.mts",
    f"{CORDIS_TESTS}/package.json", f"{CORDIS_TESTS}/package-lock.json",
    "docs/ctx-sdk/node-link.md", "docs/ctx-sdk/bridge-guide.md", "tests/target_overlay.rs",
)
COMPAT_FILES = (
    "bridge/compat5/Cargo.toml", "bridge/compat5/Cargo.lock", "bridge/compat5/README.md",
    "bridge/compat5/src/**/*.rs", "bridge/compat5/tests/*.rs",
)
DYLIB_FILES = (
    "examples/README.md", "examples/greeting-plugin/Cargo.toml", "examples/greeting-plugin/README.md",
    "examples/greeting-plugin/src/*.rs", "examples/greeting-plugin/tests/*.rs",
    "examples/dynamic-assembly/README.md", "examples/dynamic-assembly/*.rs",
    "examples/dynamic-assembly/profile.json", "examples/dynamic-assembly/commands.txt",
    "examples/dynamic-assembly/run.py",
    "host/Cargo.toml", "host/src/**/*.rs", "host/tests/*.rs", "tools/cargo_workspace.py", "tools/check_dylib.py",
    "sdk/interop/README.md", "sdk/interop/*.py", "sdk/interop/allowed-plugins.json",
    "sdk/interop/profiles/*/profile.json",
    "sdk/interop/basic/*.rs", "sdk/interop/tutorial/*.rs", "sdk/interop/tutorial/profile.json",
    "sdk/interop/*/Cargo.toml", "sdk/interop/*/Cargo.lock", "sdk/interop/*/src/*.rs",
    "sdk/interop/tests/*.rs", "sdk/interop/tests/*.mjs", "sdk/interop/tests/*.py",
    "native/dylib/.cargo/config.toml", "native/dylib/Cargo.toml", "native/dylib/Cargo.lock",
    "native/dylib/src/**/*.rs", "native/dylib/sdk/Cargo.toml", "native/dylib/sdk/build.rs",
    "native/dylib/sdk/src/*.rs", "native/dylib/tests/**/*.rs",
    "native/dylib/verification/late_listener.py", "native/dylib/verification/late_listener.rs",
    "docs/ctx-sdk/dylib.md", "docs/ctx-sdk/dylib-api.md", "docs/ctx-sdk/plugin-tutorial.md",
    "docs/ctx-sdk/handbook-*.md",
    "native/Cargo.toml", "native/shared/*.rs", "native/src/**/*.rs", "native/sdk/Cargo.toml", "native/sdk/src/**/*.rs",
)
KERNEL_SOURCE_FILES = (
    "examples/*.rs", "tests/*.rs", "tests/behavior_compare/*.mjs",
    "native/Cargo.lock",
)
GUIDES = ("quickstart", "sdk", "ctx", "release-api", "compatibility", "channels", "protocol", "manifest")
INCLUDE = (
    "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "src/**/*.rs", "sdk/Cargo.toml",
    "sdk/src/**/*.rs", "sdk/consumer/Cargo.toml", "sdk/consumer/Cargo.lock",
    "sdk/consumer/src/*.rs", "sdk/consumer/src/request.json", "sdk/examples/*.rs",
    "sdk/macros/Cargo.toml", "sdk/macros/src/**/*.rs", "sdk/tests/*.rs",
    "sdk/cordis/*.mjs", "sdk/cordis/*.d.mts", "sdk/cordis/README.md",
    "sdk/cordis/package.json", "sdk/cordis/package-lock.json",
    "sdk/cordis/tests/*.test.mjs", "sdk/cordis/tests/types.mts", "sdk/cordis/examples/*.mjs",
    "docs/ctx-sdk/*.schema.json", "docs/ctx-sdk/examples/*.json",
    "docs/ctx-sdk/developer.html",
    *(f"docs/ctx-sdk/{name}.md" for name in GUIDES),
)


def offline_guide(path: Path) -> str:
    """Omit explicitly marked repo-only sections, retaining strict link checks."""
    result = []
    source_only = False
    for line in path.read_text().splitlines(keepends=True):
        if line.strip() == "<!-- repository-only -->" and not source_only:
            source_only = True
        elif line.strip() == "<!-- /repository-only -->" and source_only:
            source_only = False
        elif "repository-only -->" in line:
            raise ValueError(f"unexpected documentation marker in {path}")
        elif not source_only:
            result.append(line)
    if source_only:
        raise ValueError(f"unclosed documentation marker in {path}")
    return "".join(result).rstrip() + "\n"


def stage(destination: Path, *, bridge: bool = False, compat5: bool = False,
          source_only: bool = False, dylib: bool = False) -> None:
    if compat5 and not bridge:
        raise ValueError("the optional protocol driver requires the bridge")
    if json.loads((ROOT / CORDIS / "package.json").read_text())["version"] != VERSION:
        raise ValueError("Rust and Cordis SDK versions differ")
    patterns = INCLUDE + (BRIDGE_FILES if bridge else ()) + (COMPAT_FILES if compat5 else ())
    if dylib:
        patterns += DYLIB_FILES
        if source_only:
            patterns += KERNEL_SOURCE_FILES
    for pattern in patterns:
        files = sorted(ROOT.glob(pattern))
        if not files:
            raise ValueError(f"missing input {pattern}")
        for source in files:
            if not source.is_file() or source.is_symlink() or not source.resolve().is_relative_to(ROOT):
                raise ValueError(f"unexpected input {source}")
            target = destination / source.relative_to(ROOT)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, target)
    if not dylib:
        reduce_workspace(destination, sdk=True)
    intro = (ROOT / "sdk/README.md").read_text()
    if source_only:
        intro = """# 插件 SDK 源码

此包仅含底座与插件 SDK 源码、文档、配置示例、验证脚本与依赖锁文件。首次构建需联网获取锁定的依赖或使用已有缓存。

~~~sh
cargo +1.98.1 fetch --locked --manifest-path sdk/Cargo.toml
cargo +1.98.1 test --locked -p plugin-sdk --all-features
~~~
"""
        if bridge:
            intro += """
## 启动独立节点

Linux 上需要 Rust 1.98.1 和 /usr/bin/python3（3.11 以上）。在本目录执行后，输入 status 查看两个工作进程，输入 stop 退出。此示例不需要 Node.js 或外部宿主。

~~~sh
cargo +1.98.1 fetch --locked --manifest-path bridge/Cargo.toml
cargo +1.98.1 run --locked --manifest-path bridge/Cargo.toml --no-default-features --features cli --bin aios-node -- run bridge/examples/assembly.json --stdio
~~~

包含离线依赖的版本另行打包。下列各文档中的离线命令需要提前拉取相应依赖。完整语言端点验证见节点接入说明。
"""
    links = "　·　".join(f"[{title}](docs/ctx-sdk/{doc}.md)" for title, doc in zip(
        ("快速入门", "SDK 接口", "ctx 上下文", "内置 Rust 插件接口", "兼容范围", "并发控制", "ctx 信封", "插件清单与运行配置"),
        GUIDES, strict=True))
    if bridge:
        links += "　·　[跨进程及跨设备装配](bridge/README.md)"
    if compat5:
        links += "　·　[外部协议适配器](bridge/compat5/README.md)"
    if dylib and source_only:
        intro = """# 插件 SDK 与动态库联调源码

插件开发统一使用 `plugin-sdk`。内置和 Rust dylib 模式使用相同的插件入口、服务、事件及 Hook 声明。

含异步入口的 SDK 插件默认自适应调节并发数。服务、事件和 Hook 共享实例额度。要求同一实例一次只处理一项请求时，请在 `#[plugin(...)]` 中指定 `scheduling = Scheduling::SINGLE`。详见[插件并发控制](docs/ctx-sdk/channels.md)。

本包包含底座、SDK、Cordis 适配接口、动态库装载器、示例和依赖锁文件。首次构建需获取锁定的第三方依赖。

## 启动底座

根工作区包含内核、宿主、SDK 和宏。底座进程 `plugin-host` 的唯一入口是 [host/src/main.rs](host/src/main.rs)。[宿主库](host/src/lib.rs) 支持在应用的 Tokio 运行时中进行相同的插件装配。[内核](src/lib.rs) 可单独构建。`DylibLoader` 在宿主进程内加载动态库。插件只实现 `apply`，由底座按 profile 加载。独立示例、测试和跨进程工具按需运行。

在 Linux x86_64 GNU 环境的包根目录启动空底座，无需配置模型或智能体。

~~~sh
cargo run --locked
~~~

进程在前台常驻，按 Ctrl+C 退出。按 profile 启动和加载插件的步骤见[底座进程入口](docs/ctx-sdk/handbook-host.md#底座进程入口)。

## 插件开发与动态装配

[两个入门示例](examples/README.md)复用同一份服务插件源码。第一个检查服务注册、调用和撤回，第二个在标准宿主中验证动态库热替换和依赖恢复。

开发机与目标机可在各自目录中独立构建 SDK，运行 `python3 sdk/interop/lab.py sdk-id` 比对兼容标识。每个版本的交付目录只含一个 .so 和 plugin.json。详见[独立构建和安装](docs/ctx-sdk/handbook-runtime.md#不同单位独立构建)。

~~~sh
cargo test --locked -p greeting-plugin
cargo fetch --locked
python3 -B examples/dynamic-assembly/run.py
~~~

## 验证插件装配

以下命令构建同一个宿主，并启用联调示例。

~~~sh
cargo +1.98.1 fetch --locked --manifest-path host/Cargo.toml
python3 sdk/interop/lab.py prepare
python3 sdk/interop/lab.py check --late-build
~~~

输出位于 `target/dylib-lab/`，用 `python3 sdk/interop/lab.py console` 启动交互宿主。
开始开发请看[统一插件入口](docs/ctx-sdk/handbook-plugins.md)。新增服务、事件与 Hook 契约可随经批准的插件交付，宿主无需预编译业务契约。
[运行时发现示例](docs/ctx-sdk/handbook-runtime.md#已运行的插件如何调用新服务)使用 `prepare --minimal` 准备无业务契约的宿主，装载、换版和复测命令见[示例指南](sdk/interop/README.md)。
在相同环境运行 `python3 sdk/interop/scoped_memory.py`，可观察[记忆召回功能](docs/ctx-sdk/handbook-runtime.md#动态启停记忆召回)随依赖启停，父插件保持可用。
"""
        if bridge:
            intro += "\n[跨进程与跨设备装配](bridge/README.md)由可选模块提供，可独立构建。\n"
    elif dylib:
        intro = """# AIOS Rust 动态库插件开发

先阅读[插件开发与 profile 装配指南](docs/ctx-sdk/plugin-tutorial.md)。服务调用方、提供方、流程插件和审批插件分别构建，并使用配套的 SDK 与共享契约。制品与宿主的 ABI 不匹配时，需要配套重编。

建议在解压目录执行 `python3 sdk/interop/lab.py check`，自动核对服务互调、事件通知、Hook 裁决、在线换版和异常回退。手动演示时可直接启动单进程宿主。

~~~sh
LD_LIBRARY_PATH="$PWD/runtime" ./runtime/plugin-host ./runtime/plugins
~~~

依次输入下列命令。审批插件只注册事件和 Hook。13 被拒绝，42 获准后执行一次。换入 guard2 后，同一个请求由第二版处理。撤销审批插件后，流程插件拒绝未获批准的请求。

~~~text
load unit-a
load unit-b
load unit-flow
load unit-guard
action 13
action 42
stats
load guard2
action 42
remove guard
action 42
status
stop
~~~

下文为完整 Rust SDK 的通用说明。动态库目前支持的接口范围以联调指南为准。

""" + intro
    if dylib:
        links += ("　·　[离线开发者文档](docs/ctx-sdk/developer.html)"
                  "　·　[插件开发与 profile 装配](docs/ctx-sdk/plugin-tutorial.md)"
                  "　·　[动态库构建与接口边界](docs/ctx-sdk/dylib-api.md)")
    (destination / "README.md").write_text(intro.rstrip() + "\n\n" + links + "\n")
    for input_file in destination.rglob("*.md"):
        guide = offline_guide(input_file)
        input_file.write_text(guide)
        for href in re.findall(r"\]\(([^)]+)\)", guide):
            if href.startswith("https://"):
                continue
            path = href.split("#", 1)[0]
            target = (input_file.parent / path).resolve() if path else input_file.resolve()
            if not target.is_relative_to(destination) or not target.is_file():
                raise ValueError(f"broken SDK link {input_file.name} -> {href}")
    if source_only:
        for src in destination.rglob("*"):
            if src.is_file():
                data = src.read_text(encoding="utf-8")
                if "\x00" in data or src.suffix in (".so", ".dll", ".dylib", ".exe", ".a", ".rlib", ".wasm"):
                    raise ValueError(f"non-source payload {src}")
                # Block stale crate paths in examples, generated HTML, macros and lockfiles.
                if re.search(r"(?:aios[-_](?:(?:rust|native)[-_])?sdk|@aios/cordis[-_]sdk)(?![a-z0-9])", data, re.I):
                    raise ValueError(f"product-specific SDK import in {src.relative_to(destination)}")
        checksums(destination)
        return
    # Resolve only the pinned SDK dependencies, never the local node_modules,
    # developer config, experimental DSH tree, or npm authentication files.
    js = destination / CORDIS
    for package in [js] + ([destination / CORDIS_TESTS] if bridge else []):
        subprocess.run(["npm", "ci", "--offline", "--include=dev", "--no-bin-links",
                        "--ignore-scripts", "--no-fund", "--no-audit"], cwd=package,
                       check=True, stdout=subprocess.DEVNULL)
        (package / "node_modules/.package-lock.json").unlink(missing_ok=True)
    subprocess.run(["npm", "pack", "--offline", "--ignore-scripts", "--silent",
                    "--pack-destination", str(destination)], cwd=js,
                   check=True, stdout=subprocess.DEVNULL)
    if not (destination / f"plugin-sdk-cordis-{VERSION}.tgz").is_file():
        raise ValueError("Cordis SDK package missing")
    subprocess.run(["cargo", "vendor", "--manifest-path", "sdk/Cargo.toml", "--sync",
                    "sdk/consumer/Cargo.toml",
                    *(["--sync", "bridge/Cargo.toml"] if bridge else []),
                    *(["--sync", "bridge/compat5/Cargo.toml"] if compat5 else []),
                    *(["--sync", "native/dylib/Cargo.toml"] if dylib else []),
                    "--locked", "--offline", "--versioned-dirs",
                    "vendor"], cwd=destination, check=True, stdout=subprocess.DEVNULL)
    (destination / ".cargo").mkdir()
    (destination / ".cargo/config.toml").write_text(
        '[source.crates-io]\nreplace-with = "vendored-sources"\n\n'
        '[source.vendored-sources]\ndirectory = "vendor"\n')
    checksums(destination)


def checksums(destination: Path) -> None:
    files = sorted(f for f in destination.rglob("*") if f.is_file() and f != destination / "SHA256SUMS")
    digest = []
    for entry in files:
        if entry.is_symlink() or not entry.resolve().is_relative_to(destination):
            raise ValueError(f"unexpected file {entry}")
        name = entry.relative_to(destination).as_posix()
        if "rutis" in name.lower() or (entry.name in {"Cargo.lock", "Cargo.toml", "go.mod",
                "package.json", "package-lock.json"} and b"rutis" in entry.read_bytes().lower()):
            raise ValueError(f"external reference runtime in package: {name}")
        digest.append(f"{hashlib.sha256(entry.read_bytes()).hexdigest()}  {name}\n")
    (destination / "SHA256SUMS").write_text("".join(digest))


def package(output: Path, *, bridge: bool = False, compat5: bool = False,
            source_only: bool = False, dylib: bool = False) -> None:
    output.mkdir(exist_ok=True, parents=True)
    name = NAME
    if bridge:
        version = tomllib.loads((ROOT / "bridge/Cargo.toml").read_text())["package"]["version"]
        name += f"-Bridge-{version}"
    if compat5:
        name += "-Compat5"
    if source_only:
        name += "-Source"
    if dylib:
        if not source_only:
            raise ValueError("use package-dylib.py to include a prebuilt runtime")
        name = f"plugin-sdk-{VERSION}-source"
        if bridge:
            name += "-Bridge"
        if compat5:
            name += "-Compat5"
    with tempfile.TemporaryDirectory(dir=output, prefix=".package-") as tmp:
        root = Path(tmp).resolve() / name
        stage(root, bridge=bridge, compat5=compat5, source_only=source_only, dylib=dylib)
        archive = root.parent / (name + ".zip")
        with ZipFile(archive, "w", compression=ZIP_DEFLATED) as z:
            for source in sorted(root.rglob("*")):
                if source.is_file():
                    info = ZipInfo(source.relative_to(root.parent).as_posix(), (2026, 1, 1, 0, 0, 0))
                    info.create_system = 3
                    info.external_attr = (0o100755 if os.access(source, os.X_OK) else 0o100644) << 16
                    z.writestr(info, source.read_bytes(), compress_type=ZIP_DEFLATED)
        with ZipFile(archive) as z:
            if z.testzip() is not None:
                raise ValueError("corrupt SDK archive")
        print(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}")
        os.replace(archive, output / archive.name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="directory for the ZIP file")
    parser.add_argument("--with-bridge", action="store_true",
                        help="also bundle the optional node hosts, transports and offline DSH check")
    parser.add_argument("--with-compat5", action="store_true",
                        help="include the optional external protocol driver and bridge")
    parser.add_argument("--source-only", action="store_true",
                        help="ship only UTF-8 source files, guides, tests and dependency locks")
    parser.add_argument("--with-dylib", action="store_true",
                        help="include the plugin runtime, its Rust dylib loader and examples in the source archive")
    args = parser.parse_args()
    package(args.output, bridge=args.with_bridge or args.with_compat5,
            compat5=args.with_compat5, source_only=args.source_only, dylib=args.with_dylib)
