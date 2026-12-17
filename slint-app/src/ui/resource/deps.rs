//! 详情页「补齐前置」：沿必需前置递归解析（去重、防环），把缺的兼容文件批量下载到当前实例。

use crate::prelude::*;
use std::collections::{HashSet, VecDeque};

/// 一个前置项目的定位：数据源 + 项目 id
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DepRef {
    pub src: i32,
    pub id: String,
}

impl DepRef {
    fn key(&self) -> String {
        format!("{}:{}", self.src, self.id.trim().to_ascii_lowercase())
    }
}

/// 前置遍历队列：同一项目只入队一次，遇到环（A → B → A）自动停
pub(crate) struct DepQueue {
    seen: HashSet<String>,
    queue: VecDeque<DepRef>,
}

impl DepQueue {
    pub(crate) fn new(
        seen: impl IntoIterator<Item = DepRef>,
        roots: impl IntoIterator<Item = DepRef>,
    ) -> Self {
        let mut q = Self {
            seen: seen.into_iter().map(|r| r.key()).collect(),
            queue: VecDeque::new(),
        };
        for r in roots {
            q.push(r);
        }
        q
    }

    /// 入队；已经处理过（或正是当前项目/根项目）返回 false
    pub(crate) fn push(&mut self, r: DepRef) -> bool {
        if !self.seen.insert(r.key()) {
            return false;
        }
        self.queue.push_back(r);
        true
    }

    pub(crate) fn pop(&mut self) -> Option<DepRef> {
        self.queue.pop_front()
    }
}

/// Modrinth 项目类型 → 资源页分类
pub(crate) fn mr_cat(project_type: &str) -> i32 {
    match project_type {
        "modpack" => 1,
        "datapack" => 2,
        "resourcepack" => 3,
        "shader" => 4,
        _ => 0,
    }
}

/// CurseForge classId → 资源页分类
pub(crate) fn cf_cat(class_id: Option<u32>) -> i32 {
    match class_id {
        Some(4471) => 1,
        Some(6945) => 2,
        Some(12) => 3,
        Some(6552) => 4,
        _ => 0,
    }
}

/// Modrinth 版本的必需前置项目 id（去重，保持原顺序）
pub(crate) fn mr_required(deps: &[modrinth::Dep]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in deps {
        if d.dependency_type != "required" {
            continue;
        }
        let Some(pid) = d.project_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !out.iter().any(|s| s.eq_ignore_ascii_case(pid)) {
            out.push(pid.to_string());
        }
    }
    out
}

/// CurseForge 文件的必需前置（relationType == 3）mod id
pub(crate) fn cf_required(deps: &[curseforge::Dep]) -> Vec<u64> {
    let mut out: Vec<u64> = Vec::new();
    for d in deps {
        if d.relation_type == 3 && d.mod_id != 0 && !out.contains(&d.mod_id) {
            out.push(d.mod_id);
        }
    }
    out
}

/// 解析出来的一个前置文件
struct DepFile {
    cat: i32,
    filename: String,
    url: String,
    sha1: Option<String>,
    size: u64,
}

struct Plan {
    files: Vec<DepFile>,
    errors: Vec<String>,
}

fn last_segment(raw: &str) -> String {
    raw.rsplit(['/', '\\']).next().unwrap_or("").trim().to_string()
}

