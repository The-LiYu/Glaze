# Glaze

![release](https://img.shields.io/github/v/release/The-LiYu/Glaze?label=release)
![license](https://img.shields.io/github/license/The-LiYu/Glaze)
![platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64%20%7C%20x86%20%7C%20ARM64-blue)
![stack](https://img.shields.io/badge/Rust%20%2B%20Slint-1e1e1e?logo=rust)

使用 Rust + Slint 编写的**非官方、非商业** Minecraft: Java Edition 启动器。采用原生桌面界面，无 WebView2 或 HTML/JS 前端，启动器以单个 `Glaze.exe` 运行。提供 Windows 10/11 的 x64、x86（32 位）和 ARM64 便携包。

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
- [源代码许可与隐私](#源代码许可与隐私)
- [更新日志](#更新日志)

## 下载安装

- 从 [Releases](https://github.com/The-LiYu/Glaze/releases/latest) 下载 ZIP，选择匹配 Windows 架构（x64、x86 或 ARM64）的版本；每个包均提供 SHA-256 校验文件。
- 解压到当前 Windows 用户可写的目录，不要放进 `Program Files`；配置和启动器日志会保存在
  `Glaze.exe` 同级目录。
- 启动 `Glaze.exe`，在账号面板添加微软账号；使用微软正版在线服务需要已购买 Java 版的账号。
- 选择 Minecraft 版本并安装；缺少对应 Java 运行时时启动器会自动下载。
- Modrinth 无需 API Key；CurseForge 默认使用 Glaze 托管代理（无需自行申请 Key），也可以在设置页
  主动切换为个人 Key，直连 CurseForge 官方 API。

升级可按启动器的新版本提示更新（可在设置页关闭「启动时发现新版本」），也可退出程序后下载、校验并解压新版 ZIP，仅替换 `Glaze.exe`。保留 `config.json`、`playtime.json`、游戏目录、存档及其他用户文件。

首次安装、SHA-256 校验、下载源 / 网络代理 / CurseForge 托管代理 / 自动更新排查步骤见 [Windows 首次安装与下载失败排查指南](docs/windows-install-and-download-troubleshooting.md)。

## 面向谁

用**玩家自己的微软账号**登录，启动玩家**已购买**的 Minecraft: Java Edition。登录时会校验
所有权：`GET https://api.minecraftservices.com/minecraft/profile` 返回 404 即视为未购买，
启动器直接终止，不提供任何绕过方式。Glaze 不提供、不解锁、不修补、不分发游戏本体。
另外提供可选的本地离线档案与 Yggdrasil 认证服务器登录；这两种方式不会创建微软或
Minecraft Services 会话。

## 功能

### 游戏安装与启动

- **版本安装**：读取 Mojang 官方版本清单，分类浏览正式版、预览版和愚人节版；支持官方、BMCLAPI 和自定义下载镜像。
- **加载器**：支持 Fabric、Quilt、Forge、NeoForge；前两者安装对应库文件，后两者执行官方安装器。
- **下载引擎**：并发下载、断点续传、按来源健康和速度调度、失败重试及镜像回退；依据可用的官方元数据校验文件完整性。
- **实例与 Java**：同一 Minecraft 版本可以创建多个自定义名称的实例，支持切换游戏根目录、版本隔离、重命名及重补全；检测本地 Java，缺失时按需安装对应运行时，也可手动指定路径。
- **启动设置**：自动或手动分配内存，自定义 JVM 参数、游戏分辨率和窗口模式，按版本处理 classpath、natives、资源及日志配置，并兼容部分旧版 Minecraft。

### 实例、资源与整合包

- **实例管理**：克隆实例、保护性删除、存档备份及恢复、整合包升级；对实例引用、路径及文件替换执行必要的安全校验。
- **Mod 管理**：搜索、启用或禁用、卸载、本地安装、检查兼容更新、版本锁定、批量更新及失败恢复；Mod 安装可处理必需与可选前置。
- **辅助排错**：隔离实例支持按依赖组进行 Mod 二分排错，由玩家手动测试并反馈，可取消或恢复原始启用状态。实例健康检查和独立的整合包缺件补全入口已在 v1.5.1 移除。
- **整合包**：支持 Modrinth `.mrpack`、CurseForge `.zip` 及受支持的带游戏文件 ZIP 导入；支持按内容选择导出 `.mrpack`、克隆和升级。纯资源导出包仅供手动解压；升级要求隔离实例及匹配的游戏和加载器底座。
- **资源浏览**：浏览、筛选及下载模组、整合包、资源包、光影和数据包；按目标实例的游戏版本与加载器筛选，支持中文名和异步中文简介补充。
  - **Modrinth**：直连官方 v2 API。
  - **CurseForge**：默认经 Glaze 的 HTTPS 托管代理 `cf.glazerain.icu:8443/v1` 请求资源元数据，客户端不携带托管 Key；也可主动选择个人 Key，直连官方 `api.curseforge.com/v1`。两种模式不自动互相回退；资源文件从接口返回的地址下载。个人 Key 明文保存在本机 `config.json`。详见 [PRIVACY.md](PRIVACY.md)。
- **资源任务队列**：连续添加多个安装或下载任务，串行执行，支持取消等待任务、失败重试与执行前目标复核；不跨启动器重启恢复。

### 账号与个性化

- **账号**：微软正版设备码登录、本地离线档案及可选 Yggdrasil 外置认证。
- **皮肤与披风**：3D 人物预览、微软账号皮肤上传、披风刷新与切换；正版和离线皮肤支持经典（Classic）与纤细（Slim）模型选择，外置账号皮肤由认证服务器管理。
- **外观**：十种配色主题（五种深色、五种浅色），原生无边框窗口。
- **游玩统计及快捷启动**：按实例保存本地累计游玩时长，可创建对应实例的 Windows 快捷方式，不携带账号令牌。
- **服务器列表**：只读所选实例实际游戏目录中的 `servers.dat`（GZIP 或未压缩 NBT），仅在玩家主动查询时检测状态，受支持版本可经确认直连启动；不修改服务器列表。

### 网络、缓存与维护

- **网络代理**：设置中默认关闭；可选择自动跟随 Windows 系统代理与环境变量，或手动输入 HTTP / HTTPS / SOCKS5 地址。用于启动器自身的游戏文件、资源文件下载、部分安装元数据请求与自更新，不改变系统代理配置；账号认证和资源搜索 API 不使用此下载代理。
- **自动更新**：检查 GitHub 最新正式 Release。关闭网络代理时优先尝试三个第三方加速地址，再回退官方；开启代理时优先官方地址，失败再尝试加速地址。下载包通过 SHA-256 校验后进行事务式替换，失败时尝试恢复。
- **缓存管理**：默认在启动器目录的 `cache\`，可设置独立缓存目录与容量上限，也可手动清理。
- **诊断**：记录安装与启动日志，支持导出诊断报告，并对敏感启动参数及日志内容进行脱敏。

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

需要 Rust stable、MSVC Build Tools（含 C++ 工具链）和 Windows SDK。以下命令从仓库根目录执行（默认 Windows x64 工具链）：

```powershell
cargo build --manifest-path slint-app/Cargo.toml --locked --release
```

产物为 `slint-app\target\release\glaze-slint.exe`，可复制到测试目录并改名为 `Glaze.exe`。正式版默认按 exe 所在目录定位数据；从开发构建目录运行时回退到仓库根目录。

本地回归可从仓库根目录运行：

```powershell
powershell -NoProfile -File scripts\check.ps1
```

脚本执行严格 Clippy 和 Release 单元测试，可加 `-Fmt` 额外检查格式。GitHub Actions 的 [verify.yml](.github/workflows/verify.yml) 还执行 Windows Slint 回调验证与 Release 构建；标签发布流程复用该验证。

## 发布包

从仓库根目录执行：

```powershell
cargo build --manifest-path slint-app/Cargo.toml --locked --release
powershell -NoProfile -File scripts\package-release.ps1
```

在 x64 默认工具链下，脚本在 `dist\` 生成 `Glaze-v<版本>-windows-x64.zip` 和对应的 `.sha256`，包内包含 `Glaze.exe`、README、隐私说明和许可证。它不会覆盖既有同名包。

[release.yml](.github/workflows/release.yml) 由 `v*` 标签触发：先运行验证，再构建 Windows x64、x86、ARM64 三种架构，核验产物与校验文件后统一发布。编译版本号来自 `slint-app/Cargo.toml`。

## 目录结构

以下为仓库的主要目录和源码模块：

```text
Glaze/
├─ .github/workflows/   # Windows 回归验证与三架构发布
├─ docs/                # API 审核材料、工程与验收文档
├─ scripts/             # 本地回归、发布打包
├─ slint-app/
│  ├─ Cargo.toml        # Rust 依赖及版本号
│  ├─ build.rs          # Slint 编译与 Windows 资源
│  ├─ ui/
│  │  ├─ app.slint      # 主窗口、全局弹窗及页面接线
│  │  ├─ theme.slint    # 配色主题
│  │  ├─ components.slint / types.slint
│  │  └─ pages/         # 各功能页面
│  └─ src/
│     ├─ main.rs        # 初始化与 UI 回调接线
│     ├─ ui/            # 页面业务回调、资源队列及事件桥接
│     ├─ model.rs / runtime.rs / report.rs
│     ├─ paths.rs / settings.rs / instance.rs
│     ├─ net.rs / net/  # 网络代理、下载调度与来源健康
│     ├─ mc/            # 版本、安装、启动、加载器、Mod、整合包及实例操作
│     ├─ java.rs        # Java 检测、运行时安装、内存推荐
│     ├─ auth.rs        # 微软、本地离线及外置认证
│     ├─ skin.rs / skin3d.rs
│     ├─ modrinth.rs / curseforge.rs / mcmod.rs / localize/
│     ├─ cache.rs       # 缓存管理
│     ├─ update.rs / update/  # 版本检查及更新事务
│     └─ logging.rs / crash.rs / error_report.rs
├─ README.md
├─ CHANGELOG.md
├─ PRIVACY.md
└─ LICENSE
```

构建产物及运行时数据不是版本库源代码。

## 数据目录

默认便携版的数据布局如下：

```text
Glaze.exe
config.json          # 配置、本地账号及令牌（明文，请勿分享）
playtime.json        # 实例累计游玩时长
cache\               # 下载、版本清单、图标等缓存
logs\                # 启动器日志与诊断信息
skins\               # 本地皮肤文件
.minecraft\          # 默认游戏根目录
  versions\          # 实例与版本元数据
  libraries\
  assets\
  runtime\           # 自动安装的 Java 运行时
```

游戏根目录可切换，缓存可独立设置（自定义位置下使用 `Glaze-cache` 子目录）。版本隔离默认开启；隔离实例的 mods、saves、resourcepacks、shaderpacks 等存放于对应版本目录，关闭隔离则使用共享游戏根目录。

## 备注

- 单窗口无系统边框，拖动标题栏移动，右上角提供最小化、最大化和关闭。
- 自定义实例名不改变实际 Minecraft 版本号。
- 自动内存根据物理内存分档推荐 Xmx，通常不超过物理内存的 60%，上限 12 GiB；亦可手动调整。
- 最近一次启动命令为 `logs\latest-command.txt`，游戏输出为实际游戏目录下的 `logs\launcher-output.log`。日志与诊断导出会对已识别的敏感信息脱敏，分享前仍建议检查。

## 明确不做的事

- 不做盗版、破解登录、离线认证绕过；离线档案仅用本地用户名启动，不提供在线认证或所有权绕过。
- 不分发 Minecraft 客户端 jar、资源文件或其他 Mojang 内容。
- 不抓取 Mojang / Microsoft 账号数据，无遥测、无广告、无分析、无第三方崩溃上报。
- 不使用 Mojang 或 Microsoft 的徽标、图标与品牌元素。

## 贡献与安全

- 社区交流和使用问答：[GitHub Discussions](https://github.com/The-LiYu/Glaze/discussions)
- Bug、功能建议和兼容性反馈：[Issue 模板](https://github.com/The-LiYu/Glaze/issues/new/choose)
- 参与开发：[贡献指南](CONTRIBUTING.md) · [Good First Issue](https://github.com/The-LiYu/Glaze/labels/good%20first%20issue)
- 漏洞私下上报：[SECURITY.md](SECURITY.md)（不要公开提 Issue）

## 源代码许可与隐私

- Glaze 自身代码采用 [MIT License](LICENSE) 开源；第三方依赖遵守各自许可。
- 数据处理：[PRIVACY.md](PRIVACY.md)

## 更新日志

各版本的完整更新记录见 [CHANGELOG.md](https://github.com/The-LiYu/Glaze/blob/main/CHANGELOG.md)。最新正式版本、发布说明及下载包见 [GitHub Releases](https://github.com/The-LiYu/Glaze/releases/latest)。仓库主分支可能包含尚未正式发布的功能。
