# Glaze

An unofficial, non-commercial Minecraft: Java Edition launcher written in Rust + Slint 1.
The whole UI is compiled into a single `Glaze.exe`: Slint draws the window natively on the GPU, so
there is no WebView2, no HTML/JS layer and no runtime assets to ship (Windows 10/11 x64).

> **Unofficial project.** Glaze is not affiliated with, endorsed by, or approved by Mojang Studios
> or Microsoft. "Minecraft" is a trademark of Mojang Synergies AB. This repository contains no
> Mojang artwork, logos, or game assets.

## Who it is for

Glaze signs users in with **their own Microsoft account** and launches a Minecraft: Java Edition
installation **they already own**. Ownership is verified during sign-in: if
`GET https://api.minecraftservices.com/minecraft/profile` returns 404, the account does not own
Java Edition and the launcher stops. Glaze does not provide, unlock, patch, or distribute the game,
and it does not bypass any account or ownership check.

## What it does

- **Vanilla install** — version manifest read from Mojang's official launcher metadata. Download
  host switchable between official / BMCLAPI / a custom mirror, with automatic fallback; every file
  is SHA1-verified against the official manifest.
- **Download page filters** — release / snapshot / April Fools / all. April Fools versions are
  recognised by their 1 April release time in the Mojang manifest (15w14a, 20w14infinite,
  24w14potato, …).
- **Mod loaders** — Fabric, Quilt, Forge and NeoForge. Fabric/Quilt libraries are fetched directly;
  Forge/NeoForge run the official installer and the produced version directory is renamed into the
  local instance.
- **Custom install names** — install the same version as many times as you like under different
  local names; repair and rename live in *Version settings*.
- **Automatic memory** — Xmx tiered by physical RAM, or set it manually; JVM flags (G1, pause
  targets, string dedup) are derived from heap size and Java version.
- **Java handling** — detects existing runtimes, otherwise downloads the matching Mojang runtime
  (8 / 17 / 21 / 25).
- **Launching** — classpath, natives, asset index, logging config, resolution, custom JVM arguments,
  per-version isolation; legacy versions such as 1.7.10 are supported.
- **Skin page** — 3D character preview rendered on the CPU by a small software rasteriser, using
  the account's own skin or a local PNG.
- **Resource page** — search, filter and download mods, resource packs, shaders, data packs and
  modpacks, with Chinese names layered on top of the English ones and per-version lists filtered to
  the selected instance's Minecraft version and loader.
  - **Modrinth** is queried directly through its v2 API.
  - **CurseForge** is queried through a self-hosted relay (`/cf/...`). The CurseForge API key must
    not be published, so it never ships in the client; the client keeps only a bearer token for the
    relay and pins the relay's CA certificate.
- **Modpack import** — `.mrpack` and CurseForge `.zip` modpacks are parsed and installed into a
  new instance; CurseForge file metadata is queried concurrently before downloads begin.
- **Configurable cache directory** (default `cache` next to the launcher).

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

Requires the MSVC toolchain (Rust `x86_64-pc-windows-msvc`) and a Windows SDK. On this machine the
toolchain lives in `E:\Env` and `RUSTUP_HOME` / `CARGO_HOME` / MSVC + SDK paths are already persisted
in the user environment variables (see `E:\Env\README.md`), so a fresh terminal builds directly:

```powershell
cd slint-app
cargo build --release
```

Output: `slint-app\target\release\glaze-slint.exe`. Copy it to the project root as `Glaze.exe` (the
launcher resolves its data directories relative to wherever the exe sits, which is why the release
build keeps the game data out of `target`).

There is no CI; run the local regression script before committing (clippy + unit tests, add `-Fmt`
to also check rustfmt):

```powershell
powershell -NoProfile -File scripts\check.ps1
```

The UI is a single `.slint` file compiled at build time:

```
slint-app/ui/app.slint
```

## Project layout

