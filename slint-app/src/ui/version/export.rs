//! 导出整合包面板：盘点实例、切勾选、跑导出线程
//!
//! 面板只是壳，真正的打包在 `mc::export`；这里负责把界面上的勾选翻成
//! `Options`，再把 `net::Progress` 的字节进度折算成百分比推回界面。

use crate::mc::export as ex;
use crate::mc::manifest;
use crate::prelude::*;
use slint::Model;

/// 面板打开时扫出来的清单（勾选变化后重算摘要要用）
static SURVEY: OnceLock<Mutex<Option<ex::Survey>>> = OnceLock::new();
fn survey_slot() -> &'static Mutex<Option<ex::Survey>> {
    SURVEY.get_or_init(|| Mutex::new(None))
}

/// 正在跑的导出进度
static PROG: OnceLock<Mutex<Option<net::Progress>>> = OnceLock::new();
fn prog_slot() -> &'static Mutex<Option<net::Progress>> {
    PROG.get_or_init(|| Mutex::new(None))
}

/// 上一次导出的落盘位置（「打开所在文件夹」用）
static OUT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
fn out_slot() -> &'static Mutex<Option<PathBuf>> {
    OUT.get_or_init(|| Mutex::new(None))
}

/// 导出线程还在不在跑：进度监控线程靠它退出
static EXPORTING: AtomicBool = AtomicBool::new(false);

/// 当前选中的版本名（目录名即版本名）
fn current(state: &Rc<RefCell<AppState>>) -> Option<String> {
    let s = state.borrow();
    let i = s.sel?;
    s.versions.get(i).map(|v| v.name.clone())
}

fn toast(u: &AppWindow, text: &str) {
    u.set_toast_text(SharedString::from(text));
    u.set_show_toast(true);
}

fn items_of(list: &[ex::Item]) -> Vec<ExportItem> {
    list.iter()
        .map(|i| ExportItem {
            name: SharedString::from(i.name.as_str()),
            size: SharedString::from(human_size(i.bytes)),
            checked: true,
        })
        .collect()
}

fn checked_count(items: &ModelRc<ExportItem>) -> usize {
    items.iter().filter(|i| i.checked).count()
}

/// 勾选变化后刷新各组的摘要文字
fn refresh(ui: &AppWindow) {
    let sv = {
        let g = survey_slot().lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            Some(s) => s.clone(),
            None => return,
        }
    };
    ui.set_exp_mods_sub(SharedString::from(if ui.get_exp_mods() {
        format!("{} 个 MOD · {}", sv.mods.len(), human_size(sv.mods_bytes()))
    } else {
        "已取消勾选".to_string()
    }));
    let packs_n = checked_count(&ui.get_exp_pack_items());
    ui.set_exp_packs_sub(SharedString::from(if ui.get_exp_packs() {
        format!("{packs_n} 个资源包")
    } else {
        "已取消勾选".to_string()
    }));
    let shaders_n = checked_count(&ui.get_exp_shader_items());
    ui.set_exp_shaders_sub(SharedString::from(if ui.get_exp_shaders() {
        format!("{shaders_n} 个光影包")
    } else {
        "已取消勾选".to_string()
    }));
    ui.set_exp_shots_sub(SharedString::from(format!("{} 张截图", sv.screenshots.len())));
    ui.set_exp_saves_sub(SharedString::from(format!("{} 个存档", sv.saves.len())));
}

/// 翻转一个资源包 / 光影包的具体文件
fn flip_file(ui: &AppWindow, shader: bool, idx: usize) {
    let model = if shader { ui.get_exp_shader_items() } else { ui.get_exp_pack_items() };
    let mut list: Vec<ExportItem> = model
        .iter()
        .map(|i| ExportItem { name: i.name.clone(), size: i.size.clone(), checked: i.checked })
        .collect();
    if let Some(item) = list.get_mut(idx) {
        item.checked = !item.checked;
    }
    let m = ModelRc::new(VecModel::from(list));
    if shader {
        ui.set_exp_shader_items(m);
    } else {
        ui.set_exp_pack_items(m);
    }
}

pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    // 打开面板：扫实例，填默认名称与清单
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_open_export(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u)
                .or_else(|| crate::ui::resource::context_busy(&u).then(|| "资源下载进行中，暂不可导出整合包".into()))
            {
                toast(&u, &msg);
                return;
            }
            let Some(id) = current(&st) else {
                toast(&u, "先在左边选一个版本");
                return;
            };
            let sv = ex::survey(&id);
            {
                let mut g = survey_slot().lock().unwrap_or_else(|e| e.into_inner());
                *g = Some(sv.clone());
            }
            u.set_exp_ver_name(SharedString::from(id.as_str()));
            u.set_exp_name(SharedString::from(if sv.pack_name.is_empty() {
                id.as_str()
            } else {
                sv.pack_name.as_str()
            }));
            u.set_exp_ver(SharedString::from(if sv.pack_version.is_empty() {
                "1.0.0"
            } else {
                sv.pack_version.as_str()
            }));
            let loader = crate::util::loader_label(&sv.loader_kind);
            u.set_exp_mc_text(SharedString::from(if sv.mc.is_empty() {
                "原版".to_string()
            } else if sv.loader_kind.is_empty() {
                format!("正式版 {}", sv.mc)
            } else {
                format!("正式版 {}，{} {}", sv.mc, loader, sv.loader_ver)
            }));
            u.set_exp_pack_items(ModelRc::new(VecModel::from(items_of(&sv.packs))));
            u.set_exp_shader_items(ModelRc::new(VecModel::from(items_of(&sv.shaders))));
            u.set_exp_has_options(sv.has_options);
            u.set_exp_has_personal(sv.has_personal);
            u.set_exp_has_config(sv.has_config);
            u.set_exp_has_servers(sv.has_servers);
            // 默认勾选：游戏本体、Mod、Mod 设置、资源包、光影、光影设置、附带启动器
            u.set_exp_game(true);
            u.set_exp_game_opt(sv.has_options);
            u.set_exp_game_personal(false);
            u.set_exp_mods(!sv.mods.is_empty());
            u.set_exp_mod_cfg(sv.has_config);
            u.set_exp_packs(!sv.packs.is_empty());
            u.set_exp_shaders(!sv.shaders.is_empty());
            u.set_exp_shader_cfg(!sv.shader_cfg.is_empty() || !sv.shaders.is_empty());
            u.set_exp_shots(false);
            u.set_exp_schem(false);
            u.set_exp_saves(false);
            u.set_exp_servers(false);
            u.set_exp_launcher(true);
            u.set_exp_bundle(false);
            u.set_exp_note(SharedString::default());
            u.set_exp_busy(false);
            u.set_exp_percent(0);
            u.set_exp_prog_label(SharedString::default());
            u.set_exp_open(true);
            refresh(&u);
        });
    }
    // 勾选翻转：标志位与具体文件都走同一个 key
    {
        let u = ui.as_weak();
        ui.on_exp_toggle(move |key| {
            let Some(u) = u.upgrade() else { return };
            let key = key.to_string();
            match key.as_str() {
                "game_body" => u.set_exp_game(!u.get_exp_game()),
                "game_opt" => u.set_exp_game_opt(!u.get_exp_game_opt()),
                "game_personal" => u.set_exp_game_personal(!u.get_exp_game_personal()),
                "mods" => u.set_exp_mods(!u.get_exp_mods()),
                "mod_cfg" => u.set_exp_mod_cfg(!u.get_exp_mod_cfg()),
                "packs" => u.set_exp_packs(!u.get_exp_packs()),
                "shaders" => u.set_exp_shaders(!u.get_exp_shaders()),
                "shader_cfg" => u.set_exp_shader_cfg(!u.get_exp_shader_cfg()),
                "shots" => u.set_exp_shots(!u.get_exp_shots()),
                "schem" => u.set_exp_schem(!u.get_exp_schem()),
                "saves" => u.set_exp_saves(!u.get_exp_saves()),
                "servers" => u.set_exp_servers(!u.get_exp_servers()),
                "launcher" => u.set_exp_launcher(!u.get_exp_launcher()),
                "bundle" => u.set_exp_bundle(!u.get_exp_bundle()),
                _ => {
                    if let Some(rest) = key.strip_prefix("pack:") {
                        if let Ok(i) = rest.parse::<usize>() {
                            flip_file(&u, false, i);
                        }
                    } else if let Some(rest) = key.strip_prefix("shader:") {
                        if let Ok(i) = rest.parse::<usize>() {
                            flip_file(&u, true, i);
                        }
                    }
                }
            }
            refresh(&u);
        });
    }
    // 开始导出
    {
        let u = ui.as_weak();
        let st = state.clone();
        ui.on_exp_start(move || {
            let Some(u) = u.upgrade() else { return };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u)
                .or_else(|| crate::ui::resource::context_busy(&u).then(|| "资源下载进行中，暂不可导出整合包".into()))
            {
                toast(&u, &msg);
                return;
            }
            if u.get_exp_busy() {
                return;
            }
            let Some(id) = current(&st) else { return };
            let name = u.get_exp_name().to_string();
            let ver = u.get_exp_ver().to_string();
            if name.trim().is_empty() {
                toast(&u, "整合包名称不能为空");
                return;
            }
            // 带启动器时是「外层 zip + 内层 mrpack」，后缀跟勾选走，免得对话框骗人
            let with_launcher = u.get_exp_launcher();
            let resources_only = !u.get_exp_game();
            let ext = if with_launcher { "zip" } else { "mrpack" };
            let file_name = format!(
                "{}-{}.{ext}",
                name.trim(),
                if ver.trim().is_empty() { "1.0.0" } else { ver.trim() }
            );
            let dialog = rfd::FileDialog::new()
                .set_title(if resources_only { "保存纯资源包（仅供手动解压）" } else if with_launcher { "保存整合包（含启动器）" } else { "保存整合包" })
                .set_file_name(&file_name);
            let dialog = if with_launcher {
                dialog.add_filter("压缩包（含 Glaze 启动器）", &["zip"])
            } else if resources_only {
                dialog.add_filter("纯资源包（手动解压）", &["mrpack"])
            } else {
                dialog.add_filter("Modrinth 整合包", &["mrpack"])
            };
            let Some(out) = dialog.save_file() else {
                return;
            };
            if let Some(msg) = crate::ui::mods::bisect::busy_message_if_busy(&u)
                .or_else(|| crate::ui::resource::context_busy(&u).then(|| "资源下载进行中，暂不可导出整合包".into()))
            {
                toast(&u, &msg);
                return;
            }
            let pack_only = if u.get_exp_packs() {
                Some(
                    u.get_exp_pack_items()
                        .iter()
                        .filter(|i| i.checked)
                        .map(|i| i.name.to_string())
                        .collect::<Vec<_>>(),
                )
            } else {
                None
            };
            let shader_only = if u.get_exp_shaders() {
                Some(
                    u.get_exp_shader_items()
                        .iter()
                        .filter(|i| i.checked)
                        .map(|i| i.name.to_string())
                        .collect::<Vec<_>>(),
                )
            } else {
                None
            };
            let opts = ex::Options {
                name: name.trim().to_string(),
                version: if ver.trim().is_empty() { "1.0.0".into() } else { ver.trim().into() },
                summary: String::new(),
                game_body: !resources_only,
                game_options: u.get_exp_game_opt(),
                game_personal: u.get_exp_game_personal(),
                mods: u.get_exp_mods(),
                mod_cfg: u.get_exp_mod_cfg(),
                packs: u.get_exp_packs(),
                pack_only,
                pack_cfg: false,
                shaders: u.get_exp_shaders(),
                shader_cfg: u.get_exp_shader_cfg(),
                shader_only,
                screenshots: u.get_exp_shots(),
                schematics: u.get_exp_schem(),
                saves: u.get_exp_saves(),
                servers: u.get_exp_servers(),
                launcher: with_launcher,
                bundle: u.get_exp_bundle(),
                out,
            };

            let prog = net::Progress::new("正在准备导出…");
            {
                let mut g = prog_slot().lock().unwrap_or_else(|e| e.into_inner());
                *g = Some(prog.clone());
            }
            EXPORTING.store(true, Ordering::Relaxed);
            u.set_exp_busy(true);
            u.set_exp_percent(0);
            u.set_exp_prog_label(SharedString::from("正在准备导出…"));

            // 进度监控：每 180ms 把字节进度折算成百分比
            {
                let weak = u.as_weak();
                let p = prog.clone();
                std::thread::spawn(move || {
                    while EXPORTING.load(Ordering::Relaxed) {
                        let done = p.bytes_done.load(Ordering::Relaxed);
                        let total = p.bytes_total.load(Ordering::Relaxed);
                        let pct = done
                            .saturating_mul(100)
                            .checked_div(total)
                            .map(|v| v.min(100) as i32)
                            .unwrap_or(0);
                        let label = p.snapshot(0).label;
                        let w = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(u) = w.upgrade() else { return };
                            u.set_exp_percent(pct);
                            u.set_exp_prog_label(SharedString::from(label));
                        });
                        std::thread::sleep(Duration::from_millis(180));
                    }
                });
            }

            // 真正的打包线程
            {
                let weak = u.as_weak();
                let prog2 = prog.clone();
                std::thread::spawn(move || {
                    let mf = manifest::load(&id).unwrap_or_default();
                    let dir = ex::instance_dir(&id);
                    let res = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        Ok(rt) => rt.block_on(ex::run_at(&dir, &mf, &opts, &prog2)),
                        Err(e) => Err(format!("初始化异步运行时失败：{e}")),
                    };
                    EXPORTING.store(false, Ordering::Relaxed);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(u) = weak.upgrade() else { return };
                        u.set_exp_busy(false);
                        u.set_exp_percent(100);
                        match res {
                            Ok(rep) => {
                                {
                                    let mut g = out_slot().lock().unwrap_or_else(|e| e.into_inner());
                                    *g = Some(rep.path.clone());
                                }
                                if resources_only {
                                    u.set_exp_note(format!("纯资源包 · {} · {} 个文件 · 仅供手动解压",
                                        human_size(rep.bytes), rep.bundled).into());
                                    toast(&u, "已导出纯资源包，请手动解压 .mrpack 中的 overrides 目录");
                                } else {
                                    u.set_exp_note(SharedString::from(format!(
                                        "已导出 · {} · 下载型 {} 个 / 打包 {} 个",
                                        human_size(rep.bytes),
                                        rep.files,
                                        rep.bundled
                                    )));
                                    toast(&u, "整合包已导出");
                                }
                            }
                            Err(e) => {
                                u.set_exp_note(SharedString::from(format!("导出失败：{e}")));
                                toast(&u, &format!("导出失败：{e}"));
                            }
                        }
                    });
                });
            }
        });
    }
    // 取消导出
    {
        ui.on_exp_cancel(|| {
            if let Some(p) = prog_slot().lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                p.cancel.store(true, Ordering::Relaxed);
            }
        });
    }
    // 关闭面板（导出中不让关，避免误以为中断）
    {
        let u = ui.as_weak();
        ui.on_exp_close(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_exp_busy() {
                return;
            }
            u.set_exp_open(false);
        });
    }
    // 打开导出文件所在目录
    {
        ui.on_exp_open_dir(|| {
            let path = out_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(p) = path {
                if let Some(dir) = p.parent() {
                    open_path(dir, false);
                }
            }
        });
    }
}