/// 解析单个前置：确定项目分类、挑兼容文件、把它的必需前置压进队列
async fn resolve_one(
    ua: &str,
    dep: &DepRef,
    mc: &str,
    loader: &str,
    queue: &mut DepQueue,
) -> Result<DepFile, String> {
    if dep.src == 1 {
        let m = curseforge::project(&dep.id)
            .await
            .map_err(|e| format!("CurseForge 项目 {}：{e}", dep.id))?;
        let cat = cf_cat(m.class_id);
        let title = localize::zh_of(&m.slug)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if m.name.is_empty() {
                    dep.id.clone()
                } else {
                    m.name.clone()
                }
            });
        let list = curseforge::files(&dep.id, mc, loader, cat)
            .await
            .map_err(|e| format!("{title}：{e}"))?;
        let Some(file) = list.into_iter().find(|f| !last_segment(&f.file_name).is_empty()) else {
            return Err(format!("{title}：没有适配当前版本/加载器的文件"));
        };
        let filename = last_segment(&file.file_name);
        let mut url = file.download_url.clone().unwrap_or_default();
        if url.trim().is_empty() {
            url = curseforge::download_url(&dep.id, file.id).await.unwrap_or_default();
        }
        if url.trim().is_empty() {
            return Err(format!("{title}：作者未开放直链，请到项目页手动下载"));
        }
        for mid in cf_required(&file.dependencies) {
            queue.push(DepRef { src: 1, id: mid.to_string() });
        }
        let sha1 = file.sha1();
        return Ok(DepFile {
            cat,
            filename,
            url,
            sha1: if sha1.is_empty() { None } else { Some(sha1) },
            size: file.file_length,
        });
    }

    let project = modrinth::project(ua, &dep.id)
        .await
        .map_err(|e| format!("Modrinth 项目 {}：{e}", dep.id))?;
    let id = if project.id.is_empty() { dep.id.clone() } else { project.id.clone() };
    let cat = mr_cat(&project.project_type);
    let title = localize::zh_of(&project.slug)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if project.title.is_empty() {
                dep.id.clone()
            } else {
                project.title.clone()
            }
        });
    let list = modrinth::version_list(ua, &id, mc, loader, cat)
        .await
        .map_err(|e| format!("{title}：{e}"))?;
    // 优先正式版，没有再退到任意有文件的版本
    let chosen = list
        .iter()
        .find(|v| v.version_type == "release" && modrinth::file_of(v).is_some())
        .or_else(|| list.iter().find(|v| modrinth::file_of(v).is_some()))
        .ok_or_else(|| format!("{title}：没有适配当前版本/加载器的文件"))?;
    let Some(file) = modrinth::file_of(chosen) else {
        return Err(format!("{title}：没有可下载的文件"));
    };
    let filename = last_segment(&file.filename);
    if filename.is_empty() || file.url.trim().is_empty() {
        return Err(format!("{title}：文件信息不完整"));
    }
    for pid in mr_required(&chosen.dependencies) {
        queue.push(DepRef { src: 0, id: pid });
    }
    let sha1 = file.hashes.get("sha1").cloned().filter(|s| !s.trim().is_empty());
    Ok(DepFile {
        cat,
        filename,
        url: file.url,
        sha1,
        size: file.size,
    })
}

/// 递归解析整棵前置树；单个项目失败只记录错误，不拖垮其它前置
async fn resolve_all(
    ua: &str,
    roots: Vec<DepRef>,
    current: Option<DepRef>,
    mc: &str,
    loader: &str,
    prog: &net::Progress,
) -> Plan {
    let mut queue = DepQueue::new(current, roots);
    let mut files: Vec<DepFile> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut seen_files: Vec<(i32, String)> = Vec::new();
    while let Some(dep) = queue.pop() {
        if prog.cancelled() {
            break;
        }
        match resolve_one(ua, &dep, mc, loader, &mut queue).await {
            Ok(f) => {
                let key = (f.cat, f.filename.to_ascii_lowercase());
                if !seen_files.contains(&key) {
                    seen_files.push(key);
                    files.push(f);
                }
            }
            Err(e) => errors.push(e),
        }
    }
    Plan { files, errors }
}

fn installed_has(names: &[String], filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    !lower.is_empty() && names.iter().any(|n| *n == lower || n.ends_with(&lower))
}

struct Summary {
    downloaded: usize,
    already: usize,
    errors: Vec<String>,
}

