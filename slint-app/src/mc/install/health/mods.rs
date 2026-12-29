use super::*;
use crate::mc::install::cloning;
use crate::net::Progress;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_META_FILE: u64 = 2 * 1024 * 1024;
const MAX_META_JAR: u64 = 8 * 1024 * 1024;
const MAX_MOD_FILES: usize = 4096;
const MAX_ZIP_ENTRIES: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ModFmt {
    Fabric,
    Quilt,
    Forge,
    NeoForge,
    Mcmod,
}

impl ModFmt {
    fn filename(self) -> &'static str {
        match self {
            Self::Fabric => "fabric.mod.json",
            Self::Quilt => "quilt.mod.json",
            Self::Forge => "META-INF/mods.toml",
            Self::NeoForge => "META-INF/neoforge.mods.toml",
            Self::Mcmod => "mcmod.info",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Fabric => "Fabric",
            Self::Quilt => "Quilt",
            Self::Forge => "Forge",
            Self::NeoForge => "NeoForge",
            Self::Mcmod => "mcmod.info",
        }
    }
}

const ALL_FORMATS: [ModFmt; 5] = [
    ModFmt::Fabric,
    ModFmt::Quilt,
    ModFmt::Forge,
    ModFmt::NeoForge,
    ModFmt::Mcmod,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Match,
    Mismatch,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CmpOp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
}

#[derive(Clone, Debug)]
pub(super) enum VersionRange {
    Any,
    Alternatives(Vec<VersionRange>),
    Preds(Vec<(CmpOp, Vec<u64>)>),
    Maven {
        low: Option<(Vec<u64>, bool)>,
        high: Option<(Vec<u64>, bool)>,
    },
    Unknown,
}

