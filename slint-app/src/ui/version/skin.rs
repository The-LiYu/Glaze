//! 版本设置页 - skin

use crate::prelude::*;
use slint::Model;

fn clear_local_skin(
    cfg: &mut settings::Settings,
    index: usize,
    dir: &std::path::Path,
    save: impl FnOnce(&settings::Settings) -> Result<(), String>,
) -> Result<(), String> {
    use mc::install::{resource_target::StrictFile, safe_fs};
    let acc = &mut cfg.accounts[index];
    let expected = dir.join(skin_filename(acc));
    let old = std::mem::take(&mut acc.skin_path);
    acc.skin_url.clear();
    acc.skin_variant.clear();
    save(cfg)?;

    // 旧版按角色名存储，无法确定归属时只解除引用。
    if std::path::Path::new(&old) != expected {
        return Ok(());
    }
    let Some(_pins) = safe_fs::local_dir_pins(dir) else { return Ok(()) };
    let Ok(canonical) = expected.canonicalize() else { return Ok(()) };
    if cfg.accounts.iter().any(|other| {
        let path = std::path::Path::new(&other.skin_path);
        !other.skin_path.is_empty() && (safe_fs::same_path(path, &expected)
            || path.canonicalize().is_ok_and(|p| safe_fs::same_path(&p, &canonical)))
    }) {
        return Ok(());
    }
    if let Ok(mut file) = StrictFile::open(&expected, "本地皮肤", None) {
        if let Err(e) = file.remove_at(&expected) {
            crate::log_warn!("已解除皮肤引用，清理缓存失败：{e}");
        }
    }
    Ok(())
}

fn sync_account<'a>(
    accounts: &'a mut [settings::Account],
    original: &settings::Account,
) -> Option<&'a mut settings::Account> {
    accounts.iter_mut().find(|a| {
        a.kind == "authlib" && a.uuid == original.uuid
            && a.auth_server == original.auth_server && a.access_token == original.access_token
    })
}

#[test]
fn sync_tracks_account_across_removal_and_relogin() {
    let a = settings::Account::authlib("same", "1", "token", "server-a");
    let b = settings::Account::authlib("same", "1", "token", "server-b");
    let mut accounts = vec![b.clone(), a.clone(), b];
    accounts.remove(0);
    sync_account(&mut accounts, &a).unwrap().skin_path = "new".into();
    assert_eq!(accounts[0].skin_path, "new");
    accounts[0].access_token = "changed".into();
    assert!(sync_account(&mut accounts, &a).is_none());
    accounts.remove(0);
    assert!(sync_account(&mut accounts, &a).is_none());
}

enum CapeAction {
    Refresh,
    Apply(Option<String>),
}

enum CapeResult {
    List(Vec<auth::CapeEntry>),
    Changed,
}

fn cape_choices(capes: Vec<auth::CapeEntry>) -> (Vec<CapeItem>, i32) {
    // 只有第 0 行代表卸下，缺少 ID 的服务端记录不能当成卸下请求。
    let mut items = vec![CapeItem { id: "".into(), name: "不佩戴披风".into() }];
    let mut active = 0;
    for cape in capes.into_iter().filter(|c| !c.id.trim().is_empty()) {
        if cape.state.eq_ignore_ascii_case("active") {
            active = items.len() as i32;
        }
        let name = match cape.alias.trim() {
            "Migrator" => "迁移者",
            "Vanilla" => "原版",
            "Cherry Blossom" => "樱花",
            "15th Anniversary" => "15 周年纪念",
            "Purple Heart" => "紫色之心",
            "MCC 15th Year" => "MCC 15 周年",
            "Mojang Office" => "Mojang 办公室",
            "" => &cape.id,
            alias => alias,
        };
        items.push(CapeItem { name: name.into(), id: cape.id.into() });
    }
    (items, active)
}

