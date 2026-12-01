use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::net;

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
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
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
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
        .form(&[("client_id", client_id.trim()), ("scope", "XboxLive.signin offline_access")])
        .send()
        .await
        .map_err(|e| format!("请求设备码失败：{e}"))?;
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|_| format!("设备码响应异常：{text}"))?;
    if v.get("error").is_some() {
        let d = v.get("error_description").and_then(|x| x.as_str()).unwrap_or("");
        let e = v.get("error").and_then(|x| x.as_str()).unwrap_or("");
        return Err(format!("请求设备码失败：{e} {d}"));
    }
    Ok(DeviceCode {
        device_code: v["device_code"].as_str().unwrap_or_default().to_string(),
        user_code: v["user_code"].as_str().unwrap_or_default().to_string(),
        verification_uri: v["verification_uri"].as_str().unwrap_or("https://microsoft.com/link").to_string(),
        expires_in: v["expires_in"].as_u64().unwrap_or(900),
        interval: v["interval"].as_u64().unwrap_or(5),
        message: v["message"].as_str().unwrap_or_default().to_string(),
    })
}

pub async fn poll_device_token(client_id: &str, device_code: &str, interval: u64, expires_in: u64) -> Result<(String, String, u64), String> {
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

pub async fn refresh_ms(client_id: &str, refresh_token: &str) -> Result<(String, String, u64), String> {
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
    let t: TokenResponse = serde_json::from_str(&text).map_err(|_| format!("刷新响应异常：{text}"))?;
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
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("Xbox 响应异常：{e}"))?;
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
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("XSTS 响应异常：{e}"))?;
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
    let token = v.get("Token").and_then(|t| t.as_str()).unwrap_or_default().to_string();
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
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("Minecraft 响应异常：{e}"))?;
    if !status.is_success() {
        return Err(format!("Minecraft 登录失败：{v}"));
    }
    let token = v.get("access_token").and_then(|t| t.as_str()).unwrap_or_default().to_string();
    if token.is_empty() {
        return Err("Minecraft 登录没有返回 access_token".into());
    }
    Ok((token, v.get("expires_in").and_then(|e| e.as_u64()).unwrap_or(86400)))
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
    resp.json::<McProfileInfo>().await.map_err(|e| format!("档案解析失败：{e}"))
}

/// 判断皮肤模型：手臂贴图最外一列（x=47）是透明的就是纤细(slim)，否则经典(classic)
///
/// 顺手校验一下尺寸，Mojang 只收 64×64（老皮肤 64×32 也算经典）。
pub fn skin_variant(png: &[u8]) -> Result<&'static str, String> {
    let dec = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = dec.read_info().map_err(|_| "这个文件不是有效的 PNG".to_string())?;
    let (w, h) = {
        let info = reader.info();
        (info.width, info.height)
    };
    if !(w == 64 && (h == 64 || h == 32)) {
        return Err(format!("皮肤必须是 64×64 的 PNG（当前 {w}×{h}）"));
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf).map_err(|e| format!("读取皮肤像素失败：{e}"))?;
    let data = &buf[..frame.buffer_size()];
    let channels = match frame.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return Ok("classic"),
    };
    // 老 64×32 皮肤没有第二层，也没有 slim 版本
    if h == 32 {
        return Ok("classic");
    }
    let stride = w as usize * channels;
    let mut transparent = 0;
    for y in 20..32usize {
        let i = y * stride + 47 * channels;
        let a = if channels == 4 {
            data[i + 3]
        } else if channels == 2 {
            data[i + 1]
        } else {
            255
        };
        if a == 0 {
            transparent += 1;
        }
    }
    Ok(if transparent >= 10 { "slim" } else { "classic" })
}

/// 上传皮肤：POST /minecraft/profile/skins，multipart（variant + file）
///
/// 注意：文档里写的 PUT 现在会返回 405，实际只吃 POST 的 multipart。
/// reqwest 没开 multipart feature，就手搓一个两段 body，够用且少一个依赖。
pub async fn upload_skin(mc_token: &str, png: Vec<u8>, variant: &str) -> Result<(), String> {
    const BOUNDARY: &str = "----GlazeSkin7MA4YWxkTrZu0gW";
    let variant = if variant.eq_ignore_ascii_case("slim") { "slim" } else { "classic" };
    let mut body: Vec<u8> = Vec::with_capacity(png.len() + 512);
    body.extend_from_slice(
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"variant\"\r\n\r\n{variant}\r\n")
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
        .and_then(|v| v.get("errorMessage").and_then(|m| m.as_str()).map(str::to_string))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    Err(format!("上传皮肤失败：{msg}"))
}

/// 完整登录链路：微软 token -> Xbox -> XSTS -> Minecraft
pub async fn login_with_ms(ms_access: &str, ms_refresh: &str, _expires_in: u64) -> Result<MsProfile, String> {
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
