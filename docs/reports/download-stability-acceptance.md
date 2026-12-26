# 下载稳定性验收

日期：2026-12-26。
环境：Windows 11 家庭中文版 10.0.26300，Java `E:\Env\Languages\Java\jdk-21\bin\java.exe`（OpenJDK 21.0.7+6-LTS，Microsoft build）。
设置：`mirror=official`，`download_engine=v2`，`download_threads=32`。
三次真实安装都用全新根目录，互不共享缓存。根目录都在 `D:\Projects\Glaze_Dev\Temp\` 下。

网络观察：`launchermeta.mojang.com` 与 `maven.minecraftforge.net` 在跑测试前返回 200。三次安装都没有下载失败，任务日志里 `重试=` 合计为 0。安装器阶段三次都出现约 60 秒无阶段推进，随后恢复并成功。没有进入 `SuspectedHang`。

不声称 16 分钟「处理中」的根因已经找到。本次只证明：同样的版本、官方源、Java 21、v2、32 线程，在这台机器上三次都能装完，并且监督状态与任务日志可核对。

## G1 下载引擎

| 场景 | 测试 | 结果 | 说明 |
| --- | --- | --- | --- |
| 正常高速下载 | `slint-app/src/net.rs:2029` `v2_pieces_assemble_from_range_server` | 通过（既有） | 本地 Range 服务，3 MB 拼回原文 |
| 持续低速下载 | `slint-app/src/net/health.rs:296` `sustained_slow_72kib_with_faster_alternate_allows_switch` | 通过（既有） | 分类器：72 KiB/s 持续 12 秒且备用源更快时允许换源 |
| 持续低速下载（本地限速） | `slint-app/src/net/v2.rs:3813` `sustained_slow_switch_against_throttled_server` | 通过（`#[ignore]`，本次显式跑过） | 慢源 localhost、快源 127.0.0.1。12.25 秒完成，超过 11 秒观察期，备用源接手。未改生产阈值 |
| 下载中断恢复 | `slint-app/src/net.rs:2219` `v2_resumes_piece_after_connection_drop` | 通过（既有） | 半截断流后续传 |
| 下载源不可用，选备用源 | `slint-app/src/net.rs:2199` `sha512_only_task_uses_backup_url`；`slint-app/src/net/v2.rs:3652` `unavailable_primary_uses_backup_source` | 通过 | 后者：主源 404，备用源内容正确，目标文件存在 |
| Range 不受支持，安全回退 | `slint-app/src/net.rs:2066` `v2_falls_back_when_server_ignores_range` | 通过（既有） | 200 全文不往中间写，单连接完成 |
| HTTP 重定向，记录最终节点 | `slint-app/src/net/v2.rs:3529` `redirect_final_host_is_recorded_without_adding_source`；`slint-app/src/net/v2.rs:3559` `v2_302_redirect_records_final_host` | 通过 | 纯函数记 `最终主机`。本地 302：请求 host 是 `localhost`，最终主机是 `127.0.0.1`，落点没有被加进可选源 |
| 校验失败，不标记成功 | `slint-app/src/net/v2.rs:3629` `v2_checksum_mismatch_fails_without_target` | 通过 | 错误含「哈希校验失败」，目标、`.v2.part`、`.part` 都不存在 |
| 多文件并发，无写入冲突 | `slint-app/src/net/v2.rs:3007` `competing_batch_cannot_reserve_same_target`；`slint-app/src/net/v2.rs:3785` `concurrent_same_target_is_rejected_while_active` | 通过 | 活动批次写同一路径时返回「另一个下载批次正在写入」，先到的批次仍成功 |
| 尾部只剩两个文件 | `slint-app/src/net/health.rs:370` `high_water_split_threshold_does_not_collapse_to_slow_tail`；`slint-app/src/net/v2.rs:3752` `tail_two_slow_files_fill_spare_workers` | 部分覆盖 | 阈值函数有单测。集成测试只证明两个无摘要文件都完成、空槽没有把调度卡死。无摘要文件禁止跨源拆段，本测试没有证明「空槽一定拆出新段」。不能把这一行写成尾部闲置已消除 |
| 用户取消，释放资源 | `slint-app/src/net/v2.rs:3686` `v2_cancel_mid_download_releases_and_resumes` | 通过 | 慢本地服务，取消返回「已取消」，目标不存在，`.v2.part` 与 `.meta` 留下，随后用这份断点续传成功。20 秒超时内返回，无死锁 |

## G2 安装器

