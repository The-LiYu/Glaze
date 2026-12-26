# 下载引擎稳定性（第一阶段）

本阶段只改现有 v2 调度器（`Manager` / `Job` / `Seg`）。没有第二套下载器，没有新依赖，没有改安装器，也没有改界面。

## 改了什么

持续低速和原来的停滞是两条路。停滞仍是段内间隔大于 5 秒、且本次读取字节数小于等待毫秒数（约 1 KB/s），命中后仍走 `Retry("连接过慢")`。72 KiB/s 的稳定传输不满足这条，所以另外用滑动窗口分类。

分类在 `slint-app/src/net/health.rs`，调度器调用它，不在 `fetch_segment` 里再写一套阈值。状态有：正常、波动、持续低速、停滞、超时、断开、源异常。

大文件在绝对下限 64 KiB/s 以下持续 12 秒，记为持续低速。72 KiB/s 高于这个绝对下限。只有另一主机的近期实测或探测速度、或本次运行的会话高水位，至少是当前连接的 2 倍时，才把这种速度也判成持续低速并允许换源。整条链路一直就这么慢、没有任何更快样本时，不换源。短于 3 秒的下探是波动，不换。

小于 256 KiB 的文件不因短沉默换源，也不拼接。满 8 秒后可以标成低速，只给日志。

换源沿用现有重试收尾，不新开连接池：

- 没有摘要：禁用慢源，删 `.v2.part` 和 meta，整份改从备用源下。算一次换源。
- 有摘要，且从 0 开始的已同步前缀不少于 4096 字节：先停写，用现有 HTTP 客户端向备用源取已确认尾部（最多 64 KiB，不足则全取）和本地字节比较。一致才从已确认偏移续传，不从尚未刷盘的 `pos` 接。不一致就删临时文件和 meta，整份重下。传输失败、超时、或对方不认 Range，不算内容不一致，不拼接，退回当前源并停止再试这次重叠核对，避免空转。退回或单段重试前，先把未刷盘字节从进度里减掉，避免从确认点重下时重复计数。
- 有摘要但已确认字节不足 4096：不做重叠拼接，整份换源重下。
- 每个文件最多这样换 2 次。到顶后留在剩下最好的源上。硬失败仍受原来的 `SEG_ATTEMPTS` 限制。
- 最终仍走 `finalize` 的长度和 SHA1 / SHA512。哈希失败仍删临时文件，不会标成功。本阶段不加 SHA256。

重叠请求复用 `download_client`，占主机槽和进程槽，BMCLAPI 仍走原有间隔。取消时不把未核对的字节写成成功。`resp.url()` 若和请求 host 不同，只记在样本上并写日志，不把重定向地址加进下载源。

源质量是扩展 `record_transfer` / `rank_sources` / `refresh_source_order`，不是换掉它们。真实传输按请求 host 记，有近期真实样本时覆盖 512 KiB / 1.2 秒探测；探测仍是没有实测时的初始信号。慢于 `SPEED_FLOOR` 的实测不会插到还没有数字、但探测顺序更靠前的主机前面。`SPEED_TTL` 仍是 180 秒。进行中的段也会记样本，好让还没开始的段避开已经变慢的 host。任务开始后可以刷新未开始段的选源顺序，但不会重排已经在飞的段的源下标。超时、重试、成功记在源上，用简单惩罚压低有效速度。时间只记到首个响应（响应头返回）。DNS、TCP、TLS 不可获取。

尾部调度不重排整个等待队列。整批拆段仍用近窗 85%（样本不足时用 `SPEED_FLOOR`）。只剩不超过 2 个未完成文件、且还有空槽时，拆段阈值用 `max(SPEED_FLOOR, 会话高水位 / 2)`。高水位只升不降，不会掉成慢尾自己的 85%。`no_split` 的慢文件不加连接，走上面的安全换源。连接数上限、主机槽、进程槽都没提高，也没有单文件分段上限。

## 默认数值

| 项 | 值 |
| --- | --- |
| 滑动窗口 | 8 秒 |
| 持续低速 | 低于下限满 12 秒 |
| 波动 | 短于 3 秒的下探不换源 |
| 大文件绝对下限 | 64 KiB/s |
| 明显更快 | 备用源或会话高水位 ≥ 当前连接的 2 倍 |
| 小文件上限 | 256 KiB（与 `SMALL_FILE_MAX` 相同） |
| 小文件最短观察 | 8 秒，之后只记日志 |
| 慢速换源上限 | 每个文件 2 次 |
| 重叠核对最少已确认字节 | 4096 |
| 重叠尾部 | 最多 64 KiB |
| 停滞 | 间隔 > 5 秒，且字节 < 等待毫秒数（约 1 KB/s） |
| 尾部拆段阈值 | `max(256 KiB/s, 会话高水位 / 2)` |
| 探测 | 仍是 512 KiB / 1.2 秒，缓存 180 秒 |

这些默认值写在 `HealthConfig`。测试可以自己构造。没有写进 `config.json`，也没有设置页。

## 为什么不采 DNS / TCP / TLS

reqwest 不把这三段耗时交出来。要采就得换 connector，本阶段明确不加依赖、不加新连接层。能记的是请求发出到响应头返回的时间，当作首个响应时刻。文档和日志里其余三项写明不可获取，不编造。

## 为什么这一阶段没有设置界面

阈值还要靠真实安装观察，不先做成用户开关。设置页和 `config.json` 都不改。需要不同数值的测试直接构造 `HealthConfig`。

## 测试

不访问网络的分类与完整性测试在 `health.rs`：

- `sustained_slow_72kib_with_faster_alternate_allows_switch`
- `two_second_dip_is_fluctuating_and_does_not_switch`
- `small_file_short_silence_does_not_switch`
- `uniform_slow_without_faster_sample_does_not_switch`
- `overlap_mismatch_refuses_splice`
- `overlap_match_resumes_at_confirmed_offset`
- `overlap_transport_failure_is_not_mismatch`
- `slow_switch_cap_stops_further_switches`
- `high_water_split_threshold_does_not_collapse_to_slow_tail`
- `stall_predicate_is_about_1kb_per_sec_over_5s`

调度器侧、同样不访问网络的补充测试在 `v2.rs`：

- `real_transfer_overrides_probe_order`
- `started_job_keeps_inflight_source_index`
- `slow_real_sample_does_not_outrank_unmeasured_probe_leader`
- `confirmed_prefix_ignores_unflushed_pos`

原有拆段、选源、断点测试保留，没有为了变绿删掉或放宽哈希 / Range 检查。

## 本阶段没有声称修好的问题

Forge / NeoForge 安装器挂起没有修。安装器监督仍是审查里的任务 D。本阶段没有改 `installer.rs`，没有改界面，也没有加安装器状态机。16 分钟「处理中」不能用这次下载换源来解释成已修复。
