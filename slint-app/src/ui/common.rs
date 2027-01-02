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

fn append_ui_log_line(current: &str, line: &str) -> String {
    let mut cur = if current.trim_start().starts_with("等待启动游戏") || current.starts_with("[原型]") {
        String::new()
    } else {
        current.to_string()
    };
    if !cur.is_empty() {
        cur.push('\n');
    }
    cur.push_str(&crate::logging::scrub(line));
    let lines: Vec<&str> = cur.lines().collect();
    if lines.len() > 80 {
        lines[lines.len() - 80..].join("\n")
    } else {
        cur
    }
}

/// 往右下角日志面板追加一行（统一经 `logging::scrub` 脱敏），只保留最近 80 行。
pub(crate) fn push_log(u: &AppWindow, line: &str) {
    let next = append_ui_log_line(u.get_log_text().as_str(), line);
    u.set_log_text(SharedString::from(next));
}

// UI 请求代次先于后台 spawn 分配；在事件循环执行时复核，避免旧会话的延迟事件污染新会话。
static LAUNCH_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn next_launch_request() -> u64 {
    LAUNCH_REQUEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst).wrapping_add(1)
}

pub(crate) fn launch_request_current(generation: u64) -> bool {
    LAUNCH_REQUEST.load(std::sync::atomic::Ordering::SeqCst) == generation
}