```
slint-app/
  Cargo.toml        package "glaze-slint"
  ui/app.slint      the whole window: layout, components, callbacks
  src/
    main.rs         entry point, state, every UI callback
    paths.rs        directory conventions (game root / cache / logs)
    settings.rs     settings + account persistence
    net.rs          mirror mapping, concurrent downloads, progress reporting
    java.rs         Java detection and runtime download
    auth.rs         offline UUID + Microsoft sign-in chain (built-in client ID)
    instance.rs     installed instance list and metadata
    skin.rs         skin parsing + head rendering for account cards
    skin3d.rs       CPU software rasteriser for the 3D skin preview
    modrinth.rs     Modrinth v2 client, icon cache
    curseforge.rs   CurseForge client through the self-hosted relay
    localize.rs     Chinese name tables, category translation, Chinese search hints
    mcmod.rs        MC百科 (mcmod.cn) page resolution
    report.rs       progress event plumbing between worker threads and the UI
    mc/             version model, install, launch, loaders, modpacks
```

## Data directories

```
Glaze.exe
config.json          settings + local account tokens (created on first save)
cache\               download cache, version manifest cache, icon cache
logs\                launch command log
skins\               locally stored skin PNGs
.minecraft\          game data, next to the exe by default
  versions\<name>\
  libraries\
  assets\
  runtime\           auto-downloaded Java
```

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

使用 Rust + Slint 1 编写的**非官方、非商业** Minecraft: Java Edition 启动器。界面用 Slint 直接
在 GPU 上原生绘制，整个程序就是一个 `Glaze.exe`——没有 WebView2、没有 HTML/JS 层、不依赖任何
运行时资源（Windows 10/11 x64）。

> **非官方项目。** Glaze 与 Mojang Studios、Microsoft 没有任何隶属、背书或授权关系。
> "Minecraft" 是 Mojang Synergies AB 的商标。本仓库不包含任何 Mojang 的美术资源、图标或游戏本体文件。

## 面向谁

用**玩家自己的微软账号**登录，启动玩家**已购买**的 Minecraft: Java Edition。登录时会校验
所有权：`GET https://api.minecraftservices.com/minecraft/profile` 返回 404 即视为未购买，
启动器直接终止，不提供任何绕过方式。Glaze 不提供、不解锁、不修补、不分发游戏本体。

## 现在能做什么

- **原版安装**：读 Mojang 官方版本清单；下载源可在 官方 / BMCLAPI / 自定义镜像 之间切换，
  失败自动回落，所有文件按官方清单做 SHA1 校验。
- **下载页分类**：正式版 / 预览版 / 愚人节版 / 全部；愚人节版按清单里 4 月 1 日的发布时间识别
  （15w14a、20w14infinite、24w14potato 等）。
- **加载器**：Fabric、Quilt、Forge、NeoForge。Fabric/Quilt 直接拉库文件；Forge/NeoForge 跑官方
  安装器，再把产出的版本目录改名归位到实例。
- **自定义版本名**：同一版本可以装多份并行；重补全、重命名都在「版本设置」里。
- **内存自动管理**：按物理内存分档给 Xmx，也可手动填；G1、GC 停顿目标、字符串去重等参数按堆
  大小与 Java 版本适配。
- **Java 处理**：检测已有运行时，缺失时按版本下载对应 Mojang 运行时（8 / 17 / 21 / 25）。
- **启动**：classpath、natives、资源索引、日志配置、分辨率、内存、自定义 JVM 参数、版本隔离，
  兼容 1.7.10 这类老版本。
- **皮肤页**：CPU 软件光栅化的 3D 人物预览，用自己的皮肤或本地 PNG。
- **资源页**：模组 / 资源包 / 光影 / 数据包 / 整合包 的搜索、筛选与下载，中文名分层显示，版本
  列表按所选实例的 MC 版本与加载器过滤。
  - **Modrinth** 直连官方 v2 API。
  - **CurseForge** 经自建转发服务（`/cf/...`）。CF 的 API Key 不能公开，所以只在服务端保存，
    客户端只持有转发令牌，并内置该服务的 CA 证书做 pinning。