async fn request_capes(
    action: &CapeAction,
    acc: &settings::Account,
    client_id: &str,
    renewed: &mut Option<auth::MsProfile>,
) -> Result<CapeResult, String> {
    let result = if acc.access_token.is_empty() {
        Err(auth::MC_LOGIN_EXPIRED.to_string())
    } else {
        match action {
            CapeAction::Refresh => auth::fetch_profile(&acc.access_token).await.and_then(|p| {
                if p.id != acc.uuid {
                    return Err("档案与当前账号不匹配，请重新登录".into());
                }
                Ok(CapeResult::List(p.capes))
            }),
            CapeAction::Apply(id) => auth::set_active_cape(&acc.access_token, id.as_deref())
                .await.map(|()| CapeResult::Changed),
        }
    };
    if !matches!(&result, Err(e) if e == auth::MC_LOGIN_EXPIRED) || acc.refresh_token.is_empty() {
        return result;
    }
    // 只在登录过期时续签一次。即使后续更换失败，也要保留新的登录凭据。
    let (access, refresh, expiry) = auth::refresh_ms(client_id, &acc.refresh_token)
        .await.map_err(|_| auth::MC_LOGIN_EXPIRED)?;
    let mut profile = auth::login_with_ms(&access, &refresh, expiry).await?;
    if profile.uuid != acc.uuid {
        return Err("续签账号不匹配，请重新登录".into());
    }
    let capes = std::mem::take(&mut profile.capes);
    let profile = renewed.insert(profile);
    match action {
        CapeAction::Refresh => Ok(CapeResult::List(capes)),
        CapeAction::Apply(id) => auth::set_active_cape(&profile.access_token, id.as_deref())
            .await.map(|()| CapeResult::Changed),
    }
}

fn start_cape_action(ui: &AppWindow, action: CapeAction) {
    if ui.get_cape_busy() {
        return;
    }
    let cfg = settings::Settings::load();
    let Some(acc) = cfg.current_account().filter(|a| a.kind == "microsoft").cloned() else {
        return;
    };
    if acc.uuid.is_empty() || ui.get_cape_owner() != acc.uuid.as_str() {
        show_error_brief(ui, "请重新选择正版账号");
        return;
    }
    ui.set_cape_busy(true);
    let client_id = auth::resolve_client_id(&cfg.ms_client_id);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let mut renewed = None;
        let result = tokio::runtime::Builder::new_current_thread().enable_all().build()
            .map_err(|e| format!("无法创建运行时：{e}"))
            .and_then(|rt| rt.block_on(request_capes(&action, &acc, &client_id, &mut renewed)));
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_cape_busy(false);
            let mut cfg = settings::Settings::load();
            // 账号可能已被删除、重登或换序，不能按请求发出时的下标回写。
            let Some(account) = cfg.accounts.iter_mut().find(|a| {
                a.kind == "microsoft" && a.uuid == acc.uuid && a.access_token == acc.access_token
            }) else { return };
            if let Some(p) = renewed {
                account.access_token = p.access_token;
                if !p.refresh_token.is_empty() {
                    account.refresh_token = p.refresh_token;
                }
                account.expires_at = p.expires_at;
                account.xuid = p.xuid;
                if let Err(e) = cfg.save() {
                    show_error_brief(&ui, format!("保存登录信息失败：{e}"));
                }
            }
            if ui.get_cape_owner() != acc.uuid.as_str() {
                return;
            }
            match result {
                Ok(CapeResult::List(capes)) => {
                    let (items, active) = cape_choices(capes);
                    ui.set_cape_items(ModelRc::new(VecModel::from(items)));
                    ui.set_active_cape(active);
                    ui.set_selected_cape(active);
                    ui.set_show_capes(ui.get_page() == 5);
                }
                Ok(CapeResult::Changed) => {
                    let selected = ui.get_selected_cape();
                    ui.set_active_cape(selected);
                    ui.set_show_capes(false);
                    let tip = if selected == 0 { "已卸下披风" } else { "已更换披风" };
                    ui.set_toast_text(tip.into());
                    ui.set_show_toast(true);
                }
                Err(e) => show_error_brief(&ui, e),
            }
        });
    });
}

/// 读取并验证用户选中的本地皮肤 PNG（受限读取 + 完整 PNG 解码校验 + 尺寸校验）。
/// 返回 (原始字节, 自动识别是否为 slim 模型)。
fn load_validated_skin_png(src: &std::path::Path) -> Result<(Vec<u8>, bool), String> {
    let bytes = skin::read_skin_file(src)?;
    let decoded = skin::Skin::decode(&bytes)?;
    if !decoded.is_valid_size() {
        return Err(format!(
            "皮肤必须是 64×64 或 64×32 的 PNG（当前 {}×{}）",
            decoded.width, decoded.height
        ));
    }
    Ok((bytes, decoded.variant() == "slim"))
}

