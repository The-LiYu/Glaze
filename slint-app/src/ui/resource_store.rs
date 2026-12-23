//! 资源页数据层：缓存读写、列表项与版本行构造、文件下载

use crate::prelude::*;

/// CurseForge 的一个文件 → 详情页的一行
pub(crate) fn cf_ver_row(f: curseforge::CfFile) -> Option<ResVer> {
    let name = f.file_name.rsplit(['/', '\\']).next().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return None;
    }
    // gameVersions 里 MC 版本和加载器名混在一起，按「开头是数字且带点」认版本号
    let game = f
        .game_versions
        .iter()
        .find(|v| v.contains('.') && v.starts_with(|c: char| c.is_ascii_digit()))
        .cloned()
        .unwrap_or_default();
    let loaders: Vec<String> = f
        .game_versions
        .iter()
        .filter(|v| matches!(v.as_str(), "Fabric" | "Forge" | "NeoForge" | "Quilt"))
        .cloned()
        .collect();
    Some(ResVer {
        number: if f.display_name.is_empty() { name.clone() } else { f.display_name.clone() },
        kind: match f.release_type {
            1 => "release",
            2 => "beta",
            _ => "alpha",
        }
        .to_string(),
        date: f.file_date.get(0..10).unwrap_or("").to_string(),
        loader: loaders.join("/"),
        game,
        filename: name,
        size: f.file_length,
        url: f.download_url.clone().unwrap_or_default(),
        sha1: f.sha1(),
        file_id: f.id,
        state: String::new(),
        installed: false,
    })
}

pub(crate) fn res_mc_of(s: &AppState, all: bool) -> String {
    if all {
        return String::new();
    }
    s.sel
        .and_then(|i| s.versions.get(i))
        .map(|v| v.mc.trim().to_string())
        .unwrap_or_default()
}

pub(crate) fn res_version_of(s: &AppState) -> String {
    s.sel
        .and_then(|i| s.versions.get(i))
        .map(|v| v.name.clone())
        .unwrap_or_default()
}

pub(crate) fn res_loader_of(s: &AppState) -> String {
    let raw = match s.res_loader.as_str() {
        "auto" => s
            .sel
            .and_then(|i| s.versions.get(i))
            .map(|v| v.loader_kind.clone())
            .unwrap_or_default(),
        "all" => String::new(),
        other => other.to_string(),
    };
    match raw.to_lowercase().as_str() {
        "fabric" => "fabric".into(),
        "forge" => "forge".into(),
        "neoforge" => "neoforge".into(),
        "quilt" => "quilt".into(),
        _ => String::new(),
    }
}

/// 把三个筛选器的文案刷到 UI（文案全部由 Rust 算，Slint 侧只负责显示）
pub(crate) fn push_res_labels(ui: &AppWindow, s: &AppState) {
    let mc = res_mc_of(s, s.res_all_mc);
    let mc_label = if mc.is_empty() {
        "版本：全部".to_string()
    } else {
        format!("版本：{mc}")
    };
    let loader = res_loader_of(s);
    let loader_label = if s.res_loader == "auto" && loader.is_empty() {
        "加载器：自动".to_string()
    } else if s.res_loader == "auto" {
        format!("加载器：自动（{}）", loader_name(&loader))
    } else if loader.is_empty() {
        "加载器：全部".to_string()
    } else {
        format!("加载器：{}", loader_name(&loader))
    };
    let sort_label = match s.res_sort {
        1 => "排序：下载量",
        2 => "排序：最新",
        _ => "排序：相关度",
    };
    ui.set_res_mc_label(SharedString::from(mc_label));
    ui.set_res_loader_label(SharedString::from(loader_label));
    ui.set_res_sort_label(SharedString::from(sort_label.to_string()));
}

pub(crate) fn res_meta(h: &modrinth::Hit) -> String {
    let mut s = format!("{} 次下载", fmt_count(h.downloads));
    if !h.versions.is_empty() {
        s.push_str(&format!(" · 支持 {} 个游戏版本", h.versions.len()));
    }
    if !h.updated.is_empty() {
        s.push_str(&format!(" · 更新于 {}", h.updated));
    }
    s
}

