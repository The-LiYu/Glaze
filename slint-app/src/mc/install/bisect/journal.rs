//! G12 持久事务日志：不可变、递增的完整快照与摘要链。
//!
//! 安全边界（必须如实保留，不把摘要链当成来源认证）：
//! - 首条记录会重新计算原始计划摘要，后续每条记录逐项比对不可变快照与文件身份；
//!   文件状态变化必须有前序合法意图，恢复栈、轮次与终态严格校验，因此可检测
//!   损坏、截断、部分改写、伪造末条 Finished 或篡改 identity/状态。
//! - 日志与 Mod 位于同一用户权限的本地磁盘；拥有相同权限的恶意进程可以重写整条
//!   日志（包括首条与全部摘要链）并重新计算摘要。普通 SHA-256 摘要链不能证明
//!   来源可信。因此恢复阶段绝不单凭日志断言：始终通过独立的目录句柄、文件身份、
//!   大小与 SHA-256 复核磁盘，并拒绝覆盖或删除外来文件。
//! - 本模块不保存账号、令牌或任何玩家凭证；也不伪造“不可伪造的密钥”。

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use super::fs::{self, DirId};
use super::Error;
use crate::net::Progress;

pub(crate) const SCHEMA: u32 = 1;
pub(crate) const GENESIS_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";
/// 首版轮次上限：与候选数量上限共同保证最坏日志数量/字节预算可恢复。
pub(crate) const MAX_BISECT_ROUNDS: u64 = 10;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalTarget {
    pub(crate) game_root: String,
    pub(crate) version: String,
    pub(crate) isolated: bool,
    pub(crate) mods_rel: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalOrigin {
    pub(crate) root_path: String,
    pub(crate) root_canonical: String,
    pub(crate) versions_canonical: String,
    pub(crate) instance_canonical: String,
    pub(crate) game_canonical: String,
    pub(crate) mods_canonical: String,
    pub(crate) root_id: DirId,
    pub(crate) versions_id: DirId,
    pub(crate) instance_id: DirId,
    pub(crate) game_id: DirId,
    pub(crate) mods_id: DirId,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalLoader {
    pub(crate) mc: Option<String>,
    pub(crate) loader: Option<String>,
    pub(crate) loader_version: Option<String>,
    pub(crate) reliable: bool,
    pub(crate) evidence: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalFile {
    pub(crate) original_name: String,
    pub(crate) original_enabled: bool,
    pub(crate) modifiable: bool,
    pub(crate) volume: u64,
    pub(crate) index: u64,
    pub(crate) size: u64,
    pub(crate) sha256: String,
    pub(crate) current_name: String,
}

impl JournalFile {
    pub(crate) fn disabled_name(&self) -> String {
        format!("{}.disabled", self.original_name)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalGroup {
    pub(crate) label: String,
    pub(crate) files: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalTestResult {
    pub(crate) key: String,
    pub(crate) outcome: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalAlgo {
    pub(crate) candidate_groups: Vec<usize>,
    pub(crate) granularity: usize,
    pub(crate) chunk_index: usize,
    pub(crate) next_round_id: u64,
    pub(crate) tested: Vec<JournalTestResult>,
    pub(crate) halted: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalRound {
    pub(crate) round_id: u64,
    pub(crate) keep: Vec<String>,
    pub(crate) disable: Vec<String>,
    pub(crate) keep_groups: Vec<usize>,
    pub(crate) disable_groups: Vec<usize>,
    pub(crate) changed_files: Vec<String>,
    pub(crate) warning: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalOp {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) volume: u64,
    pub(crate) index: u64,
    pub(crate) size: u64,
    pub(crate) sha256: String,
    pub(crate) kind: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalPendingFeedback {
    pub(crate) round_id: u64,
    pub(crate) answer: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct JournalRecord {
    pub(crate) schema: u32,
    pub(crate) id: String,
    pub(crate) seq: u64,
    pub(crate) prev_hash: String,
    pub(crate) phase: String,
    pub(crate) plan_digest: String,
    pub(crate) target: JournalTarget,
    pub(crate) origin: JournalOrigin,
    pub(crate) config_present: bool,
    pub(crate) config_digest: String,
    pub(crate) loader: JournalLoader,
    pub(crate) files: Vec<JournalFile>,
    pub(crate) groups: Vec<JournalGroup>,
    pub(crate) warnings: Vec<String>,
    pub(crate) algo: JournalAlgo,
    pub(crate) history: Vec<String>,
    pub(crate) current_round: Option<JournalRound>,
    pub(crate) pending_restore: Vec<String>,
    pub(crate) pending_intent: Option<JournalOp>,
    pub(crate) pending_feedback: Option<JournalPendingFeedback>,
    pub(crate) status: String,
    pub(crate) recovery_detail: String,
}

/// 持有已发布正式日志的句柄（拒绝写入/删除共享）与身份，用于防止日志被删除/替换。
pub(crate) struct HeldRecord {
    pub(crate) seq: u64,
    pub(crate) name: String,
    pub(crate) file: std::fs::File,
    pub(crate) identity: DirId,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

pub(crate) struct JournalChain {
    pub(crate) txn: fs::TxnDir,
    pub(crate) last_seq: u64,
    pub(crate) last_hash: String,
    pub(crate) total_bytes: u64,
    pub(crate) held: Vec<HeldRecord>,
}

pub(crate) struct LoadedJournal {
    pub(crate) txn: fs::TxnDir,
    pub(crate) record: JournalRecord,
    pub(crate) last_seq: u64,
    pub(crate) last_hash: String,
    pub(crate) total_bytes: u64,
    pub(crate) held: Vec<HeldRecord>,
}

pub(crate) fn is_valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn valid_phase(phase: &str) -> bool {
    matches!(
        phase,
        "Ready" | "Applying" | "AwaitingFeedback" | "Restoring" | "RecoveryRequired" | "Finished"
    )
}

pub(crate) fn valid_transition(prev: &str, next: &str) -> bool {
    if prev == next {
        return matches!(
            prev,
            "Applying" | "AwaitingFeedback" | "Restoring" | "RecoveryRequired"
        );
    }
    matches!(
        (prev, next),
        ("Ready", "Applying")
            | ("Ready", "Restoring")
            | ("Ready", "RecoveryRequired")
            | ("Ready", "Finished")
            | ("Applying", "AwaitingFeedback")
            | ("Applying", "Restoring")
            | ("Applying", "RecoveryRequired")
            | ("AwaitingFeedback", "Restoring")
            | ("AwaitingFeedback", "RecoveryRequired")
            | ("Restoring", "Ready")
            | ("Restoring", "RecoveryRequired")
            | ("Restoring", "Finished")
            | ("RecoveryRequired", "Restoring")
    )
}

fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(crate) fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != ".tmp"
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.chars().any(|c| c.is_control())
        && !name.ends_with(' ')
        && !name.ends_with('.')
}

/// 使用原始名称归一化 current_name 后计算原始计划摘要。
pub(crate) fn compute_plan_digest(record: &JournalRecord) -> Result<String, Error> {
    let normalized: Vec<JournalFile> = record
        .files
        .iter()
        .cloned()
        .map(|mut file| {
            file.current_name = file.original_name.clone();
            file
        })
        .collect();
    let bytes = serde_json::to_vec(&(
        &record.target,
        &record.origin,
        record.config_present,
        &record.config_digest,
        &record.loader,
        &normalized,
        &record.groups,
    ))
    .map_err(|e| Error::Failed(format!("无法计算计划摘要：{e}")))?;
    Ok(fs::sha256_hex(&bytes))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileImmutable {
    original_name: String,
    original_enabled: bool,
    modifiable: bool,
    volume: u64,
    index: u64,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlanSnapshot {
    target: JournalTarget,
    origin: JournalOrigin,
    config_present: bool,
    config_digest: String,
    loader: JournalLoader,
    files: Vec<FileImmutable>,
    groups: Vec<JournalGroup>,
    warnings: Vec<String>,
}

fn plan_snapshot(record: &JournalRecord) -> PlanSnapshot {
    PlanSnapshot {
        target: record.target.clone(),
        origin: record.origin.clone(),
        config_present: record.config_present,
        config_digest: record.config_digest.clone(),
        loader: record.loader.clone(),
        warnings: record.warnings.clone(),
        files: record
            .files
            .iter()
            .map(|f| FileImmutable {
                original_name: f.original_name.clone(),
                original_enabled: f.original_enabled,
                modifiable: f.modifiable,
                volume: f.volume,
                index: f.index,
                size: f.size,
                sha256: f.sha256.clone(),
            })
            .collect(),
        groups: record.groups.clone(),
    }
}

fn validate_file_names(record: &JournalRecord) -> Result<(), Error> {
    let mut lower_names: BTreeSet<String> = BTreeSet::new();
    for file in &record.files {
        if !valid_file_name(&file.original_name)
            || !valid_file_name(&file.current_name)
            || !valid_sha256(&file.sha256)
        {
            return Err(Error::UnsafePath("事务日志文件记录无效".into()));
        }
        if !lower_names.insert(file.original_name.to_ascii_lowercase()) {
            return Err(Error::UnsafePath("事务日志文件重复或大小写冲突".into()));
        }
        let lower = file.original_name.to_ascii_lowercase();
        if file.original_enabled {
            if !file.modifiable
                || !lower.ends_with(".jar")
                || file.original_name.len() <= 4
                || !valid_file_name(&file.disabled_name())
                || (file.current_name != file.original_name
                    && file.current_name != file.disabled_name())
            {
                return Err(Error::UnsafePath("事务日志启用文件状态无效".into()));
            }
        } else {
            if file.modifiable || file.current_name != file.original_name {
                return Err(Error::UnsafePath("事务日志禁用/其他文件状态无效".into()));
            }
            if lower.ends_with(".jar.disabled") {
                if file.original_name.len() <= ".jar.disabled".len() {
                    return Err(Error::UnsafePath("事务日志禁用文件名为空占位".into()));
                }
            } else if lower.ends_with(".jar") || lower.ends_with(".disabled") {
                return Err(Error::UnsafePath("事务日志非 JAR 或双后缀文件状态无效".into()));
            }
        }
    }
    for file in record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
    {
        if lower_names.contains(&file.disabled_name().to_ascii_lowercase()) {
            return Err(Error::UnsafePath(
                "事务日志禁用目标与已有文件名冲突".into(),
            ));
        }
    }
    Ok(())
}

fn validate_groups(record: &JournalRecord) -> Result<(), Error> {
    let enabled: BTreeSet<&str> = record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
        .map(|f| f.original_name.as_str())
        .collect();
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for group in &record.groups {
        if group.files.is_empty() {
            return Err(Error::UnsafePath("事务日志分组为空".into()));
        }
        for f in &group.files {
            if !enabled.contains(f.as_str()) || !covered.insert(f.clone()) {
                return Err(Error::UnsafePath("事务日志分组成员无效或重复".into()));
            }
        }
    }
    if covered.len() != enabled.len() || enabled.iter().any(|n| !covered.contains(*n)) {
        return Err(Error::UnsafePath("事务日志分组未完整覆盖启用文件".into()));
    }
    let mut seen_candidates = BTreeSet::new();
    for &idx in &record.algo.candidate_groups {
        if idx >= record.groups.len() || !seen_candidates.insert(idx) {
            return Err(Error::UnsafePath("事务日志候选分组无效".into()));
        }
    }
    if record.algo.candidate_groups.is_empty() {
        return Err(Error::UnsafePath("事务日志候选分组为空".into()));
    }
    if record.algo.granularity < 2 || record.algo.chunk_index >= record.algo.granularity.max(1) {
        return Err(Error::UnsafePath("事务日志二分状态无效".into()));
    }
    if record.algo.next_round_id == 0 {
        return Err(Error::UnsafePath("事务日志轮次无效".into()));
    }
    Ok(())
}

fn round_files_for(record: &JournalRecord, indices: &[usize]) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for &gi in indices {
        let group = record
            .groups
            .get(gi)
            .ok_or_else(|| Error::UnsafePath("事务日志轮次分组索引无效".into()))?;
        for f in &group.files {
            if seen.insert(f.clone()) {
                out.push(f.clone());
            }
        }
    }
    Ok(out)
}

fn validate_current_round(record: &JournalRecord) -> Result<(), Error> {
    let Some(round) = record.current_round.as_ref() else {
        return Ok(());
    };
    if round.round_id != record.algo.next_round_id {
        return Err(Error::UnsafePath("事务日志轮次编号不一致".into()));
    }
    if record.algo.halted.is_some() {
        return Err(Error::UnsafePath("事务日志已停止仍残留当前轮次".into()));
    }
    let mut keep_seen = BTreeSet::new();
    for &idx in &round.keep_groups {
        if idx >= record.groups.len() || !keep_seen.insert(idx) {
            return Err(Error::UnsafePath("事务日志轮次分组索引无效".into()));
        }
        if !record.algo.candidate_groups.contains(&idx) {
            return Err(Error::UnsafePath("事务日志轮次保留组不在候选中".into()));
        }
    }
    let mut disable_seen = BTreeSet::new();
    for &idx in &round.disable_groups {
        if idx >= record.groups.len() || !disable_seen.insert(idx) {
            return Err(Error::UnsafePath("事务日志轮次分组索引无效".into()));
        }
        if keep_seen.contains(&idx) {
            return Err(Error::UnsafePath("事务日志轮次保留与禁用组重叠".into()));
        }
    }
    if keep_seen.is_empty()
        || disable_seen.is_empty()
        || keep_seen.len() + disable_seen.len() != record.groups.len()
    {
        return Err(Error::UnsafePath(
            "事务日志轮次分组未完整划分或为空".into(),
        ));
    }
    if round_files_for(record, &round.keep_groups)? != round.keep
        || round_files_for(record, &round.disable_groups)? != round.disable
    {
        return Err(Error::UnsafePath("事务日志轮次文件列表不一致".into()));
    }
    let mut changed = Vec::new();
    for name in &round.disable {
        let Some(file) = record.files.iter().find(|f| &f.original_name == name) else {
            return Err(Error::UnsafePath("事务日志轮次禁用文件不存在".into()));
        };
        if !file.original_enabled || !file.modifiable {
            return Err(Error::UnsafePath("事务日志轮次包含不可改名文件".into()));
        }
        changed.push(format!("{}/{}", record.target.mods_rel, file.disabled_name()));
    }
    if changed != round.changed_files {
        return Err(Error::UnsafePath("事务日志轮次变更列表不一致".into()));
    }
    if record.pending_restore.len() > round.disable.len()
        || !round
            .disable
            .starts_with(record.pending_restore.as_slice())
    {
        return Err(Error::UnsafePath("事务日志恢复栈与当前轮次不一致".into()));
    }
    if record.phase == "AwaitingFeedback" && record.pending_restore != round.disable {
        return Err(Error::UnsafePath("事务日志等待反馈状态恢复栈不完整".into()));
    }
    Ok(())
}

fn validate_file_state(record: &JournalRecord) -> Result<(), Error> {
    let mut pending_set: BTreeSet<&str> = BTreeSet::new();
    for name in &record.pending_restore {
        if !pending_set.insert(name.as_str()) {
            return Err(Error::UnsafePath("事务日志恢复栈存在重复条目".into()));
        }
        let Some(file) = record.files.iter().find(|f| &f.original_name == name) else {
            return Err(Error::UnsafePath("事务日志恢复栈引用未知文件".into()));
        };
        if !file.original_enabled || !file.modifiable {
            return Err(Error::UnsafePath("事务日志恢复栈包含不可改名文件".into()));
        }
    }
    let disabled_files: BTreeSet<&str> = record
        .files
        .iter()
        .filter(|f| {
            f.original_enabled && f.modifiable && f.current_name == f.disabled_name()
        })
        .map(|f| f.original_name.as_str())
        .collect();
    if pending_set != disabled_files {
        return Err(Error::UnsafePath("事务日志恢复栈与文件当前状态不一致".into()));
    }
    if !record.pending_restore.is_empty() && record.current_round.is_none() {
        return Err(Error::UnsafePath("事务日志无轮次但存在待恢复文件".into()));
    }
    if let Some(intent) = &record.pending_intent {
        if !matches!(
            record.phase.as_str(),
            "Applying" | "Restoring" | "RecoveryRequired"
        ) {
            return Err(Error::UnsafePath("事务日志待处理改名阶段无效".into()));
        }
        let Some(file) = record.files.iter().find(|f| f.current_name == intent.from) else {
            return Err(Error::UnsafePath("事务日志改名意图目标不存在".into()));
        };
        if intent.volume != file.volume
            || intent.index != file.index
            || intent.size != file.size
            || intent.sha256 != file.sha256
            || !file.original_enabled
            || !file.modifiable
        {
            return Err(Error::UnsafePath("事务日志改名意图与文件记录不一致".into()));
        }
        match intent.kind.as_str() {
            "disable" => {
                if !matches!(
                    record.phase.as_str(),
                    "Applying" | "Restoring" | "RecoveryRequired"
                )
                    || intent.from != file.original_name
                    || intent.to != file.disabled_name()
                    || file.current_name != file.original_name
                    || pending_set.contains(file.original_name.as_str())
                {
                    return Err(Error::UnsafePath("事务日志禁用意图非法".into()));
                }
                let Some(round) = record.current_round.as_ref() else {
                    return Err(Error::UnsafePath("事务日志禁用意图缺少当前轮次".into()));
                };
                let pos = record.pending_restore.len();
                if round.disable.get(pos).map(String::as_str)
                    != Some(file.original_name.as_str())
                {
                    return Err(Error::UnsafePath("事务日志禁用意图与轮次顺序不一致".into()));
                }
            }
            "restore" => {
                if !matches!(record.phase.as_str(), "Restoring" | "RecoveryRequired")
                    || intent.to != file.original_name
                    || intent.from != file.disabled_name()
                    || file.current_name != file.disabled_name()
                    || record.pending_restore.last().map(String::as_str)
                        != Some(file.original_name.as_str())
                {
                    return Err(Error::UnsafePath("事务日志恢复意图非法".into()));
                }
            }
            _ => return Err(Error::UnsafePath("事务日志改名意图类型无效".into())),
        }
    }
    if let Some(fb) = &record.pending_feedback {
        let Some(round) = record.current_round.as_ref() else {
            return Err(Error::UnsafePath("事务日志反馈缺少当前轮次".into()));
        };
        if fb.round_id != round.round_id
            || !matches!(
                fb.answer.as_str(),
                "reproduced" | "not_reproduced" | "inconclusive"
            )
        {
            return Err(Error::UnsafePath("事务日志待处理反馈无效".into()));
        }
        if !matches!(
            record.phase.as_str(),
            "AwaitingFeedback" | "Restoring" | "RecoveryRequired"
        ) {
            return Err(Error::UnsafePath("事务日志待处理反馈阶段无效".into()));
        }
    }
    match record.phase.as_str() {
        "Applying" | "AwaitingFeedback" if record.current_round.is_none() => {
            return Err(Error::UnsafePath("事务日志缺少当前轮次".into()));
        }
        "Applying" | "AwaitingFeedback" | "Restoring" => {}
        "Ready" | "Finished" => {
            if record.current_round.is_some()
                || !record.pending_restore.is_empty()
                || record.pending_intent.is_some()
                || record.pending_feedback.is_some()
            {
                return Err(Error::UnsafePath(
                    "事务日志终结/就绪状态仍残留未完成操作".into(),
                ));
            }
            if record.files.iter().any(|f| f.current_name != f.original_name) {
                return Err(Error::UnsafePath(
                    "事务日志终结/就绪状态存在未恢复原始名称的文件".into(),
                ));
            }
        }
        "RecoveryRequired" => {}
        _ => return Err(Error::UnsafePath("事务日志阶段无效".into())),
    }
    validate_current_round(record)?;
    Ok(())
}

fn validate_origin_shape(record: &JournalRecord) -> Result<(), Error> {
    if !record.target.isolated {
        return Err(Error::UnsafePath("事务日志记录为共享目录，禁止执行".into()));
    }
    let expected_mods_rel = format!("versions/{}/mods", record.target.version);
    if record.target.mods_rel != expected_mods_rel {
        return Err(Error::UnsafePath("事务日志 mods 路径类别不一致".into()));
    }
    if record.target.game_root != record.origin.root_path {
        return Err(Error::UnsafePath("事务日志游戏根路径不一致".into()));
    }
    if !std::path::Path::new(&record.origin.root_path).is_absolute() {
        return Err(Error::UnsafePath("事务日志游戏根路径不是绝对路径".into()));
    }
    crate::mc::install::safe_fs::validate_segment(&record.target.version)
        .map_err(|e| Error::UnsafePath(format!("事务日志版本名无效：{e}")))?;
    crate::mc::install::validate_name(&record.target.version)
        .map_err(|e| Error::UnsafePath(format!("事务日志版本名无效：{e}")))?;
    if record.origin.root_canonical.is_empty()
        || record.origin.versions_canonical.is_empty()
        || record.origin.instance_canonical.is_empty()
        || record.origin.game_canonical.is_empty()
        || record.origin.mods_canonical.is_empty()
    {
        return Err(Error::UnsafePath("事务日志目录规范路径缺失".into()));
    }
    let volumes = [
        record.origin.root_id.volume,
        record.origin.versions_id.volume,
        record.origin.instance_id.volume,
        record.origin.game_id.volume,
        record.origin.mods_id.volume,
    ];
    if volumes.iter().any(|v| *v != volumes[0]) {
        return Err(Error::UnsafePath("事务日志目录不在同一本地卷".into()));
    }
    for file in &record.files {
        if file.volume != record.origin.mods_id.volume {
            return Err(Error::UnsafePath("事务日志文件与 mods 不在同一本地卷".into()));
        }
    }
    Ok(())
}

fn validate_first_record(record: &JournalRecord) -> Result<(), Error> {
    if record.phase != "Ready" {
        return Err(Error::UnsafePath("事务日志初始阶段必须为 Ready".into()));
    }
    if record.groups.len() < 2 {
        return Err(Error::UnsafePath("事务日志初始分组不足两个，禁止创建事务".into()));
    }
    if !record.history.is_empty()
        || record.current_round.is_some()
        || !record.pending_restore.is_empty()
        || record.pending_intent.is_some()
        || record.pending_feedback.is_some()
    {
        return Err(Error::UnsafePath("事务日志初始记录残留运行时状态".into()));
    }
    if record.algo.candidate_groups != (0..record.groups.len()).collect::<Vec<_>>()
        || record.algo.granularity != 2
        || record.algo.chunk_index != 0
        || record.algo.next_round_id != 1
        || !record.algo.tested.is_empty()
        || record.algo.halted.is_some()
    {
        return Err(Error::UnsafePath("事务日志初始算法状态无效".into()));
    }
    let computed = compute_plan_digest(record)?;
    if computed != record.plan_digest {
        return Err(Error::UnsafePath("事务日志原始计划摘要不匹配".into()));
    }
    Ok(())
}

fn validate_transition(
    prev: &JournalRecord,
    cur: &JournalRecord,
    first_snapshot: &PlanSnapshot,
    first_digest: &str,
) -> Result<(), Error> {
    if &plan_snapshot(cur) != first_snapshot {
        return Err(Error::UnsafePath(
            "事务日志不可变字段或文件身份与首条记录不一致".into(),
        ));
    }
    if cur.plan_digest != first_digest {
        return Err(Error::UnsafePath("事务日志计划摘要与首条记录不一致".into()));
    }
    if !valid_transition(&prev.phase, &cur.phase) {
        return Err(Error::UnsafePath("事务日志状态迁移非法".into()));
    }
    if cur.history.len() < prev.history.len()
        || cur.history.len() > prev.history.len().saturating_add(1)
        || !cur.history.starts_with(prev.history.as_slice())
    {
        return Err(Error::UnsafePath("事务日志历史记录被改写".into()));
    }
    if cur.algo.next_round_id < prev.algo.next_round_id {
        return Err(Error::UnsafePath("事务日志轮次编号回退".into()));
    }
    let algo_changed = cur.algo.next_round_id != prev.algo.next_round_id
        || cur.algo.candidate_groups != prev.algo.candidate_groups
        || cur.algo.granularity != prev.algo.granularity
        || cur.algo.chunk_index != prev.algo.chunk_index
        || cur.algo.tested != prev.algo.tested
        || cur.algo.halted != prev.algo.halted;
    if cur.algo.next_round_id != prev.algo.next_round_id {
        if cur.algo.next_round_id != prev.algo.next_round_id.saturating_add(1)
            || prev.phase != "Restoring"
            || !matches!(cur.phase.as_str(), "Ready" | "Finished")
            || cur.current_round.is_some()
        {
            return Err(Error::UnsafePath("事务日志推理结果提交时机非法".into()));
        }
    } else if algo_changed {
        return Err(Error::UnsafePath("事务日志算法状态被非法改写".into()));
    }
    if prev.current_round != cur.current_round {
        match (&prev.current_round, &cur.current_round) {
            (None, Some(_)) => {
                if cur.phase != "Applying" || cur.pending_intent.is_none() {
                    return Err(Error::UnsafePath("事务日志当前轮次创建时机非法".into()));
                }
            }
            (Some(_), None) => {
                if !matches!(cur.phase.as_str(), "Ready" | "Finished")
                    || prev.phase != "Restoring"
                {
                    return Err(Error::UnsafePath("事务日志当前轮次清理时机非法".into()));
                }
            }
            _ => return Err(Error::UnsafePath("事务日志当前轮次被替换".into())),
        }
    }
    if prev.pending_feedback != cur.pending_feedback {
        match (&prev.pending_feedback, &cur.pending_feedback) {
            (None, Some(_)) => {
                if cur.phase != "AwaitingFeedback" {
                    return Err(Error::UnsafePath("事务日志反馈写入阶段非法".into()));
                }
            }
            (Some(_), None) => {
                if !matches!(cur.phase.as_str(), "Restoring" | "Ready" | "Finished") {
                    return Err(Error::UnsafePath("事务日志反馈清除阶段非法".into()));
                }
            }
            _ => return Err(Error::UnsafePath("事务日志待处理反馈被改写".into())),
        }
    }
    let mut file_changed = false;
    for (old, new) in prev.files.iter().zip(cur.files.iter()) {
        if old.current_name == new.current_name {
            continue;
        }
        file_changed = true;
        let Some(op) = prev.pending_intent.as_ref() else {
            return Err(Error::UnsafePath("事务日志文件改名缺少前序合法意图".into()));
        };
        if cur.pending_intent.is_some() {
            return Err(Error::UnsafePath("事务日志改名结果记录仍残留意图".into()));
        }
        match op.kind.as_str() {
            "disable" => {
                if old.current_name != old.original_name
                    || new.current_name != old.disabled_name()
                    || old.original_name != op.from
                    || new.current_name != op.to
                    || !matches!(cur.phase.as_str(), "Applying" | "Restoring")
                {
                    return Err(Error::UnsafePath("事务日志禁用结果非法".into()));
                }
                if cur.pending_restore.len() != prev.pending_restore.len() + 1
                    || !cur
                        .pending_restore
                        .starts_with(prev.pending_restore.as_slice())
                    || cur.pending_restore.last() != Some(&old.original_name)
                {
                    return Err(Error::UnsafePath("事务日志禁用恢复栈变化非法".into()));
                }
            }
            "restore" => {
                if old.current_name != old.disabled_name()
                    || new.current_name != old.original_name
                    || old.original_name != op.to
                    || old.disabled_name() != op.from
                    || new.current_name != op.to
                    || cur.phase != "Restoring"
                {
                    return Err(Error::UnsafePath("事务日志恢复结果非法".into()));
                }
                if prev.pending_restore.last() != Some(&old.original_name)
                    || cur.pending_restore.len() + 1 != prev.pending_restore.len()
                    || !prev
                        .pending_restore
                        .starts_with(cur.pending_restore.as_slice())
                {
                    return Err(Error::UnsafePath("事务日志恢复栈弹出非法".into()));
                }
            }
            _ => return Err(Error::UnsafePath("事务日志改名意图类型无效".into())),
        }
    }
    if !file_changed {
        if prev.pending_restore != cur.pending_restore {
            return Err(Error::UnsafePath("事务日志恢复栈被无依据改写".into()));
        }
        match (&prev.pending_intent, &cur.pending_intent) {
            (Some(p), Some(c)) => {
                if p != c
                    || !matches!(cur.phase.as_str(), "RecoveryRequired" | "Restoring")
                {
                    return Err(Error::UnsafePath("事务日志待处理意图被替换".into()));
                }
            }
            (Some(_), None) => {
                if cur.phase != "Restoring" {
                    return Err(Error::UnsafePath("事务日志意图清理阶段非法".into()));
                }
            }
            (None, Some(_)) => {}
            (None, None) => {}
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_record(
    record: &JournalRecord,
    expected_id: &str,
    expected_seq: u64,
    expected_prev: &str,
    first_snapshot: Option<&PlanSnapshot>,
    first_digest: Option<&str>,
    prev: Option<&JournalRecord>,
) -> Result<(), Error> {
    if record.schema != SCHEMA {
        return Err(Error::UnsafePath("事务日志 schema 不受支持".into()));
    }
    if record.id != expected_id || !is_valid_id(&record.id) {
        return Err(Error::UnsafePath("事务日志 UUID 与目录不一致".into()));
    }
    if record.seq != expected_seq {
        return Err(Error::UnsafePath("事务日志序号不一致".into()));
    }
    if record.prev_hash != expected_prev {
        return Err(Error::UnsafePath("事务日志摘要链断裂".into()));
    }
    if !valid_phase(&record.phase) {
        return Err(Error::UnsafePath("事务日志阶段无效".into()));
    }
    if !valid_sha256(&record.plan_digest) {
        return Err(Error::UnsafePath("计划摘要格式无效".into()));
    }
    if record.files.len() > fs::MAX_MOD_FILES {
        return Err(Error::UnsafePath("事务日志文件数超过上限".into()));
    }
    validate_origin_shape(record)?;
    validate_file_names(record)?;
    validate_groups(record)?;
    validate_file_state(record)?;
    if expected_seq == 1 {
        validate_first_record(record)?;
    } else {
        let first = first_snapshot
            .ok_or_else(|| Error::UnsafePath("事务日志缺少首条记录基准".into()))?;
        let digest =
            first_digest.ok_or_else(|| Error::UnsafePath("事务日志缺少首条计划摘要".into()))?;
        let prev =
            prev.ok_or_else(|| Error::UnsafePath("事务日志缺少前序记录".into()))?;
        validate_transition(prev, record, first, digest)?;
        // 逐条重新计算摘要格式校验由不可变快照与首条重算共同保证。
        if record.files.len() != first.files.len() {
            return Err(Error::UnsafePath("事务日志文件数量被改写".into()));
        }
    }
    Ok(())
}

/// 当前状态完整恢复所需的最大追加记录数（用于写前预留）。
///
/// 预算按“每一步消耗一条记录后剩余需求恰好减一”闭合：
/// - 每个待恢复文件需要意图 + 结果两条记录；
/// - 已落盘的 restore 意图就是当前文件恢复操作本身，只差结果一条，
///   不额外重复计入 2 条；
/// - disable 意图最坏在改名已发生后留下 n+1 个待恢复文件；
/// - 最终还需要 Commit/Finished 终态记录。
fn recovery_reserve_records(record: &JournalRecord) -> u64 {
    if record.phase == "Finished" {
        return 0;
    }
    let restore_files = record.pending_restore.len() as u64;
    if let Some(op) = &record.pending_intent {
        return match op.kind.as_str() {
            // 结果 1 条 + 其余 (n-1) * 2 条 + 终态 2 条。
            "restore" => 2u64.saturating_mul(restore_files).saturating_add(1),
            // 核对结果 1 条 + 最坏 (n+1) * 2 条 + 终态 2 条。
            _ => 2u64.saturating_mul(restore_files).saturating_add(5),
        };
    }
    match record.phase.as_str() {
        "Ready" => 1,
        "Restoring" => 2u64.saturating_mul(restore_files).saturating_add(2),
        "AwaitingFeedback" => {
            let extra = if record.pending_feedback.is_some() { 1 } else { 2 };
            2u64.saturating_mul(restore_files).saturating_add(extra + 2)
        }
        _ => 2u64.saturating_mul(restore_files).saturating_add(3),
    }
}

/// 单条恢复记录的安全字节上界。只覆盖恢复期间会变化的字段，其余不可变字段取当前值，
/// 因此在同一轮恢复过程中该上界保持稳定，恢复步骤消耗已预留字节预算。
fn recovery_reserve_record_bytes(record: &JournalRecord) -> Result<u64, Error> {
    let mut worst = record.clone();
    worst.phase = "Restoring".into();
    let long_status = "恢复失败或发现异常，已停止自动操作并保留事务及文件";
    if worst.status.len() < long_status.len() {
        worst.status = long_status.to_string();
    }
    // 本轮已禁用集合是恢复期间可能出现在 pending_restore/disabled 名称中的最大集合，
    // 在整轮应用与恢复过程中保持不变，使字节上界不随单步变化而抬升。
    let max_pending: Vec<String> = record
        .current_round
        .as_ref()
        .map(|round| round.disable.clone())
        .unwrap_or_else(|| record.pending_restore.clone());
    worst.pending_restore = max_pending.clone();
    for f in &mut worst.files {
        if f.original_enabled
            && f.modifiable
            && max_pending.contains(&f.original_name)
        {
            f.current_name = f.disabled_name();
        }
    }
    worst.pending_intent = record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
        .max_by_key(|f| f.original_name.len())
        .map(|file| JournalOp {
            from: file.disabled_name(),
            to: file.original_name.clone(),
            volume: file.volume,
            index: file.index,
            size: file.size,
            sha256: file.sha256.clone(),
            kind: "restore".into(),
        });
    let bytes = serde_json::to_vec(&worst)
        .map_err(|e| Error::Failed(format!("估算恢复日志容量失败：{e}")))?
        .len() as u64;
    Ok(bytes.saturating_add(4096))
}

#[cfg(test)]
thread_local! {
    static TEST_MAX_RECORDS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(fs::MAX_JOURNAL_RECORDS as u64) };
    static TEST_MAX_TOTAL_BYTES: std::cell::Cell<u64> =
        const { std::cell::Cell::new(fs::MAX_JOURNAL_TOTAL_BYTES) };
}

#[cfg(test)]
pub(crate) fn set_test_limits(max_records: u64, max_total_bytes: u64) {
    TEST_MAX_RECORDS.with(|c| c.set(max_records));
    TEST_MAX_TOTAL_BYTES.with(|c| c.set(max_total_bytes));
}

#[cfg(test)]
pub(crate) fn reset_test_limits() {
    set_test_limits(
        fs::MAX_JOURNAL_RECORDS as u64,
        fs::MAX_JOURNAL_TOTAL_BYTES,
    );
}

#[cfg(test)]
fn max_records() -> u64 {
    TEST_MAX_RECORDS.with(|c| c.get())
}

#[cfg(not(test))]
fn max_records() -> u64 {
    fs::MAX_JOURNAL_RECORDS as u64
}

#[cfg(test)]
fn max_total_bytes() -> u64 {
    TEST_MAX_TOTAL_BYTES.with(|c| c.get())
}

#[cfg(not(test))]
fn max_total_bytes() -> u64 {
    fs::MAX_JOURNAL_TOTAL_BYTES
}

fn worst_history_line(record: &JournalRecord, line_count: u64) -> String {
    let names: Vec<String> = record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
        .map(|f| super::sanitize_short(&f.original_name, 80))
        .collect();
    let joined = names.join("、");
    format!(
        "第 {} 轮：保留 [{}]，禁用 [{}] → 问题仍复现；与先前同一测试的结果矛盾，不缩小候选并停止",
        line_count, joined, joined
    )
}

pub(crate) fn worst_record_bytes(
    record: &JournalRecord,
    max_rounds: u64,
) -> Result<u64, Error> {
    let enabled: Vec<String> = record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
        .map(|f| f.original_name.clone())
        .collect();
    let all_groups: Vec<usize> = (0..record.groups.len()).collect();
    let mut worst = record.clone();
    for f in &mut worst.files {
        if f.original_enabled && f.modifiable {
            let disabled = f.disabled_name();
            f.current_name = disabled;
        }
    }
    worst.pending_restore = enabled.clone();
    let round_id = record.algo.next_round_id.max(1);
    let mods_rel = record.target.mods_rel.clone();
    let round_snapshot = JournalRound {
        round_id,
        keep: enabled.clone(),
        disable: enabled.clone(),
        keep_groups: all_groups.clone(),
        disable_groups: all_groups,
        changed_files: enabled
            .iter()
            .map(|n| format!("{mods_rel}/{n}.disabled"))
            .collect(),
        warning: "本轮将临时禁用全部候选文件并等待恢复；执行前请确认外部游戏已完全结束；不会自动启动或终止游戏。".into(),
    };
    worst.current_round = Some(round_snapshot);
    if let Some(file) = record
        .files
        .iter()
        .find(|f| f.original_enabled && f.modifiable)
    {
        worst.pending_intent = Some(JournalOp {
            from: file.original_name.clone(),
            to: file.disabled_name(),
            volume: file.volume,
            index: file.index,
            size: file.size,
            sha256: file.sha256.clone(),
            kind: "disable".into(),
        });
    }
    worst.pending_feedback = Some(JournalPendingFeedback {
        round_id,
        answer: "not_reproduced".into(),
    });
    let line = worst_history_line(record, max_rounds);
    worst.history = vec![line; max_rounds as usize];
    let key = (0..record.groups.len())
        .map(|g| g.to_string())
        .collect::<Vec<_>>()
        .join(",");
    worst.algo.tested = (0..max_rounds)
        .map(|_| JournalTestResult {
            key: key.clone(),
            outcome: "not_reproduced".into(),
        })
        .collect();
    let bytes = serde_json::to_vec(&worst)
        .map_err(|e| Error::Failed(format!("估算事务日志容量失败：{e}")))?
        .len() as u64;
    Ok(bytes.saturating_add(2048))
}

/// 预览/开始前的最坏容量检查；容量不足时安全拒绝开始。
pub(crate) fn ensure_session_budget(record: &JournalRecord) -> Result<(), String> {
    if record.files.len() > fs::MAX_BISECT_FILES {
        return Err(format!(
            "事务文件数量 {} 超过首版上限 {}",
            record.files.len(),
            fs::MAX_BISECT_FILES
        ));
    }
    let enabled = record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
        .count();
    if enabled > fs::MAX_BISECT_CANDIDATES {
        return Err(format!(
            "已启用可排错 Mod 数量 {} 超过首版上限 {}",
            enabled,
            fs::MAX_BISECT_CANDIDATES
        ));
    }
    let max_record = worst_record_bytes(record, MAX_BISECT_ROUNDS)
        .map_err(|e| e.to_string())?;
    let per_round = 4u64
        .saturating_mul(enabled as u64)
        .saturating_add(16);
    let worst_records = 1u64
        .saturating_add(MAX_BISECT_ROUNDS.saturating_mul(per_round))
        .saturating_add(per_round);
    if worst_records > fs::MAX_JOURNAL_RECORDS as u64 {
        return Err(format!(
            "按 {} 个候选与 {} 轮上限估算需要 {} 条日志，超过安全上限 {}",
            enabled,
            MAX_BISECT_ROUNDS,
            worst_records,
            fs::MAX_JOURNAL_RECORDS
        ));
    }
    let worst_total = max_record.saturating_mul(worst_records);
    if worst_total > fs::MAX_JOURNAL_TOTAL_BYTES {
        return Err(format!(
            "事务日志最坏情况估算 {} 字节，超过安全上限 {} 字节",
            worst_total,
            fs::MAX_JOURNAL_TOTAL_BYTES
        ));
    }
    Ok(())
}

fn round_worst_bytes(record: &JournalRecord, round: &JournalRound) -> Result<u64, Error> {
    let mut worst = record.clone();
    worst.current_round = Some(round.clone());
    let mut pending = record.pending_restore.clone();
    for name in &round.disable {
        if !pending.contains(name) {
            pending.push(name.clone());
        }
    }
    worst.pending_restore = pending;
    for f in &mut worst.files {
        if f.original_enabled
            && f.modifiable
            && (round.disable.contains(&f.original_name)
                || record.pending_restore.contains(&f.original_name))
        {
            let disabled = f.disabled_name();
            f.current_name = disabled;
        }
    }
    if let Some(name) = round.disable.first() {
        if let Some(file) = record
            .files
            .iter()
            .find(|f| &f.original_name == name)
        {
            worst.pending_intent = Some(JournalOp {
                from: file.original_name.clone(),
                to: file.disabled_name(),
                volume: file.volume,
                index: file.index,
                size: file.size,
                sha256: file.sha256.clone(),
                kind: "disable".into(),
            });
        }
    }
    worst.pending_feedback = Some(JournalPendingFeedback {
        round_id: round.round_id,
        answer: "not_reproduced".into(),
    });
    let keep = round
        .keep
        .iter()
        .map(|n| super::sanitize_short(n, 80))
        .collect::<Vec<_>>()
        .join("、");
    let disable = round
        .disable
        .iter()
        .map(|n| super::sanitize_short(n, 80))
        .collect::<Vec<_>>()
        .join("、");
    worst.history.push(format!(
        "第 {} 轮：保留 [{}]，禁用 [{}] → 问题仍复现；与先前同一测试的结果矛盾，不缩小候选并停止",
        round.round_id, keep, disable
    ));
    if worst.algo.tested.len() < MAX_BISECT_ROUNDS as usize {
        worst.algo.tested.push(JournalTestResult {
            key: round
                .keep_groups
                .iter()
                .map(|g| g.to_string())
                .collect::<Vec<_>>()
                .join(","),
            outcome: "not_reproduced".into(),
        });
    }
    let bytes = serde_json::to_vec(&worst)
        .map_err(|e| Error::Failed(format!("估算轮次日志容量失败：{e}")))?
        .len() as u64;
    Ok(bytes.saturating_add(2048))
}

/// 本轮开始前预留下完整应用 + 反馈/结束恢复所需的最坏记录与字节预算。
pub(crate) fn ensure_round_budget(
    chain: &JournalChain,
    record: &JournalRecord,
    round: &JournalRound,
) -> Result<(), Error> {
    let disabled = round.disable.len() as u64;
    if disabled == 0 {
        return Err(Error::InvalidState("本轮禁用集合为空".into()));
    }
    let records_needed = 4u64
        .saturating_mul(disabled)
        .saturating_add(16);
    let remaining_records = (fs::MAX_JOURNAL_RECORDS as u64)
        .saturating_sub(chain.last_seq);
    if records_needed > remaining_records {
        return Err(Error::Failed(
            "事务日志剩余记录容量不足以完成本轮及完整恢复，已拒绝开始本轮".into(),
        ));
    }
    let per_record = round_worst_bytes(record, round)?;
    let bytes_needed = per_record.saturating_mul(records_needed);
    let remaining_bytes = fs::MAX_JOURNAL_TOTAL_BYTES.saturating_sub(chain.total_bytes);
    if bytes_needed > remaining_bytes {
        return Err(Error::Failed(
            "事务日志剩余字节容量不足以完成本轮及完整恢复，已拒绝开始本轮".into(),
        ));
    }
    Ok(())
}

/// 追加前核对磁盘链头与内存链一致，且已发布记录集合未增删/替换。
fn verify_chain_head(chain: &mut JournalChain) -> Result<(), Error> {
    let _probe = fs::verify_txn_dir(&chain.txn)?;
    let entries = fs::list_txn_record_names(&chain.txn)?;
    if entries.len() as u64 != chain.last_seq {
        return Err(Error::RecoveryRequired(
            "事务日志磁盘记录数量与链头不一致，已拒绝追加".into(),
        ));
    }
    if chain.held.len() as u64 != chain.last_seq {
        return Err(Error::RecoveryRequired(
            "事务日志持有句柄数量与链头不一致，已拒绝追加".into(),
        ));
    }
    for (idx, held) in chain.held.iter_mut().enumerate() {
        let expected_seq = idx as u64 + 1;
        let expected_name = format!("{expected_seq:08}.json");
        if held.seq != expected_seq
            || held.name != expected_name
            || entries[idx].0 != expected_seq
            || entries[idx].1 != expected_name
        {
            return Err(Error::RecoveryRequired(
                "事务日志记录序列与链头不一致，已拒绝追加".into(),
            ));
        }
        let (id, links) = fs::file_identity_links_checked(&held.file, "事务日志")?;
        if id != held.identity || links != 1 {
            return Err(Error::RecoveryRequired(
                "事务日志持有句柄身份已变化，已拒绝追加".into(),
            ));
        }
    }
    if chain.last_seq == 0 {
        return Ok(());
    }
    let (last_seq, last_name, last_identity, last_size) = {
        let last = chain
            .held
            .last()
            .ok_or_else(|| Error::RecoveryRequired("事务日志链头缺失".into()))?;
        (last.seq, last.name.clone(), last.identity, last.size)
    };
    if last_seq != chain.last_seq || last_name != format!("{:08}.json", chain.last_seq) {
        return Err(Error::RecoveryRequired(
            "事务日志链头名称或序号不一致，已拒绝追加".into(),
        ));
    }
    {
        let last = chain
            .held
            .last_mut()
            .ok_or_else(|| Error::RecoveryRequired("事务日志链头缺失".into()))?;
        let meta = last
            .file
            .metadata()
            .map_err(|e| Error::Failed(format!("检查事务日志链头失败：{e}")))?;
        if meta.len() != last_size {
            return Err(Error::RecoveryRequired(
                "事务日志链头大小已变化，已拒绝追加".into(),
            ));
        }
        let (total, sha) = fs::hash_handle(&mut last.file, "事务日志", None)?;
        if total != last_size || sha != chain.last_hash {
            return Err(Error::RecoveryRequired(
                "事务日志链头内容与摘要链不一致，已拒绝追加".into(),
            ));
        }
    }
    let disk_head = fs::open_locked_file(
        &chain.txn.path.join(&last_name),
        "事务日志",
        false,
    )?;
    if disk_head.links != 1
        || disk_head.identity != last_identity
        || disk_head.size != last_size
        || disk_head.sha256 != chain.last_hash
    {
        return Err(Error::RecoveryRequired(
            "事务日志磁盘链头与已持有句柄不一致，已拒绝追加".into(),
        ));
    }
    // 显式复核首条已完成记录未被删除或替换。
    if let Some(first) = chain.held.first() {
        let disk_first = fs::open_locked_file(
            &chain.txn.path.join(&first.name),
            "事务日志",
            false,
        )?;
        if disk_first.links != 1
            || disk_first.identity != first.identity
            || disk_first.size != first.size
            || disk_first.sha256 != first.sha256
        {
            return Err(Error::RecoveryRequired(
                "事务日志首条记录与已持有句柄不一致，已拒绝追加".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppendKind {
    Normal,
    Recovery,
}

pub(crate) fn write_new(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    progress: &Progress,
) -> Result<(), Error> {
    write_new_with(chain, record, progress, AppendKind::Normal)
}

/// 恢复步骤追加：消耗此前普通追加已预留的恢复预算。
pub(crate) fn write_recovery(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    progress: &Progress,
) -> Result<(), Error> {
    write_new_with(chain, record, progress, AppendKind::Recovery)
}

fn write_new_with(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    progress: &Progress,
    kind: AppendKind,
) -> Result<(), Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    let next_seq = chain
        .last_seq
        .checked_add(1)
        .ok_or_else(|| Error::Failed("事务日志序号溢出".into()))?;
    let mut candidate = record.clone();
    candidate.seq = next_seq;
    candidate.prev_hash = chain.last_hash.clone();
    if chain.last_seq == 0 {
        // 首次正式发布前执行与读取端完全一致的首条记录校验（含候选序号、链头、
        // 不可变计划与全部状态形状），失败时绝不发布或改名。
        let txn_name = chain
            .txn
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        validate_record(
            &candidate,
            txn_name,
            1,
            GENESIS_HASH,
            None,
            None,
            None,
        )?;
    }
    let bytes = serde_json::to_vec(&candidate)
        .map_err(|e| Error::Failed(format!("序列化事务日志失败：{e}")))?;
    let bytes_len = bytes.len() as u64;
    if bytes_len > fs::MAX_JOURNAL_BYTES {
        return Err(Error::Failed(
            "事务日志单条记录超过安全字节上限，已拒绝追加".into(),
        ));
    }
    let max_records = max_records();
    let max_total_bytes = max_total_bytes();
    let new_total = chain.total_bytes.saturating_add(bytes_len);
    if next_seq > max_records || new_total > max_total_bytes {
        return Err(Error::Failed(
            "事务日志总容量不足，已拒绝追加并保留恢复空间".into(),
        ));
    }
    let reserve_records = recovery_reserve_records(&candidate);
    let reserve_bytes = if reserve_records == 0 {
        0
    } else {
        recovery_reserve_record_bytes(&candidate)?.saturating_mul(reserve_records)
    };
    let required_records = next_seq.saturating_add(reserve_records);
    let required_bytes = new_total.saturating_add(reserve_bytes);
    if required_records > max_records || required_bytes > max_total_bytes {
        return Err(match kind {
            AppendKind::Normal => Error::Failed(
                "事务日志剩余容量不足以完整恢复当前状态，已拒绝追加".into(),
            ),
            AppendKind::Recovery => Error::Failed(
                "恢复步骤超出已预留事务日志容量，已拒绝追加".into(),
            ),
        });
    }
    verify_chain_head(chain)?;
    let name = format!("{next_seq:08}.json");
    let locked = fs::write_file_atomic(&chain.txn, &name, &bytes, progress)?;
    let this_hash = fs::sha256_hex(&bytes);
    if locked.sha256 != this_hash {
        return Err(Error::RecoveryRequired(
            "已发布事务日志摘要与本次写入不一致".into(),
        ));
    }
    let held = HeldRecord {
        seq: next_seq,
        name,
        identity: locked.identity,
        size: locked.size,
        sha256: this_hash.clone(),
        file: locked.file,
    };
    *record = candidate;
    chain.last_seq = next_seq;
    chain.last_hash = this_hash;
    chain.total_bytes = new_total;
    chain.held.push(held);
    Ok(())
}

pub(crate) fn load_txn(base: &fs::JournalBase, id: &str) -> Result<LoadedJournal, Error> {
    load_txn_optional(base, id)?.ok_or_else(|| Error::UnsafePath("事务日志为空".into()))
}

/// 允许事务目录尚未发布首条正式日志（崩溃在首次发布前）：返回 Ok(None)。
/// 已发布日志的损坏或异常仍 fail-closed 返回 Err。
/// 读取逐条流式校验，总字节受 MAX_JOURNAL_TOTAL_BYTES 约束，不保留全部字节。
/// 同时持有事务目录句柄与每条已发布记录拒绝写入/删除的共享句柄。
pub(crate) fn load_txn_optional(
    base: &fs::JournalBase,
    id: &str,
) -> Result<Option<LoadedJournal>, Error> {
    if !is_valid_id(id) {
        return Err(Error::UnsafePath("恢复记录 ID 无效".into()));
    }
    fs::verify_base_identity(base)?;
    let txn_path = base.bisect_path.join(id);
    let (handle, dir_id, canonical) = fs::open_dir_locked(&txn_path, "事务目录")?;
    if !fs::same_path(&canonical, &fs::canonical_child(&base.bisect_canonical, id)) {
        return Err(Error::UnsafePath("事务目录解析路径异常".into()));
    }
    let txn = fs::TxnDir {
        path: txn_path,
        canonical,
        id: dir_id,
        handle,
    };
    let entries = fs::list_txn_record_names(&txn)?;
    if entries.is_empty() {
        return Ok(None);
    }
    let mut prev_hash = GENESIS_HASH.to_string();
    let mut first_snapshot: Option<PlanSnapshot> = None;
    let mut first_digest: Option<String> = None;
    let mut prev_record: Option<JournalRecord> = None;
    let mut last: Option<JournalRecord> = None;
    let mut last_seq = 0u64;
    let mut total_bytes = 0u64;
    let mut held = Vec::new();
    for (seq, name) in entries {
        let (bytes, locked) = fs::read_txn_record(&txn, &name)?;
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| Error::UnsafePath("事务日志总字节溢出".into()))?;
        if total_bytes > fs::MAX_JOURNAL_TOTAL_BYTES {
            return Err(Error::UnsafePath("事务日志总字节超过安全上限".into()));
        }
        let record: JournalRecord = serde_json::from_slice(&bytes)
            .map_err(|e| Error::UnsafePath(format!("事务日志结构损坏：{e}")))?;
        validate_record(
            &record,
            id,
            seq,
            &prev_hash,
            first_snapshot.as_ref(),
            first_digest.as_deref(),
            prev_record.as_ref(),
        )?;
        let this_hash = fs::sha256_hex(&bytes);
        if locked.sha256 != this_hash {
            return Err(Error::UnsafePath("事务日志摘要复核不一致".into()));
        }
        if first_snapshot.is_none() {
            first_snapshot = Some(plan_snapshot(&record));
            first_digest = Some(record.plan_digest.clone());
        }
        prev_hash = this_hash.clone();
        prev_record = Some(record.clone());
        last_seq = seq;
        last = Some(record);
        held.push(HeldRecord {
            seq,
            name,
            identity: locked.identity,
            size: locked.size,
            sha256: this_hash,
            file: locked.file,
        });
    }
    let record = last.ok_or_else(|| Error::UnsafePath("事务日志为空".into()))?;
    Ok(Some(LoadedJournal {
        txn,
        record,
        last_seq,
        last_hash: prev_hash,
        total_bytes,
        held,
    }))
}

pub(crate) fn list_txn_ids(base: &fs::JournalBase) -> Result<Vec<String>, Error> {
    fs::verify_base_identity(base)?;
    let rd = std::fs::read_dir(&base.bisect_path)
        .map_err(|e| Error::Failed(format!("读取事务目录失败：{e}")))?;
    let mut ids = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| Error::Failed(format!("读取事务目录失败：{e}")))?;
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| Error::UnsafePath("事务目录包含非 UTF-8 名称".into()))?;
        let meta = std::fs::symlink_metadata(entry.path())
            .map_err(|e| Error::Failed(format!("检查事务目录条目失败：{e}")))?;
        if crate::mc::install::cloning::is_reparse(&meta)
            || meta.file_type().is_symlink()
            || !meta.is_dir()
        {
            return Err(Error::UnsafePath("事务目录包含链接或非目录条目".into()));
        }
        if !is_valid_id(&name) {
            return Err(Error::UnsafePath("事务目录包含未知条目".into()));
        }
        ids.push(name);
    }
    ids.sort();
    if ids.len() > fs::MAX_JOURNAL_RECORDS {
        return Err(Error::UnsafePath("事务数量超过上限".into()));
    }
    Ok(ids)
}
