//! 资源页所选文件的必需依赖。浏览用的推荐版本不参与安装决策。
use super::install::resource_target::{self, Stage, StrictFile};
use crate::{curseforge, modrinth, net};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
struct Requirement {
    project: String,
    pin: Option<String>,
    optional: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ModFile {
    pub project: String,
    pub fname: String,
    pub sha1: String,
    pub size: u64,
    pub url: String,
    pub cf_id: u64,
    pub(crate) version: String,
    games: Vec<String>,
    loaders: Vec<String>,
    rank: u32,
    requires: Vec<Requirement>,
}

impl ModFile {
    pub fn has_deps(&self) -> bool {
        !self.requires.is_empty()
    }

    pub fn preferred(files: &[Self]) -> Option<Self> {
        files.iter().min_by_key(|f| f.rank).cloned()
    }

    fn task(&self, stage: &Path, mirror: &net::Mirror) -> net::DlTask {
        let mut task = net::DlTask::new(
            mirror,
            &self.url,
            stage.join(&self.fname),
            Some(self.sha1.clone()),
            self.size,
        );
        // 仅对 API 已给出公开直链的文件备选同一 CDN，保留原始路径和校验值。
        if self.cf_id != 0 && !self.url.contains(['?', '#']) {
            if let Some(path) = self.url.strip_prefix("https://edge.forgecdn.net/files/") {
                task.alt_url = Some(format!("https://mediafilez.forgecdn.net/files/{path}"));
            }
        }
        task
    }

    pub fn mr(v: &modrinth::Version, f: &modrinth::File) -> Self {
        Self {
            project: v.project_id.clone(),
            version: v.id.clone(),
            fname: f.filename.clone(),
            size: f.size,
            url: f.url.clone(),
            sha1: f.hashes.get("sha1").cloned().unwrap_or_default(),
            games: v.game_versions.clone(),
            loaders: v.loaders.clone(),
            cf_id: 0,
            rank: match v.version_type.as_str() {
                "release" => 1,
                "beta" => 2,
                _ => 3,
            },
            requires: v
                .dependencies
                .iter()
                .filter(|d| matches!(d.dependency_type.as_str(), "required" | "optional"))
                .map(|d| Requirement {
                    project: d.project_id.clone().unwrap_or_default(),
                    pin: d.version_id.clone().filter(|s| !s.is_empty()),
                    optional: d.dependency_type == "optional",
                })
                .collect(),
        }
    }

    pub fn cf(f: &curseforge::CfFile) -> Self {
        Self {
            project: f.mod_id.to_string(),
            version: f.id.to_string(),
            cf_id: f.id,
            fname: f.file_name.clone(),
            size: f.file_length,
            url: f.download_url.clone().unwrap_or_default(),
            sha1: f.sha1(),
            games: f.game_versions.clone(),
            loaders: f.game_versions.clone(),
            rank: f.release_type,
            requires: f
                .dependencies
                .iter()
                .filter(|d| matches!(d.relation_type, 2 | 3))
                .map(|d| Requirement {
                    project: d.mod_id.to_string(),
                    pin: None,
                    optional: d.relation_type == 2,
                })
                .collect(),
        }
    }

    pub(crate) fn supports(&self, mc: &str, loader: &str) -> bool {
        self.games.iter().any(|g| g == mc)
            && self.loaders.iter().any(|l| l.eq_ignore_ascii_case(loader))
    }
}

type Snapshot = BTreeMap<String, (u64, std::time::SystemTime)>;

fn snapshot(dir: &Path) -> Result<Snapshot, String> {
    let mut found = BTreeMap::new();
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        other => other.map_err(|e| format!("读取 mods 目录失败：{e}"))?,
    };
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".jar") || lower.ends_with(".jar.disabled") {
            let meta = fs::metadata(entry.path()).map_err(|e| format!("{name}：{e}"))?;
            found.insert(
                name,
                (meta.len(), meta.modified().map_err(|e| e.to_string())?),
            );
        }
    }
    Ok(found)
}

pub(crate) struct ResolveOptions<'a> {
    pub roots: &'a [ModFile],
    pub mc: &'a str,
    pub loader: &'a str,
    pub selected: &'a HashSet<String>,
    /// 已选但旧文件处于禁用状态的项目；其他根的必需依赖命中时必须阻断。
    pub disabled_roots: &'a HashSet<String>,
    pub allow_optional: bool,
}

pub(crate) struct Plan {
    pub dir: PathBuf,
    before: Snapshot,
    pub missing: Vec<ModFile>,
    pub reused: Vec<String>,
    pub optional: Vec<String>,
    pub old: Option<String>,
    exclude: HashSet<String>,
}

impl Plan {
    pub fn new(dir: PathBuf) -> Result<Self, String> {
        let before = snapshot(&dir)?;
        Ok(Self {
            dir,
            before,
            missing: Vec::new(),
            reused: Vec::new(),
            optional: Vec::new(),
            old: None,
            exclude: HashSet::new(),
        })
    }

    /// 批量更新时，选中的旧文件会在同一事务里被替换，不参与已安装前置的匹配。
    pub(crate) fn exclude_installed(&mut self, names: impl IntoIterator<Item = String>) {
        self.exclude.extend(names);
    }

