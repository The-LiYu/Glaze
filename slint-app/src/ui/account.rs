//! 账号：选择、离线登录、微软登录

use crate::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// 设备码登录的代号：关闭弹窗时 +1，旧流程的结果不再回写界面
static MS_GEN: AtomicU64 = AtomicU64::new(0);

/// 注册本页所有回调；ui 与 state 由 main 传入，回调内部各自 clone。
pub fn bind(ui: &AppWindow, _state: Rc<RefCell<AppState>>) {
    // 切换账号
    {
        let u = ui.as_weak();
        ui.on_select_account(move |i| {
            let Some(u) = u.upgrade() else { return };
            let mut cfg = settings::Settings::load();
            if i < 0 || (i as usize) >= cfg.accounts.len() {
                return;
            }
            cfg.selected_account = i as i64;
            if let Err(e) = cfg.save() {
                show_error_brief(&u, format!("保存配置失败：{e}"));
                return;
            }
            refresh_accounts(&u, &cfg);
            let name = cfg.current_account().map(|a| a.name.clone()).unwrap_or_default();
            u.set_toast_text(SharedString::from(format!("已切换到 {name}")));
            u.set_show_toast(true);
        });
    }
    // 添加离线账号
    {
        let u = ui.as_weak();
        ui.on_add_offline(move || {
            let Some(u) = u.upgrade() else { return };
            let name = u.get_new_acc_name().trim().to_string();
            if name.is_empty() {
                u.set_toast_text(SharedString::from("先填一个账号名"));
                u.set_show_toast(true);
                return;
            }
            let mut cfg = settings::Settings::load();
            if cfg.accounts.iter().any(|a| a.name == name) {
                u.set_toast_text(SharedString::from("已有同名账号"));
                u.set_show_toast(true);
                return;
            }
            cfg.accounts.push(settings::Account::offline(&name));
            cfg.selected_account = cfg.accounts.len() as i64 - 1;
            match cfg.save() {
                Ok(_) => {
                    u.set_new_acc_name(SharedString::default());
                    refresh_accounts(&u, &cfg);
                    u.set_toast_text(SharedString::from(format!("已添加离线账号 {name}")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
    // 关闭账号弹窗：连同设备码等待状态一起清掉，下次打开就是初始界面
    {
        let u = ui.as_weak();
        ui.on_close_account(move || {
            let Some(u) = u.upgrade() else { return };
            MS_GEN.fetch_add(1, Ordering::SeqCst);
            u.set_show_account(false);
            u.set_ms_busy(false);
            u.set_ms_code(SharedString::default());
            u.set_ms_uri(SharedString::default());
            u.set_ms_msg(SharedString::default());
        });
    }
    // 微软正版登录（设备码流程，参考 Tauri 版 ms_login_start）
    {
        let u = ui.as_weak();
        ui.on_ms_login(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_ms_busy() {
                u.set_toast_text(SharedString::from("正在等上一次授权，稍等"));
                u.set_show_toast(true);
                return;
            }
            let cfg = settings::Settings::load();
            let client_id = auth::resolve_client_id(&cfg.ms_client_id);
            let gen = MS_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            u.set_ms_busy(true);
            u.set_ms_code(SharedString::default());
            u.set_ms_uri(SharedString::default());
            u.set_ms_msg(SharedString::from("正在向微软申请设备码…"));
            push_log(&u, "[Glaze] 开始微软设备码登录");
            log_info!("开始微软设备码登录");

            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_ms_busy(false);
                                u.set_ms_msg(SharedString::from(format!("无法创建运行时：{e}")));
                            }
                        });
                        return;
                    }
                };
                let res = rt.block_on(async {
                    let code = auth::start_device_code(&client_id).await?;
                    let w2 = weak.clone();
                    let user_code = code.user_code.clone();
                    let uri = code.verification_uri.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = w2.upgrade() {
                            // 拿到码就先替用户复制好，浏览器里直接粘贴
                            if copy_text(&user_code) {
                                u.set_toast_text(SharedString::from("验证码已复制，去浏览器粘贴"));
                                u.set_show_toast(true);
                            }
                            u.set_ms_code(SharedString::from(user_code.as_str()));
                            u.set_ms_uri(SharedString::from(uri.as_str()));
                            u.set_ms_msg(SharedString::from("等待浏览器中完成授权…"));
                        }
                    });
                    let (ms, refresh, exp) =
                        auth::poll_device_token(&client_id, &code.device_code, code.interval, code.expires_in)
                            .await?;
                    let p = auth::login_with_ms(&ms, &refresh, exp).await?;
                    // 正版账号也一样：把 Mojang 上的皮肤拉下来本地存一份，头像才有图
                    let skin = if p.skin_url.is_empty() {
                        None
                    } else {
                        auth::download_png(&p.skin_url).await.ok()
                    };
                    Ok::<(auth::MsProfile, Option<Vec<u8>>), String>((p, skin))
                });

                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    // 弹窗已被关闭：这一轮的结果不再回写
                    if MS_GEN.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    u.set_ms_busy(false);
                    match res {
                        Ok((p, skin)) => {
                            let mut cfg = settings::Settings::load();
                            let mut acc = settings::Account {
                                kind: "microsoft".into(),
                                name: p.name.clone(),
                                uuid: p.uuid.clone(),
                                access_token: p.access_token.clone(),
                                refresh_token: p.refresh_token.clone(),
                                expires_at: p.expires_at,
                                xuid: p.xuid.clone(),
                                skin_path: String::new(),
                                skin_url: p.skin_url.clone(),
                                skin_variant: p.skin_variant.clone(),
                                auth_server: String::new(),
                            };
                            if let Some(png) = &skin {
                                if let Some((path, variant)) = save_synced_skin(&acc, png) {
                                    acc.skin_path = path;
                                    if acc.skin_variant.is_empty() {
                                        acc.skin_variant = variant;
                                    }
                                }
                            }
                            let mut pos = None;
                            for (i, a) in cfg.accounts.iter().enumerate() {
                                if !a.uuid.is_empty() && a.uuid == acc.uuid {
                                    pos = Some(i);
                                    break;
                                }
                            }
                            match pos {
                                Some(i) => {
                                    cfg.accounts[i] = acc.clone();
                                    cfg.selected_account = i as i64;
                                }
                                None => {
                                    cfg.accounts.push(acc.clone());
                                    cfg.selected_account = cfg.accounts.len() as i64 - 1;
                                }
                            }
                            if let Err(e) = cfg.save() {
                                let msg = format!("账号保存失败：{e}");
                                u.set_ms_msg(SharedString::from(msg.as_str()));
                                show_error_brief(&u, msg);
                                return;
                            }
                            refresh_accounts(&u, &cfg);
                            refresh_skin(&u, &cfg);
                            push_log(&u, &format!("[Glaze] 微软登录成功：{}", acc.name));
                            log_info!("微软登录成功：{}", acc.name);
                            u.set_ms_msg(SharedString::from(format!("已登录：{}", acc.name)));
                            u.set_toast_text(SharedString::from(format!("已登录：{}", acc.name)));
                            u.set_show_toast(true);
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] 微软登录失败：{e}"));
                            log_error!("微软登录失败：{e}");
                            u.set_ms_msg(SharedString::from(format!("登录失败：{e}")));
                            show_error_brief(&u, format!("登录失败：{e}"));
                        }
                    }
                });
            });
        });
    }
    // 外置登录（皮肤站）：地址 + 账号密码 → Yggdrasil authenticate
    {
        let u = ui.as_weak();
        ui.on_ygg_login(move || {
            let Some(u) = u.upgrade() else { return };
            if u.get_ygg_busy() {
                return;
            }
            let server = u.get_ygg_server().trim().to_string();
            let user = u.get_ygg_user().trim().to_string();
            let pass = u.get_ygg_pass().to_string();
            if server.is_empty() {
                u.set_ygg_msg(SharedString::from("先填认证服务器地址，例如 https://skin.example.com/api/yggdrasil"));
                return;
            }
            if user.is_empty() || pass.is_empty() {
                u.set_ygg_msg(SharedString::from("邮箱/用户名和密码都要填"));
                return;
            }
            u.set_ygg_busy(true);
            u.set_ygg_msg(SharedString::from("正在连接认证服务器…"));
            // 只记服务器地址，密码永远不落日志
            push_log(&u, &format!("[Glaze] 开始外置登录：{server}"));
            log_info!("开始外置登录：{server}");

            let weak = u.as_weak();
            std::thread::spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(u) = weak.upgrade() {
                                u.set_ygg_busy(false);
                                u.set_ygg_msg(SharedString::from(format!("无法创建运行时：{e}")));
                            }
                        });
                        return;
                    }
                };
                let res = rt.block_on(async {
                    let p = auth::login_yggdrasil(&server, &user, &pass).await?;
                    // 登录成功后顺手把皮肤站上的皮肤拉下来（拿不到就当没有，不阻断登录）
                    let skin = match auth::fetch_ygg_skin(&p.api_root, &p.uuid).await {
                        Ok(s) if !s.skin_url.is_empty() => auth::download_png(&s.skin_url)
                            .await
                            .ok()
                            .map(|png| (png, s.slim)),
                        _ => None,
                    };
                    Ok::<(auth::YggProfile, Option<(Vec<u8>, bool)>), String>((p, skin))
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(u) = weak.upgrade() else { return };
                    u.set_ygg_busy(false);
                    match res {
                        Ok((p, skin)) => {
                            let mut cfg = settings::Settings::load();
                            let mut acc = settings::Account::authlib(
                                &p.name,
                                &p.uuid,
                                &p.access_token,
                                &p.api_root,
                            );
                            // 顺手把皮肤落成本地 png，头像/皮肤页立刻就能用
                            if let Some((png, slim)) = &skin {
                                if let Some((path, _)) = save_synced_skin(&acc, png) {
                                    acc.skin_path = path;
                                    acc.skin_variant = if *slim { "slim" } else { "classic" }.into();
                                }
                            }
                            // 同一认证服务器 + 同一角色 → 覆盖旧记录，避免重复条目
                            let mut pos = None;
                            for (i, a) in cfg.accounts.iter().enumerate() {
                                if a.kind == "authlib"
                                    && a.uuid == acc.uuid
                                    && a.auth_server == acc.auth_server
                                {
                                    pos = Some(i);
                                    break;
                                }
                            }
                            match pos {
                                Some(i) => {
                                    cfg.accounts[i] = acc.clone();
                                    cfg.selected_account = i as i64;
                                }
                                None => {
                                    cfg.accounts.push(acc.clone());
                                    cfg.selected_account = cfg.accounts.len() as i64 - 1;
                                }
                            }
                            if let Err(e) = cfg.save() {
                                let msg = format!("账号保存失败：{e}");
                                u.set_ygg_msg(SharedString::from(msg.as_str()));
                                show_error_brief(&u, msg);
                                return;
                            }
                            refresh_accounts(&u, &cfg);
                            refresh_skin(&u, &cfg);
                            u.set_ygg_pass(SharedString::default());
                            // 登录完成就收起输入弹窗，账号列表里已经能看到新条目
                            u.set_show_ygg(false);
                            let skin_note = if acc.skin_path.is_empty() { "，该角色没设皮肤" } else { "，皮肤已同步" };
                            u.set_ygg_msg(SharedString::from(format!(
                                "已登录：{}（{}）{}",
                                acc.name, acc.auth_server, skin_note
                            )));
                            push_log(&u, &format!("[Glaze] 外置登录成功：{} @ {}", acc.name, acc.auth_server));
                            log_info!("外置登录成功：{} @ {}", acc.name, acc.auth_server);
                            u.set_toast_text(SharedString::from(format!("已登录：{}", acc.name)));
                            u.set_show_toast(true);
                        }
                        Err(e) => {
                            push_log(&u, &format!("[Glaze] 外置登录失败：{e}"));
                            log_error!("外置登录失败：{e}");
                            u.set_ygg_msg(SharedString::from(format!("登录失败：{e}")));
                            show_error_brief(&u, format!("外置登录失败：{e}"));
                        }
                    }
                });
            });
        });
    }
    // 复制文本（微软验证码）
    {
        let u = ui.as_weak();
        ui.on_copy_text(move |text| {
            let Some(u) = u.upgrade() else { return };
            let ok = copy_text(text.as_str());
            u.set_toast_text(SharedString::from(if ok {
                "已复制到剪贴板"
            } else {
                "复制失败，请手动选中复制"
            }));
            u.set_show_toast(true);
        });
    }
    // 打开微软授权页
    {
        let u = ui.as_weak();
        ui.on_open_ms_url(move || {
            let Some(u) = u.upgrade() else { return };
            let url = u.get_ms_uri().to_string();
            open_url(&url);
        });
    }
    // 删除账号（弹窗里确认后执行）
    {
        let u = ui.as_weak();
        ui.on_confirm_acc_del(move || {
            let Some(u) = u.upgrade() else { return };
            let i = u.get_acc_del_index() as usize;
            let mut cfg = settings::Settings::load();
            if i >= cfg.accounts.len() {
                u.set_show_acc_del(false);
                return;
            }
            let removed = cfg.accounts.remove(i).name;
            let len = cfg.accounts.len() as i64;
            let pick = cfg.selected_account;
            if len == 0 {
                cfg.selected_account = 0;
            } else if pick > i as i64 {
                cfg.selected_account = pick - 1;
            } else if pick >= len {
                cfg.selected_account = len - 1;
            }
            u.set_show_acc_del(false);
            match cfg.save() {
                Ok(_) => {
                    refresh_accounts(&u, &cfg);
                    refresh_skin(&u, &cfg);
                    push_log(&u, &format!("[Glaze] 已删除账号 {removed}"));
                    u.set_toast_text(SharedString::from(format!("已删除账号 {removed}")));
                    u.set_show_toast(true);
                }
                Err(e) => {
                    show_error_brief(&u, format!("保存失败：{e}"));
                }
            }
        });
    }
}
