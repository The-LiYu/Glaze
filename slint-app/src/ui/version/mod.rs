//! 版本设置页

use crate::prelude::*;
mod edit;
mod export;
mod loader;
mod instance;
pub(crate) mod missing;
mod skin;

pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    edit::bind(ui, state.clone());
    loader::bind(ui, state.clone());
    instance::bind(ui, state.clone());
    export::bind(ui, state.clone());
    missing::bind(ui, state.clone());
    skin::bind(ui, state);
}
