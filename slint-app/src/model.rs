//! 数据模型：已装版本扫描、启动器清单、账号与 Java 探测

use crate::prelude::*;

pub(crate) struct RawVersion {
    pub(crate) name: String,
    pub(crate) mc: String,
    pub(crate) loader_kind: String,
    pub(crate) loader_ver: String,
    pub(crate) pack: String,
    pub(crate) note: String,
    pub(crate) kind: String,
    pub(crate) dir: PathBuf,
}

pub(crate) struct AppState {
    pub(crate) root: PathBuf,
    pub(crate) versions: Vec<RawVersion>,
    pub(crate) manifest: Vec<(String, String, String)>, // id, type, releaseTime
    pub(crate) accounts: Vec<(String, String)>,          // name, kind
    pub(crate) sel: Option<usize>,
    pub(crate) dl_filter: String,
    pub(crate) dl_search: String,
    /// 安装弹窗里用户是否手动改过实例名（改过就不再自动建议）
    pub(crate) ip_edited: bool,
    /// 资源页：当前分类（0 模组 / 1 整合包 / 2 数据包 / 3 资源包 / 4 光影包）
    pub(crate) res_cat: i32,
    /// 资源页：当前搜索词
    pub(crate) res_q: String,
    /// 资源页：跟随当前选中版本的 mc 还是看全部版本
    pub(crate) res_all_mc: bool,
    /// 资源页：auto / all / fabric / forge / neoforge / quilt
    pub(crate) res_loader: String,
    /// 资源页：0 相关度 / 1 下载量 / 2 最新
    pub(crate) res_sort: i32,
    /// 资源页：数据源 0 Modrinth / 1 CurseForge
    pub(crate) res_src: i32,
    /// 资源页：当前第几页（1 起）
    pub(crate) res_page: i32,
}

pub(crate) fn read_json(p: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(&text).ok()
}

pub(crate) fn scan_versions(gr: &Path, manifest: &[(String, String, String)]) -> Vec<RawVersion> {
    let mut out = Vec::new();
    let dir = gr.join("versions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let json_path = path.join(format!("{name}.json"));
        let Some(json) = read_json(&json_path) else { continue };

        let mut mc = json
            .get("inheritsFrom")
            .and_then(|v| v.as_str())
            .or_else(|| json.get("clientVersion").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_string();
        if mc.is_empty() {
            mc = json
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&name)
                .to_string();
        }

        let mut loader_kind = String::new();
        let mut loader_ver = String::new();
        let mut pack = String::new();

        if let Some(m) = read_json(&path.join("glaze").join("install.json")) {
            if let Some(l) = m.get("loader") {
                loader_kind = l.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
                loader_ver = l.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
            }
            let pn = m.get("pack_name").and_then(|v| v.as_str()).unwrap_or("");
            let pv = m.get("pack_version").and_then(|v| v.as_str()).unwrap_or("");
            if !pn.is_empty() {
                pack = if pv.is_empty() { pn.to_string() } else { format!("{pn} {pv}") };
            }
            if mc.is_empty() {
                mc = m.get("mc_version").and_then(|v| v.as_str()).unwrap_or("").to_string();
            }
        }
        if loader_kind.is_empty() {
            // 没清单就按 libraries 猜
            let libs = json.get("libraries").and_then(|v| v.as_array());
            if let Some(libs) = libs {
                for l in libs {
                    let n = l.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let kind = if n.contains("fabric-loader") {
                        "fabric"
                    } else if n.contains("quilt-loader") {
                        "quilt"
                    } else if n.contains("neoforge") {
                        "neoforge"
                    } else if n.contains("minecraftforge") || n.contains("forge:") {
                        "forge"
                    } else {
                        continue;
                    };
                    loader_kind = kind.to_string();
                    loader_ver = n
                        .split(':')
                        .next_back()
                        .unwrap_or("")
                        .to_string();
                    break;
                }
            }
        }

        let note = std::fs::read_to_string(path.join("PCL").join("Setup.ini"))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("CustomInfo:"))
                    .map(|l| l.trim_start_matches("CustomInfo:").trim().to_string())
            })
            .unwrap_or_default();

        let kind = version_kind(&json, &mc, manifest);

        out.push(RawVersion {
            name,
            mc,
            loader_kind,
            loader_ver,
            pack,
            note,
            kind,
            dir: path,
        });
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

/// 版本清单快照：启动时从缓存读，拉取成功后异步刷新，各页统一从这里取
static MANIFEST: OnceLock<std::sync::RwLock<Vec<(String, String, String)>>> = OnceLock::new();

fn manifest_cell() -> &'static std::sync::RwLock<Vec<(String, String, String)>> {
    MANIFEST.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

pub(crate) fn set_manifest(list: Vec<(String, String, String)>) {
    if let Ok(mut g) = manifest_cell().write() {
        *g = list;
    }
}

pub(crate) fn manifest_snapshot() -> Vec<(String, String, String)> {
    manifest_cell().read().map(|g| g.clone()).unwrap_or_default()
}

