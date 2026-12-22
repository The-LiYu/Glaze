//! UI 公共件：日志推送、进度发射器、列表项构造、选区与账号刷新、皮肤预览

use crate::prelude::*;

pub(crate) fn dl_items_of(
    manifest: &[(String, String, String)],
    filter: &str,
    q: &str,
) -> Vec<DlItem> {
    manifest
        .iter()
        .filter(|(id, kind, _)| match filter {
            "release" => kind == "正式版",
            "snapshot" => kind == "预览版" && !is_april_fools(id),
            "april_fools" => is_april_fools(id),
            _ => true,
        })
        .filter(|(id, _, _)| q.is_empty() || id.to_lowercase().contains(q))
        .map(|(id, kind, date)| {
            // 愚人节版本单独标一下，别和普通预览版混在一起
            let label = if is_april_fools(id) { "愚人节" } else { kind.as_str() };
            DlItem {
                ver_id: SharedString::from(id.as_str()),
                kind: SharedString::from(label),
                date: SharedString::from(date.as_str()),
                state: SharedString::default(),
            }
        })
        .collect()
}

pub(crate) fn dl_items(s: &AppState, filter: &str, q: &str) -> Vec<DlItem> {
    let _ = s;
    dl_items_of(&manifest_snapshot(), filter, q)
}

/// 往右下角日志面板追加一行，只保留最近 80 行。
pub(crate) fn push_log(u: &AppWindow, line: &str) {
    let mut cur = u.get_log_text().to_string();
    if cur.trim_start().starts_with("等待启动游戏") || cur.starts_with("[原型]") {
        cur.clear();
    }
    if !cur.is_empty() {
        cur.push('\n');
    }
    cur.push_str(line);
    let lines: Vec<&str> = cur.lines().collect();
    if lines.len() > 80 {
        cur = lines[lines.len() - 80..].join("\n");
    }
    u.set_log_text(SharedString::from(cur));
}

/// 把后端模块的事件（launch-progress / game-log / game-exit）搬到 UI 线程。
pub(crate) fn make_emitter(weak: slint::Weak<AppWindow>) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        let ev = event.to_string();
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = w.upgrade() else { return };
            match ev.as_str() {
                "launch-progress" => {
                    let label = v
                        .get("label")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let speed = v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0);
                    // 启动遮罩不再画进度条（进度不可控，条子容易卡在 0），
                    // 只把阶段文案搬上去，让用户知道现在在干什么。
                    if !label.is_empty() {
                        let text = if speed > 0 {
                            format!("{label} · {}", human_speed(speed))
                        } else {
                            label
                        };
                        u.set_launch_stage(SharedString::from(text));
                    }
                }
                "game-log" => {
                    if let Some(line) = v.get("line").and_then(|x| x.as_str()) {
                        push_log(&u, line.trim_end());
                    }
                }
                "game-exit" => {
                    let exit = serde_json::from_value::<mc::launch::GameExit>(v)
                        .unwrap_or(mc::launch::GameExit { code: -1, stopped: false });
                    let code = exit.code;
                    log_info!("游戏退出事件：code={code} stopped={}", exit.stopped);
                    if let Ok(mut g) = LAST_EXIT.lock() {
                        *g = Some(code);
                    }
                    u.set_game_running(false);
                    u.set_game_time(SharedString::from("00:00"));
                    if exit.stopped {
                        push_log(&u, &format!("[Glaze] 已主动结束游戏（code={code}）"));
                        u.set_toast_text(SharedString::from("游戏已结束"));
                        u.set_show_toast(true);
                    } else {
                        push_log(&u, &format!("[Glaze] 游戏已退出（code={code}）"));
                        if exit.is_crash() {
                            report_crash(&u, code);
                        }
                    }
                }
                _ => {}
            }
        });
    })
}