    fn add_optional(
        &mut self,
        req: &Requirement,
        chosen: &HashMap<String, String>,
        pins: &mut HashMap<String, Vec<Option<String>>>,
    ) {
        let id = &req.project;
        if id.is_empty() || id == "0" || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return;
        }
        if let Some(list) = pins.get_mut(id) {
            if !list.contains(&req.pin) {
                list.push(req.pin.clone());
            }
        } else if !chosen.contains_key(id) {
            pins.insert(id.clone(), vec![req.pin.clone()]);
            self.optional.push(id.clone());
        }
    }

    fn remove_optional(
        &mut self,
        id: &str,
        pins: &mut HashMap<String, Vec<Option<String>>>,
    ) {
        pins.remove(id);
        self.optional.retain(|x| x != id);
    }

    // 先按长度缩小范围，只对候选文件读盘。改名和中文前缀均不影响哈希匹配。
    fn installed(&self, candidates: &[ModFile]) -> Result<Option<(usize, String)>, String> {
        let mut hit = None;
        for (name, (size, _)) in &self.before {
            if self.exclude.contains(name) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            let stem = lower.strip_suffix(".disabled").unwrap_or(&lower);
            let same_name = candidates
                .iter()
                .any(|c| !c.fname.is_empty() && stem.ends_with(&c.fname.to_ascii_lowercase()));
            if !same_name && !candidates.iter().any(|c| c.size == *size || c.size == 0) {
                continue;
            }
            let hash =
                net::sha1_of(&self.dir.join(name)).ok_or_else(|| format!("无法校验 {name}"))?;
            if let Some(index) = candidates
                .iter()
                .position(|c| c.sha1.eq_ignore_ascii_case(&hash))
            {
                if lower.ends_with(".disabled") {
                    return Err(format!("{name} 已禁用，请先在 Mod 管理中启用或移除。"));
                }
                if hit.is_some() {
                    return Err(format!(
                        "发现多个已安装版本（含 {name}），请先在 Mod 管理中处理。"
                    ));
                }
                hit = Some((index, name.clone()));
            } else if same_name {
                return Err(format!(
                    "{name} 与来源文件的校验值不符，请先检查，无需重复安装。"
                ));
            }
        }
        Ok(hit)
    }

    pub fn check_main(&mut self, root: &ModFile, previous: &[ModFile]) -> Result<(), String> {
        validate(root)?;
        if let Some((_, name)) = self.installed(std::slice::from_ref(root))? {
            return Err(format!("已安装 {name}，无需重复下载。"));
        }
        self.old = self.installed(previous)?.map(|(_, name)| name);
        Ok(())
    }

    pub async fn resolve(
        &mut self,
        root: &ModFile,
        mc: &str,
        loader: &str,
        prog: &net::Progress,
        fetch: impl AsyncFnMut(&str) -> Result<Vec<ModFile>, String>,
        selected: &HashSet<String>,
    ) -> Result<(), String> {
        let disabled_roots = HashSet::new();
        self.resolve_roots(
            ResolveOptions {
                roots: std::slice::from_ref(root),
                mc,
                loader,
                selected,
                disabled_roots: &disabled_roots,
                allow_optional: true,
            },
            prog,
            fetch,
        )
        .await
    }

    /// 多根共享解析：先填入所有选定项目的目标版本，再合并必需依赖。
    /// `allow_optional = false` 时不处理可选前置（批量更新禁止自动可选）。
    pub(crate) async fn resolve_roots(
        &mut self,
        opts: ResolveOptions<'_>,
        prog: &net::Progress,
        mut fetch: impl AsyncFnMut(&str) -> Result<Vec<ModFile>, String>,
    ) -> Result<(), String> {
        let ResolveOptions {
            roots,
            mc,
            loader,
            selected,
            disabled_roots,
            allow_optional,
        } = opts;
        self.missing.clear();
        self.reused.clear();
        self.optional.clear();
        if roots.is_empty() {
            return Ok(());
        }
        let mut chosen: HashMap<String, String> = HashMap::new();
        for root in roots {
            if chosen.contains_key(&root.project) {
                return Err(format!("重复选择项目 {}", root.project));
            }
            chosen.insert(root.project.clone(), root.version.clone());
        }
        let mut optional_pins: HashMap<String, Vec<Option<String>>> = HashMap::new();
        let mut required: VecDeque<(Requirement, Option<String>)> = VecDeque::new();
        let mut optional: VecDeque<String> = VecDeque::new();
        let mut queued: HashSet<String> = HashSet::new();
        for root in roots {
            for req in &root.requires {
                if req.optional {
                    if !allow_optional {
                        continue;
                    }
                    self.add_optional(req, &chosen, &mut optional_pins);
                    queue_if_selected(
                        &req.project,
                        selected,
                        &chosen,
                        &optional_pins,
                        &mut queued,
                        &mut optional,
                    );
                } else {
                    required.push_back((req.clone(), None));
                }
            }
        }
        if allow_optional {
            if required.is_empty() && optional.is_empty() {
                return Ok(());
            }
            if mc.is_empty() || !matches!(loader, "fabric" | "quilt" | "forge" | "neoforge") {
                return Err("请先选择已安装加载器的游戏实例。".into());
            }
            let root = &roots[0];
            if !root.supports(mc, loader) {
                return Err(format!(
                    "所选文件未声明支持 Minecraft {mc} / {loader}，无法匹配前置。"
                ));
            }
        } else {
            if mc.is_empty() || !matches!(loader, "fabric" | "quilt" | "forge" | "neoforge") {
                return Err("请先选择已安装加载器的游戏实例。".into());
            }
            for root in roots {
                if !root.supports(mc, loader) {
                    return Err(format!(
                        "所选文件 {} 未声明支持 Minecraft {mc} / {loader}，无法匹配前置。",
                        root.fname
                    ));
                }
            }
            if required.is_empty() {
                return Ok(());
            }
        }
        loop {
            prog.ensure_not_cancelled()?;
            let (req, is_optional, origin) = if let Some((req, origin)) = required.pop_front() {
                (req, false, origin)
            } else if allow_optional {
                if let Some(id) = optional.pop_front() {
                    (
                        Requirement {
                            project: id.clone(),
                            pin: None,
                            optional: true,
                        },
                        true,
                        Some(id),
                    )
                } else {
                    break;
                }
            } else {
                break;
            };
            let id = req.project;
            if is_optional && (!optional_pins.contains_key(&id) || chosen.contains_key(&id)) {
                continue;
            }
            if id.is_empty() || id == "0" || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(format!(
                    "缺少有效的前置项目编号，请手动核对版本 {}",
                    req.pin.unwrap_or_default()
                ));
            }
            let pin = if is_optional || (req.pin.is_none() && selected.contains(&id)) {
                let mut pin = None;
                for v in optional_pins.get(&id).into_iter().flatten().flatten() {
                    if let Some(other) = &pin {
                        if other != v {
                            return Err(format!(
                                "可选前置 {id} 声明了不同版本，请手动选择。"
                            ));
                        }
                    } else {
                        pin = Some(v.clone());
                    }
                }
                pin
            } else {
                req.pin
            };
            let selected_pin_conflict = !is_optional
                && selected.contains(&id)
                && optional_pins.get(&id).is_some_and(|pins| {
                    pin.as_ref()
                        .is_some_and(|req_pin| pins.iter().flatten().any(|v| v != req_pin))
                });
            if selected_pin_conflict {
                return Err(format!("前置 {id} 需要不同版本，请手动选择。"));
            }
            if let Some(ver) = chosen.get(&id) {
                if pin.as_ref().is_some_and(|pin| pin != ver) {
                    return Err(format!("前置 {id} 需要不同版本，请手动选择。"));
                }
                if !is_optional && disabled_roots.contains(&id) {
                    return Err(format!(
                        "必需前置 {id} 对应的已选项目当前已禁用，请先启用或取消选择。"
                    ));
                }
                if !is_optional && origin.as_deref() != Some(id.as_str()) {
                    self.remove_optional(&id, &mut optional_pins);
                }
                continue;
            }
            if chosen.len() > 64 {
                return Err("前置项目超过 64 个，请手动核对。".into());
            }
            let kind = if is_optional {
                "可选前置"
            } else {
                "必需前置"
            };
            prog.set_label(&format!("检查{kind}（{id}）"));
            let files = fetch(&id).await.map_err(|e| {
                if is_optional {
                    format!("可选前置 {id} 查询失败：{e}")
                } else {
                    format!("前置 {id} 查询失败：{e}")
                }
            })?;
            prog.ensure_not_cancelled()?;
            let allowed = |f: &ModFile| {
                f.project == id
                    && f.supports(mc, loader)
                    && pin.as_ref().is_none_or(|v| v == &f.version)
            };
            let file = if let Some((index, name)) = self.installed(&files)? {
                let f = &files[index];
                if !allowed(f) {
                    return Err(if is_optional {
                        format!("已安装的 {name} 不满足可选前置要求，请先核对版本。")
                    } else {
                        format!("已安装的 {name} 不满足前置要求，请先核对版本。")
                    });
                }
                self.reused.push(name);
                f
            } else {
                let f = files
                    .iter()
                    .filter(|f| allowed(f))
                    .min_by_key(|f| f.rank)
                    .ok_or_else(|| {
                        if is_optional {
                            format!("可选前置 {id} 没有符合要求的 {mc} / {loader} 文件。")
                        } else {
                            format!("前置 {id} 没有符合要求的 {mc} / {loader} 文件。")
                        }
                    })?;
                validate(f)?;
                if roots
                    .iter()
                    .any(|r| r.fname.eq_ignore_ascii_case(&f.fname))
                    || self
                        .missing
                        .iter()
                        .any(|m| m.fname.eq_ignore_ascii_case(&f.fname))
                {
                    return Err(format!("多个项目使用相同文件名 {}", f.fname));
                }
                self.missing.push(f.clone());
                f
            };
            chosen.insert(id.clone(), file.version.clone());
            if !is_optional {
                self.remove_optional(&id, &mut optional_pins);
            }
            for child in &file.requires {
                if child.optional {
                    if !allow_optional {
                        continue;
                    }
                    self.add_optional(child, &chosen, &mut optional_pins);
                    queue_if_selected(
                        &child.project,
                        selected,
                        &chosen,
                        &optional_pins,
                        &mut queued,
                        &mut optional,
                    );
                } else {
                    required.push_back((child.clone(), origin.clone()));
                }
            }
        }
        for id in &self.optional {
            let Some(ver) = chosen.get(id) else {
                continue;
            };
            for pin in optional_pins.get(id).into_iter().flatten().flatten() {
                if pin != ver {
                    return Err(format!("可选前置 {id} 需要不同版本，请手动选择。"));
                }
            }
        }
        Ok(())
    }

    pub fn check_snapshot(&self) -> Result<(), String> {
        if snapshot(&self.dir)? != self.before {
            return Err("检查后 mods 目录有变化，请重新选择文件。".into());
        }
        Ok(())
    }
}

