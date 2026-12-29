//! Identity held across queue waits, confirmations and retries. Never resolve a
//! destination from the current selection after admission.
use super::cloning::{self, DirErr};
use crate::{paths, settings::Settings};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

struct Directory {
    path: PathBuf,
    canonical: PathBuf,
    id: (u64, u64),
    _handle: File,
}

fn reason(e: DirErr) -> String {
    match e {
        DirErr::Gone(m) | DirErr::Link(m) | DirErr::Other(m) => m,
    }
}

impl Directory {
    fn capture(path: &Path) -> Result<Self, String> {
        let (handle, id, canonical) = cloning::open_plain_dir(path, "资源目标").map_err(reason)?;
        Ok(Self {
            path: path.into(),
            id,
            canonical,
            _handle: handle,
        })
    }

    fn verify(&self, lock: bool) -> Result<File, String> {
        let open = if lock {
            cloning::open_plain_dir_locked
        } else {
            cloning::open_plain_dir
        };
        let (file, id, canonical) = open(&self.path, "资源目标").map_err(reason)?;
        if self.id != id || self.canonical != canonical {
            return Err(format!("目标目录已被替换：{}", self.path.display()));
        }
        Ok(file)
    }
}

pub(crate) struct Original {
    handle: File,
}

impl Original {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !meta.is_file() || cloning::is_reparse(&meta) {
            return Err("旧文件不是普通文件".into());
        }
        let handle = File::open(path).map_err(|e| e.to_string())?;
        let (_, links) = cloning::file_identity_links(&handle).map_err(|e| e.to_string())?;
        if links != 1 {
            return Err("旧文件存在硬链接，已保留原件".into());
        }
        Ok(Self { handle })
    }

    pub(crate) fn verify(&self, path: &Path) -> Result<(), String> {
        let current = Self::open(path)?;
        let identity = |f: &File| cloning::file_identity_links(f).map_err(|e| e.to_string());
        if identity(&self.handle)? != identity(&current.handle)? {
            return Err("旧文件已被替换，已保留原件".into());
        }
        Ok(())
    }
}

pub(crate) struct ResourceTarget {
    context: u64,
    registration: String,
    isolation: bool,
    parents: Vec<Directory>,
    dir: PathBuf,
    destination: OnceLock<Directory>,
}

impl ResourceTarget {
    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }

    #[cfg(test)]
    pub(crate) fn synthetic(dir: &Path) -> Self {
        Self {
            context: paths::resource_context(),
            registration: String::new(),
            isolation: true,
            parents: vec![Directory::capture(dir).unwrap()],
            dir: dir.into(),
            destination: OnceLock::new(),
        }
    }

    pub(crate) fn capture(
        root: &Path,
        version: &str,
        isolation: bool,
        dir: &Path,
    ) -> Result<Arc<Self>, String> {
        let cfg = Settings::load();
        let mut parents = vec![Directory::capture(root)?];
        if !version.is_empty() {
            super::validate_name(version)?;
            if version != version.trim() {
                return Err("实例名无效".into());
            }
            let versions = root.join("versions");
            parents.push(Directory::capture(&versions)?);
            parents.push(Directory::capture(&versions.join(version))?);
        }
        let parent = if isolation && !version.is_empty() && dir != root.join("modpacks") {
            &parents[2].path
        } else {
            root
        };
        if dir.parent() != Some(parent) || !root.is_absolute() {
            return Err("资源目录与实例不匹配".into());
        }
        let target = Arc::new(Self {
            context: paths::resource_context(),
            registration: cfg.active_root,
            isolation,
            parents,
            dir: dir.into(),
            destination: OnceLock::new(),
        });
        target.verify()?;
        Ok(target)
    }

    fn check(&self, lock: bool) -> Result<Vec<File>, String> {
        let cfg = Settings::load();
        let root = &self.parents[0].path;
        let mut entries = cfg.game_roots.iter().filter(|r| r.id == self.registration);
        let registered = entries.next().ok_or("游戏根目录已移除")?;
        let path = Path::new(registered.path.trim());
        if cfg.load_error.is_some()
            || self.registration.is_empty()
            || entries.next().is_some()
            || path.as_os_str().is_empty()
            || paths::root().join(path) != *root
            || paths::game_dir() != *root
            || paths::resource_context() != self.context
            || cfg.active_root != self.registration
            || cfg.version_isolation != self.isolation
        {
            return Err("游戏根目录或版本隔离已变化，请重新选择".into());
        }
        let mut guards = self
            .parents
            .iter()
            .map(|d| d.verify(lock))
            .collect::<Result<Vec<_>, _>>()?;
        if self.destination.get().is_none() {
            if lock && !self.dir.try_exists().map_err(|e| e.to_string())? {
                // Only the final child may be absent. Never recreate a missing instance.
                fs::create_dir(&self.dir).map_err(|e| e.to_string())?;
            }
            match fs::symlink_metadata(&self.dir) {
                Ok(_) => {
                    let _ = self.destination.set(Directory::capture(&self.dir)?);
                }
                Err(e) if !lock && e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        if let Some(dir) = self.destination.get() {
            guards.push(dir.verify(lock)?);
        }
        Ok(guards)
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        self.check(false).map(drop)
    }

    pub(crate) fn for_write(&self) -> Result<Vec<File>, String> {
        self.check(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn g16_directory_and_file_ids_survive_same_name_replacement() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../Temp")
            .join(format!("g16-identity-{}", uuid::Uuid::new_v4()));
        let dir = root.join("instance");
        fs::create_dir_all(&dir).unwrap();
        let held = Directory::capture(&dir).unwrap();
        let old = dir.join("original.jar");
        fs::write(&old, b"unchanged").unwrap();
        let original = Original::open(&old).unwrap();
        original.verify(&old).unwrap();
        fs::rename(&old, dir.join("moved.jar")).unwrap();
        fs::write(&old, b"unchanged").unwrap();
        assert!(original.verify(&old).is_err());
        drop(original);
        held.verify(false).unwrap();
        fs::rename(&dir, root.join("moved")).unwrap();
        assert!(held.verify(false).is_err());
        fs::create_dir(&dir).unwrap();
        assert!(held.verify(false).is_err());
        assert_eq!(
            fs::read(root.join("moved/moved.jar")).unwrap(),
            b"unchanged"
        );
    }
}
