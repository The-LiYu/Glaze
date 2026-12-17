//! 微软登录链路与离线账号：Xbox Live → XSTS → Minecraft Services。
// 官方接口的响应模型按文档保留完整字段，暂时没全部用上
#![allow(dead_code)]

use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::net;

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 内置 Azure 公共客户端 ID（仅个人 Microsoft 账户）。
/// 如果想换，可在 config.json 里写 "ms_client_id": "..."，非空时优先用它。
pub const DEFAULT_CLIENT_ID: &str = "580685e9-eb8e-465a-bd4c-917ca73eb643";

pub fn resolve_client_id(configured: &str) -> String {
    let v = configured.trim();
    if v.is_empty() {
        DEFAULT_CLIENT_ID.to_string()
    } else {
        v.to_string()
    }
}

pub fn offline_uuid(name: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("OfflinePlayer:{name}").as_bytes());
    let d = hasher.finalize();
    let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
    pub message: String,
}

#[derive(Deserialize, Clone, Debug)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct MsProfile {
    pub name: String,
    pub uuid: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
    pub xuid: String,
    /// 当前皮肤图地址（登录/刷新时顺手记下，给账号头像用）
    pub skin_url: String,
}

fn auth_err(resp: &TokenResponse) -> String {
    let desc = resp.error_description.replace('\n', " ");
    match resp.error.as_str() {
        "authorization_pending" => "等待用户在浏览器中完成登录…".into(),
        "slow_down" => "轮询过快，稍后重试".into(),
        "expired_token" => "设备码已过期，请重新登录".into(),
        "authorization_declined" => "用户拒绝了授权".into(),
        "invalid_client" => "client_id 无效：请检查 Azure 应用注册里的应用程序(客户端) ID".into(),
        _ => format!("登录失败：{} {}", resp.error, desc),
    }
}

pub async fn start_device_code(client_id: &str) -> Result<DeviceCode, String> {
    if client_id.trim().is_empty() {
        return Err("还没有配置微软 client_id，请先到「设置 → 正版登录」填写".into());
    }
    let resp = net::client()
        .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode")
        .form(&[
            ("client_id", client_id.trim()),
            ("scope", "XboxLive.signin offline_access"),
        ])
        .send()
        .await
        .map_err(|e| format!("请求设备码失败：{e}"))?;
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|_| format!("设备码响应异常：{text}"))?;
    if v.get("error").is_some() {
        let d = v
            .get("error_description")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let e = v.get("error").and_then(|x| x.as_str()).unwrap_or("");
        return Err(format!("请求设备码失败：{e} {d}"));
    }
    Ok(DeviceCode {
        device_code: v["device_code"].as_str().unwrap_or_default().to_string(),
        user_code: v["user_code"].as_str().unwrap_or_default().to_string(),
        verification_uri: v["verification_uri"]
            .as_str()
            .unwrap_or("https://microsoft.com/link")
            .to_string(),
        expires_in: v["expires_in"].as_u64().unwrap_or(900),
        interval: v["interval"].as_u64().unwrap_or(5),
        message: v["message"].as_str().unwrap_or_default().to_string(),
    })
}

