//! 设置页：游戏目录、缓存目录、Java、全局配置

use crate::prelude::*;

/// 递归统计目录占用；没权限/读不到的项直接跳过，别为统计报错
fn dir_size(dir: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut total = 0;
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => total += dir_size(&p),
            Ok(_) => total += e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => {}
        }
    }
    total
}

/// 缓存占用文案，给设置页的「缓存占用」那一行
fn cache_size_text() -> String {
    let n = dir_size(&paths::cache_dir());
    if n == 0 {
        "0 B".to_string()
    } else {
        human_size(n)
    }
}

/// 清空某个目录里的内容（保留目录本身），返回清掉的字节数
fn clear_dir_contents(dir: &Path) -> u64 {
    let before = dir_size(dir);
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
    before
}

/// 清空缓存目录
fn clear_cache() -> u64 {
    clear_dir_contents(&paths::cache_dir())
}

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 进设置页就把缓存占用算出来（磁盘遍历很快，不值得开线程）
    ui.set_cfg_cache_size(SharedString::from(cache_size_text()));
    // 设置页「申请」按钮：浏览器打开 CurseForge 控制台（key 就在那页生成）
    ui.on_open_cf_console(|| open_url("https://console.curseforge.com/"));
    // 运行日志：直接打开 logs 目录，方便反馈时附带最新一份
    ui.on_open_logs(|| open_path(&paths::logs_dir(), false));
    // 游戏目录：添加（原生选目录）
    {
        let u = ui.as_weak();
        ui.on_add_root(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，等这次装完再改游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let picked = rfd::FileDialog::new().set_title("选择游戏目录（.minecraft 或整合包根目录）").pick_folder();
            let Some(dir) = picked else { return };
            let raw = dir.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            if cfg.game_roots.iter().any(|r| r.path.eq_ignore_ascii_case(&raw)) {
                u.set_toast_text(SharedString::from("这个目录已经添加过了"));
                u.set_show_toast(true);
                return;
            }
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "游戏目录".into());
            let id = format!(
                "r{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            );
            cfg.game_roots.push(settings::GameRoot { id, name: name.clone(), path: raw });
            match cfg.save() {
                Ok(_) => {
                    u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
                    push_log(&u, &format!("[Glaze] 已添加游戏目录 {name}"));
                    u.set_toast_text(SharedString::from(format!("已添加目录 {name}")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 游戏目录：移除
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_remove_root(move |id| {
            let Some(u) = u.upgrade() else { return };
            if u.get_install_busy() {
                u.set_toast_text(SharedString::from("正在安装，等这次装完再改游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            if cfg.game_roots.len() <= 1 {
                u.set_toast_text(SharedString::from("至少要保留一个游戏目录"));
                u.set_show_toast(true);
                return;
            }
            let id = id.to_string();
            let Some(pos) = cfg.game_roots.iter().position(|r| r.id == id) else { return };
            let removed = cfg.game_roots.remove(pos).name;
            if cfg.active_root == id {
                cfg.active_root = cfg.game_roots[0].id.clone();
                let path = cfg.active_root_path();
                paths::set_game_root(&path.to_string_lossy());
                let _ = paths::ensure_dirs();
            }
            match cfg.save() {
                Ok(_) => {
                    let gr = paths::game_dir();
                    u.set_roots(ModelRc::new(VecModel::from(root_items(&cfg))));
                    u.set_root_name(SharedString::from(root_name_of(&cfg, &gr)));
                    u.set_game_path(SharedString::from(gr.to_string_lossy().to_string()));
                    {
                        let mut s = st.borrow_mut();
                        s.root = gr.clone();
                        s.sel = None;
                        rescan_into(&u, &mut s);
                    }
                    push_log(&u, &format!("[Glaze] 已移除游戏目录 {removed}"));
                    u.set_toast_text(SharedString::from(format!("已移除目录 {removed}")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 缓存目录
    {
        let u = ui.as_weak();
        ui.on_pick_cache(move || {
            let Some(u) = u.upgrade() else { return };
            let picked = rfd::FileDialog::new().set_title("选择缓存目录").pick_folder();
            let Some(dir) = picked else { return };
            let raw = dir.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            cfg.cache_dir = raw.clone();
            match cfg.save() {
                Ok(_) => {
                    paths::set_cache_dir(&raw);
                    let _ = paths::ensure_dirs();
                    u.set_cfg_cache(SharedString::from(raw.as_str()));
                    u.set_cfg_cache_size(SharedString::from(cache_size_text()));
                    u.set_toast_text(SharedString::from("缓存目录已切换"));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    {
        let u = ui.as_weak();
        ui.on_reset_cache(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            cfg.cache_dir = String::new();
            let _ = cfg.save();
            paths::set_cache_dir("");
            let _ = paths::ensure_dirs();
            u.set_cfg_cache(SharedString::default());
            u.set_cfg_cache_size(SharedString::from(cache_size_text()));
            u.set_toast_text(SharedString::from("缓存目录已恢复默认"));
            u.set_show_toast(true);
        });
    }
    // 清理缓存：弹窗点「清理」后进来，删文件放线程里，别卡界面
    {
        let weak = ui.as_weak();
        ui.on_clean_cache(move || {
            let Some(u) = weak.upgrade() else { return };
            let weak2 = u.as_weak();
            std::thread::spawn(move || {
                let freed = clear_cache();
                let size = cache_size_text();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak2.upgrade() else { return };
                    u.set_cfg_cache_size(SharedString::from(size));
                    let msg = if freed > 0 {
                        format!("已清理 {}", human_size(freed))
                    } else {
                        "缓存本来就是空的".to_string()
                    };
                    u.set_toast_text(SharedString::from(msg));
                    u.set_show_toast(true);
                });
            });
        });
    }
    // Java 手动指定
    {
        let u = ui.as_weak();
        ui.on_pick_java(move || {
            let Some(u) = u.upgrade() else { return };
            let picked = rfd::FileDialog::new()
                .set_title("选择 java.exe")
                .add_filter("Java 可执行文件", &["exe"])
                .pick_file();
            let Some(p) = picked else { return };
            let raw = p.to_string_lossy().to_string();
            let mut cfg = settings::Settings::load();
            cfg.java_path = raw.clone();
            match cfg.save() {
                Ok(_) => {
                    u.set_cfg_java(SharedString::from(raw.as_str()));
                    let javas = java::detect(&raw);
                    u.set_java_items(ModelRc::new(VecModel::from(java_rows(&javas))));
                    u.set_java_hint(SharedString::from("已手动指定 Java，启动时会优先用它。"));
                    u.set_toast_text(SharedString::from("Java 路径已保存"));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    {
        let u = ui.as_weak();
        ui.on_reset_java(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            cfg.java_path = String::new();
            let _ = cfg.save();
            u.set_cfg_java(SharedString::default());
            let javas = java::detect("");
            u.set_java_items(ModelRc::new(VecModel::from(java_rows(&javas))));
            u.set_java_hint(SharedString::from(if javas.is_empty() {
                "没找到可用的 Java，可以在上面手动指定 java.exe。"
            } else {
                "以下 Java 由注册表、常见安装目录与配置扫描得到。"
            }));
            u.set_toast_text(SharedString::from("已恢复自动检测 Java"));
            u.set_show_toast(true);
        });
    }
    {
        let u = ui.as_weak();
        ui.on_cfg_changed(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            let proxy = match settings::normalize_proxy(&u.get_cfg_proxy()) {
                Ok(v) => v,
                Err(e) => {
                    show_error_brief(&u, format!("代理地址无效：{e}"));
                    u.set_cfg_proxy(SharedString::from(cfg.proxy.as_str()));
                    return;
                }
            };
            let thread_text = u.get_cfg_threads();
            let (threads, empty_threads, invalid_threads) =
                match settings::parse_download_threads(&thread_text) {
                    settings::DownloadThreadsInput::Empty => (cfg.download_threads, true, false),
                    settings::DownloadThreadsInput::Valid(threads) => (threads, false, false),
                    settings::DownloadThreadsInput::Invalid => (32, false, true),
                };
            if invalid_threads {
                u.set_cfg_threads(SharedString::from("32"));
            }
            cfg.download_threads = threads;
            cfg.auto_memory = u.get_cfg_auto_memory();
            cfg.memory_mb = u.get_cfg_memory().clamp(512, 65536) as u32;
            cfg.optimize_jvm = u.get_cfg_optimize();
            cfg.version_isolation = u.get_cfg_isolation();
            cfg.mirror = u.get_cfg_mirror().to_string();
            cfg.proxy = proxy;
            // CurseForge key：去掉粘贴时带进来的空白，空串表示不限（资源页会给提示）
            cfg.curseforge_key = u.get_cfg_cf_key().trim().to_string();
            let mode = u.get_cfg_window_mode().to_string();
            cfg.window_mode =
                if matches!(mode.as_str(), "window" | "maximized" | "fullscreen") { mode } else { "window".into() };
            // 宽高允许手输，非法输入就保留原值；上下限防止把窗口开到屏幕外
            let num = |s: SharedString, old: u32, lo: u32, hi: u32| -> u32 {
                s.trim().parse::<i64>().ok().map(|v| v.clamp(lo as i64, hi as i64) as u32).unwrap_or(old)
            };
            cfg.width = num(u.get_cfg_win_w(), cfg.width.max(320), 320, 7680);
            cfg.height = num(u.get_cfg_win_h(), cfg.height.max(240), 240, 4320);
            let show_toast = match cfg.save() {
                Ok(_) => {
                    // key 立刻生效：资源页提示条、详情页请求都用新值，不用重启
                    curseforge::set_key(&cfg.curseforge_key);
                    u.set_cf_key_set(!cfg.curseforge_key.is_empty());
                    // 代理配置变了就重建全局 HTTP client，立即生效
                    if let Err(e) = net::set_proxy(&cfg.proxy) {
                        show_error_brief(&u, format!("应用代理失败：{e}"));
                    }
                    u.set_cfg_proxy(SharedString::from(cfg.proxy.as_str()));
                    // 下载页右上角的“下载源：…”要跟着立刻变，不用重启
                    u.set_mirror_tip(SharedString::from(mirror_tip_text(&cfg.mirror)));
                    if empty_threads {
                        false
                    } else {
                        u.set_toast_text(SharedString::from(if invalid_threads {
                            "下载并发线程无效，已恢复默认 32"
                        } else {
                            "设置已保存"
                        }));
                        true
                    }
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存设置失败：{e}"));
                    false
                }
            };
            if show_toast {
                u.set_show_toast(true);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_dir_contents_keeps_dir_and_reports_freed() {
        let d = std::env::temp_dir().join("glaze-clear-cache-test");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a.bin"), vec![0u8; 1024]).unwrap();
        std::fs::write(d.join("sub").join("b.bin"), vec![0u8; 2048]).unwrap();
        assert_eq!(dir_size(&d), 3072);

        assert_eq!(clear_dir_contents(&d), 3072);
        assert!(d.is_dir(), "缓存目录本身要留着");
        assert_eq!(dir_size(&d), 0);

        let _ = std::fs::remove_dir_all(&d);
    }
}
