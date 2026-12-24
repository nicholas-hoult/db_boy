//! 纯函数 SQL 工具，无 IO、无 UI 依赖，全部可单测（#1 TRD §3）。

pub mod ai;
pub mod classify;
pub mod colfilter;
pub mod bulk;
pub mod collayout;
pub mod complete;
pub mod csvimport;
pub mod datadiff;
pub mod datagen;
pub mod designer;
pub mod diff;
pub mod dialect;
pub mod dml;
pub mod er;
pub mod errcode;
pub mod filequery;
pub mod gridsearch;
pub mod hint;
pub mod hexview;
pub mod inspect;
pub mod lint;
pub mod format;
pub mod paging;
pub mod plan;
pub mod params;
pub mod sidebar_prefetch;
pub mod split;
pub mod sslmode;
pub mod tabs;
pub mod target;
pub mod textenc;
pub mod url;

pub use dialect::Dialect;