/// 游戏非正常退出时扫日志定位原因：把结论、关键行、建议、出处贴进日志面板，并弹错误弹窗
fn report_crash(u: &AppWindow, code: i64) {
    // 版本隔离时游戏目录是 versions/<版本名>，日志也在那里；用启动时记下的真实目录
    let dir = crate::mc::launch::last_game_dir().unwrap_or_else(paths::game_dir);
    match crash::analyze(&dir, code) {
        Some((hit, from)) => {
            log_warn!(
                "崩溃定位：{}（退出码 {code}，出处 {}）",
                hit.title,
                from.display()
            );
            push_log(u, "");
            push_log(u, &format!("[崩溃定位] {}", hit.title));
            if !hit.detail.is_empty() {
                push_log(u, &format!("  {}", hit.detail));
            }
            push_log(u, &format!("  建议：{}", hit.hint));
            push_log(u, &format!("  出处：{}", from.display()));
            show_error(
                u,
                error_report::ErrorContext {
                    title: "游戏异常退出".into(),
                    brief: hit.title.clone(),
                    detail: format!("建议：{}\n出处：{}", hit.hint, from.display()),
                    game_dir: Some(dir.clone()),
                    crash_source: Some(from.clone()),
                    exit_code: Some(code),
                },
            );
        }
        None => {
            let why = crash::decode_exit(code);
            log_warn!("崩溃定位：没有命中已知异常（退出码 {code}：{why}）");
            let out = dir.join("logs").join("launcher-output.log");
            let has_output = std::fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false);
            let (brief, detail) = if has_output {
                // 日志抓到了，只是没有能对上号的异常：多半是进程被外部干掉或原生层直接崩
                push_log(u, "[崩溃定位] 日志抓到了，但里面没有能对上的异常");
                if why.is_empty() {
                    push_log(u, &format!("  退出码 {code}：没有对应的已知含义"));
                } else {
                    push_log(u, &format!("  退出码 {code}：{why}"));
                }
                push_log(u, "  下一步：翻上面面板的最后几十行，或用「日志」按钮打开目录看 latest.log");
                (
                    "游戏异常退出，但没有命中已知异常".to_string(),
                    format!(
                        "退出码 {code}：{}\n建议：翻日志面板最后几十行，或查看 latest.log",
                        if why.is_empty() { "没有对应的已知含义" } else { why }
                    ),
                )
            } else {
                push_log(u, "[崩溃定位] 没抓到游戏输出（游戏没活到写日志就退了）");
                if !why.is_empty() {
                    push_log(u, &format!("  退出码 {code}：{why}"));
                }
                push_log(u, &format!("  线索：{}", out.display()));
                (
                    "游戏异常退出，且没有抓到输出日志".to_string(),
                    format!(
                        "退出码 {code}：{}\n线索：{}",
                        if why.is_empty() { "没有对应的已知含义" } else { why },
                        out.display()
                    ),
                )
            };
            show_error(
                u,
                error_report::ErrorContext {
                    title: "游戏异常退出".into(),
                    brief,
                    detail,
                    game_dir: Some(dir),
                    crash_source: None,
                    exit_code: Some(code),
                },
            );
        }
    }
}

/// 把检测到的 Java 转成 UI 行
pub(crate) fn java_rows(list: &[java::JavaInfo]) -> Vec<JavaItem> {
    list.iter()
        .map(|j| {
            let ver = if j.vendor.trim().is_empty() {
                format!("Java {}", j.major)
            } else {
                format!("Java {} · {}", j.major, j.vendor)
            };
            JavaItem {
                path: SharedString::from(j.path.as_str()),
                ver: SharedString::from(ver),
            }
        })
        .collect()
}

pub(crate) fn root_items(s: &settings::Settings) -> Vec<RootItem> {    s.game_roots
        .iter()
        .map(|r| RootItem {
            id: SharedString::from(r.id.as_str()),
            name: SharedString::from(if r.name.is_empty() { r.path.as_str() } else { r.name.as_str() }),
            path: SharedString::from(r.path.as_str()),
            active: r.id == s.active_root,
        })
        .collect()
}