- **整合包导入**：解析 `.zip` 整合包并装成新实例。
- **缓存目录可自定义**（默认启动器目录下 `cache`）。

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

需要 MSVC 工具链（Rust `x86_64-pc-windows-msvc`）和 Windows SDK。本机已把
`RUSTUP_HOME`、`CARGO_HOME`、MSVC/SDK 的 `PATH` 等写进用户环境变量（详见 `E:\Env\README.md`），
新开终端直接构建即可，不用再手工设环境：

```powershell
cd slint-app
cargo build --release
```

产物是 `slint-app\target\release\glaze-slint.exe`，复制到项目根改名 `Glaze.exe` 即可运行。启动器
按 exe 所在位置推导数据目录，所以发布版把游戏数据留在 `target` 外面。

仓库不放 CI，提交前跑一遍本地回归脚本（clippy + 单测；加 `-Fmt` 顺带检查 rustfmt）：

```powershell
powershell -NoProfile -File scripts\check.ps1
```

界面只有一个 `.slint` 文件，编译期生成代码：

```
slint-app/ui/app.slint
```

## 目录结构

```
D:\Projects\Launcher
├─ Glaze.exe               # 编译产物（release）
├─ config.json             # 启动器配置（含本地账号令牌）
├─ cache\                  # 下载缓存 / 版本清单缓存 / 图标缓存
├─ logs\                   # 启动命令日志
├─ skins\                  # 本地皮肤 PNG
├─ .minecraft\             # 游戏数据，跟 exe 同级
│  ├─ versions\<版本>\
│  ├─ libraries\
│  ├─ assets\
│  └─ runtime\             # 自动下载的 Java
└─ slint-app\              # Rust + Slint 工程
   ├─ ui\app.slint         # 整个窗口：布局、组件、回调
   └─ src\
      ├─ main.rs           # 入口、状态、所有 UI 回调
      ├─ paths.rs          # 目录约定
      ├─ settings.rs       # 配置与账号持久化
      ├─ net.rs            # 镜像映射 / 并发下载 / 进度上报
      ├─ java.rs           # Java 检测与运行时下载
      ├─ auth.rs           # 离线 UUID + 微软登录链路（含内置 client_id）
      ├─ instance.rs       # 实例列表与元数据
      ├─ skin.rs           # 皮肤解析与账号头像
      ├─ skin3d.rs         # 3D 皮肤预览的 CPU 光栅化
      ├─ modrinth.rs       # Modrinth v2 客户端、图标缓存
      ├─ curseforge.rs     # CurseForge 客户端（经自建转发）
      ├─ localize.rs       # 中文名表、分类翻译、中文搜索提示
      ├─ mcmod.rs          # MC百科 页面解析
      ├─ report.rs         # 工作线程 → 界面的进度事件
      └─ mc\               # 版本模型、安装、启动、加载器、整合包
```

## 备注

- 单窗口无系统边框，拖标题栏移动，右上角是最小化 / 最大化 / 关闭。
- 版本隔离默认开启：mods、saves、resourcepacks、shaderpacks 都在 `versions\<版本>\` 下。
- 自定义版本名不改游戏内版本：`versions\我的26.3\我的26.3.json` 里仍是官方 26.3。
- 内存自动档会留出约 40% 给系统；机器内存小于 4G 时给 1.5G。
- 日志：`logs\latest-command.txt`（启动命令）、
  `.minecraft\versions\<版本>\logs\launcher-output.log`（游戏 stdout/stderr）。

## 明确不做的事

- 不做盗版、破解登录、离线认证绕过。
- 不分发 Minecraft 客户端 jar、资源文件或其他 Mojang 内容。
- 不抓取 Mojang / Microsoft 账号数据，无遥测、无广告、无分析、无第三方崩溃上报。
- 不使用 Mojang 或 Microsoft 的徽标、图标与品牌元素。

## 许可与隐私

- 代码：[MIT](LICENSE)
- 数据处理：[PRIVACY.md](PRIVACY.md)

## 联系

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>
