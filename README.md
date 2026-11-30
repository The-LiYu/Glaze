# Glaze

Rust + Tauri 2 写的私人用 Minecraft 启动器。界面是原生 HTML/CSS/JS（无构建链），后端是 Rust，打包后单个 exe + 系统 WebView2。

## 现在能做什么（阶段 1）

- 原版版本安装：从 Mojang 官方清单拉取，下载源可在 **官方 / BMCLAPI / 自定义镜像** 之间切换，失败自动回落另一侧
- 并发下载 + SHA1 校验 + 增量补全（再次「重新补全」只补缺的文件）
- Java 自动检测（常见安装路径 + PATH + 已下载运行时），缺失时按版本自动下载对应 Mojang 运行时（8 / 17 / 21 / 25）
- 启动游戏：classpath、natives、资源索引、日志配置、分辨率、内存、自定义 JVM 参数、版本隔离目录，兼容 1.7.10 这类老版本参数
- 登录：离线账号 + 微软正版（OAuth 设备码，client_id 已内置，无需填写）
- 四个页面：主页（版本列表 + 启动）、下载（原版）、版本设置、设置

## 目录

```
D:\Projects\Launcher
├─ Glaze.exe               # 编译产物（release）
├─ config.json             # 启动器配置（首次改设置后生成）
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

## 构建

```powershell
$env:RUSTUP_HOME='D:\Rust\rustup'; $env:CARGO_HOME='D:\Rust\cargo'
cd D:\Projects\Launcher\src-tauri
cargo build --release
```

产物 `src-tauri\target\release\Glaze.exe`，复制到项目根即可运行。开发期 `cargo run` 会自动把根目录认到工程根，不会污染 `target`。

### 无界面自检

```powershell
# 只补全 / 安装某个版本（进度打印到控制台）
Glaze.exe --install 1.21.8

# 用离线账号直接启动（15 秒后启动器自己退出，游戏继续跑）
Glaze.exe --launch 1.7.10 TestPlayer
```

## 微软正版登录

client_id 已经内置在 `src-tauri/src/auth.rs` 的 `DEFAULT_CLIENT_ID`，界面里不需要填。
点「切换账号 → 微软正版登录」，会弹出 8 位设备码，去 <https://microsoft.com/link> 输入并授权即可。

内置客户端要求 Azure 应用满足：

- 受支持的账户类型：**仅个人 Microsoft 账户**
- 认证 → **允许公共客户端流：是**
- 不需要配重定向 URI（设备码流程不用）

如果报 `AADSTS700016` / `unauthorized_client`，说明这个 ID 对应的应用不在「个人账户」目录里（账户类型选错了，或复制的是对象 ID 而不是应用程序 ID）。改好注册后可以直接用；也可以临时在 `config.json` 里加 `"ms_client_id": "新的GUID"` 覆盖内置值，不必重新编译。

## 待办（阶段 2 / 3）

- 阶段 2：Fabric / Quilt / Forge / NeoForge / OptiFine 安装（下载 installer + 合并 version json，`VersionJson::merge` 已就绪）
- 阶段 3：Modrinth 与 CurseForge 的模组 / 资源包 / 光影 / 数据包 / 整合包搜索与下载（CurseForge 需要 API Key，设置页已留字段）

## 备注

- 窗口无系统边框，拖标题栏移动，右上角是最小化 / 最大化 / 关闭
- 版本隔离默认开启：mods、saves、resourcepacks、shaderpacks 都在 `versions\<版本>\` 下
- 日志：`logs\latest-command.txt`（启动命令）、`.minecraft\versions\<版本>\logs\launcher-output.log`（游戏 stdout/stderr）
