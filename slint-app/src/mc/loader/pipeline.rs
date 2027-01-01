//! loader 的子模块：pipeline

use super::*;

/// 原版 json 是 installer / 合并的前提；缺了就先按原 id 装一份原版。
///
/// 底座归属由调用者在补齐文件前记录，与修复结果无关。
pub(crate) async fn ensure_vanilla(
    app: Option<&Emitter>,
    settings: &Settings,
    mc: &str,
    prog: &Progress,
    owned: bool,
) -> Result<(), String> {
    crate::install_log::stage("原版底座");
    install::safe_fs::validate_segment(mc)?;
    let versions = paths::versions_dir();
    let json = install::safe_fs::install_path(&versions, &format!("{mc}/{mc}.json"))?;
    let jar = install::safe_fs::install_path(&versions, &format!("{mc}/{mc}.jar"))?;
    let mut restored = false;
    if json.exists() && jar.exists() {
        install::validate_local_install(&install::read_local_version(mc)?, mc)?;
        // json 与 jar 在，但共享目录可能被清过（例如手动删了 .minecraft）：只补 json/jar
        // 是不够的，库和资源还缺着，装出来的实例一启动就 ClassNotFound。这里先做个完整性判断。
        if install::missing_files(mc) == 0 {
            return Ok(());
        }
    } else {
        // 上次合并安装后移出的底座，从缓存里恢复：json / jar 有缓存，libraries 与 assets 本该在共享目录
        let cache = vanilla_cache_dir(mc);
        let cached_json = cache.join(format!("{mc}.json"));
        let cached_jar = cache.join(format!("{mc}.jar"));
        let dir = paths::versions_dir().join(mc);
        if !json.exists() && !jar.exists()
            && crate::cache::safe_target(&cached_json) && crate::cache::safe_target(&cached_jar)
            && cached_json.exists() && cached_jar.exists()
        {
            prog.set_label(&format!("恢复原版 {mc}"));
            std::fs::create_dir_all(&dir).map_err(|e| format!("创建原版目录失败：{e}"))?;
            install::safe_fs::copy_atomic(&cached_json, &json, false).map_err(|e| format!("还原原版 json 失败：{e}"))?;
            install::safe_fs::copy_atomic(&cached_jar, &jar, false).map_err(|e| format!("还原原版 jar 失败：{e}"))?;
            crate::cache::touch(&cached_jar);
            restored = true;
        }
    }

    // 库 / 资源缺了就按原版完整装一遍（已存在的文件会被 sha1 校验后跳过，不会重下）
    if json.exists() && jar.exists() {
        if restored {
            install::validate_local_install(&install::read_local_version(mc)?, mc)?;
            if install::missing_files(mc) == 0 {
                return Ok(());
            }
        }
        prog.set_label(&format!("补齐原版 {mc} 的依赖库与资源"));
        install::install_base(app, settings, mc, prog, owned).await?;
        let _ = write_vanilla_cache(mc);
        return Ok(());
    }

    prog.set_label(&format!("先安装原版 {mc}"));
    install::install_base(app, settings, mc, prog, owned).await?;
    if !json.exists() {
        return Err(format!("原版 {mc} 的 json 仍不存在，加载器无法安装"));
    }
    let _ = write_vanilla_cache(mc);
    Ok(())
}

pub(crate) fn vanilla_cache_dir(mc: &str) -> PathBuf {
    paths::cache_dir().join("vanilla").join(mc)
}

pub(crate) fn installer_usable(path: &Path) -> bool {
    std::fs::File::open(path).ok()
        .and_then(|file| zip::ZipArchive::new(file).ok())
        .is_some_and(|mut archive| archive.by_name("install_profile.json").is_ok())
}

/// 把底座的原版 json 与客户端 jar 留一份在缓存里（失败不影响安装）
pub(crate) fn write_vanilla_cache(mc: &str) -> Option<()> {
    let dir = vanilla_cache_dir(mc);
    if !crate::cache::safe_target(&dir.join(format!("{mc}.json")))
        || !crate::cache::safe_target(&dir.join(format!("{mc}.jar")))
    {
        return None;
    }
    std::fs::create_dir_all(&dir).ok()?;
    let src_dir = paths::versions_dir().join(mc);
    install::safe_fs::copy_atomic(&src_dir.join(format!("{mc}.json")), &dir.join(format!("{mc}.json")), true).ok()?;
    install::safe_fs::copy_atomic(&src_dir.join(format!("{mc}.jar")), &dir.join(format!("{mc}.jar")), true).ok()?;
    crate::cache::touch(&dir.join(format!("{mc}.jar")));
    Some(())
}

