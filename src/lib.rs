//! toycode 应用基础设施：配置、日志与默认工具。
//!
//! 以库形式暴露，便于其他 crate 复用；二进制入口只负责编排。

pub mod compact;
pub mod config;
pub mod context;
pub mod logging;
pub mod session;
pub mod tools;
