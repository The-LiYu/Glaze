//! 资源下载页 - detail

use crate::prelude::*;
use futures_util::StreamExt;

/// 这次失败值不值得再试一次：只有传输层失败和 5xx 是瞬时的。
/// 429 不在这里——几百毫秒后再打一样会被拒，留给用户手动点「重试」。
fn retryable(e: &str) -> bool {
    e.starts_with("连不上") || e.contains("HTTP 5")
}

/// 跑一次请求，遇到瞬时失败自动再试，最多三次（退避 400ms / 900ms）
macro_rules! fetch_retry {
    ($call:expr) => {{
        let mut last = String::new();
        let mut done: Option<_> = None;
        for attempt in 0..3u64 {
            match ($call).await {
                Ok(v) => {
                    done = Some(v);
                    break;
                }
                Err(e) => {
                    last = e;
                    if attempt == 2 || !retryable(&last) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(400 + 500 * attempt)).await;
                }
            }
        }
        match done {
            Some(v) => Ok(v),
            None => Err(last),
        }
    }};
}

/// Modrinth 的前置：取最新正式版（没有正式版就用最新一条）声明的 required 依赖
async fn mr_deps(ua: &str, list: &[modrinth::Version]) -> Vec<ResDep> {
    let Some(v) = list
        .iter()
        .find(|v| v.version_type == "release")
        .or_else(|| list.first())
    else {
        return Vec::new();
    };
    let mut ids: Vec<String> = Vec::new();
    for d in &v.dependencies {
        if d.dependency_type != "required" {
            continue;
        }
        let Some(pid) = d.project_id.as_ref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        if !ids.contains(pid) {
            ids.push(pid.clone());
        }
    }
    if ids.is_empty() {
        return Vec::new();
    }
    let projects = modrinth::projects_by_ids(ua, &ids).await.unwrap_or_default();
    let mut out: Vec<ResDep> = Vec::new();
    for pid in ids {
        let p = projects.iter().find(|p| p.id == pid);
        let (title, sub, desc, meta, icon) = match p {
            Some(p) => {
                let zh = localize::zh_for(&p.slug, &p.title);
                let desc = localize::cached_desc(0, &p.id)
                    .unwrap_or_else(|| p.description.clone());
                let icon = match &p.icon_url {
                    Some(u) if !u.is_empty() => modrinth::fetch_icon(u, &p.id).await,
                    _ => None,
                };
                (
                    zh.unwrap_or(&p.title).to_string(),
                    if zh.is_some() { p.title.clone() } else { String::new() },
                    short_text(&desc, 78),
                    format!("{} 次下载 · 来源 Modrinth", fmt_count(p.downloads)),
                    icon,
                )
            },
            // 项目信息没取到也把 id 显示出来，至少能点进去
            None => (pid.clone(), String::new(), String::new(), "来源 Modrinth".to_string(), None),
        };
        out.push(ResDep { id: pid, src: 0, title, sub, desc, meta, icon });
    }
    out
}

/// CurseForge 的前置：relationType == 3 是必需前置，其余（可选/不兼容/内置）不列
async fn cf_deps(list: &[curseforge::CfFile]) -> Vec<ResDep> {
    let Some(f) = list.first() else {
        return Vec::new();
    };
    let mut ids: Vec<u64> = Vec::new();
    for d in &f.dependencies {
        if d.relation_type != 3 || d.mod_id == 0 {
            continue;
        }
        if !ids.contains(&d.mod_id) {
            ids.push(d.mod_id);
        }
    }
    let mut out: Vec<ResDep> = Vec::new();
    for chunk in ids.chunks(4) {
        let mut pending = futures_util::stream::iter(chunk.iter().copied().map(|id| async move {
            let key = id.to_string();
            let dep = match curseforge::project(&key).await {
                Ok(m) => {
                    let zh = localize::zh_for(&m.slug, &m.name);
                    let desc = localize::cached_desc(1, &key)
                        .unwrap_or_else(|| m.summary.clone());
                    let icon = match &m.logo {
                        Some(l) => {
                            let u = if l.thumbnail_url.is_empty() { &l.url } else { &l.thumbnail_url };
                            if u.is_empty() { None } else { curseforge::icon(u, &key).await }
                        }
                        None => None,
                    };
                    ResDep {
                        id: key,
                        src: 1,
                        title: zh.unwrap_or(&m.name).to_string(),
                        sub: if zh.is_some() { m.name.clone() } else { String::new() },
                        desc: short_text(&desc, 78),
                        meta: format!("{} 次下载 · 来源 CurseForge", fmt_count(m.download_count)),
                        icon,
                    }
                }
                Err(_) => ResDep {
                    id: key,
                    src: 1,
                    title: id.to_string(),
                    sub: String::new(),
                    desc: String::new(),
                    meta: "来源 CurseForge".to_string(),
                    icon: None,
                },
            };
            (id, dep)
        }))
        .buffer_unordered(4);
        let mut batch = Vec::new();
        while let Some(item) = pending.next().await {
            batch.push(item);
        }
        batch.sort_by_key(|(id, _)| chunk.iter().position(|original| original == id).unwrap_or(usize::MAX));
        out.extend(batch.into_iter().map(|(_, dep)| dep));
    }
    out
}

