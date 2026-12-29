//! G12 依赖分组与保守分块二分。

use std::collections::{BTreeMap, BTreeSet};

use super::journal::{
    JournalGroup, JournalRecord, JournalRound, JournalTestResult, MAX_BISECT_ROUNDS,
};
use super::Error;
use super::inspect::{
    bisect_eval_range, BisectFileMeta, BisectLoaderEvidence, BisectRange, BisectVerdict,
};
use crate::mc::install::safe_fs::sanitize_text;

pub(crate) struct ModInput {
    pub(crate) name: String,
    pub(crate) meta: Result<BisectFileMeta, String>,
}

pub(crate) struct GroupOutcome {
    pub(crate) groups: Vec<JournalGroup>,
    pub(crate) blockers: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

struct Dsu {
    parent: Vec<usize>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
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
    match id.to_ascii_lowercase().as_str() {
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
    range: &BisectRange,
    loader: &BisectLoaderEvidence,
) -> BisectVerdict {
    match builtin {
        Builtin::Minecraft => bisect_eval_range(range, loader.mc.as_deref()),
        Builtin::Java => {
            if matches!(range, BisectRange::Any) {
                BisectVerdict::Match
            } else {
                BisectVerdict::Unknown
            }
        }
        Builtin::LoaderCurrent => bisect_eval_range(range, loader.loader_version.as_deref()),
        Builtin::LoaderOther => BisectVerdict::Unknown,
    }
}

fn push_blocker(blockers: &mut Vec<String>, text: String) {
    if !blockers.contains(&text) {
        blockers.push(text);
    }
}

pub(crate) fn build_groups(loader: &BisectLoaderEvidence, inputs: &[ModInput]) -> GroupOutcome {
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    if !loader.reliable || loader.loader.is_none() {
        push_blocker(
            &mut blockers,
            "加载器无法可靠确认，已拒绝执行依赖拆分".into(),
        );
    }
    for issue in &loader.issues {
        warnings.push(sanitize_text(issue, 220));
    }
    let mut meta_ok = true;
    for input in inputs {
        match &input.meta {
            Err(reason) => {
                meta_ok = false;
                push_blocker(
                    &mut blockers,
                    format!(
                        "无法可靠解析 Mod {} 的元数据：{}",
                        sanitize_text(&input.name, 80),
                        sanitize_text(reason, 180)
                    ),
                );
            }
            Ok(meta) => {
                if let Some(issue) = &meta.cross_format_issue {
                    meta_ok = false;
                    push_blocker(
                        &mut blockers,
                        format!(
                            "Mod {} 元数据格式无法确定：{}",
                            sanitize_text(&input.name, 80),
                            sanitize_text(issue, 180)
                        ),
                    );
                }
                if meta.legacy_mcmod {
                    meta_ok = false;
                    push_blocker(
                        &mut blockers,
                        format!(
                            "Mod {} 仅使用旧版 mcmod.info 元数据（来源：{}），依赖关系不完整，拒绝执行",
                            sanitize_text(&input.name, 80),
                            sanitize_text(&meta.formats.join("/"), 80)
                        ),
                    );
                }
                if meta.decls.is_empty() {
                    meta_ok = false;
                    push_blocker(
                        &mut blockers,
                        format!("Mod {} 未解析出任何 Mod ID", sanitize_text(&input.name, 80)),
                    );
                }
                for decl in &meta.decls {
                    if decl.nested {
                        meta_ok = false;
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {}（{}）声明嵌套 JAR，无法确认内部提供者，拒绝执行",
                                sanitize_text(&decl.id, 80),
                                sanitize_text(&input.name, 80)
                            ),
                        );
                    }
                    if let Some(reason) = &decl.uncertain {
                        meta_ok = false;
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {}（{}）元数据不确定：{}",
                                sanitize_text(&decl.id, 80),
                                sanitize_text(&input.name, 80),
                                sanitize_text(reason, 160)
                            ),
                        );
                    }
                }
            }
        }
    }

    let trusted_graph = meta_ok && loader.reliable && loader.loader.is_some();
    let mut dsu = Dsu::new(inputs.len());

    if trusted_graph {
        // 重复 ID：不同物理文件声明同一个顶层 ID 时拒绝执行。
        let mut id_files: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
        for (fi, input) in inputs.iter().enumerate() {
            if let Ok(meta) = &input.meta {
                for decl in &meta.decls {
                    id_files.entry(decl.id.clone()).or_default().insert(fi);
                }
            }
        }
        for (id, files) in &id_files {
            if files.len() > 1 {
                push_blocker(
                    &mut blockers,
                    format!(
                        "重复 Mod ID {} 同时出现在 {} 个启用文件中，拒绝执行",
                        sanitize_text(id, 80),
                        files.len()
                    ),
                );
            }
        }

        for (src_idx, input) in inputs.iter().enumerate() {
            let Ok(meta) = &input.meta else {
                continue;
            };
            for decl in &meta.decls {
                for dep in &decl.depends {
                    let dep_display = sanitize_text(&dep.id, 80);
                    if dep.conditional {
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {}（{}）存在条件依赖 {}，无法验证是否必需，拒绝执行",
                                sanitize_text(&decl.id, 80),
                                sanitize_text(&input.name, 80),
                                dep_display
                            ),
                        );
                        continue;
                    }
                    if matches!(dep.range, BisectRange::Unknown) {
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {} 的必需依赖 {} 版本范围无法判定，拒绝执行",
                                sanitize_text(&decl.id, 80),
                                dep_display
                            ),
                        );
                        continue;
                    }
                    if let Some(builtin) = builtin_kind(&dep.id, loader.loader.as_deref()) {
                        let verdict = builtin_verdict(builtin, &dep.range, loader);
                        if verdict != BisectVerdict::Match {
                            push_blocker(
                                &mut blockers,
                                format!(
                                    "Mod {} 的必需环境依赖 {} 无法验证满足，拒绝执行",
                                    sanitize_text(&decl.id, 80),
                                    dep_display
                                ),
                            );
                        }
                        continue;
                    }
                    // 收集所有可能提供者；同一物理文件只算一个提供者。
                    let mut providers: BTreeMap<usize, Vec<(bool, Option<String>)>> =
                        BTreeMap::new();
                    for (fi, pinput) in inputs.iter().enumerate() {
                        let Ok(pmeta) = &pinput.meta else {
                            continue;
                        };
                        for pdecl in &pmeta.decls {
                            if pdecl.id == dep.id {
                                providers
                                    .entry(fi)
                                    .or_default()
                                    .push((true, pdecl.version.clone()));
                            }
                            for p in &pdecl.provides {
                                if p.id == dep.id {
                                    providers
                                        .entry(fi)
                                        .or_default()
                                        .push((false, p.version.clone()));
                                }
                            }
                        }
                    }
                    if providers.is_empty() {
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {} 声明必需依赖 {}，但启用文件中没有可靠提供者，拒绝执行",
                                sanitize_text(&decl.id, 80),
                                dep_display
                            ),
                        );
                        continue;
                    }
                    if providers.len() > 1 {
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {} 的必需依赖 {} 存在多个提供者，无法可靠拆分分组，拒绝执行",
                                sanitize_text(&decl.id, 80),
                                dep_display
                            ),
                        );
                        continue;
                    }
                    let (&provider_idx, evidence) = providers.iter().next().expect("非空");
                    let version = if let Some((_, v)) = evidence.iter().find(|(primary, _)| *primary)
                    {
                        // 顶层 Mod ID 优先；版本未知仍视为无法验证。
                        v.clone()
                    } else {
                        let mut values: Vec<String> = Vec::new();
                        let mut all_some = true;
                        for (_, v) in evidence {
                            match v {
                                Some(ver) => values.push(ver.clone()),
                                None => {
                                    all_some = false;
                                    break;
                                }
                            }
                        }
                        if all_some && !values.is_empty() && values.iter().all(|v| v == &values[0])
                        {
                            Some(values[0].clone())
                        } else {
                            None
                        }
                    };
                    let Some(version) = version else {
                        push_blocker(
                            &mut blockers,
                            format!(
                                "Mod {} 的必需依赖 {} 缺少可靠版本证据，拒绝执行",
                                sanitize_text(&decl.id, 80),
                                dep_display
                            ),
                        );
                        continue;
                    };
                    match bisect_eval_range(&dep.range, Some(&version)) {
                        BisectVerdict::Match => dsu.union(src_idx, provider_idx),
                        BisectVerdict::Mismatch => {
                            push_blocker(
                                &mut blockers,
                                format!(
                                    "Mod {} 的必需依赖 {} 版本不匹配，拒绝执行",
                                    sanitize_text(&decl.id, 80),
                                    dep_display
                                ),
                            );
                        }
                        BisectVerdict::Unknown => {
                            push_blocker(
                                &mut blockers,
                                format!(
                                    "Mod {} 的必需依赖 {} 版本无法确认，拒绝执行",
                                    sanitize_text(&decl.id, 80),
                                    dep_display
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    let mut components: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..inputs.len() {
        let root = dsu.find(idx);
        components.entry(root).or_default().push(idx);
    }
    let mut groups = Vec::new();
    let mut used_labels: BTreeSet<String> = BTreeSet::new();
    for (_root, mut members) in components {
        members.sort_unstable();
        let mut ids: Vec<String> = Vec::new();
        for &idx in &members {
            if let Ok(meta) = &inputs[idx].meta {
                for decl in &meta.decls {
                    let id = decl.id.clone();
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        let files: Vec<String> = members
            .iter()
            .map(|&idx| inputs[idx].name.clone())
            .collect();
        let mut label = if ids.is_empty() {
            files
                .first()
                .cloned()
                .unwrap_or_else(|| "未识别 Mod".to_string())
        } else {
            ids.iter()
                .map(|id| sanitize_text(id, 80))
                .collect::<Vec<_>>()
                .join(" + ")
        };
        if used_labels.contains(&label) {
            label = format!(
                "{}（{}）",
                label,
                sanitize_text(files.first().map(String::as_str).unwrap_or("?"), 80)
            );
        }
        used_labels.insert(label.clone());
        groups.push(JournalGroup { label, files });
    }
    groups.sort_by(|a, b| {
        a.files
            .first()
            .cmp(&b.files.first())
            .then_with(|| a.label.cmp(&b.label))
    });
    GroupOutcome {
        groups,
        blockers,
        warnings,
    }
}

fn partition(candidates: &[usize], granularity: usize) -> Vec<Vec<usize>> {
    let len = candidates.len();
    let n = granularity.max(2).min(len.max(1));
    let base = len / n;
    let extra = len % n;
    let mut out = Vec::with_capacity(n);
    let mut pos = 0usize;
    for i in 0..n {
        let size = base + usize::from(i < extra);
        out.push(candidates[pos..pos + size].to_vec());
        pos += size;
    }
    out
}

fn round_files(record: &JournalRecord, group_indices: &[usize]) -> Vec<String> {
    let mut out = Vec::new();
    for &gi in group_indices {
        if let Some(group) = record.groups.get(gi) {
            for f in &group.files {
                if !out.contains(f) {
                    out.push(f.clone());
                }
            }
        }
    }
    out
}

pub(crate) fn compute_round(record: &JournalRecord) -> Result<JournalRound, Error> {
    if let Some(reason) = &record.algo.halted {
        return Err(Error::Finished(reason.clone()));
    }
    let candidates = &record.algo.candidate_groups;
    if candidates.len() <= 1 {
        return Err(Error::Finished("已达到不可再缩小状态".into()));
    }
    let granularity = record.algo.granularity.max(2).min(candidates.len());
    if record.algo.chunk_index >= granularity {
        return Err(Error::Finished("当前分块已全部测试".into()));
    }
    let chunks = partition(candidates, granularity);
    let tested_chunk = chunks
        .get(record.algo.chunk_index)
        .cloned()
        .ok_or_else(|| Error::InvalidState("二分分块状态异常".into()))?;
    let keep_groups: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|idx| !tested_chunk.contains(idx))
        .collect();
    if keep_groups.is_empty() {
        return Err(Error::InvalidState("二分保留集合为空".into()));
    }
    // 每轮从原始启用集合出发：禁用全部原始启用组减去 keep，而不是只禁用
    // 当前候选中的分块；否则已排除候选会重新参与实际测试并导致错误归因。
    let disable_groups: Vec<usize> = (0..record.groups.len())
        .filter(|idx| !keep_groups.contains(idx))
        .collect();
    if disable_groups.is_empty() {
        return Err(Error::InvalidState("本轮禁用集合为空".into()));
    }
    let keep = round_files(record, &keep_groups);
    let disable = round_files(record, &disable_groups);
    let mut changed_files = Vec::new();
    for name in &disable {
        if let Some(file) = record.files.iter().find(|f| &f.original_name == name) {
            changed_files.push(format!("{}/{}", record.target.mods_rel, file.disabled_name()));
        }
    }
    let warning = format!(
        "本轮将临时禁用 {} 个文件、保留 {} 个文件。执行前请确认外部启动的游戏已完全结束；不会自动启动或终止游戏。",
        disable.len(),
        keep.len()
    );
    Ok(JournalRound {
        round_id: record.algo.next_round_id,
        keep,
        disable,
        keep_groups,
        disable_groups,
        changed_files,
        warning,
    })
}

fn keep_key(keep_groups: &[usize]) -> String {
    keep_groups
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn labels_of(record: &JournalRecord, group_indices: &[usize]) -> String {
    let mut labels = Vec::new();
    for &idx in group_indices {
        if let Some(g) = record.groups.get(idx) {
            labels.push(sanitize_text(&g.label, 80));
        }
    }
    if labels.is_empty() {
        "（无）".into()
    } else {
        labels.join("、")
    }
}

pub(crate) struct FeedbackOutcome {
    pub(crate) history_line: String,
    pub(crate) terminal: bool,
}

pub(crate) fn commit_feedback(
    record: &mut JournalRecord,
    round_id: u64,
    answer: &str,
) -> Result<FeedbackOutcome, Error> {
    let round = record
        .current_round
        .clone()
        .ok_or_else(|| Error::InvalidState("当前没有待反馈轮次".into()))?;
    if round.round_id != round_id || record.algo.next_round_id != round_id {
        return Err(Error::PlanStale("反馈轮次已过期".into()));
    }
    if record.algo.halted.is_some() {
        return Err(Error::Finished("排错已结束".into()));
    }
    let answer_text = match answer {
        "reproduced" => "问题仍复现",
        "not_reproduced" => "问题未复现",
        "inconclusive" => "结果不确定",
        _ => return Err(Error::InvalidState("反馈类型无效".into())),
    };
    let keep_display = round
        .keep
        .iter()
        .map(|f| sanitize_text(f, 80))
        .collect::<Vec<_>>()
        .join("、");
    let disable_display = round
        .disable
        .iter()
        .map(|f| sanitize_text(f, 80))
        .collect::<Vec<_>>()
        .join("、");
    let prefix = format!(
        "第 {} 轮：保留 [{}]，禁用 [{}] → {}",
        round_id, keep_display, disable_display, answer_text
    );
    record.algo.next_round_id = round_id.saturating_add(1);
    if round_id >= MAX_BISECT_ROUNDS {
        record.algo.halted = Some("达到轮次上限，停止缩小候选".into());
        record.algo.chunk_index = 0;
        return Ok(FeedbackOutcome {
            history_line: format!("{prefix}；达到轮次上限，不缩小候选并停止"),
            terminal: true,
        });
    }

    if answer == "inconclusive" {
        return Ok(FeedbackOutcome {
            history_line: format!("{prefix}；不缩小候选"),
            terminal: false,
        });
    }
    let outcome = if answer == "reproduced" {
        "reproduced"
    } else {
        "not_reproduced"
    };
    let key = keep_key(&round.keep_groups);
    let prior = record
        .algo
        .tested
        .iter()
        .find(|t| t.key == key)
        .map(|t| t.outcome.clone());
    if prior.as_deref().is_some_and(|prev| prev != outcome) {
        record.algo.halted = Some("反馈与先前记录矛盾，已停止缩小候选".into());
        record.algo.chunk_index = 0;
        return Ok(FeedbackOutcome {
            history_line: format!(
                "{prefix}；与先前同一测试的结果矛盾，不缩小候选并停止"
            ),
            terminal: true,
        });
    }
    if let Some(slot) = record.algo.tested.iter_mut().find(|t| t.key == key) {
        slot.outcome = outcome.to_string();
    } else {
        record.algo.tested.push(JournalTestResult {
            key,
            outcome: outcome.to_string(),
        });
    }

    if outcome == "reproduced" {
        if round.keep_groups.is_empty() || round.keep_groups.len() >= record.algo.candidate_groups.len()
        {
            record.algo.halted = Some("候选集合未发生变化，停止缩小".into());
            record.algo.chunk_index = 0;
            return Ok(FeedbackOutcome {
                history_line: format!("{prefix}；候选未变化，停止"),
                terminal: true,
            });
        }
        record.algo.candidate_groups = round.keep_groups.clone();
        record.algo.granularity = 2;
        record.algo.chunk_index = 0;
        let new_labels = labels_of(record, &record.algo.candidate_groups);
        if record.algo.candidate_groups.len() <= 1 {
            record.algo.halted = Some("已缩小到单个候选组，无法继续拆分".into());
            Ok(FeedbackOutcome {
                history_line: format!("{prefix}；候选缩小为 [{new_labels}]，达到不可再缩小状态"),
                terminal: true,
            })
        } else {
            Ok(FeedbackOutcome {
                history_line: format!("{prefix}；候选缩小为 [{new_labels}]"),
                terminal: false,
            })
        }
    } else {
        let cand_len = record.algo.candidate_groups.len();
        let granularity = record.algo.granularity.max(2).min(cand_len.max(1));
        record.algo.chunk_index += 1;
        if record.algo.chunk_index >= granularity {
            if granularity >= cand_len {
                record.algo.halted = Some(
                    "各分块互补测试均未单独复现，保留跨组冲突可能，无法继续缩小".into(),
                );
                record.algo.chunk_index = 0;
                Ok(FeedbackOutcome {
                    history_line: format!(
                        "{prefix}；各分块均未复现，保留候选 [{}]，保留跨组冲突可能",
                        labels_of(record, &record.algo.candidate_groups)
                    ),
                    terminal: true,
                })
            } else {
                let next = (granularity.saturating_mul(2)).min(cand_len).max(2);
                record.algo.granularity = next;
                record.algo.chunk_index = 0;
                Ok(FeedbackOutcome {
                    history_line: format!(
                        "{prefix}；增加分块粒度到 {next}，继续尝试逐块移除"
                    ),
                    terminal: false,
                })
            }
        } else {
            Ok(FeedbackOutcome {
                history_line: format!("{prefix}；保留原候选，继续互补集合测试"),
                terminal: false,
            })
        }
    }
}
