# Forge / NeoForge 安装器可靠性

本文记录安装器监督这一阶段的实现：状态机、阈值、取消行为、以及**没有**做的改动。
对应代码：`slint-app/src/mc/loader/supervise.rs`（判定）、`slint-app/src/mc/loader/installer.rs`（运行循环）、`slint-app/src/mc/loader/pipeline.rs`（失败/取消处理）。

## 1. 状态机

判定是一个纯函数 `supervise::classify(&Signals, &Policy)`：吃观测信号，吐状态 + 一个「要不要杀」的动作。
策略只在 `Policy` 里定一次，运行循环不再写第二份阈值。

状态与判定顺序（先命中先返回）：

| 状态 | 判定条件 | 杀进程 |
| --- | --- | --- |
| `Cancelled` | 用户点了取消 | **是**（唯一允许杀的情况） |
| `Starting` | 还在 spawn；或进程活着但一行输出都没有、且未到空闲阈值 | 否 |
| `Failed` | 进程已退出且退出码非 0；或退出码 0 但没见到 `Successfully installed` | 否 |
| `Completed` | 退出码 0 且见到过 `Successfully installed` | 否 |
| `SuspectedHang` | 进程还活着、超过 5 分钟没有任何可观察进展 | **否** |
| `Idle` | 进程还活着、超过 1 分钟没有任何可观察进展 | 否 |
| `Active` | 进程还活着、最近 10 秒内有阶段推进或安装器日志增长 | 否 |
| `Running` | 进程还活着、有过输出，但不在活跃窗口内 | 否 |

「可观察进展」只有两个来源，都由运行循环喂进去：

1. stdout 里出现一条**推进了阶段**的行（`stage_text` 认得的那些前缀）。
2. 安装器自己的日志 `{game}/{安装器文件名}.log` 变大或修改时间变了（每秒查一次，只看大小和 mtime，不读内容）。

**墙钟时长不参与判定。** `Signals` 里根本没有「已经跑了多久」这个输入，所以「跑了 16 分钟」本身永远不会把状态推向 `SuspectedHang` 或 `Failed`；只有「多久没有可观察进展」算数。这一条是有测试锁住的（`installer_supervise_long_run_with_recent_progress_is_not_hang`）。

## 2. 阈值与默认值

| 阈值 | 默认值 | 含义 |
| --- | --- | --- |
| `idle_after` | 60 秒 | 超过这么久没进展 → `Idle` |
| `hang_after` | 5 分钟 | 超过这么久没进展 → `SuspectedHang` |
| `active_window` | 10 秒 | 最近这么久内有进展 → `Active` |

默认值写在 `supervise::Policy::default()` 里。测试可以传自己的 `Policy` 覆盖。
没有加设置项，也没有往 `config.json` 里塞新键。

## 3. SuspectedHang 是什么，不是什么

`SuspectedHang` 是**状态 + 提示**，不是失败：

- 不杀 Java 进程。Forge 装大版本本来就可能跑很久，不能因为耗时超过固定时间就把它杀掉。
- 不返回 `Err`，不触发失败重试路径，不清 `libraries/`。
- 只在**进入**这个状态时记一条 WARN（不是每 5 秒一条）。离开再进来会再记一条。

WARN 日志长这样（`crate::log_warn!`）：

```text
[loader] Forge 安装器疑似无响应：state=SuspectedHang pid=1234 已用=06:12 最后进展距今=05:03 最后日志增长距今=05:03 当前阶段=Downloading libraries cpu=42.7s
```

字段：状态、pid、已用时、最后一次可观察进展距今多久、安装器日志最后一次增长距今多久、当前阶段、CPU 时间。
级别是 WARN，不是 ERROR。

界面上，标签沿用原来那一行，多一个状态词：

```text
{Forge|NeoForge} 安装器：{阶段}（已用 MM:SS），空闲
{Forge|NeoForge} 安装器：{阶段}（已用 MM:SS），疑似无响应
```

没有为「疑似无响应」编造百分比或速度。原来那张关键字百分比表不动，右侧那个不确定态的「处理中」徽章也不动。

## 4. 取消现在会结束什么

以前取消只做两件事：`child.kill()` 杀直接子进程，然后无上限 `child.wait()`。安装器拉起的 processor JVM 不在击杀范围内，而且直接子进程没死的时候 `wait()` 会一直堵着。

现在：

1. 复用 `launch::stop_pid_tree`（把它和 `descendant_pids` 改成 `pub(crate)`），**结束整个进程树**，安装器自己起的 JVM 一起结束。没有另写一份实现。
2. 杀完有上限地等：5 秒。还在就再杀一次（直接子进程 + 进程树），再等 5 秒。取消路径上不再有无期限 `wait()`。
3. 读 stdout / stderr 的线程也用有上限的 `join`（5 秒），不会因为某个还活着的孙进程占着管道而卡住。

取消路径**不做**这些：

- 不调用 `drop_broken_inputs`。
- 不删 `libraries/` 下任何东西（`libraries/` 是共享库目录，不属于「这次安装的半成品」）。
- 保留安装器日志当现场证据（进程树已经结束，这时候删也安全，但没有删的理由）。

