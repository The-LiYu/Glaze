//! 进度上报适配层。
//!
//! Tauri 版这些模块直接拿 `AppHandle` 往前端发事件；Slint 版没有那套事件总线，
//! 于是这里用一个可克隆的 `Emitter` 包装一个闭包，把 `(事件名, JSON)` 交给调用方
//! （main.rs 里会把它转成对 Slint 属性的写入）。签名与用法和原来保持一致，
//! 移植过来的模块基本不用改。

use std::sync::Arc;

/// 事件回调的签名。单独起个名字，免得 Arc<dyn Fn..> 到处写一长串。
pub type EventSink = dyn Fn(&str, serde_json::Value) + Send + Sync;

#[derive(Clone)]
pub struct Emitter {
    sink: Arc<EventSink>,
}

impl Emitter {
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&str, serde_json::Value) + Send + Sync + 'static,
    {
        Self { sink: Arc::new(f) }
    }

    /// 与 tauri 的 `Emitter::emit` 同形：序列化失败就当空对象，绝不 panic。
    pub fn emit<S: serde::Serialize>(&self, event: &str, payload: S) {
        let value = serde_json::to_value(payload).unwrap_or(serde_json::Value::Null);
        (self.sink)(event, value);
    }
}