pub(crate) fn root_name_of(s: &settings::Settings, gr: &Path) -> String {
    if let Some(r) = s.root_by_id(&s.active_root) {
        if !r.name.is_empty() {
            return r.name.clone();
        }
    }
    gr.file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| ".minecraft".into())
}

pub(crate) fn version_items(versions: &[RawVersion], sel: Option<usize>) -> Vec<VersionItem> {
    versions
        .iter()
        .enumerate()
        .map(|(i, v)| VersionItem {
            name: SharedString::from(v.name.as_str()),
            sub: SharedString::from(version_sub(v)),
            note: SharedString::from(v.note.as_str()),
            loader: SharedString::from(type_label(&v.kind)),
            kind: type_index(&v.kind),
            active: Some(i) == sel,
        })
        .collect()
}

pub(crate) fn rescan_into(ui: &AppWindow, st: &mut AppState) {
    let gr = paths::game_dir();
    // 清单可能在异步拉取后更新了，先同步一份，版本类型标签才不会错
    st.manifest = manifest_snapshot();
    st.versions = scan_versions(&gr, &st.manifest);
    {
        let cfg = settings::Settings::load();
        apply_version_order(&mut st.versions, cfg.version_order_of(&cfg.active_root));
    }
    st.sel = selection_or_first(st.sel, st.versions.len());
    ui.set_versions(ModelRc::new(VecModel::from(version_items(
        &st.versions,
        st.sel,
    ))));
    ui.set_ver_count(st.versions.len() as i32);
    fill_sel(ui, st);
}

fn selection_or_first(selection: Option<usize>, version_count: usize) -> Option<usize> {
    selection
        .filter(|&i| i < version_count)
        .or_else(|| (version_count > 0).then_some(0))
}

/// 右侧详情面板：把当前选中的版本信息（含版本 JSON 详情）写进 UI
pub(crate) fn fill_sel(ui: &AppWindow, st: &AppState) {
    let cur = st.sel.and_then(|i| st.versions.get(i));
    let Some(v) = cur else {
        clear_sel(ui);
        return;
    };
    ui.set_sel_name(SharedString::from(v.name.as_str()));
    let l = loader_label(&v.loader_kind);
    ui.set_sel_sub(SharedString::from(if l.is_empty() {
        format!("Minecraft {}", v.mc)
    } else {
        format!("Minecraft {} · {} {}", v.mc, l, v.loader_ver)
    }));
    ui.set_sel_dir(SharedString::from(v.dir.to_string_lossy().to_string()));
    ui.set_sel_note(SharedString::from(v.note.as_str()));
    ui.set_sel_loader(SharedString::from(l));

    let mut badges: Vec<SharedString> = Vec::new();
    if !l.is_empty() {
        badges.push(SharedString::from(format!("{} {}", l, v.loader_ver).trim()));
    }
    if !v.mc.is_empty() {
        badges.push(SharedString::from(format!("Minecraft {}", v.mc)));
    }
    if !v.pack.is_empty() {
        badges.push(SharedString::from(v.pack.as_str()));
    }
    if settings::Settings::load().version_isolation {
        badges.push(SharedString::from("版本隔离"));
    }
    ui.set_sel_badges(ModelRc::new(VecModel::from(badges)));

    // 版本 JSON 详情
    match mc::install::detail(&v.name) {
        Ok(d) => {
            ui.set_sel_main(SharedString::from(d.main_class.as_str()));
            let java = if d.java_component.trim().is_empty() {
                format!("Java {}", d.java_major)
            } else {
                format!("Java {}（{}）", d.java_major, d.java_component)
            };
            ui.set_sel_java(SharedString::from(java));
            ui.set_sel_libs(SharedString::from(format!(
                "{} 个库 · {}",
                d.libraries,
                if d.has_jar { "含客户端 jar" } else { "缺客户端 jar" }
            )));
            let base = if d.inherits_from.trim().is_empty() {
                "独立（已合并原版）".to_string()
            } else {
                format!("继承自 {}", d.inherits_from)
            };
            ui.set_sel_base(SharedString::from(base));
        }
        Err(_) => {
            ui.set_sel_main(SharedString::default());
            ui.set_sel_java(SharedString::default());
            ui.set_sel_libs(SharedString::default());
            ui.set_sel_base(SharedString::default());
        }
    }
}