fn queue_if_selected(
    id: &str,
    selected: &HashSet<String>,
    chosen: &HashMap<String, String>,
    pins: &HashMap<String, Vec<Option<String>>>,
    queued: &mut HashSet<String>,
    queue: &mut VecDeque<String>,
) {
    if selected.contains(id)
        && !chosen.contains_key(id)
        && pins.contains_key(id)
        && queued.insert(id.to_string())
    {
        queue.push_back(id.to_string());
    }
}

fn validate(f: &ModFile) -> Result<(), String> {
    if !f.fname.to_ascii_lowercase().ends_with(".jar")
        || f.fname.contains(['/', '\\', ':', '\0'])
        || f.fname.len() <= 4
        || f.fname.trim() != f.fname
    {
        return Err(format!("无效的模组文件名：{}", f.fname));
    }
    if f.sha1.len() != 40 || !f.sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{} 缺少有效的 SHA-1，无法校验。", f.fname));
    }
    Ok(())
}

pub(crate) async fn versions(
    cf: bool,
    ua: &str,
    id: &str,
    mc: &str,
    loader: &str,
) -> Result<Vec<ModFile>, String> {
    if cf {
        Ok(curseforge::files(id, mc, loader, 0)
            .await?
            .iter()
            .map(ModFile::cf)
            .collect())
    } else {
        Ok(modrinth::version_list(ua, id, mc, loader, 0)
            .await?
            .iter()
            .filter_map(|v| modrinth::file_of(v).map(|f| ModFile::mr(v, &f)))
            .collect())
    }
}

pub(crate) async fn ensure_url(f: &mut ModFile) -> Result<(), String> {
    if f.url.trim().is_empty() && f.cf_id != 0 {
        f.url = curseforge::download_url(&f.project, f.cf_id)
            .await
            .unwrap_or_default();
    }
    if !f.url.starts_with("https://") {
        return Err(format!(
            "{} 没有可用的下载链接，请到项目页手动下载。",
            f.fname
        ));
    }
    Ok(())
}