| 场景 | 测试 | 结果 | 说明 |
| --- | --- | --- | --- |
| 正常安装 | `slint-app/src/mc/loader/installer.rs:886` `installer_supervise_exit_zero_with_marker_is_completed`；真实安装见下节 | 通过 | 分类器：退出码 0 且见过成功标记为 `Completed`。三次真实安装都成功 |
| 长时间无日志但进程活着，不判失败 | `slint-app/src/mc/loader/installer.rs:834` `installer_supervise_long_run_with_recent_progress_is_not_hang` | 通过（既有） | 墙钟不参与判定。真实三次都在安装器阶段空闲约 60 秒后恢复，没有被杀掉 |
| Java 退出异常 | `slint-app/src/mc/loader/installer.rs:866` `installer_supervise_exit_failure_is_failed`；`slint-app/src/mc/loader/installer.rs:876` `installer_supervise_exit_zero_without_marker_is_failed` | 通过（既有） | 非 0，或 0 但没有成功标记，都是 `Failed`，且 `kill=false` |
| Java 持续无响应 | `slint-app/src/mc/loader/installer.rs:823` `installer_supervise_suspected_hang_after_five_minutes` | 通过（既有） | 5 分钟无进展为 `SuspectedHang`，不杀进程。真实三次没有走到这一状态 |
| 域名无法解析，可诊断 | `slint-app/src/mc/loader/installer.rs:925` `installer_unresolvable_host_is_evidence_not_a_stage` | 通过 | `Host: authserver.mojang.com [Unknown]` 与 `UnknownHostException` 留在尾部，不当阶段，不改百分比。没有做 DNS 修复 |
| 用户取消，结束相关进程 | `slint-app/src/mc/launch.rs:899` `stop_pid_tree_kills_root_and_descendant`；`slint-app/src/mc/loader/installer.rs:948` `cancel_stops_installer_process_tree` | 通过 | Windows：`cmd /C start /b ping ... & ping ...` 的根进程和快照里的子孙都被 `stop_pid_tree` 结束。安装器取消路径对两个 `cmd /C ping` 调用 `terminate_installer`，3 秒内都结束。证明的是这条结束函数能杀掉根和已观察到的子孙，不是一次真实 Forge 取消 |
| 安装器完成但无日志更新，用实际结果验证 | `installer_supervise_exit_zero_with_marker_is_completed`；三次真实安装的 `install.json` | 通过 | 成功条件是退出码加 `Successfully installed`，不是日志持续增长。三次都写出 `versions/1.21.7-Forge_57.0.3/glaze/install.json` |
| 安装器失败，保留日志 | `slint-app/src/mc/loader/pipeline.rs:378` 失败错误含「安装器日志：」；成功路径 `pipeline.rs:384` 才删 | 代码核对，无失败注入 | `installer.rs:907` 只锁错误文案形状，不跑失败安装。本次三次都成功，成功后安装器日志被删，所以真实运行没有留下失败现场。不能把「失败保留日志」写成已由真实安装证明 |

## 真实安装

三次配置相同：Minecraft 1.21.7，Forge 57.0.3（加载器版本字符串是 `57.0.3`，不是 `1.21.7-57.0.3`），官方源，v2，32 线程，Java 21。每次删除旧根目录再建。

速度定义：

- 平均速度 = 任务日志 `下载文件：` 行的 `字节=` 之和，除以测试墙钟（含安装器，不只是下载阶段）。
- 最低单文件速度 = 这些行里 `字节>0` 且 `耗时>0` 的 `字节/耗时` 最小值。这是单文件平均速度，不是滑动窗口持续速度。3 B/s 来自几十字节、耗时被记成 1 秒以上的小文件，不能当成「整段下载掉到 3 B/s」。
- 无进展间隔 = 安装器状态行 `最后进展=` 的最大值。三次都是 60 秒，对应 `Idle`，随后回到 `Active`。

| 项 | 第 1 次 | 第 2 次 | 第 3 次 |
| --- | --- | --- | --- |
| 根目录 | `D:\Projects\Glaze_Dev\Temp\forge-1217-run1` | `D:\Projects\Glaze_Dev\Temp\forge-1217-run2` | `D:\Projects\Glaze_Dev\Temp\forge-1217-run3` |
| 任务日志 | `...\logs\install-20261226-180715-15740-1.log` | `...\logs\install-20261226-181147-37236-1.log` | `...\logs\install-20261226-181604-15908-1.log` |
| 结果 | 成功 | 成功 | 成功 |
| 总耗时 | 247.7 s | 238.0 s | 238.8 s |
| 下载文件行数 | 4419 | 4419 | 4419 |
| 字节合计 | 577986713 | 577986713 | 577986713 |
| 平均速度 | 2.33 MB/s | 2.43 MB/s | 2.42 MB/s |
| 最低单文件速度 | 3 B/s | 3 B/s | 3 B/s |
| 重试合计 | 0 | 0 | 0 |
| 清单文件数 | 135 | 135 | 135 |
| 下载安装器 | 52.7 s | 48.1 s | 49.3 s |
| 预取安装器库 | 10.6 s | 2.8 s | 3.1 s |
| 运行安装器 | 183.0 s | 185.7 s | 185.3 s |
| 最大无进展 | 60 s | 60 s | 60 s |
| `install.json` | 有 | 有 | 有 |
| 安装器日志 | 成功后删除，结束时不存在 | 同左 | 同左 |