pub(crate) fn clear_sel(ui: &AppWindow) {
    ui.set_sel_name(SharedString::default());
    ui.set_sel_sub(SharedString::default());
    ui.set_sel_dir(SharedString::default());
    ui.set_sel_note(SharedString::default());
    ui.set_sel_loader(SharedString::default());
    ui.set_sel_main(SharedString::default());
    ui.set_sel_java(SharedString::default());
    ui.set_sel_libs(SharedString::default());
    ui.set_sel_base(SharedString::default());
    ui.set_sel_badges(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
}

pub(crate) fn refresh_dl(ui: &AppWindow, st: &AppState) {
    let items = dl_items(st, &st.dl_filter, &st.dl_search);
    ui.set_dl_count(items.len() as i32);
    ui.set_dl_items(ModelRc::new(VecModel::from(items)));
}

pub(crate) fn refresh_accounts(ui: &AppWindow, cfg: &settings::Settings) {
    let (name, kind, raw_kind) = match cfg.current_account() {
        Some(a) => (a.name.clone(), acc_label(&a.kind), a.kind.clone()),
        None => (String::new(), String::new(), String::new()),
    };
    let shown = if name.is_empty() { "未登录".to_string() } else { name };
    ui.set_acc_name(SharedString::from(shown.as_str()));
    ui.set_acc_initial(SharedString::from(
        shown.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
    ));
    ui.set_acc_sub(SharedString::from(if kind.is_empty() {
        "登录后才能启动游戏".to_string()
    } else {
        format!("{kind}账号")
    }));
    // 皮肤页按账号类型给提示（离线/外置的皮肤行为和正版不一样）
    ui.set_acc_kind(SharedString::from(raw_kind.as_str()));
    refresh_skin(ui, cfg);
}

/// 登录时从服务器拉到的皮肤图落到本地 skins 目录，返回 (路径, 模型)
///
/// 头像、皮肤页三维预览都读本地文件，所以在线皮肤必须先存一份下来才能显示。
pub(crate) fn save_synced_skin(name: &str, png: &[u8]) -> Option<(String, String)> {
    if png.len() < 8 || &png[1..4] != b"PNG" {
        return None;
    }
    let dir = paths::root().join("skins");
    let _ = std::fs::create_dir_all(&dir);
    let dst = dir.join(format!("{}.png", sanitize_name(name)));
    std::fs::write(&dst, png).ok()?;
    let variant = auth::skin_variant(png).unwrap_or("").to_string();
    Some((dst.to_string_lossy().to_string(), variant))
}

/// 先刷头像相关的三处：主页账号卡、账号弹窗里每行的小头像、当前账号头像图
pub(crate) fn refresh_account_heads(ui: &AppWindow, cfg: &settings::Settings) {
    // 当前账号的头像图（有本地皮肤就画真实皮肤头，没有就退回首字母）
    let cur_head = cfg
        .current_account()
        .map(|a| load_head(&a.skin_path))
        .unwrap_or((false, slint::Image::default()));
    ui.set_acc_has_head(cur_head.0);
    ui.set_acc_head_image(cur_head.1);
    let items: Vec<AccountItem> = cfg
        .accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let (has_head, head) = load_head(&a.skin_path);
            AccountItem {
                name: SharedString::from(a.name.as_str()),
                kind: SharedString::from(acc_label(&a.kind)),
                initial: SharedString::from(a.name.chars().next().map(|c| c.to_string()).unwrap_or_default()),
                active: i as i64 == cfg.selected_account,
                has_head,
                head,
            }
        })
        .collect();
    ui.set_accounts(ModelRc::new(VecModel::from(items)));
}

