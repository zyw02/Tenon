# AIOS 原生插件与 DSH 官方插件对比

选用 DSH 0.2.2-rc.5 [基础配置](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/bundle/base/cordis.patch.yml#L296-L319)中三个不同的插件包，每个包选择一个工具操作。TypeScript 侧直接运行 npm 发布的 JavaScript 入口，Rust 侧为按该操作开发的原型。结论适用于本次执行路径，不能外推为两种语言的普遍性能差距或完整插件兼容性。

每组单独启用一种实现，目标负载为每秒 100 次调用。6 组实际平均速率均约为每秒 99.98 次。CPU 占用率以一个逻辑核为 100%，内存列均使用 MiB。Node.js 进程已计入新增内存。

## 文件读取

`@deepseek-ai/dsh-tool-fs` 在 Cordis 中的插件名为 `tool-fs`。调用 [read](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/fs/tool-fs/src/read.ts) 和 [Rust 对应实现](src/read.rs) 读取 AIOS 架构文档的前 100 行，逐项校验路径、起始行号、行号、正文和总行数。另核对不同起始位置及文件尾的窗口。本次仅比较小型 UTF-8 文本文件读取，不覆盖图片、写入、编辑或大文件流式读取。

| 插件实现 | 执行时延 | 完整调用时延 | 百次 CPU 时间 | 平均 CPU 占用率 | 新增 PSS | 新增 RSS | 其中 Node.js（PSS / RSS） |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Rust 动态库 | 0.240 毫秒 | 0.482 毫秒 | 44.1 毫秒 | 4.41% | 1.45 MiB | 1.57 MiB | — |
| TypeScript 原版 | 1.098 毫秒 | 1.740 毫秒 | 187.9 毫秒 | 18.78% | 76.03 MiB | 79.48 MiB | 74.38 / 77.64 MiB |

## 文件内容搜索

`@deepseek-ai/dsh-tool-fs-search` 在 Cordis 中的插件名为 `tool-fs-search`。调用 [grep](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/fs/tool-fs-search/src/grep.ts) 和 [Rust 对应实现](src/grep.rs)，双方通过同一份 @vscode/ripgrep 可执行文件、相同参数搜索 7 个文档中的“动态库”。逐条核对 6 份文档中 24 个匹配行的文件名、行号和原文。不同文件的返回顺序可变化，计时后按路径和行号排序再校验。另核对第二个关键词和零命中。本次不测试 glob、溢出存储、超时或取消。

| 插件实现 | 执行时延 | 完整调用时延 | 百次 CPU 时间 | 平均 CPU 占用率 | 新增 PSS | 新增 RSS | 其中 Node.js（PSS / RSS） |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Rust 动态库 | 3.937 毫秒 | 4.138 毫秒 | 459.0 毫秒 | 45.90% | 1.34 MiB | 1.52 MiB | — |
| TypeScript 原版 | 5.625 毫秒 | 6.165 毫秒 | 748.3 毫秒 | 74.82% | 79.76 MiB | 83.27 MiB | 78.15 / 81.47 MiB |

## 技能加载

`@deepseek-ai/dsh-tool-skill` 在 Cordis 中的插件名为 `tool-skill`。调用 [skill](https://github.com/deepseek-ai/deepseek-harness/blob/dsh-v0.2.2-rc.5/packages/skill/tool-skill/src/index.ts) 和 [Rust 对应实现](src/skill.rs) 加载 DSH 随包提供的 `office`，校验名称、提供者、资源目录和全部 772 字节正文。两端首次发现目录后均可复用目录，每次仍从磁盘读取技能文件并解析 YAML。比较范围仅为加载这一项技能，不执行技能内容，未覆盖多提供者冲突、会话提示词注入或目录动态失效。

| 插件实现 | 执行时延 | 完整调用时延 | 百次 CPU 时间 | 平均 CPU 占用率 | 新增 PSS | 新增 RSS | 其中 Node.js（PSS / RSS） |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Rust 动态库 | 0.073 毫秒 | 0.236 毫秒 | 18.4 毫秒 | 1.84% | 1.59 MiB | 1.72 MiB | — |
| TypeScript 原版 | 0.783 毫秒 | 1.271 毫秒 | 144.4 毫秒 | 14.44% | 80.54 MiB | 84.04 MiB | 78.96 / 82.27 MiB |

## 计量口径

- [AIOS 宿主](src/host.rs)是同一份发布版二进制。每次启动只接入一个目标插件。Rust 通过 [原生 SDK](src/plugin.rs) 加载单独的动态库，TypeScript 通过一个常驻 Node.js 进程和 [桥接程序](src/bridge.mjs) 加载 Cordis 及该插件的官方服务依赖。调用通过相同的 AIOS 工具目录和执行接口。未启动完整 DSH 应用或模型。
- [来源核验](provenance.py)检查官方基础配置、三个目标工具包及 Office 技能包。对 npm 缓存包核验锁文件中的 SHA-512，逐字节核对安装后的执行入口和包清单，并将包中 TypeScript 源文件同官方标签对应的 Git 提交 `9c2670d3bce5275e0d1610272958121af87787bb` 比对。
- [测量程序](compare_plugins.py)在 Linux x86_64 下运行两个批次，每批各 10 轮，随机调整工具和两种实现的测试顺序。每个独立进程先核对额外输入、预热 24 次，再测 4 组各 50 次，共 120 次启动及 24,000 次计时调用。按每 10 毫秒一次的绝对时间表串行发出请求，包含每组最后一次调用后的剩余时间。每次都与独立计算的参考答案比较，文件系统缓存已预热。
- 插件执行时延从进入工具实现到取得结构化结果为止。完整调用时延从外部发送请求至收到完整回复，包含 AIOS 调用、参数和结果传递、序列化及必要的进程通信。两项分别取中位数，不包含启动、预热、校验或模型推理。
- CPU 时间包含 AIOS 主进程和已启动的 Node.js 子进程，读取进程 CPU 时钟。搜索另计 Linux 对已经回收的 ripgrep 进程累计的用户态和内核态 CPU 时间，按系统时钟节拍换算，汇总后折算到每百次。每百次 CPU 时间等于总 CPU 时间除以总调用次数再乘以 100。
- 平均 CPU 占用率按所有采样窗口的 CPU 总时间除以实际经过的总时间再乘以 100% 计算。包含相邻调用之间的间隔，排除启动、预热和内存采样，驱动程序自身的 CPU 时间不计入。每个组合实测 4,000 次，总时长约 40 秒。表中以一个逻辑核为 100%，并行工作时可超过 100%。本次进程可使用 4 个逻辑核，复算输出中的 `machine_percent` 按四核总容量折算。
- 按每 50 次调用采样一次，从同一进程的 `/proc/<pid>/smaps_rollup` 同时读取 PSS 和 RSS。两项分别取运行期间主、子进程之和，减去本轮同一宿主启用插件前的对应值，再取均值。PSS 按共享比例分摊物理页，RSS 计入各进程全部驻留页，RSS 求和会重复计入共享页。Node.js 一列包括 Node.js、Cordis、官方插件及其依赖，已包含在新增内存中。工具调用间采样不包含临时搜索进程的瞬时峰值。多个插件共享 Node.js 时，不能把各自独立启动的数据相加。

## 复算

[每秒 100 次的采样记录](observations-100hz.json.gz)包含输入文件摘要、发布包摘要、制品信息、逐次时延、实际采样窗口时长、分组 CPU 时间以及各进程的 PSS 与 RSS。先前[不限制速率的记录](observations.json.gz)保留原始口径，缺少采样窗口时长和 RSS，不能据此推算占用率或 RSS。下列命令只读本地记录，无需构建或启动插件。

```sh
python3 -B compare_plugins.py
python3 -B compare_plugins.py --batch 1
python3 -B compare_plugins.py --batch 2
python3 -B compare_plugins.py --input observations.json.gz
```

重新实测需要 Python 3.11+、Rust 1.98.1、Cargo.lock 对应的依赖缓存、GNU binutils、Node.js 22.16.0、DSH 0.2.2-rc.5 的 npm 安装目录、相应的 package-lock.json 和缓存包，以及包含官方发布标签的本地 Git 仓库。仅运行已审查的本地测量源码。通过环境变量给出绝对路径，NODE 指向 Node.js，OFFM 指向安装后的 node_modules，DSH_SRC 指向源码仓库。非默认 npm 缓存另设置 NPM_CACHE。

```sh
export RUSTUP_TOOLCHAIN=1.98.1
mkdir -p ../../../target
export LAB="$(mktemp -d "$(cd ../../.. && pwd)/target/official-tools-XXXXXXXX")"
python3 -B provenance.py
bash build.sh
python3 -B compare_plugins.py --run "$LAB" --smoke
python3 -B compare_plugins.py --run "$LAB" --rate 100
python3 -B compare_plugins.py --input "$LAB/observations.json"
```

项目文档或技能内容发生变化时，应先核对新快照与预期的命中数、行数和正文。历史记录仍可独立复算。
