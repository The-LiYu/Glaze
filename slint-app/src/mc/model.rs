use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct VersionManifest {
    pub latest: LatestVersions,
    pub versions: Vec<VersionSummary>,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct LatestVersions {
    pub release: String,
    pub snapshot: String,
}

#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct VersionSummary {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(rename = "releaseTime", default)]
    pub release_time: String,
    /// 客户端对应的 Minecraft 版本号（Forge/Fabric 实例里就是它所基于的原版）
    #[serde(rename = "clientVersion", default)]
    pub client_version: String,
    #[serde(default)]
    pub sha1: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct OsRule {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Rule {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub os: Option<OsRule>,
    #[serde(default)]
    pub features: Option<HashMap<String, bool>>,
}

/// Minecraft 版本 JSON 里的操作系统名
fn platform_os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

fn target_arch_matches(arch: &str) -> bool {
    match arch {
        "x86" => cfg!(target_arch = "x86"),
        "x86_64" | "amd64" | "x64" => cfg!(target_arch = "x86_64"),
        "arm64" | "aarch64" => cfg!(target_arch = "aarch64"),
        _ => false,
    }
}

fn rule_matches(rule: &Rule, features: &HashMap<String, bool>) -> bool {
    if let Some(os) = &rule.os {
        if let Some(name) = &os.name {
            if name != platform_os_name() {
                return false;
            }
        }
        if let Some(arch) = &os.arch {
            if !target_arch_matches(arch) {
                return false;
            }
        }
    }
    if let Some(req) = &rule.features {
        for (k, v) in req {
            let available = features.get(k).copied().unwrap_or(false);
            if available != *v {
                return false;
            }
        }
    }
    true
}

/// 计算一组 rule 的最终允许结果
pub fn rules_allow(rules: &[Rule], features: &HashMap<String, bool>) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut allow = false;
    for rule in rules {
        if rule_matches(rule, features) {
            allow = rule.action == "allow";
        }
    }
    allow
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum ArgValue {
    Plain(String),
    Many(Vec<String>),
}

#[derive(Deserialize, Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum ArgEntry {
    Str(String),
    Cond {
        #[serde(default)]
        rules: Vec<Rule>,
        value: ArgValue,
    },
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Arguments {
    #[serde(default)]
    pub game: Vec<ArgEntry>,
    #[serde(default)]
    pub jvm: Vec<ArgEntry>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Artifact {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct LibDownloads {
    #[serde(default)]
    pub artifact: Option<Artifact>,
    #[serde(default)]
    pub classifiers: HashMap<String, Artifact>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Extract {
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Library {
    pub name: String,
    #[serde(default)]
    pub downloads: Option<LibDownloads>,
    #[serde(default)]
    pub natives: Option<HashMap<String, String>>,
    #[serde(default)]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub extract: Option<Extract>,
    #[serde(default)]
    pub url: Option<String>,
    /// Fabric / Quilt 的 profile JSON 把校验信息放在库条目顶层，而不是 downloads.artifact
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
}

impl Library {
    /// maven 坐标 -> 磁盘相对路径
    pub fn maven_path(name: &str) -> String {
        let parts: Vec<&str> = name.split(':').collect();
        if parts.len() < 3 {
            return name.replace(':', "/");
        }
        let group = parts[0].replace('.', "/");
        let artifact = parts[1];
        let version = parts[2];
        let (classifier, ext) = match parts.len() {
            4 => (Some(parts[3]), "jar"),
            5 => (Some(parts[3]), parts[4]),
            _ => (None, "jar"),
        };
        let file = match classifier {
            Some(c) => format!("{artifact}-{version}-{c}.{ext}"),
            None => format!("{artifact}-{version}.{ext}"),
        };
        format!("{group}/{artifact}/{version}/{file}")
    }

    /// 主 artifact（不含 natives）
    pub fn artifact(&self) -> Option<Artifact> {
        if let Some(d) = &self.downloads {
            if let Some(a) = &d.artifact {
                if !a.url.is_empty() {
                    return Some(a.clone());
                }
            }
            // 只有 classifiers 的库（老版本 lwjgl-platform 这类）没有普通 jar，不能臆造地址
            if !d.classifiers.is_empty() {
                return None;
            }
        }
        let path = Self::maven_path(&self.name);
        let base = self
            .url
            .clone()
            .unwrap_or_else(|| "https://libraries.minecraft.net".to_string());
        Some(Artifact {
            path: Some(path.clone()),
            url: format!("{}/{}", base.trim_end_matches('/'), path),
            sha1: self.sha1.clone(),
            size: self.size,
        })
    }

    /// 旧版本 natives 的 classifier 名
    pub fn native_classifier(&self) -> Option<String> {
        let natives = self.natives.as_ref()?;
        let os_key = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "osx"
        } else {
            "linux"
        };
        let key = natives.get(os_key)?;
        let arch = if cfg!(target_arch = "x86") { "32" } else { "64" };
        Some(key.replace("${arch}", arch))
    }

    pub fn native_artifact(&self) -> Option<Artifact> {
        let classifier = self.native_classifier()?;
        if let Some(d) = &self.downloads {
            if let Some(a) = d.classifiers.get(&classifier) {
                return Some(a.clone());
            }
        }
        None
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct AssetIndexRef {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub total_size: Option<u64>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct AssetObject {
    #[serde(deserialize_with = "deserialize_asset_hash")]
    pub hash: String,
    pub size: u64,
}

fn deserialize_asset_hash<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let hash = String::deserialize(deserializer)?;
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(serde::de::Error::custom("资源 SHA-1 必须为 40 位十六进制字符串"));
    }
    Ok(hash)
}

impl AssetObject {
    pub fn prefix(&self) -> Result<&str, String> {
        self.hash.get(..2).ok_or_else(|| "资源 SHA-1 前缀无效".to_string())
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct AssetIndexFile {
    #[serde(default)]
    pub objects: HashMap<String, AssetObject>,
    #[serde(default)]
    pub map_to_resources: Option<bool>,
    #[serde(default)]
    pub r#virtual: Option<bool>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct LoggingClient {
    #[serde(default)]
    pub argument: String,
    #[serde(default)]
    pub file: Artifact,
    #[serde(default)]
    pub r#type: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct Logging {
    #[serde(default)]
    pub client: Option<LoggingClient>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct VersionDownloads {
    #[serde(default)]
    pub client: Option<Artifact>,
    #[serde(default)]
    pub server: Option<Artifact>,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct JavaVersion {
    #[serde(default)]
    pub component: String,
    #[serde(rename = "majorVersion", default)]
    pub major_version: u32,
}

#[derive(Deserialize, Serialize, Clone, Debug, Default)]
pub struct VersionJson {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(rename = "mainClass", default)]
    pub main_class: String,
    #[serde(default)]
    pub assets: String,
    #[serde(rename = "assetIndex", default)]
    pub asset_index: Option<AssetIndexRef>,
    #[serde(default)]
    pub downloads: Option<VersionDownloads>,
    #[serde(default)]
    pub libraries: Vec<Library>,
    #[serde(rename = "javaVersion", default)]
    pub java_version: Option<JavaVersion>,
    #[serde(default)]
    pub arguments: Option<Arguments>,
    #[serde(rename = "minecraftArguments", default)]
    pub minecraft_arguments: Option<String>,
    #[serde(default)]
    pub logging: Option<Logging>,
    #[serde(rename = "inheritsFrom", default)]
    pub inherits_from: Option<String>,
    #[serde(rename = "releaseTime", default)]
    pub release_time: String,
    /// 客户端对应的 Minecraft 版本号（Forge/Fabric 实例里就是它所基于的原版）
    #[serde(rename = "clientVersion", default)]
    pub client_version: String,
    #[serde(rename = "time", default)]
    pub time: String,
}

impl VersionJson {
    pub fn required_java(&self) -> u32 {
        if let Some(j) = &self.java_version {
            if j.major_version > 0 {
                return j.major_version;
            }
        }
        // 根据版本号粗略推断
        let id = self.id.as_str();
        let num = id
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .find(|s| s.starts_with('1') || s.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false))
            .unwrap_or("");
        let mut it = num.split('.');
        let major: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(1);
        let minor: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let _patch: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        if major >= 2 {
            return 21;
        }
        if minor >= 21 {
            21
        } else if minor >= 18 {
            17
        } else if minor >= 17 {
            16
        } else {
            8
        }
    }

    /// 展开参数列表，替换占位符
    pub fn flatten_args(entries: &[ArgEntry], features: &HashMap<String, bool>) -> Vec<String> {
        let mut out = Vec::new();
        for entry in entries {
            match entry {
                ArgEntry::Str(s) => out.push(s.clone()),
                ArgEntry::Cond { rules, value } => {
                    if rules_allow(rules, features) {
                        match value {
                            ArgValue::Plain(s) => out.push(s.clone()),
                            ArgValue::Many(v) => out.extend(v.iter().cloned()),
                        }
                    }
                }
            }
        }
        out
    }

    /// 合并继承版本（子版本覆盖父版本）
    pub fn merge(child: VersionJson, parent: VersionJson) -> VersionJson {
        let mut out = child;
        if out.main_class.is_empty() {
            out.main_class = parent.main_class.clone();
        }
        if out.assets.is_empty() {
            out.assets = parent.assets.clone();
        }
        if out.asset_index.is_none() {
            out.asset_index = parent.asset_index.clone();
        }
        if out.downloads.is_none() {
            out.downloads = parent.downloads.clone();
        }
        if out.java_version.is_none() {
            out.java_version = parent.java_version.clone();
        }
        if out.logging.is_none() {
            out.logging = parent.logging.clone();
        }
        if out.release_time.is_empty() {
            out.release_time = parent.release_time.clone();
        }
        if out.kind.is_empty() {
            out.kind = parent.kind.clone();
        }
        // libraries：父在前，子覆盖同名
        let mut libs = parent.libraries.clone();
        for lib in out.libraries.drain(..) {
            if let Some(pos) = libs.iter().position(|l| l.name == lib.name) {
                libs[pos] = lib;
            } else {
                libs.push(lib);
            }
        }
        out.libraries = libs;
        // 参数：父在前
        match (&mut out.arguments, parent.arguments) {
            (Some(a), Some(p)) => {
                let mut game = p.game;
                game.append(&mut a.game);
                let mut jvm = p.jvm;
                jvm.append(&mut a.jvm);
                a.game = game;
                a.jvm = jvm;
            }
            (None, Some(p)) => out.arguments = Some(p),
            _ => {}
        }
        if out.minecraft_arguments.is_none() {
            out.minecraft_arguments = parent.minecraft_arguments.clone();
        }
        out.inherits_from = None;
        out
    }
}



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_index_rejects_invalid_hashes_before_path_construction() {
        for hash in [String::new(), "1".into(), "坏".into(), "x".repeat(40), "a".repeat(41)] {
            let index = serde_json::json!({"objects":{"test":{"hash":hash,"size":1}},"virtual":true});
            assert!(serde_json::from_value::<super::AssetIndexFile>(index).is_err());
        }
        let index = serde_json::json!({"objects":{"test":{"hash":"ab".repeat(20),"size":1}}});
        let parsed: super::AssetIndexFile = serde_json::from_value(index).unwrap();
        assert_eq!(parsed.objects["test"].prefix().unwrap(), "ab");
    }

    #[test]
    fn library_reads_top_level_fabric_sha1_and_size() {
        // Fabric / Quilt profile 把 sha1、size 放在库条目顶层，而不是 downloads.artifact
        let lib: Library = serde_json::from_str(
            r#"{"name":"org.ow2.asm:asm:9.10.1","url":"https://maven.fabricmc.net/","sha1":"ada2141c0cc52ee8f5c48cd5fa4ce0e794f22236","size":126151}"#,
        )
        .unwrap();
        let art = lib.artifact().unwrap();
        assert_eq!(art.url, "https://maven.fabricmc.net/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar");
        assert_eq!(art.sha1.as_deref(), Some("ada2141c0cc52ee8f5c48cd5fa4ce0e794f22236"));
        assert_eq!(art.size, Some(126151));

        // 没有顶层校验信息时仍保持未知
        let lib: Library =
            serde_json::from_str(r#"{"name":"net.fabricmc:fabric-loader:0.20.1","url":"https://maven.fabricmc.net/"}"#)
                .unwrap();
        let art = lib.artifact().unwrap();
        assert!(art.sha1.is_none());
        assert!(art.size.is_none());
    }
}
