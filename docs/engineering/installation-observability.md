# 安装可观测性（第三阶段）

本阶段补安装任务日志、自动诊断和下载管理页的安装状态展示。没有新依赖，没有改下载调度策略、`Policy` 阈值、哈希 / Range 校验，也没有改安装器命令（`-Djava.net.preferIPv4Stack=true` 原样保留）。

## 1. 安装任务日志

新增 `slint-app/src/install_log.rs`，在 `main.rs` 注册 `mod install_log`。

- 路径：`logs/install-<紧凑时间>-<任务id>.log`。任务 id 由进程 id 加进程内递增序号组成。目录不存在时创建。
- 每次 `begin` 向会话日志写一行 INFO 指针：`安装任务日志：<路径>`。详细行只写任务日志，不逐行复制进会话日志。
- 行格式：`[时间] [LEVEL] task=<id> ...`，与会话日志同款时间格式。级别 `INFO` / `WARN` / `ERROR`。
- 所有文本（标题、消息、诊断字段、路径）落盘前都过 `logging::scrub`，用户名与令牌不会写进任务日志。
- 同一时间一个当前任务（`Mutex<Option<TaskLog>>`）。`begin` 遇到未正常结束的旧任务时，先在旧文件写一行 WARN「上一个安装任务未正常结束，开始新任务时自动关闭」，再开新文件。
- `current_path()` 返回当前或最近一次任务日志路径，供界面「查看日志」使用。`finish` 后保留该路径。
- 没有安装任务时（资源下载、整合包、基准测试经过下载层）所有函数都是空操作。
- 记录字段：
  - 头部：Minecraft 版本、加载器、加载器版本、实例名、任务 id。
  - Java：路径与版本（`java.rs::version_of` 从可执行文件推断 JAVA_HOME，读取自带 `release` 文件，不启动新进程；拿不到写 `不可获取`）。
  - 阶段：`stage(name)` 记录上一个阶段的「阶段结束：<名> 耗时=X.Xs」和新阶段的「阶段开始：<名>」。
  - 每个文件下载：文件、源、字节、耗时、平均速度、重试 / 换源次数。
  - 安装器：每次状态变化记 state、pid、已用、最后进展、当前阶段；退出记退出码（拿不到写 `未知`）与结果。
  - 最近错误：环形缓冲保留最近 8 条 WARN / ERROR，写进诊断块。
  - 结束：结果（成功 / 失败 / 取消）与总耗时。

## 2. 接入点

| 位置 | 接入 |
| --- | --- |
| `mc/loader.rs::install` | 校验通过、版本目录检查后调用 `begin`；成功 `finish(true)`；取消走 WARN（不再记 ERROR）+ `mark_cancelled` + `finish(false)`；真实失败 ERROR + `finish(false)` |
| `mc/loader/pipeline.rs::ensure_vanilla` | 阶段「原版底座」 |
| `mc/loader/pipeline.rs::prepare_forgelike` | 真正下载安装器时阶段「下载安装器」 |
| `mc/loader/pipeline.rs::install_forgelike` | 阶段「准备 Java」→ 记 Java 路径/版本 →「预取安装器库」→「预取原版 jar」→「运行安装器」→ 成功后「收尾/写清单」；每次安装器结束调 `installer_exit`，最终失败记 `ERROR 安装器失败：...`，取消记 WARN |
| `mc/loader/pipeline.rs::install_profile` | 阶段「下载加载器库」→「收尾/写清单」 |
| `mc/loader/instance.rs::finalize_instance` | 阶段「收尾/写清单」 |
| `mc/loader/installer.rs` | 每个状态变化调 `installer_state`；进入 SuspectedHang 时记原有 WARN 并自动写诊断块一次；`RunOut` 带 `exit_code: Option<i32>` |
| `net/v2.rs` | 每文件成功 / 失败调 `download_file`；`SegResult::Retry` / `SustainedSlow` 与慢速换源计数；持续低速首次命中时写诊断块一次（复用 `slow_logged` CAS，不按 tick 刷）；新增 `stats_summary()` 汇总源与探测统计 |
| `net.rs::download_all` | 失败时 `install_log::error` + 诊断块（reason=下载失败，附当前 Progress 字节/文件/百分比）；取消改为 WARN，不记 ERROR、不写失败诊断 |

取消是 WARN，不是 ERROR。安装器命令未改，安装器监督仍只在 `Cancelled` 杀进程。

## 3. 自动诊断块

触发条件：

- 持续低速：`net/v2.rs` 每个文件首次判成 SustainedSlow 时（`slow_logged` CAS 保护），reason=`持续低速`。
- 下载批次失败：`net.rs::download_all` 返回非取消错误，reason=`下载失败`。
- 安装器疑似无响应：`installer.rs` 进入 SuspectedHang 时一次性写入，reason=`安装器疑似无响应`。