/// 打开某个项目的详情页。`src`：0 Modrinth / 1 CurseForge。
/// `push` 为真时把当前详情页记进跳转栈（点前置模组进来用）
fn open_detail(u: &AppWindow, st: &Rc<RefCell<AppState>>, id: String, src: i32, push: bool) {
    if id.is_empty() {
        return;
    }
    // 返回栈：进前置模组那一步先记住来路
    if push {
        let cur = {
            let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        if let Some(cur) = cur {
            let (cur_id, cur_src) = match &cur {
                ResDetail::Mr(p) => (p.id.clone(), 0),
                ResDetail::Cf { m, .. } => (m.id.to_string(), 1),
            };
            if !cur_id.is_empty() && cur_id != id {
                let mut hist = res_hist().lock().unwrap_or_else(|e| e.into_inner());
                hist.push((cur_id, cur_src));
            }
        }
    }

    let cfg = settings::Settings::load();
    let iso = cfg.version_isolation;
    let (cat, mc, loader, version) = {
        let s = st.borrow();
        (
            s.res_cat,
            res_mc_of(&s, s.res_all_mc),
            res_loader_of(&s),
            res_version_of(&s),
        )
    };
    let session = super::download::open(u, src, &id, cat, &version, iso);
    // 先用列表里已有的信息把详情页铺上，别让页面空着
    let (title, sub, icon) = {
        let store = res_store().lock().unwrap_or_else(|e| e.into_inner());
        match store.iter().find(|e| e.hit.project_id == id) {
            Some(e) => {
                let zh = localize::zh_for(&e.hit.slug, &e.hit.title);
                (
                    zh.unwrap_or(&e.hit.title).to_string(),
                    if zh.is_some() { e.hit.title.clone() } else { String::new() },
                    e.icon.clone(),
                )
            }
            None => (String::new(), String::new(), None),
        }
    };
    let (has_icon, img) = match icon {
        Some(p) => match slint::Image::load_from_path(&p) {
            Ok(i) if i.size().width > 0 => (true, i),
            _ => (false, slint::Image::default()),
        },
        None => (false, slint::Image::default()),
    };
    u.set_res_d_tip(SharedString::from(if version.is_empty() {
        "下面列出全部文件".to_string()
    } else {
        format!("只显示 {version}（MC {mc}{}）可用的版本", if loader.is_empty() { "".to_string() } else { format!(" · {loader}") })
    }));
    u.set_res_d_title(SharedString::from(title));
    u.set_res_d_sub(SharedString::from(sub));
    u.set_res_d_tags(SharedString::from(""));
    u.set_res_d_desc(SharedString::from(""));
    u.set_res_d_meta(SharedString::from(""));
    u.set_res_d_icon(img);
    u.set_res_d_has_icon(has_icon);
    u.set_res_d_state(SharedString::from("正在读取项目信息…"));
    u.set_res_d_can_retry(false);
    u.set_res_d_vers(ModelRc::new(VecModel::from(Vec::<ResVerItem>::new())));
    u.set_res_d_deps(ModelRc::new(VecModel::from(Vec::<ResDepItem>::new())));
    u.set_res_detail(SharedString::from(id.as_str()));
    {
        let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
        *cur = if src == 1 {
            Some(ResDetail::Cf { m: curseforge::Mod { id: id.parse().unwrap_or(0), ..Default::default() }, cat })
        } else {
            Some(ResDetail::Mr(modrinth::Project { id: id.clone(), ..Default::default() }))
        };
    }
    {
        let mut vers = res_vers().lock().unwrap_or_else(|e| e.into_inner());
        vers.clear();
    }
    {
        let mut deps = res_deps().lock().unwrap_or_else(|e| e.into_inner());
        deps.clear();
    }

    // CurseForge 分支：项目详情 + 文件列表（只留当前版本/加载器能用的）
    if src == 1 {
        let weak = u.as_weak();
        let ver_name = version.clone();
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            let out = rt.block_on(async {
                let id_slice = [id.clone()];
                let (project, files, _) = tokio::join!(
                    async { fetch_retry!(curseforge::project(&id)) },
                    async { fetch_retry!(curseforge::files(&id, &mc, &loader, cat)) },
                    localize::fetch_desc_batch(1, &id_slice),
                );
                let deps = match &files {
                    Ok(list) => cf_deps(list).await,
                    Err(_) => Vec::new(),
                };
                // 从别处（比如前置卡片）跳过来的项目，列表里没有它的图标，这里自己补一张
                let icon = match &project {
                    Ok(m) => match &m.logo {
                        Some(l) => {
                            let s = if l.thumbnail_url.is_empty() { &l.url } else { &l.thumbnail_url };
                            if s.is_empty() { None } else { curseforge::icon(s, &id).await }
                        }
                        None => None,
                    },
                    Err(_) => None,
                };
                (project, files, deps, icon)
            });
            let _ = slint::invoke_from_event_loop(move || {
                let Some(u) = weak.upgrade() else { return };
                if !session.current(&u) {
                    return;
                }
                let (project_ok, vers_ok) = (out.0.is_ok(), out.1.is_ok());
                match out.0 {
                    Ok(m) => {
                        let zh = localize::zh_for(&m.slug, &m.name);
                        let desc = localize::cached_desc(1, &m.id.to_string())
                            .unwrap_or_else(|| m.summary.clone());
                        let tags = m
                            .categories
                            .iter()
                            .filter_map(|c| {
                                let z = localize::cf_cat_zh(&c.slug);
                                if z.is_empty() { None } else { Some(z) }
                            })
                            .take(4)
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let mut meta = format!("{} 次下载", fmt_count(m.download_count));
                        let upd = m.date_modified.get(0..10).unwrap_or("");
                        if !upd.is_empty() {
                            meta.push_str(&format!(" · 更新于 {upd}"));
                        }
                        meta.push_str(" · 来源 CurseForge");
                        u.set_res_d_title(SharedString::from(zh.unwrap_or(&m.name)));
                        u.set_res_d_sub(SharedString::from(if zh.is_some() { m.name.clone() } else { String::new() }));
                        u.set_res_d_tags(SharedString::from(tags));
                        u.set_res_d_desc(SharedString::from(short_text(&desc, 220)));
                        u.set_res_d_meta(SharedString::from(meta));
                        {
                            let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                            *cur = Some(ResDetail::Cf { m, cat });
                        }
                    }
                    Err(e) => {
                        u.set_res_d_state(SharedString::from(format!("项目信息读取失败：{e}")));
                    }
                }
                if let Some(p) = out.3 {
                    if let Ok(i) = slint::Image::load_from_path(&p) {
                        if i.size().width > 0 {
                            u.set_res_d_icon(i);
                            u.set_res_d_has_icon(true);
                        }
                    }
                }
                match out.1 {
                    Ok(list) => {
                        let rows: Vec<ResVer> = list.into_iter()
                            .filter(|f| f.mod_id.to_string() == u.get_res_detail().as_str())
                            .filter_map(cf_ver_row).collect();
                        // 项目信息没拿到时别用版本数把错误盖掉
                        if project_ok {
                            u.set_res_d_state(SharedString::from(if rows.is_empty() {
                                "这个项目没有适配当前版本/加载器的文件".to_string()
                            } else {
                                format!("共 {} 个可用版本", rows.len())
                            }));
                        }
                        {
                            let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                            *store = rows;
                        }
                        // 按当前实例的目录标记哪些版本已经装过
                        refresh_installed(cat, &ver_name, iso);
                        u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                    }
                    Err(e) => {
                        u.set_res_d_state(SharedString::from(format!("版本列表读取失败：{e}")));
                    }
                }
                u.set_res_d_can_retry(!project_ok || !vers_ok);
                {
                    let mut store = res_deps().lock().unwrap_or_else(|e| e.into_inner());
                    *store = out.2;
                }
                u.set_res_d_deps(ModelRc::new(VecModel::from(res_dep_items())));
            });
        });
        return;
    }

    let ua = modrinth_ua(&cfg);
    let weak = u.as_weak();
    let ver_name = version.clone();
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        let out = rt.block_on(async {
            let id_slice = [id.clone()];
            let (project, versions, _) = tokio::join!(
                async { fetch_retry!(modrinth::project(&ua, &id)) },
                async { fetch_retry!(modrinth::version_list(&ua, &id, &mc, &loader, cat)) },
                localize::fetch_desc_batch(0, &id_slice),
            );
            let deps = match &versions {
                Ok(list) => mr_deps(&ua, list).await,
                Err(_) => Vec::new(),
            };
            // 从别处（比如前置卡片）跳过来的项目，列表里没有它的图标，这里自己补一张
            let icon = match &project {
                Ok(p) => match &p.icon_url {
                    Some(s) if !s.is_empty() => modrinth::fetch_icon(s, &p.id).await,
                    _ => None,
                },
                Err(_) => None,
            };
            (project, versions, deps, icon)
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            if !session.current(&u) {
                // 用户已经点去别的项目了
                return;
            }
            let (project_ok, vers_ok) = (out.0.is_ok(), out.1.is_ok());
            match out.0 {
                Ok(p) => {
                    let zh = localize::zh_for(&p.slug, &p.title);
                    let desc = localize::cached_desc(0, &p.id)
                        .unwrap_or_else(|| p.description.clone());
                    let tags = p
                        .categories
                        .iter()
                        .filter_map(|c| {
                            let z = localize::cat_zh(c);
                            if z.is_empty() { None } else { Some(z) }
                        })
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let mut meta = format!("{} 次下载", fmt_count(p.downloads));
                    if p.followers > 0 {
                        meta.push_str(&format!(" · {} 人关注", fmt_count(p.followers)));
                    }
                    if !p.updated.is_empty() {
                        meta.push_str(&format!(" · 更新于 {}", p.updated.get(0..10).unwrap_or(&p.updated)));
                    }
                    meta.push_str(" · 来源 Modrinth");
                    u.set_res_d_title(SharedString::from(zh.unwrap_or(&p.title)));
                    u.set_res_d_sub(SharedString::from(if zh.is_some() { p.title.clone() } else { String::new() }));
                    u.set_res_d_tags(SharedString::from(tags));
                    u.set_res_d_desc(SharedString::from(short_text(&desc, 220)));
                    u.set_res_d_meta(SharedString::from(meta));
                    {
                        let mut cur = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                        *cur = Some(ResDetail::Mr(p));
                    }
                }
                Err(e) => {
                    u.set_res_d_state(SharedString::from(format!("项目信息读取失败：{e}")));
                }
            }
            if let Some(p) = out.3 {
                if let Ok(i) = slint::Image::load_from_path(&p) {
                    if i.size().width > 0 {
                        u.set_res_d_icon(i);
                        u.set_res_d_has_icon(true);
                    }
                }
            }
            match out.1 {
                Ok(list) => {
                    let mut rows: Vec<ResVer> = Vec::new();
                    for v in list {
                        if v.project_id != u.get_res_detail().as_str() { continue; }
                        let Some(f) = modrinth::file_of(&v) else { continue };
                        let name = f
                            .filename
                            .rsplit(['/', '\\'])
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        rows.push(ResVer {
                            mod_file: (cat == 0).then(|| mc::dependencies::ModFile::mr(&v, &f)),
                            number: if v.version_number.is_empty() { v.name.clone() } else { v.version_number.clone() },
                            kind: v.version_type.clone(),
                            date: v.date_published.get(0..10).unwrap_or(&v.date_published).to_string(),
                            loader: v.loaders.join("/"),
                            game: v.game_versions.first().cloned().unwrap_or_default(),
                            spec: mc::resource_file::Spec { name, ..mc::resource_file::Spec::mr(&f) },
                            url: f.url,
                            file_id: v.id.clone(),
                            state: String::new(),
                            installed: false,
                        });
                    }
                    // 项目信息没拿到时别用版本数把错误盖掉
                    if project_ok {
                        u.set_res_d_state(SharedString::from(if rows.is_empty() {
                            "这个项目没有适配当前版本/加载器的文件".to_string()
                        } else {
                            format!("共 {} 个可用版本", rows.len())
                        }));
                    }
                    {
                        let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
                        *store = rows;
                    }
                    // 按当前实例的目录标记哪些版本已经装过
                    refresh_installed(cat, &ver_name, iso);
                    u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                }
                Err(e) => {
                    u.set_res_d_state(SharedString::from(format!("版本列表读取失败：{e}")));
                }
            }
            u.set_res_d_can_retry(!project_ok || !vers_ok);
            {
                let mut store = res_deps().lock().unwrap_or_else(|e| e.into_inner());
                *store = out.2;
            }
            u.set_res_d_deps(ModelRc::new(VecModel::from(res_dep_items())));
        });
    });
}

