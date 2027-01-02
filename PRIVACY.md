# Privacy Policy — Glaze

Last updated: 2027-01-02

Glaze is an unofficial, non-commercial Minecraft: Java Edition launcher. It is a local desktop
application (Windows 10/11 x64, x86 and ARM64) built with Rust + Slint. This document explains what data the
launcher handles and where it goes.

## Summary

- **The launcher has no telemetry, analytics, ads or automatic crash reporting, and no developer-operated account database.**
  CurseForge resource metadata requests use a Glaze-operated HTTPS proxy by default; this service is not a login service.
- Account and settings data are stored **on your own computer**.
- The launcher connects directly to Microsoft/Xbox/Mojang, Modrinth, MC百科 and download hosts
  selected by version metadata or the mirror setting. You can choose how CurseForge metadata
  requests are routed. Optional Yggdrasil login connects to the authentication server you configure.

## Data the launcher handles

| Data | Where it is stored | Why |
| --- | --- | --- |
| Microsoft account display name, Minecraft UUID, XUID | `config.json` next to `Glaze.exe` | Show the current account, build the launch command |
| Minecraft access token, Microsoft refresh token, expiry | `config.json` (plain text) | Keep you signed in; refresh without re-authorising |
| Yggdrasil account name, access token, authentication server URL | `config.json` (plain text) | Sign in through the server you configured |
| Settings (mirror, memory, JVM args, window size, paths, custom version names, CurseForge key mode) | `config.json` | Remember your preferences |
| Optional personal CurseForge API key (only if you enter one) | `config.json` (plain text) | Sent directly to the official CurseForge API in personal-key mode, not to the hosted proxy |
| Game files and cache | Configured game/cache folders; launcher logs in `logs\` next to the executable | Installing and running the game |
| Per-instance accumulated playtime and local directory identifiers | `playtime.json` next to `Glaze.exe` | Local playtime statistics; not uploaded |
| Server names, addresses and icons | `servers.dat` in the selected game's working directory | Read-only display of the Minecraft server list |
| Instance shortcut target (launcher path, instance name, registered root and directory identifiers; no account tokens) | Windows `.lnk` file at the location you select | Open the specified instance |
| Game-session output log | Logs folder inside the configured game instance | Local debugging |
| Last launch command | `logs\latest-command.txt` next to the executable; auth token/session arguments are redacted | Local debugging |

Microsoft sign-in never asks for or handles your password; authorisation happens in your browser on
Microsoft's own pages (`https://microsoft.com/link`). If you choose Yggdrasil login, the username
and password you enter are sent to the authentication server you configured; Glaze does not store
that password. Minecraft access tokens are stored in plain text in `config.json`. The launch command
log redacts Minecraft `--accessToken` and `--session` values. Logs from older versions may still
contain them, so delete an existing `logs\latest-command.txt` when upgrading.

## Network endpoints contacted

- `login.microsoftonline.com` — OAuth 2.0 device code flow (`XboxLive.signin offline_access`)
- `user.auth.xboxlive.com`, `xsts.auth.xboxlive.com` — Xbox Live / XSTS tokens
- `api.minecraftservices.com` — `login_with_xbox`, `minecraft/profile`, entitlement-related reads
- Minecraft and loader download hosts, including Mojang, Forge, NeoForge, Fabric, Quilt and the
  configured mirror — client jars, libraries, assets and loader metadata
- Optional mirror hosts (only when you switch the download source): `bmclapi2.bangbang93.com`, or a
  mirror URL you type yourself
- `api.modrinth.com` and Modrinth file hosts — resource search, metadata and downloads
- `https://cf.glazerain.icu:8443/v1` — the default Glaze-operated hosted proxy for CurseForge
  resource metadata, including search, project/file IDs, filters and download-link lookup.
  The server uses a managed key; the client does not send an API key or account tokens to this proxy.
  The proxy receives the request and can see its source IP address.
- `https://api.curseforge.com/v1` — when you manually choose personal-key mode, the launcher
  sends your personal key directly to the official API in the `x-api-key` header.
- File hosts in the CurseForge API response — resource file downloads, independent of the selected metadata mode.
- `search.mcmod.cn` — optional Chinese resource-name lookup
- `mod.mcimirror.top` — asynchronous Chinese resource-description lookup. Sends public
  Modrinth project IDs or CurseForge mod IDs, not account tokens or personal API keys;
  responses are cached locally in `cache/res_translations.json`. The service can see the source IP.
- `authlib-injector.yushi.moe` or its BMCLAPI mirror — only if Yggdrasil login needs to download
  the injector
