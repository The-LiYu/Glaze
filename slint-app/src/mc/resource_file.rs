//! 普通资源单文件安装。只在同卷暂存、校验完毕后，短暂移走旧文件。
use super::install::resource_target::{
    self, Identity, Original, ResourceTarget, Stage, StrictFile,
};
use crate::{net, report, settings};
use std::fs::{self, File};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Spec {
    pub name: String,
    pub size: u64,
    pub sha1: String,
    pub sha512: Option<String>,
}

impl Spec {
    pub fn mr(file: &crate::modrinth::File) -> Self {
        Self {
            name: file.filename.clone(),
            size: file.size,
            sha1: file.hashes.get("sha1").cloned().unwrap_or_default(),
            sha512: file
                .hashes
                .get("sha512")
                .cloned()
                .filter(|s| !s.is_empty()),
        }
    }

    pub fn cf(file: &crate::curseforge::CfFile) -> Self {
        Self {
            name: file.file_name.clone(),
            size: file.file_length,
            sha1: file.sha1(),
            sha512: None,
        }
    }

    // 仅用于寻找候选，不代表有权替换。
    pub fn candidate(&self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        !self.name.is_empty()
            && lower
                .strip_suffix(".disabled")
                .unwrap_or(&lower)
                .ends_with(&self.name.to_ascii_lowercase())
    }

    fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name.contains(['/', '\\', ':', '\0'])
            || self.name.ends_with(['.', ' '])
            || self.name.to_ascii_lowercase().ends_with(".disabled")
        {
            return Err("资源文件名无效".into());
        }
        let valid = |s: &str, n| s.len() == n && s.bytes().all(|c| c.is_ascii_hexdigit());
        if (self.sha1.is_empty() && self.sha512.is_none())
            || (!self.sha1.is_empty() && !valid(&self.sha1, 40))
            || self.sha512.as_ref().is_some_and(|v| !valid(v, 128))
        {
            return Err(format!(
                "{} 缺少有效摘要，无法安全校验，请手动核对",
                self.name
            ));
        }
        Ok(())
    }

    pub fn matches(&self, path: &Path) -> bool {
        if self.validate().is_err() {
            return false;
        }
        match resource_target::open_regular_file(path, "资源文件", false) {
            Ok((file, _, _)) => self.matches_handle(&file),
            Err(_) => false,
        }
    }

    pub(crate) fn matches_handle(&self, file: &File) -> bool {
        if self.validate().is_err() {
            return false;
        }
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() || resource_target::is_reparse(&meta) {
            return false;
        }
        if self.size != 0 && meta.len() != self.size {
            return false;
        }
        let Ok((identity_before, links_before)) = resource_target::open_regular_file_identity(file)
        else {
            return false;
        };
        if links_before != 1 {
            return false;
        }
        let want_sha1 = !self.sha1.is_empty();
        let wanted_sha512 = self.sha512.is_some();
        let mut h1 = want_sha1.then(<sha1::Sha1 as sha1::Digest>::new);
        let mut h512 =
            wanted_sha512.then(<sha2::Sha512 as sha2::Digest>::new);
        let mut buf = [0u8; 64 * 1024];
        let mut offset = 0u64;
        loop {
            let n = match resource_target::read_at(file, &mut buf, offset) {
                Ok(n) => n,
                Err(_) => return false,
            };
            if n == 0 {
                break;
            }
            if let Some(h) = h1.as_mut() {
                sha1::Digest::update(h, &buf[..n]);
            }
            if let Some(h) = h512.as_mut() {
                sha2::Digest::update(h, &buf[..n]);
            }
            offset = match offset.checked_add(n as u64) {
                Some(v) => v,
                None => return false,
            };
        }
        if offset != meta.len() {
            return false;
        }
        if let Some(expected) = &self.sha1 {
            let Some(h) = h1 else { return false };
            let got = format!("{:x}", sha1::Digest::finalize(h));
            if !got.eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        if let Some(expected) = &self.sha512 {
            let Some(h) = h512 else { return false };
            let got = format!("{:x}", sha2::Digest::finalize(h));
            if !got.eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        let Ok((identity_after, links_after)) = resource_target::open_regular_file_identity(file)
        else {
            return false;
        };
        identity_after == identity_before && links_after == 1
    }
}

pub(crate) fn candidates(dir: &Path, names: &[String]) -> Result<Vec<PathBuf>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("无法检查资源目录：{e}")),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let stem = name.strip_suffix(".disabled").unwrap_or(&name);
        if names.iter().any(|n| !n.is_empty() && stem.ends_with(n)) {
            found.push(entry.path());
        }
    }
    Ok(found)
}