/// 从 Mod 管理页点「Mod 详情」跳过来：按已安装的 jar 反查 Modrinth 项目，再打开详情页。
/// 反查顺序：jar 的 sha1 → 模组 id（当 slug 用）→ 按名字搜索。
/// 打开后详情页的「返回」回 Mod 管理页（`res_from_mods`），不是资源列表。
pub(crate) fn open_mod(u: &AppWindow, entry: &mc::mods::ModEntry) {
    let cfg = settings::Settings::load();
    let ua = modrinth_ua(&cfg);
    let name = entry.name.clone();
    let id = entry.id.clone();
    let path = entry.path.clone();
    u.set_toast_text(SharedString::from(format!("正在 Modrinth 查找「{name}」…")));
    u.set_show_toast(true);
    let weak = u.as_weak();
    std::thread::spawn(move || {
        // 哈希读盘可能慢，先算再进异步
        let sha1 = net::sha1_of(&path);
        let found = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .and_then(|rt| {
                rt.block_on(async {
                    if let Some(h) = sha1.as_deref().filter(|h| !h.is_empty()) {
                        if let Some(pid) = modrinth::project_of_file(&ua, h).await {
                            return Some(pid);
                        }
                    }
                    if !id.trim().is_empty() {
                        if let Ok(p) = modrinth::project(&ua, &id).await {
                            if !p.id.is_empty() {
                                return Some(p.id);
                            }
                        }
                    }
                    let q = modrinth::Query { cat: 0, text: name.clone(), ..Default::default() };
                    match modrinth::search(&ua, &q, 5).await {
                        Ok(hits) => hits
                            .iter()
                            .find(|h| h.title.eq_ignore_ascii_case(&name))
                            .or_else(|| hits.first())
                            .map(|h| h.project_id.clone()),
                        Err(_) => None,
                    }
                })
            });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            u.set_show_toast(false);
            let Some(pid) = found.filter(|s| !s.is_empty()) else {
                u.set_toast_text(SharedString::from(format!("Modrinth 上没找到「{name}」")));
                u.set_show_toast(true);
                return;
            };
            // 目标是 Modrinth 的模组分类：列表页也跟着切，返回时不会停在上一个源。
            // AppState 不是 Send，这里只改 UI 属性，再走已有的 res-search / res-open 回调，
            // 由它们把状态同步进 AppState 并打开详情页。
            u.set_res_src(0);
            u.set_res_cat(0);
            u.set_page(2);
            u.invoke_res_search();
            u.invoke_res_open(SharedString::from(pid));
            // res-open 里会把来路复位成「列表」，这里再改回「Mod 管理」：返回时回 Mod 管理页
            res_from_mods().store(true, Ordering::Relaxed);
            u.set_res_back_label(SharedString::from("← 返回 Mod 管理"));
        });
    });
}

