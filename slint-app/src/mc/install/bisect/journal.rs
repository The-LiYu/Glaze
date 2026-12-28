//! G12 持久事务日志：不可变、递增的完整快照与摘要链。

use serde::{Deserialize, Serialize};
use std::fs as std_fs;

use super::fs::{self, DirId};
use super::Error;
use crate::net::Progress;

pub(crate) const SCHEMA: u32 = 1;
pub(crate) const GENESIS_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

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

pub(crate) struct JournalChain {
    pub(crate) txn: fs::TxnDir,
    pub(crate) last_seq: u64,
    pub(crate) last_hash: String,
}

pub(crate) struct LoadedJournal {
    pub(crate) txn: fs::TxnDir,
    pub(crate) record: JournalRecord,
    pub(crate) last_seq: u64,
    pub(crate) last_hash: String,
    pub(crate) record_hashes: Vec<String>,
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
            | ("Applying", "Finished")
            | ("AwaitingFeedback", "Restoring")
            | ("AwaitingFeedback", "RecoveryRequired")
            | ("AwaitingFeedback", "Finished")
            | ("Restoring", "Ready")
            | ("Restoring", "RecoveryRequired")
            | ("Restoring", "Finished")
            | ("RecoveryRequired", "Restoring")
            | ("RecoveryRequired", "Finished")
    )
}

fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn valid_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name != ".tmp"
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.chars().any(|c| c.is_control())
        && !name.ends_with(' ')
        && !name.ends_with('.')
}

fn valid_op_shape(op: &JournalOp, file: &JournalFile) -> bool {
    if op.from != file.current_name {
        return false;
    }
    match op.kind.as_str() {
        "disable" => {
            file.original_enabled
                && file.modifiable
                && op.from == file.original_name
                && op.to == file.disabled_name()
        }
        "restore" => {
            file.original_enabled
                && file.modifiable
                && op.to == file.original_name
                && op.from == file.disabled_name()
        }
        _ => false,
    }
}

fn validate_record(
    record: &JournalRecord,
    expected_id: &str,
    expected_seq: u64,
    expected_prev: &str,
    prev_phase: Option<&str>,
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
    match prev_phase {
        Some(prev) if !valid_transition(prev, &record.phase) => {
            return Err(Error::UnsafePath("事务日志状态迁移非法".into()));
        }
        None if record.phase != "Ready" => {
            return Err(Error::UnsafePath("事务日志初始阶段必须为 Ready".into()));
        }
        _ => {}
    }
    if record.files.len() > fs::MAX_MOD_FILES {
        return Err(Error::UnsafePath("事务日志文件数超过上限".into()));
    }
    if !valid_sha256(&record.plan_digest) {
        return Err(Error::UnsafePath("计划摘要格式无效".into()));
    }
    let mut names = std::collections::BTreeSet::new();
    for file in &record.files {
        if !valid_file_name(&file.original_name)
            || !valid_file_name(&file.current_name)
            || !valid_sha256(&file.sha256)
        {
            return Err(Error::UnsafePath("事务日志文件记录无效".into()));
        }
        if file.original_enabled {
            if !file.modifiable
                || (file.current_name != file.original_name
                    && file.current_name != file.disabled_name())
            {
                return Err(Error::UnsafePath("事务日志启用文件状态无效".into()));
            }
        } else if file.modifiable || file.current_name != file.original_name {
            return Err(Error::UnsafePath("事务日志禁用/其他文件状态无效".into()));
        }
        if !names.insert(file.original_name.clone()) {
            return Err(Error::UnsafePath("事务日志文件重复".into()));
        }
    }
    let enabled: std::collections::BTreeSet<&str> = record
        .files
        .iter()
        .filter(|f| f.original_enabled && f.modifiable)
        .map(|f| f.original_name.as_str())
        .collect();
    for group in &record.groups {
        if group.files.is_empty() {
            return Err(Error::UnsafePath("事务日志分组为空".into()));
        }
        for f in &group.files {
            if !enabled.contains(f.as_str()) {
                return Err(Error::UnsafePath("事务日志分组成员无效".into()));
            }
        }
    }
    let mut seen_candidates = std::collections::BTreeSet::new();
    for &idx in &record.algo.candidate_groups {
        if idx >= record.groups.len() || !seen_candidates.insert(idx) {
            return Err(Error::UnsafePath("事务日志候选分组无效".into()));
        }
    }
    if record.algo.granularity < 2 || record.algo.chunk_index >= record.algo.granularity.max(1) {
        return Err(Error::UnsafePath("事务日志二分状态无效".into()));
    }
    if record.algo.next_round_id == 0 {
        return Err(Error::UnsafePath("事务日志轮次无效".into()));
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
        if !valid_op_shape(intent, file)
            || intent.volume != file.volume
            || intent.index != file.index
            || intent.size != file.size
            || intent.sha256 != file.sha256
        {
            return Err(Error::UnsafePath("事务日志改名意图与文件记录不一致".into()));
        }
    }
    if let Some(fb) = &record.pending_feedback {
        let Some(round) = record.current_round.as_ref() else {
            return Err(Error::UnsafePath("事务日志反馈缺少当前轮次".into()));
        };
        if fb.round_id != round.round_id
            || !matches!(fb.answer.as_str(), "reproduced" | "not_reproduced" | "inconclusive")
        {
            return Err(Error::UnsafePath("事务日志待处理反馈无效".into()));
        }
    }
    match record.phase.as_str() {
        "Applying" | "AwaitingFeedback" => {
            let Some(round) = record.current_round.as_ref() else {
                return Err(Error::UnsafePath("事务日志缺少当前轮次".into()));
            };
            if round.round_id != record.algo.next_round_id {
                return Err(Error::UnsafePath("事务日志轮次编号不一致".into()));
            }
            if round
                .keep_groups
                .iter()
                .chain(round.disable_groups.iter())
                .any(|idx| *idx >= record.groups.len())
            {
                return Err(Error::UnsafePath("事务日志轮次分组索引无效".into()));
            }
        }
        "Ready" | "Finished" => {
            if record.current_round.is_some()
                || !record.pending_restore.is_empty()
                || record.pending_intent.is_some()
                || record.pending_feedback.is_some()
            {
                return Err(Error::UnsafePath(
                    "事务日志终结状态仍残留未完成操作".into(),
                ));
            }
        }
        _ => {}
    }
    if record.phase == "Finished" && !record.pending_restore.is_empty() {
        return Err(Error::UnsafePath("事务日志完成状态仍待恢复".into()));
    }
    Ok(())
}

