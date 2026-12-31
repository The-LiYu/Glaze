# Glaze

![release](https://img.shields.io/github/v/release/The-LiYu/Glaze?label=release)
![license](https://img.shields.io/github/license/The-LiYu/Glaze)
![platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64%20%7C%20x86%20%7C%20ARM64-blue)
![stack](https://img.shields.io/badge/Rust%20%2B%20Slint-1e1e1e?logo=rust)

使用 Rust + Slint 1 编写的**非官方、非商业** Minecraft: Java Edition 启动器。界面用 Slint 直接
在 GPU 上原生绘制，整个程序就是一个 `Glaze.exe`——没有 WebView2、没有 HTML/JS 层、不依赖任何
运行时资源。提供 Windows 10/11 的 x64、x86（32 位）和 ARM64 便携包。

> **非官方项目。** Glaze 与 Mojang Studios、Microsoft 没有任何隶属、背书或授权关系。
> "Minecraft" 是 Mojang Synergies AB 的商标。本仓库不包含任何 Mojang 的美术资源、图标或游戏本体文件。

## 目录

- [下载安装](#下载安装)
- [面向谁](#面向谁)
- [功能](#功能)
- [登录链路](#登录链路)
- [当前状态：Minecraft Services 白名单](#当前状态minecraft-services-白名单)
- [构建](#构建)
- [发布包](#发布包)
- [目录结构](#目录结构)
- [数据目录](#数据目录)
- [备注](#备注)
- [明确不做的事](#明确不做的事)
- [贡献与安全](#贡献与安全)
- [开源许可与隐私](#开源许可与隐私)
- [更新日志](#更新日志)

## 下载安装

- 从 [Releases](https://github.com/The-LiYu/Glaze/releases/latest) 下载 ZIP，选择匹配 Windows 架构
  （x64、x86 或 ARM64）的版本。
- 解压到当前 Windows 用户可写的目录，不要放进 `Program Files`；配置和启动器日志会保存在
  `Glaze.exe` 同级目录。
- 启动 `Glaze.exe`，在账号面板添加微软账号；在线游玩需要已购买 Java 版的账号。
- 选择 Minecraft 版本并安装；缺少对应 Java 运行时时启动器会自动下载。
- Modrinth 无需 API Key；CurseForge 默认使用 Glaze 托管代理（无需自行申请 Key），也可以在设置页
  主动切换为个人 Key，直连 CurseForge 官方 API。

升级可等启动器检查到新版后按弹窗提示更新（可在设置页关闭「启动时发现新版本」），也可退出程序后
下载新版 ZIP 覆盖 `Glaze.exe`；保留 `config.json`、游戏目录、存档及其他用户文件。

## 面向谁

用**玩家自己的微软账号**登录，启动玩家**已购买**的 Minecraft: Java Edition。登录时会校验
所有权：`GET https://api.minecraftservices.com/minecraft/profile` 返回 404 即视为未购买，
启动器直接终止，不提供任何绕过方式。Glaze 不提供、不解锁、不修补、不分发游戏本体。
另外提供可选的本地离线档案与 Yggdrasil 认证服务器登录；这两种方式不会创建微软或
Minecraft Services 会话。

## 功能

- **原版安装**：读 Mojang 官方版本清单；下载源可在 官方 / BMCLAPI / 自定义镜像 之间切换，
  失败自动回落，所有文件按官方清单做 SHA1 校验。
- **下载页分类**：正式版 / 预览版 / 愚人节版 / 全部；愚人节版按清单里 4 月 1 日的发布时间识别
  （15w14a、20w14infinite、24w14potato 等）。
- **加载器**：Fabric、Quilt、Forge、NeoForge。Fabric/Quilt 直接拉库文件；Forge/NeoForge 跑官方
  安装器，再把产出的版本目录改名归位到实例。
- **自定义版本名**：同一版本可以装多份并行；重补全、重命名都在「版本设置」里。
- **实例健康与排错**：检查 Java、游戏文件、重复 Mod 和可靠依赖信息；可确认的缺件支持定向补全。
  隔离实例支持辅助二分排错，由玩家手动测试并反馈，异常退出后支持恢复原始启用状态。
- **存档与实例管理**：克隆实例、存档备份与恢复、整合包升级；保护现有实例及存档。
- **本地游玩统计与快捷启动**：累计时长按实例记录，不上传；Windows 快捷方式可指定实例、识别改名，
  不携带账号令牌。
- **服务器列表与直连**：只读当前实例游戏目录的 `servers.dat`（支持 GZIP 与未压缩 NBT），仅在手动点击时查询服务器状态；受支持的稳定正式版经显式确认后可直连启动。绝不写入 `servers.dat`，也不改动旧版 `servers.json`。
- **内存自动管理**：按物理内存分档给 Xmx，也可手动填；G1、GC 停顿目标、字符串去重等参数按堆
  大小与 Java 版本适配。
- **Java 处理**：检测已有运行时，缺失时按版本下载对应 Mojang 运行时（8 / 17 / 21 / 25）。
- **启动**：classpath、natives、资源索引、日志配置、分辨率、内存、自定义 JVM 参数、版本隔离，
  兼容 1.7.10 这类老版本。
- **皮肤页**：CPU 软件光栅化的 3D 人物预览，用自己的皮肤或本地 PNG。
- **资源页**：模组 / 资源包 / 光影 / 数据包 / 整合包 的搜索、筛选与下载，中文名分层显示，版本
  列表按所选实例的 MC 版本与加载器过滤。
  - **Modrinth** 直连官方 v2 API。
  - **CurseForge** 默认通过 Glaze 的 HTTPS 托管代理 `cf.glazerain.icu:8443/v1` 请求资源元数据，
    由服务端使用托管 Key，启动器不携带该 Key。若在「设置 → CurseForge 接口」主动选择个人 Key，
    它以明文保存在本机 `config.json` 并通过 `x-api-key` 头直连官方 `api.curseforge.com/v1`。
    两种模式失败时均不会自动切换到另一模式；资源文件仍从接口返回的下载地址获取，
    不表示所有文件都经过 Glaze 代理。详见 [PRIVACY.md](PRIVACY.md)。
- **资源下载队列**：多个资源和模组安装任务串行执行，支持单项取消、失败重试及固定目标复核；暂不跨启动器重启恢复。
- **整合包导入**：解析 `.zip` 整合包并装成新实例。
- **缓存目录可自定义**（默认启动器目录下 `cache`）。
- **自动更新**：启动时检查 GitHub 最新 Release，按 gh-proxy.com、ghproxy.net、ghfast.top 顺序下载并校验 SHA-256，失败时回退到 GitHub 直连后替换并重启。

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

界面是普通 `.slint` 源码，编译期生成代码：

```
slint-app/ui/app.slint         窗口外壳，import 各页面与公共组件
slint-app/ui/components.slint  公共控件（按钮、卡片、输入框、图标）
slint-app/ui/types.slint       各页共用的结构体/数据模型
slint-app/ui/pages/*.slint     每页一个文件
```

## 发布包

在 `slint-app` 下构建后运行：

```powershell
cargo build --release
powershell -NoProfile -File scripts\package-release.ps1
```

脚本会在 `dist\` 生成本地 x64 便携 ZIP 和 SHA-256 校验文件，包内包含启动器、README、隐私说明和许可证。
GitHub Releases 另提供 x86 与 ARM64 包。请解压到当前用户可写目录；配置与日志保存在 exe 同级。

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
      ├─ curseforge.rs     # CurseForge 客户端（默认托管代理，可选个人 Key 直连）
      ├─ localize.rs       # 中文名表、分类翻译、中文搜索提示
      ├─ mcmod.rs          # MC百科 页面解析
      ├─ report.rs         # 工作线程 → 界面的进度事件
      └─ mc\               # 版本模型、安装、启动、加载器、整合包
```

## 数据目录

```
Glaze.exe
config.json          # 设置与本地账号令牌（首次保存时创建）
cache\               # 下载缓存、版本清单缓存、图标缓存
logs\                # 启动命令日志
skins\               # 本地皮肤 PNG
.minecraft\          # 默认在 exe 同级
  versions\<版本>\
  libraries\
  assets\
  runtime\           # 自动下载的 Java
```

## 备注

- 单窗口无系统边框，拖标题栏移动，右上角是最小化 / 最大化 / 关闭。
- 版本隔离默认开启：mods、saves、resourcepacks、shaderpacks 都在 `versions\<版本>\` 下。
- 自定义版本名不改游戏内版本：`versions\我的26.3\我的26.3.json` 里仍是官方 26.3。
- 内存自动档会留出约 40% 给系统；机器内存小于 4G 时给 1.5G。
- 日志：`logs\latest-command.txt`（启动命令）、
  `.minecraft\versions\<版本>\logs\launcher-output.log`（游戏 stdout/stderr）。

## 明确不做的事

- 不做盗版、破解登录、离线认证绕过；离线档案仅用本地用户名启动，不提供在线认证或所有权绕过。
- 不分发 Minecraft 客户端 jar、资源文件或其他 Mojang 内容。
- 不抓取 Mojang / Microsoft 账号数据，无遥测、无广告、无分析、无第三方崩溃上报。
- 不使用 Mojang 或 Microsoft 的徽标、图标与品牌元素。

## 贡献与安全

- 参与开发与提交 PR：[CONTRIBUTING.md](CONTRIBUTING.md)
- 漏洞私下上报：[SECURITY.md](SECURITY.md)（不要公开提 Issue）
- 普通问题与建议：[GitHub Issues](https://github.com/The-LiYu/Glaze/issues)

## 开源许可与隐私

- 代码：[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)
- 数据处理：[PRIVACY.md](PRIVACY.md)

## 更新日志

各版本变更见 [CHANGELOG.md](CHANGELOG.md)；最新版本为 `v1.0.3`。
