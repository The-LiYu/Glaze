# Privacy Policy — Glaze

Last updated: 2026-11-30

Glaze is an unofficial, non-commercial Minecraft: Java Edition launcher. It is a local desktop
application (Windows 10/11 x64) built with Rust + Tauri 2. This document explains what data the
launcher handles and where it goes.

## Summary

- **The developer collects nothing.** No telemetry, no analytics, no ads, no crash reporting, no
  account database, no server operated by the developer.
- Everything the launcher knows is stored **on your own computer**.
- The only network peers are Microsoft, Xbox Live, Mojang (Minecraft Services / official file
  manifests), and — if you choose a mirror — a third-party file mirror for game files.

## Data the launcher handles

| Data | Where it is stored | Why |
| --- | --- | --- |
| Microsoft account display name, Minecraft UUID, XUID | `config.json` next to `Glaze.exe` | Show the current account, build the launch command |
| Minecraft access token, Microsoft refresh token, expiry | `config.json` (plain text) | Keep you signed in; refresh without re-authorising |
| Settings (mirror, memory, JVM args, window size, paths, custom version names) | `config.json` | Remember your preferences |
| Optional CurseForge API key (only if you enter one) | `config.json` | Used for CurseForge requests, if that feature is enabled |
| Game files, logs, caches | `.minecraft\`, `cache\`, `logs\` next to the launcher | Installing and running the game |
| Launcher output log of a game session | `.minecraft\versions\<version>\logs\launcher-output.log` | Local debugging |

No password is ever requested, entered, or stored. Authorisation happens in your browser on
Microsoft's own pages (`https://microsoft.com/link`).

## Network endpoints contacted

- `login.microsoftonline.com` — OAuth 2.0 device code flow (`XboxLive.signin offline_access`)
- `user.auth.xboxlive.com`, `xsts.auth.xboxlive.com` — Xbox Live / XSTS tokens
- `api.minecraftservices.com` — `login_with_xbox`, `minecraft/profile`, entitlement-related reads
- Mojang launcher metadata and CDN (`piston-meta.mojang.com`, `launchermeta.mojang.com`,
  `libraries.minecraft.net`, `resources.download.minecraft.net`, `launcher.mojang.com`,
  `files.minecraftforge.net` etc. as required by the version manifest) — version manifests, client
  jars, libraries, assets, Java runtimes
- Optional mirror hosts (only when you switch the download source): `bmclapi2.bangbang93.com`, or a
  mirror URL you type yourself
- `api.modrinth.com`, `api.curseforge.com` — only for the roadmap features (Stage 3), when built

Requests carry only what is needed for that call (for example, your Minecraft access token when
asking Minecraft Services for your profile). Nothing else is attached.

## Local storage and deletion

All state lives in files next to the executable (`config.json`, `.minecraft\`, `cache\`, `logs\`).
Deleting `config.json` removes the stored account and tokens; deleting `.minecraft\` removes the
game installation and data. Uninstalling the launcher means deleting its folder.

Note: tokens are stored as plain text in `config.json`, protected only by your Windows user
account. Do not copy this file to a shared or untrusted location. Revoke access at any time from
your Microsoft account's privacy page ("Apps and services that can access your data").

## Children

Glaze is not directed at children. Microsoft family settings (for example, a minor account needing
parental consent) are handled by Microsoft during sign-in; the launcher does not collect age data.

## Third parties

Microsoft, Xbox Live and Mojang process your account data under their own privacy statements. A
mirror operator, if you select one, will see your IP address and which game file you download.
Glaze itself sends nothing to the developer.

## Changes

Material changes to this policy will be committed to this repository with a new "last updated"
date. Because the launcher has no backend, an update only takes effect when you update the app.

## Contact

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>

---

# 隐私说明（中文）

最后更新：2026-11-30

Glaze 是**非官方、非商业**的 Minecraft: Java Edition 启动器，本地桌面程序（Windows 10/11 x64，
Rust + Tauri 2）。本文说明它处理哪些数据、数据去了哪里。

## 一句话

- **开发者不收集任何数据**：无遥测、无统计、无广告、无崩溃上报、没有账号库、也没有开发者服务器。
- 启动器知道的一切都只存在**你自己的电脑上**。
- 联网对象只有：微软 / Xbox Live / Mojang（Minecraft Services 与官方文件清单），以及——如果你
  主动切换下载源——第三方文件镜像。

## 处理的数据

| 数据 | 存放位置 | 用途 |
| --- | --- | --- |
| 微软账号显示名、Minecraft UUID、XUID | `Glaze.exe` 同目录的 `config.json` | 显示当前账号、拼启动命令 |
| Minecraft 访问令牌、微软刷新令牌、过期时间 | `config.json`（明文） | 保持登录、免重复授权 |
| 设置项（镜像源、内存、JVM 参数、窗口尺寸、路径、自定义版本名） | `config.json` | 记住偏好 |
| CurseForge API Key（仅在你主动填写时） | `config.json` | 仅用于 CurseForge 请求 |
| 游戏文件、日志、缓存 | 同目录 `.minecraft\`、`cache\`、`logs\` | 安装与运行游戏 |
| 单次游戏的启动器输出日志 | `.minecraft\versions\<版本>\logs\launcher-output.log` | 本地排查 |

启动器从不索取、记录或保存密码；授权全程在浏览器里、在微软自己的页面上完成
（`https://microsoft.com/link`）。

## 会访问的网络地址

- `login.microsoftonline.com`：OAuth 2.0 设备码流程（`XboxLive.signin offline_access`）
- `user.auth.xboxlive.com`、`xsts.auth.xboxlive.com`：Xbox Live / XSTS 令牌
- `api.minecraftservices.com`：`login_with_xbox`、`minecraft/profile` 等
- Mojang 官方清单与 CDN（`piston-meta.mojang.com`、`launchermeta.mojang.com`、
  `libraries.minecraft.net`、`resources.download.minecraft.net` 等）：版本清单、客户端 jar、
  依赖库、资源文件、Java 运行时
- 可选镜像（仅在你切换下载源时）：`bmclapi2.bangbang93.com` 或你自填的镜像地址
- `api.modrinth.com`、`api.curseforge.com`：仅阶段 3 功能实现后使用

每次请求只携带该请求必需的信息（例如向 Minecraft Services 查询档案时带上你的 Minecraft
访问令牌），不额外附带其他数据。

## 本地存储与删除

所有状态都在程序目录下的文件里（`config.json`、`.minecraft\`、`cache\`、`logs\`）。删除
`config.json` 即清掉账号与令牌；删除 `.minecraft\` 即清掉游戏安装与存档；卸载启动器就是删掉
它的文件夹。

注意：令牌以明文存放在 `config.json`，仅受你的 Windows 用户账户保护。不要把该文件拷到共享或
不可信位置。你也可以随时在微软账号的隐私页面（"可以访问你的数据的应用和服务"）吊销授权。

## 儿童

本程序并非面向儿童。未满成年账号需要家长同意等情形由微软在登录过程中处理，启动器不收集年龄
信息。

## 第三方

微软、Xbox Live、Mojang 按各自的隐私声明处理你的账号数据；若你选择了镜像，镜像运营方能看到你
的 IP 与所下载的游戏文件。Glaze 本身不向开发者发送任何内容。

## 变更

本说明如有实质修改，会以新的「最后更新」日期提交到本仓库。由于没有后端，只有你更新程序时才会
生效。

## 联系

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>
