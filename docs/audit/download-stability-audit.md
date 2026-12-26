# 下载稳定性审查

审查基线：`main` @ `537cc75`（`fix(download): show pending Forge installer progress and switch sources on stalled segments`）。

审查日期：2026-12-26。

本文只记录代码里已经存在的行为，以及任务书 `docs/下载优化PLAN.md` 相对这些行为仍未关上的缺口。不重写下载引擎。不把任务书里的现象写成已确认根因。

任务书第 50 行的 `Host: authserver.mojang.com [Unknown]` 只出现在该计划文档里。源码零匹配。安装器监督循环看不到这一行，除非它从安装器 stdout 进来；即便进来，也不当阶段、不写应用日志。不能据此认定 DNS 解析是那次长时间「处理中」的原因。

默认下载引擎是 `v2`（`slint-app/src/settings.rs` 的 `download_engine`）。只有显式 `"v1"` 才走旧的按文件分段。下文除特别标明外，都指 v2。

## 1. 调用关系

```text
UI
  ui/install.rs            on_install_start
  ui/version/loader.rs     加载器安装 / 修复
  ui/pack.rs               整合包
        |
        v
mc::loader::install                         loader.rs
  keep_reporting("install-progress")
  Forge/NeoForge:
    try_join
      ensure_vanilla                        pipeline.rs
      prepare_forgelike                     安装器 jar，DlTask::loader
    install_forgelike
      java::ensure
      prefetch_installer_libs
      seed_client_jar
      run_installer_async -> run_installer  installer.rs
        |
        v
mc::install::install_inner                  原版底座
  DlTask::new + net::download_all
        |
        v
net::download_all
  engine != "v1" -> download_all_v2 -> v2::run
  整合包流式     -> download_stream  -> v2::run_stream
        |
        v
Progress 每 220ms emit("install-progress")
  DownloadSlot 只收这个事件，整份替换 install-task / resource-task
  make_emitter 不接安装进度（只接 launch-progress / game-log / game-exit）
```

`v2::run` 的进度不由内部事件 `Ev` 推给 UI。`Ev` 只在调度器内部流转：`Prepared` / `Incoming` / `Seg` / `Single` / `Final`。

## 2. 下载任务生命周期

1. 调用方组 `DlTask`。原版库走 `DlTask::new`（主地址是镜像映射结果，映射后不同才把官方放进 `alt_url`）。加载器库和安装器 jar 走 `DlTask::loader`，没有备用时再补 BMCLAPI。整合包才填 `extra_urls`。
2. `download_all` 按 `download_engine` 分发。v2 进入 `v2::run`。
3. 先 `already_complete`。有摘要则走缓存校验；没有摘要时，长度等于 `task.size` 即视为完成（`slint-app/src/net/v2.rs:1136`）。
4. 按路径去重。大小、摘要，或无摘要时的 URL 不一致，直接报「下载目标冲突」。`TargetReservation` 挡住跨批次同一路径。
5. 后台 `rank_sources`。未知大小最多 8 路探测。以 `Ev::Prepared` 进入 `Manager`。
6. `Manager::tick` 每 100ms：先单连接任务，再保证每个未开始文件一条连接，再填空闲段，最后速度不够才拆一段。
7. 段写入 `.v2.part`。大于等于 8 MiB 且有 SHA1 或 SHA512 时，把已 `sync` 的区间写入 `.v2.part.meta`。
8. `finalize` 比长度，再比 SHA1 或 SHA512。通过后 `rename_with_retry` 把 `.v2.part` 换成目标。没有摘要时，长度对就算成功。
9. 取消：UI 写 `prog.cancel`。调度器 `stop`、关掉 worker、对活任务做 checkpoint，返回「已取消」。不删已提交文件。`.v2.part` 和 `.meta` 留下给下次续传。小于 8 MiB 或无摘要的文件没有 meta，下次截断重下，不会把半截文件当成功。

## 3. 下载源选择

