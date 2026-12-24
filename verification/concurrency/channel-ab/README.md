# 插件服务通道开关对照

这里分别回答三个问题。

- 调用方自己创建线程时，底座能看到多少次调用。
- 一批请求到达后，有多少项真正交付，用户等了多久，宿主消耗多少内存和 CPU。
- 调用原版 DSH 工具时，服务通道与进程通信队列如何配合。

本目录只包含测试程序和诊断用的副本生成器。正常对照直接依赖工作区的 aios-kernel 与 aios-agent。诊断脚本只写入指定的新目录。两类结果分别汇总，每项开关对照要求使用同一个可执行文件。

## 调用边界

threads 在同一插件 A 中启动 20 个系统线程，调用同一实例 B。所有线程都已被放行、排队或拒绝后才允许第一个操作结束，因此可以区分真正同时执行和先后进入。计数器放在 B 的方法内部。

- 每次调用都经 ctx 时，验证默认串行、允许等待、插件声明、宿主收紧、队列满五种情况。
- 直接共享一次借用得到的对象，或者在返回后使用已复制的对象，两种情况分别检查底座计数和 B 实际执行数。
- method-proxy 让 20 个线程共享一个客户端。每次调用客户端方法都进入同一条现有服务通道。它演示了 SDK 的调用方式，不会阻止其他代码使用直接公开的对象。

## 请求链路

每项使用独立会话和请求号，通过 Agent Entry、Rust Agent Loop、HTTP 模型接口、工具目录和执行器得到最终答案。原生负载调用两次 aios_text_metrics，分别统计中文通知的标题和正文。DSH 负载通过原版适配器调用两次 @deepseek-ai/dsh-tool-fs 的 read，读取同一值班记录的两行。每次实验固定一种负载，两种负载之间不做语言性能比较。

本地 HTTP 服务按脚本响应三次模型请求，每次默认等待 50 毫秒。它校验请求号、工具调用号和结果再返回下一步。没有外网模型调用。结果校验失败、超时、拒绝与失败票据均不计为交付。默认使用内存会话存储。另有 --disk 参数可切换到原版快照存储。

| 对照组 | 开关含义 |
|---|---|
| off / auto | 关闭或开启服务通道，均沿用每个已获准任务一个后台线程的路径 |
| pool / both | 使用同一个有界执行池，分别关闭和开启服务通道 |
| front-off / front-on | 同一测试入口等待最终结果才返回，只切换该入口的并发限制，均无共享池 |
| front-pool-off / front-pool-on | 同上，两边都使用共享池 |
| mount-off / mount-on | 使用同一共享池与原生服务策略，只切换 DSH 挂载点的 Rust 服务通道，两边保留相同的 WorkerChannel |

保留底座默认的每作用域 64 个后台任务名额。测试使用的有界池或异步入口配置为最多执行 64 项、排队 4,096 项、排队载荷 32 MiB。此配置沿用相邻 entry-policy 的对照值。Rust 内置服务采用 Agent 启动器的并发声明方式。DSH 组仅启动一个 Node 工作进程，该进程及同一插件均限制为 8，传输队列最多等待 64 项、1 MiB。工作进程的健康监控占用一个后台任务名额。

每个对照单独启动进程。启动与装配完成后，4 个 Tokio 驱动线程将所有请求准备好，再统一放行。每个任务从统一开始时间计到读到终态，包含排队和发起延迟。--rate 指定固定到达速率时从预定到达时刻计时，上一项是否结束不影响下一项的到达。--hold 只用于验证一批请求到达且首批尚未完成时可容纳的总数。--recover 在同一进程中等本批工作清空，立即提交 1 项，再间隔 1.25 秒提交 32 项。

## 复现

使用 Linux、Rust 1.98.1 和 Python 3.12。从仓库根目录执行。选择空间充足的临时目录，避免同时运行其他编译和压测。首次使用时 Cargo 和 npm 需要取得锁文件列出的依赖。

```sh
export RUSTUP_TOOLCHAIN=1.98.1
B=verification/concurrency/channel-ab
work=$(mktemp -d)
export CARGO_TARGET_DIR="$work/build"
mkdir "$work/results"
cargo build --manifest-path "$B/Cargo.toml" --locked --release --bins
host="$CARGO_TARGET_DIR/release/aios-channel-ab"
"$CARGO_TARGET_DIR/release/threads" >"$work/results/threads.jsonl"
python3 -B "$B/run.py" "$host" "$work/results/direct" --sizes 1,64,65,1000 --reps 5
python3 -B "$B/run.py" "$host" "$work/results/edge" --sizes 1,64,65,1000 \
    --arms front-off,front-on,front-pool-off,front-pool-on --reps 5
python3 -B "$B/run.py" "$host" "$work/results/capacity" --sizes 4160,4161 \
    --arms off,auto,both,front-on --hold 600 --reps 2
python3 -B "$B/run.py" "$host" "$work/results/overload" --sizes 8192 \
    --arms off,auto,both,front-pool-on --recover --reps 3
```

DSH 组使用 Node 24 和仓库中现有的 npm 锁文件。仅复用依赖，不执行旧测试程序。