pub(crate) fn write_new(
    chain: &mut JournalChain,
    record: &mut JournalRecord,
    progress: &Progress,
) -> Result<(), Error> {
    if progress.cancelled() {
        return Err(Error::Cancelled);
    }
    let next_seq = chain
        .last_seq
        .checked_add(1)
        .ok_or_else(|| Error::Failed("事务日志序号溢出".into()))?;
    record.seq = next_seq;
    record.prev_hash = chain.last_hash.clone();
    let bytes = serde_json::to_vec(record)
        .map_err(|e| Error::Failed(format!("序列化事务日志失败：{e}")))?;
    let name = format!("{next_seq:08}.json");
    fs::write_file_atomic(&chain.txn, &name, &bytes, progress)?;
    chain.last_seq = next_seq;
    chain.last_hash = fs::sha256_hex(&bytes);
    Ok(())
}

pub(crate) fn load_txn(base: &fs::JournalBase, id: &str) -> Result<LoadedJournal, Error> {
    load_txn_optional(base, id)?.ok_or_else(|| Error::UnsafePath("事务日志为空".into()))
}

/// 允许事务目录尚未发布首条正式日志（崩溃在首次发布前）：返回 Ok(None)。
/// 已发布日志的损坏或异常仍 fail-closed 返回 Err。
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
    drop(handle);
    if !fs::same_path(&canonical, &fs::canonical_child(&base.bisect_canonical, id)) {
        return Err(Error::UnsafePath("事务目录解析路径异常".into()));
    }
    let txn = fs::TxnDir {
        path: txn_path,
        canonical,
        id: dir_id,
    };
    let (raw_records, _) = fs::read_txn_records(&txn.path, Some(txn.id))?;
    if raw_records.is_empty() {
        return Ok(None);
    }
    let mut prev_hash = GENESIS_HASH.to_string();
    let mut prev_phase: Option<String> = None;
    let mut last: Option<JournalRecord> = None;
    let mut last_seq = 0u64;
    let mut record_hashes = Vec::new();
    for (seq, bytes) in raw_records {
        let record: JournalRecord = serde_json::from_slice(&bytes)
            .map_err(|e| Error::UnsafePath(format!("事务日志结构损坏：{e}")))?;
        validate_record(
            &record,
            id,
            seq,
            &prev_hash,
            prev_phase.as_deref(),
        )?;
        prev_hash = fs::sha256_hex(&bytes);
        record_hashes.push(prev_hash.clone());
        prev_phase = Some(record.phase.clone());
        last_seq = seq;
        last = Some(record);
    }
    let record = last.ok_or_else(|| Error::UnsafePath("事务日志为空".into()))?;
    Ok(Some(LoadedJournal {
        txn,
        record,
        last_seq,
        last_hash: prev_hash,
        record_hashes,
    }))
}

pub(crate) fn list_txn_ids(base: &fs::JournalBase) -> Result<Vec<String>, Error> {
    fs::verify_base_identity(base)?;
    let rd = std_fs::read_dir(&base.bisect_path)
        .map_err(|e| Error::Failed(format!("读取事务目录失败：{e}")))?;
    let mut ids = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| Error::Failed(format!("读取事务目录失败：{e}")))?;
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| Error::UnsafePath("事务目录包含非 UTF-8 名称".into()))?;
        let meta = std_fs::symlink_metadata(entry.path())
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