取消是整个监督里唯一会杀进程的状态。判定函数里 `kill` 只有 `Cancelled` 为 true，有测试锁住（`installer_supervise_never_kills_except_on_cancel`）。

## 5. stdout 通道断了不再卡死

以前 stdout 的 `lines()` 读到 EOF 后，循环直接跳出，接着进入无上限 `child.wait()`：从那一刻起既不刷已用时，也不再看取消标志，界面看着像冻住了。

现在 stdout 通道断开只把「读 stdout」这一步停掉，主循环继续跑：继续轮询 `try_wait`、继续看取消标志、继续查安装器日志、继续刷已用时。

顺带修的：非 UTF-8 的输出以前会让 `lines()` 在第一个坏字节处直接结束读，后面的输出全丢。现在按字节读行（`read_until` + `from_utf8_lossy`），坏字节替换成 U+FFFD，继续读到文件尾。没给 Java 加 `-Dfile.encoding`，Java 命令行一个字没改。

## 6. 安装器日志的处置

日志路径是 `{game}/{安装器文件名}.log`。

- 进程还活着的时候：不读内容、不删。只看它有没有在长（大小 + mtime）。
- 失败：**保留**，并且错误串里带上路径（`... 安装器没有成功：<尾部输出> 安装器日志：<路径>`），方便找现场。以前失败时 `pipeline.rs` 会把它删掉。
- 成功：照旧删掉。
- 取消：保留（见上一节）。
- 任何路径都不删 `libraries/`。

成功判定改用「见到过 `Successfully installed`」这个标志位，而不是在末尾 20 行里找。以前 stderr 的内容是并进那 20 行之后再找成功标记，stderr 一多就能把成功标记挤出去，退出码 0 也被判成失败。20 行尾部的规则本身保留（它只影响错误串里给用户看的那些行）。

## 7. CPU 时间

`windows-sys` 已经是直接依赖（`[target.'cfg(windows)'.dependencies]`），并且带着 `Win32_System_Threading`，所以 CPU 时间可以取：Windows 上用 `GetProcessTimes` 读该进程已用的 CPU 时间（用户态 + 内核态）。

- 只在记那一条「疑似无响应」WARN 时采一次。
- **不参与状态判定。** 判定只看可观察进展（阶段推进 / 安装器日志增长）。
- 取不到就写 `cpu=不可用`，不编数字。非 Windows 平台这一项恒为不可用。

## 8. `drop_broken_inputs` 没有动

这个函数从安装器日志里抽 `Left:` / `Right:` 行，把 `libraries/` 下的同名文件删掉，好让重试时重新下载。

**本阶段没有改它，也没有加它的测试。** 原因：日志里那两行只写了 processor 用到的输入路径，没写这个文件是完整的还是被截断的。从日志格式本身证明不了「完整的文件不会被删」，所以没有动它，也没有改测试。

风险照旧（写在这里，别当成已解决）：它删的是 `libraries/` 里共享的库文件，删对了是修复，删错了是把好文件删掉让下次重下。要动它，得先有办法从日志里分辨完整与截断，并且配一个「截断的会被删、完整的不会」的测试。

它只在失败重试路径上被调用，不在取消路径上。

## 9. 本阶段不声称什么

- **不声称 16 分钟「处理中」的根因已知。** 那一段只说明当时监督循环没有更多可观察进展。本阶段把「没进展」这件事变得可见（`Idle` / `SuspectedHang` + 阶段名 + 日志增长时间），但没有找到卡住的原因。
- 不声称任务书里的 `Host: authserver.mojang.com [Unknown]` 是原因。那行只出现在计划文档里，源码零匹配；安装器 stdout 里就算出现，它也不在阶段前缀表里，不会被当成阶段。
- 不声称自动诊断、日志查看器已经有了。下载管理页和安装日志查看入口是后续阶段的事，本阶段只在既有标签上追加了状态词。
- 没有在 Windows 上跑过真实 Forge / NeoForge 安装（本阶段只补了纯逻辑单测，不启动 Java、不联网）。任务书要求的 1.21.7 + Forge 57.0.3 对照安装仍然待做。

## 10. 改动清单

| 文件 | 改动 |
| --- | --- |
| `slint-app/src/mc/loader/supervise.rs` | 新增：状态枚举、`Policy`、`Signals`、`classify` |
| `slint-app/src/mc/loader/installer.rs` | 运行循环改成「收输出 / 看取消 / 看进程 / 看日志 / 判状态」；新增 `read_lines_lossy`、`wait_bounded`、`join_with_timeout`、`terminate_installer`、`cpu_seconds`；新增 10 个监督单测 |
| `slint-app/src/mc/loader/pipeline.rs` | 失败时保留安装器日志并在错误里带上路径；取消时也保留；成功才删 |
| `slint-app/src/mc/loader.rs` | 注册 `mod supervise` |
| `slint-app/src/mc/launch.rs` | `stop_pid_tree` / `descendant_pids` 改成 `pub(crate)`，供安装器取消路径复用 |

没有动：`net/v2.rs`、`net/health.rs`、下载调度器、`drop_broken_inputs`、`installer_command`（`-Djava.net.preferIPv4Stack=true` 原样保留，有测试锁住）。