/// 把原版客户端 jar 复制进实例目录，命名成 `<实例名>.jar`。
///
/// Forge 1.20.1 的 bootstrap 用 `ignoreList` 里的 `${version_name}.jar` 把游戏本体排除在
/// 自动生成的模块之外；如果 classpath 里还是 `1.20.1.jar`，同一个包会以 `_1._20._1` 和
/// `minecraft` 两个模块出现，启动直接撞 `module.ResolutionException`。PCL 的实例也是这个结构。
pub(crate) fn copy_client_jar(name: &str, mc: &str) -> Result<manifest::ManifestFile, String> {
    let src = paths::versions_dir().join(mc).join(format!("{mc}.jar"));
    let dst = paths::versions_dir().join(name).join(format!("{name}.jar"));
    if !src.exists() {
        return Err(format!("原版客户端 jar 不存在：{}", src.display()));
    }
    if !dst.exists() {
        install::safe_fs::copy_atomic(&src, &dst, false).map_err(|e| format!("复制客户端 jar 失败：{e}"))?;
    }
    let size = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
    Ok(manifest::ManifestFile {
        path: manifest::rel_path(&dst),
        sha1: String::new(),
        size,
    })
}

// ---------------------------------------------------------------- Fabric / Quilt
pub(crate) async fn prepare_profile(settings: &Settings, kind: Kind, mc: &str, ver: &str) -> Result<VersionJson, String> {
    let mirror = Mirror::from_settings(settings);
    let base = match kind {
        Kind::Fabric => FABRIC_META,
        Kind::Quilt => QUILT_META,
        _ => return Err(format!("{} 不走 profile 接口", kind.label())),
    };
    let url = format!("{base}/{mc}/{ver}/profile/json");
    net::get_json(&mirror, &url).await
}

pub(crate) async fn install_profile(
    app: Option<&Emitter>,
    settings: &Settings,
    kind: Kind,
    mc: &str,
    version_and_name: (&str, &str),
    prog: &Progress,
    mut json: VersionJson,
) -> Result<(), String> {
    let (ver, name) = version_and_name;
    let mirror = Mirror::from_settings(settings);
    prog.ensure_not_cancelled()?;
    json.id = name.to_string();
    json.inherits_from = Some(mc.to_string());

    let dir = paths::versions_dir().join(name);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建实例目录失败：{e}"))?;
    let json_path = dir.join(format!("{name}.json"));
    let bytes = serde_json::to_vec_pretty(&json).map_err(|e| e.to_string())?;
    install::safe_fs::write_atomic(&json_path, &bytes)
        .map_err(|e| format!("写入版本 json 失败：{e}"))?;

    // 加载器自己的库（原版的库由 ensure_vanilla 负责）
    let features: HashMap<String, bool> = HashMap::new();
    let mut tasks: Vec<DlTask> = Vec::new();
    let mut files: Vec<manifest::ManifestFile> = vec![copy_client_jar(name, mc)?];
    for lib in &json.libraries {
        if !rules_allow(&lib.rules, &features) {
            continue;
        }
        let Some(art) = lib.artifact() else { continue };
        let rel = install::validate_library_rel_path(lib, &art)?;
        let abs = install::safe_fs::install_path(&paths::libraries_dir(), &rel)?;
        files.push(manifest::ManifestFile {
            path: manifest::rel_path(&abs),
            sha1: art.sha1.clone().unwrap_or_default(),
            size: art.size.unwrap_or(0),
        });
        // 加载器库始终保留官方与 BMCLAPI 两个地址：官方 maven 慢或不可达时自动切镜像
        tasks.push(DlTask::loader(
            &mirror,
            &art.url,
            abs,
            art.sha1.clone(),
            art.size.unwrap_or(0),
        ));
    }
    crate::install_log::stage("下载加载器库");
    prog.set_label(&format!("下载 {} 依赖库", kind.label()));
    let threads = settings.download_threads.max(1) as usize;
    net::download_all(app.cloned(), tasks, prog, threads).await?;

    crate::install_log::stage("收尾/写清单");
    write_manifest(name, kind, ver, mc, files)
}

