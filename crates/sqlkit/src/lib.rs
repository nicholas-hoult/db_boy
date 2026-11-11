//! 纯函数 SQL 工具，无 IO、无 UI 依赖，全部可单测（#1 TRD §3）。

pub mod classify;
pub mod dialect;
pub mod dml;
pub mod split;
pub mod url;

pub use dialect::Dialect;
