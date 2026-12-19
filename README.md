# Glaze

An unofficial, non-commercial Minecraft: Java Edition launcher written in Rust + Slint 1.
The whole UI is compiled into a single `Glaze.exe`: Slint draws the window natively on the GPU, so
there is no WebView2, no HTML/JS layer and no runtime assets to ship. Prebuilt portable packages
are available for Windows 10/11 x64, x86 (32-bit) and ARM64.

> **Unofficial project.** Glaze is not affiliated with, endorsed by, or approved by Mojang Studios
> or Microsoft. "Minecraft" is a trademark of Mojang Synergies AB. This repository contains no
> Mojang artwork, logos, or game assets.

## Who it is for

Glaze primarily signs users in with **their own Microsoft account** and launches a Minecraft: Java
Edition installation **they already own**. Ownership is verified during sign-in: if
`GET https://api.minecraftservices.com/minecraft/profile` returns 404, the account does not own
Java Edition and the launcher stops. Glaze does not provide, unlock, patch, or distribute the game,
and it does not bypass any account or ownership check. Optional local/offline and Yggdrasil-compatible
profiles are also available; they do not create a Microsoft or Minecraft Services session.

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
  - **CurseForge** is queried directly through its official API. You must provide your own API key
    in Settings; it is stored in the local `config.json` and sent to CurseForge, never embedded in
    the executable.
- **Modpack import** — `.mrpack` and CurseForge `.zip` modpacks are parsed and installed into a
  new instance; CurseForge file metadata is queried concurrently before downloads begin.
- **Configurable cache directory** (default `cache` next to the launcher).

## First launch