pub async fn poll_device_token(
    client_id: &str,
    device_code: &str,
    interval: u64,
    expires_in: u64,
) -> Result<(String, String, u64), String> {
    let deadline = now_secs() + expires_in;
    let mut wait = interval.max(2);
    loop {
        if now_secs() > deadline {
            return Err("设备码已过期，请重新登录".into());
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let resp = net::client()
            .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/token")
            .form(&[
                ("client_id", client_id.trim()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", device_code),
            ])
            .send()
            .await
            .map_err(|e| format!("轮询登录状态失败：{e}"))?;
        let text = resp.text().await.map_err(|e| e.to_string())?;
        let t: TokenResponse = serde_json::from_str(&text).unwrap_or(TokenResponse {
            access_token: String::new(),
            refresh_token: String::new(),
            expires_in: 0,
            error: "parse".into(),
            error_description: text.clone(),
        });
        if !t.access_token.is_empty() {
            return Ok((t.access_token, t.refresh_token, t.expires_in));
        }
        match t.error.as_str() {
            "authorization_pending" => continue,
            "slow_down" => {
                wait += 5;
                continue;
            }
            _ => return Err(auth_err(&t)),
        }
    }
}

pub async fn refresh_ms(
    client_id: &str,
    refresh_token: &str,
) -> Result<(String, String, u64), String> {
    let resp = net::client()
        .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/token")
        .form(&[
            ("client_id", client_id.trim()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("scope", "XboxLive.signin offline_access"),
        ])
        .send()
        .await
        .map_err(|e| format!("刷新令牌失败：{e}"))?;
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let t: TokenResponse =
        serde_json::from_str(&text).map_err(|_| format!("刷新响应异常：{text}"))?;
    if t.access_token.is_empty() {
        return Err(format!("刷新令牌失败：{} {}", t.error, t.error_description));
    }
    Ok((t.access_token, t.refresh_token, t.expires_in))
}

async fn xbox_authenticate(ms_token: &str) -> Result<String, String> {
    let body = serde_json::json!({
        "Properties": {
            "AuthMethod": "RPS",
            "SiteName": "user.auth.xboxlive.com",
            "RpsTicket": format!("d={ms_token}")
        },
        "RelyingParty": "http://auth.xboxlive.com",
        "TokenType": "JWT"
    });
    let resp = net::client()
        .post("https://user.auth.xboxlive.com/user/authenticate")
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Xbox Live 认证失败：{e}"))?;
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Xbox 响应异常：{e}"))?;
    v.get("Token")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Xbox 认证失败：{v}"))
}

async fn xsts_authorize(xbl_token: &str) -> Result<(String, String), String> {
    let body = serde_json::json!({
        "Properties": {
            "SandboxId": "RETAIL",
            "UserTokens": [xbl_token]
        },
        "RelyingParty": "rp://api.minecraftservices.com/",
        "TokenType": "JWT"
    });
    let resp = net::client()
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("XSTS 授权失败：{e}"))?;
    let status = resp.status();
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("XSTS 响应异常：{e}"))?;
    if !status.is_success() {
        let code = v.get("XErr").and_then(|c| c.as_u64()).unwrap_or(0);
        let hint = match code {
            2148916233 => "这个微软账号还没有 Xbox 账户，请先访问 xbox.com 创建档案后重试",
            2148916235 => "账号所在地区不支持 Xbox Live",
            2148916238 => "未成年账号需要家长在 Microsoft 家庭组中同意",
            _ => "Xbox 授权被拒绝",
        };
        return Err(format!("{hint}（XErr={code}）"));
    }
    let token = v
        .get("Token")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();
    let uhs = v
        .get("DisplayClaims")
        .and_then(|d| d.get("xui"))
        .and_then(|x| x.as_array())
        .and_then(|a| a.first())
        .and_then(|f| f.get("uhs"))
        .and_then(|u| u.as_str())
        .unwrap_or_default()
        .to_string();
    if token.is_empty() || uhs.is_empty() {
        return Err("XSTS 响应缺少 Token/uhs".into());
    }
    Ok((token, uhs))
}

async fn minecraft_login(xsts: &str, uhs: &str) -> Result<(String, u64), String> {
    let body = serde_json::json!({ "identityToken": format!("XBL3.0 x={uhs};{xsts}") });
    let resp = net::client()
        .post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Minecraft 登录失败：{e}"))?;
    let status = resp.status();
    let v: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Minecraft 响应异常：{e}"))?;
    if !status.is_success() {
        return Err(format!("Minecraft 登录失败：{v}"));
    }
    let token = v
        .get("access_token")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();
    if token.is_empty() {
        return Err("Minecraft 登录没有返回 access_token".into());
    }
    Ok((
        token,
        v.get("expires_in")
            .and_then(|e| e.as_u64())
            .unwrap_or(86400),
    ))
}

#[derive(Deserialize, Clone, Debug)]
pub struct McProfileInfo {
    pub id: String,
    pub name: String,
    /// profile 接口自带皮肤与披风，不用另开接口
    #[serde(default)]
    pub skins: Vec<SkinEntry>,
    #[serde(default)]
    pub capes: Vec<CapeEntry>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct SkinEntry {
    #[serde(default)]
    pub id: String,
    /// ACTIVE 表示当前在用
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub url: String,
    /// CLASSIC / SLIM
    #[serde(default)]
    pub variant: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct CapeEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub alias: String,
}

pub async fn fetch_profile(mc_token: &str) -> Result<McProfileInfo, String> {
    let resp = net::client()
        .get("https://api.minecraftservices.com/minecraft/profile")
        .bearer_auth(mc_token)
        .send()
        .await
        .map_err(|e| format!("获取档案失败：{e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("这个账号没有购买 Minecraft Java 版".into());
    }
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("登录已过期，请重新登录微软账号".into());
    }
    resp.json::<McProfileInfo>()
        .await
        .map_err(|e| format!("档案解析失败：{e}"))
}

/// 判断皮肤模型并校验尺寸（Mojang 只收 64×64，老皮肤 64×32 也按经典模型算）
///
/// 具体像素判定在 `crate::skin`，那边皮肤页拼预览也用同一份逻辑，避免两处判得不一样。
pub fn skin_variant(png: &[u8]) -> Result<&'static str, String> {
    let skin = crate::skin::Skin::decode(png)?;
    if !skin.is_valid_size() {
        return Err(format!(
            "皮肤必须是 64×64 的 PNG（当前 {}×{}）",
            skin.width, skin.height
        ));
    }
    Ok(skin.variant())
}

/// 上传皮肤：POST /minecraft/profile/skins，multipart（variant + file）
///
/// 注意：文档里写的 PUT 现在会返回 405，实际只吃 POST 的 multipart。
/// reqwest 没开 multipart feature，就手搓一个两段 body，够用且少一个依赖。
pub async fn upload_skin(mc_token: &str, png: Vec<u8>, variant: &str) -> Result<(), String> {
    const BOUNDARY: &str = "----GlazeSkin7MA4YWxkTrZu0gW";
    let variant = if variant.eq_ignore_ascii_case("slim") {
        "slim"
    } else {
        "classic"
    };
    let mut body: Vec<u8> = Vec::with_capacity(png.len() + 512);
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"variant\"\r\n\r\n{variant}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"skin.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&png);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

    let resp = net::client()
        .post("https://api.minecraftservices.com/minecraft/profile/skins")
        .bearer_auth(mc_token)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|e| format!("上传皮肤失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err("登录已过期，请重新登录微软账号".into());
    }
    // 400 时体里通常是 {"errorMessage":"..."}，例如图片尺寸不对
    let msg = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("errorMessage")
                .and_then(|m| m.as_str())
                .map(str::to_string)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    Err(format!("上传皮肤失败：{msg}"))
}

