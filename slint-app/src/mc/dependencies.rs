//! 资源页所选文件的必需依赖。浏览用的推荐版本不参与安装决策。
use crate::{curseforge, modrinth, net};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
struct Requirement {
    project: String,
    pin: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ModFile {
    pub project: String,
    pub fname: String,
    pub sha1: String,
    pub size: u64,
    pub url: String,
    pub cf_id: u64,
    version: String,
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
                .filter(|d| d.dependency_type == "required")
                .map(|d| Requirement {
                    project: d.project_id.clone().unwrap_or_default(),
                    pin: d.version_id.clone().filter(|s| !s.is_empty()),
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
                .filter(|d| d.relation_type == 3)
                .map(|d| Requirement {
                    project: d.mod_id.to_string(),
                    pin: None,
                })
                .collect(),
        }
    }

    fn supports(&self, mc: &str, loader: &str) -> bool {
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

pub(crate) struct Plan {
    pub dir: PathBuf,
    before: Snapshot,
    pub missing: Vec<ModFile>,
    pub reused: Vec<String>,
    pub old: Option<String>,
}

impl Plan {
    pub fn new(dir: PathBuf) -> Result<Self, String> {
        let before = snapshot(&dir)?;
        Ok(Self {
            dir,
            before,
            missing: Vec::new(),
            reused: Vec::new(),
            old: None,
        })
    }

    // 先按长度缩小范围，只对候选文件读盘。改名和中文前缀均不影响哈希匹配。
    fn installed(&self, candidates: &[ModFile]) -> Result<Option<(usize, String)>, String> {
        let mut hit = None;
        for (name, (size, _)) in &self.before {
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
        mut fetch: impl AsyncFnMut(&str) -> Result<Vec<ModFile>, String>,
    ) -> Result<(), String> {
        if root.requires.is_empty() {
            return Ok(());
        }
        if mc.is_empty() || !matches!(loader, "fabric" | "quilt" | "forge" | "neoforge") {
            return Err("请先选择已安装加载器的游戏实例。".into());
        }
        if !root.supports(mc, loader) {
            return Err(format!(
                "所选文件未声明支持 Minecraft {mc} / {loader}，无法匹配前置。"
            ));
        }
        let mut chosen = HashMap::from([(root.project.clone(), root.version.clone())]);
        let mut pending = VecDeque::from(root.requires.clone());
        while let Some(req) = pending.pop_front() {
            prog.ensure_not_cancelled()?;
            let id = req.project;
            if id.is_empty() || id == "0" || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(format!(
                    "缺少有效的前置项目编号，请手动核对版本 {}",
                    req.pin.unwrap_or_default()
                ));
            }
            if let Some(ver) = chosen.get(&id) {
                if req.pin.is_some_and(|pin| pin != *ver) {
                    return Err(format!("前置 {id} 需要不同版本，请手动选择。"));
                }
                continue;
            }
            if chosen.len() > 64 {
                return Err("前置项目超过 64 个，请手动核对。".into());
            }
            prog.set_label(&format!("检查必需前置（{id}）"));
            let files = fetch(&id)
                .await
                .map_err(|e| format!("前置 {id} 查询失败：{e}"))?;
            prog.ensure_not_cancelled()?;
            let allowed = |f: &ModFile| {
                f.project == id
                    && f.supports(mc, loader)
                    && req.pin.as_ref().is_none_or(|v| v == &f.version)
            };
            let file = if let Some((index, name)) = self.installed(&files)? {
                let f = &files[index];
                if !allowed(f) {
                    return Err(format!("已安装的 {name} 不满足前置要求，请先核对版本。"));
                }
                self.reused.push(name);
                f
            } else {
                let f = files
                    .iter()
                    .filter(|f| allowed(f))
                    .min_by_key(|f| f.rank)
                    .ok_or_else(|| format!("前置 {id} 没有符合要求的 {mc} / {loader} 文件。"))?;
                validate(f)?;
                if root.fname.eq_ignore_ascii_case(&f.fname)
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
            chosen.insert(id, file.version.clone());
            pending.extend(file.requires.iter().cloned());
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
    ) -> Result<(), String> {
        prog.ensure_not_cancelled()?;
        self.check_snapshot()?;
        let stage = self.dir.join(format!(".glaze-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        fs::create_dir(&stage).map_err(|e| e.to_string())?;
        let files: Vec<_> = self.missing.iter().chain([root]).collect();
        let mirror = net::Mirror::new("official", "");
        let tasks = files.iter().map(|f| f.task(&stage, &mirror)).collect();
        prog.set_label("下载模组与必需前置");
        let result = net::download_all(Some(emitter.clone()), tasks, prog, threads)
            .await
            .and_then(|_| self.publish(&stage, &files, prog));
        let _ = fs::remove_dir_all(stage);
        result
    }

    fn publish(
        &self,
        stage: &Path,
        files: &[&ModFile],
        prog: &net::Progress,
    ) -> Result<(), String> {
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
        prog.ensure_not_cancelled()?;
        let mut added = Vec::new();
        let result = (|| {
            for f in files {
                let dest = self.dir.join(&f.fname);
                super::mods::rename_without_overwrite(&stage.join(&f.fname), &dest)
                    .map_err(|e| format!("安装 {} 失败：{e}", f.fname))?;
                added.push(dest);
            }
            if let Some(old) = &self.old {
                fs::remove_file(self.dir.join(old))
                    .map_err(|e| format!("移除旧版本 {old} 失败：{e}"))?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            let mut errors = vec![e];
            for added in added.iter().rev() {
                if let Err(err) = fs::remove_file(added) {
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
                })
                .collect(),
            ..Default::default()
        }
    }

    async fn solve(dir: PathBuf, root: &ModFile, files: Vec<ModFile>) -> Result<Plan, String> {
        let mut plan = Plan::new(dir)?;
        plan.resolve(
            root,
            "1.21",
            "fabric",
            &net::Progress::new("测试"),
            async |id| Ok(files.iter().filter(|f| f.project == id).cloned().collect()),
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
        assert!(solve(fixture(), &root, vec![wrong.clone(), other.clone()])
            .await
            .is_err());
        let plan = solve(
            fixture(),
            &root,
            vec![wrong, other, beta, file("lib", "stable", &[])],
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
    fn both_sources_keep_only_required_edges() {
        let mr: modrinth::Version = serde_json::from_value(serde_json::json!({
            "dependencies":[{"project_id":"dep","version_id":"v5","dependency_type":"required"},
                {"dependency_type":"optional"},{"dependency_type":"embedded"},{"dependency_type":"incompatible"}]
        })).unwrap();
        let f = ModFile::mr(&mr, &Default::default());
        assert_eq!(f.requires.len(), 1);
        assert_eq!(f.requires[0].pin.as_deref(), Some("v5"));
        let cf: curseforge::CfFile = serde_json::from_value(serde_json::json!({
            "id":23, "modId":13, "gameVersions":["Fabric","1.21"],
            "dependencies":[{"modId":15,"relationType":3},{"modId":17,"relationType":2}]
        }))
        .unwrap();
        let f = ModFile::cf(&cf);
        assert!(f.supports("1.21", "fabric"));
        assert_eq!(f.requires.len(), 1);
        assert_eq!(f.requires[0].project, "15");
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
        plan.resolve(root, "1.21.1", "fabric", &prog, async |id| {
            versions(cf, ua, id, "1.21.1", "fabric").await
        })
        .await
        .unwrap();
        assert!(plan.missing.len() >= 2);
        for dep in &mut plan.missing {
            ensure_url(dep).await.unwrap();
        }
        let emitter = crate::report::Emitter::new(|_, _| {});
        plan.install(root, &prog, &emitter, 2).await.unwrap();
        for f in plan.missing.iter().chain([root]) {
            assert_eq!(net::sha1_of(&dir.join(&f.fname)).unwrap(), f.sha1);
        }
        fs::rename(dir.join(&plan.missing[0].fname), dir.join("renamed.jar")).unwrap();
        let mut again = Plan::new(dir).unwrap();
        again
            .resolve(root, "1.21.1", "fabric", &prog, async |id| {
                versions(cf, ua, id, "1.21.1", "fabric").await
            })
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
