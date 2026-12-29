//! 整合包文件下载、校验与安全路径管线（仅服务于导入与升级暂存）。

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::UpgradeFileSink;
use crate::curseforge::{self, FileMeta};
use crate::mc::install::safe_fs::{validate_relative, validate_segment};
use crate::net::{self, DlTask, Mirror, Progress};
use crate::report::Emitter;
use crate::settings::Settings;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) game_root: PathBuf,
    pub(crate) name: String,
    pub(crate) isolated: bool,
}

#[derive(Clone, Debug, Default)]
struct PendingItem {
    relative_path: Option<String>,
    reason: String,
}

pub(crate) enum ImportEntry {
    Modrinth {
        path: String,
        downloads: Vec<String>,
        size: u64,
        sha1: Option<String>,
        sha512: Option<String>,
    },
    CurseForge {
        meta: Result<FileMeta, String>,
    },
}

pub(crate) struct ImportOutcome {
    pub(crate) total: usize,
    pub(crate) ok: usize,
    pub(crate) missing_lines: Vec<String>,
}

// ---------------------------------------------------------------- 路径与安全

fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn validate_target(target: &Target) -> Result<(), String> {
    if target.game_root.as_os_str().is_empty() {
        return Err("游戏根目录为空".into());
    }
    validate_segment(&target.name)?;
    Ok(())
}

fn check_chain(root: &Path, segs: &[&str]) -> Result<(), String> {
    let root_meta = fs::symlink_metadata(root).map_err(|e| format!("无法检查根目录：{e}"))?;
    if !root_meta.is_dir() || is_link(&root_meta) {
        return Err("根目录无效或包含链接".into());
    }
    let mut cur = root.to_path_buf();
    for (i, seg) in segs.iter().enumerate() {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_link(&meta) {
                    return Err("路径包含链接或联接点".into());
                }
                if i + 1 < segs.len() && !meta.is_dir() {
                    return Err("路径中间项不是目录".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("无法检查路径：{e}")),
        }
    }
    Ok(())
}

/// 在创建版本目录前检查上级目录，避免通过 Windows 联接点写到游戏根外。
pub(super) fn check_new_instance(root: &Path, name: &str) -> Result<(), String> {
    validate_segment(name)?;
    check_chain(root, &["versions", name])?;
    match fs::symlink_metadata(root.join("versions").join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("无法检查版本目录：{e}")),
        Ok(_) => Err("版本目录已存在，请换一个名称".into()),
    }
}

// 持有目录句柄直至操作结束，阻止文件 ID 被回收后误认同名目录。
struct Instance<'a> {
    target: &'a Target,
    original: fs::File,
}

#[cfg(windows)]
fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file 在调用期间持有有效句柄，成功时系统完整填充信息结构。
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(unix)]
fn directory_id(file: &fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}

impl<'a> Instance<'a> {
    fn open(target: &'a Target) -> Result<Self, String> {
        validate_target(target)?;
        check_chain(&target.game_root, &["versions", &target.name])?;
        let path = target.game_root.join("versions").join(&target.name);
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            };
            options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let original = options
            .open(path)
            .map_err(|e| format!("打开实例目录失败：{e}"))?;
        let meta = original
            .metadata()
            .map_err(|e| format!("检查实例目录失败：{e}"))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err("实例目录无效或是链接".into());
        }
        Ok(Self { target, original })
    }

    fn check(&self) -> Result<(), String> {
        let current = Self::open(self.target)?;
        let id = |file: &fs::File| directory_id(file).map_err(|e| format!("无法确认实例身份：{e}"));
        if id(&current.original)? != id(&self.original)? {
            return Err("实例已被替换，已停止下载".into());
        }
        Ok(())
    }
}

/// 供解压 overrides 等使用：校验相对路径并确认从 root 起没有链接/联接点。
pub(crate) fn safe_join_checked(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let norm = validate_relative(rel)?;
    let parts: Vec<&str> = norm.split('/').collect();
    check_chain(root, &parts)?;
    let mut out = root.to_path_buf();
    for p in parts {
        out.push(p);
    }
    Ok(out)
}

fn resolve_dest(target: &Target, isolated: bool, rel: &str) -> Result<(String, PathBuf), String> {
    validate_target(target)?;
    let norm = validate_relative(rel)?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut segs: Vec<&str> = Vec::new();
    let mut dest = target.game_root.clone();
    if isolated {
        segs.push("versions");
        segs.push(target.name.as_str());
        dest.push("versions");
        dest.push(&target.name);
    }
    for p in &parts {
        segs.push(p);
        dest.push(p);
    }
    check_chain(&target.game_root, &segs)?;
    Ok((norm, dest))
}

