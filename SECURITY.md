# 安全策略

## 支持范围

安全修复只针对最新发布的 Glaze 版本。请先用 [GitHub Releases](https://github.com/The-LiYu/Glaze/releases/latest)
的最新版确认问题仍然存在。

## 上报漏洞

**不要通过公开 Issue、讨论区或 Pull Request 报告安全漏洞。**

请通过 GitHub 私密漏洞报告提交：

- <https://github.com/The-LiYu/Glaze/security/advisories/new>


请在报告中尽量包含：

- 受影响的版本与 Windows 架构；
- 问题描述与影响（例如令牌泄露、任意文件写入、更新校验绕过）；
- 复现步骤或概念验证（PoC）；
- 你认为可行的修复建议（可选）。

## 请勿附带的信息

为定位问题可提供必要日志，但请先移除：

- `config.json` 及其中任何令牌、XUID、UUID、CurseForge API Key；
- 密码、认证服务器凭据、个人账号信息；
- 与本漏洞无关的本地文件路径或用户数据。

## 上报后流程

- 收到报告后会尽快确认并评估影响。
- 确认后会在修复版本发布时一并公开致谢（如你希望匿名请注明）。
- 修复前请勿公开漏洞细节或 PoC。