镜像映射在 `Mirror::map`（`slint-app/src/net.rs`）。`bmclapi` 用 `https://bmclapi2.bangbang93.com`，`custom` 用用户地址，`official` 不改写。

测速 `probe_speed` 发 `Range: bytes=0-{PROBE_BYTES-1}`。常量：

| 常量 | 值 | 位置 |
| --- | --- | --- |
| `PROBE_BYTES` | 512 KiB | `v2.rs:200` |
| `PROBE_TIME` | 1200 ms | `v2.rs:202` |
| `SPEED_TTL` | 180 s | `v2.rs:198` |
| `SEG_ATTEMPTS` | 6 | `v2.rs:40` |
| `SOURCE_FAILS` | 5 | `v2.rs:42` |

这是最多 512 KiB、1.2 秒的真实传输，不是 TTFB，也不是持续速度。结果按两个 host 的无序组合缓存，最多 128 条。代表文件是该组最大的一个。512 KiB 突发快、之后被限速的主机，会在 180 秒内继续当首选。

`rank_sources` 先看探测缓存。只有每个源在 `SPEED_TTL` 内都有 `transfer_rates` 时，才按平滑速率重排（`old * 0.75 + measured * 0.25`）。`record_transfer` 只在段完成、且样本不少于 64 KiB、20 ms 时写入，键是请求 URL 的 host。任务已经 `started` 后不再重排。进行中的慢速不会改当前任务的源顺序。小文件、单连接回退、未完成的慢段都不进这张表。

重定向：客户端跟随 reqwest 默认重定向。探测和传输统计都不读 `resp.url()`。BMCLAPI 的 302 落到哪个节点，不记录、不单独评分。

DNS、TCP、TLS 耗时没有采集。只有 `connect_timeout(20s)`、客户端 `read_timeout(30s)`、总 `timeout(1800s)`。`PreferIpv4` 只把 IPv4 排到前面。边缘选点只对 `forgecdn.net`，比的是 2 秒内读到的字节数，不是 TTFB。

失败换源有边界，不是无限重试：

- `pick_source` 从 `attempt` 轮转，跳过已禁用和被 throttle 的 host。
- 单段超过 6 次，整文件改单连接。
- 连续失败达到 5 次、本文件还没收到字节、且不是 BMCLAPI，才禁用该源。已经收到过字节的源不会因此被禁用。
- 永久状态 `401 | 403 | 404 | 410`。`404/410` 立刻禁用。非 BMCLAPI 的 `401/403` 立刻禁用。BMCLAPI 的 403 只加失败计数。
- `429` 按 `Retry-After` 冷却 host，并把调度连接数减半。
- 无哈希且还有别的源时，段失败会禁用当前源并整份重下，不拼段。

BMCLAPI / GitHub：`RESTRICTED_HOSTS` 含 `bmclapi`、`github.com`、`githubusercontent.com` 等。主源受限则该文件不拆段，只留一条连接。额外分段只用非受限源。每 host 槽位是 32，不是只限制这些源。BMCLAPI 另有 100 ms 请求间隔。GitHub 没有这 100 ms。

## 4. 并发调度

| 限制 | 值 |
| --- | --- |
| `WORKERS_MAX` | 64 |
| 默认 `download_threads` | 32 |
| 进程共享数据连接槽 | 64 |
| 每 host | 32 |
| 校验槽 | 4 |
| `TICK` | 100 ms |
| `SPLIT_MIN` | 1 MiB |
| `SPLIT_TAIL` | 剩余的 40% |
| `SMALL_FILE_MAX` | 256 KiB |
| `SPEED_FLOOR` | 256 KiB/s |

小于 256 KiB 走单连接缓冲，不拆。`no_split` 的条件：大小未知、小于 1 MiB、主源受限、或没有任何非受限源。

拆段：全局速度低于阈值且还有空槽时，`split_one` 选剩余最大的活动段，切走尾部 40%。一次 tick 只拆一段。剩余小于 1 MiB、段空闲、还没收到数据、`no_split`、已改单连接、已失败，都不拆。

