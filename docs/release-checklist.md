# Glaze 发布验收清单

发布 Windows x64 版本前逐项检查。单元测试通过不能替代下方的干净环境实测。

## 构建与打包

- [x] 确认 `slint-app/Cargo.toml` 中的 `version` 与计划发布的版本一致。
- [x] 运行 `powershell -NoProfile -File scripts\check.ps1`。
- [x] 在 `slint-app` 目录运行 `cargo build --release`。
- [ ] 运行 `powershell -NoProfile -File scripts\package-release.ps1`。
- [ ] 确认 ZIP 只包含 `Glaze.exe`、`README.md`、`PRIVACY.md` 和 `LICENSE`。
- [ ] 确认 SHA-256 文件与 ZIP 匹配；发布时同时提供 ZIP、校验文件和发行说明。
- [ ] 明确说明 exe 是否经过代码签名；未签名时不得声称已签名。

## Windows 干净环境验收

- [x] 在干净的 Windows 10/11 x64 账户下测试，将程序解压到当前用户可写目录（不要放入
  `Program Files`）；确认首次启动能正常创建配置和数据目录。
- [x] 使用拥有 Java 版的微软账号登录；确认未拥有游戏的账号会被拒绝。
- [x] 在空游戏目录中安装、启动、修复并再次启动原版 Minecraft。
- [x] 在有代表性的支持版本上分别安装并启动 Fabric、Quilt、Forge 和 NeoForge。
- [x] 导入真实 `.mrpack` 整合包，以及使用有效个人 API Key 导出的 CurseForge 整合包。
- [x] 取消一次安装/导入，中断一次下载后继续下载，并确认修复后实例仍可正常使用。
- [x] 安装过程中尝试切换游戏目录；确认切换会被拦截，且文件不会写入其他目录。
- [ ] 确认 `logs\latest-command.txt` 中没有访问令牌或 session token。
- [x] 覆盖升级一个已有便携版安装；确认设置、账号、实例和存档仍然保留。

## 发布

- [ ] 检查发行说明、支持的 Windows 版本、已知限制和隐私政策。
- [ ] 发布 ZIP 和校验文件；不得在包内附带 Minecraft 文件、用户配置或本地测试数据。