1. Download a ZIP from [GitHub Releases](https://github.com/The-LiYu/Glaze/releases/latest) and
   extract it into a folder your Windows account can write to; avoid `Program Files`. Choose the
   package matching your Windows architecture (x64, x86 or ARM64).
   Glaze keeps its config and launcher logs beside `Glaze.exe`.
2. Start `Glaze.exe` and add a Microsoft account in the account panel. Online play requires an
   account that owns Java Edition.
3. Choose a Minecraft version and install it. Glaze downloads the matching Java runtime when needed.
4. Modrinth works without a key. CurseForge requires your own API key, entered in Settings and sent
   directly to CurseForge.

Glaze does not auto-update. To update, exit it and replace `Glaze.exe` with the new release; keep
`config.json`, game data, saves, and other user files.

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
- Microsoft sign-in never asks for or handles the user's password; authorization happens in the
  browser at `https://microsoft.com/link`. If the optional Yggdrasil login is used, its credentials
  are sent to the authentication server the user configures.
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

GitHub Actions builds and publishes portable Windows packages for x64, x86 and ARM64 on each
version tag. For local regression checks, run the script below (clippy + unit tests; add `-Fmt`
to also check rustfmt):

```powershell
powershell -NoProfile -File scripts\check.ps1
```

## Windows release package

For a portable release, build from `slint-app`, then run:

```powershell
cargo build --release
powershell -NoProfile -File scripts\package-release.ps1
```

The script creates a local x64 ZIP and SHA-256 file under `dist\`, containing the launcher and its
README, privacy policy, and license. GitHub Releases also provides x64, x86 and ARM64 packages.
Extract a package to a user-writable folder; the portable launcher stores its configuration and
logs beside the executable.

The UI is plain `.slint` source compiled into the executable at build time:

```
slint-app/ui/app.slint          window shell, imports pages/components/types
slint-app/ui/components.slint   shared widgets (buttons, cards, inputs, icons)
slint-app/ui/types.slint        structs/models shared across pages
slint-app/ui/pages/*.slint      one file per page
```

## Project layout

```
slint-app/
  Cargo.toml        package "glaze-slint"
  ui/               app.slint window shell, components.slint, types.slint, pages/*.slint
  src/
    main.rs         entry point, state, startup wiring and debug hooks
    ui/             per-page callback bindings (bind(ui, state)) and common emitter
    paths.rs        directory conventions (game root / cache / logs)
    settings.rs     settings + account persistence
    net.rs          mirror mapping, concurrent downloads, progress reporting
    java.rs         Java detection and runtime download
    auth.rs         offline UUID + Microsoft sign-in chain (built-in client ID)
    instance.rs     installed instance list and metadata
    skin.rs         skin parsing + head rendering for account cards
    skin3d.rs       CPU software rasteriser for the 3D skin preview
    modrinth.rs     Modrinth v2 client, icon cache
    curseforge.rs   direct CurseForge API client (user-provided API key)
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
- Contributing: [CONTRIBUTING.md](CONTRIBUTING.md)
- Security policy: [SECURITY.md](SECURITY.md)

## Contact

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>
Security vulnerabilities — see [SECURITY.md](SECURITY.md) (do not open a public issue).

---

# Glaze（中文）

使用 Rust + Slint 1 编写的**非官方、非商业** Minecraft: Java Edition 启动器。界面用 Slint 直接
在 GPU 上原生绘制，整个程序就是一个 `Glaze.exe`——没有 WebView2、没有 HTML/JS 层、不依赖任何
运行时资源。提供 Windows 10/11 的 x64、x86（32 位）和 ARM64 便携包。

> **非官方项目。** Glaze 与 Mojang Studios、Microsoft 没有任何隶属、背书或授权关系。
> "Minecraft" 是 Mojang Synergies AB 的商标。本仓库不包含任何 Mojang 的美术资源、图标或游戏本体文件。

## 面向谁

用**玩家自己的微软账号**登录，启动玩家**已购买**的 Minecraft: Java Edition。登录时会校验
所有权：`GET https://api.minecraftservices.com/minecraft/profile` 返回 404 即视为未购买，
启动器直接终止，不提供任何绕过方式。Glaze 不提供、不解锁、不修补、不分发游戏本体。
另外提供可选的本地离线档案与 Yggdrasil 认证服务器登录；这两种方式不会创建微软或
Minecraft Services 会话。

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
  - **CurseForge** 直连官方 API。需要在设置里填写自己的 API Key；它保存在本机 `config.json`
    并发送给 CurseForge，不会编译进启动器。
- **整合包导入**：解析 `.zip` 整合包并装成新实例。
- **缓存目录可自定义**（默认启动器目录下 `cache`）。

## 首次启动

1. 从 [GitHub Releases](https://github.com/The-LiYu/Glaze/releases/latest) 下载 ZIP，选择匹配
   Windows 架构（x64、x86 或 ARM64）的版本，并解压到当前 Windows 用户可写的目录，不要放进
   `Program Files`；配置和启动器日志
   会保存在 `Glaze.exe` 同级目录。
2. 启动 `Glaze.exe`，在账号面板添加微软账号；在线游玩需要已购买 Java 版的账号。
3. 选择 Minecraft 版本并安装；缺少对应 Java 运行时时启动器会自动下载。
4. Modrinth 无需 API Key；CurseForge 需要在设置页填写自己的 Key，并由客户端直连发送给
   CurseForge。

启动器不会自动更新。升级前先退出程序，再用新版替换 `Glaze.exe`；保留 `config.json`、游戏目录、
存档及其他用户文件。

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
- 微软登录不索取、也接触不到密码；授权在浏览器 `https://microsoft.com/link` 完成。若使用
  可选的 Yggdrasil 登录，账号密码会发送到用户自行填写的认证服务器。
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

GitHub Actions 会在每个版本标签发布时构建并上传 Windows x64、x86 和 ARM64 便携包。
本地回归可运行下面的脚本（clippy + 单测；加 `-Fmt` 顺带检查 rustfmt）：

```powershell
powershell -NoProfile -File scripts\check.ps1
```

### Windows 发布包

在 `slint-app` 下构建后运行：

```powershell
cargo build --release
powershell -NoProfile -File scripts\package-release.ps1
```

脚本会在 `dist\` 生成本地 x64 便携 ZIP 和 SHA-256 校验文件，包内包含启动器、README、隐私说明和许可证。
GitHub Releases 另提供 x86 与 ARM64 包。请解压到当前用户可写目录；配置与日志保存在 exe 同级。

界面是普通 `.slint` 源码，编译期生成代码：

```
slint-app/ui/app.slint         窗口外壳，import 各页面与公共组件
slint-app/ui/components.slint  公共控件（按钮、卡片、输入框、图标）
slint-app/ui/types.slint       各页共用的结构体/数据模型
slint-app/ui/pages/*.slint     每页一个文件
```

## 目录结构

```
Glaze（仓库根目录）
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
   ├─ ui\                  # app.slint 窗口外壳、components.slint、types.slint、pages\*.slint
   └─ src\
      ├─ main.rs           # 入口、状态、启动接线与调试钩子
      ├─ ui\               # 各页回调注册（bind(ui, state)）与公共 emitter
      ├─ paths.rs          # 目录约定
      ├─ settings.rs       # 配置与账号持久化
      ├─ net.rs            # 镜像映射 / 并发下载 / 进度上报
      ├─ java.rs           # Java 检测与运行时下载
      ├─ auth.rs           # 离线 UUID + 微软登录链路（含内置 client_id）
      ├─ instance.rs       # 实例列表与元数据
      ├─ skin.rs           # 皮肤解析与账号头像
      ├─ skin3d.rs         # 3D 皮肤预览的 CPU 光栅化
      ├─ modrinth.rs       # Modrinth v2 客户端、图标缓存
      ├─ curseforge.rs     # CurseForge 客户端（官方 API，用户自备 Key）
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
- 离线档案仅使用本地用户名启动，不提供在线认证或任何所有权绕过。
- 不分发 Minecraft 客户端 jar、资源文件或其他 Mojang 内容。
- 不抓取 Mojang / Microsoft 账号数据，无遥测、无广告、无分析、无第三方崩溃上报。
- 不使用 Mojang 或 Microsoft 的徽标、图标与品牌元素。

## 许可与隐私

- 代码：[MIT](LICENSE)
- 数据处理：[PRIVACY.md](PRIVACY.md)
- 参与贡献：[CONTRIBUTING.md](CONTRIBUTING.md)
- 安全策略：[SECURITY.md](SECURITY.md)

## 联系

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>
安全漏洞上报 — 见 [SECURITY.md](SECURITY.md)（不要公开提 Issue）。