速度阈值：样本少于 10 个时用 `SPEED_FLOOR`（256 KiB/s）。满 10 个后用最近 10 个样本均值的 85%。`TICK` 是 100 ms，10 个样本大约 1 秒。稳定 72 KiB/s 在样本不足时会拆段；样本稳住后阈值落到自身的 85%，拆段停止，也不换源。

`pending` 按输入顺序，不按大小排序。没有剩余时间估计，没有尾部优先队列。只剩 1 到 2 个文件时，空槽会去填已有空闲段；主源受限时多出来的槽用不到这个文件上，也不会转去备用源。

内存压力 ≥ 90%、CPU ≥ 90% 核、或写延迟 ≥ 40 ms 且吞吐不涨时，连接数降到 3/4，最低 4。否则每秒最多加 4。

慢连接判定在 `fetch_segment`（`v2.rs:1054`）：不是首包，且包间隔大于 5 秒，且本次读取字节数小于等待毫秒数。注释写的是低于约 1 KB/s。72 KiB/s 的持续传输不满足。无数据另有读超时，约 15 到 30 秒，那是沉默，不是低速。命中后返回 `SegResult::Retry("连接过慢")`，不专门换源。有哈希时下一轮从已写偏移续传。无哈希时禁用当前源，删 `.v2.part`，整份重下。

跨源拼接：有哈希时允许发生。写入前只核 `Content-Range` 等于请求区间和文件总长，以及 `Content-Length`。没有 ETag，没有分段哈希。整文件 SHA1 或 SHA512 在 `finalize` 才验。哈希失败会删 `.v2.part` 并改单连接，不会标成功。无哈希文件禁止跨源拼段。任务书要求的「拼接前验证同一内容」没有。

Range 不符（200、416，或区间/长度不对）走 `NoRange`，整文件改单连接，不往中间写。

## 5. Forge 安装器生命周期

命令在 `installer.rs:159` 组装。`-Djava.net.preferIPv4Stack=true` 仍在，单测锁住它。

```text
<java>
-Djava.net.preferIPv4Stack=true
-jar <installer.jar>
--installClient <game>
[--mirror <mirror/>]    # 仅镜像基址非空时；末尾强制一个 /
```

没有 `-Xmx`，没有 `-Dfile.encoding`。工作目录是游戏目录。stdin 丢弃，stdout 和 stderr 都是管道。Windows 加 `CREATE_NO_WINDOW`（`0x08000000`）。没有 `CREATE_NEW_PROCESS_GROUP`，没有 Job Object。`spawn` 失败立刻返回。没有启动超时。跑在 `spawn_blocking` 里。

运行循环（`installer.rs:231`）只做三件事：每 150 ms 读 stdout、看取消标志、每 5 秒把已用时写进 label。没有 watchdog，没有墙钟杀进程，没有 CPU 采样，没有子进程检查，没有产物 mtime，没有安装器 `.log` 的静默计时。

无新行时 label 是：

```text
{Forge|NeoForge} 安装器：{阶段或「处理中」}（已用 MM:SS）
```

阶段名只认固定前缀（`Task:`、`Building Processors`、`Downloading libraries` 等）。`Host:` 不在里面。这种行不改阶段名。

成功条件：退出码成功，并且内存尾部含 `Successfully installed`。尾部最多 20 行。成功行被挤出尾部时，退出码 0 也算失败。退出码本身不记、不返回。stderr 在 `wait` 之后才并进那 20 行。非 UTF-8 会让读行停止。

安装器自己的日志在 `{game}/{installer文件名}.log`。本进程运行中不读它。成功、失败、取消都会删它。

失败后最多再跑 2 次，间隔 2 秒。条件是 `drop_broken_inputs` 删掉了至少一个文件。该函数从日志的 `Left:` / `Right:` 抽出路径，只要在 `libraries/` 下就删，不校验是否截断。取消路径不调用它。

