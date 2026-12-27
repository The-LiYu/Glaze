//! Only the loader pipeline owns these two cache namespaces. Never recurse or
//! delete directories: a custom cache can contain unrelated user files.
use crate::paths;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, OnceLock,
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

pub static GATE: RwLock<()> = RwLock::const_new(());
static LIMIT: AtomicU32 = AtomicU32::new(256);
type Exclusive = RwLockWriteGuard<'static, ()>;
static WORK: OnceLock<mpsc::Sender<Option<Exclusive>>> = OnceLock::new();

pub struct Install(Option<RwLockReadGuard<'static, ()>>);
pub async fn begin_install() -> Install {
    Install(Some(GATE.read().await))
}
impl Drop for Install {
    fn drop(&mut self) {
        drop(self.0.take());
        refresh();
    }
}

pub fn set_limit(mib: u32) {
    if LIMIT.swap(mib, Ordering::SeqCst) != mib {
        refresh();
    }
}
pub fn refresh() {
    if let Some(tx) = WORK.get() {
        let _ = tx.send(None);
    }
}
pub fn manual() -> bool {
    let Ok(lock) = GATE.try_write() else {
        return false;
    };
    WORK.get().is_some_and(|tx| tx.send(Some(lock)).is_ok())
}
pub fn start(mib: u32, report: impl Fn(PathBuf, u64, Option<u64>) + Send + 'static) {
    LIMIT.store(mib, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    if WORK.set(tx).is_err() {
        return;
    }
    std::thread::spawn(move || {
        loop {
            let request = rx
                .recv_timeout(Duration::from_secs(6 * 3600))
                .unwrap_or(None);
            let manual = request.is_some();
            // Never queue a writer behind a running install. Its Drop schedules another pass.
            let Some(_lock) = request.or_else(|| GATE.try_write().ok()) else {
                continue;
            };
            let root = paths::cache_dir();
            let limit = u64::from(LIMIT.load(Ordering::SeqCst)) * 1024 * 1024;
            let (size, freed) = sweep(
                &root,
                if manual {
                    Some(0)
                } else {
                    (limit > 0).then_some(limit)
                },
            );
            report(root, size, manual.then_some(freed));
        }
    });
    refresh();
}

fn plain(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    !m.file_type().is_symlink()
}
fn directory(p: &Path) -> bool {
    p.is_absolute()
        && !p.components().any(|c| c == std::path::Component::ParentDir)
        && p.ancestors()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .all(|a| fs::symlink_metadata(a).is_ok_and(|m| plain(&m) && m.is_dir()))
}
// Validate before the pipeline opens existing files or creates missing ones.
pub fn safe_target(p: &Path) -> bool {
    if !p.is_absolute()
        || !p.starts_with(paths::cache_dir())
        || p.components().any(|c| c == std::path::Component::ParentDir)
    {
        return false;
    }
    p.ancestors()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .all(|a| match fs::symlink_metadata(a) {
            Ok(m) => plain(&m) && if a == p { m.is_file() } else { m.is_dir() },
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        })
}

fn regular(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p)
        .ok()
        .filter(|m| plain(m) && m.is_file())
}
fn marker(jar: &Path) -> PathBuf {
    jar.with_extension("jar.glaze-used")
}
const MAGIC: &[u8] = b"Glaze cache access v1";
fn stamp(p: &Path) -> Option<SystemTime> {
    let m = regular(p)?;
    if m.len() != MAGIC.len() as u64 || fs::read(p).ok()? != MAGIC {
        return None;
    }
    m.modified().ok()
}
// Only the dedicated marker's timestamp records a successful use. Legacy
// objects have no history and sort before every observed hit.
pub fn touch(jar: &Path) {
    use std::io::Write;
    let root = paths::cache_dir();
    let Some(parent) = jar.parent() else { return };
    if !jar.starts_with(&root) || !directory(parent) || regular(jar).is_none() {
        return;
    }
    let p = marker(jar);
    if let Ok(mut f) = fs::File::create_new(&p) {
        let _ = f.write_all(MAGIC);
    } else if stamp(&p).is_some() {
        if let Ok(f) = fs::OpenOptions::new().write(true).open(p) {
            let _ = f.set_modified(SystemTime::now());
        }
    }
}

fn entries(dir: &Path) -> impl Iterator<Item = String> {
    directory(dir)
        .then(|| fs::read_dir(dir).ok())
        .flatten()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
}
fn version(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_+".contains(&c))
}
fn installer(name: &str) -> bool {
    name.strip_suffix("-installer.jar")
        .and_then(|s| {
            s.strip_prefix("forge-")
                .or_else(|| s.strip_prefix("neoforge-"))
        })
        .is_some_and(|s| s.contains('.') && version(s))
}
fn remove(p: &Path) -> u64 {
    let Some(m) = regular(p) else { return 0 };
    if fs::remove_file(p).is_ok() {
        m.len()
    } else {
        0
    }
}

const AGE: Duration = Duration::from_secs(7 * 86400);
fn expired(dir: &Path, name: &str) -> u64 {
    let Some((base, suffix)) = name.split_once("-installer.jar") else {
        return 0;
    };
    if !installer(&format!("{base}-installer.jar")) {
        return 0;
    }
    let suffix = suffix.strip_prefix(".repair").unwrap_or(suffix);
    let part = match suffix {
        ".part" => dir.join(name),
        ".v2.part" | ".v2.part.meta" | ".v2.part.meta.new" => {
            dir.join(name.trim_end_matches(".meta.new").trim_end_matches(".meta"))
        }
        _ => return 0,
    };
    let mut group = vec![part.clone()];
    if suffix.starts_with(".v2") {
        group.extend([
            part.with_extension("part.meta"),
            part.with_extension("part.meta.new"),
        ]);
    }
    for p in &group {
        match fs::symlink_metadata(p) {
            Ok(m)
                if plain(&m)
                    && m.is_file()
                    && m.modified()
                        .and_then(|t| t.elapsed().map_err(std::io::Error::other))
                        .is_ok_and(|a| a >= AGE) =>
            {
                ()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return 0,
        }
    }
    // A matching checkpoint may still resume after weeks offline.
    if let Some(data) = regular(&part) {
        // v1 resumes directly from a nonempty prefix, without a checkpoint.
        if suffix == ".part" && data.len() > 0 {
            let target = dir.join(name.trim_end_matches(".part"));
            if regular(&target).is_none() || !crate::mc::loader::installer_usable(&target) {
                return 0;
            }
        }
        for p in &group[1..] {
            if let Some(meta) = regular(p) {
                if meta.len() > 1024 * 1024 {
                    return 0;
                }
                let Ok(bytes) = fs::read(p) else { return 0 };
                if let Ok(state) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if state["version"] == 1
                        && state["size"] == data.len()
                        && state["digest"].as_str().is_some_and(|s| !s.is_empty())
                        && state["ranges"].as_array().is_some_and(|a| !a.is_empty())
                    {
                        return 0;
                    }
                }
            }
        }
    }
    group.iter().map(|p| remove(p)).sum()
}

fn sweep(root: &Path, limit: Option<u64>) -> (u64, u64) {
    let mut objects = Vec::new();
    let mut size = 0;
    let mut freed = 0;
    let mut add = |jar: PathBuf, json: Option<PathBuf>| {
        let Some(m) = regular(&jar) else { return };
        let used = stamp(&marker(&jar));
        let mut bytes = m.len();
        if let Some(p) = &json {
            let Some(meta) = regular(p) else { return };
            if used.is_none() {
                // Before access markers existed, require a matching Mojang version descriptor.
                if meta.len() > 8 * 1024 * 1024 {
                    return;
                }
                let Some(v) = fs::read(p)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                else {
                    return;
                };
                if v["id"].as_str() != jar.file_stem().and_then(|s| s.to_str())
                    || !v["downloads"]["client"].is_object()
                {
                    return;
                }
            }
            bytes += meta.len();
        } else if used.is_none() && !crate::mc::loader::installer_usable(&jar) {
            return;
        }
        size += bytes;
        objects.push((used, jar, json));
    };
    let vanilla = root.join("vanilla");
    for id in entries(&vanilla).filter(|s| version(s)) {
        let dir = vanilla.join(&id);
        if directory(&dir) {
            add(
                dir.join(format!("{id}.jar")),
                Some(dir.join(format!("{id}.json"))),
            );
        }
    }
    let loaders = root.join("loaders");
    for name in entries(&loaders) {
        if installer(&name) {
            add(loaders.join(name), None)
        } else {
            freed += expired(&loaders, &name);
        }
    }
    if let Some(limit) = limit {
        objects.sort_unstable();
        for (used, jar, json) in objects {
            if size <= limit {
                break;
            }
            if !directory(jar.parent().unwrap()) {
                continue;
            }
            let mut removed = remove(&jar);
            if !matches!(jar.try_exists(), Ok(false)) {
                continue;
            }
            if let Some(p) = json {
                removed += remove(&p);
            }
            if used.is_some() {
                remove(&marker(&jar));
            }
            freed += removed;
            size = size.saturating_sub(removed);
        }
    }
    (size, freed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{prelude::*, settings::Settings};
    use std::process::Command;

    fn age(p: &Path) {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(SystemTime::now() - AGE - Duration::from_secs(60))
            .unwrap();
    }
    fn wait_until(f: impl Fn() -> bool) {
        for _ in 0..500 {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("cache worker timed out");
    }

    // Use a child for each launch: paths, Slint and the worker are process globals.
    #[test]
    fn settings_and_restart() {
        let Ok(phase) = std::env::var("GLAZE_CACHE_TEST_PHASE") else {
            let base = std::env::temp_dir().join(format!("glaze-cache-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&base).unwrap();
            for phase in ["seed", "restart"] {
                assert!(Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cache::tests::settings_and_restart",
                        "--nocapture"
                    ])
                    .env("GLAZE_ROOT", &base)
                    .env("GLAZE_CACHE_TEST_PHASE", phase)
                    .status()
                    .unwrap()
                    .success());
            }
            fs::remove_dir_all(base).unwrap();
            return;
        };
        let base = paths::init();
        assert!(base
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("glaze-cache-"));
        let parent = base.join("custom");
        let root = parent.join("Glaze-cache");
        let loaders = root.join("loaders");
        let hot = root.join("vanilla/1.20/1.20.jar");
        let cold = root.join("vanilla/1.21/1.21.jar");
        let unknown = loaders.join("forge-1.2-3.4-installer.jar");
        if phase == "seed" {
            fs::create_dir_all(&loaders).unwrap();
            fs::write(paths::config_path(), b"{}").unwrap();
            let mut cfg = Settings::load();
            assert_eq!(cfg.cache_limit_mib, 256);
            cfg.cache_dir = parent.to_string_lossy().into_owned();
            cfg.save().unwrap();
            paths::set_cache_dir(&cfg.cache_dir);
            for id in ["1.20", "1.21"] {
                let src = paths::versions_dir().join(id);
                fs::create_dir_all(&src).unwrap();
                fs::write(src.join(format!("{id}.jar")), b"jar").unwrap();
                fs::write(src.join(format!("{id}.json")), b"{}").unwrap();
                crate::mc::loader::write_vanilla_cache(id).unwrap();
            }
            #[cfg(windows)]
            {
                let outside = base.join("outside");
                fs::create_dir(&outside).unwrap();
                let link = root.join("vanilla/1.22");
                let jar = outside.join("1.22.jar");
                fs::write(&jar, b"external").unwrap();
                fs::write(
                    outside.join("1.22.json"),
                    br#"{"id":"1.22","downloads":{"client":{}}}"#,
                )
                .unwrap();
                assert!(Command::new("powershell.exe")
                    .args(["-NoProfile","-NonInteractive","-Command","New-Item -ItemType Junction -Path $env:GLAZE_LINK -Target $env:GLAZE_OUT -ErrorAction Stop | Out-Null"])
                    .env("GLAZE_LINK",&link).env("GLAZE_OUT",&outside).status().unwrap().success());
                assert!(!directory(&link));
                assert!(!safe_target(&link.join("1.22.jar")));
                assert_eq!(sweep(&root, Some(10)), (10, 0));
                assert!(jar.exists());
                fs::remove_dir(link).unwrap();
            }
            age(&marker(&cold));
            age(&hot);
            fs::write(&unknown, b"private").unwrap();
            let file = |ext: &str| loaders.join(format!("forge-1.20-47.0-installer.jar{ext}"));
            for ext in [".part", ".v2.part", ".v2.part.meta", ".repair.v2.part"] {
                fs::write(file(ext), b"abc").unwrap();
                age(&file(ext));
            }
            let meta = file(".v2.part.meta");
            fs::write(
                &meta,
                br#"{"version":1,"size":3,"digest":"abc","ranges":[[0,2,1]]}"#,
            )
            .unwrap();
            age(&meta);
            fs::write(file(".repair.v2.part.meta.new"), b"new").unwrap();
            assert_eq!(sweep(&root, None), (10, 0));
            age(&file(".repair.v2.part.meta.new"));
            assert_eq!(sweep(&root, None), (10, 6));
            assert!(file(".part").exists() && meta.exists() && file(".v2.part").exists());
            fs::write(&meta, b"bad").unwrap();
            age(&meta);
            assert_eq!(sweep(&root, None), (10, 6));
            assert!(!meta.exists() && !file(".v2.part").exists());
            return;
        }
        let cfg = Settings::load();
        paths::set_cache_dir(&cfg.cache_dir);
        assert_eq!(paths::cache_dir(), root);
        assert_eq!(sweep(&root, Some(5)), (5, 5));
        assert!(!cold.exists() && !cold.with_extension("json").exists() && hot.exists());
        assert!(!directory(&root.join("../Glaze-cache")));
        let ui = AppWindow::new().unwrap();
        let state = Rc::new(RefCell::new(AppState {
            root: base.clone(),
            versions: vec![],
            manifest: vec![],
            accounts: vec![],
            sel: None,
            dl_filter: String::new(),
            dl_search: String::new(),
            ip_edited: false,
            res_cat: 0,
            res_q: String::new(),
            res_all_mc: false,
            res_loader: String::new(),
            res_sort: 0,
            res_src: 0,
            res_page: 1,
        }));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let lease = rt.block_on(begin_install());
        crate::ui::settings::bind(&ui, state);
        ui.set_cfg_cache_limit(0);
        ui.invoke_cfg_changed();
        assert_eq!(Settings::load().cache_limit_mib, 0);
        ui.invoke_clean_cache();
        ui.invoke_reset_cache();
        assert_eq!(paths::cache_dir(), root);
        assert!(hot.exists() && ui.get_toast_text().contains("正在使用"));
        fs::File::options()
            .write(true)
            .open(&hot)
            .unwrap()
            .set_len(1024 * 1024)
            .unwrap();
        ui.set_cfg_cache_limit(1);
        ui.invoke_cfg_changed();
        assert!(hot.exists());
        drop(lease);
        wait_until(|| !hot.exists() && GATE.try_write().is_ok());
        assert!(unknown.exists() && paths::versions_dir().join("1.20/1.20.jar").exists());
        crate::mc::loader::write_vanilla_cache("1.20").unwrap();
        ui.invoke_clean_cache();
        wait_until(|| !hot.exists() && GATE.try_write().is_ok());
        assert!(unknown.exists());
    }
}
