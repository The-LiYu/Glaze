# Glaze

An unofficial, non-commercial Minecraft: Java Edition launcher written in Rust + Tauri 2.
The UI is plain HTML/CSS/JS with no build step; the backend is Rust; the app runs as a single
`Glaze.exe` on top of the system WebView2 (Windows 10/11 x64).

> **Unofficial project.** Glaze is not affiliated with, endorsed by, or approved by Mojang Studios
> or Microsoft. "Minecraft" is a trademark of Mojang Synergies AB. This repository contains no
> Mojang artwork, logos, or game assets.

## Who it is for

Glaze signs users in with **their own Microsoft account** and launches a Minecraft: Java Edition
installation **they already own**. Ownership is verified during sign-in: if
`GET https://api.minecraftservices.com/minecraft/profile` returns 404, the account does not own
Java Edition and the launcher stops. Glaze does not provide, unlock, patch, or distribute the game,
and it does not bypass any account or ownership check.

## What it does (Stage 1)

- **Vanilla install** — version manifest read from Mojang's official launcher metadata. Download
  host switchable between official / BMCLAPI / a custom mirror, with automatic fallback; every
  file is SHA1-verified against the official manifest.
- **Download page filters** — release / snapshot / April Fools / all. April Fools versions are
  recognised by their 1 April release time in the Mojang manifest (15w14a, 20w14infinite,
  24w14potato, …).
- **Custom install names** — install the same version as many times as you like under different
  local names; repair and rename live in *Version settings*.
- **Automatic memory** — Xmx tiered by physical RAM (1.5 GB on a 4 GB machine, 8 GB on 16 GB, up to
  12 GB), or set it manually.
- **JVM tuning** — G1, pause targets and string deduplication added automatically, adapted to heap
  size and Java version.
- **Configurable cache directory** (default `cache` next to the launcher) — manifest cache and
  natives temp files follow it.
- **Concurrent downloads, SHA1 verification, incremental repair** — re-running *repair* only
  fetches what is missing.
- **Java handling** — detects existing runtimes (common install paths, `PATH`, previously
  downloaded runtimes); when missing, downloads the matching Mojang runtime (8 / 17 / 21 / 25).
- **Launching** — classpath, natives, asset index, logging config, resolution, memory, custom JVM
  arguments, per-version isolation; legacy versions such as 1.7.10 are supported.
- **Accounts** — Microsoft account sign-in (OAuth 2.0 device code flow), plus a purely local
  "offline" profile name that starts an already-installed version without signing in. The offline
  profile authenticates against nothing and grants no access to online servers.

## Authentication details

```
Microsoft OAuth 2.0 (device code, authority "consumers", scope "XboxLive.signin offline_access")
  → Xbox Live user authentication  (user.auth.xboxlive.com)
  → XSTS authorization             (xsts.auth.xboxlive.com, relying party rp://api.minecraftservices.com/)
  → POST api.minecraftservices.com/authentication/login_with_xbox
  → GET  api.minecraftservices.com/minecraft/profile
```

- Client ID: `580685e9-eb8e-465a-bd4c-917ca73eb643` — public client (no client secret), personal
  Microsoft accounts only, device code flow (no redirect URI required).
- Glaze never asks for, sees, or stores a password. Authorization happens in the user's browser at
  `https://microsoft.com/link`.
- Access / refresh tokens stay on the local machine — see [PRIVACY.md](PRIVACY.md).

## Status: Minecraft Services allow-list

Minecraft Services restricts third-party applications. A client ID that has not been reviewed gets
`403 Invalid app registration` from `login_with_xbox`. Access is granted per client ID through
Mojang's *Java Edition Game Service API Review or Application Process* (allow-list).

For this client ID, Microsoft sign-in, Xbox Live authentication and XSTS authorization succeed.
The client ID was submitted to Mojang's allow-list review on 2026-11-30 and **approved on
2026-12-01** (review batch 11.30.2026), so `login_with_xbox` is authorized. The submitted project
information is in [docs/application.md](docs/application.md).

## Build

```powershell
$env:RUSTUP_HOME='D:\Rust\rustup'; $env:CARGO_HOME='D:\Rust\cargo'
cd src-tauri
cargo build --release
```

Output: `src-tauri\target\release\Glaze.exe`. `cargo run` resolves paths to the project root during
development, so `target` stays clean.

Headless self-check:

```powershell
# install / repair a version (progress printed to console); the second argument is the local name
Glaze.exe --install 1.21.8
Glaze.exe --install 1.21.8 "1.21.8 with mods"

# launch with an offline profile (the launcher exits after 15 s, the game keeps running)
Glaze.exe --launch 1.7.10 TestPlayer
```

## Project layout

```
src-tauri/src/
  main.rs          entry point + headless mode
  cmds.rs          commands exposed to the frontend
  paths.rs         directory conventions
  settings.rs      settings + account persistence
  net.rs           mirror mapping / concurrent downloads / progress events
  java.rs          Java detection and runtime download
  auth.rs          offline UUID + Microsoft sign-in chain (built-in client ID)
  mc/              version model, install, launch
ui/                frontend (index.html / styles.css / app.js)
```

## Roadmap

- Stage 2: Fabric / Quilt / Forge / NeoForge / OptiFine installation (download installer, merge
  version JSON).
- Stage 3: Modrinth and CurseForge browsing and downloading for mods, resource packs, shaders, data
  packs and modpacks.

## What Glaze does not do

- No piracy, no cracked accounts, no offline authentication bypass.
- No redistribution of Minecraft client jars, assets, or any other Mojang content.
- No scraping of Mojang / Microsoft account data; no telemetry, ads, analytics, or third-party
  crash reporting.
- No use of Mojang or Microsoft logos, icons, or branding.

## License & privacy

- Code: [MIT](LICENSE)
- Data handling: [PRIVACY.md](PRIVACY.md)

## Contact

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>

---

# Glaze（中文）

使用 Rust + Tauri 2 编写的**非官方、非商业** Minecraft: Java Edition 启动器。界面是原生
HTML/CSS/JS（无构建链），后端是 Rust，打包后是单个 `Glaze.exe`，依赖系统 WebView2
（Windows 10/11 x64）。

> **非官方项目。** Glaze 与 Mojang Studios、Microsoft 没有任何隶属、背书或授权关系。
> "Minecraft" 是 Mojang Synergies AB 的商标。本仓库不包含任何 Mojang 的美术资源、图标或游戏本体文件。

## 面向谁

用**玩家自己的微软账号**登录，启动玩家**已购买**的 Minecraft: Java Edition。登录时会校验
所有权：`GET https://api.minecraftservices.com/minecraft/profile` 返回 404 即视为未购买，
启动器直接终止，不提供任何绕过方式。Glaze 不提供、不解锁、不修补、不分发游戏本体。

## 现在能做什么（阶段 1）

- **原版安装**：读 Mojang 官方版本清单；下载源可在 官方 / BMCLAPI / 自定义镜像 之间切换，
  失败自动回落，所有文件按官方清单做 SHA1 校验。
- **下载页分类**：正式版 / 预览版 / 愚人节版 / 全部；愚人节版按清单里 4 月 1 日的发布时间识别
  （15w14a、20w14infinite、24w14potato 等）。
- **自定义版本名**：同一版本可以装多份并行；重补全、重命名都在「版本设置」里，下载页只负责装。
- **内存自动管理**：按物理内存分档给 Xmx（4G 机器 1.5G，16G 机器 8G，最多 12G），也可关掉手动填。
- **JVM 优化参数**：自动加 G1、GC 停顿目标、字符串去重等，按堆大小与 Java 版本适配。
- **缓存目录可自定义**（默认启动器目录下 `cache`），清单缓存与 natives 临时文件跟着走。
- **并发下载 + SHA1 校验 + 增量补全**：再次「重新补全」只补缺的文件。
- **Java 处理**：检测已有运行时（常见安装路径、`PATH`、已下载运行时），缺失时按版本下载对应
  Mojang 运行时（8 / 17 / 21 / 25）。
- **启动**：classpath、natives、资源索引、日志配置、分辨率、内存、自定义 JVM 参数、版本隔离，
  兼容 1.7.10 这类老版本。
- **账号**：微软账号登录（OAuth 2.0 设备码流程）；另有纯本地的「离线」用户名，仅用于启动本机
  已安装的版本，不向任何服务认证，也无法进入在线服务器。
- **四个页面**：主页（版本列表 + 启动）、下载（原版）、版本设置、设置。

## 登录链路

```
微软 OAuth 2.0（设备码，authority consumers，scope XboxLive.signin offline_access）
  → Xbox Live 用户认证
  → XSTS 授权（relying party rp://api.minecraftservices.com/）
  → POST api.minecraftservices.com/authentication/login_with_xbox
  → GET  api.minecraftservices.com/minecraft/profile
```