/// 令牌离过期不足这个秒数就提前刷新，避免启动时刚好失效
pub const REFRESH_MARGIN_SECS: u64 = 300;

/// 微软账号的 Minecraft 访问令牌是否已过期或即将过期（离线/外置账号不走刷新）
pub fn needs_refresh(account: &crate::settings::Account, now: u64) -> bool {
    account.kind == "microsoft"
        && (account.access_token.is_empty()
            || account.expires_at <= now.saturating_add(REFRESH_MARGIN_SECS))
}

/// 把登录返回的档案与令牌写回账号；空字段不覆盖已有值
pub fn apply_ms_profile(account: &mut crate::settings::Account, profile: MsProfile) {
    if !profile.name.is_empty() {
        account.name = profile.name;
    }
    if !profile.uuid.is_empty() {
        account.uuid = profile.uuid;
    }
    if !profile.access_token.is_empty() {
        account.access_token = profile.access_token;
    }
    if !profile.refresh_token.is_empty() {
        account.refresh_token = profile.refresh_token;
    }
    if profile.expires_at > 0 {
        account.expires_at = profile.expires_at;
    }
    if !profile.xuid.is_empty() {
        account.xuid = profile.xuid;
    }
    if !profile.skin_url.is_empty() {
        account.skin_url = profile.skin_url;
    }
}