- The Yggdrasil server URL you enter — only when you use that optional account type
- Minecraft server addresses you select — DNS lookup (when a hostname is used) and TCP status
  queries only when you explicitly request a status check; a server can see the connecting IP
  address. A confirmed direct connection is passed to Minecraft for the game to connect.

Requests carry only the data needed by the selected feature. CurseForge metadata requests are
made through the selected mode only; failures do not automatically switch to the other mode.
The hosted proxy processes resource metadata requests and applies rate limits; it is not an account
service. The launcher does not send telemetry or analytics. This client-side description does not establish a request-log retention period for the hosted proxy;
no zero-retention promise is made here.

## Local storage and deletion

Settings and account tokens live in `config.json` next to the executable; game files and cache live
in the configured folders; launcher logs live in `logs\` next to the executable. Deleting
`config.json` removes saved accounts and settings; deleting the configured game folder removes game
installations and data. Uninstalling the portable launcher means deleting its folder and any
separately configured game/cache folders. Manage saved servers in Minecraft. With Glaze closed,
delete `playtime.json` to clear playtime or remove a legacy `servers.json` to clear old launcher favourites. Links saved outside
the launcher folder can be removed separately.

Note: tokens are stored as plain text in `config.json`, protected only by your Windows user
account. Do not copy this file to a shared or untrusted location. Revoke access at any time from
your Microsoft account's privacy page ("Apps and services that can access your data").

## Children

Glaze is not directed at children. Microsoft family settings (for example, a minor account needing
parental consent) are handled by Microsoft during sign-in; the launcher does not collect age data.

## Third parties

Microsoft, Xbox Live, Mojang, Modrinth, CurseForge, MC百科, MCIM, any selected mirror, and any configured
Yggdrasil server process requests under their own privacy statements. These services can see your
IP address and the requests made to them. In the default CurseForge mode, the Glaze-operated
proxy also receives the resource metadata request and its source IP address; in personal-key mode,
the request goes directly to CurseForge.

## Changes

Material changes to this policy will be committed to this repository with a new "last updated"
date. Changes to the launcher take effect when you update it; changes to the hosted proxy may
take effect independently.

## Contact

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>

---

# 隐私说明（中文）

最后更新：2027-01-02

Glaze 是**非官方、非商业**的 Minecraft: Java Edition 启动器，本地桌面程序（Windows 10/11 x64、x86 和 ARM64，
Rust + Slint）。本文说明它处理哪些数据、数据去了哪里。

## 一句话

- **启动器不发送遥测或统计数据**：无广告、无自动崩溃上报、无开发者账号库。CurseForge 资源元数据
  请求默认经过 Glaze 运营的 HTTPS 托管代理，该服务不用于登录。
- 账号和设置只存在**你自己的电脑上**。
- 启动器会直连微软 / Xbox Live / Mojang、Modrinth、MC 百科，以及版本清单或下载源指定的文件服务器。
  CurseForge 元数据请求路径取决于你选择的模式；可选的 Yggdrasil 登录会连接你自己填写的认证服务器。

## 处理的数据

| 数据 | 存放位置 | 用途 |
| --- | --- | --- |
| 微软账号显示名、Minecraft UUID、XUID | `Glaze.exe` 同目录的 `config.json` | 显示当前账号、拼启动命令 |
| Minecraft 访问令牌、微软刷新令牌、过期时间 | `config.json`（明文） | 保持登录、免重复授权 |
| Yggdrasil 账号名、访问令牌、认证服务器地址 | `config.json`（明文） | 通过用户配置的服务器登录 |
| 设置项（镜像源、内存、JVM 参数、窗口尺寸、路径、自定义版本名、CurseForge Key 来源） | `config.json` | 记住偏好 |
| CurseForge 个人 API Key（仅在你主动填写时） | `config.json`（明文） | 个人 Key 模式直发官方 API，不发送给托管代理 |
| 游戏文件、缓存 | 配置的游戏/缓存目录；启动器日志在 exe 同目录 `logs\` | 安装与运行游戏 |
| 实例累计游玩时长及本地目录身份 | `Glaze.exe` 同目录 `playtime.json` | 本地游玩统计，不上传 |
| 服务器名称、地址和图标 | 所选版本实际游戏目录中的 `servers.dat` | 只读显示 Minecraft 多人游戏列表 |
| 实例快捷方式目标（启动器路径、实例名、注册根与目录身份，不含账号令牌） | 用户选择位置的 Windows `.lnk` 文件 | 打开指定实例 |
| 游戏输出日志 | 配置的游戏实例目录下的 `logs\` | 本地排查 |
| 最近一次启动命令 | exe 同目录 `logs\latest-command.txt`；认证 token/session 参数会脱敏 | 本地排查 |

微软登录不会索取或接触密码；授权全程在微软自己的浏览器页面完成
（`https://microsoft.com/link`）。若选择 Yggdrasil 登录，输入的用户名和密码会发送到用户配置的
认证服务器；启动器不保存密码。访问令牌以明文保存在 `config.json`。启动命令日志会隐藏
Minecraft 的 `--accessToken` 和 `--session` 参数；旧版本生成的 `logs\latest-command.txt`
仍可能包含令牌，升级时请删除该文件。