/// 分类标签中文化，最多取 3 个；全是没收录的英文分类时返回空
pub(crate) fn res_tags(h: &modrinth::Hit) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in &h.categories {
        // 先按 Modrinth 分类词表翻，翻不到再按 CurseForge 的那套 slug 兜
        let zh = localize::cf_cat_zh(c);
        if zh.is_empty() {
            continue;
        }
        if !out.contains(&zh) {
            out.push(zh);
        }
        if out.len() >= 3 {
            break;
        }
    }
    out.join(" · ")
}

pub(crate) fn res_icon_image(icon: &ResIconPixels) -> Option<slint::Image> {
    let len = (icon.width as usize).checked_mul(icon.height as usize)?.checked_mul(4)?;
    if icon.width == 0 || icon.height == 0 || icon.rgba.len() != len {
        return None;
    }
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(icon.width, icon.height);
    buffer.make_mut_bytes().copy_from_slice(&icon.rgba);
    Some(slint::Image::from_rgba8(buffer))
}

/// 从全局 store 生成 UI 模型（图像解码在图标后台任务中完成）
pub(crate) fn res_items() -> Vec<ResItem> {
    let rows: Vec<ResRow> = {
        let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
        store
            .iter()
            .map(|e| {
                let zh = localize::zh_of(&e.hit.slug);
                ResRow {
                    id: e.hit.project_id.clone(),
                    // 有中文名就分层：中文名当标题，英文名降一级放在后面
                    title: zh.unwrap_or(&e.hit.title).to_string(),
                    sub: if zh.is_some() { e.hit.title.clone() } else { String::new() },
                    tags: res_tags(&e.hit),
                    author: format!("作者 {}", e.hit.author),
                    desc: short_text(&e.hit.description, 78),
                    meta: res_meta(&e.hit),
                    state: e.state.clone(),
                    icon_pixels: e.icon_pixels.clone(),
                }
            })
            .collect()
    };
    rows.into_iter()
        .map(|r| {
            let img = r.icon_pixels.as_ref().and_then(res_icon_image);
            ResItem {
                id: SharedString::from(r.id),
                title: SharedString::from(r.title),
                sub: SharedString::from(r.sub),
                tags: SharedString::from(r.tags),
                author: SharedString::from(r.author),
                desc: SharedString::from(r.desc),
                meta: SharedString::from(r.meta),
                state: SharedString::from(r.state),
                has_icon: img.is_some(),
                icon: img.unwrap_or_default(),
            }
        })
        .collect()
}

/// 详情页的版本模型
pub(crate) fn res_ver_items() -> Vec<ResVerItem> {
    let store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
    store
        .iter()
        .map(|v| {
            let mut meta = v.date.clone();
            if !v.loader.is_empty() {
                meta.push_str(" · ");
                meta.push_str(&v.loader);
            }
            if !v.game.is_empty() {
                meta.push_str(" · MC ");
                meta.push_str(&v.game);
            }
            ResVerItem {
                num: SharedString::from(v.number.as_str()),
                kind: match v.kind.as_str() {
                    "release" => 0,
                    "beta" => 1,
                    _ => 2,
                },
                meta: SharedString::from(meta),
                file: SharedString::from(format!("{} · {:.1} MB", v.filename, v.size as f64 / 1_048_576.0)),
                state: SharedString::from(v.state.as_str()),
                installed: v.installed,
            }
        })
        .collect()
}