/// 用 refresh_token 走完整链路换一套新的微软/Minecraft 令牌；成功后直接改 account
pub async fn refresh_account(
    account: &mut crate::settings::Account,
    client_id: &str,
) -> Result<(), String> {
    let keep_refresh = account.refresh_token.clone();
    if keep_refresh.is_empty() {
        return Err("登录已过期且缺少刷新令牌，请重新登录".into());
    }
    let (ms_access, ms_refresh, expires_in) = refresh_ms(client_id, &keep_refresh).await?;
    // 微软偶尔不回新的 refresh_token，沿用旧的
    let ms_refresh = if ms_refresh.is_empty() { keep_refresh } else { ms_refresh };
    let profile = login_with_ms(&ms_access, &ms_refresh, expires_in).await?;
    apply_ms_profile(account, profile);
    Ok(())
}

/// 完整登录链路：微软 token -> Xbox -> XSTS -> Minecraft
pub async fn login_with_ms(
    ms_access: &str,
    ms_refresh: &str,
    _expires_in: u64,
) -> Result<MsProfile, String> {
    let xbl = xbox_authenticate(ms_access).await?;
    let (xsts, uhs) = xsts_authorize(&xbl).await?;
    let (mc_token, mc_expires) = minecraft_login(&xsts, &uhs).await?;
    let profile = fetch_profile(&mc_token).await?;
    let skin_url = active_skin_url(&profile);
    Ok(MsProfile {
        name: profile.name,
        uuid: profile.id,
        access_token: mc_token,
        refresh_token: ms_refresh.to_string(),
        expires_at: now_secs() + if mc_expires == 0 { 3600 } else { mc_expires },
        xuid: uhs,
        skin_url,
    })
}

/// 取当前皮肤的模型（CLASSIC / SLIM），Mojang 才是权威
pub fn active_skin_variant(profile: &McProfileInfo) -> String {
    profile
        .skins
        .iter()
        .find(|s| s.state.eq_ignore_ascii_case("active"))
        .or_else(|| profile.skins.first())
        .map(|s| s.variant.clone())
        .unwrap_or_default()
}

/// 取当前皮肤图地址，统一成 https（WebView 里加载 http 图会被拦）
pub fn active_skin_url(profile: &McProfileInfo) -> String {
    profile
        .skins
        .iter()
        .find(|s| s.state.eq_ignore_ascii_case("active"))
        .or_else(|| profile.skins.first())
        .map(|s| s.url.replace("http://", "https://"))
        .unwrap_or_default()
}

// ---------- 外置登录（authlib-injector / Yggdrasil） ----------

/// 认证服务器地址归一化：补协议、去尾斜杠、剥掉误填的 /authserver 或 /authlib-injector
///
/// 用户往往直接粘皮肤站首页（`skin.example.com`）或整条认证地址，
/// 这里统一收成「API 根地址」，后面拼 `/authserver/...` 才不会变成双份路径。
pub fn normalize_api_root(raw: &str) -> String {
    let mut s = raw.trim().trim_end_matches('/').to_string();
    if s.is_empty() {
        return s;
    }
    if !s.starts_with("http://") && !s.starts_with("https://") {
        s.insert_str(0, "https://");
    }
    for suffix in ["/authserver", "/sessionserver", "/api/profiles/minecraft", "/authlib-injector"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim_end_matches('/').to_string();
        }
    }
    s
}

#[derive(Clone, Debug)]
pub struct YggProfile {
    pub name: String,
    pub uuid: String,
    pub access_token: String,
    /// 归一化后的 API 根地址，存进账号里，启动时喂给 injector
    pub api_root: String,
}

