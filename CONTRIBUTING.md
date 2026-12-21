# 参与贡献 Glaze

感谢愿意为 Glaze 出力。提交 Issue 或 Pull Request 前，请先读一遍本文。

## 反馈问题与提建议

- 先搜索已有 [Issues](https://github.com/The-LiYu/Glaze/issues)，避免重复。
- 用仓库自带的模板：Bug 反馈、功能建议。
- **不要上传 `config.json`**，也不要粘贴账号令牌、密码、API Key、CurseForge Key 或其他个人信息。
  分享日志前先脱敏；`logs\latest-command.txt` 旧版本可能残留令牌，先检查再贴。
- 安全漏洞不要公开提 Issue，按 [SECURITY.md](SECURITY.md) 私下上报。

## 开发环境

- Windows 10/11，Rust stable 的 MSVC 工具链（`x86_64-pc-windows-msvc`）与 Windows SDK。
- 项目只要求常规 `cargo` 环境；本机把工具链集中在 `E:\Env` 只是作者的个人布局，不是贡献前提。

```powershell
cd slint-app
cargo build --release            # 产物 slint-app\target\release\glaze-slint.exe
cargo test <keyword>             # 运行单个测试
cargo clippy --all-targets --release -- -D warnings
```

复制产物到仓库根再运行（启动器按 exe 所在目录推导数据目录）：

```powershell
cd ..
Copy-Item slint-app\target\release\glaze-slint.exe .\Glaze.exe -Force
```

## 提交前回归

无 CI 回归，提交前本地运行：

```powershell
powershell -NoProfile -File scripts\check.ps1
powershell -NoProfile -File scripts\check.ps1 -Fmt   # 额外检查 rustfmt（全仓尚未统一格式）
```

- clippy 带 `-D warnings`，任何告警都算失败。
- 全仓**未**统一 rustfmt，不要顺手全仓格式化；只格式化自己改动的行。
- 本机环境与开发约定可参考 `CLAUDE.md`（不进版本库）。

## 代码约定

- 入口 `slint-app/src/main.rs` 只做启动与全局接线；每页一个 `bind(ui, state)`，在 `src/ui/` 下。
  新增页面四处一起改：`ui/pages/<x>.slint`、`app.slint`、`src/ui/mod.rs`、`src/ui/<x>.rs`（并在 `main.rs` 注册）。
- 页面文件只写 `use crate::prelude::*;`；新增公共模块在 `src/prelude.rs` 放行。
- 路径一律走 `src/paths.rs`，禁止写死绝对路径。
- 后台任务到界面统一通过 `report::Emitter` + `ui/common.rs::make_emitter` 发事件，新事件在 `make_emitter` 的 match 里加分支。
- 实例元数据结构带 `schema: 1`；读旧实例要兼容无清单的情况。
- 版本号唯一来源是 `slint-app/Cargo.toml` 的 `version`，不要写进提交信息；发版用 git tag。
- 新增功能或行为变化同步更新 `README.md`（中英文两节）与 `CHANGELOG.md`。

## Pull Request

1. 从 `main` 切出功能分支，改动聚焦，不夹带无关重构或格式化。
2. 提交信息用 Conventional Commits：`<type>(<scope>): <subject>`，例如 `fix(api): handle empty response`。
3. 跑通 `scripts\check.ps1`（涉及界面时附截图或说明验证方式）。
4. 提交 PR 时填写模板中的变更说明、关联 Issue 与验证方式。
5. 确认没有提交令牌、API Key、`config.json`、`logs/`、本机生成文件等敏感或临时内容。

## 许可

向本仓库提交贡献即表示你同意以 [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) 许可发布你的改动。请勿提交来自 Mojang/Microsoft
的美术资源、图标、游戏文件或任何受版权保护的第三方素材。
