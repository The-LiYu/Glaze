//! 微软登录链路与离线账号：Xbox Live → XSTS → Minecraft Services。
// 官方接口的响应模型按文档保留完整字段，暂时没全部用上
#![allow(dead_code)]

use futures_util::StreamExt;
use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::net;

/// 单次认证/皮肤接口响应体的读取上限，避免异常或恶意服务器用超大响应耗尽内存。
const MAX_AUTH_RESPONSE_BYTES: usize = 1024 * 1024;
/// 皮肤 PNG 文件大小上限（Minecraft 皮肤实际只有几 KB）。
pub(crate) const MAX_SKIN_BYTES: usize = 1024 * 1024;
const MAX_TEXTURES_ENCODED_BYTES: usize = 64 * 1024;
const MAX_TEXTURES_DECODED_BYTES: usize = 48 * 1024;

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
    /// 当前皮肤模型（CLASSIC / SLIM）
    pub skin_variant: String,
    /// 续签时已获取档案，刷新披风无需再请求一次。
    #[serde(skip)]
    pub capes: Vec<CapeEntry>,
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

pub const MC_LOGIN_EXPIRED: &str = "登录已过期，请重新登录微软账号";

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
        return Err(MC_LOGIN_EXPIRED.into());
    }
    if !resp.status().is_success() {
        return Err(format!("获取档案失败：HTTP {}", resp.status().as_u16()));
    }
    resp.json::<McProfileInfo>()
        .await
        .map_err(|e| format!("档案解析失败：{e}"))
}

fn cape_request(mc_token: &str, cape_id: Option<&str>) -> reqwest::RequestBuilder {
    const URL: &str = "https://api.minecraftservices.com/minecraft/profile/capes/active";
    let client = net::client();
    match cape_id {
        Some(id) => client.put(URL).json(&serde_json::json!({ "capeId": id })),
        None => client.delete(URL),
    }
    .bearer_auth(mc_token)
    .timeout(Duration::from_secs(25))
}