/// 账号头像用：读本地皮肤 PNG，读不到就返回 (false, 空图) 由 UI 退回首字母
pub(crate) fn load_head(skin_path: &str) -> (bool, slint::Image) {
    if skin_path.is_empty() {
        return (false, slint::Image::default());
    }
    let p = Path::new(skin_path);
    if !p.is_file() {
        return (false, slint::Image::default());
    }
    match slint::Image::load_from_path(p) {
        Ok(img) if img.size().width > 0 => (true, img),
        _ => (false, slint::Image::default()),
    }
}

/// 选完皮肤后自动把本地皮肤推到 Mojang（正版账号才做，离线账号只提示本地生效）
pub(crate) fn start_skin_upload(u: &AppWindow) {
    let cfg = settings::Settings::load();
    let Some(acc) = cfg.current_account().cloned() else { return };
    if acc.kind != "microsoft" {
        let tip = if acc.kind == "authlib" {
            "已换成本机皮肤（只用于预览；皮肤站上的皮肤点「从皮肤站同步」可拉回来）"
        } else {
            "皮肤已保存（离线账号只在本机生效）"
        };
        u.set_toast_text(SharedString::from(tip));
        u.set_show_toast(true);
        return;
    }
    if acc.access_token.is_empty() {
        u.set_toast_text(SharedString::from("皮肤已保存，但账号还没登录，传不上去"));
        u.set_show_toast(true);
        return;
    }
    let bytes = std::fs::read(&acc.skin_path).unwrap_or_default();
    if bytes.is_empty() {
        u.set_toast_text(SharedString::from("皮肤文件读不到，先重新选一张 PNG"));
        u.set_show_toast(true);
        return;
    }
    // 尺寸/模型先校验，别等服务器打回来
    let variant = match auth::skin_variant(&bytes) {
        Ok(v) => v,
        Err(e) => {
            u.set_toast_text(SharedString::from(e));
            u.set_show_toast(true);
            return;
        }
    };
    u.set_toast_text(SharedString::from("皮肤已保存，正在上传到 Mojang…"));
    u.set_show_toast(true);

    let client_id = auth::resolve_client_id(&cfg.ms_client_id);
    let idx = cfg.selected_account;
    let weak = u.as_weak();
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(_) => return,
        };
        let res = rt.block_on(async {
            let mut token = acc.access_token.clone();
            let mut refreshed: Option<auth::MsProfile> = None;
            let mut r = auth::upload_skin(&token, bytes.clone(), variant).await;
            // access_token 过期就刷新一遍再重试
            if let Err(e) = &r {
                if e.contains("过期") && !acc.refresh_token.is_empty() {
                    match auth::refresh_ms(&client_id, &acc.refresh_token).await {
                        Ok((ms_at, ms_rt, exp)) => match auth::login_with_ms(&ms_at, &ms_rt, exp).await {
                            Ok(p) => {
                                token = p.access_token.clone();
                                refreshed = Some(p);
                                r = auth::upload_skin(&token, bytes.clone(), variant).await;
                            }
                            Err(e2) => r = Err(format!("刷新登录失败：{e2}")),
                        },
                        Err(e2) => r = Err(format!("刷新登录失败：{e2}")),
                    }
                }
            }
            r?;
            // 传完重新拉一次档案，拿到新的皮肤地址与 Mojang 认定的模型
            let (skin_url, skin_variant) = match auth::fetch_profile(&token).await {
                Ok(p) => (auth::active_skin_url(&p), auth::active_skin_variant(&p)),
                Err(_) => (String::new(), String::new()),
            };
            Ok::<(Option<auth::MsProfile>, String, String), String>((refreshed, skin_url, skin_variant))
        });

        let _ = slint::invoke_from_event_loop(move || {
            let Some(u) = weak.upgrade() else { return };
            match res {
                Ok((refreshed, skin_url, skin_variant)) => {
                    let mut cfg = settings::Settings::load();
                    if let Some(p) = refreshed {
                        if idx >= 0 && (idx as usize) < cfg.accounts.len() {
                            let a = &mut cfg.accounts[idx as usize];
                            a.access_token = p.access_token;
                            a.refresh_token = p.refresh_token;
                            a.expires_at = p.expires_at;
                            a.xuid = p.xuid;
                        }
                    }
                    if idx >= 0 && (idx as usize) < cfg.accounts.len() {
                        let a = &mut cfg.accounts[idx as usize];
                        if !skin_url.is_empty() {
                            a.skin_url = skin_url;
                        }
                        a.skin_variant = skin_variant;
                    }
                    let _ = cfg.save();
                    refresh_skin(&u, &cfg);
                    let name = if variant == "slim" { "纤细" } else { "经典" };
                    u.set_toast_text(SharedString::from(format!("皮肤已上传到 Mojang（{name}模型），重进游戏生效")));
                    u.set_show_toast(true);
                }
                Err(e) => show_error_brief(&u, format!("已保存到本机，但上传失败：{e}")),
            }
        });
    });
}

