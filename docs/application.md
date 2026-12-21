# Java Edition Game Service API — application notes

Information for Mojang's *Java Edition Game Service API Review or Application Process*
(submitted on 2026-11-30 through <https://aka.ms/mce-reviewappid>; **approved 2026-12-01**, review
batch 11.30.2026 — the client ID is on the allow list). This file exists so reviewers can map the
form answers to the public source code.

## Application

| Field | Value |
| --- | --- |
| Application name | Glaze |
| Application (client) ID | `580685e9-eb8e-465a-bd4c-917ca73eb643` |
| Publisher | Individual developer ([@The-LiYu](https://github.com/The-LiYu), personal GitHub account) |
| Account type of the app registration | Personal Microsoft accounts only ("consumers" authority) |
| Client type | Public client, device code flow, no client secret, no redirect URI |
| Platform | Windows 10/11 x64 desktop (Rust + Slint, native UI; no WebView2) |
| Distribution | Source code public on GitHub. No binary releases published, no paid distribution, no bundling of game files. |
| Commercial | No — non-commercial personal project |
| Source | <https://github.com/The-LiYu/Glaze> |
| Contact | GitHub Issues — <https://github.com/The-LiYu/Glaze/issues> |
| License | MIT + NO CLAUDE License (MITNC-1.0) (code only; no rights to Minecraft assets or trademarks) |

## Purpose

Glaze is a launcher for Minecraft: Java Edition. It lets a player sign in with **their own**
Microsoft account and install and start a version of Java Edition **they already own**. It replaces
the launcher UI and the download/launch plumbing; it does not provide the game.

Concretely, a user can:

1. browse Mojang's version manifest and install a vanilla version (files fetched from Mojang's
   official metadata/CDN, SHA1-verified);
2. sign in with a Microsoft account and get a Minecraft session for launching;
3. start the game with their preferred memory, JVM arguments, resolution and per-version isolation.

The client also offers optional local/offline and Yggdrasil-compatible profiles. These do not call
Minecraft Services or create a Microsoft session; Yggdrasil credentials are sent to the server
selected by the user.

## Authentication / API usage

```
Microsoft OAuth 2.0 device code  (login.microsoftonline.com/consumers, scope "XboxLive.signin offline_access")
  → POST user.auth.xboxlive.com/user/authenticate          (RPS ticket)
  → POST xsts.auth.xboxlive.com/xsts/authorize             (relying party rp://api.minecraftservices.com/)
  → POST api.minecraftservices.com/authentication/login_with_xbox
  → GET  api.minecraftservices.com/minecraft/profile
```

Endpoints used and why:

| Endpoint | Why |
| --- | --- |
| `login.microsoftonline.com/consumers/oauth2/v2.0/devicecode`, `/token` | Sign the user in without handling a password or a client secret |
| `user.auth.xboxlive.com/user/authenticate` | Exchange the Microsoft token for an Xbox Live user token |
| `xsts.auth.xboxlive.com/xsts/authorize` | Authorize for relying party `rp://api.minecraftservices.com/` |
| `api.minecraftservices.com/authentication/login_with_xbox` | Obtain a Minecraft access token tied to the user's own account |
| `api.minecraftservices.com/minecraft/profile` | Read the player's own name/UUID and confirm game ownership (404 = no entitlement → launcher stops) |
| `api.minecraftservices.com/minecraft/profile/skins` | Upload a skin selected by the signed-in player |

No other Minecraft Services endpoint is called. There is no server-side component: every request
is made directly from the user's machine with the user's own token.

## Ownership and anti-abuse safeguards

- A Minecraft session is only created through `login_with_xbox` with the user's own XSTS token;
  there is no shared client ID, no token sharing service, and no account pool.
- If `minecraft/profile` returns 404 (account does not own Java Edition), Microsoft login fails and
  no launch is attempted — see `fetch_profile` in `slint-app/src/auth.rs`.
- Glaze ships no game binaries, no assets, no Mojang libraries. Everything is downloaded from
  Mojang's own manifests at install time and verified with SHA1.
- The optional "offline" profile is a local-only username for starting an already-installed
  version. It performs no authentication, receives no session token, and cannot join online
  servers; it is not a piracy path and does not contact Minecraft Services.
- Microsoft account credentials and Minecraft tokens are sent only to the Microsoft / Xbox Live /
  Mojang endpoints listed above. Optional Yggdrasil credentials are sent to the server selected by
  the user; optional CurseForge API keys are sent directly to CurseForge.

## Branding and EULA compliance

- Glaze does not present itself as an official product: the name is distinct, the repository states
  clearly that it is unofficial and unaffiliated, and no Mojang or Microsoft logo, icon, wordmark or
  artwork is used in the UI or the repository.
- No Mojang content is redistributed; only the user's own installation, assembled from official
  metadata, exists on disk.
- The README states that the launcher must not be used to access the game without a purchased
  account.

## Data handling

- Tokens, UUID, XUID and settings are stored locally in `config.json` next to the executable.
- No telemetry, analytics, ads, or crash reporting; no developer-operated server.
- Full detail: [PRIVACY.md](../PRIVACY.md).

## What reviewers can verify quickly

- `slint-app/src/auth.rs` — the whole Microsoft sign-in chain, including the built-in client ID and the
  ownership check (`fetch_profile`).
- `slint-app/src/net.rs`, `slint-app/src/mc/install.rs` — downloads come from Mojang's manifest with
  SHA1 verification; mirrors only change the host, not the content.
- `README.md`, `PRIVACY.md`, `LICENSE` — scope, data handling, licensing.
- Repository history — small, personal project; no binary blobs of game content.

## Submission checklist

1. Open <https://aka.ms/mce-reviewappid>.
2. Provide the application name, the client ID above, the repository URL and this document as the
   project description.
3. Describe the purpose as in "Purpose" above: a launcher for users' own purchased Java Edition
   accounts, no game distribution, no piracy.
4. Expect the `403 Invalid app registration` response from `login_with_xbox` until the client ID is
   added to the allow-list; Microsoft sign-in, Xbox Live and XSTS succeed before that point.

---

# 中文备注

`docs/application.md` 是提交给 Mojang 审核的项目说明稿，正文用英文写，方便审核方对照代码。

- **发布页 / 下载地址**：目前没有，只发布源码，仓库也没有 Release。如果审核方要求提供下载入口，
  可以临时打一个 Release 上传 `Glaze.exe`，或者直接回复"源码构建"。

已按上表内容于 2026-11-30 通过 <https://aka.ms/mce-reviewappid> 提交，**2026-12-01 收到
「AppID Review Complete (11.30.2026)」通知：申请符合要求，已加入 API 白名单，本批无驳回**。
Mojang 的 AppID 团队只负责加白名单，不提供 API 调试支持。

后续注意：白名单只覆盖这一个 client ID，换 ID 或新建 Entra 应用需要重新申请；也不要再重复投递。