```sh
export AIOS_NODE="$(command -v node)"
export AIOS_DSH_ROOT="$work/dsh"
mkdir "$AIOS_DSH_ROOT"
cp verification/concurrency/experiment-one/dsh/package*.json "$AIOS_DSH_ROOT/"
npm ci --prefix "$AIOS_DSH_ROOT" --ignore-scripts --no-audit --no-fund
python3 -B "$B/run.py" "$host" "$work/results/mixed" --kind dsh \
    --sizes 1,64,1000 --arms off,auto,pool,both,mount-off,mount-on --reps 3
python3 -B "$B/summarize.py" "$work/results/control" "$work/results/direct" \
    "$work/results/edge" "$work/results/capacity" "$work/results/overload" "$work/results/mixed"
```

## 诊断副本

stage_probe.py 在新目录复制 Agent 源码，对同一副本里的两个调用位置增加开关，完整输出差异。实验仍链接原内核，仍调用原版 DSH 工具。调用依赖服务的方式由调用端决定。同步路径立即尝试获取名额。等待路径用同一 DependencyMember 的 call_async，等待时仅挂起当前已有的阻塞工作线程，不创建新线程或新队列。

| 开关 | 查询工具目录 | 执行工具 |
|---|---|---|
| mount-off | 仅适配层排队 | 仅适配层排队 |
| mount-on | 通道繁忙即拒绝 | 通道繁忙即拒绝 |
| mount-catalog | 允许等待 | 通道繁忙即拒绝 |
| mount-tool | 通道繁忙即拒绝 | 允许等待 |
| mount-both | 允许等待 | 允许等待 |

这段诊断代码只供本实验中的独立阻塞任务使用。它在等待期间占用一个已有工作名额。事件循环线程、自动重入、取消传播和任意依赖环需要分别设计和验证。不要把挂起当前线程的操作直接放入异步执行器。

副本还记录原路径忽略的 spawn_task 错误类型，并提供 notice 对照。notice 等待已有的 submit_notified 完成通知，再读取一次最终状态。both 仍按 5 毫秒间隔查询。这两组均启用相同服务通道与共享池。

```sh
python3 -B "$B/stage_probe.py" "$work/probe" >"$work/results/isolated.diff"
cargo build --manifest-path "$work/probe/$B/Cargo.toml" --locked --release --bin aios-wait-probe
probe="$CARGO_TARGET_DIR/release/aios-wait-probe"
python3 -B "$B/run.py" "$probe" "$work/results/wait" --kind dsh --sizes 64,1000 \
    --arms mount-off,mount-on,mount-catalog,mount-tool,mount-both --reps 3
python3 -B "$B/run.py" "$probe" "$work/results/receipt" --sizes 1,64,1000 --arms both,notice --reps 3
python3 -B "$B/run.py" "$probe" "$work/results/source" --sizes 1000 --arms off,auto,front-on --reps 3
python3 -B "$B/run.py" "$probe" "$work/results/trace" --sizes 4160 --hold 600 \
    --arms front-on,front-pool-on --reps 2
python3 -B "$B/summarize.py" "$work/results/probes" "$work/results/wait" \
    "$work/results/receipt" "$work/results/source" "$work/results/trace"
```

## 结果口径

- samples.csv 每行代表一批请求，原始时间戳、请求结果、通道计数与进程采样保存在同目录的 json.gz 文件中。已有结果仅在参数、路径和二进制摘要一致时复用。需要重新跑时使用新的输出目录。
- summarize.py 校验输入摘要、终态、响应内容、时序、配额和回收，再由原始数据重算每一行。verified.csv 保留各轮结果，medians.csv 对每项指标取各轮中位数，同时提供部分指标的上下界。多批复用进程时，底座 load 内的峰值是进程累计值。
- 时延分位数仅覆盖交付成功的请求，采用向上取整的顺序统计量。within_1s 等按所有提交量统计。错误单列，不能把拒绝耗时算成正常交付，也不能把排队数当作同时执行数。
- CPU 时间统计被测宿主进程，CPU 百分比以占满一个核为 100%。DSH 组另按系统时钟节拍估算 Node CPU。RSS 和线程数以外部进程采样为主，间隔约 3 毫秒，可能漏掉短暂峰值。tree_kib 取同一时刻宿主和工作进程的 RSS 之和，可能重复计算共享页。HTTP 响应服务在测量进程之外，负载驱动在测量进程内。


## 持续流量和存储对照

```sh
for rate in 300 400 420 600
do
    python3 -B "$B/run.py" "$host" "$work/results/paced-$rate" \
        --arms off,both --rate "$rate" --sizes "$((rate * 8))" --reps 2
done
for rate in 410 415
do
    python3 -B "$B/run.py" "$host" "$work/results/paced-$rate" \
        --arms off,both --rate "$rate" --sizes "$((rate * 12))" --reps 2
done
python3 -B "$B/run.py" "$host" "$work/results/repeated" --sizes 1000 \
    --arms off,both --repeat-waves 3 --reps 2
python3 -B "$B/run.py" "$host" "$work/results/disk" --sizes 1,64,128 --arms off,both --disk --reps 2
python3 -B "$B/run.py" "$host" "$work/results/durable1000" --sizes 1000 --arms off,both --disk --reps 2
python3 -B "$B/summarize.py" "$work/results/sustained" "$work/results"/paced-??? \
    "$work/results/repeated" "$work/results/disk" "$work/results/durable1000"
```

磁盘存储对照直接使用原有会话快照组件，测试使用的会话目录在本批测试结束后自动清理。该组件持锁更新并同步写入，可能使发起任务的线程等待。请同时看用户端统一计时和 issued_max，不能把到达数当作同时执行数。