/// 关掉详情页：清掉当前项目、版本行、前置列表，返回按钮文案复位
fn close_detail(u: &AppWindow) {
    super::download::close(u);
    u.set_res_detail(SharedString::from(""));
    u.set_res_back_label(SharedString::from("← 返回资源列表"));
    u.set_res_d_deps(ModelRc::new(VecModel::from(Vec::<ResDepItem>::new())));
    {
        let mut store = res_vers().lock().unwrap_or_else(|e| e.into_inner());
        store.clear();
    }
    {
        let mut deps = res_deps().lock().unwrap_or_else(|e| e.into_inner());
        deps.clear();
    }
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 点卡片 → 进详情页（顶部信息 + 三个外链 + 当前版本可用的全部版本）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_open(move |id| {
            let Some(u) = u.upgrade() else { return };
            // 从列表进详情，回去时就是列表，把之前残留的跳转栈清掉
            {
                let mut hist = res_hist().lock().unwrap_or_else(|e| e.into_inner());
                hist.clear();
            }
            // 从这里的详情页返回的是资源列表（可能是从 Mod 管理页跳过来的，复位）
            res_from_mods().store(false, Ordering::Relaxed);
            u.set_res_back_label(SharedString::from("← 返回资源列表"));
            open_detail(&u, &st, id.to_string(), u.get_res_src(), false);
        });
    }
    // 详情页里点前置模组卡片 → 跳它的详情页（数据源跟着卡片走，不动列表页的切换状态）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_dep_open(move |id, src| {
            let Some(u) = u.upgrade() else { return };
            open_detail(&u, &st, id.to_string(), src.clamp(0, 1), true);
        });
    }
    // 详情页：返回列表（有跳转栈就先回上一层详情页；从 Mod 管理页进来的回 Mod 管理）
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_back(move || {
            let Some(u) = u.upgrade() else { return };
            let prev = {
                let mut hist = res_hist().lock().unwrap_or_else(|e| e.into_inner());
                hist.pop()
            };
            if let Some((id, src)) = prev {
                open_detail(&u, &st, id, src.clamp(0, 1), false);
                return;
            }
            // 是从 Mod 管理页点「Mod 详情」过来的：回 Mod 管理，别丢到资源列表首页
            let back_to_mods = res_from_mods().swap(false, Ordering::Relaxed);
            close_detail(&u);
            if back_to_mods {
                // 直接切页，不走 nav：Mod 列表的搜索、筛选和滚动位置都还留在原处
                u.set_page(6);
            }
        });
    }
    // 详情页：外链（0 Modrinth / 1 MC 百科 / 2 CurseForge）
    {
        let u = ui.as_weak();
        ui.on_res_link(move |kind| {
        let Some(u) = u.upgrade() else { return };
        let cur = {
            let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let Some(cur) = cur else { return };
        match kind {
            1 => {
                // MC 百科：先按名字反查 class 编号，查到就跳项目主页，查不到退回搜索页
                let (slug, title) = match &cur {
                    ResDetail::Mr(p) => (p.slug.clone(), p.title.clone()),
                    ResDetail::Cf { m, .. } => (m.slug.clone(), m.name.clone()),
                };
                let zh = localize::zh_for(&slug, &title).unwrap_or("").to_string();
                let en = if title.is_empty() { slug } else { title };
                let key = if zh.is_empty() { en.clone() } else { zh.clone() };
                let ua = modrinth_ua(&settings::Settings::load());
                u.set_toast_text(SharedString::from(format!("正在 MC 百科查找「{key}」…")));
                u.set_show_toast(true);
                let weak = u.as_weak();
                let no_open = std::env::var("GLAZE_NO_OPEN").is_ok();
                std::thread::spawn(move || {
                    let mut id = None;
                    let mut err = String::new();
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        match rt.block_on(mcmod::find(&ua, &key, &en, &zh)) {
                            Ok(v) => id = v,
                            Err(e) => err = e,
                        }
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        match id {
                            Some(i) => {
                                let url = mcmod::page_url(i);
                                if no_open {
                                    u.set_res_d_state(SharedString::from(format!("(测试) {url}")));
                                } else {
                                    open_url(&url);
                                }
                                u.set_show_toast(false);
                            }
                            None => {
                                let url = mcmod::search_url(&key);
                                if no_open {
                                    u.set_res_d_state(SharedString::from(format!("(测试·未命中) {url}")));
                                } else {
                                    open_url(&url);
                                }
                                u.set_toast_text(SharedString::from(if err.is_empty() {
                                    "MC 百科里没找到这个项目，已打开搜索页".to_string()
                                } else {
                                    format!("MC 百科查找失败：{err}")
                                }));
                                u.set_show_toast(true);
                            }
                        }
                    });
                });
            }
            2 => {
                match &cur {
                    // 详情页开着 CurseForge 的项目：直接跳 CF 项目主页
                    ResDetail::Cf { m, cat } => open_url(&curseforge::mod_url(*cat, &m.slug, m.id)),
                    // Modrinth 的项目在 CF 上可能没有同款，退回站内搜索
                    ResDetail::Mr(p) => {
                        open_url(&curseforge::search_url(if p.title.is_empty() { &p.slug } else { &p.title }))
                    }
                }
            }
            _ => match &cur {
                ResDetail::Mr(p) => open_url(&modrinth_url(p)),
                // CF 的项目按名字去 Modrinth 搜
                ResDetail::Cf { m, .. } => open_url(&format!(
                    "https://modrinth.com/mods?q={}",
                    url_escape(if m.name.is_empty() { &m.slug } else { &m.name })
                )),
            },
        }
        });
    }
    // 详情页：复制名称
    {
        let u = ui.as_weak();
        ui.on_res_copy(move || {
            let Some(u) = u.upgrade() else { return };
            let cur = {
                let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                g.clone()
            };
            let Some(cur) = cur else { return };
            let title = match &cur {
                ResDetail::Mr(p) => p.title.clone(),
                ResDetail::Cf { m, .. } => m.name.clone(),
            };
            copy_text(&title);
            u.set_toast_text(SharedString::from(format!("已复制 {title}")));
            u.set_show_toast(true);
        });
    }
    // 详情页：读取失败后点「重试」，按当前项目整页重拉一次
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_res_retry(move || {
            let Some(u) = u.upgrade() else { return };
            let id = u.get_res_detail().to_string();
            if id.is_empty() {
                return;
            }
            // 数据源跟着当前详情走，别用列表页的切换状态
            let src = {
                let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
                match g.as_ref() {
                    Some(ResDetail::Cf { .. }) => 1,
                    _ => 0,
                }
            };
            u.set_res_d_can_retry(false);
            open_detail(&u, &st, id, src, false);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn retryable_only_covers_transient_failures() {
        assert!(retryable("连不上 Modrinth：error sending request for url (https://api.modrinth.com)"));
        assert!(retryable("连不上 CurseForge：connection closed before message completed"));
        assert!(retryable("Modrinth 返回 HTTP 502"));
        assert!(retryable("CurseForge 返回 HTTP 503"));
        // 4xx / 解析失败 / 限流：重试也没用，留给用户手动点
        assert!(!retryable("Modrinth 返回 HTTP 404"));
        assert!(!retryable("解析版本列表失败：expected value"));
        assert!(!retryable("请求太频繁了，等十几秒再点一次"));
    }

    #[test]
    fn fetch_retry_retries_transient_error_then_succeeds() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let calls = AtomicUsize::new(0);
        let out: Result<u32, String> = rt.block_on(async {
            fetch_retry!(async {
                let i = calls.fetch_add(1, Ordering::Relaxed);
                if i < 2 {
                    Err("连不上 Modrinth：boom".to_string())
                } else {
                    Ok(7u32)
                }
            })
        });
        assert_eq!(out, Ok(7));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn fetch_retry_stops_at_permanent_error() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let calls = AtomicUsize::new(0);
        let out: Result<u32, String> = rt.block_on(async {
            fetch_retry!(async {
                calls.fetch_add(1, Ordering::Relaxed);
                Err("Modrinth 返回 HTTP 404".to_string())
            })
        });
        assert!(out.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