取消只 `child.kill()` 直接子进程，再无超时 `child.wait()`。不调用 `launch.rs` 的 `stop_pid_tree`。安装器拉起的 processor JVM 不在击杀范围内。`kill` 失败被忽略；直接子进程没死时，`wait()` 会一直堵。stdout 通道断开后离开循环，接着无超时 `wait()`，此后不再刷已用时，也不再看取消。

本进程 HTTP 超时（连接 20 秒、总时长 1800 秒、读 15 到 30 秒）不套在安装器 Java 进程上。固定墙钟不能杀掉一个还活着的安装器。这一点和任务书「不得仅因耗时超过固定时间就认定失败」一致，不是缺口。

任务书的八个状态都没有枚举。现有行为只是 label 文案、取消错误串和退出布尔。

## 6. UI 状态更新

安装进度不走 `make_emitter`。`DownloadSlot` 只认 `install-progress`，整份替换任务卡片。

快照字段：`label`、`files_done`、`files_total`、`bytes_done`、`bytes_total`、`speed`、`percent`。没有 ETA，没有最后进展时间，没有已用时属性。

统计缺失时不造数：`speed == 0` 显示空串，界面空值显示「—」。没有总量时体积和剩余文件同样是「—」或空。

下载阶段的百分比来自真实字节或文件计数，只升不降。字节先到顶且文件未完时封顶 99。

安装器阶段不是真实处理进度。`begin_batch()` 清掉下载计数，所以速度、体积、剩余文件一般是「—」。百分比来自关键字表，例如 `File exists: Checksum validated` 每次 +0.3，封顶 99。`Building Processors` 等阶段会把百分比清成不确定，右侧徽章固定「处理中」。不确定进度条在动，不是冻住的条。已用时只嵌在 `stage` 字符串里。5 秒心跳会让已用时继续变，看起来仍在动。没有「疑似无响应」文案。下载管理页没有查看安装日志的入口。

提交 `537cc75` 显示的是原版下完后仍在下载的 Forge 安装器 jar 的字节进度，不是正在跑的 Java 安装器。并行期间原版没完时，界面仍显示原版。

取消按钮还在：写 `prog.cancel`，label 改成「正在取消…」。安装器线程下一拍 `child.kill()`。

## 7. 完整性现状

| 项 | 现状 |
| --- | --- |
| `.part` | v2 用 `.v2.part`，v1 用 `.part`，两套名字分开 |
| 断点 | 仅 ≥ 8 MiB 且有 SHA1 或 SHA512。续传起点是已 sync 的区间 |
| 长度 | `finalize` 不符就删临时文件 |
| 哈希 | SHA1，否则 SHA512。没有 SHA256。无摘要时不哈希 |
| Range | v2 核起点、终点、总长和 `Content-Length` |
| 取消 | 停 worker，留断点，不改已提交文件 |
| 并发写 | 段终点用原子量；同路径有 `TargetReservation` |
| 原子替换 | 同卷改名。`rename_with_retry`（`net.rs:784`）不先删除已存在目标。Windows 上目标已存在时改名失败，坏文件可能留在原路径，任务记失败 |
| 去重 | 批内路径去重，跨批路径锁 |
| 无摘要成功 | 长度相等即成功或跳过。安装侧非深度修复时，长度等于清单大小也会跳过，即使清单有 SHA1 |

有哈希时，跨源字节会先拼进 `.v2.part`，整文件哈希失败就删除并重下，不会标成功。这挡住了「标成功」，不是拼接前验证。

## 8. 已关上的，后续阶段不要重做

- 镜像加官方备用，失败换源有上限。
- BMCLAPI / GitHub 单文件不拆段，BMCLAPI 100 ms 间隔。
- Range 不符不往中间写。
- 有哈希的整文件校验；≥ 8 MiB 断点；取消留断点；同路径去重。
- 空槽填空闲段；速度不足时按 40% 拆尾部。
- 安装器仍带 `-Djava.net.preferIPv4Stack=true`。
- 下载统计缺失时界面显示「—」，不造速度。
- 没有「耗时一到就杀掉还活着的安装器」的墙钟。保持这一点。