版本目录：`根目录\.minecraft\versions\1.21.7-Forge_57.0.3`。三次都有该目录和 `glaze\install.json`。

任务日志里「原版底座」三次都是 `耗时=0.0s`。这不是原版下载用了 0 秒。原版底座和安装器准备是并行的，两边都会改当前阶段，后写入的阶段把前一个立刻结束。所以上表只列串行可见的安装器、预取和运行安装器耗时，不把 0.0 秒当成原版耗时。

v1 对照没有跑。一次官方安装约 4 分钟，v1 再跑一轮超出本阶段留给对照的时间，且三次 v2 已经覆盖验收要求的重复安装。缺的是引擎对照，不是 v2 能否装完。

## 故障注入

| 注入 | 做法 | 结果 |
| --- | --- | --- |
| 慢服务器 | 本地 TCP，按块间隔发送 | 取消测试与 `#[ignore]` 换源测试都用它。换源测试 12.25 秒通过 |
| HTTP 302 | 本地 `/origin` 跳到 `127.0.0.1/file` | 最终主机记在请求 host 上，不成为可选源 |
| 坏校验 | 服务端返回全 0，任务带正确 SHA1 | 失败，目标不留下 |
| 主源 404 | 主源固定 404，备用源给正确内容 | 备用源完成 |
| 取消 | 进度标志在写出 `.meta` 后置位 | 「已取消」，断点可续传 |
| 进程树 | Windows `cmd` 拉起 `ping` 子孙 | 根和快照中的子孙都被结束 |

没有注入真实 DNS 失败，也没有注入一次失败的 Forge 安装来核对日志保留。这两项只到纯函数和代码核对。

## 复现命令

MSVC `link` 必须在 PATH 最前，否则 Git Bash 的 GNU link 会打断构建。

```powershell
$env:PATH = "E:\Env\SDKs\Windows\MSVC\BuildTools\VC\Tools\MSVC\14.52.37025\bin\Hostx64\x64;" + $env:PATH
cargo test --manifest-path slint-app/Cargo.toml --release --bin glaze-slint

# 持续低速换源（约 12 秒，默认 ignored）
cargo test --manifest-path slint-app/Cargo.toml --release --bin glaze-slint -- --ignored --test-threads=1 sustained_slow_switch_against_throttled_server

# 真实安装。过滤器必须放在 -- 之后，否则 ignored 测试不会跑。
# 每次换一个不存在 config.json 的新目录。
$env:GLAZE_ROOT = "D:\Projects\Glaze_Dev\Temp\forge-1217-run1"
$env:GLAZE_REAL_JAVA = "E:\Env\Languages\Java\jdk-21\bin\java.exe"
cargo test --manifest-path slint-app/Cargo.toml --release --bin glaze-slint -- --ignored --nocapture --test-threads=1 real_forge_1_21_7
```

## 门禁

```text
cargo test --manifest-path slint-app/Cargo.toml --release --bin glaze-slint
183 passed; 0 failed; 11 ignored

cargo clippy --manifest-path slint-app/Cargo.toml --all-targets --release -- -D warnings
Finished，无警告
```

额外跑过的 ignored / 定向测试：

- `sustained_slow_switch_against_throttled_server`：1 passed，12.25 s
- `tail_two_slow_files_fill_spare_workers`：1 passed，0.33 s
- `real_forge_1_21_7_stability`：3 次都 passed

11 个 ignored 里，其余是既有的手动 CDN、基准和联网工作负载测试，本次没有全跑。

## 仍未关上的缺口

这些不在本阶段范围内，也没有被本次测试改掉：

- 下载引擎没有 SHA256。
- Windows 上改名不覆盖已存在目标。
- `drop_broken_inputs` 仍会按日志路径删除 `libraries/` 下的输入，不区分完整与截断。
- DNS、TCP、TLS 耗时没有采集。
- 16 分钟「处理中」没有根因结论。本次三次安装器阶段约 183 到 186 秒，最长无进展 60 秒，不能用来解释那一次 16 分钟。

不声称问题已彻底解决。能说的是：矩阵里列出的自动化场景已有对应测试并通过；三次官方源真实安装成功，且状态与日志可以核对。
