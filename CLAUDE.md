# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目

Glaze：Rust + Slint 的 Minecraft Java 启动器，单 exe、无 WebView。代码在 `slint-app/`，package 名 `glaze-slint`。界面入口 `ui/app.slint`（import `ui/pages/*.slint`、`components.slint`、`types.slint`），构建期由 `build.rs` 用 `slint-build` 编译进二进制，同时用 `winres` 写入 exe 图标与版本信息。

## 常用命令

```powershell
cd slint-app
cargo build --release            # 产物 target\release\glaze-slint.exe
cargo test <keyword>             # 跑单个测试；测试全在 #[cfg(test)] 模块里
cargo clippy --all-targets --release -- -D warnings

# 提交前本地回归（clippy -D warnings + cargo test --release；-Fmt 另查 rustfmt）
powershell -NoProfile -File scripts\check.ps1

# 部署：启动器按 exe 所在目录推导数据目录，必须复制到根目录再运行
Copy-Item slint-app\target\release\glaze-slint.exe .\Glaze.exe -Force

# 本地发布包：先 cargo build --release，再生成 dist\Glaze-v<ver>-windows-x64.zip + .sha256（已存在则拒绝覆盖）
powershell -NoProfile -File scripts\package-release.ps1

# 远端发布/补传（推 v* tag 触发 release.yml：3 架构构建 + GitHub Release + Gitee 同步）
git push github v<ver>
gh workflow run release.yml -f tag=v<ver>   # 仅补传 GitHub 资产到 Gitee / 刷新 Gitee Release 说明
```

- 无测试 CI，回归只靠 `scripts\check.ps1`；GitHub Actions 负责发布（`release.yml`）与 main 同步 Gitee（`gitee-mirror.yml`）。
- 全仓**未**统一 rustfmt（`cargo fmt` 会产生数千行 diff）。不要顺手全仓格式化；只格式化自己改的行。
- 版本号唯一来源是 `slint-app/Cargo.toml` 的 `version`：界面 `ver_text`、`USER_AGENT`、exe 文件版本都从 `CARGO_PKG_VERSION` 取。
- 发版流程：改 `Cargo.toml` 与 `Cargo.lock` 版本 → 写 `CHANGELOG.md` → 提交 `chore(release): bump package version` → 打轻量 tag `v<ver>` 并推送。
- 写 `CHANGELOG.md` 前先跑 `git log --oneline v<上一版本>..HEAD` 核对：区间内全部用户可见的功能/修复都要列进对应版本，不能只写最新一个提交（纯文档/CI 提交可不列）。

## 架构

启动流程 `src/main.rs`：`paths::init()` → `Settings::load()` → 扫描 `versions/` → 构造 `AppState` → `AppWindow::new()` → 灌初始数据 → 各页 `bind(&ui, state)` → `ui.show()` → `ui.run()`。`main.rs` 只负责启动与全局接线。