## 9. 仍未关上的缺口

这些才是后续阶段的范围。

### 任务 A，源选择与换源

- 测速是最多 512 KiB / 1.2 秒的突发。180 秒缓存可把突发快的 host 留在前面。
- 最终 302 节点不记分。没有 DNS、TCP、TLS、TTFB、成功率、超时次数、重试次数这些评分输入。
- `transfer_rates` 不能在任务开始后改源顺序，也不能反映未完成的慢段。
- 没有「持续低速」换源。5 秒且低于约 1 KB/s，或 15 到 30 秒无数据，才重试。72 KiB/s 不换源。
- 有哈希的跨源拼接只验 `Content-Range`，不先验内容是否同一文件。

### 任务 B，尾部慢任务

- 没有单任务低速识别，没有剩余时间，没有尾部优先。
- 队列不按大小排序。没有单文件分段数字上限。
- 受限主源不能拆。稳定低速在样本稳住后也不再拆，空槽不会转去备用源接管。

### 任务 C，持续低速

- 没有按连接区分正常、波动、持续低速、停滞、超时、断开、源异常。
- 滑动窗口只服务整批拆段，阈值写死，不随文件大小变，也没有设置项。

### 任务 D，安装器监督

- 八个状态都没有枚举。运行循环不采集存活以外的 CPU、子进程、文件活动、安装器日志变化、产物、退出码。
- 无输出只刷新已用时，不进入 Idle，不进入 SuspectedHang，不收集诊断。
- 取消只杀直接子进程。`wait()` 无超时。安装器拉起的 JVM 可能变成孤儿。
- `drop_broken_inputs` 会删 `libraries/` 里日志点名的输入，不管完不完整。这是失败重试路径，不是取消路径。

### 任务 E，可观测性

- 没有统一安装任务日志，没有任务 ID。
- 不记 Java 路径与版本、阶段起止、每个下载源、文件、速度、重试次数、安装器进程状态和退出码。
- 安装器自写日志跑完就删，诊断 zip 也不收它。
- 低速、网络错误、安装器无输出时不自动收集诊断。
- 无最后一次有效进展时间。无「疑似无响应」提示。下载管理页无查看详细日志入口。
- 安装器百分比来自关键字表，不是安装器自己的进度。不能在拿不到真实进度时把这张表说成真实百分比。

### 任务 F，完整性

- 下载引擎没有 SHA256。
- 无摘要时长度相等即成功或跳过。
- Windows 上改名不覆盖已存在目标。
- 有哈希时跨源字节先拼接，靠最终哈希挡住标成功。

### 任务 G

现有单测覆盖拆段、选源排序、安装器 IPv4 参数、下载卡片空统计。没有持续低速识别、备用源接管、安装器无响应状态、取消进程树这些场景的自动化测试。任务书要求的 Windows 上 Minecraft 1.21.7 + Forge 57.0.3 对照安装，本次审查没有执行，不能当作已通过。

## 10. 对后续实现的约束

1. 在现有 `Manager` / `Job` / `Seg` 上迭代。不另起一套下载引擎。
2. 不靠提高 `WORKERS_MAX`、缩短现有超时，或加频繁重试来掩盖慢源。
3. 保留 `.v2.part` 断点和 Range 核验。不降低已有哈希标准。
4. 不引入新的第三方依赖来做 DNS 或 CPU 采样；拿不到的项写明「不可获取」，不要编造。
5. 新增阈值必须有默认值，并且小文件、大文件、短抖动不能共用一个「一慢就换源」的判定。
6. 换源前必须能说明内容为什么可以接上。不能只靠 `Content-Range`。做不到安全拼接时，整文件换源重下，并且次数有上限。
7. 不因为安装耗时超过固定时间就杀 Java 进程。疑似无响应只改变状态和提示。
8. 取消必须能结束安装器拉起的子进程，且不能误删已完成的库。
9. 不把本次审查里的推测写成根因。16 分钟「处理中」只说明监督循环当时没有更多可观测进展。