#[derive(Clone)]
pub(crate) struct Plan {
    original: Option<Arc<Original>>,
    target: Option<Arc<ResourceTarget>>,
    proof_identity: Arc<OnceLock<Identity>>,
    dir: PathBuf,
    pub new: Spec,
    pub old: Option<(PathBuf, Spec)>,
    names: Vec<String>,
    pub dest: PathBuf,
}

impl Plan {
    pub fn new(
        dir: PathBuf,
        new: Spec,
        old: Option<(PathBuf, Spec)>,
        names: Vec<String>,
    ) -> Result<Self, String> {
        new.validate()?;
        let mut name = new.name.clone();
        if let Some((path, spec)) = &old {
            spec.validate()?;
            if path.parent() != Some(&dir) || !spec.candidate(path) {
                return Err("原文件路径有变化，请重新核对".into());
            }
            let original = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("旧文件名无效")?;
            let disabled = original.to_ascii_lowercase().ends_with(".disabled");
            let suffix = if disabled { ".disabled" } else { "" };
            let prefix = &original[..original.len() - spec.name.len() - suffix.len()];
            if !(prefix.is_empty() || prefix.starts_with('[') && prefix.trim_end().ends_with(']')) {
                return Err(format!("无法确认重命名的文件 {original}，请手动核对"));
            }
            name = format!("{prefix}{name}{suffix}");
        }
        let dest = dir.join(name);
        let plan = Self {
            original: None,
            target: None,
            proof_identity: Arc::new(OnceLock::new()),
            dir,
            new,
            old,
            names,
            dest,
        };
        plan.check_paths()?;
        Ok(plan)
    }

    fn check_paths(&self) -> Result<(), String> {
        let found = candidates(&self.dir, &self.names)?;
        let expected = self.old.as_ref().map(|(p, _)| p);
        if found.iter().ne(expected) {
            return Err("目标已被占用、原文件有变化或存在多个候选，请手动核对后刷新".into());
        }
        Ok(())
    }

    pub(crate) fn bind_target(&mut self, target: &Arc<ResourceTarget>) -> Result<(), String> {
        if target.path() != self.dir {
            return Err("资源目标目录不一致".into());
        }
        target.verify()?;
        self.target = Some(target.clone());
        if let Some((path, _)) = &self.old {
            let original = Original::open(path)?;
            let _ = self.proof_identity.set(original.identity());
            self.original = Some(Arc::new(original));
        }
        self.check_old()
    }