pub(crate) fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    let u = ui.as_weak();
    ui.on_res_deps_install(move || {
        let Some(u) = u.upgrade() else { return };
        if u.get_res_dl_busy() {
            u.set_toast_text(SharedString::from("正在下载，等当前任务完成"));
            u.set_show_toast(true);
            return;
        }
        let roots: Vec<DepRef> = {
            let deps = res_deps().lock().unwrap_or_else(|e| e.into_inner());
            deps.iter().map(|d| DepRef { src: d.src, id: d.id.clone() }).collect()
        };
        if roots.is_empty() {
            u.set_toast_text(SharedString::from("当前项目没有必需前置"));
            u.set_show_toast(true);
            return;
        }
        let cfg = settings::Settings::load();
        let (cat, mc, loader, version) = {
            let s = state.borrow();
            (s.res_cat, res_mc_of(&s, s.res_all_mc), res_loader_of(&s), res_version_of(&s))
        };
        let current_id = u.get_res_detail().to_string();
        let current_src = {
            let g = res_detail_cur().lock().unwrap_or_else(|e| e.into_inner());
            match g.as_ref() {
                Some(ResDetail::Cf { .. }) => 1,
                _ => 0,
            }
        };
        let current = if current_id.is_empty() {
            None
        } else {
            Some(DepRef { src: current_src, id: current_id })
        };
        let iso = cfg.version_isolation;
        let ua = modrinth_ua(&cfg);

        u.set_res_dl_busy(true);
        u.set_res_dl_stage(SharedString::from("正在解析前置…"));
        u.set_res_dl_prog(0.0);
        u.set_res_dl_speed(SharedString::from(""));
        let prog = net::Progress::new("补齐前置");
        *res_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(prog.clone());
        let weak = u.as_weak();
        let emitter = make_res_dl_emitter(weak.clone());
        let ver_for_async = version.clone();
        std::thread::spawn(move || {
            let outcome: Result<Summary, String> =
                match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt.block_on(async move {
                        let plan = resolve_all(&ua, roots, current, &mc, &loader, &prog).await;
                        prog.ensure_not_cancelled()?;
                        let mut tasks = Vec::new();
                        let mut downloaded = 0usize;
                        let mut already = 0usize;
                        for f in plan.files {
                            if installed_has(&installed_names(f.cat, &ver_for_async, iso), &f.filename) {
                                already += 1;
                                continue;
                            }
                            let dest = modrinth::dest_dir(f.cat, &ver_for_async, iso).join(&f.filename);
                            let mirror = net::Mirror::new("official", "");
                            tasks.push(net::DlTask::new(&mirror, &f.url, dest, f.sha1, f.size));
                            downloaded += 1;
                        }
                        if !tasks.is_empty() {
                            let n = tasks.len();
                            prog.set_label(&format!("补齐前置（{n} 个）"));
                            net::download_all(Some(emitter), tasks, &prog, 2).await?;
                        }
                        Ok(Summary { downloaded, already, errors: plan.errors })
                    }),
                    Err(e) => Err(format!("无法创建运行时：{e}")),
                };

            let _ = slint::invoke_from_event_loop(move || {
                let Some(u) = weak.upgrade() else { return };
                if let Ok(mut slot) = res_slot().lock() {
                    *slot = None;
                }
                u.set_res_dl_busy(false);
                refresh_installed(cat, &version, iso);
                u.set_res_d_vers(ModelRc::new(VecModel::from(res_ver_items())));
                match outcome {
                    Ok(s) => {
                        let mut parts: Vec<String> = Vec::new();
                        if s.downloaded > 0 {
                            parts.push(format!("已补齐 {} 个前置", s.downloaded));
                        }
                        if s.already > 0 {
                            parts.push(format!("{} 个已存在", s.already));
                        }
                        if !s.errors.is_empty() {
                            parts.push(format!("{} 个未补齐", s.errors.len()));
                        }
                        if parts.is_empty() {
                            parts.push("前置已齐全".to_string());
                        }
                        let msg = parts.join("，");
                        push_log(&u, &format!("[Glaze] {msg}"));
                        for e in &s.errors {
                            push_log(&u, &format!("[Glaze] 前置未补齐：{e}"));
                        }
                        if !s.errors.is_empty() && s.downloaded == 0 {
                            show_error_brief(&u, format!("前置补齐失败：{}", s.errors.join("；")));
                        } else {
                            u.set_toast_text(SharedString::from(msg));
                            u.set_show_toast(true);
                        }
                    }
                    Err(e) if e.contains("取消") => {
                        u.set_toast_text(SharedString::from("已取消补齐前置"));
                        u.set_show_toast(true);
                    }
                    Err(e) => show_error_brief(&u, format!("补齐前置失败：{e}")),
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(src: i32, id: &str) -> DepRef {
        DepRef { src, id: id.to_string() }
    }

    /// 队列去重（大小写不敏感、不同源分开算）且不会重复访问
    #[test]
    fn queue_visits_each_project_once_case_insensitively() {
        let mut q = DepQueue::new(
            vec![dep(0, "self")],
            vec![dep(0, "A"), dep(1, "A")],
        );
        assert!(!q.push(dep(0, "a")));
        assert!(!q.push(dep(0, "SELF")));
        assert!(q.push(dep(0, "B")));
        let mut order = Vec::new();
        while let Some(d) = q.pop() {
            order.push(format!("{}:{}", d.src, d.id));
        }
        assert_eq!(order, vec!["0:A", "1:A", "0:B"]);
    }

    #[test]
    fn required_filters_only_required_and_dedupes() {
        let mr = vec![
            modrinth::Dep {
                project_id: Some("p1".into()),
                dependency_type: "required".into(),
                ..Default::default()
            },
            modrinth::Dep {
                project_id: Some("p2".into()),
                dependency_type: "optional".into(),
                ..Default::default()
            },
            modrinth::Dep {
                project_id: Some("P1".into()),
                dependency_type: "required".into(),
                ..Default::default()
            },
            modrinth::Dep {
                project_id: Some("  ".into()),
                dependency_type: "required".into(),
                ..Default::default()
            },
            modrinth::Dep {
                project_id: Some("p3".into()),
                dependency_type: "required".into(),
                ..Default::default()
            },
        ];
        assert_eq!(mr_required(&mr), vec!["p1", "p3"]);

        let cf = vec![
            curseforge::Dep { mod_id: 10, relation_type: 3 },
            curseforge::Dep { mod_id: 11, relation_type: 2 },
            curseforge::Dep { mod_id: 10, relation_type: 3 },
            curseforge::Dep { mod_id: 0, relation_type: 3 },
            curseforge::Dep { mod_id: 12, relation_type: 3 },
        ];
        assert_eq!(cf_required(&cf), vec![10, 12]);
    }

    #[test]
    fn project_types_map_to_resource_categories() {
        assert_eq!(mr_cat("mod"), 0);
        assert_eq!(mr_cat("modpack"), 1);
        assert_eq!(mr_cat("datapack"), 2);
        assert_eq!(mr_cat("resourcepack"), 3);
        assert_eq!(mr_cat("shader"), 4);
        assert_eq!(mr_cat(""), 0);

        assert_eq!(cf_cat(Some(6)), 0);
        assert_eq!(cf_cat(Some(4471)), 1);
        assert_eq!(cf_cat(Some(6945)), 2);
        assert_eq!(cf_cat(Some(12)), 3);
        assert_eq!(cf_cat(Some(6552)), 4);
        assert_eq!(cf_cat(None), 0);
        assert_eq!(cf_cat(Some(999)), 0);
    }

    #[test]
    fn installed_matching_uses_exact_or_suffix() {
        let names = vec!["fabric-api.jar".to_string(), "[中文] some.jar".to_string()];
        assert!(installed_has(&names, "fabric-api.jar"));
        assert!(installed_has(&names, "FABRIC-API.JAR"));
        assert!(installed_has(&names, "some.jar"));
        assert!(!installed_has(&names, "other.jar"));
        assert!(!installed_has(&names, ""));
    }
}
