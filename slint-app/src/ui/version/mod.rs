//! 版本设置页

use crate::prelude::*;
pub(crate) mod cloning;
pub(crate) mod edit;
mod export;
mod loader;
mod instance;
pub(crate) mod saves;
mod skin;
pub(crate) mod upgrade;

pub fn bind(ui: &AppWindow, state: Rc<RefCell<AppState>>) {
    cloning::bind(ui, state.clone());
    edit::bind(ui, state.clone());
    loader::bind(ui, state.clone());
    instance::bind(ui, state.clone());
    export::bind(ui, state.clone());
    saves::bind(ui, state.clone());
    upgrade::bind(ui, state.clone());
    skin::bind(ui, state);
}