/// Forge / NeoForge 共用：下载 installer → 在游戏根跑 `--installClient` → 归位成实例。
///
/// 两者的产物目录名不一样（Forge 是 `<mc>-forge-<ver>`，NeoForge 是 `neoforge-<ver>`，
/// 1.20.1 的 NeoForge 又退回 `<mc>-forge-<ver>`），所以不硬猜：跑之前给 `versions/`
/// 拍个快照，跑完取「新出现的、名字里带 forge 的目录」。
pub(crate) async fn prepare_forgelike(
    settings: &Settings,
    kind: Kind,
    mc: &str,
    ver: &str,
    prog: &Progress,
) -> Result<PathBuf, String> {
    // 安装器的库下载按用户设置走（选官方就官方，选镜像就镜像），另一个源自动作备用
    let mirror = Mirror::loader_mirror(settings);
    let label = kind.label();
    prog.ensure_not_cancelled()?;

    // 1. installer
    let (installer_name, url) = match kind {
        Kind::NeoForge => {
            let (package, _) = neoforge_package(mc);
            (
                format!("{package}-{ver}-installer.jar"),
                format!("{NEOFORGE_MAVEN}/{package}/{ver}/{package}-{ver}-installer.jar"),
            )
        }
        _ => (
            format!("forge-{mc}-{ver}-installer.jar"),
            format!(
                "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{ver}/forge-{mc}-{ver}-installer.jar"
            ),
        ),
    };
    install::safe_fs::validate_segment(&installer_name)?;
    let installer = paths::cache_dir().join("loaders").join(&installer_name);
    if !crate::cache::safe_target(&installer) {
        return Err("安装器缓存路径不安全，请检查缓存目录".into());
    }
    let sha1 = net::maven_sha1(&url).await?;
    if sha1.is_none() && kind != Kind::NeoForge {
        return Err("官方未提供 Forge 安装器 SHA-1".into());
    }
    prog.ensure_not_cancelled()?;
    let usable = sha1.as_ref().is_some_and(|expected| {
        installer_usable(&installer) && net::sha1_of(&installer).as_ref() == Some(expected)
    });
    if !usable {
        crate::install_log::stage("下载安装器");
        prog.set_label(&format!("下载 {label} 安装器"));
        // installer jar 的 profile 里没有 size，先探一下总大小（知道大小才能预分配、分段）；
        // 镜像和官方两个地址并发探，谁先报出来用谁
        let target = if sha1.is_none() || installer.exists() {
            installer.with_extension("jar.repair")
        } else {
            installer.clone()
        };
        for suffix in ["", ".part", ".v2.part", ".v2.part.meta", ".v2.part.meta.new"] {
            let mut path = target.as_os_str().to_owned();
            path.push(suffix);
            if !crate::cache::safe_target(Path::new(&path)) {
                return Err("安装器下载缓存路径不安全，请检查缓存目录".into());
            }
        }
        // 没有官方摘要时不能按长度复用上次留下的修复文件。
        if target != installer && target.exists() && (sha1.is_none() || !installer_usable(&target)) {
            tokio::fs::remove_file(&target).await
                .map_err(|e| format!("清理损坏安装器临时文件失败：{e}"))?;
        }
        let mut task = if let Some(hash) = &sha1 {
            DlTask::loader(&mirror, &url, target.clone(), Some(hash.clone()), 0)
        } else {
            DlTask::new(&Mirror::new("official", ""), &url, target.clone(), None, 0)
        };
        if settings.download_engine == "v1" {
            let mut probe_urls = vec![task.url.clone()];
            if let Some(alt) = &task.alt_url {
                probe_urls.push(alt.clone());
            }
            task.size = net::probe_size(&probe_urls).await;
        }
        // 之前这里固定传 1 线程，v2 的全局连接上限就变成了 1，慢的时候也没法拆段
        let threads = settings.download_threads.max(1) as usize;
        net::download_all(None, vec![task], prog, threads).await?;
        prog.ensure_not_cancelled()?;
        if sha1.as_ref().is_some_and(|expected| net::sha1_of(&target).as_ref() != Some(expected)) {
            return Err(format!("{label} 安装器校验失败"));
        }
        if !installer_usable(&target) {
            return Err(format!("{label} 安装器文件损坏，无法读取安装描述"));
        }
        if target != installer {
            tokio::fs::rename(&target, &installer).await
                .map_err(|e| format!("替换安装器失败：{e}"))?;
        }
    }

    crate::cache::touch(&installer);
    Ok(installer)
}