- **分页回调**：`src/ui/` 下每个模块一个 `bind(ui, state)`，在 `main.rs` 统一注册；`resource/` 与 `version/` 是子页目录，由各自的 `mod.rs` 再分发。新增页面时四处一起改：`ui/pages/<x>.slint`、`app.slint` 里 import 并渲染它、`src/ui/mod.rs` 加 `pub mod`、`src/ui/<x>.rs` 的 `bind`（在 `main.rs` 注册；`ui::pack::bind` 在拖放分支里另注册）。
- **共享导入**：`src/prelude.rs` 集中 re-export 生成类型、业务模块与常用 std 类型；页面文件只写 `use crate::prelude::*;`。新增公共模块在 prelude 放行一次。
- **状态**：`AppState`（`src/model.rs`）用 `Rc<RefCell<>>` 只在 UI 线程读写。跨线程/全局量在 `src/runtime.rs` 与各模块的 `OnceLock<Mutex<..>>` 里（`res_store()`、`res_vers()`、`install_slot()` 等），命名与用法照抄现有函数。
- **后台任务 → UI**：工作线程通过 `report::Emitter`（`src/report.rs`）发 `(event, JSON)`，`ui/common.rs::make_emitter` 用 `slint::invoke_from_event_loop` 搬回 UI 线程改属性。新增事件在 `make_emitter` 的 match 里加分支。
- **路径**：一切走 `src/paths.rs`（`root` / `game_dir` / `versions_dir` / `libs` / `assets` / `cache_dir`）。游戏目录可切换，禁止写死绝对路径。正式版根目录=exe 所在目录；从 `target/debug|release` 运行时自动回退到工程根。
- **mc/ 游戏侧**：`manifest`（版本清单，缓存在 `cache/version_manifest_v2.json`，30 分钟）、`install`（原版安装、SHA1 校验、`missing_files` 完整性判断）、`launch`（拼命令行、起 java 进程）、`loader/`（Fabric/Quilt 直拉库；Forge/NeoForge 跑官方 installer。`pipeline::ensure_vanilla` 在合并安装前保证底座完整，`installer.rs` 给安装器加 `-Djava.net.preferIPv4Stack=true` 避开 IPv6 黑洞，别删）、`modpack`（先嗅探再分发：mrpack / 包内嵌 mrpack / CF `manifest.json` / 裸压缩包）、`mods`（读 jar 内元数据；禁用=改名 `.jar.disabled`）、`export`（导出实例）。
- **实例元数据**：`versions/<名>/glaze/install.json`，全部结构写 `schema: 1`（`instance.rs`、`mc/manifest.rs`、`modpack`）。读时兼容无清单的旧实例（按 libraries 猜加载器）。
- **资源页**双源：Modrinth 直连 v2 API；CurseForge 默认走内置托管代理 `https://cf.glazerain.icu:8443/v1`（服务器注入 Key、限流 60 请求/分钟/IP、缓存 5 分钟；`curseforge::use_builtin()`），设置页可切「个人 Key」直连官方 API（`curseforge::set_key`，存 config.json，不入二进制）。内置失败不自动切个人 Key。搜索有分页（`AppState.res_page`），换源/换筛选时重置页码；图标转 png 缓存。
- **登录**：`auth.rs` 微软设备码 OAuth → Xbox Live → XSTS → `login_with_xbox` → profile；本地数值只在 config.json。
- **下载层** `net.rs`：`Mirror` 地址映射 + 官方兜底、并发下载、`.part` 断点续传（`Range`）、`Progress` 进度/取消。取消用 `Progress.cancel`，长流程各阶段要 `ensure_not_cancelled()`。`net/v2.rs` 是 PCL 式调度器：连续区间长连接、按实测速度选主源、坏源单独禁用、有文件并发上限，BMCLAPI/GitHub 不给多连接。
- **本地化与搜索**：`localize.rs` 中文名表、分类翻译、中文搜索提示（Modrinth/CurseForge 搜索前先过它）；`mcmod.rs` 解析 MC百科页面。
- **错误报告与日志**：`crash.rs` 分析游戏崩溃日志；`error_report.rs` 导出诊断 zip（诊断信息、本次会话日志、`crash.log`、游戏日志），所有文本写 zip 前过 `logging::scrub` 脱敏。
- **整合包入口** `ui/pack.rs`：按钮导入 + 自挂 `WM_DROPFILES` 拖放目标（Slint winit 后端不转 `DropArea`）。

## 平台相关注意

- `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`：release 无控制台；调试版保留 `eprintln`。
- release 是 `panic = "abort"`；`boot::install_panic_hook` 会先把 backtrace 写进 `logs\crash.log`。排障先看这里。
- `boot::ensure_single_instance` 用命名互斥体；**新进程启动过快会直接退出**，截图/自动化前先杀旧进程。
- 自绘无边框窗口：最小化/最大化/关闭走 `ui/shell.rs`；尺寸记忆与关闭监听在 `window_state.rs`；任务栏图标、Win11 圆角由 `boot.rs` 轮询设置。

## 调试钩子（环境变量）

`main.rs` 里读 `GLAZE_*` 直接跳页/模拟操作，改 UI 时用它截图验证，不必手动点：
`GLAZE_ROOT`（指定根目录）、`GLAZE_PAGE`、`GLAZE_UI=account|edit|del|roots|rootedit|loader|ins|clean|prog|launching|april|dlf|res|export|ms|run|launch|syncskin|error`、`GLAZE_RES`/`GLAZE_RES_CAT`/`GLAZE_RES_SRC`/`GLAZE_RES_DL`/`GLAZE_RES_DLVER`/`GLAZE_RES_DETAIL`/`GLAZE_RES_LINK`（配 `GLAZE_NO_OPEN`）、`GLAZE_ACC`（指定账号序号）、`GLAZE_PROG`/`GLAZE_SPEED`（进度卡片文案）、`GLAZE_FILTER`（下载页筛选）、`GLAZE_VER`/`GLAZE_LOADER_KIND`（导出/加载器页）、`GLAZE_REPAIR`（无界面补缺失文件）、`GLAZE_SKIN_DUMP`/`GLAZE_SKIN_FILE`（皮肤预览落盘）、`GLAZE_DROP`/`GLAZE_DROP_LOG`（模拟拖入整合包）、`GLAZE_EXPORT_ID`/`GLAZE_EXPORT_OUT`、`GLAZE_YGG_API`/`GLAZE_YGG_UUID`、`GLAZE_DL_BENCH`。完整列表见 `grep -rhoE 'GLAZE_[A-Z_]+' slint-app/src | sort -u`。

## 运行时目录（均在 exe 同级，已 gitignore）

`config.json`（设置+账号令牌）、`cache/`、`logs/`、`skins/`、`.minecraft/`（实例在 `versions/`）。临时脚本与产物放仓库根 `Temp/`。

注意：`.gitignore` 忽略 `/dist/`、`Temp/`、运行时产物与本地规划文档；`docs/` 只提交 `application.md`；`CLAUDE.md` 与 `.github/` 均纳入版本库。
