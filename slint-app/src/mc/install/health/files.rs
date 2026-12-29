use super::*;
use crate::mc::install::cloning;
use crate::mc::launch;
use crate::mc::manifest;
use crate::mc::model::*;
use crate::net::Progress;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

const MAX_VERSION_JSON: u64 = 16 * 1024 * 1024;
const MAX_INSTALL_MANIFEST: u64 = 16 * 1024 * 1024;
const MAX_ASSET_INDEX: u64 = 64 * 1024 * 1024;

struct LayerInfo {
    name: String,
    rel: String,
    parsed: VersionJson,
}

struct RepairDecl {
    official_url: String,
    sha1: String,
    bytes: u64,
}

struct FileExpect {
    rel: String,
    sha1: HashDecl,
    size: Option<u64>,
    source_desc: String,
    shared: bool,
    eligible: Option<RepairDecl>,
}

struct LibEntry {
    lib_name: String,
    maven_rel: String,
    rel: String,
    artifact: Artifact,
    layer: Option<String>,
}

/// G12 只读加载器证据入口：只解析版本链、安装清单与加载器库坐标，
/// 不检查游戏文件、Java 或 Mod，也不写任何文件。
pub(crate) fn bisect_loader_evidence(
    target: &HealthTarget,
    prog: &Progress,
) -> Result<BisectLoaderEvidence, HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    if target.game_root.as_os_str().is_empty() {
        return Err(HealthError::InvalidTarget("游戏根目录为空".into()));
    }
    if let Err(e) = crate::mc::modpack::missing::validate_segment(&target.version) {
        return Err(HealthError::InvalidTarget(format!("版本名不安全：{e}")));
    }
    crate::mc::install::validate_name(&target.version)
        .map_err(|e| HealthError::InvalidTarget(format!("版本名无效：{e}")))?;
    let root_path = if target.game_root.is_absolute() {
        target.game_root.clone()
    } else {
        std::env::current_dir()
            .map_err(|e| HealthError::InvalidTarget(format!("无法解析游戏根目录：{e}")))?
            .join(&target.game_root)
    };
    let _root_ancestors = local_dir_pins(&root_path)
        .ok_or_else(|| HealthError::Unsafe("游戏根目录或上级路径不安全，已拒绝检查".into()))?;
    let (root_handle, root_id, root_canonical) =
        cloning::open_plain_dir_locked(&root_path, "游戏根目录")
            .map_err(|e| HealthError::InvalidTarget(dir_err_message(e)))?;
    drop(root_handle);
    let versions_path = root_path.join("versions");
    let (versions_handle, versions_id, versions_canonical) =
        cloning::open_plain_dir_locked(&versions_path, "版本目录")
            .map_err(|e| HealthError::InvalidTarget(dir_err_message(e)))?;
    drop(versions_handle);
    let instance_path = versions_path.join(&target.version);
    let (instance_handle, instance_id, instance_canonical) =
        cloning::open_plain_dir_locked(&instance_path, "实例目录").map_err(|e| {
            HealthError::InvalidTarget(format!(
                "找不到或无法安全访问实例：{}",
                dir_err_message(e)
            ))
        })?;
    drop(instance_handle);
    let game_path = crate::paths::instance_dir_at(&root_path, &target.version, target.isolated);
    let (game_handle, game_id, game_canonical) =
        cloning::open_plain_dir_locked(&game_path, "实例游戏目录")
            .map_err(|e| HealthError::InvalidTarget(dir_err_message(e)))?;
    drop(game_handle);
    let mut state = ScanState {
        target: target.clone(),
        issues: Vec::new(),
        targets: Vec::new(),
        summary: HealthSummary {
            mc: None,
            loader: None,
            loader_version: None,
            java_required: None,
            java_requirement_explicit: false,
            files_checked: 0,
            mods_checked: 0,
            mods_unknown: 0,
            incomplete: false,
        },
        root_path: root_path.clone(),
        root_canonical,
        root_id,
        versions_canonical,
        versions_id,
        instance_canonical,
        instance_id,
        game_canonical,
        game_id,
        isolated: target.isolated,
        layers: Vec::new(),
        manifest: PlanFileSnap {
            rel: String::new(),
            state: PathSnap::Missing,
        },
        instance_config: PlanFileSnap {
            rel: String::new(),
            state: PathSnap::Missing,
        },
        asset_index: PlanFileSnap {
            rel: String::new(),
            state: PathSnap::Missing,
        },
        mods_snap: ModsPlanSnap {
            dir_rel: String::new(),
            dir_id: None,
            dir_canonical: None,
            unsafe_state: false,
            files: Vec::new(),
        },
        repair_rel_keys: BTreeMap::new(),
        loader_reliable: false,
    };
    let (layers, merged, chain_complete) =
        read_version_chain(&mut state, &target.version, prog)?;
    let manifest_parsed = read_install_manifest(&mut state, &target.version, prog)?;
    let mc = resolve_mc(
        &mut state,
        &target.version,
        &layers,
        manifest_parsed.as_ref(),
        chain_complete,
    );
    state.summary.mc = mc.clone();
    resolve_loader(
        &mut state,
        &target.version,
        &layers,
        merged.as_ref(),
        manifest_parsed.as_ref(),
        mc.as_deref(),
        chain_complete,
    );
    let loader_conflict = state.issues.iter().any(|i| {
        matches!(i.kind, HealthKind::LoaderConflict)
            || i.key.starts_with("loader/")
            || i.key.starts_with("metadata/loader/")
    });
    let issues = state
        .issues
        .iter()
        .map(|i| format!("{}：{}", i.title, i.evidence))
        .collect();
    // G12 独立更严格的加载器证据：任何加载器矛盾/版本冲突/未知线索都拒绝执行，
    // 同时不改变 G11 原本的诊断语义。
    let reliable = state.loader_reliable
        && state.summary.loader.is_some()
        && state.summary.loader_version.is_some()
        && !loader_conflict;
    Ok(BisectLoaderEvidence {
        mc,
        loader: state.summary.loader,
        loader_version: state.summary.loader_version,
        reliable,
        issues,
    })
}

pub(super) fn run_scan(
    target: HealthTarget,
    prog: &Progress,
) -> Result<HealthPlan, HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    if target.game_root.as_os_str().is_empty() {
        return Err(HealthError::InvalidTarget("游戏根目录为空".into()));
    }
    if let Err(e) = crate::mc::modpack::missing::validate_segment(&target.version) {
        return Err(HealthError::InvalidTarget(format!("版本名不安全：{e}")));
    }
    crate::mc::install::validate_name(&target.version)
        .map_err(|e| HealthError::InvalidTarget(format!("版本名无效：{e}")))?;

    let root_path = if target.game_root.is_absolute() {
        target.game_root.clone()
    } else {
        std::env::current_dir()
            .map_err(|e| HealthError::InvalidTarget(format!("无法解析游戏根目录：{e}")))?
            .join(&target.game_root)
    };

    let _root_ancestors = local_dir_pins(&root_path).ok_or_else(|| HealthError::Unsafe("游戏根目录或上级路径不安全，已拒绝检查".into()))?;
    let root_check = || -> Result<((u64, u64), PathBuf), HealthError> {
        let (handle, id, canonical) = cloning::open_plain_dir_locked(&root_path, "游戏根目录")
            .map_err(|e| HealthError::InvalidTarget(dir_err_message(e)))?;
        drop(handle);
        Ok((id, canonical))
    };
    let (root_id, root_canonical) = root_check()?;

    let versions_path = root_path.join("versions");
    let (versions_handle, versions_id, versions_canonical) =
        cloning::open_plain_dir_locked(&versions_path, "版本目录")
            .map_err(|e| HealthError::InvalidTarget(dir_err_message(e)))?;
    drop(versions_handle);
    let instance_path = versions_path.join(&target.version);
    let (instance_handle, instance_id, instance_canonical) =
        cloning::open_plain_dir_locked(&instance_path, "实例目录")
            .map_err(|e| HealthError::InvalidTarget(format!("找不到或无法安全访问实例：{}", dir_err_message(e))))?;
    drop(instance_handle);
    let game_path = crate::paths::instance_dir_at(&root_path, &target.version, target.isolated);
    let (game_handle, game_id, game_canonical) =
        cloning::open_plain_dir_locked(&game_path, "实例游戏目录")
            .map_err(|e| HealthError::InvalidTarget(dir_err_message(e)))?;
    drop(game_handle);

    let mut state = ScanState {
        target: target.clone(),
        issues: Vec::new(),
        targets: Vec::new(),
        summary: HealthSummary {
            mc: None,
            loader: None,
            loader_version: None,
            java_required: None,
            java_requirement_explicit: false,
            files_checked: 0,
            mods_checked: 0,
            mods_unknown: 0,
            incomplete: false,
        },
        root_path: root_path.clone(),
        root_canonical: root_canonical.clone(),
        root_id,
        versions_canonical: versions_canonical.clone(),
        versions_id,
        instance_canonical: instance_canonical.clone(),
        instance_id,
        game_canonical,
        game_id,
        isolated: target.isolated,
        layers: Vec::new(),
        manifest: PlanFileSnap {
            rel: String::new(),
            state: PathSnap::Missing,
        },
        instance_config: PlanFileSnap {
            rel: String::new(),
            state: PathSnap::Missing,
        },
        asset_index: PlanFileSnap {
            rel: String::new(),
            state: PathSnap::Missing,
        },
        mods_snap: ModsPlanSnap {
            dir_rel: String::new(),
            dir_id: None,
            dir_canonical: None,
            unsafe_state: false,
            files: Vec::new(),
        },
        repair_rel_keys: BTreeMap::new(),
        loader_reliable: false,
    };

    // 1. 版本链
    let (layers, merged, chain_complete) =
        read_version_chain(&mut state, &target.version, prog)?;
    let manifest_parsed = read_install_manifest(&mut state, &target.version, prog)?;
    let mc = resolve_mc(&mut state, &target.version, &layers, manifest_parsed.as_ref(), chain_complete);
    state.summary.mc = mc.clone();
    resolve_loader(&mut state, &target.version, &layers, merged.as_ref(), manifest_parsed.as_ref(), mc.as_deref(), chain_complete);

    // 2. Java 相关（版本要求 + 实例配置覆盖）
    let req = merged.as_ref().map(|m| {
        let explicit = m
            .java_version
            .as_ref()
            .is_some_and(|j| j.major_version > 0);
        (m.required_java(), explicit)
    });
    if let Some((required, explicit)) = req {
        state.summary.java_required = Some(required);
        state.summary.java_requirement_explicit = explicit;
    }
    java::check(&mut state, req, prog)?;

    // 3. 游戏文件
    if let (Some(merged), true) = (merged.as_ref(), chain_complete) {
        scan_game_files(&mut state, &target.version, &layers, merged, mc.as_deref(), prog)?;
    } else {
        let rel = state
            .layers
            .last()
            .map(|l| l.rel.clone())
            .unwrap_or_else(|| format!("versions/{}", target.version));
        state.push_issue(HealthIssue {
            key: "scan/version-chain".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Unknown,
            kind: HealthKind::ScanIncomplete,
            title: title_for(HealthKind::ScanIncomplete).into(),
            files: vec![rel],
            evidence: "版本元数据或继承链不完整，未继续检查客户端 jar、依赖库与资源文件".into(),
            advice: "修复或重新安装版本元数据后再重新检查".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
        state.note_incomplete();
    }

    // 4. Mod 扫描
    mods::scan(&mut state, prog)?;

    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }

    state.issues.sort_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then_with(|| a.group.cmp(&b.group))
            .then_with(|| a.key.cmp(&b.key))
    });
    let snapshot = PlanSnapshot {
        root_path: state.root_path.clone(),
        root_canonical: state.root_canonical.clone(),
        root_id: state.root_id,
        versions_canonical: state.versions_canonical.clone(),
        versions_id: state.versions_id,
        instance_canonical: state.instance_canonical.clone(),
        instance_id: state.instance_id,
        game_canonical: state.game_canonical.clone(),
        game_id: state.game_id,
        layers: state.layers.clone(),
        manifest: state.manifest.clone(),
        instance_config: state.instance_config.clone(),
        asset_index: state.asset_index.clone(),
        mods: state.mods_snap.clone(),
        targets: state.targets.clone(),
    };
    Ok(HealthPlan {
        target: state.target.clone(),
        report: HealthReport {
            summary: state.summary.clone(),
            issues: state.issues.clone(),
        },
        snap: snapshot,
    })
}

