//! 资源下载页

use crate::prelude::*;
mod search;
mod detail;
mod download;
mod mod_install;

pub(crate) use detail::open_mod;

pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    search::bind(ui, state.clone());
    detail::bind(ui, state.clone());
    download::bind(ui, state);
}

pub(crate) fn busy_message(u: &AppWindow) -> Option<String> {
    (u.get_queue_count() > 0).then(|| "资源下载队列未结束，请等待完成或取消后再操作".into())
}