/// 优先使用安装器声明的产物名，避免从其他进程新建的版本中猜测。
pub(crate) fn installer_output_id(installer: &Path, kind: Kind, mc: &str, ver: &str) -> String {
    let declared = || -> Option<String> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(installer).ok()?).ok()?;
        let profile: serde_json::Value =
            serde_json::from_str(&read_profile_text(zip.by_name("install_profile.json").ok()?).ok()?).ok()?;
        let path = profile["json"].as_str().unwrap_or("version.json").trim_start_matches('/');
        if let Ok(entry) = zip.by_name(path) {
            if let Ok(version) = serde_json::from_str::<serde_json::Value>(&read_profile_text(entry).ok()?) {
                if let Some(id) = version["id"].as_str() {
                    return Some(id.to_owned());
                }
            }
        }
        profile["versionInfo"]["id"].as_str().or_else(|| profile["version"].as_str()).map(str::to_owned)
    };
    declared().unwrap_or_else(|| match kind {
        Kind::NeoForge => format!("neoforge-{ver}"),
        _ => format!("{mc}-forge-{ver}"),
    })
}

pub(crate) async fn install_forgelike(
    app: Option<&Emitter>,
    settings: &Settings,
    kind: Kind,
    mc: &str,
    version_and_name: (&str, &str),
    prog: &Progress,
    output: (PathBuf, String, &mut install::CreatedDir),
) -> Result<(), String> {
    let (installer, produced, created) = output;
    let (ver, name) = version_and_name;
    let mirror = Mirror::loader_mirror(settings);
    let game = paths::game_dir();
    let label = kind.label();
    prog.ensure_not_cancelled()?;

    // 2. Java（installer 与里面跑的 processor 用同一份）
    let merged = install::load_merged(mc)?;
    let required = merged.required_java();
    let component = merged
        .java_version
        .as_ref()
        .map(|j| j.component.clone())
        .unwrap_or_default();
    crate::install_log::stage("准备 Java");
    prog.set_label(&format!("准备 Java {required}"));
    let java = crate::java::ensure(app, settings, required, &component, prog).await?;
    let java_version = crate::java::version_of(&java).unwrap_or_else(|| "不可获取".to_string());
    crate::install_log::java(&java.to_string_lossy(), &java_version);

    // 3. 先把安装器自己要下的库并发拉下来（它会一个个串行下，冷装时这一段最慢）。
    //    失败不致命：安装器跑起来后会自己补，只是慢一点。
    crate::install_log::stage("预取安装器库");
    prefetch_installer_libs(app, settings, &installer, &mirror, prog, label).await?;
    prog.ensure_not_cancelled()?;
    // 安装器还会自己直连 Mojang 下一个原版 client jar（20 多 MB，国内几百 KB/s）。
    // 用镜像链路先备好同一个文件，安装器随后直接命中校验跳过。
    crate::install_log::stage("预取原版 jar");
    if let Err(e) = seed_client_jar(app, settings, &merged, mc, &installer, &mirror, prog).await {
        crate::log_warn!("[loader] 原版 jar 预置跳过：{e}");
    }

    // 4. 跑安装器：临时占用 launcher_profiles.json，出错也会还原
    let versions_dir = paths::versions_dir();
    // 安装器没有可靠的细分进度；未知耗时的处理阶段用不确定动画，不伪造百分比。
    prog.begin_batch();
    let guard = ProfileGuard::new(&game)?;
    crate::install_log::stage("运行安装器");
    prog.set_label(&format!("运行 {label} 安装器"));
    let mirror_arg = Mirror::loader_mirror_arg(settings);
    let first = run_installer_async(&java, &installer, &game, &mirror_arg, prog, label).await;
    drop(guard);
    if prog.cancelled() {
        // 安装器是被我们杀掉的，它已经往 versions/ 里塞了半成品，先清掉再退出。
        // 安装器日志留着当现场证据（进程树已经结束，这时候删是安全的，但没有删的理由）。
        crate::install_log::mark_cancelled();
        crate::install_log::warn("安装器已取消");
        return Err("已取消".into());
    }
    let mut run = match first {
        Ok(r) => {
            crate::install_log::installer_exit(r.exit_code, r.ok);
            if !r.ok {
                crate::install_log::warn(&format!(
                    "{label} 安装器第 1 次运行未成功（退出码={}）",
                    r.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "未知".to_string())
                ));
            }
            r
        }
        Err(e) => {
            crate::install_log::error(&format!("安装器失败：{e}"));
            return Err(e);
        }
    };
    // 网络抖动时安装器会因个别库超时直接判失败；清掉半截文件后再来，最多两次
    let mut attempt = 0;
    while !run.ok && attempt < 2 {
        if prog.cancelled() {
            break;
        }
        attempt += 1;
        prog.set_label(&format!("{label} 安装器失败，清理中间文件后重试（第 {attempt} 次）"));
        crate::install_log::info(&format!("安装器失败，准备第 {attempt} 次重试"));
        let removed = drop_broken_inputs(&game, &installer);
        if removed == 0 {
            break;
        }
        crate::install_log::info(&format!("失败重试前清理损坏输入 {removed} 个"));
        tokio::time::sleep(Duration::from_secs(2)).await;
        let guard = ProfileGuard::new(&game)?;
        let retry = run_installer_async(&java, &installer, &game, &mirror_arg, prog, label).await;
        drop(guard);
        if prog.cancelled() {
            crate::install_log::mark_cancelled();
            crate::install_log::warn("安装器已取消");
            return Err("已取消".into());
        }
        match retry {
            Ok(r) => {
                crate::install_log::installer_exit(r.exit_code, r.ok);
                if !r.ok {
                    crate::install_log::warn(&format!(
                        "{label} 安装器第 {attempt} 次重试未成功（退出码={}）",
                        r.exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "未知".to_string())
                    ));
                }
                run = r;
            }
            Err(e) => {
                crate::install_log::error(&format!("安装器失败：{e}"));
                return Err(e);
            }
        }
    }
    if prog.cancelled() {
        crate::install_log::mark_cancelled();
        crate::install_log::warn("安装器已取消");
        return Err("已取消".into());
    }
    if !run.ok {
        // 本次留下的半成品会挡住下次安装
        let tail = run.tail.join("\n");
        crate::install_log::error(&format!(
            "安装器失败：退出码={} 输出={tail}",
            run.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "未知".to_string())
        ));
        // 失败时保留安装器日志，错误串里给出路径，方便找现场
        return Err(format!(
            "{label} 安装器没有成功：\n{tail}\n安装器日志：{}",
            installer_log_path(&game, &installer).display()
        ));
    }
    // 装成功了，安装器日志没有诊断价值，删掉
    let _ = std::fs::remove_file(installer_log_path(&game, &installer));
    crate::install_log::stage("收尾/写清单");

    // 只接收启动安装器前独占创建的目录。
    let target = versions_dir.join(name);
    created.relocate(target.clone())?;
    let old_json = target.join(format!("{produced}.json"));
    let new_json = target.join(format!("{name}.json"));
    let text = net::read_metadata_text(&old_json)
        .map_err(|e| format!("读取 {label} 版本 json 失败：{e}"))?;
    let mut value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 {label} 版本 json 失败：{e}"))?;
    value["id"] = serde_json::Value::String(name.to_string());
    let parsed: VersionJson = serde_json::from_str(&text)
        .map_err(|e| format!("解析 {label} 版本描述失败：{e}"))?;
    let bytes = serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?;
    install::safe_fs::write_atomic(&new_json, &bytes)
        .map_err(|e| format!("写入版本 json 失败：{e}"))?;
    if !install::safe_fs::same_path(&old_json, &new_json) {
        let _ = std::fs::remove_file(&old_json);
    }

    // 7. 客户端 jar 也搬进实例（名字必须是 <实例>.jar，见 copy_client_jar 的说明）
    let mut files: Vec<manifest::ManifestFile> = vec![copy_client_jar(name, mc)?];

    // 8. 清单：记加载器自己的库（原版的库已记在原版清单里）
    for lib in &parsed.libraries {
        let Some(art) = lib.artifact() else { continue };
        let rel = install::validate_library_rel_path(lib, &art)?;
        let abs = install::safe_fs::install_path(&paths::libraries_dir(), &rel)?;
        files.push(manifest::ManifestFile {
            path: manifest::rel_path(&abs),
            sha1: art.sha1.unwrap_or_default(),
            size: art.size.unwrap_or(0),
        });
    }
    prog.raise_percent(100.0);
    write_manifest(name, kind, ver, mc, files)
}