fn ensure_dest_parent(target: &Target, isolated: bool, rel: &str) -> Result<PathBuf, String> {
    let (norm, dest) = resolve_dest(target, isolated, rel)?;
    let mut parent = if isolated {
        target.game_root.join("versions").join(&target.name)
    } else {
        target.game_root.clone()
    };
    // 逐级创建资源子目录，绝不递归重建已删除的实例。
    for segment in norm.split('/').take(norm.matches('/').count()) {
        parent.push(segment);
        match fs::create_dir(&parent) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("创建目录失败：{e}"))
            }
            _ => {}
        }
        let meta = fs::symlink_metadata(&parent).map_err(|e| format!("检查目录失败：{e}"))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err("路径包含链接或非目录".into());
        }
    }
    Ok(dest)
}

// ---------------------------------------------------------------- 可信 URL

fn trusted_download_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let url = reqwest::Url::parse(s).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?;
    // 本地 HTTP 仅供测试夹具，发布版本只对已知整合包来源发起 HTTPS 请求。
    #[cfg(test)]
    if url.scheme() == "http" && host == "127.0.0.1" {
        return Some(url.to_string());
    }
    if url.scheme() != "https"
        || url.port().is_some()
        || !(matches!(
            host,
            "cdn.modrinth.com"
                | "cdn-raw.modrinth.com"
                | "github.com"
                | "raw.githubusercontent.com"
                | "gitlab.com"
                | "forgecdn.net"
        ) || host.ends_with(".forgecdn.net"))
    {
        return None;
    }
    Some(url.to_string())
}

// ---------------------------------------------------------------- 校验规格

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Spec {
    size: u64,
    sha1: Option<String>,
    sha512: Option<String>,
}

impl Spec {
    fn new(size: u64, sha1: Option<String>, sha512: Option<String>) -> Self {
        let valid = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
        // 任一声明的摘要格式异常都使整份规格失效，不能降级到仅比较大小。
        if sha1.as_ref().is_some_and(|h| !valid(h.trim(), 40))
            || sha512.as_ref().is_some_and(|h| !valid(h.trim(), 128))
        {
            return Self::default();
        }
        Self {
            size,
            sha1: sha1.map(|s| s.trim().to_ascii_lowercase()),
            sha512: sha512.map(|s| s.trim().to_ascii_lowercase()),
        }
    }

    fn has_info(&self) -> bool {
        self.sha1.is_some() || self.sha512.is_some()
    }

    fn matches(&self, path: &Path) -> bool {
        if !self.has_info() {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if is_link(&meta) || !meta.is_file() {
            return false;
        }
        if self.size > 0 && meta.len() != self.size {
            return false;
        }
        if let Some(expected) = &self.sha1 {
            if !net::sha1_of(path).is_some_and(|h| h.eq_ignore_ascii_case(expected)) {
                return false;
            }
        }
        if let Some(expected) = &self.sha512 {
            if !sha512_hex(path).is_some_and(|h| h.eq_ignore_ascii_case(expected)) {
                return false;
            }
        }
        true
    }

    fn matches_file(&self, file: &mut fs::File) -> bool {
        if !self.has_info() {
            return false;
        }
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        if self.size > 0 && meta.len() != self.size {
            return false;
        }
        if let Some(expected) = &self.sha1 {
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            use sha1::Digest as _;
            let mut hasher = sha1::Sha1::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hasher.update(&buf[..n]),
                    Err(_) => return false,
                }
            }
            if !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        if let Some(expected) = &self.sha512 {
            if file.seek(SeekFrom::Start(0)).is_err() {
                return false;
            }
            use sha2::Digest as _;
            let mut hasher = sha2::Sha512::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hasher.update(&buf[..n]),
                    Err(_) => return false,
                }
            }
            if !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected) {
                return false;
            }
        }
        true
    }
}

fn open_staged_file(path: &Path) -> Result<fs::File, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("检查下载暂存文件失败：{e}"))?;
    if is_link(&meta) || !meta.is_file() {
        return Err("下载暂存文件不安全".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        };
        // Keep the same verified handle immutable through the subsequent copy.
        // Permit deletion sharing only so identity-checked cleanup can run.
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("打开下载暂存文件失败：{e}"))?;
    let meta2 = file
        .metadata()
        .map_err(|e| format!("检查下载暂存文件失败：{e}"))?;
    if is_link(&meta2) || !meta2.is_file() {
        return Err("下载暂存文件不安全".into());
    }
    Ok(file)
}

