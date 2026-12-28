use super::*;
use crate::mc::install::cloning;
use crate::net::Progress;
use std::fs;

fn java_exe_name() -> &'static str {
    if cfg!(windows) {
        "java.exe"
    } else {
        "java"
    }
}


fn local_kind(path: &Path) -> Option<(bool, bool)> {
    let _pins = local_dir_pins(path.parent()?)?;
    crate::mc::modpack::missing::validate_segment(path.file_name()?.to_str()?).ok()?;
    match fs::symlink_metadata(path) {
        Ok(meta) if !cloning::is_reparse(&meta) && !meta.file_type().is_symlink() =>
            Some((meta.is_dir(), meta.is_dir() || meta.is_file())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some((false, false)),
        _ => None,
    }
}

fn is_plain_file(path: &Path) -> bool {
    local_kind(path) == Some((false, true))
}

fn safe_release_major(exe: &Path, prog: &Progress) -> Option<u32> {
    let bin = exe.parent()?;
    let _pins = local_dir_pins(bin)?;
    if !is_plain_file(exe) { return None; }
    let release = bin.parent()?.join("release");
    if !is_plain_file(&release) { return None; }
    if prog.cancelled() { return None; }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).share_mode(FILE_SHARE_READ);
    }
    let file = opts.open(&release).ok()?;
    let meta = file.metadata().ok()?;
    let (_, links) = cloning::file_identity_links(&file).ok()?;
    if !meta.is_file() || cloning::is_reparse(&meta) || links != 1 || meta.len() > 64 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    use std::io::Read as _;
    file.take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 64 * 1024 || prog.cancelled() { return None; }
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut rows = text.lines().filter_map(|line| line.strip_prefix("JAVA_VERSION="));
    let version = rows.next()?;
    if rows.next().is_some() { return None; }
    crate::java::parse_major(version.trim().trim_matches('"'))
}

