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
        mod_file: Some(mc::dependencies::ModFile::cf(&f)),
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
        spec: mc::resource_file::Spec { name, ..mc::resource_file::Spec::cf(&f) },
        url: f.download_url.clone().unwrap_or_default(),
        file_id: f.id.to_string(),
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
                let zh = localize::zh_for(&e.hit.slug, &e.hit.title);
                let desc = localize::cached_desc(e.src, &e.hit.project_id)
                    .unwrap_or_else(|| e.hit.description.clone());
                ResRow {
                    id: e.hit.project_id.clone(),
                    // 有中文名就分层：中文名当标题，英文名降一级放在后面
                    title: zh.unwrap_or(&e.hit.title).to_string(),
                    sub: if zh.is_some() { e.hit.title.clone() } else { String::new() },
                    tags: res_tags(&e.hit),
                    author: format!("作者 {}", e.hit.author),
                    desc: short_text(&desc, 78),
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
                file: SharedString::from(format!("{} · {:.1} MB", v.spec.name, v.spec.size as f64 / 1_048_576.0)),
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

/// 后缀只用于展示候选。同名版本用摘要区分，实际替换还会重新验明原件。
pub(crate) fn refresh_installed(cat: i32, version: &str, isolation: bool) {
    let dir = modrinth::dest_dir(cat, version, isolation);
    let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
    let names: Vec<_> = store.iter().map(|v| v.spec.name.to_ascii_lowercase()).collect();
    let paths = mc::resource_file::candidates(&dir, &names).unwrap_or_default();
    for v in store.iter_mut() {
        let duplicate = names.iter().filter(|n| n.eq_ignore_ascii_case(&v.spec.name)).nth(1).is_some();
        v.installed = paths.iter().any(|p| v.spec.candidate(p) && (!duplicate || v.spec.matches(p)));
        if v.installed {
            v.state.clear();
        }
    }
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