// 整批校验完成后才把文件移进 mods，最后提交主模组。
impl Plan {
    pub async fn install(
        &self,
        root: &ModFile,
        prog: &net::Progress,
        emitter: &crate::report::Emitter,
        threads: usize,
        main: Option<&super::resource_file::Plan>,
        verify: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        prog.ensure_not_cancelled()?;
        self.check_snapshot()?;
        if main.is_none() {
            fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        }
        verify()?;
        let stage =
            Stage::create(&self.dir).map_err(|e| format!("创建暂存目录失败：{e}"))?;
        let stage_path = stage.path().to_path_buf();
        let files: Vec<_> = self.missing.iter().chain([root]).collect();
        let mirror = net::Mirror::new("official", "");
        let tasks = files.iter().map(|f| f.task(&stage_path, &mirror)).collect();
        prog.set_label("下载模组与必需前置");
        let result = net::download_all(Some(emitter.clone()), tasks, prog, threads)
            .await
            .and_then(|_| {
                self.publish_checked(&stage_path, &files, prog, main, verify)
            });
        let backup = stage_path.join("original");
        let backup_present = match fs::symlink_metadata(&backup) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        };
        let mut stage_slot = Some(stage);
        if result.is_ok() || !backup_present {
            let expected = if result.is_ok() {
                main.and_then(|plan| plan.original_identity())
            } else {
                None
            };
            let stems: Vec<String> = files.iter().map(|f| f.fname.clone()).collect();
            if let Some(stage) = stage_slot.take() {
                if let Err(e) = stage.cleanup(&stems, expected) {
                    crate::log_warn!("暂存目录未清理 {}：{e}", stage_path.display());
                }
            }
        } else {
            crate::log_warn!(
                "暂存目录已保留 {}：原文件备份仍在，未清理",
                stage_path.display()
            );
            stage_slot.take();
        }
        result
    }

    #[cfg(test)]
    fn publish(&self, stage: &Path, files: &[&ModFile], prog: &net::Progress) -> Result<(), String> {
        self.publish_checked(stage, files, prog, None, || Ok(()))
    }

    fn publish_checked(
        &self,
        stage: &Path,
        files: &[&ModFile],
        prog: &net::Progress,
        main: Option<&super::resource_file::Plan>,
        verify: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        verify()?;
        prog.set_label("核对本地模组");
        self.check_snapshot()?;
        // 同一 Mod 的另一来源或列表外旧版可能无法按哈希反查。落盘前再按 JAR 内声明的 ID 拦截。
        let mut ids = HashMap::new();
        for name in self.before.keys() {
            prog.ensure_not_cancelled()?;
            if Some(name) != self.old.as_ref() {
                let id = super::mods::mod_id(&self.dir.join(name));
                if !id.is_empty() {
                    ids.insert(id, name);
                }
            }
        }
        for file in files {
            prog.ensure_not_cancelled()?;
            let id = super::mods::mod_id(&stage.join(&file.fname));
            if !id.is_empty() {
                if let Some(other) = ids.insert(id, &file.fname) {
                    return Err(format!(
                        "{} 与 {other} 的 Mod ID 相同，已停止安装，请先核对。",
                        file.fname
                    ));
                }
            }
        }
        self.check_snapshot()?;
        verify()?;
        prog.ensure_not_cancelled()?;
        let mut added = Vec::new();
        let result = (|| {
            let (primary, dependencies) = files.split_last().ok_or("缺少主模组")?;
            for f in if main.is_some() { dependencies } else { files } {
                prog.ensure_not_cancelled()?;
                let dest = self.dir.join(&f.fname);
                let incoming = stage.join(&f.fname);
                let mut identity = StrictFile::open(&incoming, "模组文件", None)
                    .map_err(|e| format!("安装 {} 失败：{e}", f.fname))?;
                let matched = identity
                    .verify_checked(&incoming, |file| {
                        resource_target::sha1_hex_handle(file)
                            .is_ok_and(|sha| sha.eq_ignore_ascii_case(&f.sha1))
                    })
                    .map_err(|e| format!("安装 {} 失败：{e}", f.fname))?;
                if !matched {
                    return Err(format!("安装 {} 失败：文件摘要不符", f.fname));
                }
                identity
                    .move_to(&incoming, &dest)
                    .map_err(|e| format!("安装 {} 失败：{e}", f.fname))?;
                added.push((dest, identity));
            }
            if let Some(main) = main {
                let incoming = stage.join(&primary.fname);
                if !main.new.matches(&incoming) {
                    return Err("主模组摘要不符，已停止安装".to_string());
                }
                verify()?;
                main.publish(&incoming, &stage.join("original"), prog)?;
            } else if let Some(old) = &self.old {
                let old_path = self.dir.join(old);
                let mut old_file = StrictFile::open(&old_path, "旧模组", None)
                    .map_err(|e| format!("移除旧版本 {old} 失败：{e}"))?;
                old_file
                    .remove_at(&old_path)
                    .map_err(|e| format!("移除旧版本 {old} 失败：{e}"))?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            let mut errors = vec![e];
            for (added, identity) in added.iter_mut().rev() {
                if let Err(err) = identity.remove_at(added) {
                    errors.push(format!("回滚 {} 失败：{err}", added.display()));
                }
            }
            return Err(errors.join("\n"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};
    use std::io::Write;

    fn fixture() -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp/mod-deps/tests")
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn req(id: &str, pin: Option<&str>, optional: bool) -> Requirement {
        Requirement {
            project: id.into(),
            pin: pin.map(str::to_owned),
            optional,
        }
    }

    fn selected(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn file_with(id: &str, v: &str, requires: Vec<Requirement>) -> ModFile {
        let mut f = file(id, v, &[]);
        f.requires = requires;
        f
    }

    fn file(id: &str, v: &str, children: &[&str]) -> ModFile {
        ModFile {
            project: id.into(),
            version: v.into(),
            fname: format!("{id}-{v}.jar"),
            games: vec!["1.21".into()],
            loaders: vec!["fabric".into()],
            sha1: format!("{:x}", Sha1::digest(format!("{id}-{v}"))),
            size: (id.len() + 1 + v.len()) as u64,
            rank: 1,
            requires: children
                .iter()
                .map(|c| Requirement {
                    project: c.to_string(),
                    pin: None,
                    optional: false,
                })
                .collect(),
            ..Default::default()
        }
    }

    async fn solve(
        dir: PathBuf,
        root: &ModFile,
        files: Vec<ModFile>,
        selected: &HashSet<String>,
    ) -> Result<Plan, String> {
        let mut plan = Plan::new(dir)?;
        plan.resolve(
            root,
            "1.21",
            "fabric",
            &net::Progress::new("测试"),
            async |id| Ok(files.iter().filter(|f| f.project == id).cloned().collect()),
            selected,
        )
        .await?;
        Ok(plan)
    }

    #[tokio::test]
    async fn renamed_older_dependency_is_reused_with_its_own_children() {
        let dir = fixture();
        fs::write(dir.join("[中文]改名.jar"), "lib-old").unwrap();
        let plan = solve(
            dir,
            &file("main", "1", &["lib"]),
            vec![
                file("lib", "latest", &["wrong"]),
                file("lib", "old", &["base"]),
                file("base", "1", &[]),
            ],
            &selected(&[]),
        )
        .await
        .unwrap();
        assert_eq!(plan.reused, ["[中文]改名.jar"]);
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(plan.missing[0].project, "base");
    }

    #[tokio::test]
    async fn shared_cycle_and_pin_use_one_compatible_file() {
        let mut root = file("main", "1", &["a", "b"]);
        root.requires[0].pin = Some("2".into());
        let plan = solve(
            fixture(),
            &root,
            vec![
                file("a", "3", &[]),
                file("a", "2", &["b", "main"]),
                file("b", "1", &["a"]),
            ],
            &selected(&[]),
        )
        .await
        .unwrap();
        assert_eq!(plan.missing.len(), 2);
        assert_eq!(plan.missing[0].version, "2");
    }

    #[tokio::test]
    async fn disabled_mismatched_and_same_name_changed_are_never_overwritten() {
        for (name, data, issue) in [
            ("lib-old.jar.disabled", "lib-old", "禁用"),
            ("lib-old.jar", "lib-old", "不满足"),
            ("lib-old.jar", "bad", "校验值"),
        ] {
            let dir = fixture();
            fs::write(dir.join(name), data).unwrap();
            let mut root = file("main", "1", &["lib"]);
            root.requires[0].pin = Some("new".into());
            let result = solve(
                dir.clone(),
                &root,
                vec![file("lib", "old", &[]), file("lib", "new", &[])],
                &selected(&[]),
            )
            .await;
            assert!(result.err().unwrap().contains(issue));
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), data);
        }
    }

    #[tokio::test]
    async fn selection_filters_game_loader_and_release_channel() {
        let root = file("main", "1", &["lib"]);
        let mut wrong = file("lib", "1", &[]);
        wrong.games = vec!["1.20".into()];
        let mut other = file("lib", "2", &[]);
        other.loaders = vec!["Forge".into()];
        let mut beta = file("lib", "3", &[]);
        beta.rank = 2;
        assert!(solve(
            fixture(),
            &root,
            vec![wrong.clone(), other.clone()],
            &selected(&[])
        )
        .await
        .is_err());
        let plan = solve(
            fixture(),
            &root,
            vec![wrong, other, beta, file("lib", "stable", &[])],
            &selected(&[]),
        )
        .await
        .unwrap();
        assert_eq!(plan.missing[0].version, "stable");
    }

    #[test]
    fn alternate_cdn_requires_public_curseforge_link() {
        let mut f = file("lib", "1", &[]);
        let mirror = net::Mirror::new("official", "");
        let dir = Path::new("mods");
        f.cf_id = 123;
        assert!(f.task(dir, &mirror).alt_url.is_none());
        f.url = "https://edge.forgecdn.net/files/1/23/lib%2b1.jar".into();
        let task = f.task(dir, &mirror);
        assert_eq!(
            task.alt_url.as_deref(),
            Some("https://mediafilez.forgecdn.net/files/1/23/lib%2b1.jar")
        );
        assert_eq!(task.sha1, Some(f.sha1.clone()));
        f.url.push_str("?signed=1");
        assert!(f.task(dir, &mirror).alt_url.is_none());
    }

    #[test]
    fn both_sources_keep_required_and_optional_edges() {
        let mr: modrinth::Version = serde_json::from_value(serde_json::json!({
            "dependencies":[
                {"project_id":"dep","version_id":"v5","dependency_type":"required"},
                {"project_id":"opt","version_id":"v6","dependency_type":"optional"},
                {"project_id":"emb","dependency_type":"embedded"},
                {"project_id":"bad","dependency_type":"incompatible"}
            ]
        }))
        .unwrap();
        let f = ModFile::mr(&mr, &Default::default());
        assert_eq!(f.requires.len(), 2);
        assert!(!f.requires[0].optional);
        assert_eq!(f.requires[0].project, "dep");
        assert_eq!(f.requires[0].pin.as_deref(), Some("v5"));
        assert!(f.requires[1].optional);
        assert_eq!(f.requires[1].project, "opt");
        assert_eq!(f.requires[1].pin.as_deref(), Some("v6"));
        assert!(f.has_deps());
        let cf: curseforge::CfFile = serde_json::from_value(serde_json::json!({
            "id":23, "modId":13, "gameVersions":["Fabric","1.21"],
            "dependencies":[
                {"modId":15,"relationType":3},
                {"modId":17,"relationType":2},
                {"modId":19,"relationType":1}
            ]
        }))
        .unwrap();
        let f = ModFile::cf(&cf);
        assert!(f.supports("1.21", "fabric"));
        assert_eq!(f.requires.len(), 2);
        assert_eq!(f.requires[0].project, "15");
        assert!(!f.requires[0].optional);
        assert_eq!(f.requires[1].project, "17");
        assert!(f.requires[1].optional);
        assert!(f.requires[1].pin.is_none());
        assert!(f.has_deps());
    }

    #[tokio::test]
    async fn both_sources_optional_only_default_does_no_query_or_download() {
        let mr: modrinth::Version = serde_json::from_value(serde_json::json!({
            "id":"root-v", "project_id":"root",
            "game_versions":["1.21"], "loaders":["fabric"],
            "dependencies":[
                {"project_id":"opt","version_id":"v2","dependency_type":"optional"}
            ]
        }))
        .unwrap();
        let mr_root = ModFile::mr(
            &mr,
            &modrinth::File {
                filename: "root.jar".into(),
                ..Default::default()
            },
        );
        let cf: curseforge::CfFile = serde_json::from_value(serde_json::json!({
            "id":10, "modId":9, "fileName":"root-cf.jar",
            "gameVersions":["Fabric","1.21"],
            "dependencies":[{"modId":77,"relationType":2}]
        }))
        .unwrap();
        let cf_root = ModFile::cf(&cf);
        for (root, opt_id) in [(mr_root, "opt"), (cf_root, "77")] {
            assert!(root.requires.iter().all(|r| r.optional));
            let mut plan = Plan::new(fixture()).unwrap();
            let calls = std::cell::Cell::new(0);
            plan.resolve(
                &root,
                "",
                "",
                &net::Progress::new("测试"),
                async |_id| {
                    calls.set(calls.get() + 1);
                    Ok::<Vec<ModFile>, String>(Vec::new())
                },
                &selected(&[]),
            )
            .await
            .unwrap();
            assert_eq!(calls.get(), 0);
            assert!(plan.missing.is_empty());
            assert!(plan.reused.is_empty());
            assert_eq!(plan.optional, [opt_id]);
        }
    }

    #[tokio::test]
    async fn selected_optionals_dedupe_shared_dependency_and_recompute_on_unselect() {
        let dir = fixture();
        let sentinel = dir.join("keep.txt");
        fs::write(&sentinel, "keep").unwrap();
        let root = file_with(
            "main",
            "1",
            vec![req("a", None, true), req("b", None, true)],
        );
        let files = [
            file("a", "1", &["c"]),
            file("b", "1", &["c"]),
            file("c", "1", &[]),
        ];
        let queries = std::cell::RefCell::new(Vec::<String>::new());
        let mut plan = Plan::new(dir.clone()).unwrap();
        let prog = net::Progress::new("测试");
        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &prog,
            async |id| {
                queries.borrow_mut().push(id.to_string());
                Ok(files.iter().filter(|f| f.project == id).cloned().collect())
            },
            &selected(&["a", "b"]),
        )
        .await
        .unwrap();
        assert_eq!(
            queries
                .borrow()
                .iter()
                .filter(|id| id.as_str() == "c")
                .count(),
            1
        );
        let projects: Vec<_> = plan.missing.iter().map(|f| f.project.as_str()).collect();
        for expected in ["a", "b", "c"] {
            assert_eq!(projects.iter().filter(|p| **p == expected).count(), 1);
        }
        assert_eq!(plan.optional, ["a", "b"]);

        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &prog,
            async |id| Ok(files.iter().filter(|f| f.project == id).cloned().collect()),
            &selected(&["b"]),
        )
        .await
        .unwrap();
        let projects: Vec<_> = plan.missing.iter().map(|f| f.project.as_str()).collect();
        assert_eq!(projects, ["b", "c"]);
        assert_eq!(plan.optional, ["a", "b"]);

        let calls = std::cell::Cell::new(0);
        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &prog,
            async |_id| {
                calls.set(calls.get() + 1);
                Ok::<Vec<ModFile>, String>(Vec::new())
            },
            &selected(&[]),
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), 0);
        assert!(plan.missing.is_empty());
        assert!(plan.reused.is_empty());
        assert_eq!(plan.optional, ["a", "b"]);
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "keep");
        assert!(!dir.join("a-1.jar").exists());
        assert!(!dir.join("b-1.jar").exists());
        assert!(!dir.join("c-1.jar").exists());
    }

    #[tokio::test]
    async fn selected_optional_reuses_renamed_old_version_and_unselect_keeps_it() {
        let dir = fixture();
        let renamed = dir.join("[中文]改名.jar");
        fs::write(&renamed, "lib-old").unwrap();
        let root = file_with("main", "1", vec![req("lib", None, true)]);
        let files = vec![
            file("lib", "latest", &["wrong"]),
            file("lib", "old", &["base"]),
            file("base", "1", &[]),
        ];
        let plan = solve(dir.clone(), &root, files.clone(), &selected(&["lib"]))
            .await
            .unwrap();
        assert_eq!(plan.reused, ["[中文]改名.jar"]);
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(plan.missing[0].project, "base");
        assert_eq!(plan.optional, ["lib"]);
        assert_eq!(fs::read_to_string(&renamed).unwrap(), "lib-old");

        let plan = solve(dir.clone(), &root, files, &selected(&[]))
            .await
            .unwrap();
        assert!(plan.missing.is_empty());
        assert!(plan.reused.is_empty());
        assert_eq!(plan.optional, ["lib"]);
        assert_eq!(fs::read_to_string(&renamed).unwrap(), "lib-old");
        assert!(!dir.join("base-1.jar").exists());
    }

    #[tokio::test]
    async fn required_path_overrides_optional_candidate_and_cycle_resolves_once() {
        let root = file_with(
            "main",
            "1",
            vec![req("a", None, true), req("r", None, false)],
        );
        let files = [
            file("r", "1", &["a"]),
            file("a", "1", &["b"]),
            file("b", "1", &["a"]),
        ];
        let queries = std::cell::RefCell::new(Vec::<String>::new());
        let mut plan = Plan::new(fixture()).unwrap();
        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &net::Progress::new("测试"),
            async |id| {
                queries.borrow_mut().push(id.to_string());
                Ok(files.iter().filter(|f| f.project == id).cloned().collect())
            },
            &selected(&["a"]),
        )
        .await
        .unwrap();
        assert!(plan.optional.is_empty());
        let projects: Vec<_> = plan.missing.iter().map(|f| f.project.as_str()).collect();
        assert_eq!(projects.len(), 3);
        for id in ["r", "a", "b"] {
            assert_eq!(projects.iter().filter(|p| **p == id).count(), 1);
            assert_eq!(
                queries
                    .borrow()
                    .iter()
                    .filter(|q| q.as_str() == id)
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn selected_optional_cycle_terminates_and_keeps_candidates() {
        let root = file_with("main", "1", vec![req("a", None, true)]);
        let files = [
            file_with("a", "1", vec![req("b", None, true)]),
            file_with("b", "1", vec![req("a", None, true)]),
        ];
        let queries = std::cell::RefCell::new(Vec::<String>::new());
        let mut plan = Plan::new(fixture()).unwrap();
        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &net::Progress::new("测试"),
            async |id| {
                queries.borrow_mut().push(id.to_string());
                Ok(files.iter().filter(|f| f.project == id).cloned().collect())
            },
            &selected(&["a", "b"]),
        )
        .await
        .unwrap();
        assert_eq!(plan.optional, ["a", "b"]);
        assert_eq!(plan.missing.len(), 2);
        assert_eq!(queries.borrow().len(), 2);
    }

    #[tokio::test]
    async fn mixed_cycle_keeps_selected_optional_cancellable() {
        let root = file_with("main", "1", vec![req("a", None, true)]);
        let files = vec![file("a", "1", &["b"]), file("b", "1", &["a"])];
        let plan = solve(fixture(), &root, files, &selected(&["a"]))
            .await
            .unwrap();
        assert_eq!(plan.optional, ["a"]);
        assert_eq!(plan.missing.len(), 2);
        let projects: Vec<_> = plan.missing.iter().map(|f| f.project.as_str()).collect();
        for expected in ["a", "b"] {
            assert_eq!(projects.iter().filter(|p| **p == expected).count(), 1);
        }
    }

    #[tokio::test]
    async fn selected_optional_pin_conflict_with_required_pin_is_order_independent() {
        let files = [
            file("a", "1", &[]),
            file("a", "2", &[]),
            file_with("b", "1", vec![req("a", Some("2"), false)]),
        ];
        for order in [
            vec![req("a", Some("1"), true), req("b", None, true)],
            vec![req("b", None, true), req("a", Some("1"), true)],
        ] {
            let root = file_with("main", "1", order);
            let mut plan = Plan::new(fixture()).unwrap();
            let err = plan
                .resolve(
                    &root,
                    "1.21",
                    "fabric",
                    &net::Progress::new("测试"),
                    async |id| Ok(files.iter().filter(|f| f.project == id).cloned().collect()),
                    &selected(&["a", "b"]),
                )
                .await
                .unwrap_err();
            assert!(err.contains("不同版本"));
            assert!(plan.optional.contains(&"a".to_string()));
            assert!(plan.optional.contains(&"b".to_string()));
        }
    }

    #[tokio::test]
    async fn required_unpinned_edge_keeps_selected_optional_pin_in_both_orders() {
        let mut pinned = file("a", "1", &[]);
        pinned.rank = 2;
        let files = [
            file("a", "2", &[]),
            pinned,
            file_with("b", "1", vec![req("a", None, false)]),
        ];
        for order in [
            vec![req("a", Some("1"), true), req("b", None, true)],
            vec![req("b", None, true), req("a", Some("1"), true)],
        ] {
            let root = file_with("main", "1", order);
            let plan = solve(
                fixture(),
                &root,
                files.to_vec(),
                &selected(&["a", "b"]),
            )
            .await
            .unwrap();
            assert_eq!(plan.optional, ["b"]);
            assert_eq!(plan.missing.len(), 2);
            let a = plan.missing.iter().find(|f| f.project == "a").unwrap();
            assert_eq!(a.version, "1");
            let b = plan.missing.iter().find(|f| f.project == "b").unwrap();
            assert_eq!(b.version, "1");
        }
    }

    #[tokio::test]
    async fn optional_pin_is_kept_and_conflict_only_blocks_when_selected() {
        let dir = fixture();
        let root = file_with("main", "1", vec![req("lib", Some("1"), true)]);
        let files = [file("lib", "1", &[]), file("lib", "2", &[])];
        let queries = std::cell::Cell::new(0);
        let mut plan = Plan::new(dir).unwrap();
        let prog = net::Progress::new("测试");
        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &prog,
            async |_id| {
                queries.set(queries.get() + 1);
                Ok(files.iter().filter(|f| f.project == "lib").cloned().collect())
            },
            &selected(&["lib"]),
        )
        .await
        .unwrap();
        assert_eq!(queries.get(), 1);
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(plan.missing[0].version, "1");
        assert_eq!(plan.optional, ["lib"]);

        let conflict_root = file_with(
            "main",
            "1",
            vec![req("lib", Some("1"), true), req("lib", Some("2"), true)],
        );
        let calls = std::cell::Cell::new(0);
        plan.resolve(
            &conflict_root,
            "1.21",
            "fabric",
            &prog,
            async |_id| {
                calls.set(calls.get() + 1);
                Ok(files.iter().filter(|f| f.project == "lib").cloned().collect())
            },
            &selected(&[]),
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), 0);
        assert_eq!(plan.optional, ["lib"]);
        assert!(plan.missing.is_empty());
        let err = plan
            .resolve(
                &conflict_root,
                "1.21",
                "fabric",
                &prog,
                async |_id| {
                    calls.set(calls.get() + 1);
                    Ok(files.iter().filter(|f| f.project == "lib").cloned().collect())
                },
                &selected(&["lib"]),
            )
            .await
            .unwrap_err();
        assert!(err.contains("不同版本"));
        assert_eq!(calls.get(), 0);
        assert_eq!(plan.optional, ["lib"]);
        assert!(plan.missing.is_empty());
    }

    #[tokio::test]
    async fn required_pin_conflict_still_errors() {
        let root = file_with(
            "main",
            "1",
            vec![req("a", Some("1"), false), req("b", None, false)],
        );
        let files = vec![
            file("a", "1", &[]),
            file_with("b", "1", vec![req("a", Some("2"), false)]),
        ];
        let err = solve(fixture(), &root, files, &selected(&[]))
            .await
            .err()
            .unwrap();
        assert!(err.contains("不同版本"));
    }

    #[tokio::test]
    async fn disabled_optional_blocks_only_when_selected_and_keeps_candidate() {
        let dir = fixture();
        let disabled = dir.join("lib-old.jar.disabled");
        fs::write(&disabled, "lib-old").unwrap();
        let root = file_with("main", "1", vec![req("lib", None, true)]);
        let files = vec![file("lib", "old", &[])];
        let plan = solve(dir.clone(), &root, files.clone(), &selected(&[]))
            .await
            .unwrap();
        assert!(plan.missing.is_empty());
        assert_eq!(plan.optional, ["lib"]);
        assert_eq!(fs::read_to_string(&disabled).unwrap(), "lib-old");

        let mut plan = Plan::new(dir).unwrap();
        let calls = std::cell::Cell::new(0);
        let err = plan
            .resolve(
                &root,
                "1.21",
                "fabric",
                &net::Progress::new("测试"),
                async |_id| {
                    calls.set(calls.get() + 1);
                    Ok(files.iter().filter(|f| f.project == "lib").cloned().collect())
                },
                &selected(&["lib"]),
            )
            .await
            .unwrap_err();
        assert!(err.contains("禁用"));
        assert_eq!(calls.get(), 1);
        assert_eq!(plan.optional, ["lib"]);
        assert!(plan.missing.is_empty());
        assert_eq!(fs::read_to_string(&disabled).unwrap(), "lib-old");
    }

    #[tokio::test]
    async fn same_name_different_hash_blocks_selected_optional_only() {
        let dir = fixture();
        let existing = dir.join("lib-old.jar");
        fs::write(&existing, "bad").unwrap();
        let root = file_with("main", "1", vec![req("lib", None, true)]);
        let files = vec![file("lib", "old", &[])];
        let plan = solve(dir.clone(), &root, files.clone(), &selected(&[]))
            .await
            .unwrap();
        assert!(plan.missing.is_empty());
        assert_eq!(plan.optional, ["lib"]);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "bad");

        let mut plan = Plan::new(dir).unwrap();
        let calls = std::cell::Cell::new(0);
        let err = plan
            .resolve(
                &root,
                "1.21",
                "fabric",
                &net::Progress::new("测试"),
                async |_id| {
                    calls.set(calls.get() + 1);
                    Ok(files.iter().filter(|f| f.project == "lib").cloned().collect())
                },
                &selected(&["lib"]),
            )
            .await
            .unwrap_err();
        assert!(err.contains("校验值"));
        assert_eq!(calls.get(), 1);
        assert_eq!(plan.optional, ["lib"]);
        assert_eq!(fs::read_to_string(&existing).unwrap(), "bad");

        let mut collision = file("other", "1", &[]);
        collision.fname = "main-1.jar".into();
        let root = file_with("main", "1", vec![req("other", None, true)]);
        let mut plan = Plan::new(fixture()).unwrap();
        let err = plan
            .resolve(
                &root,
                "1.21",
                "fabric",
                &net::Progress::new("测试"),
                async |_id| Ok(vec![collision.clone()]),
                &selected(&["other"]),
            )
            .await
            .unwrap_err();
        assert!(err.contains("相同文件名"));
        assert_eq!(plan.optional, ["other"]);
        assert!(plan.missing.is_empty());
    }

    #[tokio::test]
    async fn optional_query_failure_keeps_candidate_and_does_not_block_default() {
        let root = file_with("main", "1", vec![req("missing", None, true)]);
        let mut plan = Plan::new(fixture()).unwrap();
        let calls = std::cell::Cell::new(0);
        let prog = net::Progress::new("测试");
        plan.resolve(
            &root,
            "1.21",
            "fabric",
            &prog,
            async |_id| {
                calls.set(calls.get() + 1);
                Err::<Vec<ModFile>, String>("网络断开".into())
            },
            &selected(&[]),
        )
        .await
        .unwrap();
        assert_eq!(calls.get(), 0);
        assert_eq!(plan.optional, ["missing"]);
        assert!(plan.missing.is_empty());

        let err = plan
            .resolve(
                &root,
                "1.21",
                "fabric",
                &prog,
                async |_id| {
                    calls.set(calls.get() + 1);
                    Err::<Vec<ModFile>, String>("网络断开".into())
                },
                &selected(&["missing"]),
            )
            .await
            .unwrap_err();
        assert!(err.contains("查询失败"));
        assert_eq!(calls.get(), 1);
        assert_eq!(plan.optional, ["missing"]);
        assert!(plan.missing.is_empty());

        let err = plan
            .resolve(
                &root,
                "1.21",
                "fabric",
                &prog,
                async |_id| Ok(Vec::<ModFile>::new()),
                &selected(&["missing"]),
            )
            .await
            .unwrap_err();
        assert!(err.contains("没有符合要求"));
        assert_eq!(plan.optional, ["missing"]);
        assert!(plan.missing.is_empty());
    }

    #[tokio::test]
    #[ignore = "从双源下载公开测试模组，只在临时目录中运行"]
    async fn live_modmenu_reuses_renamed_dependencies() {
        live_check(false, "mOgUt4GM", "6lgOkclV").await;
        live_check(true, "308702", "8966434").await;
    }

    async fn live_check(cf: bool, project: &str, version: &str) {
        let dir = fixture();
        let ua = crate::USER_AGENT;
        let files = versions(cf, ua, project, "1.21.1", "fabric").await.unwrap();
        let root = files.iter().find(|f| f.version == version).unwrap();
        let prog = net::Progress::new("检查前置");
        let mut plan = Plan::new(dir.clone()).unwrap();
        plan.check_main(root, &files).unwrap();
        plan.resolve(
            root,
            "1.21.1",
            "fabric",
            &prog,
            async |id| versions(cf, ua, id, "1.21.1", "fabric").await,
            &selected(&[]),
        )
        .await
        .unwrap();
        assert!(plan.missing.len() >= 2);
        for dep in &mut plan.missing {
            ensure_url(dep).await.unwrap();
        }
        let emitter = crate::report::Emitter::new(|_, _| {});
        plan.install(root, &prog, &emitter, 2, None, || Ok(())).await.unwrap();
        for f in plan.missing.iter().chain([root]) {
            assert_eq!(net::sha1_of(&dir.join(&f.fname)).unwrap(), f.sha1);
        }
        fs::rename(dir.join(&plan.missing[0].fname), dir.join("renamed.jar")).unwrap();
        let mut again = Plan::new(dir).unwrap();
        again
            .resolve(
                root,
                "1.21.1",
                "fabric",
                &prog,
                async |id| versions(cf, ua, id, "1.21.1", "fabric").await,
                &selected(&[]),
            )
            .await
            .unwrap();
        assert!(again.missing.is_empty());
        assert_eq!(again.reused.len(), plan.missing.len());
        println!("项目 {project} 已复用 {:?}", again.reused);
    }

    #[test]
    fn partial_publish_rolls_back_and_preserves_old_mod() {
        let dir = fixture();
        let stage = dir.join("stage");
        fs::create_dir(&stage).unwrap();
        fs::write(dir.join("main-old.jar"), "main-old").unwrap();
        let mut plan = Plan::new(dir.clone()).unwrap();
        let main = file("main", "new", &[]);
        plan.check_main(&main, &[file("main", "old", &[])]).unwrap();
        let lib = file("lib", "1", &[]);
        fs::write(stage.join(&lib.fname), "lib-1").unwrap();
        let prog = net::Progress::new("test");
        assert!(plan.publish(&stage, &[&lib, &main], &prog).is_err());
        assert!(!dir.join(&lib.fname).exists());
        assert_eq!(
            fs::read_to_string(dir.join("main-old.jar")).unwrap(),
            "main-old"
        );
        fs::write(dir.join("added.jar"), "added").unwrap();
        assert!(plan.check_snapshot().is_err());
    }

    #[test]
    fn other_source_with_same_mod_id_is_blocked_and_cancel_keeps_files() {
        let dir = fixture();
        let stage = dir.join("stage");
        fs::create_dir(&stage).unwrap();
        let lib = file("lib", "2", &[]);
        for path in [dir.join("other.jar.disabled"), stage.join(&lib.fname)] {
            let mut jar = zip::ZipWriter::new(fs::File::create(path).unwrap());
            jar.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            jar.write_all(br#"{"id":"lib"}"#).unwrap();
            jar.finish().unwrap();
        }
        let plan = Plan::new(dir.clone()).unwrap();
        let prog = net::Progress::new("test");
        assert!(plan
            .publish(&stage, &[&lib], &prog)
            .unwrap_err()
            .contains("Mod ID"));
        prog.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(plan
            .publish(&stage, &[&lib], &prog)
            .unwrap_err()
            .contains("取消"));
        assert!(!dir.join(&lib.fname).exists());
        assert!(dir.join("other.jar.disabled").exists());
    }
}