#[derive(Clone)]
struct DepDecl {
    id: String,
    range: VersionRange,
    raw: String,
    conditional: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConflictKind {
    Break,
    Conflict,
    Incompatible,
    Discouraged,
}

#[derive(Clone)]
struct ConflictDecl {
    id: String,
    range: VersionRange,
    raw: String,
    kind: ConflictKind,
    conditional: bool,
}

#[derive(Clone)]
struct ProvideDecl {
    id: String,
    version: Option<String>,
}

#[derive(Clone)]
struct ModDecl {
    id: String,
    version: Option<String>,
    provides: Vec<ProvideDecl>,
    depends: Vec<DepDecl>,
    conflicts: Vec<ConflictDecl>,
    nested: bool,
    uncertain: Option<String>,
}

struct ModInstance {
    file_name: String,
    file_rel: String,
    id: String,
    version: Option<String>,
    provides: Vec<ProvideDecl>,
    depends: Vec<DepDecl>,
    conflicts: Vec<ConflictDecl>,
}

fn parse_simple_ver(raw: &str) -> Option<Vec<u64>> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    let mut out = Vec::new();
    for seg in s.split('.') {
        if seg.is_empty() || seg.len() > 18 || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out.push(seg.parse::<u64>().ok()?);
        if out.len() > 8 {
            return None;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn cmp_ver(a: &[u64], b: &[u64]) -> Ordering {
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

pub(super) fn parse_range(raw: &str) -> VersionRange {
    let s = raw.trim();
    if s.is_empty() || s == "*" {
        return VersionRange::Any;
    }
    if s.contains('$') || s.contains('+') || s.contains('-') {
        return VersionRange::Unknown;
    }
    if s.starts_with('[') || s.starts_with('(') {
        if !s.ends_with(']') && !s.ends_with(')') {
            return VersionRange::Unknown;
        }
        let inner = &s[1..s.len() - 1];
        if inner.contains(['[', ']', '(', ')']) {
            return VersionRange::Unknown;
        }
        let incl_low = s.starts_with('[');
        let incl_high = s.ends_with(']');
        if let Some((l, h)) = inner.split_once(',') {
            if h.contains(',') {
                return VersionRange::Unknown;
            }
            let low = if l.trim().is_empty() {
                None
            } else {
                match parse_simple_ver(l.trim()) {
                    Some(v) => Some((v, incl_low)),
                    None => return VersionRange::Unknown,
                }
            };
            let high = if h.trim().is_empty() {
                None
            } else {
                match parse_simple_ver(h.trim()) {
                    Some(v) => Some((v, incl_high)),
                    None => return VersionRange::Unknown,
                }
            };
            if low.is_none() && high.is_none() {
                return VersionRange::Unknown;
            }
            return VersionRange::Maven { low, high };
        }
        if !s.starts_with('[') || !s.ends_with(']') {
            return VersionRange::Unknown;
        }
        return match parse_simple_ver(inner.trim()) {
            Some(v) => VersionRange::Preds(vec![(CmpOp::Eq, v)]),
            None => VersionRange::Unknown,
        };
    }
    if s.contains([',', '[', ']', '(', ')', '|', '~', '^']) {
        return VersionRange::Unknown;
    }
    let mut preds = Vec::new();
    for tok in s.split_whitespace() {
        let (op, rest) = if let Some(r) = tok.strip_prefix(">=") {
            (CmpOp::Ge, r)
        } else if let Some(r) = tok.strip_prefix("<=") {
            (CmpOp::Le, r)
        } else if let Some(r) = tok.strip_prefix('>') {
            (CmpOp::Gt, r)
        } else if let Some(r) = tok.strip_prefix('<') {
            (CmpOp::Lt, r)
        } else if let Some(r) = tok.strip_prefix('=') {
            (CmpOp::Eq, r)
        } else {
            (CmpOp::Eq, tok)
        };
        if rest.is_empty() {
            return VersionRange::Unknown;
        }
        match parse_simple_ver(rest) {
            Some(v) => preds.push((op, v)),
            None => return VersionRange::Unknown,
        }
    }
    if preds.is_empty() {
        VersionRange::Unknown
    } else {
        VersionRange::Preds(preds)
    }
}

pub(super) fn eval_range(range: &VersionRange, actual: Option<&str>) -> Verdict {
    match range {
        VersionRange::Alternatives(items) => {
            let mut result = Verdict::Mismatch;
            for item in items {
                match eval_range(item, actual) {
                    Verdict::Match => return Verdict::Match,
                    Verdict::Unknown => result = Verdict::Unknown,
                    Verdict::Mismatch => {}
                }
            }
            return result;
        }
        VersionRange::Any => return Verdict::Match,
        VersionRange::Unknown => return Verdict::Unknown,
        _ => {}
    }
    let Some(actual) = actual else {
        return Verdict::Unknown;
    };
    let Some(v) = parse_simple_ver(actual) else {
        return Verdict::Unknown;
    };
    let ok = match range {
        VersionRange::Preds(preds) => preds.iter().all(|(op, want)| {
            let ord = cmp_ver(&v, want);
            match op {
                CmpOp::Ge => ord != Ordering::Less,
                CmpOp::Gt => ord == Ordering::Greater,
                CmpOp::Le => ord != Ordering::Greater,
                CmpOp::Lt => ord == Ordering::Less,
                CmpOp::Eq => ord == Ordering::Equal,
            }
        }),
        VersionRange::Maven { low, high } => {
            let low_ok = match low {
                Some((v0, incl)) => {
                    let ord = cmp_ver(&v, v0);
                    if *incl {
                        ord != Ordering::Less
                    } else {
                        ord == Ordering::Greater
                    }
                }
                None => true,
            };
            let high_ok = match high {
                Some((v0, incl)) => {
                    let ord = cmp_ver(&v, v0);
                    if *incl {
                        ord != Ordering::Greater
                    } else {
                        ord == Ordering::Less
                    }
                }
                None => true,
            };
            low_ok && high_ok
        }
        _ => return Verdict::Unknown,
    };
    if ok {
        Verdict::Match
    } else {
        Verdict::Mismatch
    }
}

fn range_desc(raw: &str) -> String {
    if raw.trim().is_empty() {
        "（无版本限制）".into()
    } else {
        sanitize_text(raw, 80)
    }
}

fn clean_id(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().count() > 160 || t.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(t.to_string())
}

fn version_from_json(v: Option<&Value>) -> Option<String> {
    let raw = match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return None,
    };
    if raw.is_empty() || raw.contains("${") {
        None
    } else {
        Some(raw)
    }
}

fn version_from_toml(v: Option<&toml::Value>) -> Option<String> {
    let raw = v?.as_str()?.trim().to_string();
    if raw.is_empty() || raw.contains("${") {
        None
    } else {
        Some(raw)
    }
}

fn parse_json_range(v: Option<&Value>) -> (VersionRange, String) {
    match v {
        Some(Value::String(s)) => (parse_range(s), range_desc(s)),
        Some(Value::Array(_)) => (
            VersionRange::Unknown,
            "（复杂版本表达式，无法确定语义）".into(),
        ),
        Some(_) => (
            VersionRange::Unknown,
            "（非字符串版本声明，无法确定语义）".into(),
        ),
        None => (VersionRange::Unknown, "（缺少版本声明）".into()),
    }
}

fn parse_map_deps(v: Option<&Value>) -> Result<Vec<(String, VersionRange, String)>, String> {
    let Some(val) = v else {
        return Ok(Vec::new());
    };
    let Some(map) = val.as_object() else {
        return Err("依赖声明不是对象".into());
    };
    let mut out = Vec::new();
    for (id, range_val) in map {
        let Some(id) = clean_id(id) else {
            return Err("依赖 ID 为空或含非法字符".into());
        };
        let (range, raw) = parse_json_range(Some(range_val));
        out.push((id, range, raw));
    }
    Ok(out)
}

fn parse_json_conflicts(
    v: Option<&Value>,
    kind: ConflictKind,
) -> Result<Vec<ConflictDecl>, String> {
    let Some(val) = v else {
        return Ok(Vec::new());
    };
    let Some(map) = val.as_object() else {
        return Err("冲突声明不是对象".into());
    };
    let mut out = Vec::new();
    for (id, range_val) in map {
        let Some(id) = clean_id(id) else {
            return Err("冲突目标 ID 为空或含非法字符".into());
        };
        let (range, raw) = parse_json_range(Some(range_val));
        out.push(ConflictDecl {
            id,
            range,
            raw,
            kind,
            conditional: false,
        });
    }
    Ok(out)
}

fn parse_provides_json(v: Option<&Value>) -> Result<Vec<ProvideDecl>, String> {
    let Some(val) = v else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err("provides 声明不是数组".into());
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                if let Some(id) = clean_id(s) {
                    out.push(ProvideDecl {
                        id,
                        version: None,
                    });
                }
            }
            Value::Object(obj) => {
                if let Some(id) = obj.get("id").and_then(Value::as_str).and_then(clean_id) {
                    out.push(ProvideDecl {
                        id,
                        version: version_from_json(obj.get("version")),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_fabric(text: &str) -> Result<Vec<ModDecl>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("解析失败：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "顶层不是对象".to_string())?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .and_then(clean_id)
        .ok_or_else(|| "缺少有效的顶层 id".to_string())?;
    if obj.get("environment").and_then(Value::as_str) == Some("server") {
        return Err("声明仅适用于服务端，不依此判定客户端依赖或冲突".into());
    }
    let version = version_from_json(obj.get("version"));
    let depends = parse_map_deps(obj.get("depends"))?
        .into_iter()
        .map(|(id, range, raw)| DepDecl {
            id,
            range,
            raw,
            conditional: false,
        })
        .collect();
    let mut conflicts = parse_json_conflicts(obj.get("breaks"), ConflictKind::Break)?;
    conflicts.extend(parse_json_conflicts(
        obj.get("conflicts"),
        ConflictKind::Conflict,
    )?);
    let provides = parse_provides_json(obj.get("provides"))?;
    let nested = obj
        .get("jars")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    Ok(vec![ModDecl {
        id,
        version,
        provides,
        depends,
        conflicts,
        nested,
        uncertain: None,
    }])
}

fn parse_quilt_dep_array(
    v: &Value,
    is_conflict: bool,
) -> Result<(Vec<DepDecl>, Vec<ConflictDecl>), String> {
    let Some(arr) = v.as_array() else {
        return Err("Quilt 依赖声明不是数组".into());
    };
    let mut deps = Vec::new();
    let mut conflicts = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err("Quilt 依赖条目不是对象".into());
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .and_then(clean_id)
            .ok_or_else(|| "Quilt 依赖条目缺少 id".to_string())?;
        if !is_conflict && obj.get("optional").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let conditional = obj.contains_key("unless") || obj.contains_key("any") || obj.contains_key("all");
        let (range, raw) = match obj.get("versions") {
            None => (VersionRange::Any, "（无版本限制）".to_string()),
            Some(Value::String(s)) => (parse_range(s), range_desc(s)),
            Some(_) => (
                VersionRange::Unknown,
                "（复杂版本声明，无法确定语义）".into(),
            ),
        };
        if is_conflict {
            conflicts.push(ConflictDecl {
                id,
                range,
                raw,
                kind: ConflictKind::Break,
                conditional,
            });
        } else {
            deps.push(DepDecl {
                id,
                range,
                raw,
                conditional,
            });
        }
    }
    Ok((deps, conflicts))
}

fn parse_quilt_provides(v: Option<&Value>) -> Result<Vec<ProvideDecl>, String> {
    let Some(val) = v else {
        return Ok(Vec::new());
    };
    let Some(arr) = val.as_array() else {
        return Err("Quilt provides 声明不是数组".into());
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                if let Some(id) = clean_id(s) {
                    out.push(ProvideDecl {
                        id,
                        version: None,
                    });
                }
            }
            Value::Object(obj) => {
                if let Some(id) = obj.get("id").and_then(Value::as_str).and_then(clean_id) {
                    out.push(ProvideDecl {
                        id,
                        version: version_from_json(obj.get("version")),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_quilt(text: &str) -> Result<Vec<ModDecl>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("解析失败：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "顶层不是对象".to_string())?;
    let loader = obj
        .get("quilt_loader")
        .and_then(Value::as_object)
        .ok_or_else(|| "缺少 quilt_loader 对象".to_string())?;
    let id = loader
        .get("id")
        .and_then(Value::as_str)
        .and_then(clean_id)
        .ok_or_else(|| "quilt_loader 缺少有效 id".to_string())?;
    let version = version_from_json(loader.get("version"));
    let mut depends = Vec::new();
    let mut conflicts = Vec::new();
    match loader.get("depends") {
        None => {}
        Some(v @ Value::Array(_)) => {
            let (d, _c) = parse_quilt_dep_array(v, false)?;
            depends.extend(d);
        }
        Some(v @ Value::Object(_)) => {
            depends.extend(parse_map_deps(Some(v))?.into_iter().map(
                |(id, range, raw)| DepDecl {
                    id,
                    range,
                    raw,
                    conditional: false,
                },
            ));
        }
        Some(_) => return Err("Quilt depends 结构无法解析".into()),
    }
    match loader.get("breaks") {
        None => {}
        Some(v @ Value::Array(_)) => {
            let (_d, c) = parse_quilt_dep_array(v, true)?;
            conflicts.extend(c);
        }
        Some(v @ Value::Object(_)) => {
            conflicts.extend(parse_json_conflicts(Some(v), ConflictKind::Break)?);
        }
        Some(_) => return Err("Quilt breaks 结构无法解析".into()),
    }
    let provides = parse_quilt_provides(loader.get("provides"))?;
    let nested = loader
        .get("jars")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        || obj
            .get("jars")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    Ok(vec![ModDecl {
        id,
        version,
        provides,
        depends,
        conflicts,
        nested,
        uncertain: None,
    }])
}

fn parse_mods_toml(text: &str, _format_label: &'static str) -> Result<Vec<ModDecl>, String> {
    let value: toml::Value = toml::from_str(text).map_err(|e| format!("解析 TOML 失败：{e}"))?;
    let root = value
        .as_table()
        .ok_or_else(|| "TOML 顶层不是表".to_string())?;
    let mods_arr = root
        .get("mods")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "缺少 [[mods]] 声明".to_string())?;
    if mods_arr.is_empty() {
        return Err("[[mods]] 为空".into());
    }
    let mut decls: Vec<ModDecl> = Vec::new();
    let mut id_to_idx: BTreeMap<String, usize> = BTreeMap::new();
    for item in mods_arr {
        let table = item
            .as_table()
            .ok_or_else(|| "[[mods]] 条目不是表".to_string())?;
        let id = table
            .get("modId")
            .and_then(toml::Value::as_str)
            .and_then(clean_id)
            .ok_or_else(|| "[[mods]] 缺少有效 modId".to_string())?;
        let version = version_from_toml(table.get("version"));
        let mut provides: Vec<ProvideDecl> = Vec::new();
        if let Some(arr) = table.get("provides").and_then(toml::Value::as_array) {
            for p in arr {
                if let Some(pid) = p.as_str().and_then(clean_id) {
                    provides.push(ProvideDecl {
                        id: pid,
                        version: None,
                    });
                }
            }
        }
        if let Some(&idx) = id_to_idx.get(&id) {
            let existing: &mut ModDecl = &mut decls[idx];
            if existing.version != version {
                existing.version = None;
                existing.uncertain = Some("同一 JAR 内重复声明同一 Mod ID 但版本不一致".into());
            }
            existing.provides.extend(provides);
        } else {
            id_to_idx.insert(id.clone(), decls.len());
            decls.push(ModDecl {
                id,
                version,
                provides,
                depends: Vec::new(),
                conflicts: Vec::new(),
                nested: false,
                uncertain: None,
            });
        }
    }

    if let Some(deps_val) = root.get("dependencies") {
        let Some(deps_table) = deps_val.as_table() else {
            for d in &mut decls {
                d.uncertain = Some("dependencies 不是表，依赖声明无法解析".into());
            }
            return Ok(decls);
        };
        for (source_id, entries_val) in deps_table {
            let source_clean = clean_id(source_id);
            let Some(entries) = entries_val.as_array() else {
                for d in &mut decls {
                    d.uncertain = Some("依赖声明条目不是数组，依赖无法解析".into());
                }
                continue;
            };
            let target_idx = source_clean
                .as_deref()
                .and_then(|s| id_to_idx.get(s).copied());
            for entry_val in entries {
                let Some(table) = entry_val.as_table() else {
                    if let Some(i) = target_idx {
                        decls[i].uncertain = Some("依赖条目不是表，依赖无法解析".into());
                    }
                    continue;
                };
                let Some(target_id) = table
                    .get("modId")
                    .and_then(toml::Value::as_str)
                    .and_then(clean_id)
                else {
                    if let Some(i) = target_idx {
                        decls[i].uncertain = Some("依赖条目缺少 modId，无法解析".into());
                    }
                    continue;
                };
                let side = table
                    .get("side")
                    .and_then(toml::Value::as_str)
                    .map(|s| s.trim().to_ascii_uppercase())
                    .unwrap_or_else(|| "BOTH".to_string());
                if side == "SERVER" {
                    continue;
                }
                let side_unknown = !matches!(side.as_str(), "CLIENT" | "BOTH");
                let typ = table
                    .get("type")
                    .and_then(toml::Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let mandatory = table.get("mandatory").and_then(toml::Value::as_bool);
                let (range, raw) = match table.get("versionRange").and_then(toml::Value::as_str) {
                    Some(s) => (parse_range(s), range_desc(s)),
                    None => (
                        VersionRange::Unknown,
                        "（缺少版本范围声明）".to_string(),
                    ),
                };
                let mut required = false;
                let conflict_kind: Option<ConflictKind> = match typ.as_deref() {
                    Some("incompatible") => Some(ConflictKind::Incompatible),
                    Some("discouraged") => Some(ConflictKind::Discouraged),
                    _ => None,
                };
                match typ.as_deref() {
                    Some("required") => required = true,
                    Some("optional") => {}
                    Some("incompatible") | Some("discouraged") => {}
                    Some(_) => {
                        if let Some(i) = target_idx {
                            decls[i].uncertain = Some("依赖条目包含无法识别的 type".into());
                        }
                        continue;
                    }
                    None => match mandatory {
                        Some(true) => required = true,
                        Some(false) => {}
                        None => {
                            if let Some(i) = target_idx {
                                decls[i].uncertain = Some("依赖条目缺少 mandatory/type，无法判定是否必需".into());
                            }
                            continue;
                        }
                    },
                }
                if side_unknown {
                    if let Some(i) = target_idx {
                        decls[i].uncertain = Some("依赖条目的 side 无法识别".into());
                    }
                    continue;
                }
                if let Some(kind) = conflict_kind {
                    if let Some(i) = target_idx {
                        decls[i].conflicts.push(ConflictDecl {
                            id: target_id,
                            range,
                            raw,
                            kind,
                            conditional: false,
                        });
                    }
                } else if required {
                    if let Some(i) = target_idx {
                        decls[i].depends.push(DepDecl {
                            id: target_id,
                            range,
                            raw,
                            conditional: false,
                        });
                    }
                }
            }
            if target_idx.is_none() {
                for d in &mut decls {
                    d.uncertain = Some("依赖声明挂载的 Mod ID 未在 [[mods]] 中找到".into());
                }
            }
        }
    }
    Ok(decls)
}

fn parse_mcmod(text: &str) -> Result<Vec<ModDecl>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("解析失败：{e}"))?;
    let list = if let Some(arr) = value.get("modList").and_then(Value::as_array) {
        arr
    } else if let Some(arr) = value.as_array() {
        arr
    } else {
        return Err("既不是 modList 对象也不是数组".into());
    };
    let mut out = Vec::new();
    for item in list {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj.get("modid").and_then(Value::as_str).and_then(clean_id) else {
            continue;
        };
        out.push(ModDecl {
            id,
            version: version_from_json(obj.get("version")),
            provides: Vec::new(),
            depends: Vec::new(),
            conflicts: Vec::new(),
            nested: false,
            uncertain: None,
        });
    }
    if out.is_empty() {
        return Err("mcmod.info 中没有可用的 modid 声明".into());
    }
    Ok(out)
}

fn parse_format(fmt: ModFmt, text: &str) -> Result<Vec<ModDecl>, String> {
    match fmt {
        ModFmt::Fabric => parse_fabric(text),
        ModFmt::Quilt => parse_quilt(text),
        ModFmt::Forge => parse_mods_toml(text, "Forge"),
        ModFmt::NeoForge => parse_mods_toml(text, "NeoForge"),
        ModFmt::Mcmod => parse_mcmod(text),
    }
}

enum MetaReadErr {
    Cancelled,
    Unknown(String),
}

fn read_metadata(
    zip: &mut zip::ZipArchive<fs::File>,
    slots: &BTreeMap<ModFmt, Vec<usize>>,
    prog: &Progress,
) -> Result<BTreeMap<ModFmt, String>, MetaReadErr> {
    let mut out = BTreeMap::new();
    let mut jar_total = 0u64;
    for (fmt, indices) in slots {
        if indices.len() != 1 {
            return Err(MetaReadErr::Unknown("ZIP 内存在重复的元数据条目".into()));
        }
        let idx = indices[0];
        let mut entry = zip
            .by_index(idx)
            .map_err(|e| MetaReadErr::Unknown(format!("读取 {} 元数据条目失败：{e}", fmt.filename())))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 16 * 1024];
        let mut file_total = 0u64;
        loop {
            if prog.cancelled() {
                return Err(MetaReadErr::Cancelled);
            }
            let n = entry
                .read(&mut chunk)
                .map_err(|e| MetaReadErr::Unknown(format!("读取 {} 元数据失败：{e}", fmt.filename())))?;
            if n == 0 {
                break;
            }
            file_total = file_total
                .checked_add(n as u64)
                .ok_or_else(|| MetaReadErr::Unknown("元数据大小溢出".into()))?;
            if file_total > MAX_META_FILE {
                return Err(MetaReadErr::Unknown(format!(
                    "{} 解压内容超过单文件 2 MiB 上限",
                    fmt.filename()
                )));
            }
            jar_total = jar_total
                .checked_add(n as u64)
                .ok_or_else(|| MetaReadErr::Unknown("元数据总量溢出".into()))?;
            if jar_total > MAX_META_JAR {
                return Err(MetaReadErr::Unknown(
                    "JAR 元数据解压总量超过 8 MiB 上限".into(),
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let text = String::from_utf8(buf)
            .map_err(|_| MetaReadErr::Unknown(format!("{} 不是合法 UTF-8", fmt.filename())))?;
        out.insert(*fmt, text);
    }
    Ok(out)
}

fn select_formats(
    present: &BTreeMap<ModFmt, String>,
    loader: Option<&str>,
) -> Result<(Vec<ModFmt>, Option<String>), String> {
    match loader.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("fabric") => {
            if present.contains_key(&ModFmt::Fabric) {
                Ok((vec![ModFmt::Fabric], None))
            } else {
                Err("加载器为 Fabric，但未找到可解析的 fabric.mod.json（不使用文件名作为 ID）".into())
            }
        }
        Some("quilt") => {
            if present.contains_key(&ModFmt::Quilt) {
                Ok((vec![ModFmt::Quilt], None))
            } else {
                Err("加载器为 Quilt，但未找到可解析的 quilt.mod.json（不把 Quilt 默认视为 Fabric）".into())
            }
        }
        Some("forge") => {
            if present.contains_key(&ModFmt::Forge) {
                Ok((vec![ModFmt::Forge], None))
            } else if present.contains_key(&ModFmt::Mcmod) {
                Ok((vec![ModFmt::Mcmod], None))
            } else {
                Err("加载器为 Forge，但未找到可解析的 mods.toml 或 mcmod.info".into())
            }
        }
        Some("neoforge") => {
            if present.contains_key(&ModFmt::NeoForge) {
                Ok((vec![ModFmt::NeoForge], None))
            } else if present.contains_key(&ModFmt::Forge) {
                Ok((vec![ModFmt::Forge], None))
            } else if present.contains_key(&ModFmt::Mcmod) {
                Ok((vec![ModFmt::Mcmod], None))
            } else {
                Err("加载器为 NeoForge，但未找到可解析的 neoforge.mods.toml / mods.toml / mcmod.info".into())
            }
        }
        Some(_) => Err("加载器类型无法识别，无法按实际加载器解释 Mod 元数据".into()),
        None => {
            if present.is_empty() {
                return Err("未找到受支持的 Mod 元数据（不使用文件名作为 ID）".into());
            }
            let fmts: Vec<ModFmt> = present.keys().copied().collect();
            if fmts.len() > 1 {
                Ok((
                    fmts,
                    Some("加载器无法确认，JAR 同时包含多种元数据格式，跨格式关系保持未知".into()),
                ))
            } else {
                Ok((fmts, None))
            }
        }
    }
}

// zip 2.x stores the parsed central directory in a name-keyed map, so
// identical filenames can be silently collapsed before file_names() sees them.
// Count the physical central records using bounded fixed-size reads. Reject
// duplicate names (any collapsed entry), malformed boundaries and oversized
// directories; the metadata parser must not pick an arbitrary declaration.
fn physical_central_entry_count(
    file: &mut fs::File,
    central_start: u64,
    prog: &Progress,
) -> Result<usize, MetaReadErr> {
    use std::io::{Seek, SeekFrom};
    let len = file.metadata().map_err(|e| MetaReadErr::Unknown(e.to_string()))?.len();
    let mut pos = central_start;
    let mut count = 0usize;
    loop {
        if prog.cancelled() { return Err(MetaReadErr::Cancelled); }
        if pos.checked_add(4).is_none_or(|end| end > len) {
            return Err(MetaReadErr::Unknown("ZIP 中央目录边界无效".into()));
        }
        file.seek(SeekFrom::Start(pos)).map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        let mut sig = [0u8; 4];
        file.read_exact(&mut sig).map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        match &sig {
            b"PK\x01\x02" => {}
            b"PK\x05\x06" | b"PK\x06\x06" | b"PK\x05\x05" => return Ok(count),
            _ => return Err(MetaReadErr::Unknown("ZIP 中央目录签名无效".into())),
        }
        count += 1;
        if count > MAX_ZIP_ENTRIES {
            return Err(MetaReadErr::Unknown("ZIP 中央目录条目超过上限".into()));
        }
        let mut fixed = [0u8; 42];
        file.read_exact(&mut fixed).map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
        let name_len = u16::from_le_bytes([fixed[24], fixed[25]]) as u64;
        let extra_len = u16::from_le_bytes([fixed[26], fixed[27]]) as u64;
        let comment_len = u16::from_le_bytes([fixed[28], fixed[29]]) as u64;
        pos = pos.checked_add(46 + name_len + extra_len + comment_len)
            .filter(|end| *end <= len)
            .ok_or_else(|| MetaReadErr::Unknown("ZIP 中央目录记录越界".into()))?;
    }
}

fn fabric_version(version: Option<String>) -> Option<String> {
    let mut version = version?;
    if let Some((base, build)) = version.split_once('+') {
        if parse_simple_ver(base).is_some() && build.split('.').all(|s| {
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) {
            version.truncate(base.len());
        }
    }
    Some(version)
}

fn fabric_requirement(value: &Value) -> VersionRange {
    fn single(raw: &str) -> VersionRange {
        let raw = raw.trim();
        if raw.is_empty() {
            return VersionRange::Unknown;
        }
        if let Some(prefix) = raw.strip_suffix(".x").or_else(|| raw.strip_suffix(".*")) {
            let Some(low) = parse_simple_ver(prefix) else { return VersionRange::Unknown };
            let mut high = low.clone();
            *high.last_mut().unwrap() += 1;
            return VersionRange::Preds(vec![(CmpOp::Ge, low), (CmpOp::Lt, high)]);
        }
        // 仅比较正式数字版本时，>=1.21- 和 <1.22- 可按正式版边界处理。
        let normalized = raw.split_whitespace().map(|part| {
            if part.starts_with(">=") || (part.starts_with('<') && !part.starts_with("<=")) {
                part.strip_suffix('-').unwrap_or(part)
            } else {
                part
            }
        }).collect::<Vec<_>>().join(" ");
        parse_range(&normalized)
    }
    match value {
        Value::String(s) => single(s),
        Value::Array(items) if !items.is_empty() && items.len() <= 64 => {
            VersionRange::Alternatives(items.iter().map(|v| {
                v.as_str().map(single).unwrap_or(VersionRange::Unknown)
            }).collect())
        }
        _ => VersionRange::Unknown,
    }
}

// 仅读取 Fabric 明确声明的一层内嵌包，不提取文件，不将其当作独立安装的 Mod。
fn nested_providers(
    zip: &mut zip::ZipArchive<fs::File>,
    json: &Value,
    prog: &Progress,
) -> Option<Vec<ProvideDecl>> {
    let jars = json.get("jars")?.as_array()?;
    if jars.len() > 128 {
        return None;
    }
    let mut budget = 32 * 1024 * 1024_u64;
    let mut meta_budget = MAX_META_JAR;
    let mut providers = Vec::new();
    for jar in jars {
        if prog.cancelled() {
            return None;
        }
        let name = jar.get("file")?.as_str()?;
        let entry = zip.by_name(name).ok()?;
        let mut data = Vec::new();
        entry.take(budget + 1).read_to_end(&mut data).ok()?;
        budget = budget.checked_sub(data.len() as u64)?;
        let mut inner = zip::ZipArchive::new(std::io::Cursor::new(data)).ok()?;
        if inner.len() > MAX_ZIP_ENTRIES {
            return None;
        }
        let meta = inner.by_name("fabric.mod.json").ok()?;
        let mut text = String::new();
        meta.take(meta_budget.min(MAX_META_FILE) + 1).read_to_string(&mut text).ok()?;
        if text.len() as u64 > MAX_META_FILE {
            return None;
        }
        meta_budget = meta_budget.checked_sub(text.len() as u64)?;
        let decl = parse_fabric(&text).ok()?.pop()?;
        if decl.nested {
            return None;
        }
        providers.push(ProvideDecl { id: decl.id, version: fabric_version(decl.version) });
        providers.extend(decl.provides);
    }
    Some(providers)
}

type ScannedModMetadata = (Vec<ModDecl>, Option<String>, Vec<ModFmt>);

fn scan_metadata_file(
    path: &Path,
    name_display: &str,
    prog: &Progress,
    loader: Option<&str>,
    health_scan: bool,
) -> Result<ScannedModMetadata, MetaReadErr> {
    let (file, _) = cloning::open_plain_file(path, "Mod 文件").map_err(|e| match e {
        cloning::FsErr::Cancelled => MetaReadErr::Cancelled,
        cloning::FsErr::Link(m) | cloning::FsErr::Missing(m) | cloning::FsErr::Other(m) => {
            MetaReadErr::Unknown(m)
        }
    })?;
    let mut central = file.try_clone().map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| MetaReadErr::Unknown(format!("不是有效的 JAR/ZIP：{e}")))?;
    let raw_count = physical_central_entry_count(&mut central, zip.central_directory_start(), prog)?;
    if raw_count != zip.len() {
        return Err(MetaReadErr::Unknown("ZIP 内存在重复文件名或中央目录声明异常".into()));
    }
    if zip.len() > MAX_ZIP_ENTRIES {
        return Err(MetaReadErr::Unknown(format!(
            "ZIP 条目数超过 {MAX_ZIP_ENTRIES} 上限"
        )));
    }
    let names: Vec<String> = zip.file_names().map(str::to_string).collect();
    let jar_in_jar = names.iter().any(|name| name.eq_ignore_ascii_case("META-INF/jarjar/metadata.json"));
    let mut slots: BTreeMap<ModFmt, Vec<usize>> = BTreeMap::new();
    for fmt in ALL_FORMATS {
        let want = fmt.filename();
        let mut hits = Vec::new();
        for (i, name) in names.iter().enumerate() {
            if name.eq_ignore_ascii_case(want) {
                hits.push(i);
            }
        }
        if !hits.is_empty() {
            slots.insert(fmt, hits);
        }
    }
    let texts = read_metadata(&mut zip, &slots, prog)?;
    let (formats, cross_format_issue) = select_formats(&texts, loader).map_err(MetaReadErr::Unknown)?;
    let selected_formats = formats.clone();
    let mut merged: BTreeMap<String, ModDecl> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for fmt in formats {
        let Some(text) = texts.get(&fmt) else {
            continue;
        };
        let mut decls = parse_format(fmt, text)
            .map_err(|e| MetaReadErr::Unknown(format!("{} 元数据无法解析：{e}", fmt.label())))?;
        if health_scan && fmt == ModFmt::Fabric && loader.is_some_and(|l| l.eq_ignore_ascii_case("fabric")) {
            let json: Value = serde_json::from_str(text).map_err(|e| MetaReadErr::Unknown(e.to_string()))?;
            for decl in &mut decls {
                decl.version = fabric_version(decl.version.take());
                for dep in &mut decl.depends {
                    if let Some(value) = json["depends"].get(dep.id.as_str()) {
                        dep.range = fabric_requirement(value);
                        if value.is_array() {
                            dep.raw = sanitize_text(&value.to_string(), 120);
                        }
                    }
                }
                if decl.nested {
                    if let Some(providers) = nested_providers(&mut zip, &json, prog) {
                        decl.provides.extend(providers);
                        decl.nested = false;
                    }
                }
            }
        }
        for decl in decls {
            if let Some(prev) = merged.get_mut(&decl.id) {
                if prev.version != decl.version {
                    prev.version = None;
                    prev.uncertain = Some("同一 JAR 内同一声明在多种元数据中版本不一致".into());
                }
                prev.provides.extend(decl.provides);
                prev.depends.extend(decl.depends);
                prev.conflicts.extend(decl.conflicts);
                prev.nested |= decl.nested;
                if decl.uncertain.is_some() && prev.uncertain.is_none() {
                    prev.uncertain = decl.uncertain;
                }
            } else {
                order.push(decl.id.clone());
                merged.insert(decl.id.clone(), decl);
            }
        }
    }
    if merged.is_empty() {
        return Err(MetaReadErr::Unknown(format!(
            "{name_display} 未从中解析出任何 Mod ID"
        )));
    }
    let mut out = Vec::new();
    for id in order {
        if let Some(mut d) = merged.remove(&id) {
            d.nested |= jar_in_jar;
            out.push(d);
        }
    }
    Ok((out, cross_format_issue, selected_formats))
}

pub(crate) fn bisect_metadata_file(
    path: &Path,
    name_display: &str,
    prog: &Progress,
    loader: Option<&str>,
) -> Result<BisectFileMeta, String> {
    let (decls, cross_format_issue, selected_formats) =
        match scan_metadata_file(path, name_display, prog, loader, false) {
            Ok(v) => v,
            Err(MetaReadErr::Unknown(m)) => return Err(m),
            Err(MetaReadErr::Cancelled) => return Err("已取消".into()),
        };
    let formats: Vec<String> = selected_formats
        .iter()
        .map(|f| f.label().to_string())
        .collect();
    let legacy_mcmod = selected_formats
        .iter()
        .any(|f| matches!(*f, ModFmt::Mcmod));
    let decls = decls
        .into_iter()
        .map(|d| BisectModDecl {
            id: d.id,
            version: d.version,
            provides: d
                .provides
                .into_iter()
                .map(|p| BisectProvideDecl {
                    id: p.id,
                    version: p.version,
                })
                .collect(),
            depends: d
                .depends
                .into_iter()
                .map(|dep| BisectDepDecl {
                    id: dep.id,
                    range: bisect_range_out(&dep.range),
                    conditional: dep.conditional,
                })
                .collect(),
            nested: d.nested,
            uncertain: d.uncertain,
        })
        .collect();
    Ok(BisectFileMeta {
        decls,
        cross_format_issue,
        formats,
        legacy_mcmod,
    })
}

fn bisect_range_out(range: &VersionRange) -> BisectRange {
    match range {
        VersionRange::Any => BisectRange::Any,
        VersionRange::Unknown | VersionRange::Alternatives(_) => BisectRange::Unknown,
        VersionRange::Preds(preds) => BisectRange::Preds(
            preds
                .iter()
                .map(|(op, ver)| {
                    (
                        match op {
                            CmpOp::Ge => BisectCmpOp::Ge,
                            CmpOp::Gt => BisectCmpOp::Gt,
                            CmpOp::Le => BisectCmpOp::Le,
                            CmpOp::Lt => BisectCmpOp::Lt,
                            CmpOp::Eq => BisectCmpOp::Eq,
                        },
                        ver.clone(),
                    )
                })
                .collect(),
        ),
        VersionRange::Maven { low, high } => BisectRange::Maven {
            low: low.clone(),
            high: high.clone(),
        },
    }
}

fn bisect_range_in(range: &BisectRange) -> VersionRange {
    match range {
        BisectRange::Any => VersionRange::Any,
        BisectRange::Unknown => VersionRange::Unknown,
        BisectRange::Preds(preds) => VersionRange::Preds(
            preds
                .iter()
                .map(|(op, ver)| {
                    (
                        match op {
                            BisectCmpOp::Ge => CmpOp::Ge,
                            BisectCmpOp::Gt => CmpOp::Gt,
                            BisectCmpOp::Le => CmpOp::Le,
                            BisectCmpOp::Lt => CmpOp::Lt,
                            BisectCmpOp::Eq => CmpOp::Eq,
                        },
                        ver.clone(),
                    )
                })
                .collect(),
        ),
        BisectRange::Maven { low, high } => VersionRange::Maven {
            low: low.clone(),
            high: high.clone(),
        },
    }
}

pub(crate) fn bisect_eval_range(range: &BisectRange, actual: Option<&str>) -> BisectVerdict {
    match eval_range(&bisect_range_in(range), actual) {
        Verdict::Match => BisectVerdict::Match,
        Verdict::Mismatch => BisectVerdict::Mismatch,
        Verdict::Unknown => BisectVerdict::Unknown,
    }
}

pub(super) fn scan(state: &mut ScanState, prog: &Progress) -> Result<(), HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    let version = state.target.version.clone();
    let mods_rel = if state.isolated {
        format!("versions/{version}/mods")
    } else {
        "mods".to_string()
    };
    let game_path = crate::paths::instance_dir_at(&state.root_path, &version, state.isolated);
    let mods_path = game_path.join("mods");
    let instance_path = state.instance_path();
    let shared = !state.isolated;
    let mut provider_uncertain = false;
    let mut mod_files: Vec<ModFileSnap> = Vec::new();
    let mut unsafe_state = false;

    // 未完成的 Mod 批量事务：只读报告，不自动恢复
    match crate::mc::mods::batch::has_unfinished_transaction(&instance_path) {
        Ok(true) => {
            provider_uncertain = true;
            state.push_issue(HealthIssue {
                key: "mods/unfinished-transaction".into(),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Unknown,
                kind: HealthKind::ScanIncomplete,
                title: title_for(HealthKind::ScanIncomplete).into(),
                files: vec![mods_rel.clone()],
                evidence: "实例存在未完成或需要恢复的 Mod 批量事务；健康检查不会自动恢复，当前 Mod 集合的依赖完整性无法确认".into(),
                advice: "请先在 Mod 管理页完成或恢复该事务，再重新检查".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
            state.note_incomplete();
        }
        Ok(false) => {}
        Err(e) => {
            provider_uncertain = true;
            state.push_issue(HealthIssue {
                key: "mods/transaction-check-failed".into(),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Unknown,
                kind: HealthKind::ScanIncomplete,
                title: title_for(HealthKind::ScanIncomplete).into(),
                files: vec![mods_rel.clone()],
                evidence: format!("无法检查未完成的 Mod 事务：{}", sanitize_text(&e, 160)),
                advice: "请检查实例目录与 Mod 管理状态后重新检查".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
            state.note_incomplete();
        }
    }

    let mods_meta = match fs::symlink_metadata(&mods_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            state.mods_snap = ModsPlanSnap {
                dir_rel: mods_rel,
                dir_id: None,
                dir_canonical: None,
                unsafe_state: false,
                files: Vec::new(),
            };
            return Ok(());
        }
        Err(e) => {
            unsafe_state = true;
            state.push_issue(HealthIssue {
                key: "mods/dir/unreadable".into(),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![mods_rel.clone()],
                evidence: format!("无法检查 Mod 目录：{}", sanitize_text(&e.to_string(), 140)),
                advice: "检查 Mod 目录路径与权限".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
            state.note_incomplete();
            state.mods_snap = ModsPlanSnap {
                dir_rel: mods_rel,
                dir_id: None,
                dir_canonical: None,
                unsafe_state,
                files: Vec::new(),
            };
            return Ok(());
        }
        Ok(meta) => meta,
    };
    if cloning::is_reparse(&mods_meta) || mods_meta.file_type().is_symlink() {
        unsafe_state = true;
        state.push_issue(HealthIssue {
            key: "mods/dir/unsafe".into(),
            group: HealthGroup::Dependencies,
            level: HealthLevel::Error,
            kind: HealthKind::UnsafePath,
            title: title_for(HealthKind::UnsafePath).into(),
            files: vec![mods_rel.clone()],
            evidence: "Mod 目录是符号链接、联接点或重解析点，已拒绝扫描".into(),
            advice: "检查并恢复为普通 mods 目录".into(),
            action: HealthAction::None,
            bytes: None,
            shared,
        });
        state.note_incomplete();
        state.mods_snap = ModsPlanSnap {
            dir_rel: mods_rel,
            dir_id: None,
            dir_canonical: None,
            unsafe_state,
            files: Vec::new(),
        };
        return Ok(());
    }
    if !mods_meta.is_dir() {
        unsafe_state = true;
        state.push_issue(HealthIssue {
            key: "mods/dir/not-dir".into(),
            group: HealthGroup::Dependencies,
            level: HealthLevel::Error,
            kind: HealthKind::UnsafePath,
            title: title_for(HealthKind::UnsafePath).into(),
            files: vec![mods_rel.clone()],
            evidence: "Mod 路径不是目录".into(),
            advice: "检查 mods 路径".into(),
            action: HealthAction::None,
            bytes: None,
            shared,
        });
        state.note_incomplete();
        state.mods_snap = ModsPlanSnap {
            dir_rel: mods_rel,
            dir_id: None,
            dir_canonical: None,
            unsafe_state,
            files: Vec::new(),
        };
        return Ok(());
    }
    let (dir_handle, dir_id, dir_canonical) =
        match cloning::open_plain_dir_locked(&mods_path, "Mod 目录") {
            Ok(v) => v,
            Err(e) => {
                unsafe_state = true;
                state.push_issue(HealthIssue {
                    key: "mods/dir/unsafe".into(),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![mods_rel.clone()],
                    evidence: dir_err_message(e),
                    advice: "检查 Mod 目录路径是否包含链接或越界别名".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
                state.mods_snap = ModsPlanSnap {
                    dir_rel: mods_rel,
                    dir_id: None,
                    dir_canonical: None,
                    unsafe_state,
                    files: Vec::new(),
                };
                return Ok(());
            }
        };
    drop(dir_handle);
    let expected_canonical = cloning::canonical_child(&state.root_canonical, &mods_rel);
    if !same_path(&dir_canonical, &expected_canonical) {
        unsafe_state = true;
        state.push_issue(HealthIssue {
            key: "mods/dir/unsafe".into(),
            group: HealthGroup::Dependencies,
            level: HealthLevel::Error,
            kind: HealthKind::UnsafePath,
            title: title_for(HealthKind::UnsafePath).into(),
            files: vec![mods_rel.clone()],
            evidence: "Mod 目录解析路径超出游戏根目录或存在别名，已拒绝扫描".into(),
            advice: "检查 mods 目录是否为链接或别名".into(),
            action: HealthAction::None,
            bytes: None,
            shared,
        });
        state.note_incomplete();
        state.mods_snap = ModsPlanSnap {
            dir_rel: mods_rel,
            dir_id: None,
            dir_canonical: None,
            unsafe_state,
            files: Vec::new(),
        };
        return Ok(());
    }

    let mut entries: Vec<_> = match fs::read_dir(&mods_path) {
        Ok(rd) => rd.flatten().collect(),
        Err(e) => {
            unsafe_state = true;
            state.push_issue(HealthIssue {
                key: "mods/dir/list-failed".into(),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![mods_rel.clone()],
                evidence: format!("读取 Mod 目录失败：{}", sanitize_text(&e.to_string(), 140)),
                advice: "检查 Mod 目录权限".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
            state.note_incomplete();
            state.mods_snap = ModsPlanSnap {
                dir_rel: mods_rel,
                dir_id: Some(dir_id),
                dir_canonical: Some(dir_canonical),
                unsafe_state,
                files: Vec::new(),
            };
            return Ok(());
        }
    };
    entries.sort_by_key(|e| e.file_name());
    if entries.len() > MAX_MOD_FILES {
        provider_uncertain = true;
        state.push_issue(HealthIssue {
            key: "mods/limit".into(),
            group: HealthGroup::Dependencies,
            level: HealthLevel::Unknown,
            kind: HealthKind::ScanIncomplete,
            title: title_for(HealthKind::ScanIncomplete).into(),
            files: vec![mods_rel.clone()],
            evidence: format!(
                "Mod 目录文件数 {} 超过 {MAX_MOD_FILES} 上限，仅检查前 {MAX_MOD_FILES} 项",
                entries.len()
            ),
            advice: "检查 mods 目录是否异常堆积大量文件后重新检查".into(),
            action: HealthAction::None,
            bytes: None,
            shared,
        });
        state.note_incomplete();
        entries.truncate(MAX_MOD_FILES);
    }

    let mut instances: Vec<ModInstance> = Vec::new();
    for entry in entries {
        if prog.cancelled() {
            return Err(HealthError::Cancelled);
        }
        let file_name = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(_) => {
                unsafe_state = true;
                provider_uncertain = true;
                state.push_issue(HealthIssue {
                    key: "mods/non-utf8-name".into(),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::ScanIncomplete,
                    title: title_for(HealthKind::ScanIncomplete).into(),
                    files: vec![mods_rel.clone()],
                    evidence: "mods 目录存在无法识别的非 UTF-8 文件名，已跳过".into(),
                    advice: "检查 mods 目录中的异常文件名".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
                continue;
            }
        };
        let lower = file_name.to_ascii_lowercase();
        if lower.ends_with(".jar.disabled") {
            continue;
        }
        if !lower.ends_with(".jar") || file_name.len() <= 4 {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                unsafe_state = true;
                provider_uncertain = true;
                state.push_issue(HealthIssue {
                    key: format!("mods/entry-unreadable/{}", token12(&file_name)),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![format!("{mods_rel}/{}", sanitize_text(&file_name, 80))],
                    evidence: format!("无法检查 Mod 文件：{}", sanitize_text(&e.to_string(), 120)),
                    advice: "检查该 Mod 文件的状态".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
                continue;
            }
        };
        if cloning::is_reparse(&meta) || meta.file_type().is_symlink() || !meta.is_file() {
            unsafe_state = true;
            provider_uncertain = true;
            state.push_issue(HealthIssue {
                key: format!("mods/entry-unsafe/{}", token12(&file_name)),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![format!("{mods_rel}/{}", sanitize_text(&file_name, 80))],
                evidence: "mods 目录下该条目不是普通文件（可能是链接、联接点或目录），已跳过".into(),
                advice: "仅保留普通 .jar 文件，移除异常条目".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
            state.note_incomplete();
            continue;
        }

        let file_rel = format!("{mods_rel}/{}", sanitize_text(&file_name, 120));
        let file_token = token12(&format!("{mods_rel}/{file_name}"));
        state.summary.mods_checked = state.summary.mods_checked.saturating_add(1);

        let snap = match snapshot_plain_stream(&path, "Mod 文件", prog) {
            Ok((snap, _links)) => snap,
            Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
            Err(e) => {
                let reason = match e {
                    PlainErr::Link(m)
                    | PlainErr::Missing(m)
                    | PlainErr::TooLarge(m)
                    | PlainErr::Other(m) => m,
                    PlainErr::Cancelled => unreachable!(),
                };
                unsafe_state = true;
                provider_uncertain = true;
                state.summary.mods_unknown = state.summary.mods_unknown.saturating_add(1);
                state.push_issue(HealthIssue {
                    key: format!("mods/metadata/{file_token}"),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::MetadataUnknown,
                    title: title_for(HealthKind::MetadataUnknown).into(),
                    files: vec![file_rel.clone()],
                    evidence: format!("无法读取 Mod 文件元数据：{}", sanitize_text(&reason, 160)),
                    advice: "移除或更换该 Mod 文件后重新检查".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
                continue;
            }
        };
        mod_files.push(ModFileSnap {
            name: file_name.clone(),
            snap,
        });

        let loader_owned = if state.loader_reliable {
            state.summary.loader.clone()
        } else {
            None
        };
        let loader = loader_owned.as_deref();
        let result = scan_metadata_file(&path, &file_name, prog, loader, true);
        let (decls, cross_format_issue, _formats) = match result {
            Ok(v) => v,
            Err(MetaReadErr::Cancelled) => return Err(HealthError::Cancelled),
            Err(MetaReadErr::Unknown(reason)) => {
                provider_uncertain = true;
                state.summary.mods_unknown = state.summary.mods_unknown.saturating_add(1);
                state.push_issue(HealthIssue {
                    key: format!("mods/metadata/{file_token}"),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::MetadataUnknown,
                    title: title_for(HealthKind::MetadataUnknown).into(),
                    files: vec![file_rel.clone()],
                    evidence: format!("无法可靠解析 Mod 元数据：{}", sanitize_text(&reason, 180)),
                    advice: "核对或更换该 Mod 文件；健康检查不会回退使用文件名作为 Mod ID".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
                continue;
            }
        };
        if let Some(reason) = cross_format_issue {
            provider_uncertain = true;
            state.push_issue(HealthIssue {
                key: format!("mods/mixed-format/{file_token}"),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Unknown,
                kind: HealthKind::MetadataUnknown,
                title: title_for(HealthKind::MetadataUnknown).into(),
                files: vec![file_rel.clone()],
                evidence: sanitize_text(&reason, 200),
                advice: "确认实例实际加载器后再判断 Mod 依赖与重复".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
            state.note_incomplete();
        }
        let mut metadata_uncertain_counted = false;
        for decl in decls {
            if decl.nested {
                provider_uncertain = true;
                state.push_issue(HealthIssue {
                    key: format!("mods/nested/{file_token}/{}", token12(&decl.id)),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::MetadataUnknown,
                    title: title_for(HealthKind::MetadataUnknown).into(),
                    files: vec![file_rel.clone()],
                    evidence: format!(
                        "Mod {} 的嵌套 JAR 未能完整解析，无法确认全部依赖提供者",
                        sanitize_text(&decl.id, 80)
                    ),
                    advice: "如依赖缺失，请确认嵌套 JAR 是否实际提供该 Mod".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
            }
            if let Some(reason) = &decl.uncertain {
                provider_uncertain = true;
                if !metadata_uncertain_counted {
                    metadata_uncertain_counted = true;
                    state.summary.mods_unknown = state.summary.mods_unknown.saturating_add(1);
                }
                state.push_issue(HealthIssue {
                    key: format!("mods/uncertain/{file_token}/{}", token12(&decl.id)),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::MetadataUnknown,
                    title: title_for(HealthKind::MetadataUnknown).into(),
                    files: vec![file_rel.clone()],
                    evidence: format!(
                        "Mod {} 元数据存在不完整或无法判定的声明：{}",
                        sanitize_text(&decl.id, 80),
                        sanitize_text(reason, 140)
                    ),
                    advice: "核对 Mod 元数据或更换该 Mod 文件".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                state.note_incomplete();
            }
            instances.push(ModInstance {
                file_name: file_name.clone(),
                file_rel: file_rel.clone(),
                id: decl.id,
                version: decl.version,
                provides: decl.provides,
                depends: decl.depends,
                conflicts: decl.conflicts,
            });
        }
    }

    state.mods_snap = ModsPlanSnap {
        dir_rel: mods_rel.clone(),
        dir_id: Some(dir_id),
        dir_canonical: Some(dir_canonical),
        unsafe_state,
        files: mod_files,
    };

    if state.summary.mods_unknown > 0 {
        provider_uncertain = true;
    }

    // 重复 ID
    let mut by_id: BTreeMap<String, Vec<&ModInstance>> = BTreeMap::new();
    for inst in &instances {
        by_id.entry(inst.id.clone()).or_default().push(inst);
    }
    for (id, list) in &by_id {
        let mut files: BTreeSet<String> = BTreeSet::new();
        for inst in list {
            files.insert(inst.file_rel.clone());
        }
        if files.len() < 2 {
            continue;
        }
        let details = list
            .iter()
            .map(|inst| {
                format!(
                    "{}（{}）",
                    inst.file_rel,
                    match inst.version.as_deref() {
                        Some(v) => format!("版本 {}", sanitize_text(v, 60)),
                        None => "版本未知".to_string(),
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("；");
        let mut evidence = format!("两个或以上启用文件声明相同 Mod ID：{details}");
        if !state.loader_reliable {
            evidence.push_str("；加载器无法确认，跨文件影响仍属未知");
        }
        state.push_issue(HealthIssue {
            key: format!("mods/duplicate/{}", sanitize_text(id, 120)),
            group: HealthGroup::DuplicateMods,
            level: HealthLevel::Warning,
            kind: HealthKind::DuplicateModId,
            title: title_for(HealthKind::DuplicateModId).into(),
            files: files.into_iter().collect(),
            evidence: sanitize_text(&evidence, 260),
            advice: "仅保留需要的一份启用文件，移出或禁用其他文件；健康检查不会自动禁用、删除或改名任何 Mod".into(),
            action: HealthAction::None,
            bytes: None,
            shared,
        });
    }

    if instances.is_empty() {
        return Ok(());
    }

    if !state.loader_reliable || state.summary.loader.is_none() {
        state.push_issue(HealthIssue {
            key: "mods/deps-loader-unknown".into(),
            group: HealthGroup::Dependencies,
            level: HealthLevel::Unknown,
            kind: HealthKind::ScanIncomplete,
            title: title_for(HealthKind::ScanIncomplete).into(),
            files: vec![mods_rel],
            evidence: "无法可靠确认实例加载器，已跳过 Mod 必需依赖、版本不满足与声明冲突的确定性判断".into(),
            advice: "先确认并修复实例加载器，再重新检查 Mod 依赖关系".into(),
            action: HealthAction::None,
            bytes: None,
            shared,
        });
        state.note_incomplete();
        return Ok(());
    }

    evaluate_relations(state, &instances, &by_id, provider_uncertain, shared);
    Ok(())
}

impl ScanState {
    fn instance_path(&self) -> PathBuf {
        self.root_path.join("versions").join(&self.target.version)
    }
}

fn provider_verdict(range: &VersionRange, providers: &[&ModInstance]) -> Verdict {
    if matches!(range, VersionRange::Any) {
        return Verdict::Match;
    }
    let mut unknown = false;
    for p in providers {
        match eval_range(range, p.version.as_deref()) {
            Verdict::Match => return Verdict::Match,
            Verdict::Unknown => unknown = true,
            Verdict::Mismatch => {}
        }
    }
    if unknown || providers.is_empty() {
        Verdict::Unknown
    } else {
        Verdict::Mismatch
    }
}

fn provide_verdict(
    range: &VersionRange,
    providers: &[(&ModInstance, Option<String>)],
) -> Verdict {
    if matches!(range, VersionRange::Any) {
        return Verdict::Match;
    }
    let mut any_known = false;
    let mut unknown = false;
    for (_, ver) in providers {
        if ver.is_none() {
            unknown = true;
            continue;
        }
        any_known = true;
        match eval_range(range, ver.as_deref()) {
            Verdict::Match => return Verdict::Match,
            Verdict::Unknown => unknown = true,
            Verdict::Mismatch => {}
        }
    }
    if unknown || !any_known {
        Verdict::Unknown
    } else {
        Verdict::Mismatch
    }
}

#[derive(Clone, Copy)]
enum Builtin {
    Minecraft,
    Java,
    LoaderCurrent,
    LoaderOther,
}

fn builtin_kind(id: &str, loader: Option<&str>) -> Option<Builtin> {
    let lower = id.to_ascii_lowercase();
    match lower.as_str() {
        "minecraft" => Some(Builtin::Minecraft),
        "java" => Some(Builtin::Java),
        "fabricloader" | "fabric-loader" => {
            if loader.is_some_and(|l| l.eq_ignore_ascii_case("Fabric")) {
                Some(Builtin::LoaderCurrent)
            } else {
                Some(Builtin::LoaderOther)
            }
        }
        "quilt_loader" => {
            if loader.is_some_and(|l| l.eq_ignore_ascii_case("Quilt")) {
                Some(Builtin::LoaderCurrent)
            } else {
                Some(Builtin::LoaderOther)
            }
        }
        "forge" => {
            if loader.is_some_and(|l| l.eq_ignore_ascii_case("Forge")) {
                Some(Builtin::LoaderCurrent)
            } else {
                Some(Builtin::LoaderOther)
            }
        }
        "neoforge" => {
            if loader.is_some_and(|l| l.eq_ignore_ascii_case("NeoForge")) {
                Some(Builtin::LoaderCurrent)
            } else {
                Some(Builtin::LoaderOther)
            }
        }
        _ => None,
    }
}

fn builtin_verdict(
    builtin: Builtin,
    range: &VersionRange,
    state: &ScanState,
) -> Verdict {
    match builtin {
        Builtin::Minecraft => eval_range(range, state.summary.mc.as_deref()),
        Builtin::Java => {
            if matches!(range, VersionRange::Any) {
                Verdict::Match
            } else {
                Verdict::Unknown
            }
        }
        Builtin::LoaderCurrent => eval_range(range, state.summary.loader_version.as_deref()),
        Builtin::LoaderOther => Verdict::Unknown,
    }
}

fn evaluate_relations(
    state: &mut ScanState,
    instances: &[ModInstance],
    by_id: &BTreeMap<String, Vec<&ModInstance>>,
    provider_uncertain: bool,
    shared: bool,
) {
    let loader = state.summary.loader.clone().unwrap_or_default();
    let mut provides_map: HashMap<String, Vec<(&ModInstance, Option<String>)>> = HashMap::new();
    for inst in instances {
        for p in &inst.provides {
            provides_map
                .entry(p.id.clone())
                .or_default()
                .push((inst, p.version.clone()));
        }
    }

    for src in instances {
        let src_file = src.file_rel.clone();
        let src_id = src.id.clone();
        let src_token = token12(&format!("{}|{}", src.file_rel, src.id));

        for dep in &src.depends {
            let dep_id_display = sanitize_text(&dep.id, 80);
            if let Some(builtin) = builtin_kind(&dep.id, Some(&loader)) {
                // 游戏声明的 Java 下限已覆盖该 Mod 的最低要求时，无需推测最终选中的 JVM。
                if matches!(builtin, Builtin::Java) && state.summary.java_requirement_explicit {
                    if let (Some(required), VersionRange::Preds(preds)) = (state.summary.java_required, &dep.range) {
                        if preds.iter().all(|(op, v)| {
                            *op == CmpOp::Ge && v.len() == 1 && v[0] <= u64::from(required)
                        }) {
                            continue;
                        }
                    }
                }
                let verdict = builtin_verdict(builtin, &dep.range, state);
                match verdict {
                    Verdict::Match => {}
                    Verdict::Mismatch | Verdict::Unknown => {
                        let level = if verdict == Verdict::Mismatch {
                            HealthLevel::Error
                        } else {
                            HealthLevel::Unknown
                        };
                        let detail = if verdict == Verdict::Unknown {
                            "当前内置版本证据或版本范围不足，无法确认是否满足依赖要求".into()
                        } else { match builtin {
                            Builtin::Minecraft => format!(
                                "当前识别的 Minecraft 版本为 {}，不满足 {} 的依赖要求 {}",
                                state.summary.mc.as_deref().unwrap_or("未知"),
                                dep_id_display,
                                range_desc(&dep.raw)
                            ),
                            Builtin::Java => "健康检查不执行 Java 探测，无法确认实际运行时版本是否满足该依赖".into(),
                            Builtin::LoaderCurrent => format!(
                                "当前加载器 {} 的版本为 {}，不满足依赖要求 {}",
                                state.summary.loader.as_deref().unwrap_or("未知"),
                                state.summary.loader_version.as_deref().unwrap_or("未知"),
                                range_desc(&dep.raw)
                            ),
                            Builtin::LoaderOther => "依赖引用了其他加载器的内置 ID，无法确认是否兼容".into(),
                        }};
                        state.push_issue(HealthIssue {
                            key: format!("deps/incompatible/{src_token}/{dep_id_display}"),
                            group: HealthGroup::Dependencies,
                            level,
                            kind: if verdict == Verdict::Mismatch { HealthKind::IncompatibleDependency } else { HealthKind::MetadataUnknown },
                            title: title_for(if verdict == Verdict::Mismatch { HealthKind::IncompatibleDependency } else { HealthKind::MetadataUnknown }).into(),
                            files: vec![src_file.clone()],
                            evidence: sanitize_text(&format!(
                                "Mod {}（{}）声明依赖内置 ID {}（{}）：{}",
                                sanitize_text(&src_id, 60),
                                src_file,
                                dep_id_display,
                                range_desc(&dep.raw),
                                detail
                            ), 260),
                            advice: "核对版本与加载器要求，或更换匹配的 Mod".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared,
                        });
                    }
                }
                continue;
            }

            if let Some(providers) = by_id.get(&dep.id) {
                let verdict = if dep.conditional {
                    Verdict::Unknown
                } else {
                    provider_verdict(&dep.range, providers)
                };
                match verdict {
                    Verdict::Match => {}
                    Verdict::Mismatch => {
                        let installed = providers
                            .iter()
                            .map(|p| {
                                format!(
                                    "{}（{}）",
                                    p.file_name,
                                    p.version.as_deref().unwrap_or("版本未知")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("、");
                        state.push_issue(HealthIssue {
                            key: format!("deps/incompatible/{src_token}/{dep_id_display}"),
                            group: HealthGroup::Dependencies,
                            level: HealthLevel::Error,
                            kind: HealthKind::IncompatibleDependency,
                            title: title_for(HealthKind::IncompatibleDependency).into(),
                            files: vec![src_file.clone()],
                            evidence: sanitize_text(&format!(
                                "Mod {}（{}）要求必需依赖 {} {}，已安装版本不满足：{}",
                                sanitize_text(&src_id, 60),
                                src_file,
                                dep_id_display,
                                range_desc(&dep.raw),
                                installed
                            ), 260),
                            advice: "安装满足版本要求的依赖版本，或移除依赖它的 Mod；健康检查不会自动安装或更新 Mod".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared,
                        });
                    }
                    Verdict::Unknown => {
                        let evidence = if dep.conditional {
                            format!(
                                "Mod {}（{}）声明了条件依赖 {} {}，无法判定当前是否适用",
                                sanitize_text(&src_id, 60),
                                src_file,
                                dep_id_display,
                                range_desc(&dep.raw)
                            )
                        } else {
                            format!(
                                "Mod {}（{}）要求必需依赖 {} {}；目标已存在但版本未知或版本范围无法判定",
                                sanitize_text(&src_id, 60),
                                src_file,
                                dep_id_display,
                                range_desc(&dep.raw)
                            )
                        };
                        state.push_issue(HealthIssue {
                            key: format!("deps/incompatible/{src_token}/{dep_id_display}"),
                            group: HealthGroup::Dependencies,
                            level: HealthLevel::Unknown,
                            kind: HealthKind::IncompatibleDependency,
                            title: title_for(HealthKind::IncompatibleDependency).into(),
                            files: vec![src_file.clone()],
                            evidence: sanitize_text(&evidence, 260),
                            advice: "核对依赖版本与声明；无法确认时不会判为兼容".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared,
                        });
                    }
                }
                continue;
            }
            if let Some(providers) = provides_map.get(&dep.id) {
                let verdict = if dep.conditional {
                    Verdict::Unknown
                } else {
                    provide_verdict(&dep.range, providers)
                };
                match verdict {
                    Verdict::Match => {}
                    Verdict::Mismatch => {
                        state.push_issue(HealthIssue {
                            key: format!("deps/incompatible/{src_token}/{dep_id_display}"),
                            group: HealthGroup::Dependencies,
                            level: HealthLevel::Error,
                            kind: HealthKind::IncompatibleDependency,
                            title: title_for(HealthKind::IncompatibleDependency).into(),
                            files: vec![src_file.clone()],
                            evidence: sanitize_text(&format!(
                                "Mod {}（{}）要求依赖 {} {}，由 provides 别名提供但版本证据不满足",
                                sanitize_text(&src_id, 60),
                                src_file,
                                dep_id_display,
                                range_desc(&dep.raw)
                            ), 260),
                            advice: "核对提供该别名的 Mod 版本".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared,
                        });
                    }
                    Verdict::Unknown => {
                        state.push_issue(HealthIssue {
                            key: format!("deps/incompatible/{src_token}/{dep_id_display}"),
                            group: HealthGroup::Dependencies,
                            level: HealthLevel::Unknown,
                            kind: HealthKind::IncompatibleDependency,
                            title: title_for(HealthKind::IncompatibleDependency).into(),
                            files: vec![src_file.clone()],
                            evidence: sanitize_text(&format!(
                                "Mod {}（{}）要求依赖 {} {}；该 ID 由 provides 别名提供，但版本证据不足或约束无法判定",
                                sanitize_text(&src_id, 60),
                                src_file,
                                dep_id_display,
                                range_desc(&dep.raw)
                            ), 260),
                            advice: "核对提供该别名的 Mod 版本".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared,
                        });
                    }
                }
                continue;
            }

            if dep.conditional {
                state.push_issue(HealthIssue {
                    key: format!("deps/missing/{src_token}/{dep_id_display}"),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::MissingDependency,
                    title: title_for(HealthKind::MissingDependency).into(),
                    files: vec![src_file.clone()],
                    evidence: sanitize_text(&format!(
                        "Mod {}（{}）声明条件依赖 {} {}，未在可靠元数据中找到，无法判定是否必需",
                        sanitize_text(&src_id, 60),
                        src_file,
                        dep_id_display,
                        range_desc(&dep.raw)
                    ), 260),
                    advice: "核对条件依赖声明与已安装 Mod".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                continue;
            }
            if provider_uncertain {
                state.push_issue(HealthIssue {
                    key: format!("deps/missing/{src_token}/{dep_id_display}"),
                    group: HealthGroup::Dependencies,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::MissingDependency,
                    title: title_for(HealthKind::MissingDependency).into(),
                    files: vec![src_file.clone()],
                    evidence: sanitize_text(&format!(
                        "Mod {}（{}）声明必需依赖 {} {}，未在可靠元数据中找到；但存在无法解析/不完整/嵌套或未知范围的 Mod 元数据，无法确认该依赖绝对缺失",
                        sanitize_text(&src_id, 60),
                        src_file,
                        dep_id_display,
                        range_desc(&dep.raw)
                    ), 280),
                    advice: "先处理无法解析的 Mod 元数据或未知提供者，再重新检查".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared,
                });
                continue;
            }
            state.push_issue(HealthIssue {
                key: format!("deps/missing/{src_token}/{dep_id_display}"),
                group: HealthGroup::Dependencies,
                level: HealthLevel::Error,
                kind: HealthKind::MissingDependency,
                title: title_for(HealthKind::MissingDependency).into(),
                files: vec![src_file.clone()],
                evidence: sanitize_text(&format!(
                    "Mod {}（{}）的元数据声明必需依赖 {} {}，启用 Mod 中未找到该 ID 或 provides 声明",
                    sanitize_text(&src_id, 60),
                    src_file,
                    dep_id_display,
                    range_desc(&dep.raw)
                ), 260),
                advice: "安装缺失的前置 Mod 或移除依赖它的 Mod；健康检查不会自动安装、禁用或删除 Mod".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
        }

        for conflict in &src.conflicts {
            let target_display = sanitize_text(&conflict.id, 80);
            let mut target_files: BTreeSet<String> = BTreeSet::new();
            let mut target_desc: Vec<String> = Vec::new();
            let verdict: Verdict;
            if let Some(builtin) = builtin_kind(&conflict.id, Some(&loader)) {
                verdict = builtin_verdict(builtin, &conflict.range, state);
                target_desc.push(format!("内置 {}", target_display));
            } else if let Some(providers) = by_id.get(&conflict.id) {
                verdict = if conflict.conditional {
                    Verdict::Unknown
                } else {
                    provider_verdict(&conflict.range, providers)
                };
                for p in providers {
                    target_files.insert(p.file_rel.clone());
                    target_desc.push(format!(
                        "{}（版本 {}）",
                        p.file_rel,
                        p.version.as_deref().unwrap_or("未知")
                    ));
                }
            } else if let Some(providers) = provides_map.get(&conflict.id) {
                verdict = if conflict.conditional {
                    Verdict::Unknown
                } else {
                    provide_verdict(&conflict.range, providers)
                };
                for (p, _) in providers {
                    target_files.insert(p.file_rel.clone());
                    target_desc.push(format!("{}（provides {}）", p.file_rel, target_display));
                }
            } else {
                continue;
            }
            if verdict == Verdict::Mismatch {
                continue;
            }
            let (level, certainty, kind_word) = match (conflict.kind, verdict) {
                (ConflictKind::Break, Verdict::Match) if !conflict.conditional => {
                    (HealthLevel::Error, "明确不兼容", "breaks")
                }
                (ConflictKind::Break, _) => (HealthLevel::Warning, "潜在不兼容", "breaks"),
                (ConflictKind::Conflict, Verdict::Match) if !conflict.conditional => {
                    (HealthLevel::Warning, "声明冲突", "conflicts")
                }
                (ConflictKind::Conflict, _) => (HealthLevel::Warning, "潜在声明冲突", "conflicts"),
                (ConflictKind::Incompatible, Verdict::Match) if !conflict.conditional => {
                    (HealthLevel::Error, "明确不兼容", "incompatible")
                }
                (ConflictKind::Incompatible, _) => (HealthLevel::Warning, "潜在不兼容", "incompatible"),
                (ConflictKind::Discouraged, _) => {
                    (HealthLevel::Warning, "不建议同时使用", "discouraged")
                }
            };
            let mut files = vec![src_file.clone()];
            files.extend(target_files);
            state.push_issue(HealthIssue {
                key: format!(
                    "conflicts/{src_token}/{kind_word}/{target_display}"
                ),
                group: HealthGroup::Conflicts,
                level,
                kind: HealthKind::DeclaredConflict,
                title: title_for(HealthKind::DeclaredConflict).into(),
                files,
                evidence: sanitize_text(&format!(
                    "Mod {}（{}）通过 {} 声明与 {} {} 的关系（{}）：{}",
                    sanitize_text(&src_id, 60),
                    src_file,
                    kind_word,
                    target_display,
                    range_desc(&conflict.raw),
                    certainty,
                    target_desc.join("、")
                ), 280),
                advice: "避免同时启用已声明不兼容或冲突的 Mod；健康检查不会自动禁用或删除任何 Mod".into(),
                action: HealthAction::None,
                bytes: None,
                shared,
            });
        }
    }
}
