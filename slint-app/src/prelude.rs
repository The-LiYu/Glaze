//! 入口与各页共用的导入集合。新增模块时在这里集中放行一次，各页面文件只写 `use crate::prelude::*;`。

pub(crate) use crate::boot::*;
pub(crate) use crate::model::*;
pub(crate) use crate::runtime::*;
pub(crate) use crate::ui::common::*;
pub(crate) use crate::ui::downloads::DownloadSlot;
pub(crate) use crate::ui::resource_store::*;
pub(crate) use crate::util::*;

// Slint 生成的界面类型与数据结构都在 crate 根
pub(crate) use crate::{
    AccountItem, AppWindow, CapeItem, CloneOptionItem, DlItem, DownloadTask, ExportItem,
    HealthIssueItem, JavaItem, ModItem, PackMissingItem, ResDepItem, ResItem, ResVerItem,
    RootItem, SaveBackupItem, SaveWorldItem, UpgradeConfigItem, VersionItem,
};

// 同级业务模块：各页里直接写 settings:: / paths:: / mc:: 等
pub(crate) use crate::{auth, crash, curseforge, error_report, instance, java, localize, mc, mcmod, modrinth, net, paths, report, settings, skin, skin3d};
pub(crate) use crate::ui::error::{show_error, show_error_brief};
pub(crate) use crate::{log_error, log_info, log_warn};

pub(crate) use serde_json::Value;
pub(crate) use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
pub(crate) use std::cell::RefCell;
pub(crate) use std::path::{Path, PathBuf};
pub(crate) use std::rc::Rc;
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
pub(crate) use std::sync::{Mutex, OnceLock};
pub(crate) use std::time::Duration;