/// 详情页的前置模组卡片模型（展示方式与资源列表页一致）
pub(crate) fn res_dep_items() -> Vec<ResDepItem> {
    let deps: Vec<ResDep> = {
        let store = res_deps().lock().unwrap_or_else(|e| e.into_inner());
        store.to_vec()
    };
    deps.into_iter()
        .map(|d| {
            let (has_icon, img) = match d.icon {
                Some(p) => match slint::Image::load_from_path(&p) {
                    Ok(i) if i.size().width > 0 => (true, i),
                    _ => (false, slint::Image::default()),
                },
                None => (false, slint::Image::default()),
            };
            ResDepItem {
                id: SharedString::from(d.id),
                src: d.src,
                title: SharedString::from(d.title),
                sub: SharedString::from(d.sub),
                desc: SharedString::from(d.desc),
                meta: SharedString::from(d.meta),
                has_icon,
                icon: img,
            }
        })
        .collect()
}

/// 目标目录里已有的文件名（小写、去掉 .disabled）。用来判断某个版本是否已经装过
pub(crate) fn installed_names(cat: i32, version: &str, isolation: bool) -> Vec<String> {
    let dir = modrinth::dest_dir(cat, version, isolation);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for item in rd.flatten() {
        if !item.path().is_file() {
            continue;
        }
        let Some(name) = item.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        // 禁用状态只是把后缀改成 .disabled，文件本身还算装着的
        let stem = lower.strip_suffix(".disabled").unwrap_or(&lower);
        out.push(stem.to_string());
    }
    out
}

/// 按文件名把「已安装」刷到每个版本行上：文件名和远端一致，所以能精确对上版本。
/// 整合包常见做法是给文件名加「[中文名] 」前缀，所以按后缀匹配。
pub(crate) fn refresh_installed(cat: i32, version: &str, isolation: bool) {
    let names = installed_names(cat, version, isolation);
    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
    for v in store.iter_mut() {
        let lower = v.filename.to_ascii_lowercase();
        v.installed = !lower.is_empty() && names.iter().any(|n| *n == lower || n.ends_with(&lower));
        // 已安装的行不用再显示「已下载」，否则两个标签重复
        if v.installed {
            v.state.clear();
        }
    }
}

/// 卸载已安装的版本行：删掉目标目录里的文件（含 .disabled 状态），返回删掉的文件名
pub(crate) fn remove_installed(cat: i32, version: &str, isolation: bool) -> Result<Vec<String>, String> {
    let dir = modrinth::dest_dir(cat, version, isolation);
    let files: Vec<String> = {
        let store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
        store
            .iter()
            .filter(|v| v.installed)
            .map(|v| v.filename.to_ascii_lowercase())
            .collect()
    };
    if files.is_empty() {
        return Ok(Vec::new());
    }
    // 先列出磁盘上的真实文件名（可能带「[中文名] 」前缀），再按后缀认领
    let mut on_disk: Vec<(String, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for item in rd.flatten() {
            if !item.path().is_file() {
                continue;
            }
            let Some(name) = item.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let stem = lower.strip_suffix(".disabled").unwrap_or(&lower).to_string();
            on_disk.push((stem, name));
        }
    }
    let mut hits: Vec<String> = Vec::new();
    for (stem, name) in &on_disk {
        // 远端文件名落到本地前已经截过路径，这里再兜一次
        if files
            .iter()
            .any(|f| !f.is_empty() && !f.contains('/') && !f.contains('\\') && (stem == f || stem.ends_with(f)))
        {
            hits.push(name.clone());
        }
    }
    let mut removed: Vec<String> = Vec::new();
    for name in hits {
        let p = dir.join(&name);
        std::fs::remove_file(&p).map_err(|e| format!("删除 {name} 失败：{e}"))?;
        removed.push(name);
    }
    Ok(removed)
}

pub(crate) fn set_res_state_of(id: &str, state: &str) {
    let mut store = res_store().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = store.iter_mut().find(|e| e.hit.project_id == id) {
        e.state = state.to_string();
    }
}

pub(crate) fn res_title_of(id: &str) -> String {
    let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
    store
        .iter()
        .find(|e| e.hit.project_id == id)
        .map(|e| e.hit.title.clone())
        .unwrap_or_default()
}

