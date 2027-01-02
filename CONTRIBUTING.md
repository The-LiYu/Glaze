# 参与贡献 Glaze

欢迎提交反馈、文档、中文资源词条、界面改进和代码补丁。无论是否熟悉 Rust，都可以从小任务开始。

## 从哪里开始

| 我想…… | 建议入口 |
| --- | --- |
| 交流使用心得、提问或讨论尚未成形的想法 | [Discussions](https://github.com/The-LiYu/Glaze/discussions) |
| 报告可复现的 Bug、提出具体功能建议或提交兼容性测试结果 | [Issue 模板](https://github.com/The-LiYu/Glaze/issues/new/choose) |
| 第一次提交贡献 | [Good First Issue](https://github.com/The-LiYu/Glaze/labels/good%20first%20issue) |
| 私下报告安全漏洞 | [SECURITY.md](SECURITY.md) |

先搜索已有 Issue 和 Discussion，避免重复；较大的功能建议先讨论设计与范围。领取新手任务前可在对应 Issue 下留言，避免多人重复实现。

**请勿上传 `config.json`、账号令牌、密码、个人 API Key 或私人存档。** 分享日志、截图或诊断报告前请检查并移除敏感信息。安全漏洞不要在公开 Issue、Discussion 或 PR 中披露。

## 开发环境

Windows 10/11、Rust stable MSVC 工具链（通常为 `x86_64-pc-windows-msvc`）以及包含 C++ 工具链的 Visual Studio Build Tools 和 Windows SDK。从仓库根目录运行：

```powershell
cargo build --manifest-path slint-app/Cargo.toml --locked --release
```

产物为 `slint-app\target\release\glaze-slint.exe`。推荐使用独立测试目录，避免在开发过程中影响真实账号、游戏实例与存档：

```powershell
$testDir = Join-Path $PWD "Temp\dev-smoke"
New-Item -ItemType Directory -Force -Path $testDir | Out-Null
Copy-Item slint-app\target\release\glaze-slint.exe (Join-Path $testDir "Glaze.exe") -Force
& (Join-Path $testDir "Glaze.exe")
```

## 提交前验证

```powershell
# 从仓库根目录运行相关测试
cargo test --manifest-path slint-app/Cargo.toml --locked --release <keyword>
# 完整本地回归
powershell -NoProfile -File scripts\check.ps1
```

- [Windows CI](.github/workflows/verify.yml) 会在 PR 中运行严格 Clippy、回归测试、Slint 回调验证与 Release 构建。
- 全仓尚未统一 rustfmt，只格式化自己修改的代码。不要引入与任务无关的格式化差异。
- 界面改动附实际运行截图或验证说明；下载、安装、文件操作相关改动使用独立实例验证，避免影响真实数据。
- 纯文档修改无需完整编译，但应检查链接、路径、命令与当前实现是否一致。无法验证的部分如实说明。

## 代码约定

- `slint-app/src/main.rs` 负责启动与全局接线；UI 业务回调在 `src/ui/`，界面在 `ui/`。
- 新页面需接入页面组件、`ui/app.slint`、`src/ui/mod.rs`、对应回调模块和初始化流程。页面可复用 `src/prelude.rs` 中的共享导入。
- 路径统一通过 `src/paths.rs` 处理，禁止硬编码作者电脑的路径。
- 后台任务通过 `report::Emitter` 和 `ui/common.rs::make_emitter` 向界面派发事件。
- 兼容旧版实例元数据，保护现有存档；不要为新增功能移除安全校验、覆盖保护、认证和完整性检查。
- 版本号统一由 `slint-app/Cargo.toml` 管理。功能或用户可见行为变化应同步更新相关文档与 CHANGELOG，普通贡献无需自行发版。

## Pull Request

1. Fork 本仓库，并从最新 `main` 创建独立主题分支。
2. 将改动限定在所领任务，遵循 Conventional Commits，例如 `docs: explain download proxy settings`。
3. 运行与改动相关的测试或验证；文档变化检查命令与链接。
4. 向上游 `main` 提交 PR，说明原因、变更、验证方式和关联 Issue；如有未验证的平台，明确标记。
5. 按维护者反馈调整，确保未提交密钥、账号数据、私人日志、游戏文件或生成产物。

## 许可

Glaze 自身代码使用 [MIT License](LICENSE)。提交贡献即表示你同意以 MIT 许可发布你有权提交的改动。请勿提交未经授权的第三方代码、素材、Minecraft 游戏文件或 Mojang/Microsoft 品牌资源。第三方依赖各有其许可。
