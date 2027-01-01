//! 更新只移动已验证的文件。只有本次重启的子进程收到清理凭据。
use super::*;
use mc::install::resource_target::{
    open_regular_file, open_regular_file_identity, Identity, StrictFile,
};
use std::fs::File;

const RECEIPT: &str = "GLAZE_UPDATE_RECEIPT";

pub(crate) struct Staged {
    path: PathBuf,
    id: Identity,
    hash: String,
}

impl Staged {
    #[cfg(test)]
    fn write(path: &Path, source: &mut impl Read) -> Result<Self, String> {
        Self::write_bounded(path, source, None)
    }

    pub(super) fn write_exact(path: &Path, source: &mut impl Read, size: u64) -> Result<Self, String> {
        if !(1..=MAX_UPDATE_EXE).contains(&size) {
            return Err("更新程序大小超出范围".into());
        }
        Self::write_bounded(path, source, Some(size))
    }

    fn write_bounded(path: &Path, source: &mut impl Read, expected: Option<u64>) -> Result<Self, String> {
        let mut out = File::create_new(path).map_err(|e| format!("创建更新暂存文件失败：{e}"))?;
        let (id, _) = open_regular_file_identity(&out).map_err(|e| e.to_string())?;
        let mut staged = Self {
            path: path.into(),
            id,
            hash: String::new(),
        };
        let mut written = 0u64;
        let limit = expected.unwrap_or(MAX_UPDATE_EXE);
        let mut hash = Sha256::new();
        let mut buf = [0; 65536];
        let result = (|| -> std::io::Result<()> {
            loop {
                let n = source.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                if n as u64 > limit - written {
                    return Err(std::io::Error::other("程序超过声明大小"));
                }
                out.write_all(&buf[..n])?;
                written += n as u64;
                hash.update(&buf[..n]);
            }
            out.sync_all()
        })();
        // Unix 的文件身份包含 ctime，写入后从原句柄刷新，失败路径也据此清理。
        #[cfg(unix)]
        {
            staged.id = open_regular_file_identity(&out).map_err(|e| e.to_string())?.0;
        }
        drop(out);
        result.map_err(|e| format!("写入更新暂存文件失败：{e}"))?;
        if written == 0 || expected.is_some_and(|n| n != written) {
            return Err("更新程序为空或长度不符".into());
        }
        staged.hash = format!("{:x}", hash.finalize());
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if let Ok(mut file) = StrictFile::open(&self.path, "更新暂存文件", Some(self.id)) {
            let _ = file.remove_at(&self.path);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    nonce: String,
    old: Identity,
    new: Identity,
    old_hash: String,
    new_hash: String,
}

fn backup_path(cur: &Path, nonce: &str) -> PathBuf {
    cur.with_file_name(format!(".glaze-{nonce}.old"))
}

pub(crate) fn take_receipt() -> Option<String> {
    let value = std::env::var(RECEIPT).ok()?;
    // main 第一行调用，避免凭据传给后续游戏进程。
    std::env::remove_var(RECEIPT);
    Some(value)
}

fn cleanup(cur: &Path, raw: &str) -> Result<(), String> {
    let record: Receipt = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let nonce = uuid::Uuid::parse_str(&record.nonce).map_err(|e| e.to_string())?;
    let path = backup_path(cur, &nonce.to_string());
    let (_pin, id, links) = open_regular_file(cur, "新启动器", false)?;
    if id != record.new || links != 1 || sha256_of_file(cur)? != record.new_hash {
        return Err("启动器与更新记录不一致".into());
    }
    let mut backup = StrictFile::open(&path, "旧版备份", Some(record.old))?;
    if sha256_of_file(&path)? != record.old_hash {
        return Err("旧版备份内容发生变化".into());
    }
    backup.remove_at(&path)
}

pub(crate) fn confirm_startup(raw: String) {
    let Ok(cur) = std::env::current_exe() else {
        return;
    };
    std::thread::spawn(move || {
        // Windows 上父进程退出前，旧映像可能仍被占用。
        for delay in [200, 500, 1000, 2000] {
            std::thread::sleep(Duration::from_millis(delay));
            match cleanup(&cur, &raw) {
                Ok(()) => return,
                Err(e) if delay == 2000 => log_warn!("更新备份未清理：{e}"),
                Err(_) => {}
            }
        }
    });
}

pub(crate) fn apply_update(staged: Staged) -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| format!("无法定位启动器：{e}"))?;
    replace(&cur, staged, |exe, receipt| {
        crate::boot::release_single_instance();
        if let Err(e) = std::process::Command::new(exe)
            .env(RECEIPT, receipt)
            .spawn()
        {
            let locked = crate::boot::ensure_single_instance(false);
            let warning = if locked {
                ""
            } else {
                "，单实例锁已由其他进程持有，请关闭当前窗口"
            };
            return Err(format!("自动重启失败：{e}{warning}"));
        }
        Ok(())
    })?;
    Ok(cur)
}

fn replace(
    cur: &Path,
    mut staged: Staged,
    restart: impl FnOnce(&Path, String) -> Result<(), String>,
) -> Result<(), String> {
    let mut next = StrictFile::open(&staged.path, "更新暂存文件", Some(staged.id))?;
    if sha256_of_file(&staged.path)? != staged.hash {
        return Err("更新暂存文件校验失败，原程序未修改".into());
    }
    let mut old = StrictFile::open(cur, "当前启动器", None)?;
    let old_hash = sha256_of_file(cur)?;
    let nonce = uuid::Uuid::new_v4().to_string();
    let backup = backup_path(cur, &nonce);
    old.move_to(cur, &backup).map_err(|e| {
        format!(
            "移动旧程序失败：{e}，请检查 {} 和 {}",
            cur.display(),
            backup.display()
        )
    })?;
    log_info!("更新备份：{}", backup.display());
    let mut published = false;
    let result = (|| {
        next.move_to(&staged.path, cur)
            .map_err(|e| format!("提交新版本失败：{e}"))?;
        published = true;
        staged.id = next.identity();
        let receipt = Receipt {
            nonce,
            old: old.identity(),
            new: staged.id,
            old_hash,
            new_hash: staged.hash.clone(),
        };
        drop(next);
        restart(
            cur,
            serde_json::to_string(&receipt).map_err(|e| e.to_string())?,
        )
    })();
    let Err(error) = result else { return Ok(()) };
    let rollback = (|| {
        if published {
            let mut new = StrictFile::open(cur, "新启动器", Some(staged.id))?;
            new.move_to(cur, &staged.path)?;
            staged.id = new.identity();
        }
        old.move_to(&backup, cur)
    })();
    match rollback {
        Ok(()) => Err(format!("{error}，已还原旧版本")),
        Err(e) => Err(format!(
            "{error}，还原失败：{e}，请检查旧版备份：{}",
            backup.display()
        )),
    }
}

#[cfg(test)]
mod tests;
