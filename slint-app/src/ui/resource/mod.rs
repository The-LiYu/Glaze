//! 资源下载页

use crate::prelude::*;
mod search;
mod detail;
mod download;

pub(crate) use detail::open_mod;

pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    search::bind(ui, state.clone());
    detail::bind(ui, state.clone());
    download::bind(ui, state);
}