pub(crate) fn bind(ui: &AppWindow, _state: Rc<RefCell<AppState>>) {
    let weak = ui.as_weak();
    ui.on_refresh_capes(move || {
        if let Some(ui) = weak.upgrade() {
            start_cape_action(&ui, CapeAction::Refresh);
        }
    });
    let weak = ui.as_weak();
    ui.on_apply_cape(move || {
        let Some(ui) = weak.upgrade() else { return };
        let selected = ui.get_selected_cape();
        if !ui.get_show_capes() || selected == ui.get_active_cape() {
            return;
        }
        let Some(item) = ui.get_cape_items().row_data(selected as usize) else { return };
        let id = (selected != 0).then(|| item.id.to_string());
        start_cape_action(&ui, CapeAction::Apply(id));
    });
    let pending_skin: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    // 换肤：选 PNG 后弹窗让用户确认/更改模型（Classic / Slim）
    {
        let u = ui.as_weak();
        let pending = pending_skin.clone();
        ui.on_pick_skin(move || {
            let Some(u) = u.upgrade() else { return };
            // 外置账号的皮肤来自皮肤站，本机选图会和服务端不一致，直接挡掉
            let kind = settings::Settings::load()
                .current_account()
                .map(|a| a.kind.clone())
                .unwrap_or_default();
            if kind == "authlib" {
                u.set_toast_text(SharedString::from("外置账号的皮肤请在皮肤站修改"));
                u.set_show_toast(true);
                return;
            }
            let weak = u.as_weak();
            let pending_ui = pending.clone();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .add_filter("PNG 皮肤", &["png"])
                    .pick_file();
                let Some(src) = picked else { return };
                let loaded = load_validated_skin_png(&src);
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    let (bytes, detected_slim) = match loaded {
                        Ok(res) => res,
                        Err(msg) => {
                            u.set_toast_text(SharedString::from(msg));
                            u.set_show_toast(true);
                            return;
                        }
                    };
                    if let Ok(mut guard) = pending_ui.lock() {
                        *guard = Some(bytes);
                    }
                    u.set_skin_model_detected_slim(detected_slim);
                    u.set_skin_model_slim(detected_slim);
                    u.set_show_skin_model(true);
                });
            });
        });
    }
    // 取消皮肤模型选择
    {
        let u = ui.as_weak();
        let pending = pending_skin.clone();
        ui.on_cancel_skin_model(move || {
            if let Ok(mut guard) = pending.lock() {
                *guard = None;
            }
            if let Some(u) = u.upgrade() {
                u.set_show_skin_model(false);
            }
        });
    }
    // 确认皮肤模型：落盘并自动上传（正版）
    {
        let u = ui.as_weak();
        let pending = pending_skin;
        ui.on_confirm_skin_model(move || {
            let Some(u) = u.upgrade() else { return };
            u.set_show_skin_model(false);
            let Some(bytes) = pending.lock().ok().and_then(|mut g| g.take()) else { return };
            let variant = if u.get_skin_model_slim() { "slim" } else { "classic" };
            let mut cfg = settings::Settings::load();
            let idx = cfg.selected_account;
            if idx < 0 || idx as usize >= cfg.accounts.len() {
                u.set_toast_text(SharedString::from("先选一个账号"));
                u.set_show_toast(true);
                return;
            }
            if cfg.accounts[idx as usize].kind == "authlib" {
                u.set_toast_text(SharedString::from("外置账号的皮肤请在皮肤站修改"));
                u.set_show_toast(true);
                return;
            }
            let dir = paths::root().join("skins");
            let _ = std::fs::create_dir_all(&dir);
            let fname = skin_filename(&cfg.accounts[idx as usize]);
            let dst = dir.join(fname);
            if let Err(e) = mc::install::safe_fs::write_atomic(&dst, &bytes) {
                show_error_brief(&u, format!("写入皮肤失败：{e}"));
                return;
            }
            cfg.accounts[idx as usize].skin_path = dst.to_string_lossy().to_string();
            cfg.accounts[idx as usize].skin_url.clear();
            cfg.accounts[idx as usize].skin_variant = variant.to_string();
            match cfg.save() {
                Ok(_) => {
                    refresh_skin(&u, &cfg);
                    // 选完模型确认后自动传，不再单独给上传按钮
                    start_skin_upload(&u, variant);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 对已有本地皮肤一键切换模型（Classic / Slim）
    {
        let u = ui.as_weak();
        ui.on_switch_skin_model(move |target| {
            let Some(u) = u.upgrade() else { return };
            let Some(variant) = normalize_skin_variant(target.as_str()) else { return };
            let mut cfg = settings::Settings::load();
            let idx = cfg.selected_account;
            if idx < 0 || idx as usize >= cfg.accounts.len() {
                return;
            }
            let acc = &cfg.accounts[idx as usize];
            if acc.kind == "authlib" {
                u.set_toast_text(SharedString::from("外置账号的皮肤请在皮肤站修改"));
                u.set_show_toast(true);
                return;
            }
            let local = std::path::PathBuf::from(&acc.skin_path);
            if acc.skin_path.is_empty() || !local.is_file() {
                u.set_toast_text(SharedString::from("还没有本地皮肤，请先选择 PNG"));
                u.set_show_toast(true);
                return;
            }
            let decoded = skin::Skin::decode_file(&local).ok();
            let current = resolved_skin_variant(decoded.as_ref(), &acc.skin_variant);
            if current == variant {
                return;
            }
            let is_ms = acc.kind == "microsoft";
            cfg.accounts[idx as usize].skin_variant = variant.to_string();
            if let Err(e) = cfg.save() {
                show_error_brief(&u, format!("保存失败：{e}"));
                return;
            }
            refresh_skin(&u, &cfg);
            if is_ms {
                start_skin_upload(&u, variant);
            } else {
                let msg = if variant == "slim" {
                    "已切换为纤细（Slim）模型"
                } else {
                    "已切换为经典（Classic）模型"
                };
                u.set_toast_text(SharedString::from(msg));
                u.set_show_toast(true);
            }
        });
    }
    // 外置账号：从皮肤站重新拉一次，省得为了换皮肤再登录一遍
    {
        let u = ui.as_weak();
        ui.on_sync_skin(move || {
            let Some(u) = u.upgrade() else { return };
            let cfg = settings::Settings::load();
            let Some(acc) = cfg.current_account().cloned() else {
                u.set_toast_text(SharedString::from("先选择一个账号"));
                u.set_show_toast(true);
                return;
            };
            if acc.kind != "authlib" {
                return;
            }
            if acc.auth_server.is_empty() || acc.uuid.is_empty() {
                u.set_toast_text(SharedString::from("这个账号没记录皮肤站地址，请重新登录一次"));
                u.set_show_toast(true);
                return;
            }
            u.set_toast_text(SharedString::from("正在从皮肤站同步皮肤…"));
            u.set_show_toast(true);
            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                show_error_brief(&u, format!("无法创建运行时：{e}"));
                            }
                        });
                        return;
                    }
                };
                let res = rt.block_on(async {
                    let s = auth::fetch_ygg_skin(&acc.auth_server, &acc.uuid).await?;
                    if s.skin_url.is_empty() {
                        return Ok::<Option<(Vec<u8>, bool)>, String>(None);
                    }
                    let png = auth::download_png(&s.skin_url).await?;
                    Ok(Some((png, s.slim)))
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    match res {
                        Ok(Some((png, slim))) => {
                            let mut cfg = settings::Settings::load();
                            let Some(a) = sync_account(&mut cfg.accounts, &acc) else {
                                show_error_brief(&u, "账号已移除或重新登录，已取消同步");
                                return;
                            };
                            let Some((path, _)) = save_synced_skin(a, &png) else {
                                show_error_brief(&u, "皮肤图写入失败");
                                return;
                            };
                            a.skin_path = path;
                            a.skin_variant = if slim { "slim" } else { "classic" }.into();
                            if let Err(e) = cfg.save() {
                                show_error_brief(&u, format!("保存账号失败：{e}"));
                                return;
                            }
                            refresh_accounts(&u, &cfg);
                            refresh_skin(&u, &cfg);
                            u.set_toast_text(SharedString::from("皮肤已从皮肤站同步"));
                            u.set_show_toast(true);
                        }
                        Ok(None) => {
                            u.set_toast_text(SharedString::from("皮肤站上这个角色还没有设置皮肤"));
                            u.set_show_toast(true);
                        }
                        Err(e) => {
                            show_error_brief(&u, format!("同步失败：{e}"));
                        }
                    }
                });
            });
        });
    }
    // 换肤：清除
    {
        let u = ui.as_weak();
        ui.on_clear_skin(move || {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            let idx = cfg.selected_account;
            if idx < 0 || idx as usize >= cfg.accounts.len() {
                return;
            }
            if cfg.accounts[idx as usize].kind == "authlib" {
                u.set_toast_text(SharedString::from("外置账号的皮肤请在皮肤站修改"));
                u.set_show_toast(true);
                return;
            }
            match clear_local_skin(&mut cfg, idx as usize, &paths::root().join("skins"), settings::Settings::save) {
                Ok(_) => {
                    refresh_skin(&u, &cfg);
                    u.set_toast_text(SharedString::from("已清除本地皮肤"));
                    u.set_show_toast(true);
                }
                Err(e) => show_error_brief(&u, format!("保存失败：{e}")),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_skin_preserves_shared_legacy_and_unsaved_files() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let mut a = settings::Account::offline("player");
        let owned = dir.join(skin_filename(&a));
        let legacy = dir.join("player.png");
        std::fs::write(&owned, b"owned").unwrap();
        std::fs::write(&legacy, b"legacy").unwrap();
        a.skin_path = owned.to_string_lossy().into_owned();
        let mut cfg = settings::Settings {
            accounts: vec![a.clone(), a.clone()],
            ..Default::default()
        };
        clear_local_skin(&mut cfg, 0, &dir, |_| Ok(())).unwrap();
        assert!(owned.exists());
        cfg.accounts[0].skin_path = legacy.to_string_lossy().into_owned();
        clear_local_skin(&mut cfg, 0, &dir, |_| Ok(())).unwrap();
        assert!(legacy.exists());
        assert!(clear_local_skin(&mut cfg, 1, &dir, |_| Err("保存失败".into())).is_err());
        assert!(owned.exists());
        cfg.accounts[1] = a;
        clear_local_skin(&mut cfg, 1, &dir, |_| Ok(())).unwrap();
        assert!(!owned.exists());
        std::fs::remove_file(legacy).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cape_list_keeps_server_ids_and_selects_active_after_filtering() {
        let capes = serde_json::from_str(r#"[
            {"id":"a","alias":"Cherry Blossom","state":"INACTIVE"},
            {"alias":"broken"},
            {"id":"b","alias":"New Cape","state":"ACTIVE"},
            {"id":"c"}
        ]"#).unwrap();
        let (items, active) = cape_choices(capes);
        assert_eq!(items.len(), 4);
        assert_eq!(items[1].name, "樱花");
        assert_eq!(active, 2);
        assert_eq!(items[2].id, "b");
        assert_eq!(items[2].name, "New Cape");
        assert_eq!(items[3].name, "c");
    }

    #[test]
    fn cape_list_never_equips_first_cape_by_default() {
        for json in ["[]", r#"[{"id":"a","state":"INACTIVE"}]"#] {
            let (items, active) = cape_choices(serde_json::from_str(json).unwrap());
            assert_eq!(active, 0);
            assert!(items[0].id.is_empty());
        }
    }

    #[test]
    fn load_validated_skin_png_accepts_standard_and_rejects_invalid() {
        let dir = crate::util::temp_test_dir("skin-pick-validate");
        let write_png = |name: &str, w: u32, h: u32| {
            let path = dir.join(name);
            let mut bytes = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut bytes, w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                let mut writer = enc.write_header().unwrap();
                writer
                    .write_image_data(&vec![255u8; (w as usize) * (h as usize) * 4])
                    .unwrap();
            }
            std::fs::write(&path, &bytes).unwrap();
            (path, bytes)
        };

        let (p64, b64) = write_png("s64.png", 64, 64);
        assert_eq!(load_validated_skin_png(&p64).unwrap(), (b64, false));

        let (p32, b32) = write_png("s32.png", 64, 32);
        assert_eq!(load_validated_skin_png(&p32).unwrap(), (b32, false));

        let bad_sig = dir.join("bad.png");
        std::fs::write(&bad_sig, b"\x89PNG\r\n\x1a\nnot-a-valid-chunk").unwrap();
        assert!(load_validated_skin_png(&bad_sig).is_err());

        let (oversized, _) = write_png("oversized.png", skin::MAX_SKIN_DIMENSION + 1, 1);
        assert!(load_validated_skin_png(&oversized).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