/// 仅在用户确认后调用，None 表示卸下。成功时服务端可能返回空响应。
pub async fn set_active_cape(mc_token: &str, cape_id: Option<&str>) -> Result<(), String> {
    let resp = cape_request(mc_token, cape_id)
        .send()
        .await
        .map_err(|e| format!("更换披风失败：{e}"))?;
    match resp.status() {
        status if status.is_success() => Ok(()),
        reqwest::StatusCode::UNAUTHORIZED => Err(MC_LOGIN_EXPIRED.into()),
        reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::NOT_FOUND => {
            Err("披风不可用，请重新刷新披风列表".into())
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Err("操作太频繁，请稍后重试".into()),
        status => Err(format!("更换披风失败：HTTP {}", status.as_u16())),
    }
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
    let skin_variant = active_skin_variant(&profile);
    Ok(MsProfile {
        name: profile.name,
        uuid: profile.id,
        access_token: mc_token,
        refresh_token: ms_refresh.to_string(),
        expires_at: now_secs() + if mc_expires == 0 { 3600 } else { mc_expires },
        xuid: uhs,
        skin_url,
        skin_variant,
        capes: profile.capes,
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

/// 判断主机是否为本机回环地址（localhost / 127.0.0.0/8 / ::1）
fn is_local_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    h.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// 校验外置登录服务器地址：仅允许 https://，或指向本机回环地址的 http://
pub(crate) fn validate_yggdrasil_url(api: &str) -> Result<(), String> {
    if api.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("认证服务器地址不能包含空白或控制字符".into());
    }
    let parsed = reqwest::Url::parse(api).map_err(|_| "认证服务器地址格式无效".to_string())?;
    let Some(host) = parsed.host_str() else {
        return Err("认证服务器地址缺少主机名".into());
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("认证服务器地址不能包含用户名或密码".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("认证服务器地址不能包含查询参数或片段".into());
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_local_host(host) => Ok(()),
        "http" => Err("外置登录仅允许使用 https://（仅本机回环地址允许 http://），避免明文传输密码".into()),
        _ => Err("认证服务器地址仅支持 https:// 协议".into()),
    }
}

/// 读取有限长度的响应体；Content-Length 超限或流式累计超限都立即拒绝。
async fn read_body_limited(
    resp: reqwest::Response,
    max: usize,
    what: &str,
) -> Result<Vec<u8>, String> {
    if resp.content_length().is_some_and(|len| len > max as u64) {
        return Err(format!("{what}响应过大"));
    }
    let mut out = Vec::new();
    let mut stream = Box::pin(resp.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("读取{what}响应失败：{e}"))?;
        if out.len().saturating_add(chunk.len()) > max {
            return Err(format!("{what}响应过大"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn text_from_body(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// 标准 8 字节 PNG 文件签名。
pub(crate) fn is_png_signature(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
}

/// 皮肤地址只允许 https，拒绝内嵌凭据与控制字符；历史 http 地址统一升级为 https。
fn normalize_skin_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || url.chars().any(|c| c.is_control()) {
        return Err("皮肤地址无效".into());
    }
    let normalized = match trimmed.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => trimmed.to_string(),
    };
    let parsed = reqwest::Url::parse(&normalized).map_err(|_| "皮肤地址格式无效".to_string())?;
    if parsed.scheme() != "https"
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("皮肤地址必须使用 https:// 且不能包含凭据".into());
    }
    Ok(normalized)
}

/// 外置账号 UUID 归一化为 32 位小写十六进制，避免拼接会话接口路径时携带任意字符。
fn normalize_ygg_uuid(uuid: &str) -> Result<String, String> {
    let id = uuid.trim().replace('-', "");
    if id.is_empty() {
        return Err("账号没有 uuid".into());
    }
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("账号 uuid 格式无效".into());
    }
    Ok(id.to_ascii_lowercase())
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
    validate_yggdrasil_url(&api)?;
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
    let bytes = read_body_limited(resp, MAX_AUTH_RESPONSE_BYTES, "认证服务器").await?;
    let text = text_from_body(&bytes);
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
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
    validate_yggdrasil_url(&api)?;
    let id = normalize_ygg_uuid(uuid)?;
    let url = format!("{api}/sessionserver/session/minecraft/profile/{id}");
    let resp = net::client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("连不上会话服：{e}"))?;
    let status = resp.status();
    let bytes = read_body_limited(resp, MAX_AUTH_RESPONSE_BYTES, "会话服").await?;
    if !status.is_success() {
        return Err(format!("会话服返回 HTTP {}", status.as_u16()));
    }
    let v: serde_json::Value = serde_json::from_slice(&bytes)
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
    let encoded = encoded.trim();
    if encoded.is_empty() || encoded.len() > MAX_TEXTURES_ENCODED_BYTES {
        return Err("皮肤数据为空或过大".into());
    }
    let plain = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| format!("皮肤数据解不开：{e}"))?;
    if plain.len() > MAX_TEXTURES_DECODED_BYTES {
        return Err("皮肤数据过大".into());
    }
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
    let url = normalize_skin_url(url)?;
    let resp = net::client()
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("下载皮肤失败：{e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("下载皮肤失败：HTTP {}", status.as_u16()));
    }
    let bytes = read_body_limited(resp, MAX_SKIN_BYTES, "皮肤").await?;
    if !is_png_signature(&bytes) {
        return Err("下载到的不是 PNG".into());
    }
    Ok(bytes)
}

/// 生成 authlib-injector 的启动参数（-javaagent:jar=api_root）；地址空或不安全就报错
pub fn authlib_jvm_arg(api_root: &str, jar: &std::path::Path) -> Result<String, String> {
    let api = normalize_api_root(api_root);
    if api.is_empty() {
        return Err("这个外置账号没记录认证服务器地址，请重新登录一次".into());
    }
    validate_yggdrasil_url(&api)?;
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

/// 校验 authlib-injector 索引元数据：强制 https:// 与 64 位十六进制 SHA-256。
pub(crate) fn validate_injector_meta(url: &str, sha256: &str) -> Result<(String, String), String> {
    let u = url.trim();
    if u.is_empty() || u.chars().any(|c| c.is_control()) {
        return Err("authlib-injector 下载地址无效".into());
    }
    let parsed = reqwest::Url::parse(u).map_err(|_| "authlib-injector 下载地址格式无效".to_string())?;
    if parsed.scheme() != "https" || parsed.host().is_none() {
        return Err("authlib-injector 下载地址必须使用 https://".into());
    }
    let sha = sha256.trim();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("authlib-injector 索引缺少有效的 64 位 SHA-256 校验值".into());
    }
    Ok((u.to_string(), sha.to_ascii_lowercase()))
}

/// 从索引 JSON 解析并校验 (download_url, sha256)
fn parse_injector_index(v: &serde_json::Value, index_url: &str) -> Result<(String, String), String> {
    let url = v
        .get("download_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| format!("{index_url} 里没有 download_url"))?;
    let sha = v
        .get("checksums")
        .and_then(|c| c.get("sha256"))
        .and_then(|s| s.as_str())
        .ok_or_else(|| format!("{index_url} 缺少 checksums.sha256"))?;
    validate_injector_meta(url, sha)
}

/// 校验下载字节的 SHA-256 并通过 safe_fs::write_atomic 原子落盘。
fn verify_and_write_injector(path: &std::path::Path, bytes: &[u8], expected_sha256: &str) -> Result<(), String> {
    let sha = expected_sha256.trim();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("authlib-injector 缺少有效的 64 位 SHA-256 校验值".into());
    }
    if sha256_hex(bytes) != sha.to_ascii_lowercase() {
        return Err("下载内容校验不通过（sha256 不匹配）".into());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    crate::mc::install::safe_fs::write_atomic(path, bytes)
        .map_err(|e| format!("保存 authlib-injector 失败：{e}"))
}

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
    parse_injector_index(&v, index_url)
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
        let (url, sha) = match validate_injector_meta(&url, &sha) {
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
        if let Err(e) = verify_and_write_injector(&path, &bytes, &sha) {
            last_err = e;
            continue;
        }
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

    #[test]
    fn cape_requests_use_profile_endpoint_and_only_send_id_when_equipping() {
        let put = super::cape_request("test", Some("cape-a")).build().unwrap();
        assert_eq!(put.method(), reqwest::Method::PUT);
        assert_eq!(put.url().as_str(), "https://api.minecraftservices.com/minecraft/profile/capes/active");
        assert_eq!(put.headers()["authorization"], "Bearer test");
        assert_eq!(put.body().unwrap().as_bytes().unwrap(), br#"{"capeId":"cape-a"}"#);

        let delete = super::cape_request("test", None).build().unwrap();
        assert_eq!(delete.url(), put.url());
        assert_eq!(delete.method(), reqwest::Method::DELETE);
        assert_eq!(delete.headers()["authorization"], "Bearer test");
        assert!(delete.body().is_none());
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

    /// -javaagent 参数格式：地址要归一化，空地址或不安全地址直接报错
    #[test]
    fn authlib_jvm_arg_normalizes_and_rejects_empty() {
        let jar = std::path::Path::new(r"C:\Glaze\cache\authlib-injector.jar");
        assert_eq!(
            super::authlib_jvm_arg("littleskin.cn/api/yggdrasil/authserver", jar).unwrap(),
            r"-javaagent:C:\Glaze\cache\authlib-injector.jar=https://littleskin.cn/api/yggdrasil"
        );
        assert!(super::authlib_jvm_arg("  ", jar).is_err());
        assert!(super::authlib_jvm_arg("http://skin.example.com/api/yggdrasil", jar).is_err());
        assert!(super::authlib_jvm_arg("https://user:pass@skin.example.com/api/yggdrasil", jar).is_err());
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
        assert!(super::parse_ygg_textures("").is_err());
        assert!(super::parse_ygg_textures(&"A".repeat(70 * 1024)).is_err());
    }

    #[test]
    fn skin_and_ygg_inputs_reject_unsafe_shapes() {
        assert!(super::is_png_signature(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!super::is_png_signature(b"xPNG\r\n\x1a\n"));
        assert_eq!(
            super::normalize_skin_url("http://skins.example.com/a.png").unwrap(),
            "https://skins.example.com/a.png"
        );
        for bad in [
            "",
            "file:///C:/a.png",
            "http://",
            "https://user:pass@skins.example.com/a.png",
            "https://skins.example.com/a.png\r\n",
        ] {
            assert!(super::normalize_skin_url(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            super::normalize_ygg_uuid("01234567-89ab-cdef-0123-456789abcdef").unwrap(),
            "0123456789abcdef0123456789abcdef"
        );
        for bad in ["", "..", "../evil", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", "01234567-89ab"] {
            assert!(super::normalize_ygg_uuid(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn login_yggdrasil_rejects_non_local_http() {
        let mk = |scheme: &str, host: &str| format!("{scheme}://{host}/api/yggdrasil");
        assert!(super::validate_yggdrasil_url(&mk("https", "skin.example.com")).is_ok());
        assert!(super::validate_yggdrasil_url(&mk("http", "localhost:8080")).is_ok());
        assert!(super::validate_yggdrasil_url(&mk("http", "127.0.0.1:8080")).is_ok());
        assert!(super::validate_yggdrasil_url(&mk("http", "[::1]:8080")).is_ok());

        for host in [
            "skin.example.com",
            "localhost.example.com",
            "192.168.1.10:8080",
            "10.0.0.1",
            "0.0.0.0:8080",
        ] {
            let url = mk("http", host);
            assert!(super::validate_yggdrasil_url(&url).is_err(), "should reject {url}");
        }

        for bad in [
            "https://user:pass@skin.example.com/api/yggdrasil",
            "https://skin.example.com/api/yggdrasil?next=1",
            "https://skin.example.com/api/yggdrasil#frag",
        ] {
            assert!(super::validate_yggdrasil_url(bad).is_err(), "should reject {bad}");
        }

        let err = super::login_yggdrasil(&mk("http", "skin.example.com"), "u", "p")
            .await
            .unwrap_err();
        assert!(err.contains("https://"), "{err}");
    }

    #[test]
    fn injector_requires_https_and_64_hex_sha256_and_writes_atomically() {
        let valid_sha = "A".repeat(64);
        let https_jar = format!("{}://{}/a.jar", "https", "example.com");
        let http_jar = format!("{}://{}/a.jar", "http", "example.com");
        let file_jar = format!("{}:///tmp/a.jar", "file");

        let (url, sha) = super::validate_injector_meta(&https_jar, &valid_sha).unwrap();
        assert_eq!(url, https_jar);
        assert_eq!(sha, "a".repeat(64));

        // 拒绝 http:// 与非 https 协议
        assert!(super::validate_injector_meta(&http_jar, &valid_sha).is_err());
        assert!(super::validate_injector_meta(&file_jar, &valid_sha).is_err());

        // 拒绝缺失或非法 sha256
        assert!(super::validate_injector_meta(&https_jar, "").is_err());
        assert!(super::validate_injector_meta(&https_jar, &"a".repeat(63)).is_err());
        assert!(super::validate_injector_meta(&https_jar, &"g".repeat(64)).is_err());

        // 索引缺少 checksums.sha256 时必须拒绝
        let missing_sha = serde_json::json!({ "download_url": https_jar });
        assert!(super::parse_injector_index(&missing_sha, "index").is_err());

        // verify_and_write_injector 校验匹配后原子落盘，不匹配或缺失则拒绝写盘
        let dir = crate::util::temp_test_dir("injector-atomic");
        let target = dir.join("authlib-injector.jar");
        let payload = b"fake-injector-jar-content";
        let good_sha = super::sha256_hex(payload);
        assert!(super::verify_and_write_injector(&target, payload, &"0".repeat(64)).is_err());
        assert!(!target.exists());
        assert!(super::verify_and_write_injector(&target, payload, "").is_err());
        assert!(!target.exists());

        super::verify_and_write_injector(&target, payload, &good_sha).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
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