/// 按用户拖出来的顺序排一下；没记录过的版本保持扫描顺序，排在有记录之后
pub(crate) fn apply_version_order(versions: &mut [RawVersion], order: &[String]) {
    if order.is_empty() || versions.len() < 2 {
        return;
    }
    let rank = |name: &str| order.iter().position(|n| n == name).unwrap_or(usize::MAX);
    versions.sort_by_key(|v| rank(&v.name));
}

pub(crate) fn load_manifest(_root: &Path) -> Vec<(String, String, String)> {
    // 跟着「缓存目录」配置走：改过缓存目录或整体挪动启动器后都能读到
    let Some(v) = read_json(&paths::cache_dir().join("version_manifest_v2.json")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(list) = v.get("versions").and_then(|x| x.as_array()) {
        for item in list {
            let id = item.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }
            let ty = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let date = item
                .get("releaseTime")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .chars()
                .take(10)
                .collect::<String>();
            let kind = match ty {
                "release" => "正式版",
                "snapshot" => "预览版",
                _ => "旧版",
            };
            out.push((id, kind.to_string(), date));
        }
    }
    out
}

#[allow(dead_code)]
pub(crate) fn accounts(root: &Path) -> (Vec<(String, String)>, String, String) {
    let cfg = read_json(&root.join("config.json")).unwrap_or(Value::Null);
    let mut list = Vec::new();
    if let Some(arr) = cfg.get("accounts").and_then(|v| v.as_array()) {
        for a in arr {
            let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let kind = match a.get("kind").and_then(|v| v.as_str()).unwrap_or("") {
                "offline" => "离线登录",
                "microsoft" => "微软正版",
                k => k,
            };
            let uuid = a.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
            let short: String = uuid.chars().take(8).collect();
            let label = if short.is_empty() {
                kind.to_string()
            } else {
                format!("{kind} · {short}")
            };
            list.push((name, label));
        }
    }
    let sel = cfg
        .get("selected_account")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let (name, kind) = list
        .get(sel)
        .cloned()
        .unwrap_or_else(|| ("未登录".into(), "".into()));
    (list, name, kind)
}

#[allow(dead_code)]
pub(crate) fn detect_java(root: &Path) -> Vec<(String, String)> {
    let cfg = read_json(&root.join("config.json")).unwrap_or(Value::Null);
    let mut out = Vec::new();
    if let Some(p) = cfg.get("java_path").and_then(|v| v.as_str()) {
        if !p.is_empty() {
            out.push((p.to_string(), "手动指定".to_string()));
        }
    }
    for cand in [
        "E:\\Java27\\bin\\java.exe",
        "C:\\Program Files\\Java\\jdk-21\\bin\\java.exe",
    ] {
        if Path::new(cand).exists() {
            out.push((cand.to_string(), "自动检测".to_string()));
        }
    }
    out
}

pub(crate) fn pick_account(s: &settings::Settings) -> settings::Account {
    s.current_account()
        .cloned()
        .unwrap_or_else(|| settings::Account::offline("Player"))
}

pub(crate) fn version_kind(json: &serde_json::Value, mc: &str, manifest: &[(String, String, String)]) -> String {
    if is_april_fools(mc) {
        return "april_fools".into();
    }
    if let Some(t) = json.get("type").and_then(|v| v.as_str()) {
        match t {
            "snapshot" => return "snapshot".into(),
            "old_beta" | "old_alpha" => return "old".into(),
            _ => {}
        }
    }
    if let Some((_, label, _)) = manifest.iter().find(|(id, _, _)| id == mc) {
        return match label.as_str() {
            "预览版" => "snapshot".into(),
            "旧版" => "old".into(),
            _ => "release".into(),
        };
    }
    "release".into()
}

pub(crate) fn version_sub(v: &RawVersion) -> String {
    if !v.pack.is_empty() {
        return String::new();
    }
    let l = loader_label(&v.loader_kind);
    let head = if l.is_empty() { "原版" } else { l };
    let s = if v.mc.is_empty() {
        head.to_string()
    } else {
        format!("{head}•{}", v.mc)
    };
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modpack_version_has_no_subtitle() {
        let mut version = RawVersion {
            name: "pack".into(),
            mc: "1.20.1".into(),
            loader_kind: "forge".into(),
            loader_ver: "47.2.0".into(),
            pack: "逆转未来2.3.3 1.0.0".into(),
            note: String::new(),
            kind: "release".into(),
            dir: PathBuf::new(),
        };

        assert!(version_sub(&version).is_empty());
        version.pack.clear();
        assert!(version_sub(&version).contains("1.20.1"));
    }
}

pub(crate) fn is_april_fools(id: &str) -> bool {
    // 只认真正的愚人节版本：按版本号精确匹配（大小写不敏感）。
    // 不能按“4 月 1 日发布”判断——21w13a、26.1.1 都是愚人节当天发的正常版本。
    matches!(
        id.to_lowercase().as_str(),
        "15w14a"                  // 2015 爱与拥抱
            | "1.rv-pre1"         // 2016 时尚更新
            | "3d shareware v1.34" // 2019 3D 共享软件
            | "20w14infinite"     // 2020 无限快照
            | "22w13oneblockatatime" // 2022 一块方块
            | "23w13a_or_b"       // 2023 投票更新
            | "24w14potato"       // 2024 毒马铃薯
            | "25w14craftmine"    // 2025 合成我的世界
            | "26w14a"            // 2026
    )
}