pub(super) fn check(
    state: &mut ScanState,
    requirement: Option<(u32, bool)>,
    prog: &Progress,
) -> Result<(), HealthError> {
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    let version = state.target.version.clone();
    let config_rel = format!("versions/{version}/glaze/config.json");
    let mut override_java = false;
    let mut config_damaged = false;

    match super::config::read_instance_override_snapshot(&state.root_path, &version) {
        Ok(None) => {
            state.instance_config = PlanFileSnap { rel: config_rel.clone(), state: PathSnap::Missing };
        }
        Ok(Some((settings, snap))) => {
            state.instance_config = PlanFileSnap { rel: config_rel.clone(), state: PathSnap::Present(snap) };
            override_java = settings.java_path.as_deref().is_some_and(|p| !p.trim().is_empty());
        }
        Err(reason) => {
            config_damaged = true;
            state.instance_config = PlanFileSnap { rel: config_rel.clone(), state: PathSnap::Unsafe };
            state.push_issue(HealthIssue {
                key: if reason.starts_with("实例覆盖配置 JSON 损坏") { "metadata/instance-config/damaged".into() } else { "metadata/instance-config/unreadable".into() },
                group: HealthGroup::Java,
                level: HealthLevel::Warning,
                kind: HealthKind::MetadataUnknown,
                title: title_for(HealthKind::MetadataUnknown).into(),
                files: vec![config_rel],
                evidence: format!("实例覆盖配置无法安全读取：{}", sanitize_text(&reason, 160)),
                advice: "检查实例配置路径、权限、链接与版本".into(),
                action: HealthAction::None,
                bytes: None,
                shared: false,
            });
            state.note_incomplete();
        }
    }
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }

    let required = requirement.map(|(n, _)| n);
    let explicit = requirement.map(|(_, e)| e).unwrap_or(false);
    let req_source = if explicit {
        "版本 JSON 明确声明"
    } else {
        "按版本号推算（仅建议，不是游戏兼容性证明）"
    };
    let manual = state.target.java_path.trim().to_owned();
    let manual_shared = !override_java;
    if !manual.is_empty() {
        let path = std::path::PathBuf::from(&manual);
        let kind = local_kind(&path);
        let (is_dir, exists) = kind.unwrap_or((false, false));
        let files = vec!["配置：java_path".to_string()];
        if !exists {
            state.push_issue(HealthIssue {
                key: "java/manual-path/missing".into(),
                group: HealthGroup::Java,
                level: if kind.is_some() { HealthLevel::Warning } else { HealthLevel::Unknown },
                kind: if kind.is_some() { HealthKind::JavaMissing } else { HealthKind::JavaUnknown },
                title: title_for(if kind.is_some() { HealthKind::JavaMissing } else { HealthKind::JavaUnknown }).into(),
                files,
                evidence: if kind.is_some() { "配置的手动 Java 路径不存在；不代表系统没有 Java".into() } else { "手动 Java 路径不安全、父目录缺失或不可访问；未继续读取".into() },
                advice: "检查 Java 路径设置，或让启动器使用其他候选/运行时".into(),
                action: HealthAction::None,
                bytes: None,
                shared: manual_shared,
            });
        } else {
            let (exe, form) = if is_dir {
                (
                    path.join("bin").join(java_exe_name()),
                    "目录形式",
                )
            } else {
                (path.clone(), "可执行文件形式")
            };
            if !is_plain_file(&exe) {
                state.push_issue(HealthIssue {
                    key: "java/manual-path/no-executable".into(),
                    group: HealthGroup::Java,
                    level: HealthLevel::Warning,
                    kind: HealthKind::JavaMissing,
                    title: title_for(HealthKind::JavaMissing).into(),
                    files,
                    evidence: format!(
                        "配置的手动 Java 路径（{form}）缺少普通可执行文件；该候选不可用，不代表系统没有 Java"
                    ),
                    advice: "检查 Java 路径设置，或改用包含 bin/java 的 Java 目录".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: manual_shared,
                });
            } else {
                match safe_release_major(&exe, prog) {
                    Some(major) => {
                        if let Some(req) = required {
                            if !crate::java::compatible(major, req) {
                                state.push_issue(HealthIssue {
                                    key: "java/manual-path/mismatch".into(),
                                    group: HealthGroup::Java,
                                    level: HealthLevel::Warning,
                                    kind: HealthKind::JavaMismatch,
                                    title: title_for(HealthKind::JavaMismatch).into(),
                                    files,
                                    evidence: format!(
                                        "实例要求 Java {req}（{req_source}）。当前配置候选（{form}）的 release 声明为 Java {major}，不符合启动器选择规则。启动时可能选择其他运行时。"
                                    ),
                                    advice: "检查 Java 路径或安装实例要求的 Java 版本".into(),
                                    action: HealthAction::None,
                                    bytes: None,
                                    shared: manual_shared,
                                });
                            }
                        } else {
                            state.push_issue(HealthIssue {
                                key: "java/requirement-unknown".into(),
                                group: HealthGroup::Java,
                                level: HealthLevel::Unknown,
                                kind: HealthKind::JavaUnknown,
                                title: title_for(HealthKind::JavaUnknown).into(),
                                files,
                                evidence: format!(
                                    "无法确定实例所需的 Java 版本；当前配置候选的 release 声明为 Java {major}，无法判断是否满足要求"
                                ),
                                advice: "修复版本元数据后再检查 Java 要求".into(),
                                action: HealthAction::None,
                                bytes: None,
                                shared: manual_shared,
                            });
                        }
                    }
                    None => {
                        state.push_issue(HealthIssue {
                            key: "java/manual-path/release-unknown".into(),
                            group: HealthGroup::Java,
                            level: HealthLevel::Unknown,
                            kind: HealthKind::JavaUnknown,
                            title: title_for(HealthKind::JavaUnknown).into(),
                            files,
                            evidence: format!(
                                "配置的手动 Java 候选（{form}）文件存在，但没有可读的 release 声明版本；健康检查不执行 Java 探测，无法确认其可执行性或版本"
                            ),
                            advice: "确认该候选是完整 Java 安装（bin/java 的可执行文件与同级 release 文件）".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: manual_shared,
                        });
                    }
                }
            }
        }
    }

    // 固定游戏根内的启动器运行时（只读，不枚举系统目录）
    let runtime_path = state.root_path.join("runtime");
    let runtime_exists = match fs::symlink_metadata(&runtime_path) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            state.push_issue(HealthIssue {
                key: "java/runtime/unreadable".into(),
                group: HealthGroup::Java,
                level: HealthLevel::Unknown,
                kind: HealthKind::JavaUnknown,
                title: title_for(HealthKind::JavaUnknown).into(),
                files: vec!["runtime".into()],
                evidence: format!("无法检查游戏根下的 runtime 目录：{}", sanitize_text(&e.to_string(), 120)),
                advice: "检查 runtime 目录权限".into(),
                action: HealthAction::None,
                bytes: None,
                shared: true,
            });
            false
        }
    };
    if runtime_exists {
        match cloning::open_plain_dir_locked(&runtime_path, "runtime 目录") {
            Err(e) => {
                state.push_issue(HealthIssue {
                    key: "java/runtime/unsafe".into(),
                    group: HealthGroup::Java,
                    level: HealthLevel::Error,
                    kind: HealthKind::UnsafePath,
                    title: title_for(HealthKind::UnsafePath).into(),
                    files: vec!["runtime".into()],
                    evidence: dir_err_message(e),
                    advice: "runtime 目录包含链接或不是普通目录，已跳过检查".into(),
                    action: HealthAction::None,
                    bytes: None,
                    shared: true,
                });
                state.note_incomplete();
            }
            Ok((_handle, _id, _canonical)) => {
                let mut candidates: Vec<(String, Option<u32>, String)> = Vec::new();
                let mut entries: Vec<_> = match fs::read_dir(&runtime_path) {
                    Ok(rd) => rd.flatten().collect(),
                    Err(e) => {
                        state.push_issue(HealthIssue {
                            key: "java/runtime/list-failed".into(),
                            group: HealthGroup::Java,
                            level: HealthLevel::Unknown,
                            kind: HealthKind::JavaUnknown,
                            title: title_for(HealthKind::JavaUnknown).into(),
                            files: vec!["runtime".into()],
                            evidence: format!("读取 runtime 目录失败：{}", sanitize_text(&e.to_string(), 120)),
                            advice: "检查 runtime 目录权限".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: true,
                        });
                        Vec::new()
                    }
                };
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if crate::mc::modpack::missing::validate_segment(&name).is_err() {
                        state.push_issue(HealthIssue {
                            key: format!("java/runtime/unsafe-entry/{}", token12(&name)),
                            group: HealthGroup::Java,
                            level: HealthLevel::Error,
                            kind: HealthKind::UnsafePath,
                            title: title_for(HealthKind::UnsafePath).into(),
                            files: vec![format!("runtime/{}", sanitize_text(&name, 60))],
                            evidence: "runtime 下存在名称不安全的条目，已跳过".into(),
                            advice: "检查 runtime 目录内容".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: true,
                        });
                        continue;
                    }
                    let dir_path = runtime_path.join(&name);
                    let meta = match fs::symlink_metadata(&dir_path) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    if cloning::is_reparse(&meta) || meta.file_type().is_symlink() {
                        state.push_issue(HealthIssue {
                            key: format!("java/runtime/unsafe-entry/{}", token12(&name)),
                            group: HealthGroup::Java,
                            level: HealthLevel::Error,
                            kind: HealthKind::UnsafePath,
                            title: title_for(HealthKind::UnsafePath).into(),
                            files: vec![format!("runtime/{}", sanitize_text(&name, 60))],
                            evidence: "runtime 下存在符号链接、联接点或非普通目录，已跳过".into(),
                            advice: "检查 runtime 目录内容".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: true,
                        });
                        continue;
                    }
                    if !meta.is_dir() {
                        continue;
                    }
                    let exe = dir_path.join("bin").join(java_exe_name());
                    if !is_plain_file(&exe) {
                        continue;
                    }
                    let release_path = dir_path.join("release");
                    if !is_plain_file(&release_path) {
                        candidates.push((name, None, "缺少可读 release 声明".into()));
                        continue;
                    }
                    match safe_release_major(&exe, prog) {
                        Some(major) => candidates.push((name, Some(major), format!("Java {major}"))),
                        None => candidates.push((name, None, "release 声明无法解析".into())),
                    }
                }
                let mut any_compatible = false;
                for (name, major, desc) in &candidates {
                    let Some(major) = major else {
                        continue;
                    };
                    if required.is_some_and(|req| crate::java::compatible(*major, req)) {
                        any_compatible = true;
                        state.push_issue(HealthIssue {
                            key: format!("java/runtime/candidate/{}", token12(name)),
                            group: HealthGroup::Java,
                            level: HealthLevel::Info,
                            kind: HealthKind::JavaUnknown,
                            title: title_for(HealthKind::JavaUnknown).into(),
                            files: vec![format!("runtime/{}", sanitize_text(name, 60))],
                            evidence: format!(
                                "本地受控运行时的 release 声明为 {desc}，符合启动器选择规则；未执行 Java 探测，不证明可执行性"
                            ),
                            advice: "如需确认可执行性，请启动游戏或使用原有 Java 检查入口".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: true,
                        });
                    }
                }
                if let Some(req) = required {
                    let needs_mismatch = !any_compatible && !candidates.is_empty();
                    if needs_mismatch {
                        let listed = candidates
                            .iter()
                            .map(|(name, _, desc)| format!("{}（{desc}）", sanitize_text(name, 40)))
                            .collect::<Vec<_>>()
                            .join("、");
                        let has_known_version = candidates.iter().any(|(_, m, _)| m.is_some());
                        if !has_known_version {
                            state.push_issue(HealthIssue {
                                key: "java/runtime/release-unknown".into(),
                                group: HealthGroup::Java,
                                level: HealthLevel::Unknown,
                                kind: HealthKind::JavaUnknown,
                                title: title_for(HealthKind::JavaUnknown).into(),
                                files: vec!["runtime".into()],
                                evidence: format!(
                                    "固定游戏根 runtime 下存在候选目录，但没有可读的 release 声明版本，无法判断是否满足实例要求 Java {req}（{req_source}）：{}",
                                    sanitize_text(&listed, 200)
                                ),
                                advice: "确认运行时目录包含 bin/java 与可读的 release 文件；健康检查不执行 Java".into(),
                                action: HealthAction::None,
                                bytes: None,
                                shared: true,
                            });
                        } else {
                        state.push_issue(HealthIssue {
                            key: "java/runtime/mismatch".into(),
                            group: HealthGroup::Java,
                            level: HealthLevel::Warning,
                            kind: HealthKind::JavaMismatch,
                            title: title_for(HealthKind::JavaMismatch).into(),
                            files: vec!["runtime".into()],
                            evidence: format!(
                                "实例要求 Java {req}（{req_source}）。固定游戏根 runtime 下没有符合启动器选择规则的 release 声明候选：{}",
                                sanitize_text(&listed, 200)
                            ),
                            advice: "启动时可能自动获取运行时；如需本地运行时可检查 runtime 目录".into(),
                            action: HealthAction::None,
                            bytes: None,
                            shared: true,
                        });
                        }
                    }
                } else if candidates.is_empty() && manual.is_empty() {
                    state.push_issue(HealthIssue {
                        key: "java/runtime/no-candidates".into(),
                        group: HealthGroup::Java,
                        level: HealthLevel::Unknown,
                        kind: HealthKind::JavaUnknown,
                        title: title_for(HealthKind::JavaUnknown).into(),
                        files: vec!["runtime".into()],
                        evidence: "固定游戏根 runtime 目录存在，但未找到带可读 release 的运行时；未配置手动 Java 路径，启动器可能从系统检测或自动获取运行时".into(),
                        advice: "如需检查某个 Java，请在设置中指定 Java 路径或启动器运行时后重新检查".into(),
                        action: HealthAction::None,
                        bytes: None,
                        shared: true,
                    });
                }
            }
        }
    } else if manual.is_empty() {
        state.push_issue(HealthIssue {
            key: "java/no-local-candidate".into(),
            group: HealthGroup::Java,
            level: HealthLevel::Unknown,
            kind: HealthKind::JavaUnknown,
            title: title_for(HealthKind::JavaUnknown).into(),
            files: vec![
                "配置：java_path".to_string(),
                "runtime".to_string(),
            ],
            evidence: "未配置手动 Java 路径，固定游戏根 runtime 目录不存在；健康检查不枚举系统 PATH、注册表或其他安装目录，无法确认可用 Java（启动器可能在启动时检测或自动获取运行时）".into(),
            advice: "如需检查某个 Java，请在设置中指定 Java 路径后重新检查".into(),
            action: HealthAction::None,
            bytes: None,
            shared: false,
        });
    } else if !config_damaged {
        // 手动候选已单独诊断；本地运行时也不存在时补一条系统 Java 未检查说明
        state.push_issue(HealthIssue {
            key: "java/runtime/absent".into(),
            group: HealthGroup::Java,
            level: HealthLevel::Unknown,
            kind: HealthKind::JavaUnknown,
            title: title_for(HealthKind::JavaUnknown).into(),
            files: vec!["runtime".into()],
            evidence: "固定游戏根 runtime 目录不存在；健康检查不枚举系统 Java，无法确认启动器最终选择的运行时".into(),
            advice: "启动时启动器可能从系统检测或自动获取运行时".into(),
            action: HealthAction::None,
            bytes: None,
            shared: true,
        });
    }
    if prog.cancelled() {
        return Err(HealthError::Cancelled);
    }
    Ok(())
}
