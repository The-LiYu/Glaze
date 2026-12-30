//! 普通导入逐层打开内包，保留当前读取句柄，释放上一层。
use super::{install::resource_target, sniff, PackKind, Progress, COPY_BUFFER_SIZE};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

struct OwnedTemp {
    path: PathBuf,
    id: resource_target::Identity,
}

impl OwnedTemp {
    fn remove_owned(&self) -> Result<(), String> {
        resource_target::StrictFile::open(&self.path, "嵌套包临时文件", Some(self.id))?
            .remove_at(&self.path)
    }

    #[cfg(windows)]
    fn listed(&self) -> Result<bool, String> {
        let parent = self.path.parent().ok_or("缺少缓存目录")?;
        for entry in std::fs::read_dir(parent).map_err(|e| e.to_string())? {
            if entry.map_err(|e| e.to_string())?.path() == self.path {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[cfg(windows)]
    fn cleanup(&self, mut wait: impl FnMut(std::time::Duration)) -> Result<(), String> {
        // 标记删除后，最后一个共享句柄关闭前目录仍可能列出该文件。
        // 成功标记后只等待目录项消失，绝不对同名新文件再次发起删除。
        let mut removal = self.remove_owned();
        let mut delays = [5, 10, 20, 40, 80, 160].into_iter();
        while self.listed()? {
            let Some(delay) = delays.next() else {
                return removal.and(Err("等待目录项消失超时".into()));
            };
            wait(std::time::Duration::from_millis(delay));
            if removal.is_err() {
                removal = self.remove_owned();
            }
        }
        Ok(())
    }
}

impl Drop for OwnedTemp {
    fn drop(&mut self) {
        #[cfg(windows)]
        let result = self.cleanup(std::thread::sleep);
        #[cfg(not(windows))]
        let result = self.remove_owned();
        if let Err(e) = result {
            crate::log_warn!("未能确认嵌套包临时文件已清理 {}：{e}", self.path.display());
        }
    }
}

pub(super) struct Package {
    // 字段按声明顺序释放。先关闭 ZIP，再检查身份并清理临时文件。
    pub zip: ZipArchive<File>,
    _guard: Option<OwnedTemp>,
}

fn unpack(
    src: &mut impl Read,
    dir: &Path,
    remaining: &mut u64,
    prog: &Progress,
) -> Result<Package, String> {
    prog.ensure_not_cancelled()?;
    std::fs::create_dir_all(dir).map_err(|e| format!("创建缓存目录失败：{e}"))?;
    let path = dir.join(format!(".glaze-nested-{}.mrpack", uuid::Uuid::new_v4()));
    let mut options = File::options();
    options.create_new(true).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    let file = options
        .open(&path)
        .map_err(|e| format!("创建嵌套包临时文件失败：{e}"))?;
    let (id, _) = resource_target::open_regular_file_identity(&file)
        .map_err(|e| format!("读取临时文件身份失败 {}：{e}", path.display()))?;
    let guard = OwnedTemp { path, id };
    let mut dst = file;
    let mut buf = vec![0; COPY_BUFFER_SIZE];
    loop {
        prog.ensure_not_cancelled()?;
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("读取嵌套包失败：{e}"))?;
        prog.ensure_not_cancelled()?;
        if n == 0 {
            break;
        }
        *remaining = remaining
            .checked_sub(n as u64)
            .ok_or("嵌套包累计解包大小超过上限")?;
        dst.write_all(&buf[..n])
            .map_err(|e| format!("写入嵌套包失败：{e}"))?;
    }
    dst.rewind().map_err(|e| format!("定位嵌套包失败：{e}"))?;
    let zip = ZipArchive::new(dst).map_err(|e| format!("嵌套整合包不是有效的 zip：{e}"))?;
    Ok(Package {
        zip,
        _guard: Some(guard),
    })
}

pub(super) fn open(
    file: File,
    cache: &Path,
    prog: &Progress,
    mut remaining: u64,
) -> Result<(Package, PackKind), String> {
    prog.ensure_not_cancelled()?;
    let zip = ZipArchive::new(file).map_err(|e| format!("不是有效的 zip：{e}"))?;
    let mut package = Package { zip, _guard: None };
    for depth in 0..=super::MAX_NESTING {
        prog.ensure_not_cancelled()?;
        let kind = sniff(&mut package.zip)?;
        let PackKind::NestedMrpack(entry) = kind else {
            return Ok((package, kind));
        };
        if depth == super::MAX_NESTING {
            return Err("整合包嵌套层数过多，已拒绝".into());
        }
        prog.set_label("解开外层压缩包");
        package = {
            let mut src = package
                .zip
                .by_name(&entry)
                .map_err(|e| format!("读 {entry} 失败：{e}"))?;
            if src.size() > remaining {
                return Err("嵌套包累计解包大小超过上限".into());
            }
            unpack(&mut src, cache, &mut remaining, prog)?
        };
    }
    Err("整合包嵌套层数过多，已拒绝".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cancellation_and_stream_overflow_clean_partial_files() {
        let root = crate::util::temp_test_dir("nested-cancel");
        let prog = Progress::default();
        let mut left = 2;
        let result = unpack(&mut &b"abc"[..], &root, &mut left, &prog);
        assert!(result.err().unwrap().contains("累计"));
        struct Cancel<'a>(&'a Progress);
        impl Read for Cancel<'_> {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.0
                    .cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(0)
            }
        }
        let mut source = (&b"a"[..]).chain(Cancel(&prog));
        let result = unpack(&mut source, &root, &mut left, &prog);
        assert!(result.err().unwrap().contains("取消"));
        assert_eq!(left, 1);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn nested_cleanup_waits_for_blocking_and_shared_handles() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

        let root = crate::util::temp_test_dir("nested-pending");
        let other = root.join("unrelated.mrpack");
        fs::write(&other, b"keep").unwrap();
        for share in [FILE_SHARE_READ, FILE_SHARE_READ | FILE_SHARE_DELETE] {
            let path = root.join(format!("inner-{share}.mrpack"));
            let file = File::create_new(&path).unwrap();
            let (id, _) = resource_target::open_regular_file_identity(&file).unwrap();
            drop(file);
            let mut pin = Some(
                File::options()
                    .read(true)
                    .share_mode(share)
                    .open(&path)
                    .unwrap(),
            );
            let guard = OwnedTemp { path, id };
            guard
                .cleanup(|delay| {
                    if pin.is_some() {
                        drop(pin.take());
                    } else {
                        std::thread::sleep(delay);
                    }
                })
                .unwrap();
            // Windows 可能在共享读句柄关闭前就移除目录项，独占删除权的冲突则必须重试。
            if share == FILE_SHARE_READ {
                assert!(pin.is_none());
            }
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
            assert_eq!(fs::read(&other).unwrap(), b"keep");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nested_cleanup_preserves_replacement() {
        let root = crate::util::temp_test_dir("nested-replacement");
        let path = root.join("inner.mrpack");
        let file = File::create_new(&path).unwrap();
        let (id, _) = resource_target::open_regular_file_identity(&file).unwrap();
        drop(file);
        let guard = OwnedTemp {
            path: path.clone(),
            id,
        };
        fs::rename(&path, root.join("moved")).unwrap();
        fs::write(&path, b"other").unwrap();
        drop(guard);
        assert_eq!(fs::read(&path).unwrap(), b"other");
        fs::remove_dir_all(root).unwrap();
    }
}