## 会访问的网络地址

- `login.microsoftonline.com`：OAuth 2.0 设备码流程（`XboxLive.signin offline_access`）
- `user.auth.xboxlive.com`、`xsts.auth.xboxlive.com`：Xbox Live / XSTS 令牌
- `api.minecraftservices.com`：`login_with_xbox`、`minecraft/profile` 等
- Minecraft 与加载器下载服务器（Mojang、Forge、NeoForge、Fabric、Quilt，以及所选镜像）：
  客户端 jar、依赖库、资源文件和加载器元数据
- 可选镜像（仅在你切换下载源时）：`bmclapi2.bangbang93.com` 或你自填的镜像地址
- `api.modrinth.com` 和 Modrinth 文件服务器：搜索、元数据与资源下载
- `https://cf.glazerain.icu:8443/v1`：默认 Glaze 托管代理，用于 CurseForge 资源元数据请求，
  如搜索、项目/文件 ID、筛选及查询下载链接。服务端使用托管 Key；客户端不向代理发送 API Key 或账号令牌。
  代理会收到对应请求，并可看到请求来源 IP。
- `https://api.curseforge.com/v1`：你主动切换为个人 Key 模式时直连官方 API，个人 Key 通过
  `x-api-key` 头发送给 CurseForge。
- CurseForge API 返回的文件服务器：下载资源文件，与所选元数据请求模式分开。
- `search.mcmod.cn`：可选的中文资源名查询
- `mod.mcimirror.top`：异步查询资源中文简介，发送公开的 Modrinth 项目 ID 或 CurseForge 模组 ID，
  不发送账号令牌或个人 API Key。译文保存在本地 `cache/res_translations.json`，服务可见请求来源 IP。
- `authlib-injector.yushi.moe` 或 BMCLAPI 镜像：仅 Yggdrasil 登录需要下载 injector 时访问
- 用户填写的 Yggdrasil 认证服务器：仅使用该登录方式时访问
- 你选择的 Minecraft 服务器：仅主动查询状态时进行 DNS 解析（使用域名时）和 TCP 状态请求；
  服务器可看到连接来源 IP。确认直连时，由启动器把地址交给 Minecraft 游戏进行连接。

请求只携带该功能必需的数据。CurseForge 元数据请求只使用选定的模式，失败时不会自动换模式。
托管代理处理资源元数据请求并限流，不是账号服务。启动器不发送遥测或分析数据。
本文基于客户端实际请求路径，尚未确定托管代理服务端的请求日志保留期限，不承诺零留存。

## 本地存储与删除

账号和设置在 exe 同目录的 `config.json`；游戏和缓存位于用户配置的目录；启动器日志在 exe
同目录的 `logs\`。删除 `config.json` 会移除保存的账号和设置；删除配置的游戏目录会移除游戏和
存档。卸载便携版启动器时删除其目录，以及单独配置的游戏/缓存目录。请在 Minecraft 中管理服务器。
关闭启动器后，可删除 `playtime.json` 清除累计游玩记录，或删除旧版 `servers.json` 清除旧收藏。
保存在启动器目录之外的快捷方式可单独删除。

注意：令牌以明文存放在 `config.json`，仅受你的 Windows 用户账户保护。不要把该文件拷到共享或
不可信位置。你也可以随时在微软账号的隐私页面（"可以访问你的数据的应用和服务"）吊销授权。

## 儿童

本程序并非面向儿童。未满成年账号需要家长同意等情形由微软在登录过程中处理，启动器不收集年龄
信息。

## 第三方

微软、Xbox Live、Mojang、Modrinth、CurseForge、MC 百科、MCIM、你选择的镜像和配置的 Yggdrasil
服务器按各自的隐私声明处理请求；这些服务可看到你的 IP 和对应请求。默认 CurseForge 模式下，
Glaze 托管代理还会收到资源元数据请求和来源 IP；个人 Key 模式则由客户端直连 CurseForge。

## 变更

本说明如有实质修改，会以新的「最后更新」日期提交到本仓库。启动器的修改随程序更新生效；
托管代理的变更可能独立生效。

## 联系

GitHub Issues — <https://github.com/The-LiYu/Glaze/issues>