pub(crate) fn refresh_skin(ui: &AppWindow, cfg: &settings::Settings) {
    // 换皮肤后，账号卡头像和账号列表里每行的小头像也要跟着换
    refresh_account_heads(ui, cfg);
    let Some(a) = cfg.current_account() else {
        ui.set_skin_image(slint::Image::default()); ui.set_skin_has(false);
        ui.set_skin_note(SharedString::from("先选择一个账号"));
        clear_skin_full(ui, "未登录");
        return;
    };
    let local = PathBuf::from(&a.skin_path);
    let online = a.kind == "microsoft";
    // 外置账号的皮肤是登录时从皮肤站拉下来的，说法要和「本地上传」区分开
    let from_site = a.kind == "authlib";
    // 正版账号优先信 Mojang 档案里的模型，本地判定只做兜底
    let model = skin_model_text(&local, &a.skin_variant);
    if local.exists() {
        ui.set_skin_image(slint::Image::load_from_path(&local).unwrap_or_default()); ui.set_skin_has(true);
        ui.set_skin_note(SharedString::from(if online {
            if a.skin_url.is_empty() { "仅本机生效" } else { "皮肤已上传" }
        } else if from_site {
            "已从皮肤站同步"
        } else {
            "仅本机生效"
        }));
        set_skin_full(ui, &local, &model);
    } else {
        ui.set_skin_image(slint::Image::default()); ui.set_skin_has(false);
        ui.set_skin_note(SharedString::from(if !a.skin_url.is_empty() {
            "皮肤在服务器上"
        } else if from_site {
            "皮肤站上没设皮肤"
        } else {
            "还没有皮肤"
        }));
        clear_skin_full(ui, "未知");
    }
}

/// 模型文案：以本地文件的实际像素为准，Mojang 的 variant 只在本地判不出来时兜底
///
/// 上传后 Mojang 给的 variant 可能和当前文件对不上（换了图还没传完就会被记住），
/// 所以不能让配置里的旧值压过真实文件。
pub(crate) fn skin_model_text(local: &Path, official: &str) -> String {
    let v = std::fs::read(local)
        .ok()
        .and_then(|b| auth::skin_variant(&b).ok().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| official.to_ascii_lowercase());
    match v.as_str() {
        "slim" => "Slim".to_string(),
        "classic" => "Classic".to_string(),
        _ => "未知".to_string(),
    }
}

pub(crate) fn clear_skin_full(ui: &AppWindow, model: &str) {
    ui.set_skin_full(slint::Image::default());
    ui.set_skin_full_has(false);
    ui.set_skin_model(SharedString::from(model));
}