/// 把后端模块的事件（launch-progress / game-log / game-exit）搬到 UI 线程。
pub(crate) fn make_emitter(weak: slint::Weak<AppWindow>, generation: u64) -> report::Emitter {
    report::Emitter::new(move |event, v| {
        let ev = event.to_string();
        let w = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if !launch_request_current(generation) {
                return;
            }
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
                    refresh_sel_playtime(&u);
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
            let ver = j.version_label();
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
    crate::ui::servers::on_context_changed(ui);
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
    refresh_sel_playtime(ui);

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
    let isolated = settings::Settings::load().version_isolation;
    if isolated {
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
    ui.set_sel_playtime(SharedString::default());
    ui.set_sel_main(SharedString::default());
    ui.set_sel_java(SharedString::default());
    ui.set_sel_libs(SharedString::default());
    ui.set_sel_base(SharedString::default());
    ui.set_sel_badges(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
}

#[cfg(test)]
type PlaytimeQueryHook = std::sync::Arc<dyn Fn(&Path) -> Result<u64, String> + Send + Sync>;

#[cfg(test)]
static TEST_PLAYTIME_HOOK: OnceLock<Mutex<Option<PlaytimeQueryHook>>> = OnceLock::new();

#[cfg(test)]
fn test_playtime_hook_slot() -> &'static Mutex<Option<PlaytimeQueryHook>> {
    TEST_PLAYTIME_HOOK.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
fn query_playtime_ms(version_dir: &Path) -> Result<u64, String> {
    let hook = test_playtime_hook_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(hook) = hook {
        return hook(version_dir);
    }
    crate::mc::install::playtime::total_ms(version_dir)
}

#[cfg(not(test))]
fn query_playtime_ms(version_dir: &Path) -> Result<u64, String> {
    crate::mc::install::playtime::total_ms(version_dir)
}

/// 当前选中版本在当前游戏根目录下的版本目录（`<game_dir>/versions/<sel_name>`）。
/// 累计时长按版本目录身份只读查询，与隔离开关和历史事件版本无关。
fn selected_version_dir(sel_name: &str) -> Option<PathBuf> {
    if sel_name.is_empty() {
        return None;
    }
    Some(paths::versions_dir().join(sel_name))
}

/// 将累计游玩毫秒数格式化为首页展示文案。
/// - `Ok(0)` -> `"累计游玩 0分钟"`
/// - `Ok(1..60_000)` -> `"累计游玩 <1分钟"`
/// - `Ok(ms)` -> `"累计游玩 M分钟"` / `"累计游玩 H小时"` / `"累计游玩 H小时M分钟"`
/// - `Err(_)` -> `"累计游玩 —"`
pub(crate) fn format_playtime_text(total_ms: Result<u64, String>) -> String {
    match total_ms {
        Ok(0) => "累计游玩 0分钟".to_string(),
        Ok(ms) if ms < 60_000 => "累计游玩 <1分钟".to_string(),
        Ok(ms) => {
            let total_mins = ms / 60_000;
            let hours = total_mins / 60;
            let mins = total_mins % 60;
            if hours == 0 {
                format!("累计游玩 {mins}分钟")
            } else if mins == 0 {
                format!("累计游玩 {hours}小时")
            } else {
                format!("累计游玩 {hours}小时{mins}分钟")
            }
        }
        Err(_) => "累计游玩 —".to_string(),
    }
}

/// 仅本地只读刷新当前选中版本的累计游玩展示；未选择时置空隐藏。
pub(crate) fn refresh_sel_playtime(ui: &AppWindow) {
    let sel_name = ui.get_sel_name();
    let Some(version_dir) = selected_version_dir(sel_name.as_str()) else {
        ui.set_sel_playtime(SharedString::default());
        return;
    };
    let text = format_playtime_text(query_playtime_ms(&version_dir));
    ui.set_sel_playtime(SharedString::from(text));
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
    let owner = cfg.current_account().filter(|a| a.kind == "microsoft")
        .map(|a| a.uuid.as_str()).unwrap_or_default();
    if ui.get_cape_owner() != owner {
        ui.set_show_capes(false);
        ui.set_active_cape(0);
        ui.set_cape_items(ModelRc::default());
        ui.set_cape_owner(owner.into());
    }
    refresh_skin(ui, cfg);
}

pub(crate) fn skin_filename(acc: &settings::Account) -> String {
    use sha2::{Digest, Sha256};
    let id = if acc.uuid.is_empty() { &acc.name } else { &acc.uuid };
    let key = format!("{}\0{}\0{}", acc.kind, acc.auth_server, id);
    format!("{}-{:x}.png", sanitize_name(&acc.kind), Sha256::digest(key))
}

#[test]
fn skin_files_isolate_same_named_accounts() {
    let a = settings::Account::authlib("same", "1", "token", "server-a");
    let mut b = a.clone();
    b.auth_server = "server-b".into();
    assert_ne!(skin_filename(&a), skin_filename(&b));
    b = a.clone();
    b.uuid = "2".into();
    assert_ne!(skin_filename(&a), skin_filename(&b));
}

fn rgba_to_slint_image(width: u32, height: u32, rgba: &[u8]) -> Option<slint::Image> {
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return None;
    }
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
    buf.make_mut_bytes().copy_from_slice(rgba);
    Some(slint::Image::from_rgba8(buf))
}

fn save_synced_skin_in(dir: &Path, acc: &settings::Account, png: &[u8]) -> Option<(String, String)> {
    let decoded = skin::Skin::decode(png).ok()?;
    let _ = std::fs::create_dir_all(dir);
    let dst = dir.join(skin_filename(acc));
    crate::mc::install::safe_fs::write_atomic(&dst, png).ok()?;
    let variant = if decoded.is_valid_size() {
        decoded.variant().to_string()
    } else {
        String::new()
    };
    Some((dst.to_string_lossy().to_string(), variant))
}

/// 登录时从服务器拉到的皮肤图落到本地 skins 目录，返回 (路径, 模型)
///
/// 头像、皮肤页三维预览都读本地文件，所以在线皮肤必须先存一份下来才能显示。
pub(crate) fn save_synced_skin(acc: &settings::Account, png: &[u8]) -> Option<(String, String)> {
    save_synced_skin_in(&paths::root().join("skins"), acc, png)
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

/// 账号头像用：按受限 PNG 解码读本地皮肤 RGBA，读不到或格式异常就返回 (false, 空图) 由 UI 退回首字母
pub(crate) fn load_head(skin_path: &str) -> (bool, slint::Image) {
    if skin_path.is_empty() {
        return (false, slint::Image::default());
    }
    let p = Path::new(skin_path);
    if !p.is_file() {
        return (false, slint::Image::default());
    }
    match skin::Skin::decode_file(p)
        .ok()
        .and_then(|s| rgba_to_slint_image(s.width, s.height, &s.rgba))
    {
        Some(img) => (true, img),
        None => (false, slint::Image::default()),
    }
}

fn upload_account<'a>(
    accounts: &'a mut [settings::Account],
    original: &settings::Account,
) -> Option<&'a mut settings::Account> {
    accounts.iter_mut().find(|a| {
        a.kind == "microsoft"
            && a.uuid == original.uuid
            && a.access_token == original.access_token
            && a.refresh_token == original.refresh_token
    })
}

#[test]
fn skin_upload_follows_account_and_rejects_stale_sessions() {
    let mut original = settings::Account::offline("original");
    original.kind = "microsoft".into();
    let mut other = settings::Account::offline("other");
    other.kind = "microsoft".into();
    let mut accounts = vec![other, original.clone()];
    upload_account(&mut accounts, &original).unwrap().skin_url = "updated".into();
    assert!(accounts[0].skin_url.is_empty());
    assert_eq!(accounts[1].skin_url, "updated");
    accounts[1].access_token = "new-session".into();
    assert!(upload_account(&mut accounts, &original).is_none());
    accounts.pop();
    assert!(upload_account(&mut accounts, &original).is_none());
}

/// 选完皮肤后自动把本地皮肤推到 Mojang（正版账号才做，离线账号只提示本地生效）
pub(crate) fn start_skin_upload(u: &AppWindow, variant: &str) {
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
    let bytes = match skin::read_skin_file(Path::new(&acc.skin_path)) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => {
            u.set_toast_text(SharedString::from("皮肤文件读不到，先重新选一张 PNG"));
            u.set_show_toast(true);
            return;
        }
        Err(e) => {
            u.set_toast_text(SharedString::from(e));
            u.set_show_toast(true);
            return;
        }
    };
    // 尺寸先校验，别等服务器打回来；模型允许用户覆盖自动识别结果
    let detected = match auth::skin_variant(&bytes) {
        Ok(v) => v,
        Err(e) => {
            u.set_toast_text(SharedString::from(e));
            u.set_show_toast(true);
            return;
        }
    };
    let variant = normalize_skin_variant(variant).unwrap_or(detected);
    u.set_toast_text(SharedString::from("皮肤已保存，正在上传到 Mojang…"));
    u.set_show_toast(true);

    let client_id = auth::resolve_client_id(&cfg.ms_client_id);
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
                    let Some(a) = upload_account(&mut cfg.accounts, &acc) else { return };
                    if let Some(p) = refreshed {
                        a.access_token = p.access_token;
                        a.refresh_token = p.refresh_token;
                        a.expires_at = p.expires_at;
                        a.xuid = p.xuid;
                    }
                    if !skin_url.is_empty() {
                        a.skin_url = skin_url;
                    }
                    a.skin_variant = if skin_variant.is_empty() {
                        variant.to_string()
                    } else {
                        skin_variant
                    };
                    if let Err(e) = cfg.save() {
                        show_error_brief(&u, format!("皮肤已上传，但保存账号失败：{e}"));
                        return;
                    }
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
    if local.exists() {
        match skin::Skin::decode_file(&local) {
            Ok(decoded) => {
                let variant = resolved_skin_variant(Some(&decoded), &a.skin_variant);
                let model = skin_model_text(Some(&decoded), &a.skin_variant);
                let img = rgba_to_slint_image(decoded.width, decoded.height, &decoded.rgba);
                ui.set_skin_has(img.is_some());
                ui.set_skin_image(img.unwrap_or_default());
                ui.set_skin_note(SharedString::from(if online {
                    if a.skin_url.is_empty() { "仅本机生效" } else { "皮肤已上传" }
                } else if from_site {
                    "已从皮肤站同步"
                } else {
                    "仅本机生效"
                }));
                set_skin_full(ui, &decoded, &model, variant == "slim");
            }
            Err(_) => {
                let model = skin_model_text(None, &a.skin_variant);
                ui.set_skin_image(slint::Image::default());
                ui.set_skin_has(false);
                ui.set_skin_note(SharedString::from("本地皮肤文件无效或过大"));
                clear_skin_full(ui, &model);
            }
        }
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

/// 归一化皮肤模型值，仅接受 slim / classic（忽略大小写）
pub(crate) fn normalize_skin_variant(v: &str) -> Option<&'static str> {
    if v.eq_ignore_ascii_case("slim") {
        Some("slim")
    } else if v.eq_ignore_ascii_case("classic") {
        Some("classic")
    } else {
        None
    }
}

/// 解析最终皮肤模型：优先采用账号已选或服务端记录的模型，本地像素判定仅作兜底
pub(crate) fn resolved_skin_variant(decoded: Option<&skin::Skin>, configured: &str) -> &'static str {
    if let Some(v) = normalize_skin_variant(configured) {
        return v;
    }
    decoded
        .filter(|s| s.is_valid_size())
        .map(|s| s.variant())
        .unwrap_or("")
}

/// 模型文案：优先采用账号已选或服务端记录的模型，本地像素判定作为兜底
fn skin_model_text(decoded: Option<&skin::Skin>, official: &str) -> String {
    match resolved_skin_variant(decoded, official) {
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
fn set_skin_full(ui: &AppWindow, decoded: &skin::Skin, model: &str, slim: bool) {
    ui.set_skin_model(SharedString::from(model));
    let img = skin3d::render_with_variant(decoded, 10.0, slim)
        .and_then(|p| rgba_to_slint_image(p.width, p.height, &p.rgba));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;

    struct TestPlaytimeHookGuard;

    impl Drop for TestPlaytimeHookGuard {
        fn drop(&mut self) {
            set_test_playtime_hook(None);
        }
    }

    fn set_test_playtime_hook(hook: Option<PlaytimeQueryHook>) {
        *test_playtime_hook_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    fn wait_until(
        ui: &AppWindow,
        predicate: impl Fn(&AppWindow) -> bool + 'static,
        timeout: Duration,
        message: &str,
    ) {
        let predicate = Rc::new(predicate);
        if predicate(ui) {
            return;
        }
        let deadline = Instant::now() + timeout;
        let timer = slint::Timer::default();
        let weak = ui.as_weak();
        let pred_timer = Rc::clone(&predicate);
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(20), move || {
            if weak.upgrade().is_none_or(|u| pred_timer(&u)) || Instant::now() >= deadline {
                let _ = slint::quit_event_loop();
            }
        });
        slint::run_event_loop_until_quit().unwrap();
        assert!(predicate(ui), "{message}");
    }

    fn configure_roots(roots: &[(&str, &str, &Path)], active: &str, isolated: bool) {
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = isolated;
        cfg.game_roots = roots
            .iter()
            .map(|(id, name, path)| settings::GameRoot {
                id: (*id).into(),
                name: (*name).into(),
                path: path.to_string_lossy().into_owned(),
            })
            .collect();
        cfg.active_root = active.into();
        cfg.save().unwrap();
        if let Some((_, _, path)) = roots.iter().find(|(id, _, _)| *id == active) {
            paths::set_game_root(&path.to_string_lossy());
        }
        paths::ensure_dirs().unwrap();
    }

    fn create_synthetic_instance(game_root: &Path, id: &str) {
        let vdir = game_root.join("versions").join(id);
        std::fs::create_dir_all(&vdir).unwrap();
        std::fs::write(
            vdir.join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","type":"release","clientVersion":"1.21.1","mainClass":"net.minecraft.client.main.Main","libraries":[]}}"#
            ),
        )
        .unwrap();
    }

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

    #[test]
    fn format_playtime_text_covers_zero_subminute_minutes_hours_and_error() {
        assert_eq!(format_playtime_text(Ok(0)), "累计游玩 0分钟");
        assert_eq!(format_playtime_text(Ok(1)), "累计游玩 <1分钟");
        assert_eq!(format_playtime_text(Ok(59_999)), "累计游玩 <1分钟");
        assert_eq!(format_playtime_text(Ok(60_000)), "累计游玩 1分钟");
        assert_eq!(format_playtime_text(Ok(3_599_999)), "累计游玩 59分钟");
        assert_eq!(format_playtime_text(Ok(3_600_000)), "累计游玩 1小时");
        assert_eq!(format_playtime_text(Ok(3_660_000)), "累计游玩 1小时1分钟");
        assert_eq!(
            format_playtime_text(Ok(12 * 3_600_000 + 34 * 60_000)),
            "累计游玩 12小时34分钟"
        );
        assert!(format_playtime_text(Ok(u64::MAX)).contains("小时"));
        assert_eq!(
            format_playtime_text(Err("playtime ledger corrupt".into())),
            "累计游玩 —"
        );
    }

    #[test]
    fn selected_version_dir_uses_active_root_versions_dir_and_rejects_empty() {
        assert_eq!(selected_version_dir(""), None);
        assert_eq!(
            selected_version_dir("InstA"),
            Some(paths::versions_dir().join("InstA"))
        );
    }

    #[test]
    fn append_ui_log_line_scrubs_secrets_and_paths_while_keeping_context() {
        let first = append_ui_log_line(
            "等待启动游戏…",
            r"[Glaze] 出处：C:\Users\mockuser\.minecraft\logs\latest.log access_token=mock-token-1",
        );
        assert!(!first.contains("等待启动游戏"), "{first}");
        assert!(!first.contains("mockuser"), "{first}");
        assert!(!first.contains("mock-token-1"), "{first}");
        assert!(first.contains(r"C:\Users\***\.minecraft\logs\latest.log"), "{first}");
        assert!(first.contains("access_token=***"), "{first}");

        let second = append_ui_log_line(&first, "[Glaze] 游戏已退出（code=0）");
        assert!(second.ends_with("\n[Glaze] 游戏已退出（code=0）"), "{second}");

        let mut buf = String::new();
        for i in 1..=85 {
            buf = append_ui_log_line(&buf, &format!("line-{i}"));
        }
        let lines: Vec<&str> = buf.lines().collect();
        assert_eq!(lines.len(), 80);
        assert_eq!(lines[0], "line-6");
        assert_eq!(lines[79], "line-85");
    }

    #[test]
    fn save_synced_skin_and_load_head_validate_format_and_preserve_standard_sizes() {
        let dir = crate::util::temp_test_dir("common-skin-check");
        let make_png = |w: u32, h: u32| {
            let mut out = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut out, w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                let mut wr = enc.write_header().unwrap();
                wr.write_image_data(&vec![255u8; (w as usize) * (h as usize) * 4])
                    .unwrap();
            }
            out
        };

        let acc = settings::Account::offline("DemoPlayer");
        let p64 = make_png(64, 64);
        let (saved64, var64) = save_synced_skin_in(&dir, &acc, &p64).expect("64x64 should save");
        assert_eq!(var64, "classic");
        let (has64, img64) = load_head(&saved64);
        assert!(has64);
        assert_eq!((img64.size().width, img64.size().height), (64, 64));

        let p32 = make_png(64, 32);
        let (saved32, var32) = save_synced_skin_in(&dir, &acc, &p32).expect("64x32 should save");
        assert_eq!(var32, "classic");
        let (has32, img32) = load_head(&saved32);
        assert!(has32);
        assert_eq!((img32.size().width, img32.size().height), (64, 32));

        // 无效或超尺寸 PNG 拒绝落盘，显示端也安全退回空图
        let bad_dir = dir.join("reject");
        assert!(save_synced_skin_in(&bad_dir, &acc, b"\x89PNG\r\n\x1a\ncorrupt").is_none());
        let oversized = make_png(skin::MAX_SKIN_DIMENSION + 1, 1);
        assert!(save_synced_skin_in(&bad_dir, &acc, &oversized).is_none());
        assert!(!bad_dir.exists());

        let bad_file = dir.join("corrupt.png");
        std::fs::write(&bad_file, &oversized).unwrap();
        let (has_bad, _) = load_head(&bad_file.to_string_lossy());
        assert!(!has_bad);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "G13 isolated Slint playtime callback integration"]
    fn playtime_callbacks() {
        let _hook_guard = TestPlaytimeHookGuard;
        let temp_base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("project directory")
            .join("Temp");
        let root = temp_base.join(format!("g13-ui-{}", uuid::Uuid::new_v4()));
        let launcher_dir = root.join("launcher");
        let root_a = root.join("root-a");
        let root_b = root.join("root-b");
        let root_empty = root.join("root-empty");
        std::fs::create_dir_all(&launcher_dir).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&root_empty).unwrap();

        std::env::set_var("GLAZE_ROOT", &launcher_dir);
        let _ = paths::init();
        assert!(
            paths::root().starts_with(&temp_base),
            "测试不得读写真实启动器根目录：{:?}",
            paths::root()
        );
        configure_roots(
            &[
                ("r_a", "RootA", &root_a),
                ("r_b", "RootB", &root_b),
                ("r_empty", "RootEmpty", &root_empty),
            ],
            "r_a",
            true,
        );

        create_synthetic_instance(&root_a, "InstA");
        create_synthetic_instance(&root_a, "InstB");
        create_synthetic_instance(&root_a, "InstC");
        create_synthetic_instance(&root_a, "InstErr");
        create_synthetic_instance(&root_b, "InstA");

        let dir_a_inst_a = root_a.join("versions").join("InstA");
        let dir_a_inst_b = root_a.join("versions").join("InstB");
        let dir_a_inst_c = root_a.join("versions").join("InstC");
        let dir_a_inst_err = root_a.join("versions").join("InstErr");
        let dir_a_renamed = root_a.join("versions").join("InstARenamed");
        let dir_b_inst_a = root_b.join("versions").join("InstA");

        let ledger: Arc<Mutex<HashMap<PathBuf, Result<u64, String>>>> = Arc::new(Mutex::new(
            HashMap::from([
                (dir_a_inst_a.clone(), Ok(0)),
                (dir_a_inst_b.clone(), Ok(45_000)),
                (dir_a_inst_c.clone(), Ok(12 * 3_600_000 + 34 * 60_000)),
                (dir_a_inst_err.clone(), Err("playtime ledger unreadable".into())),
                (dir_b_inst_a.clone(), Ok(2 * 3_600_000 + 5 * 60_000)),
            ]),
        ));
        let queried: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let ledger = Arc::clone(&ledger);
            let queried = Arc::clone(&queried);
            set_test_playtime_hook(Some(Arc::new(move |version_dir: &Path| {
                queried
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(version_dir.to_path_buf());
                ledger
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(version_dir)
                    .cloned()
                    .unwrap_or_else(|| Err(format!("unexpected path: {}", version_dir.display())))
            })));
        }

        let ui = AppWindow::new().unwrap();
        assert_eq!(ui.get_sel_playtime().as_str(), "", "未选择时 sel-playtime 初始应为空串");
        assert_eq!(ui.get_game_time().as_str(), "00:00");

        let state = Rc::new(RefCell::new(AppState {
            root: launcher_dir.clone(),
            versions: Vec::new(),
            manifest: Vec::new(),
            accounts: Vec::new(),
            sel: None,
            dl_filter: String::new(),
            dl_search: String::new(),
            ip_edited: false,
            res_cat: 0,
            res_q: String::new(),
            res_all_mc: false,
            res_loader: "auto".into(),
            res_sort: 0,
            res_src: 0,
            res_page: 1,
        }));
        crate::ui::home::bind(&ui, state.clone());
        crate::ui::settings::bind(&ui, state.clone());

        {
            let mut s = state.borrow_mut();
            rescan_into(&ui, &mut s);
        }

        // ===== 1. 选择各档位与不可读态 + 不影响 game-time =====
        ui.set_game_time(SharedString::from("04:19"));
        queried.lock().unwrap().clear();
        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 0分钟");
        assert_eq!(queried.lock().unwrap().as_slice(), std::slice::from_ref(&dir_a_inst_a));
        assert_eq!(ui.get_game_time().as_str(), "04:19", "切换选择不得改写本次运行计时");

        ui.invoke_select_version("InstB".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 <1分钟");
        assert_eq!(queried.lock().unwrap().last(), Some(&dir_a_inst_b));

        ui.invoke_select_version("InstC".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 12小时34分钟");
        assert_eq!(queried.lock().unwrap().last(), Some(&dir_a_inst_c));

        ui.invoke_select_version("InstErr".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 —");
        assert_eq!(queried.lock().unwrap().last(), Some(&dir_a_inst_err));

        // ===== 2. 清空选择隐藏 =====
        queried.lock().unwrap().clear();
        clear_sel(&ui);
        assert_eq!(ui.get_sel_name().as_str(), "");
        assert_eq!(ui.get_sel_playtime().as_str(), "");
        assert!(queried.lock().unwrap().is_empty());

        ui.invoke_select_version("InstB".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 <1分钟");
        queried.lock().unwrap().clear();
        ui.invoke_select_version("".into());
        assert_eq!(ui.get_sel_name().as_str(), "");
        assert_eq!(ui.get_sel_playtime().as_str(), "");
        assert!(queried.lock().unwrap().is_empty());

        // ===== 3. 关闭版本隔离时仍查询 <root>/versions/<name>，绝不查游戏根目录 =====
        let mut cfg = settings::Settings::load();
        cfg.version_isolation = false;
        cfg.save().unwrap();
        queried.lock().unwrap().clear();
        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 0分钟");
        assert_eq!(
            queried.lock().unwrap().as_slice(),
            std::slice::from_ref(&dir_a_inst_a),
            "共享游戏目录模式下仍须查询 versions/<版本名>，不得查询隔离/共享根目录"
        );
        cfg.version_isolation = true;
        cfg.save().unwrap();

        // ===== 4. 切换不同 root（含同名实例与空 root） =====
        queried.lock().unwrap().clear();
        ui.invoke_switch_root("r_b".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstA");
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 2小时5分钟");
        assert_eq!(queried.lock().unwrap().as_slice(), std::slice::from_ref(&dir_b_inst_a));

        queried.lock().unwrap().clear();
        ui.invoke_switch_root("r_empty".into());
        assert_eq!(ui.get_sel_name().as_str(), "");
        assert_eq!(ui.get_sel_playtime().as_str(), "");
        assert!(queried.lock().unwrap().is_empty());

        ui.invoke_switch_root("r_a".into());
        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 0分钟");

        // ===== 5. game-exit 在核心结算后刷新当前选择 =====
        let emitter = make_emitter(ui.as_weak(), next_launch_request());

        // 5a. 正常退出：刷新当前选中的 InstA
        ui.set_game_running(true);
        ui.set_game_ver("InstA".into());
        ui.set_game_time("01:30".into());
        ui.set_log_text(SharedString::default());
        ledger
            .lock()
            .unwrap()
            .insert(dir_a_inst_a.clone(), Ok(90_000));
        queried.lock().unwrap().clear();
        emitter.emit("game-exit", mc::launch::GameExit { code: 0, stopped: false });
        wait_until(
            &ui,
            |u| !u.get_game_running() && !u.get_log_text().is_empty(),
            Duration::from_secs(5),
            "正常退出事件未在事件循环中完成刷新",
        );
        assert_eq!(ui.get_game_time().as_str(), "00:00");
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 1分钟");
        assert_eq!(queried.lock().unwrap().as_slice(), std::slice::from_ref(&dir_a_inst_a));

        // 5b. 运行中切换实例：旧事件 InstA 退出不得把值串到当前选中的 InstB
        ui.set_game_running(true);
        ui.set_game_ver("InstA".into());
        ui.set_game_time("02:00".into());
        ui.invoke_select_version("InstB".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 <1分钟");
        ledger
            .lock()
            .unwrap()
            .insert(dir_a_inst_a.clone(), Ok(3_660_000));
        ui.set_log_text(SharedString::default());
        queried.lock().unwrap().clear();
        emitter.emit("game-exit", mc::launch::GameExit { code: 0, stopped: false });
        wait_until(
            &ui,
            |u| !u.get_game_running() && !u.get_log_text().is_empty(),
            Duration::from_secs(5),
            "切换实例后的退出事件未完成处理",
        );
        assert_eq!(ui.get_sel_name().as_str(), "InstB");
        assert_eq!(
            ui.get_sel_playtime().as_str(),
            "累计游玩 <1分钟",
            "运行中切换实例后，退出事件不得串显示旧会话实例时长"
        );
        assert_eq!(queried.lock().unwrap().as_slice(), std::slice::from_ref(&dir_a_inst_b));
        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 1小时1分钟");

        // 5c. 运行中切换 root：root_a 的 InstA 退出不得串写 root_b 的同名 InstA
        ui.set_game_running(true);
        ui.set_game_ver("InstA".into());
        ui.invoke_switch_root("r_b".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 2小时5分钟");
        ledger
            .lock()
            .unwrap()
            .insert(dir_a_inst_a.clone(), Ok(3 * 3_600_000));
        ui.set_log_text(SharedString::default());
        queried.lock().unwrap().clear();
        emitter.emit("game-exit", mc::launch::GameExit { code: 0, stopped: true });
        wait_until(
            &ui,
            |u| !u.get_game_running() && !u.get_log_text().is_empty(),
            Duration::from_secs(5),
            "切换 root 后的退出事件未完成处理",
        );
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 2小时5分钟");
        assert_eq!(queried.lock().unwrap().as_slice(), std::slice::from_ref(&dir_b_inst_a));

        // 5d. 早退事件（launching 尚未转 running）与未选择时退出不串值
        ui.invoke_switch_root("r_a".into());
        ui.invoke_select_version("InstA".into());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 3小时");
        ui.set_launching(true);
        ui.set_game_running(false);
        ui.invoke_switch_root("r_b".into());
        assert_eq!(paths::game_dir(), root_a, "启动准备时禁止切根");
        ui.invoke_remove_root("r_a".into());
        assert_eq!(paths::game_dir(), root_a, "启动准备时禁止移除当前根");
        assert!(settings::Settings::load().root_by_id("r_a").is_some());
        if let Ok(mut g) = LAST_EXIT.lock() {
            *g = None;
        }
        ledger
            .lock()
            .unwrap()
            .insert(dir_a_inst_a.clone(), Ok(3 * 3_600_000 + 180_000));
        ui.set_log_text(SharedString::default());
        queried.lock().unwrap().clear();
        emitter.emit("game-exit", mc::launch::GameExit { code: 0, stopped: true });
        wait_until(
            &ui,
            |u| !u.get_log_text().is_empty(),
            Duration::from_secs(5),
            "早退事件未完成刷新",
        );
        assert_eq!(*LAST_EXIT.lock().unwrap(), Some(0));
        assert!(!ui.get_game_running());
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 3小时3分钟");
        assert_eq!(queried.lock().unwrap().as_slice(), std::slice::from_ref(&dir_a_inst_a));
        ui.set_launching(false);

        clear_sel(&ui);
        ui.set_log_text(SharedString::default());
        queried.lock().unwrap().clear();
        emitter.emit("game-exit", mc::launch::GameExit { code: 0, stopped: true });
        wait_until(
            &ui,
            |u| !u.get_log_text().is_empty(),
            Duration::from_secs(5),
            "未选择状态下的退出事件未完成处理",
        );
        assert_eq!(ui.get_sel_playtime().as_str(), "");
        assert!(queried.lock().unwrap().is_empty());

        // 5e. 旧退出事件已排队但新启动请求先到：不得清除新会话或写入 LAST_EXIT。
        ui.invoke_select_version("InstA".into());
        ui.set_game_running(true);
        ui.set_game_time("02:34".into());
        ui.set_log_text(SharedString::default());
        *LAST_EXIT.lock().unwrap() = None;
        queried.lock().unwrap().clear();
        emitter.emit("game-exit", mc::launch::GameExit { code: 1, stopped: false });
        let next = next_launch_request();
        let new_emitter = make_emitter(ui.as_weak(), next);
        new_emitter.emit("game-log", mc::launch::GameLog { line: "new-generation-marker".into() });
        wait_until(&ui, |u| u.get_log_text().as_str().contains("new-generation-marker"),
            Duration::from_secs(5), "新代次事件未完成处理");
        assert!(ui.get_game_running());
        assert_eq!(ui.get_game_time().as_str(), "02:34");
        assert_eq!(*LAST_EXIT.lock().unwrap(), None);
        assert!(queried.lock().unwrap().is_empty(), "迟到退出事件不得刷新新会话");
        // 当前代次的退出仍完整执行。
        new_emitter.emit("game-exit", mc::launch::GameExit { code: 0, stopped: true });
        wait_until(&ui, |u| !u.get_game_running(), Duration::from_secs(5), "当前代次退出未完成");
        assert_eq!(*LAST_EXIT.lock().unwrap(), Some(0));

        // ===== 6. 改名后重扫并选中，按新目录路径自动刷新 =====
        mc::install::rename_version("InstA", "InstARenamed").unwrap();
        ledger
            .lock()
            .unwrap()
            .insert(dir_a_renamed.clone(), Ok(3 * 3_600_000 + 180_000));
        queried.lock().unwrap().clear();
        {
            let mut s = state.borrow_mut();
            rescan_into(&ui, &mut s);
        }
        ui.invoke_select_version("InstARenamed".into());
        assert_eq!(ui.get_sel_name().as_str(), "InstARenamed");
        assert_eq!(ui.get_sel_playtime().as_str(), "累计游玩 3小时3分钟");
        assert_eq!(queried.lock().unwrap().last(), Some(&dir_a_renamed));

        // ===== 7. 清除测试 hook，直连核心 crate::mc::install::playtime::total_ms =====
        set_test_playtime_hook(None);
        if paths::root() == launcher_dir {
            ui.invoke_select_version("InstB".into());
            assert_eq!(
                ui.get_sel_playtime().as_str(),
                "累计游玩 0分钟",
                "无账本文件时核心 total_ms 应视为零"
            );
            let ledger_path = launcher_dir.join("playtime.json");
            std::fs::write(&ledger_path, b"{not-valid-json").unwrap();
            ui.invoke_select_version("InstB".into());
            assert_eq!(
                ui.get_sel_playtime().as_str(),
                "累计游玩 —",
                "账本损坏时应显示不可读占位符 —"
            );
            let _ = std::fs::remove_file(&ledger_path);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolved_skin_variant_prefers_configured_over_pixels() {
        let mut classic_rgba = vec![0u8; 64 * 64 * 4];
        for px in classic_rgba.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[200, 150, 100, 255]);
        }
        let classic = skin::Skin {
            width: 64,
            height: 64,
            rgba: classic_rgba,
        };
        assert_eq!(classic.variant(), "classic");
        assert_eq!(resolved_skin_variant(Some(&classic), "slim"), "slim");
        assert_eq!(skin_model_text(Some(&classic), "SLIM"), "Slim");
        assert_eq!(resolved_skin_variant(Some(&classic), ""), "classic");
        assert_eq!(skin_model_text(Some(&classic), ""), "Classic");

        let mut slim_rgba = vec![0u8; 64 * 64 * 4];
        for y in 0..64u32 {
            for x in 0..64u32 {
                let a = if (54..56).contains(&x) && (20..32).contains(&y) {
                    0
                } else {
                    255
                };
                let o = ((y * 64 + x) * 4) as usize;
                slim_rgba[o..o + 4].copy_from_slice(&[200, 150, 100, a]);
            }
        }
        let slim = skin::Skin {
            width: 64,
            height: 64,
            rgba: slim_rgba,
        };
        assert_eq!(slim.variant(), "slim");
        assert_eq!(resolved_skin_variant(Some(&slim), "classic"), "classic");
        assert_eq!(skin_model_text(Some(&slim), "CLASSIC"), "Classic");
        assert_eq!(resolved_skin_variant(Some(&slim), ""), "slim");
        assert_eq!(skin_model_text(Some(&slim), ""), "Slim");
    }
}