块本身是 WARN 起头，字段是缩进 INFO，不是 ERROR：

- `诊断开始 reason=<原因>`
- 当前阶段、阶段已运行时间
- 任务状态：`进行中` / `取消请求` / `无活动任务`
- 最后一次有效进展距今
- 最后一次日志距今
- 进程状态：安装器状态词 + pid，或 `无安装器进程`
- 最近错误：最近 8 条 WARN / ERROR，没有写 `无`
- 下载源与连接统计：当前进度摘要 + `v2::stats_summary()`（真实传输：host、平滑速度、成功、超时、重试、302 最终主机、ttfb、距今；探测：host、速度、距今；最多 16 行，超出省略条数）；都没有写 `无`
- 系统资源：进程可用内存（复用 `error_report::memory_text`，非 Windows 或取不到写 `不可获取`）/ 磁盘剩余（`util::free_space(paths::root())`，取不到写 `不可获取`）
- `诊断结束`

## 4. 界面

只改现有下载管理页，不重做布局：

- 安装器阶段标签 `installer_label` 改为：`{Forge|NeoForge} 安装器：{阶段}（{状态中文} · 已用 MM:SS · 最后进展 MM:SS 前）`。状态中文：启动中 / 运行中 / 正在处理 / 空闲 / 疑似无响应 / 失败 / 已取消 / 已完成。`疑似无响应` 字样保持原样。
- `DownloadTask` 新增 `warning: bool`，`ui/downloads.rs::apply_snapshot` 在阶段文案含 `疑似无响应` 时置 true，否则 false。
- 任务卡片：`warning` 时阶段行与右侧徽章用现有 `Theme.warning-text`；不确定态徽章文案改为 `疑似无响应`（普通不确定态仍是 `处理中`）。不确定进度条动画保留，不伪造百分比、速度、体积或剩余时间。阶段文本保留 `overflow: elide` 并加 `min-width: 0px`，避免长文案把徽章挤掉。
- 任务卡片安装任务显示「查看日志」按钮（资源任务不显示）。链路：`TaskPanel.view-log` → `DownloadsPage.view-log` → `app.slint` 的 `open-install-log` → `ui/downloads.rs::bind`。有任务日志时用 `util::open_path(path, true)` 定位文件，否则打开 `paths::logs_dir()`。

## 5. 测试

新增 / 调整：

- `install_log.rs`
  - `task_log_records_header_levels_stages_download_and_diagnostic`：文件落在测试目录、头部含 mc / 加载器 / 版本 / 实例、INFO / WARN / ERROR、阶段起止与耗时、下载行字段、退出码、诊断块全部字段、令牌与用户名打码、结束后不再写入。
  - `new_begin_closes_stale_task_with_warn`：新任务替换未结束旧任务时旧文件有 WARN。
  - `diagnostic_after_finish_reports_no_active_task`：结束后诊断块报告 `无活动任务`。
- `mc/loader/installer.rs`
  - `installer_label_shows_state_elapsed_and_progress_age`：状态中文词、已用、最后进展、疑似无响应。
  - `installer_exit_code_is_extracted_from_status`：用系统 shell 退出 7 测 `status.code()` 提取，不启动 Java。
- `ui/downloads.rs`
  - `snapshot_marks_suspected_hang_warning`：含「疑似无响应」置 `warning`，普通进度清除。

命令：

```powershell
$env:PATH = "E:\Env\SDKs\Windows\MSVC\BuildTools\VC\Tools\MSVC\14.52.37025\bin\Hostx64\x64;" + $env:PATH
cargo test --manifest-path slint-app/Cargo.toml --release --bin glaze-slint
cargo clippy --manifest-path slint-app/Cargo.toml --all-targets --release -- -D warnings
```

结果：172 passed，0 failed，9 ignored；clippy 无警告。

## 6. 本阶段没有做的事

- 没有在 Windows 上跑真实 Minecraft 1.21.7 + Forge 57.0.3 安装；没有截图验证界面。
- 不声称 16 分钟「处理中」的根因已知。本次只把任务过程记录下来，诊断块只是现场信息。
- 诊断块不含 CPU 采样；进程 CPU 时间只在安装器疑似无响应那条 WARN 里保留原有读取，非 Windows 恒为不可用。
- Java 版本不启动新进程探测；JAVA_HOME 没有 `release` 文件时写 `不可获取`。
- 没有改 `drop_broken_inputs`、没有加 SHA256、没有修 Windows 改名不覆盖已存在目标；`docs/audit/` 与前面阶段的文档未改。
- 资源下载 / 整合包没有独立的任务日志入口；下载层 hook 在没有安装任务时为空操作。
