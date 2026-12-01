/* Launcher 前端逻辑：纯原生 JS，无构建步骤 */
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const appWindow = window.__TAURI__.window.getCurrentWindow();

const state = {
  settings: null,
  versions: [],
  remote: [],
  java: [],
  selected: null,
  page: "home",
  filter: "release",
  dlSearch: "",
  homeSearch: "",
  instSearch: "",
  installing: null,
  logLines: [],
  gameExit: null,
  msOpen: false,
  paths: { root: "", game: "", cache: "" },
  ram: { total: 0, auto: 0 },
  installPage: null,
  game: null,
  runTimer: null,
  launchAt: 0,
  taskMode: null,
  pendingRename: null,
  roots: [],
  activeRoot: "",
  heads: [],
};

const $ = (id) => document.getElementById(id);

function fmtBytes(n) {
  if (!n || n < 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(v >= 100 || i === 0 ? 0 : 1)} ${units[i]}`;
}

function fmtDate(s) {
  if (!s) return "—";
  const d = new Date(s);
  if (isNaN(d.getTime())) return s.slice(0, 10);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function toast(msg, kind = "") {
  const box = document.createElement("div");
  box.className = "toast " + kind;
  box.textContent = msg;
  $("toast").appendChild(box);
  setTimeout(() => {
    box.style.transition = "opacity .25s, transform .25s";
    box.style.opacity = "0";
    box.style.transform = "translateX(10px)";
    setTimeout(() => box.remove(), 260);
  }, kind === "error" ? 5200 : 3200);
}

function typeLabel(kind) {
  if (kind === "release") return "正式版";
  if (kind === "snapshot") return "预览版";
  if (kind === "april_fools") return "愚人节版";
  if (kind === "old") return "远古版本";
  return kind || "版本";
}

/* ---------------- 导航 ---------------- */
function switchPage(page) {
  state.page = page;
  const navPage = page === "install" ? "download" : page;
  document.querySelectorAll(".nav-item").forEach((n) => n.classList.toggle("active", n.dataset.page === navPage));
  document.querySelectorAll(".page").forEach((p) => p.classList.toggle("active", p.id === "page-" + page));
  if (page === "download") ensureRemote(true);
  if (page === "resource") renderResourcePage();
  if (page === "instance") renderInstanceList();
  if (page === "setup") syncSetupForm();
}

document.querySelectorAll(".nav-item").forEach((n) => n.addEventListener("click", () => switchPage(n.dataset.page)));

/* ---------------- 账号展示 ---------------- */
function currentAccount() {
  if (!state.settings) return null;
  const i = state.settings.selected_account;
  if (i < 0) return null;
  return state.settings.accounts[i] || null;
}

/* 皮肤头像：把 64×64 皮肤图里第 (8,8) 那块 8×8 的脸放大铺满元素 */
function headCss(url, size) {
  const bg = size * 8;
  return `background-image:url('${url}');background-size:${bg}px ${bg}px;background-position:${-size}px ${-size}px;background-repeat:no-repeat;`;
}

function paintHead(el, url, size) {
  if (url) {
    el.classList.add("skin-head");
    el.textContent = "";
    el.setAttribute("style", headCss(url, size) + `width:${size}px;height:${size}px;`);
  } else {
    el.classList.remove("skin-head");
    el.removeAttribute("style");
  }
}

async function refreshHeads() {
  try {
    state.heads = await invoke("account_heads");
  } catch (e) {
    state.heads = [];
  }
}

function renderAccount() {
  const acc = currentAccount();
  const avatar = $("acc-avatar");
  if (!acc) {
    avatar.textContent = "?";
    avatar.classList.remove("offline");
    paintHead(avatar, "", 40);
    $("acc-name").textContent = "未登录";
    $("acc-sub").textContent = "登录后才能启动游戏";
    if ($("cfg-account-desc")) $("cfg-account-desc").textContent = "未登录";
    return;
  }
  const head = (state.heads || [])[state.settings.selected_account] || "";
  if (head) {
    paintHead(avatar, head, 40);
  } else {
    paintHead(avatar, "", 40);
    avatar.textContent = (acc.name || "?").slice(0, 1).toUpperCase();
  }
  avatar.classList.toggle("offline", acc.kind !== "microsoft");
  $("acc-name").textContent = acc.name;
  const kind = acc.kind === "microsoft" ? "微软正版" : "离线登录";
  const uuidShort = (acc.uuid || "").replace(/-/g, "").slice(0, 8);
  $("acc-sub").textContent = `${kind} · ${uuidShort}`;
  const cfgDesc = $("cfg-account-desc");
  if (cfgDesc) cfgDesc.textContent = `${acc.name}（${kind}）`;
}

/* ---------------- 游戏目录下拉 ---------------- */
function renderRootSelect() {
  const nameEl = $("root-select-name");
  const cur = state.roots.find((r) => r.id === state.activeRoot);
  nameEl.textContent = cur ? (cur.name || cur.path) : "默认";
  nameEl.title = cur ? cur.path : "";

  const menu = $("root-menu");
  menu.innerHTML = "";
  state.roots.forEach((r) => {
    const item = document.createElement("button");
    item.className = "root-item" + (r.id === state.activeRoot ? " active" : "");
    item.title = r.path;
    item.innerHTML = `
      <span class="ri-name">${escapeHtml(r.name || r.path)}</span>
      <span class="ri-count">${r.count ?? 0}</span>`;
    item.addEventListener("click", async (e) => {
      e.stopPropagation();
      closeRootMenu();
      if (r.id !== state.activeRoot) await switchRoot(r.id);
    });
    menu.appendChild(item);
  });
  const manage = document.createElement("button");
  manage.className = "root-item manage";
  manage.textContent = "管理游戏目录…";
  manage.addEventListener("click", (e) => {
    e.stopPropagation();
    closeRootMenu();
    openRootsModal();
  });
  menu.appendChild(manage);
}

function toggleRootMenu() {
  const menu = $("root-menu");
  if (menu.hidden) {
    renderRootSelect();
    menu.hidden = false;
    menu.scrollTop = 0;
    $("root-select").classList.add("open");
  } else {
    closeRootMenu();
  }
}

function closeRootMenu() {
  $("root-menu").hidden = true;
  $("root-select").classList.remove("open");
}

/* ---------------- 主页版本列表 ---------------- */
function renderHomeVersions() {
  const list = $("home-version-list");
  const q = state.homeSearch.trim().toLowerCase();
  const items = state.versions.filter((v) => !q || v.id.toLowerCase().includes(q));
  $("home-version-count").textContent = state.versions.length ? `${state.versions.length}` : "";
  $("foot-versions").textContent = state.versions.length;
  if (!items.length) {
    list.innerHTML = `<div class="empty">${state.versions.length ? "没有匹配的版本" : "这个目录还没有安装版本<br/>去「下载」页装一个吧"}</div>`;
    return;
  }
  list.innerHTML = "";
  items.forEach((v) => {
    const row = document.createElement("div");
    row.className = "vrow" + (state.selected === v.id ? " active" : "");
    row.innerHTML = `
      <div class="vrow-main">
        <span class="vrow-name">${escapeHtml(v.id)}</span>
        <span class="vrow-sub">${escapeHtml(v.loader)}${v.mc_version ? " · " + escapeHtml(v.mc_version) : ""} · Java ${v.java_major}${v.base_id && v.base_id !== v.id ? " · 原名 " + escapeHtml(v.base_id) : ""}</span>
        ${v.note ? `<span class="vrow-note" title="${escapeHtml(v.note)}">${escapeHtml(v.note)}</span>` : ""}
      </div>
      <span class="tag ${v.kind === "release" ? "release" : v.kind === "snapshot" ? "snapshot" : "old"}">${typeLabel(v.kind)}</span>`;
    row.addEventListener("click", () => selectVersion(v.id));
    list.appendChild(row);
  });
}

function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function selectVersion(id) {
  state.selected = id;
  renderHomeVersions();
  renderSelection();
  renderInstanceDetail();
}

function renderSelection() {
  const v = state.versions.find((x) => x.id === state.selected);
  if (!v) {
    $("sel-title").textContent = "未选择版本";
    $("sel-badges").innerHTML = "";
    $("btn-launch").disabled = true;
    $("launch-hint").textContent = state.versions.length ? "选择左侧版本后点击启动" : "先去「下载」页安装一个 Minecraft 版本";
    return;
  }
  $("sel-title").textContent = v.id;
  $("sel-badges").innerHTML = `
    <span class="badge">${escapeHtml(v.loader)}</span>
    <span class="badge plain">${typeLabel(v.kind)}</span>
    ${v.mc_version ? `<span class="badge plain">${escapeHtml(v.mc_version)}</span>` : ""}
    <span class="badge plain">Java ${v.java_major}</span>
    <span class="badge plain">${state.settings?.version_isolation ? "版本隔离" : "共用目录"}</span>`;
  $("btn-launch").disabled = false;
  const acc = currentAccount();
  $("launch-hint").textContent = acc
    ? `以 ${acc.name} 的身份启动 · 目录 ${v.path}`
    : "还没有登录账号，点「切换账号」添加一个";
}

/* ---------------- 下载页 ---------------- */
async function ensureRemote(force) {
  if (state.remote.length && !force) {
    renderDownloadList();
    return;
  }
  $("dl-list").innerHTML = `<div class="empty">正在获取版本列表…</div>`;
  try {
    state.remote = await invoke("fetch_versions", { includeSnapshots: true });
    renderDownloadList();
  } catch (e) {
    $("dl-list").innerHTML = `<div class="empty">获取失败：${escapeHtml(String(e))}</div>`;
  }
}

function renderDownloadList() {
  const q = state.dlSearch.trim().toLowerCase();
  let items = state.remote;
  if (state.filter !== "all") items = items.filter((v) => (v.category || v.kind) === state.filter);
  if (q) items = items.filter((v) => v.id.toLowerCase().includes(q));
  $("dl-count").textContent = items.length ? `${items.length} 个` : "";
  const mirrorName = { official: "官方", bmclapi: "BMCLAPI 镜像", custom: "自定义镜像" }[state.settings?.mirror] || "官方";
  $("dl-mirror-tip").textContent = `下载源：${mirrorName}`;

  if (!items.length) {
    $("dl-list").innerHTML = `<div class="empty">没有匹配的版本</div>`;
    return;
  }
  const frag = document.createDocumentFragment();
  items.slice(0, 2000).forEach((v) => {
    const row = document.createElement("div");
    row.className = "dl-row";
    const busy = state.installing === v.id;
    row.innerHTML = `
      <div class="dl-name">${escapeHtml(v.id)}</div>
      <div class="dl-type">${typeLabel(v.category || v.kind)}</div>
      <div class="dl-time">${fmtDate(v.release_time)}</div>
      <div class="dl-action"></div>`;
    const btn = document.createElement("button");
    btn.className = "ghost-btn";
    btn.textContent = busy ? "安装中…" : "安装";
    btn.disabled = busy;
    if (!busy) btn.addEventListener("click", () => openInstallPage(v));
    row.querySelector(".dl-action").appendChild(btn);
    frag.appendChild(row);
  });
  const list = $("dl-list");
  list.innerHTML = "";
  list.appendChild(frag);
}

/* ---------------- 安装 / 版本名 ---------------- */
function nameTaken(name) {
  return state.versions.some((v) => v.id === name);
}

function suggestName(base) {
  if (!nameTaken(base)) return base;
  for (let i = 2; i < 200; i++) {
    const n = `${base} (${i})`;
    if (!nameTaken(n)) return n;
  }
  return `${base} (${Math.floor(Math.random() * 900) + 100})`;
}

const LOADER_LABEL = { forge: "Forge", neoforge: "NeoForge", fabric: "Fabric", quilt: "Quilt" };
const LOADER_ROWS = ["none", "forge", "neoforge", "fabric", "quilt"];

function openInstallPage(v) {
  state.installPage = { v, kind: "none", ver: "", list: [], listKind: "", loading: false, open: null, edited: false, seq: 0 };
  switchPage("install");
  $("install-instance-name").value = suggestName(v.id);
  $("install-mc-name").textContent = v.id;
  renderInstallPage();
  setTimeout(() => $("install-instance-name").focus(), 60);
}

function renderInstallPage() {
  const p = state.installPage;
  if (!p) return;
  const box = $("install-loaders");
  box.innerHTML = LOADER_ROWS.map((kind) => {
    const sel = p.kind === kind;
    const open = p.open === kind;
    const label = kind === "none" ? "原版" : LOADER_LABEL[kind];
    let stateText;
    if (kind === "none") stateText = sel ? "只装原版" : "不装加载器";
    else if (sel) stateText = `已选 ${p.ver}`;
    else stateText = "可以添加";
    const body = open ? loaderBody(p, kind) : "";
    return `<div class="ldr-row${sel ? " sel" : ""}${open ? " open" : ""}">
      <div class="ldr-head" data-act="head" data-kind="${kind}">
        <span class="ldr-name">${label}</span>
        <span class="ldr-state">${escapeHtml(stateText)}</span>
        ${kind === "none" ? "" : `<span class="ldr-chev">›</span>`}
      </div>
      ${body}
    </div>`;
  }).join("");
  const rootName = currentRootName() || "默认目录";
  $("install-foot-tip").textContent = p.kind === "none"
    ? `原版 ${p.v.id} → 「${rootName}」`
    : `${p.v.id} + ${LOADER_LABEL[p.kind]} ${p.ver || "（选个版本）"} → 「${rootName}」`;
  $("btn-install-start").disabled = p.kind !== "none" && !p.ver;
}

function loaderBody(p, kind) {
  if (p.loading && p.listKind === kind) {
    return `<div class="ldr-body"><div class="ldr-tip">正在获取版本…</div></div>`;
  }
  if (!p.list.length) {
    return `<div class="ldr-body"><div class="ldr-tip">${LOADER_LABEL[kind]} 还没有支持 ${escapeHtml(p.v.id)} 的版本</div></div>`;
  }
  const latest = p.list[0];
  const rest = p.list.slice(1, 400);
  const item = (ver) => `<button class="ldr-item${p.kind === kind && p.ver === ver ? " sel" : ""}" data-act="pick" data-kind="${kind}" data-ver="${escapeHtml(ver)}">${escapeHtml(ver)}</button>`;
  return `<div class="ldr-body">
    <button class="ldr-latest${p.kind === kind && p.ver === latest ? " sel" : ""}" data-act="pick" data-kind="${kind}" data-ver="${escapeHtml(latest)}">
      <span class="ldr-v">${escapeHtml(latest)}</span><span class="ldr-tag">最新版</span>
    </button>
    <div class="ldr-sub">全部版本（${p.list.length}）</div>
    <div class="ldr-items">${rest.map(item).join("")}</div>
  </div>`;
}

async function ensureLoaderList(kind) {
  const p = state.installPage;
  if (!p || kind === "none") return;
  if (p.listKind === kind && p.list.length) return;
  p.listKind = kind;
  p.list = [];
  p.loading = true;
  p.open = kind;
  const seq = ++p.seq;
  renderInstallPage();
  try {
    const list = await invoke("loader_versions", { kind, mc: p.v.id });
    if (!state.installPage || state.installPage !== p || p.seq !== seq) return;
    p.list = list || [];
  } catch (e) {
    if (!state.installPage || p.seq !== seq) return;
    p.list = [];
    toast("获取加载器版本失败：" + e, "error");
  }
  p.loading = false;
  renderInstallPage();
}

function syncInstallName() {
  const p = state.installPage;
  if (!p || p.edited) return;
  if (p.kind !== "none" && !p.ver) return;
  const base = p.kind === "none" ? p.v.id : `${p.v.id}-${LOADER_LABEL[p.kind]}_${p.ver}`;
  $("install-instance-name").value = suggestName(base);
}

async function startInstall() {
  const p = state.installPage;
  if (!p) return;
  if (state.installing) {
    toast("已有安装任务在进行", "error");
    return;
  }
  const name = $("install-instance-name").value.trim();
  if (!name) {
    toast("实例名不能为空", "error");
    $("install-instance-name").focus();
    return;
  }
  if (p.kind !== "none" && !p.ver) {
    toast("先选一个加载器版本", "error");
    return;
  }
  const id = p.v.id;
  const kind = p.kind;
  const ver = p.ver;
  state.installPage = null;
  switchPage("download");
  state.installing = id;
  renderDownloadList();
  showTaskbar(kind === "none" ? `准备安装 ${name}` : `准备安装 ${LOADER_LABEL[kind]} ${ver}`);
  try {
    if (kind === "none") {
      await invoke("install_version", { id, name });
      toast(`${name} 安装完成`, "ok");
    } else {
      const r = await invoke("install_loader", { kind, mc: id, ver, name });
      toast(`${r.name} 安装完成`, "ok");
    }
  } catch (e) {
    if (String(e).includes("已取消")) toast("安装已取消");
    else toast("安装失败：" + e, "error");
  } finally {
    state.installing = null;
    hideTaskbar();
    await refreshVersions();
    renderDownloadList();
  }
}

/* 版本设置页的「重补全」：缺什么补什么 */async function repairVersion(name) {
  if (state.installing) {
    toast("已有任务在进行", "error");
    return;
  }
  state.installing = name;
  showTaskbar(`正在补全 ${name}`);
  try {
    await invoke("repair_version", { name });
    toast(`${name} 已补全`, "ok");
  } catch (e) {
    if (String(e).includes("已取消")) toast("已取消");
    else toast("补全失败：" + e, "error");
  } finally {
    state.installing = null;
    hideTaskbar();
    await refreshVersions();
    renderDownloadList();
  }
}

/* 资源下载页：导入本地 .mrpack */
async function importModpackDialog() {
  if (state.installing) {
    toast("已有任务在进行", "error");
    return;
  }
  const path = await invoke("pick_modpack");
  if (!path) return;
  state.installing = path;
  showTaskbar("读取整合包");
  try {
    const r = await invoke("import_modpack", { path });
    const extra = r.files_missing.length
      ? `\n有 ${r.files_missing.length}/${r.files_total} 个文件没有下载地址（作者未授权分发），清单已写到 glaze\\missing-files.txt：\n${r.files_missing.slice(0, 3).join("\n")}${r.files_missing.length > 3 ? "\n…" : ""}`
      : "";
    toast(`${r.name} 导入完成：${r.mc}${r.loader && r.loader !== "无" ? " · " + r.loader + " " + r.loader_version : ""}，${r.files_ok} 个文件${extra}`, r.files_missing.length ? "" : "ok");
  } catch (e) {
    if (String(e).includes("已取消")) toast("导入已取消");
    else toast("导入失败：" + e, "error");
  } finally {
    state.installing = null;
    hideTaskbar();
    await refreshVersions();
    renderResourcePage();
  }
}
$("btn-import-pack").addEventListener("click", importModpackDialog);

function openRenameDialog(name) {
  state.pendingRename = name;
  $("rename-name").value = name;
  $("rename-hint").textContent = '不能包含 \\ / : * ? " < > | 等字符，也不能和已有版本重名。';
  $("modal-rename").classList.add("show");
  setTimeout(() => {
    const el = $("rename-name");
    el.focus();
    el.select();
  }, 60);
}

async function doRename() {
  const oldName = state.pendingRename;
  const next = $("rename-name").value.trim();
  if (!oldName) return;
  if (!next) {
    $("rename-hint").textContent = "版本名不能为空";
    return;
  }
  if (next === oldName) {
    $("modal-rename").classList.remove("show");
    return;
  }
  try {
    await invoke("rename_version", { name: oldName, newName: next });
    $("modal-rename").classList.remove("show");
    toast(`${oldName} 已重命名为 ${next}`, "ok");
    if (state.selected === oldName) state.selected = next;
    await refreshVersions();
    renderInstanceDetail();
  } catch (e) {
    $("rename-hint").textContent = String(e);
  }
}

/* ---------------- 版本设置 ---------------- */
function renderInstanceList() {
  const list = $("inst-version-list");
  const q = state.instSearch.trim().toLowerCase();
  const items = state.versions.filter((v) => !q || v.id.toLowerCase().includes(q));
  $("inst-count").textContent = state.versions.length ? `${state.versions.length}` : "";
  if (!items.length) {
    list.innerHTML = `<div class="empty">没有已安装版本</div>`;
    return;
  }
  list.innerHTML = "";
  items.forEach((v) => {
    const row = document.createElement("div");
    row.className = "vrow" + (state.selected === v.id ? " active" : "");
    row.innerHTML = `
      <div class="vrow-main">
        <span class="vrow-name">${escapeHtml(v.id)}</span>
        <span class="vrow-sub">${escapeHtml(v.loader)}${v.mc_version ? " · " + escapeHtml(v.mc_version) : ""} · Java ${v.java_major}${v.base_id && v.base_id !== v.id ? " · 原名 " + escapeHtml(v.base_id) : ""}</span>
        ${v.note ? `<span class="vrow-note" title="${escapeHtml(v.note)}">${escapeHtml(v.note)}</span>` : ""}
      </div>`;
    row.addEventListener("click", () => {
      state.selected = v.id;
      renderInstanceList();
      renderHomeVersions();
      renderSelection();
      renderInstanceDetail();
    });
    list.appendChild(row);
  });
}

async function renderInstanceDetail() {
  const box = $("inst-detail");
  const id = state.selected;
  if (!id) {
    box.innerHTML = `<div class="empty">先在左侧选择一个版本</div>`;
    return;
  }
  if (state.page !== "instance" && state.page !== "home") return;
  let d;
  try {
    d = await invoke("version_detail", { id });
  } catch (e) {
    box.innerHTML = `<div class="empty">读取失败：${escapeHtml(String(e))}</div>`;
    return;
  }
  const iso = state.settings?.version_isolation;
  const baseTag = d.base_id && d.base_id !== d.id ? ` · 原版 ${escapeHtml(d.base_id)}` : "";

  const ins = await invoke("get_instance_settings", { id });
  if (!state.javaList) {
    try { state.javaList = await invoke("detect_java"); } catch { state.javaList = []; }
  }
  const g = state.settings || {};
  const memEff = ins.memory_mb ?? (g.auto_memory !== false ? (state.ram?.auto || g.memory_mb || 4096) : (g.memory_mb || 4096));
  const autoEff = ins.auto_memory ?? (g.auto_memory !== false);
  const jvmEff = ins.jvm_args ?? g.jvm_args ?? "";
  const javaEff = ins.java_path ?? "";
  const wEff = ins.width ?? g.width ?? 1280;
  const hEff = ins.height ?? g.height ?? 720;
  const fsEff = ins.fullscreen ?? !!g.fullscreen;
  const ovMem = ins.memory_mb != null || ins.auto_memory != null;
  const ovJava = ins.java_path != null;
  const ovJvm = ins.jvm_args != null;
  const ovWin = ins.width != null || ins.height != null || ins.fullscreen != null;
  const globalMemText = g.auto_memory !== false ? `自动 · ${state.ram?.auto || g.memory_mb || 4096} MB` : `${g.memory_mb || 4096} MB`;
  const javaOptions = `<option value="">自动检测</option>` + (state.javaList || [])
    .map((j) => `<option value="${escapeHtml(j.path)}" ${j.path === javaEff ? "selected" : ""}>Java ${j.major}${j.vendor ? " · " + escapeHtml(j.vendor) : ""} · ${escapeHtml(j.path)}</option>`)
    .join("");
  box.innerHTML = `
    <div class="detail-title">${escapeHtml(d.id)}</div>
    <div class="detail-sub">${escapeHtml(d.loader)} · ${typeLabel(d.kind)}${baseTag} · 安装于 ${escapeHtml(d.path)}</div>
    <dl class="kv">
      <dt>主类</dt><dd>${escapeHtml(d.main_class || "—")}</dd>
      <dt>需要的 Java</dt><dd>Java ${d.java_major}${d.java_component ? "（" + escapeHtml(d.java_component) + "）" : ""}</dd>
      <dt>依赖库</dt><dd>${d.libraries} 个</dd>
      <dt>客户端 jar</dt><dd>${d.has_jar ? "已存在" : '<span style="color:#ffb86b">缺失，点下方「重补全」修复</span>'}</dd>
      <dt>继承自</dt><dd>${escapeHtml(d.inherits_from || "—")}</dd>
      <dt>发布时间</dt><dd>${fmtDate(d.release_time)}</dd>
      ${d.source ? `<dt>来源</dt><dd>${escapeHtml({ vanilla: "原版安装", loader: "加载器安装", modpack: "整合包导入", unknown: "未知" }[d.source] || d.source)}</dd>` : ""}
      ${d.installed_at ? `<dt>安装于</dt><dd>${escapeHtml(d.installed_at.replace("T", " ").replace("Z", " UTC"))}</dd>` : ""}
      <dt>安装清单</dt><dd>${d.manifest_files ? `${d.manifest_files} 个文件 · 资源 ${d.asset_count} 个` : '<span style="color:var(--muted-2)">旧实例，暂无清单</span>'}</dd>
    </dl>
    <div class="section-title">启动设置</div>
    <div class="row-line">
      <div>
        <div class="label">内存${ovMem ? '<span class="ov-tag">本实例</span>' : ""}</div>
        <div class="desc">${ovMem ? (autoEff ? "自动分配" : `固定 ${memEff} MB`) : `跟随全局：${globalMemText}`}</div>
      </div>
      <div class="control">
        <div class="switch ${ovMem ? "on" : ""}" id="i-mem-ov" title="单独设置内存"></div>
        <div class="switch ${autoEff ? "on" : ""}" id="i-mem-auto" title="自动分配"></div>
        <input class="input small" id="i-mem" type="number" min="512" max="65536" step="512" value="${memEff}" ${autoEff || !ovMem ? "disabled" : ""} />
        <span class="unit">MB</span>
      </div>
    </div>
    <div class="row-line">
      <div>
        <div class="label">Java${ovJava ? '<span class="ov-tag">本实例</span>' : ""}</div>
        <div class="desc">${ovJava ? `固定使用：${escapeHtml(javaEff || "自动检测")}` : "跟随全局：自动按版本挑选"}</div>
      </div>
      <div class="control">
        <div class="switch ${ovJava ? "on" : ""}" id="i-java-ov" title="单独指定 Java"></div>
        <select class="input" id="i-java" ${ovJava ? "" : "disabled"}>${javaOptions}</select>
      </div>
    </div>
    <div class="row-line">
      <div>
        <div class="label">JVM 参数${ovJvm ? '<span class="ov-tag">本实例</span>' : ""}</div>
        <div class="desc">${ovJvm ? (jvmEff ? escapeHtml(jvmEff) : "不加额外参数") : "跟随全局"}</div>
      </div>
      <div class="control">
        <div class="switch ${ovJvm ? "on" : ""}" id="i-jvm-ov" title="单独设置 JVM 参数"></div>
        <input class="input wide" id="i-jvm" placeholder="例如 -XX:+UseZGC" value="${escapeHtml(jvmEff)}" ${ovJvm ? "" : "disabled"} />
      </div>
    </div>
    <div class="row-line">
      <div>
        <div class="label">窗口${ovWin ? '<span class="ov-tag">本实例</span>' : ""}</div>
        <div class="desc">${ovWin ? `${wEff} × ${hEff} · ${fsEff ? "全屏" : "窗口"}` : `跟随全局：${g.width || 1280} × ${g.height || 720} · ${g.fullscreen ? "全屏" : "窗口"}`}</div>
      </div>
      <div class="control">
        <div class="switch ${ovWin ? "on" : ""}" id="i-win-ov" title="单独设置窗口"></div>
        <input class="input small" id="i-w" type="number" min="640" value="${wEff}" ${ovWin ? "" : "disabled"} />
        <span class="unit">×</span>
        <input class="input small" id="i-h" type="number" min="360" value="${hEff}" ${ovWin ? "" : "disabled"} />
        <div class="switch ${fsEff ? "on" : ""}" id="i-full" title="全屏" ${ovWin ? "" : 'style="opacity:.4"' }></div>
      </div>
    </div>
    <div class="section-title">描述</div>
    <div class="row-line note-line">
      <div class="note-field">
        <div class="label">版本备注</div>
        <div class="desc">显示在主页与版本列表的版本名下方，和 PCL 的实例备注互通</div>
        <input class="input wide" id="note-input" maxlength="80" value="${escapeHtml((state.versions.find((x) => x.id === d.id) || {}).note || "")}" />
      </div>
      <button class="ghost-btn" id="btn-save-note">保存</button>
    </div>
    <div class="section-title">维护</div>
    <div class="row-line">
      <div><div class="label">重补全 / 修复</div><div class="desc">按 SHA1 逐个校验库、资源与客户端 jar，已完整的文件自动跳过</div></div>
      <button class="ghost-btn" id="btn-repair-version">重补全</button>
    </div>
    <div class="row-line">
      <div><div class="label">重命名</div><div class="desc">只改本地目录名，方便同一个版本装多份、各自带不同的 mods</div></div>
      <button class="ghost-btn" id="btn-rename-version">重命名</button>
    </div>
    <div class="section-title">实例</div>
    <div class="row-line">
      <div><div class="label">版本隔离</div><div class="desc">当前全局设置：${iso ? "已开启" : "已关闭"}，改动在「设置 → 启动」里</div></div>
      <button class="ghost-btn" data-open="version" data-version="${escapeHtml(d.id)}">打开版本目录</button>
    </div>
    <div class="row-line">
      <div><div class="label">启动此版本</div><div class="desc">返回主页启动，或直接点右侧按钮</div></div>
      <button class="primary-btn" id="btn-launch-here" style="height:32px">启动</button>
    </div>
    <div class="section-title">危险操作</div>
    <div class="row-line">
      <div><div class="label">删除版本</div><div class="desc">会删除 versions/${escapeHtml(d.id)} 整个目录</div></div>
      <button class="ghost-btn" id="btn-delete-version" style="color:#ff8f9e">删除</button>
    </div>`;

  box.querySelectorAll("[data-open]").forEach((b) =>
    b.addEventListener("click", () => invoke("open_path", { kind: b.dataset.open, version: b.dataset.version || null }))
  );
  const launchBtn = box.querySelector("#btn-launch-here");
  if (launchBtn) launchBtn.addEventListener("click", () => { switchPage("home"); launch(); });
  const noteInput = box.querySelector("#note-input");
  const noteBtn = box.querySelector("#btn-save-note");
  const saveNote = async () => {
    const val = noteInput.value.trim();
    const cur = state.versions.find((x) => x.id === d.id);
    if (cur && (cur.note || "") === val) { toast("备注没有变化", "ok"); return; }
    try {
      await invoke("set_version_note", { id: d.id, note: val });
      if (cur) cur.note = val;
      renderHomeVersions();
      renderInstanceList();
      toast("备注已保存", "ok");
    } catch (e) {
      toast("保存失败：" + e, "error");
    }
  };
  if (noteBtn) noteBtn.addEventListener("click", saveNote);
  if (noteInput)
    noteInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); saveNote(); }
    });
  const collectIns = () => ({
    schema: 1,
    memory_mb: box.querySelector("#i-mem-ov").classList.contains("on") ? Number(box.querySelector("#i-mem").value || 0) : null,
    auto_memory: box.querySelector("#i-mem-ov").classList.contains("on") ? box.querySelector("#i-mem-auto").classList.contains("on") : null,
    java_path: box.querySelector("#i-java-ov").classList.contains("on") ? box.querySelector("#i-java").value : null,
    jvm_args: box.querySelector("#i-jvm-ov").classList.contains("on") ? box.querySelector("#i-jvm").value : null,
    width: box.querySelector("#i-win-ov").classList.contains("on") ? Number(box.querySelector("#i-w").value || 0) : null,
    height: box.querySelector("#i-win-ov").classList.contains("on") ? Number(box.querySelector("#i-h").value || 0) : null,
    fullscreen: box.querySelector("#i-win-ov").classList.contains("on") ? box.querySelector("#i-full").classList.contains("on") : null,
  });
  const saveIns = async () => {
    const payload = collectIns();
    if (payload.width != null && (!payload.width || !payload.height)) {
      toast("窗口尺寸两个都要填", "error");
      return;
    }
    try {
      await invoke("save_instance_settings", { id: d.id, settings: payload });
      toast("实例设置已保存", "ok");
      await renderInstanceDetail();
    } catch (e) {
      toast("保存失败：" + e, "error");
    }
  };
  ["#i-mem-ov", "#i-mem-auto", "#i-java-ov", "#i-jvm-ov", "#i-win-ov", "#i-full"].forEach((sel) => {
    const el = box.querySelector(sel);
    if (!el) return;
    el.addEventListener("click", () => {
      // 关闭状态下的子开关点一下，等于顺手把这一组打开
      if (sel === "#i-mem-auto" || sel === "#i-full") {
        const host = box.querySelector(sel === "#i-mem-auto" ? "#i-mem-ov" : "#i-win-ov");
        if (host && !host.classList.contains("on")) host.classList.add("on");
      }
      el.classList.toggle("on");
      saveIns();
    });
  });
  ["#i-mem", "#i-java", "#i-jvm", "#i-w", "#i-h"].forEach((sel) => {
    const el = box.querySelector(sel);
    if (!el) return;
    el.addEventListener("change", saveIns);
  });
  const repairBtn = box.querySelector("#btn-repair-version");
  if (repairBtn) repairBtn.addEventListener("click", () => repairVersion(d.id));
  const renameBtn = box.querySelector("#btn-rename-version");
  if (renameBtn) renameBtn.addEventListener("click", () => openRenameDialog(d.id));
  const delBtn = box.querySelector("#btn-delete-version");
  if (delBtn)
    delBtn.addEventListener("click", async () => {
      const ok = await confirmDialog("删除版本", `确定删除 ${d.id}？该操作不可撤销。`);
      if (!ok) return;
      try {
        await invoke("delete_version", { id: d.id });
        toast("已删除 " + d.id, "ok");
        await refreshVersions();
        renderInstanceList();
        renderInstanceDetail();
        renderSelection();
        renderHomeVersions();
      } catch (e) {
        toast("删除失败：" + e, "error");
      }
    });
}

/* ---------------- 资源下载（只做页面，接口待接入） ---------------- */
const RES_CATS = {
  mod: { label: "模组", loader: true, types: ["辅助", "科技", "魔法", "冒险", "装饰", "优化", "库", "世界生成", "服务端"] },
  modpack: { label: "整合包", loader: true, types: ["科技", "魔法", "冒险", "空岛", "休闲", "硬核", "剧情"] },
  datapack: { label: "数据包", loader: false, types: ["合成", "结构", "玩法", "工具", "挑战"] },
  resourcepack: { label: "资源包", loader: false, types: ["写实", "卡通", "简约", "主题", "界面", "音效"] },
  shader: { label: "光影包", loader: false, types: ["写实", "卡通", "性能", "风格化"] },
};
const RES_VERSIONS = ["全部版本", "1.21.4", "1.21.1", "1.20.6", "1.20.1", "1.19.2", "1.18.2", "1.16.5", "1.12.2"];
const RES_LOADERS = ["全部加载器", "Forge", "NeoForge", "Fabric", "Quilt"];
const RES_SOURCES = ["全部来源", "Modrinth", "CurseForge"];

function closeAllDropdowns() {
  document.querySelectorAll(".dd").forEach((d) => {
    d.classList.remove("open");
    const m = d.querySelector(".dd-menu");
    if (m) m.hidden = true;
  });
}

function buildResDropdown(hostId, options, current, onPick) {
  const host = $(hostId);
  host.classList.remove("open");
  host.innerHTML = `
    <button class="dd-btn"><span class="dd-text">${escapeHtml(current)}</span><span class="dd-caret">▾</span></button>
    <div class="dd-menu" hidden>
      ${options.map((o) => `<button class="dd-item${o === current ? " active" : ""}" data-v="${escapeHtml(o)}">${escapeHtml(o)}</button>`).join("")}
    </div>`;
  const btn = host.querySelector(".dd-btn");
  const menu = host.querySelector(".dd-menu");
  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    const wasOpen = !menu.hidden;
    closeAllDropdowns();
    if (!wasOpen) {
      menu.hidden = false;
      host.classList.add("open");
    }
  });
  host.querySelectorAll(".dd-item").forEach((it) =>
    it.addEventListener("click", (e) => {
      e.stopPropagation();
      closeAllDropdowns();
      onPick(it.dataset.v);
    })
  );
}

function renderResourcePage() {
  if (!state.res) state.res = { cat: "mod", q: "", version: "全部版本", loader: "全部加载器", source: "全部来源", type: "全部类型" };
  const r = state.res;
  const cat = RES_CATS[r.cat] || RES_CATS.mod;
  if (r.type !== "全部类型" && !cat.types.includes(r.type)) r.type = "全部类型";

  document.querySelectorAll("#res-tabs .res-tab").forEach((t) => t.classList.toggle("active", t.dataset.cat === r.cat));
  $("btn-import-pack").classList.toggle("hidden", r.cat !== "modpack");
  $("res-title").textContent = cat.label;
  $("dd-loader").style.display = cat.loader ? "" : "none";

  buildResDropdown("dd-version", RES_VERSIONS, r.version, (v) => { r.version = v; renderResourcePage(); });
  if (cat.loader) buildResDropdown("dd-loader", RES_LOADERS, r.loader, (v) => { r.loader = v; renderResourcePage(); });
  buildResDropdown("dd-source", RES_SOURCES, r.source, (v) => { r.source = v; renderResourcePage(); });
  buildResDropdown("dd-type", ["全部类型", ...cat.types], r.type, (v) => { r.type = v; renderResourcePage(); });

  const q = r.q.trim();
  $("res-count").textContent = "";
  $("res-body").innerHTML = `
    <div class="res-ghosts">
      ${Array.from({ length: 6 }).map(() => `
        <div class="res-card">
          <div class="res-ico"></div>
          <div class="res-lines"><div class="res-l1"></div><div class="res-l2"></div><div class="res-l3"></div></div>
        </div>`).join("")}
    </div>
    <div class="res-tip">
      接口待接入：这里之后显示「${escapeHtml(cat.label)}」的搜索结果${q ? `，关键词「${escapeHtml(q)}」` : ""}
      ${r.version !== "全部版本" ? ` · ${escapeHtml(r.version)}` : ""}${cat.loader && r.loader !== "全部加载器" ? ` · ${escapeHtml(r.loader)}` : ""}${r.source !== "全部来源" ? ` · ${escapeHtml(r.source)}` : ""}${r.type !== "全部类型" ? ` · ${escapeHtml(r.type)}` : ""}
    </div>`;
}

document.querySelectorAll("#res-tabs .res-tab").forEach((t) =>
  t.addEventListener("click", () => {
    if (!state.res) state.res = { cat: "mod", q: "", version: "全部版本", loader: "全部加载器", source: "全部来源", type: "全部类型" };
    state.res.cat = t.dataset.cat;
    state.res.type = "全部类型";
    renderResourcePage();
  })
);
$("res-search").addEventListener("input", (e) => {
  if (state.res) state.res.q = e.target.value;
});
document.addEventListener("click", () => closeAllDropdowns());
/* ---------------- 设置页 ---------------- */
function syncSetupForm() {
  const s = state.settings;
  if (!s) return;
  $("set-mirror").value = s.mirror;
  $("set-custom-mirror").value = s.custom_mirror || "";
  $("field-custom-mirror").classList.toggle("hidden", s.mirror !== "custom");
  $("set-threads").value = s.download_threads;
  const autoMem = s.auto_memory !== false;
  $("set-memory").value = autoMem ? state.ram.auto || s.memory_mb : s.memory_mb;
  $("set-auto-memory").classList.toggle("on", autoMem);
  $("set-memory").disabled = autoMem;
  const ramGb = state.ram.total ? (state.ram.total / 1024).toFixed(0) + " GB" : "未知";
  $("mem-desc").textContent = s.auto_memory !== false
    ? `自动：物理内存 ${ramGb}，当前分配 ${state.ram.auto || 4096} MB（约为内存的一半，留够系统），关掉左侧开关可手动指定`
    : `手动指定；物理内存 ${ramGb}`;
  $("set-optimize").classList.toggle("on", s.optimize_jvm !== false);
  $("set-cache-dir").value = s.cache_dir || "";
  $("path-cache").textContent = state.paths.cache || "";
  $("set-width").value = s.width;
  $("set-height").value = s.height;
  $("set-jvm").value = s.jvm_args || "";
  $("set-isolation").classList.toggle("on", !!s.version_isolation);
  $("set-close").classList.toggle("on", !!s.close_on_launch);
  $("set-java-path").value = s.java_path || "";
  $("set-curseforge").value = s.curseforge_key || "";
  $("set-modrinth-ua").value = s.modrinth_ua || "";
  $("path-root").textContent = state.paths.root || "";
  $("path-game").textContent = state.paths.game || "";
  renderJavaList();
}

function renderJavaList() {
  const box = $("java-list");
  if (!state.java.length) {
    box.innerHTML = `<div class="empty" style="padding:12px">没有检测到 Java。启动时会按版本自动下载。</div>`;
    return;
  }
  box.innerHTML = "";
  state.java.forEach((j) => {
    const d = document.createElement("div");
    d.className = "java-item";
    d.innerHTML = `<span class="v">Java ${j.major}</span><span class="p" title="${escapeHtml(j.path)}">${escapeHtml(j.path)}</span><span class="s">${escapeHtml(j.source)}</span>`;
    box.appendChild(d);
  });
}

let saveTimer = null;
async function patchSettings(patch, silent = true) {
  try {
    state.settings = await invoke("update_settings", { patch });
    if (!silent) toast("已保存", "ok");
    renderSelection();
    renderDownloadList();
    return state.settings;
  } catch (e) {
    toast("保存失败：" + e, "error");
  }
}

function debounceSave(patch) {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(() => patchSettings(patch), 420);
}

/* ---------------- 启动 ---------------- */
let launching = false;

function fmtDuration(sec) {
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = sec % 60;
  const pad = (n) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

function showLaunchScreen(version) {
  state.launchAt = Date.now();
  $("ls-version").textContent = version || "";
  $("ls-status").textContent = "正在准备 Java 与启动参数…";
  $("ls-fill").style.width = "0%";
  $("launch-screen").classList.add("show", "indeterminate");
}
function hideLaunchScreen() {
  $("launch-screen").classList.remove("show", "indeterminate");
}
function updateLaunchScreen(p) {
  if (!$("launch-screen").classList.contains("show")) return;
  if (p.label) $("ls-status").textContent = p.label;
  const total = p.bytes_total || p.files_total;
  if (!total) {
    $("launch-screen").classList.add("indeterminate");
    return;
  }
  $("launch-screen").classList.remove("indeterminate");
  const done = p.bytes_total ? p.bytes_done : p.files_done;
  const pct = Math.max(0, Math.min(100, (done / total) * 100));
  $("ls-fill").style.width = pct.toFixed(1) + "%";
}

/* 运行中状态 */
function setRunning(pid, version) {
  state.game = { pid, version, t0: Date.now() };
  $("btn-launch").style.display = "none";
  $("launch-hint").style.display = "none";
  $("running-card").classList.add("show");
  const tick = () => {
    if (!state.game) return;
    const sec = Math.floor((Date.now() - state.game.t0) / 1000);
    $("running-sub").textContent = `${state.game.version} · 已运行 ${fmtDuration(sec)} · PID ${state.game.pid}`;
  };
  tick();
  clearInterval(state.runTimer);
  state.runTimer = setInterval(tick, 1000);
}
function clearRunning() {
  state.game = null;
  clearInterval(state.runTimer);
  state.runTimer = null;
  $("running-card").classList.remove("show");
  $("btn-launch").style.display = "";
  $("launch-hint").style.display = "";
}

async function stopGame() {
  if (!state.game) return;
  const b = $("btn-stop");
  b.disabled = true;
  try {
    await invoke("stop_game");
    $("running-sub").textContent = `${state.game.version} · 正在关闭…`;
    toast("正在关闭 Minecraft…");
  } catch (e) {
    // 进程其实早就没了、只是卡片还挂着：直接清掉运行状态，别让用户对着死卡片点
    if (String(e).includes("没有由启动器启动的游戏")) {
      clearRunning();
      toast("游戏进程已经退出了，已清理运行状态", "error");
    } else {
      toast("关闭失败：" + e, "error");
    }
  } finally {
    setTimeout(() => { b.disabled = false; }, 2000);
  }
}

async function launch() {
  if (launching) return;
  if (state.game) {
    toast("游戏已经在运行了", "error");
    return;
  }
  if (!state.selected) {
    toast("先选择一个版本", "error");
    return;
  }
  if (!currentAccount()) {
    openAccountModal();
    toast("请先添加一个账号", "error");
    return;
  }
  launching = true;
  switchPage("home");
  showLaunchScreen(state.selected);
  state.gameExit = null;
  try {
    const r = await invoke("launch_game", { version: state.selected });
    $("ls-status").textContent = "启动完成，正在进入游戏…";
    $("launch-screen").classList.remove("indeterminate");
    $("ls-fill").style.width = "100%";
    // 动画至少停留一小会儿，避免一闪而过
    const held = Date.now() - (state.launchAt || 0);
    const wait = Math.max(0, 1500 - held);
    setTimeout(() => {
      hideLaunchScreen();
      // 进程可能在动画这几百毫秒里就已经崩了（依赖冲突、缺文件等），
      // 这时 game-exit 已经先到过，别再把它画成"运行中"。
      if (state.gameExit !== null && state.gameExit !== undefined) {
        toast(`游戏启动后立刻退出（代码 ${state.gameExit}），详情看下方日志`, "error");
        $("launch-hint").textContent = `游戏进程已退出（代码 ${state.gameExit}）`;
        return;
      }
      setRunning(r.pid, state.selected);
      toast("游戏已启动", "ok");
      if (!state.logLines.length) {
        $("log-box").textContent = `已启动 ${state.selected}（PID ${r.pid}），等待游戏日志…`;
      }
    }, wait);
  } catch (e) {
    hideLaunchScreen();
    toast("启动失败：" + e, "error");
    $("launch-hint").textContent = String(e);
  } finally {
    launching = false;
  }
}

/* ---------------- 任务条 ---------------- */
/* 任务条：mode = install（可取消） / launch（不可取消） */
function showTaskbar(label, mode = "install") {
  state.taskMode = mode;
  $("taskbar").classList.add("show");
  $("taskbar").classList.toggle("launching", mode === "launch");
  $("task-cancel").style.display = mode === "launch" ? "none" : "";
  $("task-label").textContent = label;
  $("task-meta").textContent = mode === "launch" ? "正在准备 Java 与启动参数…" : "";
  $("task-fill").style.width = "0%";
  $("taskbar").classList.add("indeterminate");
}
function hideTaskbar() {
  state.taskMode = null;
  $("taskbar").classList.remove("show");
  $("taskbar").classList.remove("indeterminate");
  $("taskbar").classList.remove("launching");
  $("task-cancel").style.display = "";
}
function updateTaskbar(p) {
  if (!$("taskbar").classList.contains("show")) return;
  if (p.label) $("task-label").textContent = p.label;
  // installer 阶段由后端直接给百分比（没有下载计数），其他阶段照旧按 files / bytes 算
  const hasPercent = typeof p.percent === "number";
  const hasTotal = p.bytes_total > 0 || p.files_total > 0;
  $("taskbar").classList.toggle("indeterminate", !hasPercent && !hasTotal);
  let pct = 0;
  if (hasPercent) pct = p.percent;
  else if (p.bytes_total > 0) pct = (p.bytes_done / p.bytes_total) * 100;
  else if (p.files_total > 0) pct = (p.files_done / p.files_total) * 100;
  pct = Math.max(0, Math.min(100, pct));
  $("task-fill").style.width = pct.toFixed(1) + "%";
  const speed = p.speed ? fmtBytes(p.speed) + "/s" : "";
  $("task-meta").textContent = hasPercent
    ? `${pct.toFixed(1)}%`
    : hasTotal
      ? `${pct.toFixed(1)}% · ${p.files_done}/${p.files_total} 文件 ${speed}`
      : "正在准备…";
}

/* ---------------- 账号 ---------------- */
function openAccountModal() {
  refreshHeads().then(() => {
    renderAccountList();
    renderAccount();
  });
  renderAccountList();
  $("modal-account").classList.add("show");
}

function renderAccountList() {
  const box = $("account-list");
  const s = state.settings;
  box.innerHTML = "";
  if (!s.accounts.length) {
    box.innerHTML = `<div class="empty" style="padding:14px">还没有账号，先添加一个离线或正版账号</div>`;
    return;
  }
  s.accounts.forEach((a, i) => {
    const item = document.createElement("div");
    item.className = "acc-item" + (i === s.selected_account ? " active" : "");
    const head = (state.heads || [])[i] || "";
    const avatar = head
      ? `<div class="avatar skin-head" style="${headCss(head, 32)}width:32px;height:32px;border-radius:10px"></div>`
      : `<div class="avatar ${a.kind === "microsoft" ? "" : "offline"}" style="width:32px;height:32px;border-radius:10px;font-size:13px">${escapeHtml((a.name || "?")[0].toUpperCase())}</div>`;
    item.innerHTML = `
      ${avatar}
      <div class="n">${escapeHtml(a.name)}<div class="k">${a.kind === "microsoft" ? "微软正版" : "离线"}</div></div>
      <div class="skin" title="皮肤">皮肤</div>
      <div class="del" title="删除">✕</div>`;
    item.addEventListener("click", async () => {
      state.settings = await invoke("select_account", { index: i });
      renderAccountList();
      renderAccount();
      renderSelection();
    });
    item.querySelector(".skin").addEventListener("click", (ev) => {
      ev.stopPropagation();
      openSkinModal(i);
    });
    item.querySelector(".del").addEventListener("click", async (ev) => {
      ev.stopPropagation();
      const ok = await confirmDialog("删除账号", `从列表里移除 ${a.name}？（不会影响微软账号本身）`);
      if (!ok) return;
      state.settings = await invoke("remove_account", { index: i });
      renderAccountList();
      renderAccount();
      renderSelection();
    });
    box.appendChild(item);
  });
}

/* ---------------- 皮肤 ---------------- */
const skinState = { index: -1, kind: "", file: "" };

async function openSkinModal(i) {
  const a = state.settings.accounts[i];
  if (!a) return;
  const isMs = a.kind === "microsoft";
  skinState.index = i;
  skinState.kind = a.kind;
  skinState.file = "";
  $("skin-sub").textContent = isMs
    ? `${a.name} · 正版皮肤，改完会同步到 Mojang`
    : `${a.name} · 离线账号，皮肤只在本机`;
  $("skin-variant-field").style.display = isMs ? "" : "none";
  $("skin-capes-field").style.display = "none";
  $("btn-skin-apply").textContent = isMs ? "上传皮肤" : "保存本地皮肤";
  $("btn-skin-clear").style.display = isMs ? "none" : "";
  $("skin-tip").textContent = isMs
    ? "PNG 必须是 64×64（或旧版 64×32）。上传后游戏里立刻生效。"
    : "离线账号的皮肤不会上传到服务器：要进游戏看到它，得装皮肤模组（如 CustomSkinLoader、SkinPort），让它用这张图。";
  $("skin-img").removeAttribute("src");
  $("skin-empty").style.display = "";
  $("skin-file").textContent = "未选择文件";
  $("modal-skin").classList.add("show");
  try {
    renderSkinState(await invoke("skin_info", { index: i }));
  } catch (e) {
    $("skin-sub").textContent = `${a.name} · 读取失败`;
    toast(String(e), "error");
  }
}

function renderSkinState(s) {
  const src = s.skin_url || s.local_image || "";
  if (src) {
    $("skin-img").src = src;
    $("skin-empty").style.display = "none";
  } else {
    $("skin-img").removeAttribute("src");
    $("skin-empty").style.display = "";
    $("skin-empty").textContent = s.kind === "microsoft" ? "这个账号还没有皮肤" : "还没有皮肤图";
  }
  if (s.variant) $("skin-variant").value = String(s.variant).toLowerCase();
  const capes = s.capes || [];
  const box = $("skin-capes");
  box.innerHTML = "";
  if (capes.length) {
    $("skin-capes-field").style.display = "";
    capes.forEach((u) => {
      const img = document.createElement("img");
      img.className = "cape-img";
      img.src = u;
      img.title = "披风";
      box.appendChild(img);
    });
  } else {
    $("skin-capes-field").style.display = "none";
  }
  if (s.local_path) $("skin-file").textContent = s.local_path;
}

async function skinPick() {
  try {
    const p = await invoke("pick_image");
    if (!p) return;
    skinState.file = p;
    $("skin-file").textContent = p;
    $("skin-img").src = await invoke("skin_preview", { path: p });
    $("skin-empty").style.display = "none";
  } catch (e) {
    toast(String(e), "error");
  }
}

async function skinApply() {
  if (!skinState.file) {
    toast("先选一张 PNG", "error");
    return;
  }
  const variant = $("skin-variant").value;
  $("btn-skin-apply").disabled = true;
  try {
    if (skinState.kind === "microsoft") {
      renderSkinState(
        await invoke("skin_upload", { index: skinState.index, path: skinState.file, variant })
      );
      await refreshHeads();
      renderAccount();
      renderAccountList();
      toast("皮肤已上传", "ok");
    } else {
      state.settings = await invoke("skin_set_local", { index: skinState.index, path: skinState.file });
      renderSkinState(await invoke("skin_info", { index: skinState.index }));
      await refreshHeads();
      renderAccountList();
      renderAccount();
      toast("本地皮肤已保存", "ok");
    }
  } catch (e) {
    toast(String(e), "error");
  } finally {
    $("btn-skin-apply").disabled = false;
  }
}

async function skinClear() {
  try {
    state.settings = await invoke("skin_set_local", { index: skinState.index, path: "" });
    skinState.file = "";
    $("skin-file").textContent = "未选择文件";
    renderSkinState(await invoke("skin_info", { index: skinState.index }));
    await refreshHeads();
    renderAccountList();
    renderAccount();
    toast("已清除本地皮肤", "ok");
  } catch (e) {
    toast(String(e), "error");
  }
}

async function addOffline() {
  const name = $("offline-name").value.trim();
  if (!name) {
    toast("用户名不能为空", "error");
    return;
  }
  try {
    state.settings = await invoke("add_offline_account", { name });
    $("modal-offline").classList.remove("show");
    $("offline-name").value = "";
    renderAccount();
    renderAccountList();
    renderSelection();
    toast("已添加离线账号 " + name, "ok");
  } catch (e) {
    toast(String(e), "error");
  }
}

async function startMsLogin() {
  $("modal-account").classList.remove("show");
  $("modal-ms").classList.add("show");
  $("ms-code").textContent = "--------";
  $("ms-status").textContent = "正在向微软申请设备码…";
  state.msOpen = true;
  try {
    const code = await invoke("ms_login_start");
    $("ms-code").textContent = code.user_code;
    $("ms-status").textContent = "等待你在浏览器中完成登录…（代码已显示在上方）";
    $("btn-ms-copy").dataset.code = code.user_code;
    $("btn-ms-open").dataset.uri = code.verification_uri;
  } catch (e) {
    $("ms-status").textContent = String(e);
    toast(String(e), "error");
  }
}

/* ---------------- 通用确认 ---------------- */
let confirmResolve = null;
function confirmDialog(title, text) {
  $("confirm-title").textContent = title;
  $("confirm-text").textContent = text;
  $("modal-confirm").classList.add("show");
  return new Promise((resolve) => (confirmResolve = resolve));
}
$("btn-confirm-ok").addEventListener("click", () => {
  $("modal-confirm").classList.remove("show");
  confirmResolve?.(true);
  confirmResolve = null;
});
$("btn-confirm-cancel").addEventListener("click", () => {
  $("modal-confirm").classList.remove("show");
  confirmResolve?.(false);
  confirmResolve = null;
});

/* ---------------- 初始化 ---------------- */
async function refreshVersions() {
  state.versions = await invoke("list_versions");
  if (!state.versions.find((v) => v.id === state.selected)) {
    state.selected = state.settings?.last_version && state.versions.find((v) => v.id === state.settings.last_version)
      ? state.settings.last_version
      : state.versions[0]?.id || null;
  }
  renderHomeVersions();
  renderInstanceList();
  renderSelection();
  if (state.page === "instance") renderInstanceDetail();
}

/* ---------------- 游戏目录（多根目录） ---------------- */
function currentRootName() {
  const r = state.roots.find((x) => x.id === state.activeRoot);
  return r ? r.name || r.path : "";
}

function applyBootstrap(b, keepSelected = true) {
  state.settings = b.settings;
  state.paths = { root: b.root, game: b.game_dir, cache: b.cache_dir };
  state.ram = { total: b.total_ram_mb, auto: b.auto_memory_mb };
  state.versions = b.versions || [];
  state.java = b.java || [];
  state.roots = b.roots || [];
  state.activeRoot = b.active_root || "";
  const kept = keepSelected && state.selected && state.versions.some((v) => v.id === state.selected);
  if (!kept) {
    state.selected =
      (b.settings.last_version && state.versions.find((v) => v.id === b.settings.last_version)?.id) ||
      state.versions[0]?.id ||
      null;
  }
  $("path-root").textContent = b.root;
  $("path-game").textContent = b.game_dir;
  $("path-cache").textContent = b.cache_dir;
  $("foot-path").textContent = b.game_dir;
  refreshHeads().then(() => {
    renderAccount();
    if ($("modal-account").classList.contains("show")) renderAccountList();
  });
  renderAccount();
  renderRootSelect();
  renderHomeVersions();
  renderSelection();
  renderInstanceList();
  if (state.page === "instance") renderInstanceDetail();
  syncSetupForm();
  if (b.game) setRunning(b.game.pid, b.game.version);
}


async function switchRoot(id) {
  if (!id || id === state.activeRoot) return;
  if ($("taskbar").classList.contains("show")) {
    toast("正在安装，等装完再切换目录", "error");
    return;
  }
  if (state.game) {
    toast("游戏还在运行，先关掉再切换目录", "error");
    return;
  }
  try {
    const b = await invoke("switch_game_root", { id });
    applyBootstrap(b, false);
    toast(`已切换到「${currentRootName()}」`);
  } catch (e) {
    toast("切换失败：" + e, "error");
  }
}

function openRootsModal() {
  renderRootList();
  $("modal-roots").classList.add("show");
}

function renderRootList() {
  const box = $("root-list");
  box.innerHTML = "";
  state.roots.forEach((r) => {
    const row = document.createElement("div");
    row.className = "root-row" + (r.id === state.activeRoot ? " active" : "");
    row.innerHTML = `
      <div class="root-info">
        <input class="root-name-input" maxlength="40" value="${escapeHtml(r.name)}" />
        <div class="root-path">${escapeHtml(r.path)}</div>
      </div>
      ${r.id === state.activeRoot ? '<span class="root-flag">当前</span>' : '<button class="ghost-btn" data-act="use">切换</button>'}
      <button class="ghost-btn" data-act="open">打开</button>
      <button class="ghost-btn" data-act="del" style="color:#ff8f9e">移除</button>`;

    const nameInput = row.querySelector(".root-name-input");
    nameInput.addEventListener("change", async () => {
      try {
        await invoke("rename_game_root", { id: r.id, name: nameInput.value });
        applyBootstrap(await invoke("bootstrap"), true);
        renderRootList();
      } catch (e) {
        toast("改名失败：" + e, "error");
        nameInput.value = r.name;
      }
    });

    row.querySelector('[data-act="open"]').addEventListener("click", () => {
      invoke("open_folder", { path: r.path }).catch((e) => toast("打开失败：" + e, "error"));
    });
    const useBtn = row.querySelector('[data-act="use"]');
    if (useBtn) {
      useBtn.addEventListener("click", async () => {
        await switchRoot(r.id);
        renderRootList();
      });
    }
    row.querySelector('[data-act="del"]').addEventListener("click", async () => {
      try {
        await invoke("remove_game_root", { id: r.id });
        applyBootstrap(await invoke("bootstrap"), false);
        renderRootList();
        toast("已移除（只是从列表去掉，文件没删）");
      } catch (e) {
        toast("移除失败：" + e, "error");
      }
    });
    box.appendChild(row);
  });
}

async function addRoot() {
  const path = await invoke("pick_folder", { initial: state.paths.game });
  if (!path) return;
  try {
    await invoke("add_game_root", { path, name: "" });
    applyBootstrap(await invoke("bootstrap"), true);
    renderRootList();
    toast("已添加目录");
  } catch (e) {
    toast("添加失败：" + e, "error");
  }
}

async function refreshPaths() {
  const b = await invoke("bootstrap");
  applyBootstrap(b);
}

async function boot() {
  try {
    const b = await invoke("bootstrap");
    applyBootstrap(b, false);
  } catch (e) {
    toast("初始化失败：" + e, "error");
  }
}

/* ---------------- 事件绑定 ---------------- */
$("btn-launch").addEventListener("click", launch);
$("btn-manage-roots").addEventListener("click", openRootsModal);
$("root-select-btn").addEventListener("click", (e) => {
  e.stopPropagation();
  toggleRootMenu();
});
document.addEventListener("click", (e) => {
  if (!e.target.closest("#root-select")) closeRootMenu();
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") closeRootMenu();
});
$("btn-add-root").addEventListener("click", addRoot);
$("btn-roots-close").addEventListener("click", () => $("modal-roots").classList.remove("show"));
$("btn-stop").addEventListener("click", stopGame);
$("btn-account").addEventListener("click", openAccountModal);
$("btn-account-close").addEventListener("click", () => $("modal-account").classList.remove("show"));
$("btn-add-offline").addEventListener("click", () => {
  $("modal-offline").classList.add("show");
  setTimeout(() => $("offline-name").focus(), 60);
});
$("btn-offline-cancel").addEventListener("click", () => $("modal-offline").classList.remove("show"));
$("btn-offline-ok").addEventListener("click", addOffline);
$("offline-name").addEventListener("keydown", (e) => { if (e.key === "Enter") addOffline(); });
$("btn-ms-login").addEventListener("click", startMsLogin);
$("btn-skin-close").addEventListener("click", () => $("modal-skin").classList.remove("show"));
$("btn-skin-pick").addEventListener("click", skinPick);
$("btn-skin-apply").addEventListener("click", skinApply);
$("btn-skin-clear").addEventListener("click", skinClear);
$("btn-ms-close").addEventListener("click", () => { $("modal-ms").classList.remove("show"); state.msOpen = false; });
$("btn-ms-open").addEventListener("click", (e) => {
  const uri = e.target.dataset.uri || "https://microsoft.com/link";
  invoke("open_url", { url: uri });
});
$("btn-ms-copy").addEventListener("click", async (e) => {
  const code = e.target.dataset.code || "";
  if (!code) return;
  try {
    await navigator.clipboard.writeText(code);
    toast("已复制设备码", "ok");
  } catch {
    toast("复制失败，请手动选择文本", "error");
  }
});

/* 安装页 / 重命名弹窗 */
$("btn-install-back").addEventListener("click", () => {
  state.installPage = null;
  switchPage("download");
});
$("btn-install-cancel").addEventListener("click", () => {
  state.installPage = null;
  switchPage("download");
});
$("btn-install-start").addEventListener("click", startInstall);
$("install-instance-name").addEventListener("input", () => {
  if (state.installPage) state.installPage.edited = true;
});
$("install-instance-name").addEventListener("keydown", (e) => { if (e.key === "Enter") startInstall(); });
$("install-loaders").addEventListener("click", async (e) => {
  const el = e.target.closest("[data-act]");
  const p = state.installPage;
  if (!el || !p) return;
  const kind = el.dataset.kind;
  if (el.dataset.act === "head") {
    if (kind === "none") {
      p.kind = "none";
      p.ver = "";
      p.open = null;
      p.list = [];
      p.listKind = "";
      syncInstallName();
      renderInstallPage();
      return;
    }
    if (p.open === kind) {
      p.open = null;
      renderInstallPage();
      return;
    }
    await ensureLoaderList(kind);
    return;
  }
  if (el.dataset.act === "pick") {
    p.kind = kind;
    p.ver = el.dataset.ver;
    p.open = null;
    syncInstallName();
    renderInstallPage();
  }
});
$("btn-rename-cancel").addEventListener("click", () => $("modal-rename").classList.remove("show"));
$("btn-rename-ok").addEventListener("click", doRename);
$("rename-name").addEventListener("keydown", (e) => { if (e.key === "Enter") doRename(); });

$("btn-to-instance").addEventListener("click", () => switchPage("instance"));
$("btn-go-download").addEventListener("click", () => switchPage("download"));
$("btn-scan").addEventListener("click", refreshVersions);
$("btn-scan-2").addEventListener("click", refreshVersions);
$("home-search").addEventListener("input", (e) => { state.homeSearch = e.target.value; renderHomeVersions(); });
$("inst-search").addEventListener("input", (e) => { state.instSearch = e.target.value; renderInstanceList(); });
$("dl-search").addEventListener("input", (e) => { state.dlSearch = e.target.value; renderDownloadList(); });
$("dl-chips").addEventListener("click", (e) => {
  const btn = e.target.closest(".chip");
  if (!btn) return;
  state.filter = btn.dataset.filter;
  document.querySelectorAll("#dl-chips .chip").forEach((c) => c.classList.toggle("active", c === btn));
  renderDownloadList();
});
$("btn-refresh-manifest").addEventListener("click", async () => {
  try {
    await invoke("refresh_manifest");
    await ensureRemote(true);
    toast("版本列表已刷新", "ok");
  } catch (e) {
    toast("刷新失败：" + e, "error");
  }
});

$("btn-open-game").addEventListener("click", () => invoke("open_path", { kind: "game", version: null }));
$("btn-open-logs").addEventListener("click", () => invoke("open_path", { kind: "logs", version: null }));
document.querySelectorAll(".quick-btn").forEach((b) =>
  b.addEventListener("click", () => invoke("open_path", { kind: b.dataset.open, version: state.selected }))
);
document.querySelectorAll('[data-open="root"]').forEach((b) => b.addEventListener("click", () => invoke("open_path", { kind: "root", version: null })));
// 快捷卡片已经在下面的 .quick-btn 里绑过一次，这里排除掉，否则点一次弹两个资源管理器
document.querySelectorAll('[data-open="game"]:not(.quick-btn)').forEach((b) => b.addEventListener("click", () => invoke("open_path", { kind: "game", version: null })));
document.querySelectorAll('[data-open="cache"]').forEach((b) => b.addEventListener("click", () => invoke("open_path", { kind: "cache", version: null })));

$("task-cancel").addEventListener("click", async () => {
  try {
    await invoke("cancel_install");
    toast("正在取消…");
  } catch (e) {
    toast(String(e), "error");
  }
});

/* 设置项 */
$("set-mirror").addEventListener("change", async (e) => {
  state.settings = await patchSettings({ mirror: e.target.value });
  $("field-custom-mirror").classList.toggle("hidden", e.target.value !== "custom");
  renderDownloadList();
});
$("set-custom-mirror").addEventListener("change", (e) => patchSettings({ custom_mirror: e.target.value.trim() }));
$("set-threads").addEventListener("change", (e) => patchSettings({ download_threads: Math.max(1, Math.min(128, parseInt(e.target.value) || 32)) }));
$("set-memory").addEventListener("change", async (e) => {
  state.settings = await patchSettings({ memory_mb: Math.max(512, parseInt(e.target.value) || 4096) });
  syncSetupForm();
});
$("set-auto-memory").addEventListener("click", async () => {
  state.settings = await patchSettings({ auto_memory: !(state.settings.auto_memory !== false) });
  syncSetupForm();
});
$("set-optimize").addEventListener("click", async () => {
  state.settings = await patchSettings({ optimize_jvm: !(state.settings.optimize_jvm !== false) });
  syncSetupForm();
});
$("set-cache-dir").addEventListener("change", async (e) => {
  state.settings = await patchSettings({ cache_dir: e.target.value.trim() });
  await refreshPaths();
  syncSetupForm();
});
$("btn-pick-cache").addEventListener("click", async () => {
  const picked = await invoke("pick_folder", { initial: state.settings?.cache_dir || "" });
  if (!picked) return;
  state.settings = await patchSettings({ cache_dir: picked });
  await refreshPaths();
  syncSetupForm();
  toast("缓存目录已切换", "ok");
});
$("set-width").addEventListener("change", (e) => patchSettings({ width: Math.max(0, parseInt(e.target.value) || 0) }));
$("set-height").addEventListener("change", (e) => patchSettings({ height: Math.max(0, parseInt(e.target.value) || 0) }));
$("set-jvm").addEventListener("input", (e) => debounceSave({ jvm_args: e.target.value }));
$("set-isolation").addEventListener("click", async () => {
  state.settings = await patchSettings({ version_isolation: !state.settings.version_isolation });
  syncSetupForm();
});
$("set-close").addEventListener("click", async () => {
  state.settings = await patchSettings({ close_on_launch: !state.settings.close_on_launch });
  syncSetupForm();
});
/* 关掉浏览器自带的输入记忆（WebView2 侧 IsGeneralAutofillEnabled 也已关闭，这里再补一层） */
function killAutofill() {
  document.querySelectorAll("input, textarea").forEach((el) => el.setAttribute("autocomplete", "off"));
}
killAutofill();
new MutationObserver((muts) => {
  for (const m of muts) {
    for (const n of m.addedNodes) {
      if (n.nodeType !== 1) continue;
      if (n.tagName === "INPUT" || n.tagName === "TEXTAREA") {
        n.setAttribute("autocomplete", "off");
      } else if (n.querySelectorAll) {
        n.querySelectorAll("input, textarea").forEach((el) => el.setAttribute("autocomplete", "off"));
      }
    }
  }
}).observe(document.body, { childList: true, subtree: true });

$("set-java-path").addEventListener("change", async (e) => {
  state.settings = await patchSettings({ java_path: e.target.value.trim() });
  state.java = await invoke("detect_java");
  renderJavaList();
});
$("btn-detect-java").addEventListener("click", async () => {
  state.java = await invoke("detect_java");
  renderJavaList();
  toast("已重新检测 Java", "ok");
});
$("set-curseforge").addEventListener("change", (e) => patchSettings({ curseforge_key: e.target.value.trim() }));
$("set-modrinth-ua").addEventListener("change", (e) => patchSettings({ modrinth_ua: e.target.value.trim() }));
$("btn-goto-account").addEventListener("click", openAccountModal);

/* 窗口控制 */
$("win-min").addEventListener("click", () => appWindow.minimize());
$("win-max").addEventListener("click", async () => {
  const maxed = await appWindow.isMaximized();
  maxed ? appWindow.unmaximize() : appWindow.maximize();
});
$("win-close").addEventListener("click", () => appWindow.close());

/* 后端事件 */
listen("install-progress", (e) => updateTaskbar(e.payload));
listen("launch-progress", (e) => updateLaunchScreen(e.payload));
listen("launch-status", (e) => {
  $("launch-hint").textContent = e.payload;
  if ($("launch-screen").classList.contains("show")) $("ls-status").textContent = e.payload;
});
listen("install-done", async () => {
  hideTaskbar();
  await refreshVersions();
  renderDownloadList();
});
listen("game-log", (e) => {
  const line = e.payload.line;
  state.logLines.push(line);
  if (state.logLines.length > 300) state.logLines.shift();
  const box = $("log-box");
  box.textContent = state.logLines.join("\n");
  box.scrollTop = box.scrollHeight;
});
listen("game-exit", (e) => {
  hideTaskbar();
  const wasRunning = !!state.game;
  state.gameExit = e.payload;
  clearRunning();
  toast(wasRunning ? `游戏已退出（代码 ${e.payload}）` : `游戏没能启动（进程立刻退出，代码 ${e.payload}）`, wasRunning ? undefined : "error");
  $("btn-launch").textContent = "启动游戏";
  $("btn-launch").disabled = false;
  launching = false;
});
listen("close-request", () => appWindow.close());
listen("ms-login", (e) => {
  const p = e.payload;
  if (p.status === "success") {
    $("ms-status").textContent = p.message;
    $("modal-ms").classList.remove("show");
    toast(p.message, "ok");
    (async () => {
      const b = await invoke("bootstrap");
      state.settings = b.settings;
      state.paths = { root: b.root, game: b.game_dir, cache: b.cache_dir };
      state.ram = { total: b.total_ram_mb, auto: b.auto_memory_mb };
      await refreshHeads();
      renderAccount();
      renderSelection();
      renderAccountList();
    })();
  } else {
    $("ms-status").textContent = p.message;
    toast(p.message, "error");
  }
});

/* 拖拽区 + 启动 */
boot();
