/// 外置登录：POST {api}/authserver/authenticate（Yggdrasil 标准）
pub async fn login_yggdrasil(
    api_root: &str,
    username: &str,
    password: &str,
) -> Result<YggProfile, String> {
    let api = normalize_api_root(api_root);
    if api.is_empty() {
        return Err("先填认证服务器地址，例如 https://skin.example.com/api/yggdrasil".into());
    }
    if username.trim().is_empty() || password.is_empty() {
        return Err("邮箱/用户名和密码都要填".into());
    }
    let url = format!("{api}/authserver/authenticate");
    let body = serde_json::json!({
        "agent": { "name": "Minecraft", "version": 1 },
        "username": username.trim(),
        "password": password,
        "requestUser": false,
    });
    let resp = net::client()
        .post(&url)
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("连不上认证服务器 {api}：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        let msg = v
            .get("errorMessage")
            .or_else(|| v.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        let err = v.get("error").and_then(|m| m.as_str()).unwrap_or("");
        // 皮肤站对「密码错」常常回 403 + ForbiddenOperationException，不能只看状态码
        let hint = match err {
            "ForbiddenOperationException" => "用户名或密码不对",
            "IllegalArgumentException" => "账号或密码格式不对",
            _ => match status.as_u16() {
                401 => "用户名或密码不对",
                403 => "服务器拒绝登录",
                _ => "认证失败",
            },
        };
        return Err(if msg.is_empty() {
            format!("{hint}（HTTP {}）", status.as_u16())
        } else {
            format!("{hint}：{msg}")
        });
    }
    let token = v.get("accessToken").and_then(|t| t.as_str()).unwrap_or_default().to_string();
    if token.is_empty() {
        return Err(format!("认证服务器没有返回 accessToken：{text}"));
    }
    let profile = v.get("selectedProfile").cloned().unwrap_or(serde_json::Value::Null);
    let name = profile.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
    let uuid = profile.get("id").and_then(|i| i.as_str()).unwrap_or_default().to_string();
    if name.is_empty() || uuid.is_empty() {
        return Err("这个账号在服务器上还没有角色，请先去皮肤站创建角色后再登录".into());
    }
    Ok(YggProfile { name, uuid, access_token: token, api_root: api })
}

/// 外置账号在皮肤站上的皮肤信息
pub struct YggSkin {
    /// 皮肤图地址（可能为空：该角色还没设皮肤）
    pub skin_url: String,
    /// 披风地址，暂时只记录不展示
    pub cape_url: String,
    /// true = Slim（Alex），false = Classic（Steve）
    pub slim: bool,
}

/// 从 Yggdrasil 会话服拉角色皮肤：GET {api}/sessionserver/session/minecraft/profile/{uuid}
///
/// 返回的 `properties[].name == "textures"` 是一条 base64 的 JSON，
/// 里面才有 SKIN/CAPE 的真实地址与模型（标准 Yggdrasil 协议，皮肤站都实现了）。
pub async fn fetch_ygg_skin(api_root: &str, uuid: &str) -> Result<YggSkin, String> {
    let api = normalize_api_root(api_root);
    if api.is_empty() {
        return Err("没有记录认证服务器地址".into());
    }
    let id = uuid.replace('-', "");
    if id.is_empty() {
        return Err("账号没有 uuid".into());
    }
    let url = format!("{api}/sessionserver/session/minecraft/profile/{id}");
    let v: serde_json::Value = net::client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("连不上会话服：{e}"))?
        .json()
        .await
        .map_err(|e| format!("会话服返回不是 JSON：{e}"))?;
    let encoded = v
        .get("properties")
        .and_then(|p| p.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|p| {
                let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("");
                if name == "textures" {
                    p.get("value").and_then(|s| s.as_str()).map(str::to_string)
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| "这个角色在服务器上没有皮肤记录".to_string())?;
    let (skin_url, cape_url, slim) = parse_ygg_textures(&encoded)?;
    Ok(YggSkin { skin_url, cape_url, slim })
}

/// 解开 textures 那条 base64 JSON，拿 (皮肤地址, 披风地址, 是否 Slim)
fn parse_ygg_textures(encoded: &str) -> Result<(String, String, bool), String> {
    use base64::Engine;
    let plain = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|e| format!("皮肤数据解不开：{e}"))?;
    let t: serde_json::Value =
        serde_json::from_slice(&plain).map_err(|e| format!("皮肤数据格式不对：{e}"))?;
    let tex = t.get("textures").cloned().unwrap_or(serde_json::Value::Null);
    let skin_url = tex
        .get("SKIN")
        .and_then(|s| s.get("url"))
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .replace("http://", "https://");
    let cape_url = tex
        .get("CAPE")
        .and_then(|s| s.get("url"))
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .replace("http://", "https://");
    let slim = tex
        .get("SKIN")
        .and_then(|s| s.get("metadata"))
        .and_then(|m| m.get("model"))
        .and_then(|m| m.as_str())
        .map(|m| m.eq_ignore_ascii_case("slim"))
        .unwrap_or(false);
    Ok((skin_url, cape_url, slim))
}

/// 下载一张皮肤 PNG（皮肤站给的地址常常是 http，统一换 https）
pub async fn download_png(url: &str) -> Result<Vec<u8>, String> {
    let url = url.replace("http://", "https://");
    let bytes = net::client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("下载皮肤失败：{e}"))?
        .bytes()
        .await
        .map_err(|e| format!("下载皮肤中断：{e}"))?;
    if bytes.len() < 8 || &bytes[1..4] != b"PNG" {
        return Err("下载到的不是 PNG".into());
    }
    Ok(bytes.to_vec())
}