/// 渲染皮肤立体预览并交给 slint（皮肤页左侧那张）
pub(crate) fn set_skin_full(ui: &AppWindow, local: &Path, model: &str) {
    ui.set_skin_model(SharedString::from(model));
    let Ok(bytes) = std::fs::read(local) else {
        ui.set_skin_full(slint::Image::default());
        ui.set_skin_full_has(false);
        return;
    };
    let img = skin::Skin::decode(&bytes)
        .ok()
        .and_then(|s| skin3d::render(&s, 10.0))
        .map(|p| {
            let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(p.width, p.height);
            let dst = buf.make_mut_slice();
            for (i, px) in dst.iter_mut().enumerate() {
                let o = i * 4;
                px.r = p.rgba[o];
                px.g = p.rgba[o + 1];
                px.b = p.rgba[o + 2];
                px.a = p.rgba[o + 3];
            }
            slint::Image::from_rgba8(buf)
        });
    match img {
        Some(i) => {
            ui.set_skin_full(i);
            ui.set_skin_full_has(true);
        }
        None => {
            ui.set_skin_full(slint::Image::default());
            ui.set_skin_full_has(false);
        }
    }
}

/// 安装/导入进度 → UI（只发 install-progress）
pub(crate) fn make_progress_emitter(weak: slint::Weak<AppWindow>) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        if event != "install-progress" {
            return;
        }
        let (label, explicit, pct) = progress_of(&v);
        let indeterminate = pct.is_none();
        // 百分比由右侧单独显示，这里只在后端给了显式百分比时才拼进文案
        let text = match explicit {
            Some(p) => format!("{label} {p:.0}%"),
            None => label,
        };
        let prog = pct.map(|p| (p / 100.0) as f32).unwrap_or(0.0);
        let speed = speed_text(v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0));
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = w.upgrade() {
                u.set_install_stage(SharedString::from(text.as_str()));
                u.set_install_prog(prog);
                u.set_install_indeterminate(indeterminate);
                u.set_install_speed(SharedString::from(speed.as_str()));
            }
        });
    })
}

/// 资源下载进度 → 资源页那一条进度（和安装进度分开，两页各自显示）
pub(crate) fn make_res_dl_emitter(weak: slint::Weak<AppWindow>) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        if event != "install-progress" {
            return;
        }
        let (label, explicit, pct) = progress_of(&v);
        let text = match explicit {
            Some(p) => format!("{label} {p:.0}%"),
            None => label,
        };
        let prog = pct.map(|p| (p / 100.0) as f32).unwrap_or(0.0);
        let speed = speed_text(v.get("speed").and_then(|x| x.as_u64()).unwrap_or(0));
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(u) = w.upgrade() {
                u.set_res_dl_stage(SharedString::from(text.as_str()));
                u.set_res_dl_prog(prog);
                u.set_res_dl_speed(SharedString::from(speed.as_str()));
            }
        });
    })
}

#[cfg(test)]
mod tests {
    use super::{dl_items_of, selection_or_first};

    #[test]
    fn rescanning_selects_first_version_when_selection_is_missing_or_invalid() {
        assert_eq!(selection_or_first(None, 3), Some(0));
        assert_eq!(selection_or_first(Some(8), 3), Some(0));
        assert_eq!(selection_or_first(Some(2), 3), Some(2));
        assert_eq!(selection_or_first(None, 0), None);
    }

    #[test]
    fn april_fools_versions_are_excluded_from_snapshot_filter() {
        let manifest = vec![
            ("25w14craftmine".into(), "预览版".into(), "2025-04-01".into()),
            ("25w15a".into(), "预览版".into(), "2025-04-08".into()),
        ];

        let snapshots = dl_items_of(&manifest, "snapshot", "");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].ver_id.as_str(), "25w15a");

        let april_fools = dl_items_of(&manifest, "april_fools", "");
        assert_eq!(april_fools.len(), 1);
        assert_eq!(april_fools[0].ver_id.as_str(), "25w14craftmine");
    }
}

