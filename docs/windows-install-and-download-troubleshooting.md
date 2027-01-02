# Windows 首次安装与下载失败排查指南

本指南面向首次在 Windows 10/11 上使用 Glaze 的玩家，涵盖安装包选择、SHA-256 校验、解压、初次启动，以及游戏下载源、网络代理、CurseForge 托管代理与启动器自身更新的排查顺序。

> **安全提醒**：请仅从官方 [GitHub Releases](https://github.com/The-LiYu/Glaze/releases/latest) 下载发布包。**不要**关闭文件完整性校验、使用来源不明的镜像，或在 Issue / PR / 群聊中上传 `config.json`、账号令牌、密码、个人 API Key 或私人存档。

## 1. 选择对应的 Windows 架构包

打开 [Releases](https://github.com/The-LiYu/Glaze/releases/latest) 后，每个版本均提供三种 Windows 便携包及对应的 `.sha256` 校验文件：

| 发布包文件名 | 对应 Windows 架构 | 常见设备 |
| --- | --- | --- |
| `Glaze-v<版本>-windows-x64.zip` | 64 位 Intel / AMD（`x86_64`） | 绝大多数台式机与笔记本 |
| `Glaze-v<版本>-windows-x86.zip` | 32 位 x86（`i686`） | 老式 32 位 Windows 系统 |
| `Glaze-v<版本>-windows-arm64.zip` | 64 位 ARM（`aarch64`） | Windows on ARM 设备 |

按 `Win + Pause` 或打开 Windows「设置 → 系统 → 关于」，查看「系统类型」。32 位操作系统选 `x86`。64 位操作系统请按处理器类型选择 `x64` 或 `arm64`。

## 2. 校验 ZIP 文件完整性（SHA-256）

下载完成后，请同时下载对应的 `.sha256` 文件，将两个文件放在同一目录。在该目录打开 PowerShell，将 `$zip` 的值替换为实际下载的 ZIP 文件名，再运行整个代码块：

```powershell
& {
    $ErrorActionPreference = 'Stop'
    $zip = "Glaze-v<版本>-windows-x64.zip"
    $raw = Get-Content -LiteralPath "$zip.sha256" -Raw
    $expected = (([string]$raw).Trim() -split '\s+')[0]
    if ($expected -notmatch '^[0-9a-fA-F]{64}$') {
        throw "校验文件缺少有效的 SHA-256 值。"
    }
    $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    "match=$($expected -eq $actual)"
}
```

- 如果报错或没有输出 `match`，请检查目录、文件名和校验文件内容，校验通过前不要解压运行。
- 输出 `match=True`：文件完整，可以继续解压。
- 输出 `match=False`：下载不完整或文件损坏。请删除该 ZIP 并重新从官方 Releases 下载，**不要忽略校验错误直接运行**。

## 3. 解压与初次启动

1. **选择可写目录**：将 ZIP 解压到当前 Windows 用户拥有读写权限的独立目录（例如 `D:\Games\Glaze\` 或 `%LOCALAPPDATA%\Glaze\`）。**不要**解压到 `C:\Program Files\` 等受保护目录，也不要直接从压缩包预览窗口里双击运行。
   - Glaze 默认采用便携模式，会在 `Glaze.exe` 同级目录生成 `config.json`、`playtime.json`、`cache\`、`logs\`、`skins\` 和 `.minecraft\`。
2. **启动程序**：双击 `Glaze.exe`。
   - Glaze 是单文件原生桌面程序，不依赖 WebView2。
   - 如果启动后立刻退出，先确认后台没有另一个 Glaze 实例（单实例互斥体会在新进程启动过快时退出），再查看同级目录的 `logs\crash.log` 与最新运行日志。
3. **添加账号**：在账号面板中添加微软正版账号（设备码登录，授权在浏览器 `https://microsoft.com/link` 完成，不索取密码），或按需使用本地离线档案 / Yggdrasil 外置认证。
4. **安装游戏与 Java**：选择目标 Minecraft 版本安装；缺少对应 Java 运行时时，启动器会自动下载到 `.minecraft\runtime\`。

### 升级已有安装

- 可在启动器新版本提示中直接更新，或退出 Glaze 后下载并校验新版 ZIP，**仅替换 `Glaze.exe`**。
- 保留原有的 `config.json`、`playtime.json`、`.minecraft\`（游戏目录与存档）及其他用户文件。

## 4. 区分四类下载与网络链路

遇到下载失败、超时或列表加载失败时，先确认具体是哪条链路出了问题，再按对应设置排查：

| 链路 | 涉及功能 | 受「下载源」影响？ | 受「网络代理」影响？ |
| --- | --- | --- | --- |
| **游戏下载源** | 原版版本清单、资源/库文件、Java 运行时下载 | 是（`官方源` / `BMCLAPI`） | 是 |
| **网络代理** | 游戏文件、资源文件下载、部分安装元数据与自更新 | — | 是（默认关闭；`自动跟随` 或 `手动代理`） |
| **CurseForge 托管代理** | CurseForge 资源搜索与元数据（默认 `https://cf.glazerain.icu:8443/v1`） | 否 | 否（账号认证和资源搜索 API 不走此下载代理） |
| **启动器自身更新** | 检查 GitHub 最新 Release、下载更新包并校验替换 | 否 | 是（仅下载更新 ZIP 时切换地址。关闭代理时先尝试加速地址，失败后使用官方地址。开启代理时顺序相反。） |

## 5. 按报错与症状排查

### A. 游戏或加载器安装失败、下载卡住

1. 进入设置页「**下载与网络**」。
2. 若使用「**官方源**」超时或速度极慢，可切换「**下载源**」为「**BMCLAPI**」（国内镜像，路径与官方一致，可随时切回）。
3. 若网络不稳定或频繁连接重置，将「**下载并发线程**」（默认 `32`，范围 `1-64`）适当降到 `8-16`。
4. 若本机使用代理上网，打开「**网络代理**」：
   - 「**自动跟随**」会读取 Windows 系统代理及 `HTTP_PROXY` / `HTTPS_PROXY` 环境变量；
   - 「**手动代理**」可填写 HTTP / HTTPS / SOCKS5 地址（例如 `http://127.0.0.1:7890` 或 `socks5://127.0.0.1:7890`），填写后点击「**保存**」。
5. 再次触发安装；下载引擎支持 `.part` 断点续传与失败重试。

### B. CurseForge 搜索报错、无结果或提示未填 Key

1. 进入设置页「**CurseForge 接口**」，查看「**API Key 来源**」：
   - 「**内置 Key**」（默认）：通过 Glaze 托管代理请求元数据，有限流（**每 IP 60 次/分钟**），**失败时不会自动切换到个人 Key**。若短时间频繁翻页或搜索触发限流，稍候再试。
   - 「**个人 Key**」：直连 CurseForge 官方 API，需在 `console.curseforge.com` 申请并粘贴到「**个人 API Key**」后点击「**保存**」。如果留空，资源页会提示「个人 Key 模式还没填 CurseForge API Key」。
2. 记住：切换「**下载源**」或开启「**网络代理**」**不会**改变 CurseForge 搜索 API 的请求路径。资源搜索成功后，实际资源文件下载才会使用「**网络代理**」。
3. 若 Modrinth 可用而仅 CurseForge 异常，优先判断是托管代理限流/可达性或个人 Key 无效问题。

### C. 启动器自动更新检查或下载失败

1. 进入设置页「**更新**」，查看「**当前版本**」与「**更新状态**」提示，点击「**检查更新**」手动重试。
2. 如需切换更新提醒方式，可调整「**启动时发现新版本**」开关（开启时弹窗提示，关闭时仅底部提示条提醒）。
3. 检查版本失败时，请确认能否访问 GitHub API。若需单独下载 `.sha256` 校验文件，启动器会请求该文件的原始地址。这两步都不会尝试更新 ZIP 的加速地址。若已启用代理，请在「**下载与网络**」检查代理地址与连通性。
4. 若自动更新反复失败，可退出程序后按第 1～3 节从官方 Releases 手动下载、校验 SHA-256 并仅替换 `Glaze.exe`。

## 6. 收集日志与反馈

需要向社区或 Issue 反馈时：

1. 在设置页「**下载与网络**」点击「**打开日志目录**」（对应 `Glaze.exe` 同级 `logs\` 目录，每次启动单独一份，保留最近 10 份；崩溃记录见 `logs\crash.log`）。
2. 如需导出完整诊断信息，可使用启动器的诊断导出功能；虽然导出前会做敏感信息脱敏，**分享前仍请人工检查**。
3. **切勿附带** `config.json`、令牌、个人 CurseForge API Key 或私人存档。

## 验证说明

- 本文档中的菜单名称、配置项、架构文件名、SHA-256 校验格式、限流阈值（60 次/分钟/IP）及代理作用范围均对照仓库当前源码与 `.github/workflows/release.yml` 核对。
- 本指南撰写于无 Windows 图形桌面与无 Rust 构建环境的 Linux 环境中，Windows 10/11 实机运行（含 `x86` / `ARM64` 架构及真实网络/代理环境）尚未在本机逐项实测。