fn sha512_hex(path: &Path) -> Option<String> {
    use sha2::Digest;
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = sha2::Sha512::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(format!("{:x}", hasher.finalize()))
}

fn display_line(item: &PendingItem) -> String {
    if let Some(p) = &item.relative_path {
        if !p.is_empty() {
            return p.clone();
        }
    }
    item.reason.replace(['\r', '\n'], " ")
}

fn set_conflict(item: &mut PendingItem) {
    item.reason = "目标文件已存在且校验不符（冲突），已保留原文件".into();
}

fn set_duplicate_conflict(item: &mut PendingItem) {
    item.reason = "整合包内多个文件指向同一路径且内容不同（冲突），未发送请求".into();
}

// ---------------------------------------------------------------- 元数据查询与错误分类

pub(super) async fn cancellable<T>(
    prog: &Progress,
    request: impl Future<Output = T>,
) -> Result<T, String> {
    prog.ensure_not_cancelled()?;
    tokio::select! {
        value = request => {
            prog.ensure_not_cancelled()?;
            Ok(value)
        }
        _ = async {
            while !prog.cancelled() {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            }
        } => Err("已取消".into()),
    }
}

/// 查询一组 CurseForge 项目的文件元数据。保留批量查询（个人 Key）与逐文件回退。
pub(crate) async fn lookup_cf_meta(
    ids: Vec<(u64, u64)>,
    threads: usize,
) -> Vec<((u64, u64), Result<FileMeta, String>)> {
    use futures_util::stream::{self, StreamExt};

    if ids.is_empty() {
        return Vec::new();
    }
    let mut metas: HashMap<(u64, u64), FileMeta> = HashMap::new();
    if !curseforge::use_builtin() {
        for chunk in ids.chunks(20) {
            match curseforge::batch_file_meta(chunk).await {
                Ok(items) => {
                    for (key, meta) in items {
                        metas.insert(key, meta);
                    }
                }
                Err(e) => {
                    crate::log_warn!("CurseForge 批量查询不可用，回退单文件查询：{e}");
                    break;
                }
            }
        }
    }
    let mut results: HashMap<(u64, u64), Result<FileMeta, String>> = HashMap::new();
    let mut singles: Vec<(u64, u64)> = Vec::new();
    for &id in &ids {
        if let Some(meta) = metas.remove(&id) {
            results.insert(id, Ok(meta));
        } else {
            singles.push(id);
        }
    }
    if !singles.is_empty() {
        let mut classes: HashMap<u64, tokio::sync::OnceCell<(u32, bool)>> = HashMap::new();
        for &(project, _) in &singles {
            classes.entry(project).or_default();
        }
        let conc = threads.clamp(1, 4);
        let mut stream = stream::iter(singles)
            .map(|(project, file)| {
                let class = &classes[&project];
                async move {
                    let res = curseforge::file_meta(project, file, class).await;
                    ((project, file), res)
                }
            })
            .buffer_unordered(conc);
        while let Some((id, res)) = stream.next().await {
            results.insert(id, res);
        }
    }
    ids.into_iter()
        .map(|id| {
            let res = results
                .remove(&id)
                .unwrap_or_else(|| Err("CurseForge 查询无结果".into()));
            (id, res)
        })
        .collect()
}

fn classify_cf_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let unauthorized = raw.contains("API Key")
        || raw.contains("请填写个人 CurseForge")
        || (raw.contains("Key")
            && (raw.contains("无效") || raw.contains("没") || raw.contains("拒绝")))
        || lower.contains("401")
        || lower.contains("403")
        || raw.contains("没权限")
        || raw.contains("无权限");
    if unauthorized {
        "CurseForge 查询无授权，请检查 API Key 或 Key 来源设置".into()
    } else if lower.contains("404") || raw.contains("没找到") {
        "CurseForge 未找到该项目或文件（404）".into()
    } else {
        "CurseForge 查询网络错误".into()
    }
}