// ---------------------------------------------------------------------------
// 版本链
// ---------------------------------------------------------------------------

fn parse_version_json(bytes: &[u8]) -> Result<VersionJson, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| format!("解析版本 JSON 失败：{e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "版本 JSON 顶层不是对象".to_string())?;
    if obj.is_empty() {
        return Err("版本 JSON 为空结构".into());
    }
    let known = [
        "id",
        "inheritsFrom",
        "mainClass",
        "libraries",
        "downloads",
        "assetIndex",
        "assets",
        "javaVersion",
        "arguments",
        "minecraftArguments",
        "logging",
        "clientVersion",
    ];
    if !known.iter().any(|k| obj.contains_key(*k)) {
        return Err("版本 JSON 缺少可识别的版本字段".into());
    }
    serde_json::from_value::<VersionJson>(value).map_err(|e| format!("版本 JSON 结构无效：{e}"))
}

fn read_version_chain(
    state: &mut ScanState,
    version: &str,
    prog: &Progress,
) -> Result<(Vec<LayerInfo>, Option<VersionJson>, bool), HealthError> {
    let mut layers: Vec<LayerInfo> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = version.to_string();
    let mut complete = true;

    loop {
        if prog.cancelled() {
            return Err(HealthError::Cancelled);
        }
        if layers.len() >= MAX_VERSION_DEPTH {
            let rel = layers
                .last()
                .map(|l| l.rel.clone())
                .unwrap_or_else(|| format!("versions/{version}"));
            state.push_issue(HealthIssue {
                key: "metadata/version-json/depth".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::VersionMetadata,
                title: title_for(HealthKind::VersionMetadata).into(),
                files: vec![rel],
                evidence: format!("版本继承超过 {MAX_VERSION_DEPTH} 层上限，已停止解析"),
                advice: "检查版本继承链是否存在异常".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            complete = false;
            break;
        }
        if !visited.insert(current.clone()) {
            let rel = format!("versions/{}/{}", sanitize_text(&current, 80), current);
            state.push_issue(HealthIssue {
                key: format!("metadata/version-json/cycle/{}", token12(&current)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::VersionMetadata,
                title: title_for(HealthKind::VersionMetadata).into(),
                files: vec![rel],
                evidence: format!("版本继承存在循环：{}", sanitize_text(&current, 120)),
                advice: "修正 inheritsFrom 声明后重新检查".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            complete = false;
            break;
        }
        if let Err(e) = crate::mc::modpack::missing::validate_segment(&current) {
            let rel = layers
                .last()
                .map(|l| l.rel.clone())
                .unwrap_or_else(|| format!("versions/{version}"));
            state.push_issue(HealthIssue {
                key: format!("metadata/version-json/inherits-name/{}", token12(&current)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![rel],
                evidence: format!(
                    "inheritsFrom 声明的父版本名不安全（{}）：{}",
                    sanitize_text(&current, 120),
                    sanitize_text(&e, 120)
                ),
                advice: "修正版本元数据中的继承名称后重新检查".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            complete = false;
            break;
        }
        let rel = format!("versions/{current}/{current}.json");
        let inspect = match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
            Ok(v) => v,
            Err(e) => {
                state.layers.push(LayerPlanSnap {
                    name: current.clone(),
                    rel: rel.clone(),
                    state: PathSnap::Unsafe,
                });
                state.push_issue(HealthIssue {
                    key: format!("metadata/version-json/unsafe/{}", token12(&current)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&e, 200),
                    advice: "检查版本目录是否包含链接或联接点后重新检查".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: false,
                });
                complete = false;
                break;
            }
        };
        if !inspect.exists {
            state.layers.push(LayerPlanSnap {
                name: current.clone(),
                rel: rel.clone(),
                state: PathSnap::Missing,
            });
            state.push_issue(HealthIssue {
                key: format!("metadata/version-json/missing/{}", token12(&current)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::VersionMetadata,
                title: title_for(HealthKind::VersionMetadata).into(),
                files: vec![rel],
                evidence: format!("版本层 {current} 的 JSON 文件不存在"),
                advice: "重新安装该版本或补全版本 JSON".into(),
                action: HealthAction::None,
                bytes: None,
                shared: current.as_str() != version,
            });
            complete = false;
            break;
        }
        let path = join_rel(&state.root_path, &rel);
        let (bytes, snap) = match read_plain_limited(&path, "版本 JSON", MAX_VERSION_JSON, prog) {
            Ok(v) => v,
            Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
            Err(e) => {
                let (kind, level) = match &e {
                    PlainErr::TooLarge(_) | PlainErr::Other(_) => {
                        (HealthKind::ScanIncomplete, HealthLevel::Unknown)
                    }
                    _ => (HealthKind::UnsafePath, HealthLevel::Error),
                };
                let reason = match e {
                    PlainErr::Link(m) | PlainErr::Missing(m) | PlainErr::TooLarge(m) | PlainErr::Other(m) => m,
                    PlainErr::Cancelled => unreachable!(),
                };
                state.layers.push(LayerPlanSnap {
                    name: current.clone(),
                    rel: rel.clone(),
                    state: PathSnap::Unsafe,
                });
                if matches!(kind, HealthKind::ScanIncomplete) {
                    state.note_incomplete();
                }
                state.push_issue(HealthIssue {
                    key: format!("metadata/version-json/unreadable/{}", token12(&current)),
                    group: HealthGroup::GameFiles,
                    level,
                    kind,
                    title: title_for(kind).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&reason, 200),
                    advice: "检查版本 JSON 是否可读且为普通文件".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: current.as_str() != version,
                });
                complete = false;
                break;
            }
        };
        state.layers.push(LayerPlanSnap {
            name: current.clone(),
            rel: rel.clone(),
            state: PathSnap::Present(snap),
        });
        match parse_version_json(&bytes) {
            Err(msg) => {
                state.push_issue(HealthIssue {
                    key: format!("metadata/version-json/damaged/{}", token12(&current)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::VersionMetadata,
                    title: title_for(HealthKind::VersionMetadata).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&msg, 200),
                    advice: "重新安装该版本或恢复正确的版本 JSON".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: current.as_str() != version,
                });
                complete = false;
                break;
            }
            Ok(parsed) => {
                let parent = parsed
                    .inherits_from
                    .clone()
                    .filter(|p| !p.trim().is_empty());
                layers.push(LayerInfo {
                    name: current.clone(),
                    rel: rel.clone(),
                    parsed,
                });
                match parent {
                    Some(p) => current = p,
                    None => break,
                }
            }
        }
    }

    let merged = if complete {
        match super::super::load_merged_with(version, |id| {
            layers
                .iter()
                .find(|l| l.name == id)
                .map(|l| l.parsed.clone())
                .ok_or_else(|| format!("缺少版本层 {id}"))
        }) {
            Ok(m) => Some(m),
            Err(e) => {
                let rel = layers
                    .first()
                    .map(|l| l.rel.clone())
                    .unwrap_or_else(|| format!("versions/{version}"));
                state.push_issue(HealthIssue {
                    key: "metadata/version-json/merge".into(),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::VersionMetadata,
                    title: title_for(HealthKind::VersionMetadata).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&e, 200),
                    advice: "检查版本继承链与 JSON 结构".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: false,
                });
                None
            }
        }
    } else {
        None
    };
    if merged.is_none() {
        complete = false;
    }
    Ok((layers, merged, complete))
}

// ---------------------------------------------------------------------------
// 安装清单与 MC / 加载器证据
// ---------------------------------------------------------------------------

fn read_install_manifest(
    state: &mut ScanState,
    version: &str,
    prog: &Progress,
) -> Result<Option<manifest::InstallManifest>, HealthError> {
    let rel = format!("versions/{version}/glaze/install.json");
    match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
        Ok(inspect) => {
            if !inspect.exists {
                state.manifest = PlanFileSnap {
                    rel,
                    state: PathSnap::Missing,
                };
                return Ok(None);
            }
        }
        Err(e) => {
            state.manifest = PlanFileSnap {
                rel: rel.clone(),
                state: PathSnap::Unsafe,
            };
            state.push_issue(HealthIssue {
                key: "metadata/install-manifest/unsafe".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![rel],
                evidence: sanitize_text(&e, 200),
                advice: "安装清单路径不安全，已跳过读取".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            state.note_incomplete();
            return Ok(None);
        }
    }
    let path = join_rel(&state.root_path, &rel);
    let (bytes, snap) = match read_plain_limited(&path, "安装清单", MAX_INSTALL_MANIFEST, prog) {
        Ok(v) => v,
        Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
        Err(e) => {
            let reason = match e {
                PlainErr::Link(m) | PlainErr::Missing(m) | PlainErr::TooLarge(m) | PlainErr::Other(m) => m,
                PlainErr::Cancelled => unreachable!(),
            };
            state.manifest = PlanFileSnap {
                rel: rel.clone(),
                state: PathSnap::Unsafe,
            };
            state.push_issue(HealthIssue {
                key: "metadata/install-manifest/unreadable".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::MetadataUnknown,
                title: title_for(HealthKind::MetadataUnknown).into(),
                files: vec![rel],
                evidence: sanitize_text(&reason, 200),
                advice: "安装清单无法读取，已跳过交叉核对".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            state.note_incomplete();
            return Ok(None);
        }
    };
    state.manifest = PlanFileSnap {
        rel: rel.clone(),
        state: PathSnap::Present(snap),
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            state.push_issue(HealthIssue {
                key: "metadata/install-manifest/damaged".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::MetadataUnknown,
                title: title_for(HealthKind::MetadataUnknown).into(),
                files: vec![rel],
                evidence: format!("安装清单 JSON 解析失败：{}", sanitize_text(&e.to_string(), 160)),
                advice: "安装清单仅作辅助交叉核对，可忽略或重新安装".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            return Ok(None);
        }
    };
    if value.get("schema").and_then(serde_json::Value::as_u64) != Some(1) {
        state.push_issue(HealthIssue {
            key: "metadata/install-manifest/schema".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Unknown,
            kind: HealthKind::MetadataUnknown,
            title: title_for(HealthKind::MetadataUnknown).into(),
            files: vec![rel],
            evidence: "安装清单 schema 不是 1，未用于交叉核对".into(),
            advice: "如需启用清单核对，请重新安装该版本".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
        return Ok(None);
    }
    match serde_json::from_value::<manifest::InstallManifest>(value) {
        Ok(m) => Ok(Some(m)),
        Err(e) => {
            state.push_issue(HealthIssue {
                key: "metadata/install-manifest/damaged".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::MetadataUnknown,
                title: title_for(HealthKind::MetadataUnknown).into(),
                files: vec![rel],
                evidence: format!("安装清单结构无效：{}", sanitize_text(&e.to_string(), 160)),
                advice: "安装清单仅作辅助交叉核对，可忽略或重新安装".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            Ok(None)
        }
    }
}

fn looks_like_vanilla_root(v: &VersionJson) -> bool {
    v.downloads
        .as_ref()
        .and_then(|d| d.client.as_ref())
        .is_some_and(|c| !c.url.trim().is_empty())
        || v.asset_index.is_some()
        || v.main_class.trim() == "net.minecraft.client.main.Main"
}

fn resolve_mc(
    state: &mut ScanState,
    version: &str,
    layers: &[LayerInfo],
    manifest: Option<&manifest::InstallManifest>,
    chain_complete: bool,
) -> Option<String> {
    let mut json_values: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for layer in layers {
        let cv = layer.parsed.client_version.trim();
        if !cv.is_empty() && seen.insert(cv.to_string()) {
            json_values.push((layer.rel.clone(), cv.to_string()));
        }
    }
    let mut contradiction = false;
    let mut mc_from_json: Option<String> = None;
    if json_values.len() > 1 {
        contradiction = true;
        let evidence = json_values
            .iter()
            .map(|(rel, v)| format!("{rel} 声明 {v}"))
            .collect::<Vec<_>>()
            .join("；");
        state.push_issue(HealthIssue {
            key: "metadata/mc/contradiction".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Warning,
            kind: HealthKind::VersionMetadata,
            title: title_for(HealthKind::VersionMetadata).into(),
            files: json_values.iter().map(|(rel, _)| rel.clone()).collect(),
            evidence: format!("多个版本层对 Minecraft 版本声明不一致：{}", sanitize_text(&evidence, 220)),
            advice: "核对版本 JSON 的 clientVersion 声明".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
        state.note_incomplete();
    } else if let Some((_, v)) = json_values.first() {
        mc_from_json = Some(v.clone());
    }
    if mc_from_json.is_none() && !contradiction {
        if let Some(root) = layers.last() {
            let inherits = root
                .parsed
                .inherits_from
                .as_deref()
                .unwrap_or("")
                .trim();
            if inherits.is_empty() && looks_like_vanilla_root(&root.parsed) {
                let id = root.parsed.id.trim();
                if !id.is_empty() {
                    mc_from_json = Some(id.to_string());
                }
            }
        }
    }
    if !chain_complete {
        return mc_from_json;
    }

    let manifest_mc = manifest
        .map(|m| m.mc_version.trim().to_string())
        .filter(|s| !s.is_empty());
    match (mc_from_json, manifest_mc) {
        (Some(a), Some(b)) if a != b => {
            let mut files: Vec<String> = layers
                .iter()
                .map(|l| l.rel.clone())
                .take(1)
                .collect();
            files.push(format!("versions/{version}/glaze/install.json"));
            state.push_issue(HealthIssue {
                key: "metadata/mc/manifest-mismatch".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Warning,
                kind: HealthKind::VersionMetadata,
                title: title_for(HealthKind::VersionMetadata).into(),
                files,
                evidence: format!(
                    "版本 JSON 指向 Minecraft {a}，安装清单记录为 {b}，双方矛盾，未自动选择",
                    a = sanitize_text(&a, 60),
                    b = sanitize_text(&b, 60)
                ),
                advice: "重新安装该实例或核对版本 JSON 与安装清单".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            state.note_incomplete();
            None
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) if !contradiction => Some(b),
        _ => None,
    }
}

fn loader_coord(name: &str) -> Option<(&'static str, String)> {
    let parts: Vec<&str> = name.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let raw = parts[2].trim();
    if raw.is_empty() {
        return None;
    }
    let artifact = format!("{}:{}", parts[0], parts[1]);
    let kind = match artifact.as_str() {
        "net.fabricmc:fabric-loader" => "Fabric",
        "org.quiltmc:quilt-loader" => "Quilt",
        "net.minecraftforge:forge" | "net.minecraftforge:fmlloader" => "Forge",
        "net.neoforged:neoforge"
        | "net.neoforged:forge"
        | "net.neoforged:fmlloader" => "NeoForge",
        _ => return None,
    };
    Some((kind, raw.to_string()))
}

fn norm_loader_ver(kind: &str, ver: &str, mc: Option<&str>) -> String {
    let ver = ver.trim();
    if matches!(kind, "Forge" | "NeoForge") {
        if let Some(mc) = mc {
            let prefix = format!("{mc}-");
            if let Some(rest) = ver.strip_prefix(prefix.as_str()) {
                return rest.to_string();
            }
        }
    }
    ver.to_string()
}

fn manifest_loader(manifest: Option<&manifest::InstallManifest>) -> Option<(String, String)> {
    let li = manifest?.loader.as_ref()?;
    let kind = li.kind.trim();
    if kind.is_empty() || kind.eq_ignore_ascii_case("vanilla") {
        return None;
    }
    Some((kind.to_string(), li.version.trim().to_string()))
}

fn resolve_loader(
    state: &mut ScanState,
    version: &str,
    layers: &[LayerInfo],
    merged: Option<&VersionJson>,
    manifest: Option<&manifest::InstallManifest>,
    mc: Option<&str>,
    chain_complete: bool,
) {
    state.summary.loader = None;
    state.summary.loader_version = None;
    state.loader_reliable = false;
    let Some(merged) = merged else {
        return;
    };
    if !chain_complete {
        return;
    }
    let features = launch::launch_features(
        &state.target.window_mode,
        state.target.width,
        state.target.height,
    );
    let mut found: BTreeMap<&'static str, BTreeSet<(String, String)>> = BTreeMap::new();
    for lib in &merged.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        if let Some((kind, ver)) = loader_coord(&lib.name) {
            found
                .entry(kind)
                .or_default()
                .insert((lib.name.clone(), ver));
        }
    }
    let version_rel = layers
        .first()
        .map(|l| l.rel.clone())
        .unwrap_or_else(|| format!("versions/{version}/{version}.json"));
    if found.len() > 1 {
        let kinds: Vec<&str> = found.keys().copied().collect();
        let coords: Vec<String> = found
            .iter()
            .flat_map(|(k, set)| set.iter().map(move |(name, v)| format!("{k}: {name} ({v})")))
            .collect();
        state.push_issue(HealthIssue {
            key: format!("loader/conflict/{}", kinds.join("-").to_lowercase()),
            group: HealthGroup::Conflicts,
            level: HealthLevel::Error,
            kind: HealthKind::LoaderConflict,
            title: title_for(HealthKind::LoaderConflict).into(),
            files: vec![version_rel],
            evidence: format!(
                "生效库同时包含多个互斥加载器声明：{}",
                sanitize_text(&coords.join("；"), 240)
            ),
            advice: "确认实例实际使用的加载器，避免混用多个加载器核心库".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
        state.note_incomplete();
        return;
    }
    if let Some((&kind, versions)) = found.iter().next() {
        let mut normalized: BTreeSet<String> = BTreeSet::new();
        for (_, ver) in versions {
            normalized.insert(norm_loader_ver(kind, ver, mc));
        }
        let loader_version = if normalized.len() == 1 {
            normalized.iter().next().cloned()
        } else {
            let raw = versions
                .iter()
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
                .join("、");
            state.push_issue(HealthIssue {
                key: format!("loader/version-unknown/{}", kind.to_lowercase()),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::MetadataUnknown,
                title: title_for(HealthKind::MetadataUnknown).into(),
                files: vec![version_rel.clone()],
                evidence: format!("同一加载器组件版本不一致：{} {raw}", kind),
                advice: "核对加载器依赖库版本后重新安装加载器".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            state.note_incomplete();
            None
        };
        state.summary.loader = Some(kind.to_string());
        state.summary.loader_version = loader_version.clone();
        state.loader_reliable = true;

        if let Some((mk, mv)) = manifest_loader(manifest) {
            if !mk.eq_ignore_ascii_case(kind) {
                state.push_issue(HealthIssue {
                    key: "metadata/loader/manifest-mismatch".into(),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Warning,
                    kind: HealthKind::VersionMetadata,
                    title: title_for(HealthKind::VersionMetadata).into(),
                    files: vec![version_rel.clone(), format!("versions/{version}/glaze/install.json")],
                    evidence: format!(
                        "生效库声明加载器 {kind}，安装清单记录为 {mk}，双方矛盾，未自动选择",
                        mk = sanitize_text(&mk, 60)
                    ),
                    advice: "核对实例实际加载器并重新安装".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: false,
                });
                state.summary.loader = None;
                state.summary.loader_version = None;
                state.loader_reliable = false;
                state.note_incomplete();
                return;
            }
            if !mv.is_empty() {
                if let Some(lv) = loader_version.as_deref() {
                    if !mv.eq_ignore_ascii_case(lv) {
                        state.push_issue(HealthIssue {
                            key: "metadata/loader/version-mismatch".into(),
                            group: HealthGroup::GameFiles,
                            level: HealthLevel::Warning,
                            kind: HealthKind::MetadataUnknown,
                            title: title_for(HealthKind::MetadataUnknown).into(),
                            files: vec![version_rel.clone(), format!("versions/{version}/glaze/install.json")],
                            evidence: format!(
                                "生效库声明 {kind} {lv}，安装清单记录为 {kind} {mv}，未自动选择",
                                mv = sanitize_text(&mv, 60)
                            ),
                            advice: "核对加载器版本后重新安装".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: false,
                        });
                        state.summary.loader_version = None;
                        state.note_incomplete();
                    }
                }
            }
        }
        return;
    }

    // 没有可靠库坐标：主类/清单只能提供线索
    let main = merged.main_class.trim();
    let main_lower = main.to_lowercase();
    let vanilla_main = main.is_empty() || main_lower == "net.minecraft.client.main.main";
    let clue = if main_lower.contains("quiltmc") {
        Some("Quilt")
    } else if main_lower.contains("fabricmc") {
        Some("Fabric")
    } else if main_lower.contains("bootstraplauncher")
        || main_lower.contains("modlauncher")
        || main_lower.contains("launchwrapper")
        || main_lower.contains("minecraftforge")
        || main_lower.contains("neoforged")
    {
        Some("ambiguous")
    } else if !vanilla_main {
        Some("unknown")
    } else {
        None
    };
    let mut incomplete = false;
    if let Some((mk, _mv)) = manifest_loader(manifest) {
        if vanilla_main {
            state.push_issue(HealthIssue {
                key: "loader/manifest-without-evidence".into(),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Warning,
                kind: HealthKind::VersionMetadata,
                title: title_for(HealthKind::VersionMetadata).into(),
                files: vec![version_rel.clone(), format!("versions/{version}/glaze/install.json")],
                evidence: format!(
                    "安装清单记录加载器 {}，但版本主类为原版且未找到加载器库坐标，无法确认加载器",
                    sanitize_text(&mk, 60)
                ),
                advice: "若实例实际安装过加载器，请重新安装加载器或核对版本 JSON".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            incomplete = true;
        } else if let Some(k) = clue {
            if k != "ambiguous" && k != "unknown" && !k.eq_ignore_ascii_case(&mk) {
                state.push_issue(HealthIssue {
                    key: "loader/clue-manifest-mismatch".into(),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Warning,
                    kind: HealthKind::VersionMetadata,
                    title: title_for(HealthKind::VersionMetadata).into(),
                    files: vec![version_rel.clone(), format!("versions/{version}/glaze/install.json")],
                    evidence: format!(
                        "主类线索指向 {k}，安装清单记录为 {}，双方矛盾，未自动选择",
                        sanitize_text(&mk, 60)
                    ),
                    advice: "核对实例实际加载器".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: false,
                });
            } else {
                push_main_clue_unknown(state, &version_rel, main, clue);
            }
            incomplete = true;
        } else {
            push_main_clue_unknown(state, &version_rel, main, clue);
            incomplete = true;
        }
    } else if !vanilla_main {
        push_main_clue_unknown(state, &version_rel, main, clue);
        incomplete = true;
    }
    if incomplete {
        state.note_incomplete();
    }
}

fn push_main_clue_unknown(
    state: &mut ScanState,
    version_rel: &str,
    main: &str,
    clue: Option<&str>,
) {
    let desc = match clue {
        Some("Fabric") => "主类包名指向 Fabric，但缺少可靠的加载器库坐标，无法确认加载器版本",
        Some("Quilt") => "主类包名指向 Quilt，但缺少可靠的加载器库坐标，无法确认加载器版本",
        Some("ambiguous") => "主类属于启动包装/转换器，可能对应多个加载器，无法确认具体加载器及版本",
        _ => "仅发现自定义主类线索，无法确认加载器及版本",
    };
    state.push_issue(HealthIssue {
        key: format!("loader/main-class-clue/{}", token12(main)),
        group: HealthGroup::GameFiles,
        level: HealthLevel::Unknown,
        kind: HealthKind::MetadataUnknown,
        title: title_for(HealthKind::MetadataUnknown).into(),
        files: vec![version_rel.to_string()],
        evidence: format!(
            "{desc}（mainClass={}）",
            sanitize_text(main, 120)
        ),
        advice: "核对加载器库坐标或重新安装加载器后再判断 Mod 依赖".into(),
        action: HealthAction::None,
        bytes: None,
        shared: false,
    });
}

// ---------------------------------------------------------------------------
// 游戏文件
// ---------------------------------------------------------------------------

fn source_layer_for_lib(layers: &[LayerInfo], lib_name: &str) -> Option<String> {
    layers
        .iter()
        .find(|l| l.parsed.libraries.iter().any(|lib| lib.name == lib_name))
        .map(|l| l.name.clone())
}

pub(super) fn allowed_library_url(url: &str, rel: &str) -> bool {
    let Some((scheme, host, port, userinfo, path, query, fragment)) = parse_https_url(url) else {
        return false;
    };
    if scheme != "https" || userinfo || port.is_some() || query || fragment {
        return false;
    }
    let prefix = match host.as_str() {
        "libraries.minecraft.net" => "",
        "files.minecraftforge.net" => "/maven",
        "maven.minecraftforge.net" | "maven.fabricmc.net" | "maven.quiltmc.org" | "maven.parchmentmc.org" => "",
        "maven.neoforged.net" => "/releases",
        _ => return false,
    };
    path == format!("{prefix}/{rel}")
}

fn coordinate_matches(name: &str, rel: &str) -> bool {
    let parts: Vec<_> = name.split(':').collect();
    (3..=5).contains(&parts.len())
        && parts.iter().all(|p| !p.is_empty() && *p != "." && *p != ".."
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')))
        && validate_rel_path(&Library::maven_path(name)).is_ok_and(|p| p == rel)
}

fn content_hash_path(url: &str, kind: &str, sha: &str, filename: &str) -> bool {
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) { return false; }
    parse_https_url(url).is_some_and(|(_, _, _, _, path, _, _)| {
        let ordinary = format!("/{kind}/{sha}/{filename}");
        path == ordinary || path == format!("/v1{ordinary}")
    })
}

pub(super) fn allowed_client_sha(url: &str, sha: &str) -> bool {
    allowed_client_url(url) && content_hash_path(url, "objects", sha, "client.jar")
}

pub(super) fn allowed_index_sha(url: &str, id: &str, sha: &str) -> bool {
    allowed_asset_index_url(url, id) && content_hash_path(url, "packages", sha, &format!("{id}.json"))
}

pub(super) fn allowed_client_url(url: &str) -> bool {
    let Some((scheme, host, port, userinfo, path, query, fragment)) = parse_https_url(url) else {
        return false;
    };
    if scheme != "https" || userinfo || port.is_some() || query || fragment {
        return false;
    }
    if !matches!(
        host.as_str(),
        "piston-meta.mojang.com" | "piston-data.mojang.com" | "launcher.mojang.com" | "launchermeta.mojang.com"
    ) {
        return false;
    }
    if !path.ends_with("/client.jar") || path.contains("//") {
        return false;
    }
    !path
        .split('/')
        .skip(1)
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

pub(super) fn allowed_asset_index_url(url: &str, id: &str) -> bool {
    let Some((scheme, host, port, userinfo, path, query, fragment)) = parse_https_url(url) else {
        return false;
    };
    if scheme != "https" || userinfo || port.is_some() || query || fragment {
        return false;
    }
    if !matches!(host.as_str(), "piston-meta.mojang.com" | "launchermeta.mojang.com") {
        return false;
    }
    let expected = format!("/{id}.json");
    path.ends_with(&expected)
        && !path.contains("//")
        && !path
            .split('/')
            .skip(1)
            .any(|s| s.is_empty() || s == ".." || s == ".")
}

/// 极简 URL 拆分：只接受绝对 ASCII URL，拒绝 percent 编码、反斜杠、控制字符和空白。
pub(super) type ParsedHttpsUrl = (String, String, Option<u16>, bool, String, bool, bool);

pub(super) fn parse_https_url(url: &str) -> Option<ParsedHttpsUrl> {
    if url.len() > 2048
        || url
            .bytes()
            .any(|b| !(0x21..0x7f).contains(&b) || b == b'\\' || b == b'%')
    {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let (authority, after) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let userinfo = authority.contains('@');
    let host_port = if let Some((_, hp)) = authority.rsplit_once('@') {
        hp
    } else {
        authority
    };
    if host_port.is_empty() || host_port.starts_with(':') {
        return None;
    }
    let (host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
        if h.contains(':') || h.is_empty() {
            return None;
        }
        let port: u16 = p.parse().ok()?;
        (h.to_ascii_lowercase(), Some(port))
    } else {
        (host_port.to_ascii_lowercase(), None)
    };
    if host.is_empty()
        || host
            .bytes()
            .any(|b| !b.is_ascii_alphanumeric() && b != b'.' && b != b'-')
    {
        return None;
    }
    let (path_query, fragment) = match after.find('#') {
        Some(i) => (&after[..i], true),
        None => (after, false),
    };
    let (path, query) = match path_query.find('?') {
        Some(i) => (&path_query[..i], true),
        None => (path_query, false),
    };
    let path = if path.is_empty() { "/" } else { path };
    if !path.starts_with('/') {
        return None;
    }
    Some((
        scheme,
        host,
        port,
        userinfo,
        path.to_string(),
        query,
        fragment,
    ))
}

#[allow(clippy::too_many_arguments)]
// 无来源摘要时仅验证归档可读性和 CRC，不据此允许自动修复。
fn check_jar_crc(path: &std::path::Path, prog: &Progress) -> Result<bool, HealthError> {
    use std::io::Read;
    let Ok((file, _)) = cloning::open_plain_file(path, "依赖库") else { return Ok(false) };
    let Ok(mut zip) = zip::ZipArchive::new(file) else { return Ok(false) };
    if zip.len() > 65_536 {
        return Ok(false);
    }
    let mut budget = 256_u64 * 1024 * 1024;
    let mut buf = [0; 32768];
    let mut has_data = false;
    for index in 0..zip.len() {
        let Ok(mut entry) = zip.by_index(index) else { return Ok(false) };
        let mut remaining = entry.size();
        if remaining > budget {
            return Ok(false);
        }
        loop {
            if prog.cancelled() {
                return Err(HealthError::Cancelled);
            }
            let Ok(n) = entry.read(&mut buf) else { return Ok(false) };
            if n == 0 {
                break;
            }
            let Some(left) = remaining.checked_sub(n as u64) else { return Ok(false) };
            remaining = left;
            budget -= n as u64;
            has_data |= entry.is_file();
        }
        if remaining != 0 {
            return Ok(false);
        }
    }
    Ok(has_data)
}

fn check_file(
    state: &mut ScanState,
    prog: &Progress,
    expect: FileExpect,
) -> Result<(), HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    let rel = expect.rel.clone();
    let inspect = match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
        Ok(v) => v,
        Err(e) => {
            state.push_issue(HealthIssue {
                key: format!("unsafe/file/{}", token12(&rel)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![rel],
                evidence: sanitize_text(&e, 200),
                advice: "检查该路径是否被符号链接/联接点替换；已禁止自动补全".into(),
                action: HealthAction::None,
                bytes: None,
                shared: expect.shared,
            });
            state.note_incomplete();
            return Ok(());
        }
    };
    state.summary.files_checked = state.summary.files_checked.saturating_add(1);
    if !inspect.exists {
        let lower = rel.to_ascii_lowercase();
        let conflict_path = state.repair_rel_keys.contains_key(&lower);
        let eligible = if conflict_path { None } else { expect.eligible };
        let use_repair = eligible.is_some();
        let (action, advice) = if use_repair {
            (
                HealthAction::DownloadMissing,
                "下载并校验该文件".to_string(),
            )
        } else if conflict_path {
            (
                HealthAction::None,
                "同一目标存在冲突声明，已禁止自动补全，请重新安装版本".to_string(),
            )
        } else {
            (
                HealthAction::None,
                "缺少可靠的下载声明或来源，无法自动补全，请重新安装版本".to_string(),
            )
        };
        let mut evidence = format!("{}，但目标文件不存在", expect.source_desc);
        if let HashDecl::Invalid = &expect.sha1 {
            evidence.push_str("；声明中的 SHA1 非法");
        }
        if expect.size.is_none_or(|n| n == 0) {
            evidence.push_str("；声明未提供大于零的可靠大小");
        }
        let key = state.push_issue(HealthIssue {
            key: format!("file/missing/{}", rel),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Error,
            kind: HealthKind::FileMissing,
            title: title_for(HealthKind::FileMissing).into(),
            files: vec![rel.clone()],
            evidence,
            advice,
            action,
            bytes: expect.size.filter(|&n| n > 0),
            shared: expect.shared,
        });
        if let Some(repair) = eligible {
            state.repair_rel_keys.insert(lower, key.clone());
            state.targets.push(RepairTarget {
                key,
                rel,
                bytes: repair.bytes,
                sha1: repair.sha1,
                official_url: repair.official_url,
                shared: expect.shared,
                parents: inspect.parents,
            });
        }
        return Ok(());
    }

    let path = join_rel(&state.root_path, &rel);
    let (len, actual_sha1, _id, _links) = match digest_sha1_stream(&path, "游戏文件", prog) {
        Ok(v) => v,
        Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
        Err(PlainErr::Link(m)) | Err(PlainErr::Other(m)) => {
            state.push_issue(HealthIssue {
                key: format!("unsafe/file/{}", token12(&rel)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![rel],
                evidence: sanitize_text(&m, 200),
                advice: "检查该文件类型与路径安全".into(),
                action: HealthAction::None,
                bytes: None,
                shared: expect.shared,
            });
            state.note_incomplete();
            return Ok(());
        }
        Err(PlainErr::Missing(m)) => {
            state.push_issue(HealthIssue {
                key: format!("file/missing/{}", rel),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::FileMissing,
                title: title_for(HealthKind::FileMissing).into(),
                files: vec![rel],
                evidence: format!("{}，但读取时文件已消失：{}", expect.source_desc, sanitize_text(&m, 120)),
                advice: "重新检查并以最新结果为准".into(),
                action: HealthAction::None,
                bytes: expect.size.filter(|&n| n > 0),
                shared: expect.shared,
            });
            return Ok(());
        }
        Err(PlainErr::TooLarge(m)) => {
            state.push_issue(HealthIssue {
                key: format!("file/unknown/{}", token12(&rel)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::FileUnknown,
                title: title_for(HealthKind::FileUnknown).into(),
                files: vec![rel],
                evidence: sanitize_text(&m, 200),
                advice: "检查文件是否异常过大".into(),
                action: HealthAction::None,
                bytes: None,
                shared: expect.shared,
            });
            state.note_incomplete();
            return Ok(());
        }
    };

    let declared_size = expect.size.filter(|&n| n > 0);
    if let Some(n) = declared_size {
        if n != len {
            state.push_issue(HealthIssue {
                key: format!("file/damaged/{}", rel),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::FileDamaged,
                title: title_for(HealthKind::FileDamaged).into(),
                files: vec![rel],
                evidence: format!(
                    "{}，声明大小 {n} 字节，实际大小 {len} 字节",
                    expect.source_desc
                ),
                advice: "首版不覆盖已存在的损坏文件；请重新安装该版本".into(),
                action: HealthAction::None,
                bytes: Some(n),
                shared: expect.shared,
            });
            return Ok(());
        }
    }
    match &expect.sha1 {
        HashDecl::Valid(expected) => {
            if !actual_sha1.eq_ignore_ascii_case(expected) {
                state.push_issue(HealthIssue {
                    key: format!("file/damaged/{}", rel),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::FileDamaged,
                    title: title_for(HealthKind::FileDamaged).into(),
                    files: vec![rel],
                    evidence: format!(
                        "{}，SHA1 不匹配：声明 {expected}，实际 {actual_sha1}",
                        expect.source_desc
                    ),
                    advice: "首版不覆盖已存在的损坏文件；请重新安装该版本".into(),
                    action: HealthAction::None,
                    bytes: Some(declared_size.unwrap_or(len)),
                    shared: expect.shared,
                });
            }
        }
        HashDecl::Invalid => {
            state.push_issue(HealthIssue {
                key: format!("file/unknown/{}", token12(&rel)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::FileUnknown,
                title: title_for(HealthKind::FileUnknown).into(),
                files: vec![rel],
                evidence: format!(
                    "{}，声明中的 SHA1 非法，无法校验内容；仅确认文件存在（{len} 字节）",
                    expect.source_desc
                ),
                advice: "核对版本或索引中的摘要声明".into(),
                action: HealthAction::None,
                bytes: Some(len),
                shared: expect.shared,
            });
            state.note_incomplete();
        }
        HashDecl::Absent => {
            if rel.starts_with("libraries/") && rel.ends_with(".jar") {
                let passed = check_jar_crc(&path, prog)?;
                state.push_issue(HealthIssue {
                    key: format!("file/unknown/{}", token12(&rel)),
                    group: HealthGroup::GameFiles,
                    level: if passed { HealthLevel::Info } else { HealthLevel::Unknown },
                    kind: HealthKind::FileUnknown,
                    title: if passed { "依赖库 CRC 校验通过" } else { "依赖库归档校验未通过" }.into(),
                    files: vec![rel],
                    evidence: if passed {
                        format!("JAR 条目可读，解压大小与 CRC 一致（文件 {len} 字节）。版本未提供 SHA1，无法核对来源。")
                    } else {
                        "未提供 SHA1，归档为空、读取失败、校验异常或超出检查上限".into()
                    },
                    advice: if passed { "无需处理" } else { "请核对依赖库文件及来源" }.into(),
                    action: HealthAction::None,
                    bytes: Some(len),
                    shared: expect.shared,
                });
            } else if declared_size.is_some() {
                state.push_issue(HealthIssue {
                    key: format!("file/unknown/{}", token12(&rel)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Info,
                    kind: HealthKind::FileUnknown,
                    title: title_for(HealthKind::FileUnknown).into(),
                    files: vec![rel],
                    evidence: format!(
                        "{}，文件存在且大小一致（{len} 字节），声明未提供有效 SHA1，仅检查大小",
                        expect.source_desc
                    ),
                    advice: "如需确认内容完整性，请核对来源摘要".into(),
                    action: HealthAction::None,
                    bytes: Some(len),
                    shared: expect.shared,
                });
            } else {
                state.push_issue(HealthIssue {
                    key: format!("file/unknown/{}", token12(&rel)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::FileUnknown,
                    title: title_for(HealthKind::FileUnknown).into(),
                    files: vec![rel],
                    evidence: format!(
                        "{}，文件存在（{len} 字节），未提供有效哈希或大小，仅确认存在，无法确认内容完整性",
                        expect.source_desc
                    ),
                    advice: "核对版本声明或重新安装该版本".into(),
                    action: HealthAction::None,
                    bytes: Some(len),
                    shared: expect.shared,
                });
            }
        }
    }
    Ok(())
}

fn same_decl(a: &LibEntry, b: &LibEntry) -> bool {
    a.rel == b.rel
        && a.artifact.sha1.as_deref().map(|s| s.trim().to_ascii_lowercase())
            == b.artifact.sha1.as_deref().map(|s| s.trim().to_ascii_lowercase())
        && a.artifact.size == b.artifact.size
        && a.artifact.url == b.artifact.url
}

fn scan_game_files(
    state: &mut ScanState,
    version: &str,
    layers: &[LayerInfo],
    merged: &VersionJson,
    mc: Option<&str>,
    prog: &Progress,
) -> Result<(), HealthError> {
    // 规则限制提示
    let has_os_version = merged.libraries.iter().any(|lib| {
        lib.rules.iter().any(|r| {
            r.os.as_ref()
                .and_then(|o| o.version.as_ref())
                .is_some_and(|v| !v.trim().is_empty())
        })
    });
    if has_os_version {
        let rel = layers
            .first()
            .map(|l| l.rel.clone())
            .unwrap_or_else(|| format!("versions/{version}/{version}.json"));
        state.push_issue(HealthIssue {
            key: "scan/rules-os-version".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Unknown,
            kind: HealthKind::ScanIncomplete,
            title: title_for(HealthKind::ScanIncomplete).into(),
            files: vec![rel],
            evidence: "部分依赖库规则包含 os.version，当前启动器规则模型不判断该条件，结果可能不完整".into(),
            advice: "如需精确判断请核对平台规则".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
        state.note_incomplete();
    }

    scan_client_jar(state, version, layers, prog)?;

    let features = launch::launch_features(
        &state.target.window_mode,
        state.target.width,
        state.target.height,
    );
    let mut cp_keys: Vec<String> = Vec::new();
    let mut entries: Vec<LibEntry> = Vec::new();
    for lib in &merged.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        let Some(art) = lib.artifact() else {
            continue;
        };
        let rel_raw = art
            .path
            .clone()
            .unwrap_or_else(|| Library::maven_path(&lib.name));
        let maven_rel = match validate_rel_path(&rel_raw) {
            Ok(v) => v,
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: format!("unsafe/library-path/{}", token12(&lib.name)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![if rel_raw.trim().is_empty() {
                        "版本 JSON：libraries".to_string()
                    } else {
                        sanitize_text(&rel_raw, 120)
                    }],
                    evidence: format!(
                        "依赖库 {} 的路径声明不安全：{}",
                        sanitize_text(&lib.name, 100),
                        sanitize_text(&e, 100)
                    ),
                    advice: "核对版本 JSON 中的库路径声明".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
                state.note_incomplete();
                continue;
            }
        };
        let rel = format!("libraries/{maven_rel}");
        let key = launch::dep_key(&lib.name);
        let layer = source_layer_for_lib(layers, &lib.name);
        let entry = LibEntry {
            lib_name: lib.name.clone(),
            maven_rel,
            rel,
            artifact: art,
            layer,
        };
        match cp_keys.iter().position(|k| *k == key) {
            Some(i) => entries[i] = entry,
            None => {
                cp_keys.push(key);
                entries.push(entry);
            }
        }
    }

    let mut unique: Vec<LibEntry> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut conflicts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in entries {
        let lower = entry.rel.to_ascii_lowercase();
        if let Some(&idx) = seen.get(&lower) {
            let first = &unique[idx];
            if same_decl(first, &entry) {
                continue;
            }
            let lines = conflicts.entry(lower.clone()).or_insert_with(|| {
                vec![format!(
                    "{}（{}；sha1={:?}；size={:?}；url={}）",
                    first.rel,
                    first.lib_name,
                    first.artifact.sha1,
                    first.artifact.size,
                    sanitize_text(&first.artifact.url, 120)
                )]
            });
            lines.push(format!(
                "{}（{}；sha1={:?}；size={:?}；url={}）",
                entry.rel,
                entry.lib_name,
                entry.artifact.sha1,
                entry.artifact.size,
                sanitize_text(&entry.artifact.url, 120)
            ));
        } else {
            seen.insert(lower, unique.len());
            unique.push(entry);
        }
    }
    for (lower, lines) in conflicts {
        let rel = unique
            .iter()
            .find(|e| e.rel.to_ascii_lowercase() == lower)
            .map(|e| e.rel.clone())
            .unwrap_or_else(|| lower.clone());
        state.repair_rel_keys.insert(lower, String::new());
        state.push_issue(HealthIssue {
            key: format!("conflict/declaration/{}", token12(&rel)),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Warning,
            kind: HealthKind::FileUnknown,
            title: title_for(HealthKind::FileUnknown).into(),
            files: vec![rel],
            evidence: format!(
                "同一目标路径存在冲突声明，已停止自动修复：{}",
                sanitize_text(&lines.join("；"), 260)
            ),
            advice: "核对并重新安装版本，避免同一路径被不同声明覆盖".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
        state.note_incomplete();
    }

    for entry in unique {
        let art = &entry.artifact;
        let sha_decl = parse_hash_decl(art.sha1.as_deref());
        let size = art.size;
        let eligible = match (&sha_decl, size, coordinate_matches(&entry.lib_name, &entry.maven_rel) && allowed_library_url(&art.url, &entry.maven_rel)) {
            (HashDecl::Valid(h), Some(n), true) if n > 0 => Some(RepairDecl {
                official_url: art.url.clone(),
                sha1: h.clone(),
                bytes: n,
            }),
            _ => None,
        };
        let source_desc = match &entry.layer {
            Some(layer) if layer.as_str() != version => format!(
                "版本继承层 {layer} 的依赖库 {} 声明（{}）",
                sanitize_text(&entry.lib_name, 100),
                entry.rel
            ),
            Some(_) => format!(
                "版本依赖库 {} 声明（{}）",
                sanitize_text(&entry.lib_name, 100),
                entry.rel
            ),
            None => format!(
                "合并版本 JSON 的依赖库 {} 声明（{}）",
                sanitize_text(&entry.lib_name, 100),
                entry.rel
            ),
        };
        let expect = FileExpect {
            rel: entry.rel,
            sha1: sha_decl,
            size,
            source_desc,
            shared: true,
            eligible,
        };
        check_file(state, prog, expect)?;
    }

    scan_assets(state, version, layers, merged, mc, prog)?;

    // 旧式 natives：仅给出可识别的缺失线索
    let has_natives = merged.libraries.iter().any(|lib| {
        rules_allow(&lib.rules, &features) && lib.native_classifier().is_some()
    });
    if has_natives {
        let rel = format!("versions/{version}/natives");
        match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: format!("unsafe/natives/{}", token12(version)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&e, 200),
                    advice: "检查实例 natives 路径安全".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: false,
                });
                state.note_incomplete();
            }
            Ok(inspect) => {
                if !inspect.exists {
                    state.push_issue(HealthIssue {
                        key: format!("file/missing/{}", rel),
                        group: HealthGroup::GameFiles,
                        level: HealthLevel::Warning,
                        kind: HealthKind::FileMissing,
                        title: title_for(HealthKind::FileMissing).into(),
                        files: vec![rel],
                        evidence: "版本声明了旧式 natives 库，但实例 natives 目录不存在（首版仅建议）".into(),
                        advice: "启动游戏或使用原有修复入口解压本地库".into(),
                        action: HealthAction::None,
                        bytes: None,
                        shared: false,
                    });
                } else {
                    let path = join_rel(&state.root_path, &rel);
                    match cloning::open_plain_dir_locked(&path, "natives 目录") {
                        Ok((_h, _id, _canon)) => {
                            let empty = fs::read_dir(&path)
                                .map(|mut rd| rd.next().is_none())
                                .unwrap_or(true);
                            if empty {
                                state.push_issue(HealthIssue {
                                    key: format!("file/unknown/{}", token12(&rel)),
                                    group: HealthGroup::GameFiles,
                                    level: HealthLevel::Unknown,
                                    kind: HealthKind::FileUnknown,
                                    title: title_for(HealthKind::FileUnknown).into(),
                                    files: vec![rel],
                                    evidence: "版本声明了旧式 natives 库，实例 natives 目录存在但为空，无法确认已解压内容（首版仅建议）".into(),
                                    advice: "如启动失败，请使用原有修复入口重新解压本地库".into(),
                                    action: HealthAction::None,
                                    bytes: None,
                                    shared: false,
                                });
                            }
                        }
                        Err(_) => {
                            state.push_issue(HealthIssue {
                                key: format!("unsafe/natives/{}", token12(version)),
                                group: HealthGroup::GameFiles,
                                level: HealthLevel::Error,
                                kind: HealthKind::UnsafePath,
                                title: title_for(HealthKind::UnsafePath).into(),
                                files: vec![rel],
                                evidence: "实例 natives 路径不是安全的目录".into(),
                                advice: "检查实例目录中的 natives 路径".into(),
                                action: HealthAction::None,
                                bytes: None,
                                shared: false,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn scan_client_jar(
    state: &mut ScanState,
    version: &str,
    layers: &[LayerInfo],
    prog: &Progress,
) -> Result<(), HealthError> {
    if layers.is_empty() {
        return Ok(());
    }
    let mut chosen: Option<(usize, &LayerInfo, TargetInspect)> = None;
    for (idx, layer) in layers.iter().enumerate() {
        if idx >= LAUNCH_JAR_DEPTH {
            break;
        }
        let rel = format!("versions/{}/{}.jar", layer.name, layer.name);
        match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
            Ok(inspect) => {
                if inspect.exists {
                    chosen = Some((idx, layer, inspect));
                    break;
                }
            }
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: format!("unsafe/client-jar/{}", token12(&layer.name)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![rel],
                    evidence: format!(
                        "客户端 jar 路径不安全：{}",
                        sanitize_text(&e, 180)
                    ),
                    advice: "检查版本目录中的 jar 路径与链接".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: layer.name.as_str() != version,
                });
                state.note_incomplete();
                return Ok(());
            }
        }
    }

    if chosen.is_none() && layers.len() > LAUNCH_JAR_DEPTH {
        let rel = format!("versions/{version}/{version}.json");
        state.push_issue(HealthIssue {
            key: "metadata/launch-depth".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Unknown,
            kind: HealthKind::ScanIncomplete,
            title: title_for(HealthKind::ScanIncomplete).into(),
            files: vec![rel],
            evidence: format!(
                "继承链共 {} 层，超过启动器查找客户端 jar 的 {LAUNCH_JAR_DEPTH} 层限制，前 {LAUNCH_JAR_DEPTH} 层均未找到客户端 jar",
                layers.len()
            ),
            advice: "减少继承层数或把客户端 jar 放到前 8 层版本目录".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
        state.note_incomplete();
        return Ok(());
    }

    if let Some((_idx, layer, _inspect)) = chosen {
        let rel = format!("versions/{}/{}.jar", layer.name, layer.name);
        let client = layer
            .parsed
            .downloads
            .as_ref()
            .and_then(|d| d.client.as_ref());
        let (sha_decl, size, source_desc) = match client {
            Some(c) => (
                parse_hash_decl(c.sha1.as_deref()),
                c.size,
                format!("版本层 {} 的 downloads.client 声明", layer.name),
            ),
            None => (
                HashDecl::Absent,
                None,
                format!("版本层 {} 的客户端 jar（该层未声明下载摘要）", layer.name),
            ),
        };
        let expect = FileExpect {
            rel,
            sha1: sha_decl,
            size,
            source_desc,
            shared: layer.name.as_str() != version,
            eligible: None,
        };
        return check_file(state, prog, expect);
    }

    // 任何层都没有客户端 jar：按声明找目标
    let declared = layers.iter().find_map(|layer| {
        layer
            .parsed
            .downloads
            .as_ref()
            .and_then(|d| d.client.as_ref())
            .filter(|c| !c.url.trim().is_empty())
            .map(|c| (layer, c))
    });
    let inherited = declared.as_ref().is_some_and(|(layer, _)| layer.name != version);
    let (rel, sha_decl, size, source_desc, eligible) = match declared {
        Some((layer, c)) => {
            let rel = format!("versions/{}/{}.jar", layer.name, layer.name);
            let sha_decl = parse_hash_decl(c.sha1.as_deref());
            let eligible = match (&sha_decl, c.size) {
                (HashDecl::Valid(h), Some(n)) if n > 0 && allowed_client_sha(&c.url, h) => Some(RepairDecl {
                    official_url: c.url.clone(),
                    sha1: h.clone(),
                    bytes: n,
                }),
                _ => None,
            };
            (
                rel,
                sha_decl,
                c.size,
                format!("版本层 {} 的 downloads.client 声明", layer.name),
                eligible,
            )
        }
        None => {
            let rel = format!("versions/{version}/{version}.jar");
            (
                rel,
                HashDecl::Absent,
                None,
                "按下启动器查找顺序未找到任一版本层客户端 jar，且没有可靠的下载声明".to_string(),
                None,
            )
        }
    };
    let expect = FileExpect {
        rel,
        sha1: sha_decl,
        size,
        source_desc,
        shared: inherited,
        eligible,
    };
    check_file(state, prog, expect)
}

fn scan_assets(
    state: &mut ScanState,
    version: &str,
    layers: &[LayerInfo],
    merged: &VersionJson,
    _mc: Option<&str>,
    prog: &Progress,
) -> Result<(), HealthError> {
    let version_rel = layers
        .first()
        .map(|l| l.rel.clone())
        .unwrap_or_else(|| format!("versions/{version}/{version}.json"));

    // log4j 配置（首版仅建议）
    if let Some(client) = merged
        .logging
        .as_ref()
        .and_then(|l| l.client.as_ref())
        .filter(|c| !c.file.url.trim().is_empty())
    {
        let name = client
            .file
            .path
            .clone()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| format!("{version}.xml"));
        match validate_rel_path(name.trim()) {
            Ok(name_rel) => {
                let rel = format!("assets/log_configs/{name_rel}");
                let expect = FileExpect {
                    rel,
                    sha1: parse_hash_decl(client.file.sha1.as_deref()),
                    size: client.file.size,
                    source_desc: "版本 JSON 的 logging.client.file 声明".into(),
                    shared: true,
                    eligible: None,
                };
                check_file(state, prog, expect)?;
            }
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: format!("unsafe/log4j-path/{}", token12(&name)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![version_rel.clone()],
                    evidence: format!(
                        "logging.client.file.path 不安全（{}）：{}",
                        sanitize_text(&name, 80),
                        sanitize_text(&e, 80)
                    ),
                    advice: "核对版本 JSON 中的日志配置路径".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
                state.note_incomplete();
            }
        }
    }

    let assets_id = merged.assets.trim();
    if !assets_id.is_empty() {
        if let Err(e) = crate::mc::modpack::missing::validate_segment(assets_id) {
            state.push_issue(HealthIssue {
                key: format!("unsafe/assets-id/{}", token12(assets_id)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![version_rel.clone()],
                evidence: format!(
                    "资源索引 ID 不安全（{}）：{}",
                    sanitize_text(assets_id, 60),
                    sanitize_text(&e, 80)
                ),
                advice: "核对版本 JSON 的 assets 字段".into(),
                action: HealthAction::None,
                bytes: None,
                shared: true,
            });
            state.note_incomplete();
            return Ok(());
        }
    }
    let Some(index_ref) = merged.asset_index.as_ref() else {
        return Ok(());
    };
    let index_id = index_ref.id.trim();
    if index_id.is_empty() {
        state.push_issue(HealthIssue {
            key: "metadata/asset-index-id/missing".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Error,
            kind: HealthKind::VersionMetadata,
            title: title_for(HealthKind::VersionMetadata).into(),
            files: vec![version_rel.clone()],
            evidence: "assetIndex.id 为空，无法定位资源索引".into(),
            advice: "核对版本 JSON 的 assetIndex 声明".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
        state.note_incomplete();
        return Ok(());
    }
    if let Err(e) = crate::mc::modpack::missing::validate_segment(index_id) {
        state.push_issue(HealthIssue {
            key: format!("unsafe/asset-index-id/{}", token12(index_id)),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Error,
            kind: HealthKind::UnsafePath,
            title: title_for(HealthKind::UnsafePath).into(),
            files: vec![version_rel.clone()],
            evidence: format!(
                "资源索引 ID 不安全（{}）：{}",
                sanitize_text(index_id, 60),
                sanitize_text(&e, 80)
            ),
            advice: "核对版本 JSON 的 assetIndex.id 字段".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
        state.note_incomplete();
        return Ok(());
    }
    if assets_id != index_id {
        state.push_issue(HealthIssue {
            key: "metadata/assets-index-mismatch".into(),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Warning,
            kind: HealthKind::VersionMetadata,
            title: title_for(HealthKind::VersionMetadata).into(),
            files: vec![version_rel.clone()],
            evidence: format!(
                "版本 assets 字段为 {}，assetIndex.id 为 {}，两者不一致；已禁止自动修复关联资源对象",
                if assets_id.is_empty() { "（空）" } else { assets_id },
                sanitize_text(index_id, 60)
            ),
            advice: "核对版本 JSON 后重新安装".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
        state.note_incomplete();
        return Ok(());
    }

    let index_rel = format!("assets/indexes/{index_id}.json");
    let inspect = match inspect_rel_target(&state.root_path, &state.root_canonical, &index_rel) {
        Ok(v) => v,
        Err(e) => {
            state.asset_index = PlanFileSnap {
                rel: index_rel.clone(),
                state: PathSnap::Unsafe,
            };
            state.push_issue(HealthIssue {
                key: format!("unsafe/asset-index/{}", token12(index_id)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::UnsafePath,
                title: title_for(HealthKind::UnsafePath).into(),
                files: vec![index_rel.clone()],
                evidence: sanitize_text(&e, 200),
                advice: "检查资源索引路径是否包含链接或越界别名".into(),
                action: HealthAction::None,
                bytes: None,
                shared: true,
            });
            state.push_objects_unchecked(index_id, "资源索引路径不安全，资源对象未检查");
            state.note_incomplete();
            return Ok(());
        }
    };

    if !inspect.exists {
        state.asset_index = PlanFileSnap {
            rel: index_rel.clone(),
            state: PathSnap::Missing,
        };
        let sha_decl = parse_hash_decl(index_ref.sha1.as_deref());
        let eligible = match (&sha_decl, index_ref.size) {
            (HashDecl::Valid(h), Some(n)) if n > 0 && allowed_index_sha(&index_ref.url, index_id, h) => Some(RepairDecl {
                official_url: index_ref.url.clone(),
                sha1: h.clone(),
                bytes: n,
            }),
            _ => None,
        };
        state.summary.files_checked = state.summary.files_checked.saturating_add(1);
        let use_repair = eligible.is_some();
        let key = state.push_issue(HealthIssue {
            key: format!("file/missing/{index_rel}"),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Error,
            kind: HealthKind::FileMissing,
            title: title_for(HealthKind::FileMissing).into(),
            files: vec![index_rel.clone()],
            evidence: format!(
                "版本 assetIndex.id={} 声明资源索引（{}），但目标文件不存在",
                sanitize_text(index_id, 60),
                index_rel
            ),
            advice: if use_repair {
                "下载并校验资源索引".into()
            } else {
                "资源索引缺少可靠 HTTPS 官方来源或摘要，无法自动补全".into()
            },
            action: if use_repair {
                HealthAction::DownloadMissing
            } else {
                HealthAction::None
            },
            bytes: index_ref.size.filter(|&n| n > 0),
            shared: true,
        });
        if use_repair {
            if let Some(repair) = eligible {
                let lower = index_rel.to_ascii_lowercase();
                state.repair_rel_keys.insert(lower, key.clone());
                state.targets.push(RepairTarget {
                    key,
                    rel: index_rel,
                    bytes: repair.bytes,
                    sha1: repair.sha1,
                    official_url: repair.official_url,
                    shared: true,
                    parents: inspect.parents,
                });
            }
        }
        state.push_objects_unchecked(index_id, "资源索引缺失，资源对象未检查");
        state.note_incomplete();
        return Ok(());
    }

    let index_path = join_rel(&state.root_path, &index_rel);
    let (bytes, snap) = match read_plain_limited(&index_path, "资源索引", MAX_ASSET_INDEX, prog) {
        Ok(v) => v,
        Err(PlainErr::Cancelled) => return Err(HealthError::Cancelled),
        Err(e) => {
            let reason = match e {
                PlainErr::Link(m) | PlainErr::Missing(m) | PlainErr::TooLarge(m) | PlainErr::Other(m) => m,
                PlainErr::Cancelled => unreachable!(),
            };
            state.asset_index = PlanFileSnap {
                rel: index_rel.clone(),
                state: PathSnap::Unsafe,
            };
            state.push_issue(HealthIssue {
                key: format!("unsafe/asset-index/{}", token12(index_id)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::FileUnknown,
                title: title_for(HealthKind::FileUnknown).into(),
                files: vec![index_rel.clone()],
                evidence: sanitize_text(&reason, 200),
                advice: "资源索引无法安全读取，请重新检查或重新安装".into(),
                action: HealthAction::None,
                bytes: None,
                shared: true,
            });
            state.push_objects_unchecked(index_id, "资源索引无法读取，资源对象未检查");
            state.note_incomplete();
            return Ok(());
        }
    };
    state.asset_index = PlanFileSnap {
        rel: index_rel.clone(),
        state: PathSnap::Present(snap),
    };
    state.summary.files_checked = state.summary.files_checked.saturating_add(1);
    let sha_decl = parse_hash_decl(index_ref.sha1.as_deref());
    let declared_size = index_ref.size.filter(|&n| n > 0);
    let len = bytes.len() as u64;
    let actual_sha1 = sha1_hex(&bytes);
    let mut index_trusted = false;
    let sha_ok = match &sha_decl {
        HashDecl::Valid(expected) => actual_sha1.eq_ignore_ascii_case(expected),
        _ => true,
    };
    let size_ok = declared_size.is_none_or(|n| n == len);
    if !sha_ok || !size_ok {
        let evidence = if !size_ok {
            format!(
                "资源索引声明大小 {} 字节，实际 {len} 字节",
                declared_size.unwrap_or(0)
            )
        } else if let HashDecl::Valid(expected) = &sha_decl {
            format!("资源索引 SHA1 不匹配：声明 {expected}，实际 {actual_sha1}")
        } else {
            "资源索引声明无效".into()
        };
        state.push_issue(HealthIssue {
            key: format!("file/damaged/{index_rel}"),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Error,
            kind: HealthKind::FileDamaged,
            title: title_for(HealthKind::FileDamaged).into(),
            files: vec![index_rel.clone()],
            evidence,
            advice: "首版不覆盖已存在的损坏资源索引；请重新安装该版本".into(),
            action: HealthAction::None,
            bytes: declared_size.or(Some(len)),
            shared: true,
        });
        state.push_objects_unchecked(index_id, "资源索引校验失败，资源对象未检查");
        state.note_incomplete();
        return Ok(());
    }
    match &sha_decl {
        HashDecl::Valid(_) => index_trusted = true,
        HashDecl::Invalid => {
            state.push_issue(HealthIssue {
                key: format!("file/unknown/{}", token12(&index_rel)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Unknown,
                kind: HealthKind::FileUnknown,
                title: title_for(HealthKind::FileUnknown).into(),
                files: vec![index_rel.clone()],
                evidence: format!(
                    "资源索引声明中的 SHA1 非法，无法校验内容；仅确认文件存在（{len} 字节），资源对象不自动补全"
                ),
                advice: "核对版本 JSON 中的资源索引摘要声明".into(),
                action: HealthAction::None,
                bytes: Some(len),
                shared: true,
            });
            state.note_incomplete();
        }
        HashDecl::Absent => {
            if declared_size.is_some() {
                state.push_issue(HealthIssue {
                    key: format!("file/unknown/{}", token12(&index_rel)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Info,
                    kind: HealthKind::FileUnknown,
                    title: title_for(HealthKind::FileUnknown).into(),
                    files: vec![index_rel.clone()],
                    evidence: format!(
                        "资源索引文件存在且大小一致（{len} 字节），声明未提供有效 SHA1，仅检查大小；资源对象不自动补全"
                    ),
                    advice: "核对资源索引摘要声明".into(),
                    action: HealthAction::None,
                    bytes: Some(len),
                    shared: true,
                });
            } else {
                state.push_issue(HealthIssue {
                    key: format!("file/unknown/{}", token12(&index_rel)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Unknown,
                    kind: HealthKind::FileUnknown,
                    title: title_for(HealthKind::FileUnknown).into(),
                    files: vec![index_rel.clone()],
                    evidence: format!(
                        "资源索引文件存在（{len} 字节），声明未提供有效哈希或大小，仅确认存在；资源对象不自动补全"
                    ),
                    advice: "核对资源索引摘要声明".into(),
                    action: HealthAction::None,
                    bytes: Some(len),
                    shared: true,
                });
            }
        }
    }

    let data: AssetIndexFile = match serde_json::from_slice(&bytes) {
        Ok(d) => d,
        Err(e) => {
            state.push_issue(HealthIssue {
                key: format!("file/damaged/parse-index/{}", token12(index_id)),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Error,
                kind: HealthKind::FileDamaged,
                title: title_for(HealthKind::FileDamaged).into(),
                files: vec![index_rel.clone()],
                evidence: format!("资源索引无法解析：{}", sanitize_text(&e.to_string(), 160)),
                advice: "重新安装该版本以恢复有效的资源索引".into(),
                action: HealthAction::None,
                bytes: Some(len),
                shared: true,
            });
            state.push_objects_unchecked(index_id, "资源索引无法解析，资源对象未检查");
            state.note_incomplete();
            return Ok(());
        }
    };

    let mut groups: BTreeMap<String, (BTreeSet<u64>, Vec<String>)> = BTreeMap::new();
    let mut invalid: Vec<(String, String)> = Vec::new();
    let mut names: Vec<(&String, &AssetObject)> = data.objects.iter().collect();
    names.sort_by(|a, b| a.0.cmp(b.0));
    for (name, obj) in names {
        match normalize_sha1(&obj.hash) {
            Some(h) => {
                let group = groups.entry(h).or_default();
                group.0.insert(obj.size);
                group.1.push(name.clone());
            }
            None => invalid.push((name.clone(), obj.hash.clone())),
        }
    }
    for (name, hash) in invalid {
        state.push_issue(HealthIssue {
            key: format!("assets/object-invalid/{}", token12(&format!("{name}|{hash}"))),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Unknown,
            kind: HealthKind::FileUnknown,
            title: title_for(HealthKind::FileUnknown).into(),
            files: vec![index_rel.clone()],
            evidence: format!(
                "资源索引条目 {} 的哈希不是 40 位十六进制：{}",
                sanitize_text(&name, 80),
                sanitize_text(&hash, 80)
            ),
            advice: "核对资源索引内容".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
        state.note_incomplete();
    }
    for (hash, (sizes, names)) in groups {
        let rel = format!("assets/objects/{}/{}", &hash[..2], hash);
        if sizes.len() > 1 {
            state.push_issue(HealthIssue {
                key: format!("assets/object-conflict/{hash}"),
                group: HealthGroup::GameFiles,
                level: HealthLevel::Warning,
                kind: HealthKind::FileUnknown,
                title: title_for(HealthKind::FileUnknown).into(),
                files: vec![rel],
                evidence: format!(
                    "相同资源哈希 {hash} 被声明为多个不同大小（{}），已停止自动修复",
                    sizes.iter().map(|n| n.to_string()).collect::<Vec<_>>().join("、")
                ),
                advice: "核对资源索引内容或重新安装".into(),
                action: HealthAction::None,
                bytes: None,
                shared: true,
            });
            state.note_incomplete();
            continue;
        }
        let size = sizes.iter().next().copied().unwrap_or(0);
        let official_url = format!(
            "https://resources.download.minecraft.net/{}/{}",
            &hash[..2],
            hash
        );
        let eligible = if index_trusted && size > 0 {
            Some(RepairDecl {
                official_url,
                sha1: hash.clone(),
                bytes: size,
            })
        } else {
            None
        };
        let source_desc = if index_trusted {
            format!(
                "资源索引 {} 声明资源对象（{}）",
                index_id,
                sanitize_text(&names.first().cloned().unwrap_or_default(), 80)
            )
        } else {
            format!(
                "资源索引 {} 声明资源对象（{}），但索引未通过可靠摘要校验",
                index_id,
                sanitize_text(&names.first().cloned().unwrap_or_default(), 80)
            )
        };
        let expect = FileExpect {
            rel,
            sha1: HashDecl::Valid(hash),
            size: if size > 0 { Some(size) } else { None },
            source_desc,
            shared: true,
            eligible,
        };
        check_file(state, prog, expect)?;
    }

    if data.r#virtual == Some(true) {
        let rel = format!("assets/virtual/{assets_id}");
        match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: format!("unsafe/virtual/{}", token12(&rel)),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&e, 180),
                    advice: "检查虚拟资源目录路径安全".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
            }
            Ok(i) if !i.exists => {
                state.push_issue(HealthIssue {
                    key: format!("file/missing/{}", rel),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Warning,
                    kind: HealthKind::FileMissing,
                    title: title_for(HealthKind::FileMissing).into(),
                    files: vec![rel],
                    evidence: "资源索引声明 virtual=true，但虚拟资源目录不存在（首版仅建议）".into(),
                    advice: "如启动失败，请使用原有修复入口生成虚拟资源目录".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
            }
            Ok(_) => {}
        }
    }
    if data.map_to_resources == Some(true) {
        let rel = "resources".to_string();
        match inspect_rel_target(&state.root_path, &state.root_canonical, &rel) {
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: format!("unsafe/resources/{}", token12(rel.as_str())),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec![rel],
                    evidence: sanitize_text(&e, 180),
                    advice: "检查游戏目录中的 resources 路径安全".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
            }
            Ok(i) if !i.exists => {
                state.push_issue(HealthIssue {
                    key: format!("file/missing/{}", rel),
                    group: HealthGroup::GameFiles,
                    level: HealthLevel::Warning,
                    kind: HealthKind::FileMissing,
                    title: title_for(HealthKind::FileMissing).into(),
                    files: vec![rel],
                    evidence: "资源索引声明 map_to_resources=true，但游戏根下的 resources 目录不存在（首版仅建议）".into(),
                    advice: "如启动失败，请使用原有修复入口生成旧版资源目录".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
            }
            Ok(_) => {}
        }
    }

    Ok(())
}

impl ScanState {
    fn push_objects_unchecked(&mut self, index_id: &str, evidence: &str) {
        self.push_issue(HealthIssue {
            key: format!("assets/objects-unchecked/{index_id}"),
            group: HealthGroup::GameFiles,
            level: HealthLevel::Unknown,
            kind: HealthKind::FileUnknown,
            title: title_for(HealthKind::FileUnknown).into(),
            files: vec![format!("assets/indexes/{index_id}.json")],
            evidence: evidence.to_string(),
            advice: "补全或修复资源索引后重新检查资源对象".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
    }
}


#[cfg(test)]
mod source_contract_tests {
    use super::*;
    #[test]
    fn verified_source_identity_is_bound_to_coordinates_and_sha() {
        let sha = "0123456789012345678901234567890123456789";
        assert!(coordinate_matches("org.example:abc:1.0", "org/example/abc/1.0/abc-1.0.jar"));
        assert!(!coordinate_matches("org.example:abc:1.0", "org/other/abc/1.0/abc-1.0.jar"));
        assert!(allowed_client_sha(&format!("https://piston-data.mojang.com/v1/objects/{sha}/client.jar"), sha));
        assert!(allowed_index_sha(&format!("https://piston-meta.mojang.com/v1/packages/{sha}/5.json"), "5", sha));
        assert!(!allowed_client_sha("https://piston-data.mojang.com/v1/objects/abc/client.jar", sha));
        assert!(!allowed_index_sha(&format!("https://piston-meta.mojang.com/v1/packages/{sha}/other.json"), "5", sha));
        assert_eq!(parse_https_url("https://bmclapi2.bangbang93.com").unwrap().4, "/");
    }
}
