//! toycode 应用基础设施：配置与日志。
//!
//! 以库形式暴露，便于其他 crate 复用；二进制入口只负责编排。

pub mod config;
pub mod logging;