fn classify_download_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("404") || lower.contains("410") || raw.contains("下载源均不存在") {
        "下载源不存在（HTTP 404）".into()
    } else if lower.contains("哈希校验失败") || lower.contains("校验失败") {
        "文件校验失败".into()
    } else if lower.contains("写入失败")
        || lower.contains("创建目录失败")
        || lower.contains("重命名")
        || lower.contains("磁盘")
        || lower.contains("空间不足")
    {
        "保存文件失败".into()
    } else if lower.contains("http ")
        || lower.contains("超时")
        || lower.contains("连接")
        || lower.contains("timeout")
        || lower.contains("下载中断")
        || lower.contains("dns")
        || lower.contains("下载失败")
        || lower.contains("request")
        || lower.contains("error sending")
        || lower.contains("tcp")
    {
        "网络错误，下载未完成".into()
    } else {
        "下载失败".into()
    }
}

// ---------------------------------------------------------------- 任务执行

enum JobSource {
    Modrinth { downloads: Vec<String> },
    CurseForge { url: String },
}

struct Job {
    indices: Vec<usize>,
    rel: String,
    spec: Spec,
    source: JobSource,
}

struct Active {
    indices: Vec<usize>,
    rel: String,
    stage_dir: PathBuf,
    stage_file: PathBuf,
    spec: Spec,
}

struct StageCleanup(Vec<PathBuf>);

impl StageCleanup {
    fn push(&mut self, path: PathBuf) {
        self.0.push(path);
    }
    fn remove(&mut self, path: &Path) {
        let _ = fs::remove_dir_all(path);
        self.0.retain(|p| p.as_path() != path);
    }
}

impl Drop for StageCleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn mark_failure(items: &mut [Option<PendingItem>], indices: &[usize], reason: &str) {
    for &i in indices {
        if let Some(item) = items.get_mut(i).and_then(|slot| slot.as_mut()) {
            item.reason = reason.to_string();
        }
    }
}

fn mark_conflict(items: &mut [Option<PendingItem>], indices: &[usize]) {
    for &i in indices {
        if let Some(item) = items.get_mut(i).and_then(|slot| slot.as_mut()) {
            set_conflict(item);
        }
    }
}

fn mark_resolved(items: &mut [Option<PendingItem>], indices: &[usize]) {
    for &i in indices {
        if let Some(slot) = items.get_mut(i) {
            *slot = None;
        }
    }
}

fn specs_compatible(a: &Spec, b: &Spec) -> bool {
    a.has_info() && a == b
}

enum PublishResult {
    Resolved,
    Conflict,
    Cancelled,
    Failed(String),
}