    pub(crate) fn check_old(&self) -> Result<(), String> {
        self.check_paths()?;
        if let Some((path, spec)) = &self.old {
            if let Some(original) = &self.original {
                match original.verify_checked(path, |file| spec.matches_handle(file)) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(format!(
                            "旧文件无法核实或已被修改，已保留 {}",
                            path.display()
                        ))
                    }
                    Err(e) => return Err(e),
                }
            } else {
                let (file, identity, links) =
                    resource_target::open_regular_file(path, "旧文件", false)?;
                if links != 1 {
                    return Err("旧文件存在硬链接，已保留原件".into());
                }
                if let Some(expected) = self.proof_identity.get() {
                    if *expected != identity {
                        return Err("旧文件已被替换，已保留原件".into());
                    }
                }
                if !spec.matches_handle(&file) {
                    return Err(format!(
                        "旧文件无法核实或已被修改，已保留 {}",
                        path.display()
                    ));
                }
                let _ = self.proof_identity.set(identity);
            }
        }
        Ok(())
    }

    pub(crate) fn original_identity(&self) -> Option<Identity> {
        self.original
            .as_ref()
            .map(|original| original.identity())
            .or_else(|| self.proof_identity.get().copied())
    }

    pub(crate) fn release_handles(&self) {
        if let Some(original) = &self.original {
            original.release();
        }
        if let Some(target) = &self.target {
            target.release_handles();
        }
    }

    pub async fn install(
        &self,
        url: &str,
        prog: &net::Progress,
        emitter: &report::Emitter,
        current: impl Future<Output = Result<(), String>>,
    ) -> Result<(), String> {
        prog.ensure_not_cancelled()?;
        if url.trim().is_empty() {
            return Err("这个文件没有直链，请到项目页下载".into());
        }
        self.check_old()?;
        let locks = if let Some(target) = &self.target {
            target.for_write()?
        } else {
            if !self
                .dir
                .try_exists()
                .map_err(|e| format!("检查目录失败：{e}"))?
            {
                fs::create_dir_all(&self.dir).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            Vec::new()
        };
        let stage =
            Stage::create(&self.dir).map_err(|e| format!("创建暂存目录失败：{e}"))?;
        let stage_path = stage.path().to_path_buf();
        let staged = stage_path.join("incoming");
        let backup = stage_path.join("original");
        let result = async {
            prog.ensure_not_cancelled()?;
            prog.set_label("下载资源文件");
            let mut task = net::DlTask::new(
                &net::Mirror::new("official", ""),
                url,
                staged.clone(),
                (!self.new.sha1.is_empty()).then(|| self.new.sha1.clone()),
                self.new.size,
            );
            task.sha512.clone_from(&self.new.sha512);
            // 与前置安装一致，仅对已提供的公开 ForgeCDN 直链使用同路径备用节点。
            if !url.contains(['?', '#']) {
                if let Some(path) = url.strip_prefix("https://edge.forgecdn.net/files/") {
                    task.alt_url = Some(format!("https://mediafilez.forgecdn.net/files/{path}"));
                }
            }
            let threads = settings::Settings::load().download_threads as usize;
            net::download_all(Some(emitter.clone()), vec![task], prog, threads).await?;
            prog.ensure_not_cancelled()?;
            prog.set_label("核对资源文件");
            if !self.new.matches(&staged) {
                return Err("新文件大小或摘要不符，已停止安装".into());
            }
            self.check_old()?;
            current.await?;
            self.publish(&staged, &backup, prog)
        }
        .await;
        let backup_present = match fs::symlink_metadata(&backup) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        };
        let mut stage_slot = Some(stage);
        // 回退失败时原件是唯一副本，任何情况下都不能清掉。
        if result.is_ok() || !backup_present {
            let expected = if result.is_ok() {
                self.original_identity()
            } else {
                None
            };
            let stems = vec!["incoming".to_string()];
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
        drop(locks);
        result
    }

    pub(super) fn publish(
        &self,
        staged: &Path,
        backup: &Path,
        prog: &net::Progress,
    ) -> Result<(), String> {
        self.check_paths()?;
        let _locks = if let Some(target) = &self.target {
            target.for_write()?
        } else {
            Vec::new()
        };
        prog.ensure_not_cancelled()?;
        let mut local_proof = None;
        let old_strict = if let Some((path, spec)) = &self.old {
            let proof: &Original = if let Some(original) = &self.original {
                match original.verify_checked(path, |file| spec.matches_handle(file)) {
                    Ok(true) => {}
                    Ok(false) => return Err("旧文件在提交时已变化".into()),
                    Err(e) => return Err(e),
                }
                original
            } else {
                let opened = Original::open(path)
                    .map_err(|e| format!("无法移走旧文件，请检查占用：{e}"))?;
                if let Some(expected) = self.proof_identity.get() {
                    if *expected != opened.identity() {
                        return Err("旧文件已被替换，已保留原件".into());
                    }
                } else {
                    let _ = self.proof_identity.set(opened.identity());
                }
                match opened.verify_checked(path, |file| spec.matches_handle(file)) {
                    Ok(true) => {}
                    Ok(false) => return Err("旧文件在提交时已变化".into()),
                    Err(e) => return Err(e),
                }
                local_proof = Some(opened);
                local_proof.as_ref().ok_or("旧文件保护句柄缺失")?
            };
            let strict = proof
                .strict(path)
                .map_err(|e| format!("无法移走旧文件，请检查占用：{e}"))?;
            match strict.verify_checked(path, |file| spec.matches_handle(file)) {
                Ok(true) => {}
                Ok(false) => return Err("旧文件在提交时已变化".into()),
                Err(e) => return Err(format!("无法移走旧文件，请检查占用：{e}")),
            }
            strict
                .move_to(path, backup)
                .map_err(|e| format!("无法移走旧文件，请检查占用：{e}"))?;
            Some(strict)
        } else {
            None
        };
        let result = (|| {
            if let (Some(strict), Some((_, spec))) = (&old_strict, &self.old) {
                match strict.verify_checked(backup, |file| spec.matches_handle(file)) {
                    Ok(true) => {}
                    Ok(false) => return Err("旧文件在提交时已变化".into()),
                    Err(e) => return Err(e),
                }
            }
            if let Some(target) = &self.target {
                target.verify()?;
            }
            prog.ensure_not_cancelled()?;
            let incoming = StrictFile::open(staged, "新文件", None)
                .map_err(|e| format!("放置新文件失败：{e}"))?;
            match incoming.verify_checked(staged, |file| self.new.matches_handle(file)) {
                Ok(true) => {}
                Ok(false) => return Err("新文件大小或摘要不符，已停止安装".into()),
                Err(e) => return Err(format!("放置新文件失败：{e}")),
            }
            incoming
                .move_to(staged, &self.dest)
                .map_err(|e| format!("放置新文件失败：{e}"))
        })();
        if let Err(e) = &result {
            if let Some(strict) = &old_strict {
                let (path, _) = self.old.as_ref().ok_or("旧文件路径缺失")?;
                strict.move_to(backup, path).map_err(|restore| {
                    format!(
                        "{e}。恢复失败：{restore}，原文件保留在 {}",
                        backup.display()
                    )
                })?;
            }
        }
        if result.is_ok() {
            if let Some(original) = &self.original {
                original.release();
            }
        }
        drop(old_strict);
        drop(local_proof);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha1::{Digest, Sha1};
    use std::sync::atomic::Ordering;

    fn spec(name: &str, bytes: &[u8]) -> Spec {
        Spec {
            name: name.into(),
            size: bytes.len() as u64,
            sha1: format!("{:x}", Sha1::digest(bytes)),
            sha512: None,
        }
    }

    fn fixture(name: &str, new: &str) -> Plan {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp")
            .join(format!("glaze-replace-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, b"old").unwrap();
        let old = spec(
            name.trim_end_matches(".disabled")
                .trim_start_matches("[中文] "),
            b"old",
        );
        let names = vec![old.name.clone(), new.into()];
        Plan::new(dir, spec(new, b"new"), Some((path, old)), names).unwrap()
    }

    fn unchanged(p: &Plan) {
        let (path, old) = p.old.as_ref().unwrap();
        assert!(old.matches(path), "旧版文件名、禁用状态或摘要变化");
        assert_eq!(fs::read_dir(&p.dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn missing_link_failed_transfer_and_cancel_keep_disabled_original() {
        let p = fixture("[中文] old.jar.disabled", "new.jar");
        let prog = net::Progress::default();
        let emitter = report::Emitter::new(|_, _| {});
        for url in ["", "http://127.0.0.1:0/unreachable"] {
            assert!(p
                .install(url, &prog, &emitter, async { Ok(()) })
                .await
                .is_err());
            unchanged(&p);
        }
        prog.cancel.store(true, Ordering::Relaxed);
        assert!(p
            .install("http://127.0.0.1:0/cancel", &prog, &emitter, async {
                Ok(())
            })
            .await
            .unwrap_err()
            .contains("取消"));
        unchanged(&p);
    }

    async fn server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0; 4096];
                let _ = socket.read(&mut buf).await;
                let response = if buf.starts_with(b"GET /404") {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if buf.starts_with(b"GET /bad") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnew"
                };
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn download_checks_digest_and_destination_before_publish() {
        let url = server().await;
        let emitter = report::Emitter::new(|_, _| {});
        for (old, new, dest) in [
            (
                "[中文] old.jar.disabled",
                "new.jar",
                "[中文] new.jar.disabled",
            ),
            ("pack.zip", "pack.zip", "pack.zip"),
            ("old.mrpack", "new.mrpack", "new.mrpack"),
        ] {
            let p = fixture(old, new);
            let prog = net::Progress::default();
            p.install(&url, &prog, &emitter, async {
                assert!(p.old.as_ref().unwrap().1.matches(&p.dir.join(old)));
                Ok(())
            })
            .await
            .unwrap();
            assert!(p.new.matches(&p.dir.join(dest)));
            assert_eq!(fs::read_dir(&p.dir).unwrap().count(), 1);
            assert!(fs::read_dir(&p.dir).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".glaze-")
            }));
        }
    }

    #[tokio::test]
    async fn http_errors_and_late_cancel_or_target_change_never_publish() {
        let url = server().await;
        let emitter = report::Emitter::new(|_, _| {});
        let p = fixture("pack.zip", "pack.zip");
        for suffix in ["404", "bad"] {
            let result = p
                .install(
                    &format!("{url}/{suffix}"),
                    &net::Progress::default(),
                    &emitter,
                    async { panic!("失败的下载不能进入提交阶段") },
                )
                .await;
            assert!(result.is_err());
            unchanged(&p);
        }
        for cancel in [false, true] {
            let prog = net::Progress::default();
            let result = p
                .install(&url, &prog, &emitter, async {
                    if cancel {
                        prog.cancel.store(true, Ordering::Relaxed);
                        Ok(())
                    } else {
                        Err("目标已变化".into())
                    }
                })
                .await;
            assert!(result.unwrap_err().contains(if cancel {
                "取消"
            } else {
                "目标已变化"
            }));
            unchanged(&p);
        }
    }

    #[test]
    fn conflicts_and_user_edits_preserve_every_file() {
        let p = fixture("old.jar", "new.jar");
        let original = p.dir.join("old.jar");
        for name in ["new.jar", "other-old.jar", "old.jar.disabled"] {
            let conflict = p.dir.join(name);
            fs::write(&conflict, b"unrelated").unwrap();
            assert!(p.check_paths().is_err());
            assert_eq!(fs::read(&conflict).unwrap(), b"unrelated");
            fs::remove_file(conflict).unwrap();
            unchanged(&p);
        }
        fs::write(&original, b"mod").unwrap();
        assert!(p.check_old().is_err());
        assert_eq!(fs::read(&original).unwrap(), b"mod");
        fs::rename(&original, p.dir.join("renamed.jar")).unwrap();
        assert!(p.check_paths().is_err());
        assert!(spec("../bad.zip", b"new").validate().is_err());
        let mut no_digest = spec("valid.zip", b"new");
        no_digest.sha1.clear();
        assert!(no_digest.validate().is_err());
    }

    #[test]
    fn failed_commit_restores_old_name_and_digest() {
        for new in ["old.jar", "new.jar"] {
            let p = fixture("old.jar.disabled", new);
            let result = p.publish(
                &p.dir.join("missing"),
                &p.dir.join("backup"),
                &net::Progress::default(),
            );
            assert!(result.unwrap_err().contains("放置新文件失败"));
            unchanged(&p);
        }
    }

    #[tokio::test]
    async fn g16_shared_original_released_before_stage_cleanup_and_retry_reproves() {
        let url = server().await;
        let emitter = report::Emitter::new(|_, _| {});
        let mut p = fixture("[中文] old.jar.disabled", "new.jar");
        let old_path = p.old.as_ref().unwrap().0.clone();
        let held = Arc::new(Original::open(&old_path).unwrap());
        let _ = p.proof_identity.set(held.identity());
        p.original = Some(held.clone());
        p.install(&url, &net::Progress::default(), &emitter, async { Ok(()) })
            .await
            .unwrap();
        assert!(!held.has_handle());
        assert_eq!(fs::read_dir(&p.dir).unwrap().count(), 1);
        assert!(fs::read_dir(&p.dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".glaze-")
        }));

        let mut failed = fixture("old.jar", "new.jar");
        let failed_old = failed.old.as_ref().unwrap().0.clone();
        let held = Arc::new(Original::open(&failed_old).unwrap());
        let _ = failed.proof_identity.set(held.identity());
        failed.original = Some(held.clone());
        assert!(failed
            .install("http://127.0.0.1:0/unreachable", &net::Progress::default(), &emitter, async {
                Ok(())
            })
            .await
            .is_err());
        assert!(held.has_handle());
        failed.release_handles();
        assert!(!held.has_handle());

        let moved = failed.dir.join("moved.jar");
        fs::rename(&failed_old, &moved).unwrap();
        fs::write(&failed_old, b"old").unwrap();
        assert!(failed.check_old().is_err());
        fs::remove_file(&failed_old).unwrap();
        fs::rename(&moved, &failed_old).unwrap();
        failed.check_old().unwrap();
        failed.release_handles();
        fs::write(&failed_old, b"changed").unwrap();
        assert!(failed.check_old().is_err());
        failed.release_handles();
        fs::write(&failed_old, b"old").unwrap();
        failed.check_old().unwrap();
    }

    #[tokio::test]
    #[ignore = "访问 Modrinth/CurseForge，下载公开样例到临时目录"]
    async fn live_both_sources_replace_verified_resources() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp")
            .join(format!("glaze-live-replace-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let mr = crate::modrinth::version_list("Glaze/1.3.2", "uXXizFIs", "1.21.1", "fabric", 0)
            .await
            .unwrap();
        let mr_file = |id| {
            let v = mr.iter().find(|v| v.id == id).unwrap();
            assert!(!v
                .dependencies
                .iter()
                .any(|d| d.dependency_type == "required"));
            crate::modrinth::file_of(v).unwrap()
        };
        let old = mr_file("bwKMSBhn");
        let new = mr_file("sOzRw3CG");
        let path = base.join("versions").join("Fabric-1.21.1").join("mods");
        let old_spec = Spec::mr(&old);
        let new_spec = Spec::mr(&new);
        exercise_live(&path, old_spec, &old.url, new_spec, &new.url, true).await;

        let cf = crate::curseforge::files("436482", "1.21.1", "", 3)
            .await
            .unwrap();
        let old = cf.iter().find(|f| f.id == 7398288).unwrap();
        let new = cf.iter().find(|f| f.id == 8281106).unwrap();
        let old_url = old
            .download_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let old_url = match old_url {
            Some(url) => url,
            None => crate::curseforge::download_url("436482", old.id)
                .await
                .unwrap(),
        };
        let new_url = new
            .download_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let new_url = match new_url {
            Some(url) => url,
            None => crate::curseforge::download_url("436482", new.id)
                .await
                .unwrap(),
        };
        let path = base.join("resourcepacks");
        exercise_live(
            &path,
            Spec::cf(old),
            &old_url,
            Spec::cf(new),
            &new_url,
            false,
        )
        .await;
        eprintln!("双源普通替换通过：{}", base.display());
    }

    async fn exercise_live(
        dir: &Path,
        old: Spec,
        old_url: &str,
        new: Spec,
        new_url: &str,
        disabled: bool,
    ) {
        let names = vec![old.name.to_ascii_lowercase(), new.name.to_ascii_lowercase()];
        let emitter = report::Emitter::new(|_, _| {});
        let initial = Plan::new(dir.to_path_buf(), old.clone(), None, names.clone()).unwrap();
        initial
            .install(old_url, &net::Progress::default(), &emitter, async {
                Ok(())
            })
            .await
            .unwrap();
        let old_path = if disabled {
            let path = dir.join(format!("[中文] {}.disabled", old.name));
            fs::rename(&initial.dest, &path).unwrap();
            path
        } else {
            initial.dest
        };
        assert!(old.matches(&old_path));
        let plan = Plan::new(
            dir.to_path_buf(),
            new.clone(),
            Some((old_path.clone(), old.clone())),
            names,
        )
        .unwrap();
        // 最后一次异步检查仍能读到完整旧版。
        plan.install(new_url, &net::Progress::default(), &emitter, async {
            assert!(old.matches(&old_path));
            Ok(())
        })
        .await
        .unwrap();
        assert!(new.matches(&plan.dest));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        assert_eq!(plan.dest.to_string_lossy().ends_with(".disabled"), disabled);
        eprintln!("已替换 {} => {}，SHA-1 {}", old.name, new.name, new.sha1);
    }

    #[cfg(windows)]
    #[test]
    fn locked_original_is_not_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        let p = fixture("old.jar", "new.jar");
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(p.dir.join("old.jar"))
            .unwrap();
        let result = p.publish(
            &p.dir.join("missing"),
            &p.dir.join("backup"),
            &net::Progress::default(),
        );
        assert!(result.unwrap_err().contains("占用"));
        drop(lock);
        unchanged(&p);
    }
}