- Client ID：`580685e9-eb8e-465a-bd4c-917ca73eb643`（公共客户端，无 client secret，
  仅个人微软账号，设备码流程，无需重定向 URI）。
- 启动器从不索取、也接触不到密码；授权在浏览器 `https://microsoft.com/link` 完成。
- 令牌只保存在本机，见 [PRIVACY.md](PRIVACY.md)。

## 当前状态：Minecraft Services 白名单

Minecraft Services 对第三方应用采取白名单制。未经审核的 client ID 调用 `login_with_xbox` 会
收到 `403 Invalid app registration`。本 client ID 已按 Mojang 的
*Java Edition Game Service API Review or Application Process* 于 2026-11-30 提交白名单申请，
**2026-12-01 收到审核通过通知**（审核批次 11.30.2026），client ID 已加入 API 白名单，
`login_with_xbox` 可以正常换取 Minecraft 令牌。申请材料见
[docs/application.md](docs/application.md)。

## 构建

```powershell
$env:RUSTUP_HOME='D:\Rust\rustup'; $env:CARGO_HOME='D:\Rust\cargo'
cd D:\Projects\Launcher\src-tauri
cargo build --release
```

产物 `src-tauri\target\release\Glaze.exe`，复制到项目根即可运行。开发期 `cargo run` 会自动把
根目录认到工程根，不会污染 `target`。

### 无界面自检

```powershell
# 只安装 / 补全某个版本（进度打印到控制台）；第二个参数是本地版本名，可省略
Glaze.exe --install 1.21.8
Glaze.exe --install 1.21.8 "1.21.8 带模组"

# 用离线账号直接启动（15 秒后启动器自己退出，游戏继续跑）
Glaze.exe --launch 1.7.10 TestPlayer

# 打印官方清单各分类数量与愚人节版列表（排查分类用）
Glaze.exe --list-versions
```

## 目录结构

```
D:\Projects\Launcher
├─ Glaze.exe               # 编译产物（release）
├─ config.json             # 启动器配置（首次改设置后生成，含本地账号令牌）
├─ cache\                  # 下载缓存 / 版本清单缓存（可在设置里换位置）
├─ .minecraft\             # 游戏数据，跟 exe 同级
│  ├─ versions\<版本>\
│  ├─ libraries\
│  ├─ assets\
│  └─ runtime\             # 自动下载的 Java
├─ ui\                     # 前端（index.html / styles.css / app.js）
└─ src-tauri\              # Rust 后端
   └─ src\
      ├─ main.rs           # 入口 + 无界面模式
      ├─ cmds.rs           # 前端可调用的命令
      ├─ paths.rs          # 目录约定
      ├─ settings.rs       # 配置与账号持久化
      ├─ net.rs            # 镜像映射 / 并发下载 / 进度事件
      ├─ java.rs           # Java 检测与运行时下载
      ├─ auth.rs           # 离线 UUID + 微软登录链路（含内置 client_id）
      └─ mc\               # 版本模型、安装、启动
```

## 后续计划

- 阶段 2：Fabric / Quilt / Forge / NeoForge / OptiFine 安装（下载 installer + 合并 version json，
  `VersionJson::merge` 已就绪）。
- 阶段 3：Modrinth 与 CurseForge 的模组 / 资源包 / 光影 / 数据包 / 整合包搜索与下载
  （CurseForge 需要 API Key，设置页已留字段）。

## 明确不做的事

- 不做盗版、破解登录、离线认证绕过。
- 不分发 Minecraft 客户端 jar、资源文件或其他 Mojang 内容。
- 不抓取 Mojang / Microsoft 账号数据，无遥测、无广告、无分析、无第三方崩溃上报。
- 不使用 Mojang 或 Microsoft 的徽标、图标与品牌元素。

## 备注

- 窗口无系统边框，拖标题栏移动，右上角是最小化 / 最大化 / 关闭。
- 版本隔离默认开启：mods、saves、resourcepacks、shaderpacks 都在 `versions\<版本>\` 下。
- 自定义版本名不改游戏内版本：`versions\我的26.3\我的26.3.json` 里仍是官方 26.3，方便以后换加载器。
- 内存自动档会留出约 40% 给系统；机器内存小于 4G 时给 1.5G，别指望跑大型整合包。
- 日志：`logs\latest-command.txt`（启动命令）、`.minecraft\versions\<版本>\logs\launcher-output.log`（游戏 stdout/stderr）。

## 许可与隐私

- 代码：[MIT](LICENSE)
- 数据处理：[PRIVACY.md](PRIVACY.md)

## 联系

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>