fn publish_file(
    target: &Target,
    iso: bool,
    rel: &str,
    spec: &Spec,
    staged: &Path,
    prog: &Progress,
    mut sink: Option<&mut (dyn UpgradeFileSink + 'static)>,
) -> PublishResult {
    if prog.cancelled() {
        return PublishResult::Cancelled;
    }
    let Ok((_, dest)) = resolve_dest(target, iso, rel) else {
        return PublishResult::Failed("目标路径不安全或包含链接，已拒绝".into());
    };
    match fs::symlink_metadata(&dest) {
        Ok(meta) => {
            if !is_link(&meta) && meta.is_file() && spec.matches(&dest) {
                return PublishResult::Resolved;
            }
            return PublishResult::Conflict;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return PublishResult::Failed("无法检查目标文件".into()),
    }
    if let Some(sink) = sink.as_mut() {
        let sink: &mut (dyn UpgradeFileSink + 'static) = &mut **sink;
        let mut src = match open_staged_file(staged) {
            Ok(f) => f,
            Err(e) => return PublishResult::Failed(e),
        };
        if !spec.matches_file(&mut src) {
            return PublishResult::Failed("文件校验失败".into());
        }
        if src.seek(SeekFrom::Start(0)).is_err() {
            return PublishResult::Failed("读取下载暂存文件失败".into());
        }
        match sink.create_file_from_reader(rel, &mut src, prog) {
            Ok(_) => {}
            Err(e) if e.contains("取消") => return PublishResult::Cancelled,
            Err(e) => return PublishResult::Failed(e),
        }
        if let Err(e) = sink.cleanup_temp_stage(staged, Some(&mut src), prog) {
            return PublishResult::Failed(e);
        }
        drop(src);
        if let Err(e) = sink.cleanup_temp_stage(staged, None, prog) {
            return PublishResult::Failed(e);
        }
        return PublishResult::Resolved;
    }
    let Ok(dest) = ensure_dest_parent(target, iso, rel) else {
        return PublishResult::Failed("无法创建目标目录".into());
    };
    if prog.cancelled() {
        return PublishResult::Cancelled;
    }
    match fs::symlink_metadata(&dest) {
        Ok(meta) => {
            if !is_link(&meta) && meta.is_file() && spec.matches(&dest) {
                return PublishResult::Resolved;
            }
            return PublishResult::Conflict;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return PublishResult::Failed("无法检查目标文件".into()),
    }
    match crate::mc::mods::rename_without_overwrite(staged, &dest) {
        Ok(()) => PublishResult::Resolved,
        Err(_) => match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !is_link(&meta) && meta.is_file() && spec.matches(&dest) {
                    PublishResult::Resolved
                } else {
                    PublishResult::Conflict
                }
            }
            Err(_) => PublishResult::Failed("保存目标文件失败".into()),
        },
    }
}

fn reborrow_sink<'a, 'b>(
    sink: &'a mut Option<&'b mut (dyn UpgradeFileSink + 'static)>,
) -> Option<&'a mut (dyn UpgradeFileSink + 'static)> {
    sink.as_mut().map(|s| &mut **s)
}

#[allow(clippy::too_many_arguments)]
async fn run_plan(
    instance: &Instance<'_>,
    iso: bool,
    items: &mut [Option<PendingItem>],
    seed_jobs: Vec<Job>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    sink: &mut Option<&mut (dyn UpgradeFileSink + 'static)>,
) -> Result<(), String> {
    let target = instance.target;
    instance.check()?;
    prog.ensure_not_cancelled()?;
    // 同一相对路径的重复条目：规格一致则合并，不一致则全部标记冲突且不发请求。
    let mut rel_order: Vec<String> = Vec::new();
    let mut rel_jobs: HashMap<String, Vec<Job>> = HashMap::new();
    for job in seed_jobs {
        #[cfg(windows)]
        let key = job.rel.to_uppercase();
        #[cfg(not(windows))]
        let key = job.rel.clone();
        if let Some(group) = rel_jobs.get_mut(&key) {
            group.push(job);
        } else {
            rel_order.push(key.clone());
            rel_jobs.insert(key, vec![job]);
        }
    }
    let mut jobs = Vec::new();
    for rel in rel_order {
        let Some(group) = rel_jobs.remove(&rel) else {
            continue;
        };
        if group.len() == 1 {
            jobs.push(group.into_iter().next().expect("group len is one"));
            continue;
        }
        if group
            .iter()
            .skip(1)
            .all(|j| specs_compatible(&group[0].spec, &j.spec))
        {
            let mut iter = group.into_iter();
            let mut merged = iter.next().expect("group non-empty");
            for j in iter {
                merged.indices.extend(j.indices);
            }
            jobs.push(merged);
        } else {
            for j in group {
                for &idx in &j.indices {
                    if let Some(item) = items.get_mut(idx).and_then(|slot| slot.as_mut()) {
                        set_duplicate_conflict(item);
                    }
                }
            }
        }
    }

    let mirror = Mirror::from_settings(cfg);
    let mut active: Vec<Active> = Vec::new();
    let mut tasks: Vec<DlTask> = Vec::new();
    let mut cleanup = StageCleanup(Vec::new());
    for mut job in jobs {
        prog.ensure_not_cancelled()?;
        let dest = match resolve_dest(target, iso, &job.rel) {
            Ok((_, d)) => d,
            Err(_) => {
                mark_failure(items, &job.indices, "目标路径不安全或包含链接，已拒绝");
                continue;
            }
        };
        match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !is_link(&meta) && meta.is_file() && job.spec.matches(&dest) {
                    mark_resolved(items, &job.indices);
                } else {
                    mark_conflict(items, &job.indices);
                }
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                mark_failure(items, &job.indices, "无法检查目标文件");
                continue;
            }
        }
        if !job.spec.has_info() {
            mark_failure(items, &job.indices, "摘要无效或缺失，无法安全校验");
            continue;
        }
        let Some(file_name) = dest
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
        else {
            mark_failure(items, &job.indices, "文件名无效，未发送请求");
            continue;
        };
        // 暂存与实例解耦。删除或改名实例后，下载器不能重建其目录。
        // 前缀保持 `.glaze-missing-` 以兼容升级 StageWriter 校验。
        let stage_dir_name = format!(".glaze-missing-{}", uuid::Uuid::new_v4());
        let stage_dir_path = target.game_root.join(&stage_dir_name);
        let stage_file = stage_dir_path.join(&file_name);
        let task = match std::mem::replace(
            &mut job.source,
            JobSource::Modrinth {
                downloads: Vec::new(),
            },
        ) {
            JobSource::Modrinth { downloads } => {
                let mut clean = Vec::new();
                for url in &downloads {
                    if let Some(clean_url) = trusted_download_url(url) {
                        if !clean.contains(&clean_url) {
                            clean.push(clean_url);
                        }
                    }
                }
                if clean.is_empty() {
                    mark_failure(
                        items,
                        &job.indices,
                        "下载地址不可信或没有可信下载源，未发送请求",
                    );
                    continue;
                }
                let mut task = DlTask::new(
                    &mirror,
                    &clean[0],
                    stage_file.clone(),
                    job.spec.sha1.clone(),
                    job.spec.size,
                );
                if task.sha1.is_none() {
                    task.sha512 = job.spec.sha512.clone();
                }
                task.extra_urls = clean[1..].to_vec();
                task
            }
            JobSource::CurseForge { url } => {
                let Some(clean) = trusted_download_url(&url) else {
                    mark_failure(
                        items,
                        &job.indices,
                        "下载地址不可信或含签名参数，未发送请求",
                    );
                    continue;
                };
                let mut task = DlTask::new(
                    &mirror,
                    &clean,
                    stage_file.clone(),
                    job.spec.sha1.clone(),
                    job.spec.size,
                );
                if task.sha1.is_none() {
                    task.sha512 = job.spec.sha512.clone();
                }
                if let Some(rest) = clean
                    .strip_prefix("https://edge.forgecdn.net/files/")
                    .filter(|_| !clean.contains(['?', '#']))
                {
                    task.alt_url = Some(format!("https://mediafilez.forgecdn.net/files/{rest}"));
                }
                task
            }
        };
        instance.check()?;
        if sink.is_none() && ensure_dest_parent(target, iso, &job.rel).is_err() {
            mark_failure(items, &job.indices, "无法创建目标目录");
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if !is_link(&meta) && meta.is_file() && job.spec.matches(&dest) {
                mark_resolved(items, &job.indices);
            } else {
                mark_conflict(items, &job.indices);
            }
            continue;
        }
        let stage_dir_path = if sink.is_some() {
            let Some(s) = sink.as_mut() else {
                mark_failure(items, &job.indices, "无法创建暂存文件");
                continue;
            };
            let s: &mut (dyn UpgradeFileSink + 'static) = &mut **s;
            match s.create_temp_stage(&stage_dir_name, prog) {
                Ok(p) if p == stage_dir_path => p,
                Ok(p) => {
                    return Err(format!("下载暂存目录路径不一致，残留：{}", p.display()));
                }
                Err(e) => {
                    mark_failure(items, &job.indices, &e);
                    continue;
                }
            }
        } else {
            if fs::create_dir(&stage_dir_path).is_err() {
                mark_failure(items, &job.indices, "无法创建暂存文件");
                continue;
            }
            cleanup.push(stage_dir_path.clone());
            stage_dir_path
        };
        active.push(Active {
            indices: job.indices,
            rel: job.rel,
            stage_dir: stage_dir_path,
            stage_file,
            spec: job.spec,
        });
        tasks.push(task);
    }

    prog.ensure_not_cancelled()?;
    if active.is_empty() {
        return Ok(());
    }
    let needed = tasks
        .iter()
        .try_fold(0u64, |sum, t| sum.checked_add(t.size))
        .ok_or_else(|| "整合包声明的文件总大小溢出".to_string())?;
    crate::util::ensure_disk_space(&target.game_root, needed, "下载整合包文件")?;
    let threads = (cfg.download_threads as usize).max(1);
    let engine_result = if cfg.download_engine == "v2" {
        let count = tasks.len();
        let source =
            futures_util::stream::iter(tasks.into_iter().map(|t| Ok::<_, String>(Some(t))));
        net::download_stream(source, count, prog, threads).await
    } else {
        net::download_items_v1(Some(app.clone()), tasks, prog, threads).await
    };
    let failures = match engine_result {
        Ok(f) => f,
        Err(e) => {
            if prog.cancelled() || e.contains("取消") {
                return Err("已取消".into());
            }
            let reason = classify_download_error(&e);
            for a in &active {
                mark_failure(items, &a.indices, &reason);
            }
            return Err(format!("下载失败：{reason}"));
        }
    };
    let mut fail_map: HashMap<PathBuf, String> = failures.into_iter().collect();
    for a in &active {
        if prog.cancelled() {
            return Err("已取消".into());
        }
        if let Some(err) = fail_map.remove(&a.stage_file) {
            let reason = classify_download_error(&err);
            mark_failure(items, &a.indices, &reason);
            if let Err(e) = cleanup_active_stage(sink, &mut cleanup, a, prog) {
                return Err(format!("{reason}；{e}"));
            }
            continue;
        }
        if !a.spec.matches(&a.stage_file) {
            mark_failure(items, &a.indices, "文件校验失败");
            if let Err(e) = cleanup_active_stage(sink, &mut cleanup, a, prog) {
                return Err(format!("文件校验失败；{e}"));
            }
            continue;
        }
        instance.check()?;
        match publish_file(
            target,
            iso,
            &a.rel,
            &a.spec,
            &a.stage_file,
            prog,
            reborrow_sink(&mut *sink),
        ) {
            PublishResult::Resolved => mark_resolved(items, &a.indices),
            PublishResult::Conflict => mark_conflict(items, &a.indices),
            PublishResult::Cancelled => return Err("已取消".into()),
            PublishResult::Failed(reason) => mark_failure(items, &a.indices, &reason),
        }
        if sink.is_none() {
            cleanup.remove(&a.stage_dir);
        }
    }
    prog.ensure_not_cancelled()
}

fn cleanup_active_stage(
    sink: &mut Option<&mut (dyn UpgradeFileSink + 'static)>,
    cleanup: &mut StageCleanup,
    a: &Active,
    prog: &Progress,
) -> Result<(), String> {
    if let Some(s) = sink.as_mut() {
        let s: &mut (dyn UpgradeFileSink + 'static) = &mut **s;
        s.cleanup_temp_stage(&a.stage_file, None, prog)?;
    } else {
        cleanup.remove(&a.stage_dir);
    }
    Ok(())
}

// ---------------------------------------------------------------- 导入入口

enum LocalState {
    Missing,
    Resolved,
    Conflict,
    Unsafe,
}

fn check_local(target: &Target, iso: bool, rel: &str, spec: &Spec) -> LocalState {
    match resolve_dest(target, iso, rel) {
        Err(_) => LocalState::Unsafe,
        Ok((_, dest)) => match fs::symlink_metadata(&dest) {
            Ok(meta) => {
                if !is_link(&meta) && meta.is_file() && spec.has_info() && spec.matches(&dest) {
                    LocalState::Resolved
                } else {
                    LocalState::Conflict
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalState::Missing,
            Err(_) => LocalState::Unsafe,
        },
    }
}

pub(super) async fn process_import(
    target: &Target,
    entries: Vec<ImportEntry>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
) -> Result<ImportOutcome, String> {
    process_import_inner(target, entries, app, cfg, prog, None).await
}

pub(super) async fn process_import_owned(
    target: &Target,
    entries: Vec<ImportEntry>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    sink: &mut (dyn UpgradeFileSink + 'static),
) -> Result<ImportOutcome, String> {
    process_import_inner(target, entries, app, cfg, prog, Some(sink)).await
}

async fn process_import_inner(
    target: &Target,
    entries: Vec<ImportEntry>,
    app: &Emitter,
    cfg: &Settings,
    prog: &Progress,
    sink: Option<&mut (dyn UpgradeFileSink + 'static)>,
) -> Result<ImportOutcome, String> {
    let mut sink = sink;
    let instance = Instance::open(target)?;
    prog.ensure_not_cancelled()?;
    let iso = target.isolated;
    let mut items: Vec<Option<PendingItem>> = Vec::with_capacity(entries.len());
    let mut seed_jobs: Vec<Job> = Vec::new();
    for entry in entries {
        prog.ensure_not_cancelled()?;
        match entry {
            ImportEntry::Modrinth {
                path,
                downloads,
                size,
                sha1,
                sha512,
            } => {
                let spec = Spec::new(size, sha1, sha512);
                let mut trusted: Vec<String> = Vec::new();
                for url in &downloads {
                    if let Some(clean) = trusted_download_url(url) {
                        if !trusted.contains(&clean) {
                            trusted.push(clean);
                        }
                    }
                }
                let mut item = PendingItem::default();
                let norm = match validate_relative(&path) {
                    Ok(n) => n,
                    Err(_) => {
                        item.reason = "路径不安全，已拒绝".into();
                        items.push(Some(item));
                        continue;
                    }
                };
                item.relative_path = Some(norm.clone());
                let job_source = if downloads.is_empty() {
                    item.reason = "作者未授权分发（无分发授权），需要手动下载".into();
                    None
                } else if trusted.is_empty() {
                    item.reason = "下载地址不可信或含签名参数，未发送请求".into();
                    None
                } else {
                    item.reason = "文件缺失".into();
                    Some(JobSource::Modrinth { downloads: trusted })
                };
                match check_local(target, iso, &norm, &spec) {
                    LocalState::Resolved => items.push(None),
                    LocalState::Conflict => {
                        set_conflict(&mut item);
                        items.push(Some(item));
                    }
                    LocalState::Unsafe => {
                        item.reason = "目标路径不安全或包含链接，已拒绝".into();
                        items.push(Some(item));
                    }
                    LocalState::Missing => {
                        let idx = items.len();
                        items.push(Some(item));
                        if let Some(source_job) = job_source {
                            seed_jobs.push(Job {
                                indices: vec![idx],
                                rel: norm,
                                spec,
                                source: source_job,
                            });
                        }
                    }
                }
            }
            ImportEntry::CurseForge { meta } => match meta {
                Err(e) => {
                    items.push(Some(PendingItem {
                        relative_path: None,
                        reason: classify_cf_error(&e),
                    }));
                }
                Ok(file_meta) => {
                    let mut item = PendingItem::default();
                    let idx = items.len();
                    let resolved =
                        apply_cf_meta(&mut item, file_meta, target, iso, &mut seed_jobs, idx);
                    items.push((!resolved).then_some(item));
                }
            },
        }
    }
    let total = items.len();
    prog.set_label("下载整合包文件");
    let result = run_plan(
        &instance,
        iso,
        &mut items,
        seed_jobs,
        app,
        cfg,
        prog,
        &mut sink,
    )
    .await;
    prog.ensure_not_cancelled()?;
    let remaining: Vec<PendingItem> = items.into_iter().flatten().collect();
    match result {
        Ok(()) => {
            let missing_lines: Vec<String> = remaining.iter().map(display_line).collect();
            let ok = total.saturating_sub(remaining.len());
            Ok(ImportOutcome {
                total,
                ok,
                missing_lines,
            })
        }
        Err(e) => Err(e),
    }
}

fn apply_cf_meta(
    item: &mut PendingItem,
    meta: FileMeta,
    target: &Target,
    iso: bool,
    seed_jobs: &mut Vec<Job>,
    idx: usize,
) -> bool {
    let file_name = super::sanitize_file_name(&meta.file_name);
    let spec = Spec::new(
        meta.size,
        (!meta.sha1.trim().is_empty()).then(|| meta.sha1.trim().to_string()),
        None,
    );
    if file_name.is_empty() {
        item.reason = "文件名无效，未发送请求".into();
        return false;
    }
    let rel_candidate = format!("{}/{}", super::cf_subdir(meta.class_id), file_name);
    let norm = match validate_relative(&rel_candidate) {
        Ok(n) => n,
        Err(_) => {
            item.relative_path = None;
            item.reason = "文件名无效或路径不安全，未发送请求".into();
            return false;
        }
    };
    item.relative_path = Some(norm.clone());
    let url = match (meta.url, meta.url_error) {
        (_, Some(e)) => {
            item.reason = classify_cf_error(&e);
            None
        }
        (Some(raw), None) if !raw.trim().is_empty() => {
            if let Some(clean) = trusted_download_url(&raw) {
                item.reason = "文件缺失".into();
                Some(clean)
            } else {
                item.reason = "下载地址不可信或含签名参数，未发送请求".into();
                None
            }
        }
        _ => {
            item.reason = "作者未授权分发（无分发授权），需要手动下载".into();
            None
        }
    };
    match check_local(target, iso, &norm, &spec) {
        LocalState::Resolved => true,
        LocalState::Conflict => {
            set_conflict(item);
            false
        }
        LocalState::Unsafe => {
            item.reason = "目标路径不安全或包含链接，已拒绝".into();
            false
        }
        LocalState::Missing => {
            let Some(clean_url) = url else {
                return false;
            };
            seed_jobs.push(Job {
                indices: vec![idx],
                rel: norm,
                spec,
                source: JobSource::CurseForge { url: clean_url },
            });
            false
        }
    }
}