/// 把一个具体文件下到 cat 对应的目录；`ver_idx` 有值时顺手更新详情页那一行的状态
/// 一次资源文件下载要带的信息。参数太多，打包成结构体，调用处也更清楚。
pub(crate) struct ResFileJob {
    pub cat: i32,
    pub version_name: String,
    pub isolation: bool,
    pub filename: String,
    pub url: String,
    pub sha1: String,
    pub sha512: Option<String>,
    pub size: u64,
    pub ver_idx: Option<usize>,
    pub project_id: Option<String>,
}

pub(crate) fn spawn_res_file_download(ui: &AppWindow, job: ResFileJob) {
    let ResFileJob { cat, version_name, isolation, filename, url, sha1, sha512, size, ver_idx, project_id } = job;
    if ui.get_res_dl_busy() {
        if let Some(id) = &project_id {
            set_res_state_of(id, "");
            ui.set_res_items(ModelRc::new(VecModel::from(res_items())));
        }
        if let Some(i) = ver_idx {
            if let Some(v) = res_vers().lock().unwrap_or_else(|e| e.into_inner()).get_mut(i) {
                v.state.clear();
            }
            ui.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
        }
        ui.set_toast_text(SharedString::from("已有资源下载正在进行"));
        ui.set_show_toast(true);
        return;
    }
    let dir = modrinth::dest_dir(cat, &version_name, isolation);
    let dir_name = modrinth::dir_label(cat);
    let weak = ui.as_weak();
    ui.set_res_dl_stage(SharedString::from(format!("下载 {filename}")));
    ui.set_res_dl_prog(0.0);
    ui.set_res_dl_speed(SharedString::from(""));
    ui.set_res_dl_busy(true);
    // 进度对象先在这里建好放进槽位，详情页那条「取消」才拿得到它
    let prog = net::Progress::new(&filename);
    *res_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(prog.clone());
    let prog2 = prog.clone();
    std::thread::spawn(move || {
        let emitter = make_res_dl_emitter(weak.clone());
        let res = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Err(e) => Err(format!("创建运行时失败：{e}")),
            Ok(rt) => rt.block_on(async {
            if let Some(parent) = dir.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("创建目录失败：{e}"))?;
            let dest = dir.join(&filename);
            let mirror = net::Mirror::new("official", "");
            let sha = if sha1.trim().is_empty() { None } else { Some(sha1.clone()) };
            let mut task = net::DlTask::new(&mirror, &url, dest, sha, size);
            task.sha512 = sha512;
            let _report = prog2.keep_reporting(Some(emitter.clone()), "install-progress");
            let threads = settings::Settings::load().download_threads as usize;
            net::download_all(Some(emitter.clone()), vec![task], &prog2, threads).await
            }),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            // 收尾清槽位，否则下次点取消会命中上一轮的残影
            if let Ok(mut s) = res_slot().lock() {
                *s = None;
            }
            u.set_res_dl_busy(false);
            let ok = res.is_ok();
            let cancelled = matches!(&res, Err(e) if e.contains("取消"));
            if let Some(id) = project_id {
                set_res_state_of(&id, if ok { "已下载" } else if cancelled { "" } else { "失败" });
                u.set_res_items(ModelRc::new(VecModel::from(res_items())));
            }
            if let Some(i) = ver_idx {
                {
                    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(v) = store.get_mut(i) {
                        v.state = if ok {
                            "已下载".into()
                        } else if cancelled {
                            String::new()
                        } else {
                            "失败".into()
                        };
                    }
                }
                // 装完了就重新扫一遍目录，让那一行立刻变成「已安装」
                if ok {
                    refresh_installed(cat, &version_name, isolation);
                }
                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
            }
            match res {
                Ok(()) => {
                    u.set_toast_text(SharedString::from(format!("已下载到 {dir_name}\\{filename}")));
                    u.set_show_toast(true);
                }
                Err(e) if e.contains("取消") => {
                    u.set_toast_text(SharedString::from("已取消下载"));
                    u.set_show_toast(true);
                }
                Err(e) => show_error_brief(&u, format!("下载失败：{e}")),
            }
        });
    });
}