/// 生成 authlib-injector 的启动参数（-javaagent:jar=api_root）；地址空就报错
pub fn authlib_jvm_arg(api_root: &str, jar: &std::path::Path) -> Result<String, String> {
    let api = normalize_api_root(api_root);
    if api.is_empty() {
        return Err("这个外置账号没记录认证服务器地址，请重新登录一次".into());
    }
    Ok(format!("-javaagent:{}={api}", jar.to_string_lossy()))
}

/// authlib-injector 的 jar 位置（放缓存目录，多个账号/版本共用一份）
pub fn injector_path() -> std::path::PathBuf {
    crate::paths::cache_dir().join("authlib-injector.jar")
}

/// injector 的版本索引：官方站点优先，国内不通时退 BMCLAPI 镜像。
/// 索引里直接给 download_url 与 sha256，比逐个试 GitHub release 页面稳。
const INJECTOR_INDEXES: [&str; 2] = [
    "https://authlib-injector.yushi.moe/artifact/latest.json",
    "https://bmclapi2.bangbang93.com/mirrors/authlib-injector/artifact/latest.json",
];

/// 从一条索引里取 (jar 下载地址, sha256)
async fn injector_from_index(
    index_url: &str,
) -> Result<(String, String), String> {
    let v: serde_json::Value = net::client()
        .get(index_url)
        .send()
        .await
        .map_err(|e| format!("{index_url} 打不开：{e}"))?
        .json()
        .await
        .map_err(|e| format!("{index_url} 返回不是 JSON：{e}"))?;
    let url = v
        .get("download_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("{index_url} 里没有 download_url"))?
        .to_string();
    let sha = v
        .get("checksums")
        .and_then(|c| c.get("sha256"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    Ok((url, sha))
}

/// 确保 authlib-injector 存在：已有一份够大就直接用，否则下载并校验 sha256
pub async fn ensure_injector(prog: &net::Progress) -> Result<std::path::PathBuf, String> {
    let path = injector_path();
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 100 * 1024 {
            return Ok(path);
        }
    }
    prog.set_label("下载 authlib-injector");
    let mut last_err = String::from("没有可用的下载源");
    for index in INJECTOR_INDEXES {
        let (url, sha) = match injector_from_index(index).await {
            Ok(v) => v,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        let bytes = match async {
            net::client()
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("下载失败 {url}：{e}"))?
                .bytes()
                .await
                .map_err(|e| format!("下载中断 {url}：{e}"))
        }
        .await
        {
            Ok(b) => b,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        if bytes.len() < 100 * 1024 {
            last_err = format!("下到的文件不完整（{} 字节）", bytes.len());
            continue;
        }
        if !sha.is_empty() && sha256_hex(&bytes) != sha.to_lowercase() {
            last_err = "下载内容校验不通过（sha256 不匹配）".to_string();
            continue;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, &bytes).map_err(|e| format!("保存 authlib-injector 失败：{e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("保存 authlib-injector 失败：{e}"))?;
        return Ok(path);
    }
    Err(format!("authlib-injector 没下成：{last_err}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::normalize_api_root;

    fn ms_account(offset_secs: i64) -> crate::settings::Account {
        let now = 1_700_000_000i64;
        let mut a = crate::settings::Account::offline("Alex");
        a.kind = "microsoft".into();
        a.access_token = "mc".into();
        a.refresh_token = "ms".into();
        a.expires_at = (now + offset_secs).max(0) as u64;
        a
    }

    /// 只有微软账号、且令牌为空或进入提前刷新窗口时才刷新
    #[test]
    fn needs_refresh_only_for_microsoft_accounts_near_expiry() {
        let now = 1_700_000_000u64;
        assert!(!super::needs_refresh(&ms_account(3600), now));
        assert!(super::needs_refresh(&ms_account(super::REFRESH_MARGIN_SECS as i64), now));
        assert!(super::needs_refresh(&ms_account(60), now));
        assert!(super::needs_refresh(&ms_account(-10), now));

        let mut empty = ms_account(3600);
        empty.access_token.clear();
        assert!(super::needs_refresh(&empty, now));

        let offline = crate::settings::Account::offline("Steve");
        assert!(!super::needs_refresh(&offline, now));
        let mut ygg = offline.clone();
        ygg.kind = "authlib".into();
        ygg.expires_at = 0;
        assert!(!super::needs_refresh(&ygg, now));
    }

    /// 刷新结果写回账号：空 refresh_token / skin_url 不能把已有值覆盖成空
    #[test]
    fn apply_ms_profile_updates_tokens_and_keeps_old_refresh_when_empty() {
        let mut a = ms_account(3600);
        a.access_token = "old".into();
        a.refresh_token = "old-refresh".into();
        a.skin_url = "https://skins.example.com/old.png".into();
        let p = super::MsProfile {
            name: "NewName".into(),
            uuid: "new-uuid".into(),
            access_token: "new".into(),
            refresh_token: String::new(),
            expires_at: 42,
            xuid: "123".into(),
            skin_url: String::new(),
        };
        super::apply_ms_profile(&mut a, p);
        assert_eq!(a.name, "NewName");
        assert_eq!(a.uuid, "new-uuid");
        assert_eq!(a.access_token, "new");
        assert_eq!(a.refresh_token, "old-refresh");
        assert_eq!(a.expires_at, 42);
        assert_eq!(a.xuid, "123");
        assert_eq!(a.skin_url, "https://skins.example.com/old.png");
        assert_eq!(a.kind, "microsoft");
    }

    #[tokio::test]
    async fn refresh_account_without_refresh_token_fails_before_network() {
        let mut a = ms_account(-100);
        a.refresh_token.clear();
        let err = super::refresh_account(&mut a, "client").await.unwrap_err();
        assert!(err.contains("缺少刷新令牌"), "{err}");
        assert_eq!(a.access_token, "mc");
    }

    #[test]
    fn api_root_strips_suffix_and_adds_scheme() {
        assert_eq!(
            normalize_api_root("skin.example.com/api/yggdrasil/"),
            "https://skin.example.com/api/yggdrasil"
        );
        assert_eq!(
            normalize_api_root("https://a.b/api/yggdrasil/authserver"),
            "https://a.b/api/yggdrasil"
        );
        assert_eq!(
            normalize_api_root("  https://littleskin.cn/api/yggdrasil  "),
            "https://littleskin.cn/api/yggdrasil"
        );
        assert_eq!(normalize_api_root(""), "");
    }

    /// -javaagent 参数格式：地址要归一化，空地址直接报错
    #[test]
    fn authlib_jvm_arg_normalizes_and_rejects_empty() {
        let jar = std::path::Path::new(r"C:\Glaze\cache\authlib-injector.jar");
        assert_eq!(
            super::authlib_jvm_arg("littleskin.cn/api/yggdrasil/authserver", jar).unwrap(),
            r"-javaagent:C:\Glaze\cache\authlib-injector.jar=https://littleskin.cn/api/yggdrasil"
        );
        assert!(super::authlib_jvm_arg("  ", jar).is_err());
    }

    /// textures 那条 base64 要能解出皮肤地址 / 披风 / Slim 标记，http 要升成 https
    #[test]
    fn textures_property_decodes_skin_and_model() {
        use base64::Engine;
        let inner = r#"{"textures":{"SKIN":{"url":"http://skins.example.com/a.png","metadata":{"model":"slim"}},"CAPE":{"url":"http://skins.example.com/c.png"}}}"#;
        let enc = base64::engine::general_purpose::STANDARD.encode(inner);
        let (skin, cape, slim) = super::parse_ygg_textures(&enc).unwrap();
        assert_eq!(skin, "https://skins.example.com/a.png");
        assert_eq!(cape, "https://skins.example.com/c.png");
        assert!(slim);

        // 没有 SKIN 的老账号：给空地址，别报错
        let empty = base64::engine::general_purpose::STANDARD.encode(r#"{"textures":{}}"#);
        let (skin, cape, slim) = super::parse_ygg_textures(&empty).unwrap();
        assert!(skin.is_empty() && cape.is_empty() && !slim);

        assert!(super::parse_ygg_textures("not-base64!!").is_err());
    }

    /// 真机联网：LittleSkin 对错密码回 403 + ForbiddenOperationException，
    /// 必须映射成「用户名或密码不对」，不能按状态码说成「被禁止登录」
    #[tokio::test]
    #[ignore]
    async fn littleskin_wrong_password_maps_to_credential_error() {
        let e = super::login_yggdrasil(
            "https://littleskin.cn/api/yggdrasil",
            "glaze_probe_nobody",
            "wrongpass",
        )
        .await
        .unwrap_err();
        assert!(e.contains("用户名或密码不对"), "{e}");
    }

    /// 真机联网：对真实外置角色拉皮肤并下载 PNG（uuid 走 GLAZE_YGG_UUID，避免把账号信息写进仓库）
    #[tokio::test]
    #[ignore]
    async fn fetches_skin_for_real_ygg_account() {
        let Ok(uuid) = std::env::var("GLAZE_YGG_UUID") else { return };
        let api = std::env::var("GLAZE_YGG_API")
            .unwrap_or_else(|_| "https://littleskin.cn/api/yggdrasil".to_string());
        let s = super::fetch_ygg_skin(&api, &uuid).await.unwrap();
        assert!(!s.skin_url.is_empty(), "服务器上没有皮肤记录");
        let png = super::download_png(&s.skin_url).await.unwrap();
        assert!(png.len() > 500, "皮肤图太小：{}", png.len());
    }

    /// 真机联网：从镜像索引取 jar 并校验 sha256（>100KB）
    #[tokio::test]
    #[ignore]
    async fn downloads_injector_jar() {
        // 把启动器根指到 Temp 下，别把 jar 落进工程目录
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("Temp")
            .join("injector_test");
        std::env::set_var("GLAZE_ROOT", &base);
        crate::paths::init();
        let prog = crate::net::Progress::new("test");
        let p = super::ensure_injector(&prog).await.unwrap();
        let len = std::fs::metadata(&p).unwrap().len();
        assert!(len > 100 * 1024, "{len}");
        assert!(p.starts_with(&base), "{}", p.display());
        let _ = std::fs::remove_file(&p);
    }
}
