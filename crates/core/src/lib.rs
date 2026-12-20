//! 领域类型 + Driver trait（#1 TRD §3.1）。驱动是同步的、每连接一个工作线程：
//! 比 async 少一层 tokio↔GPUI 桥接，取消靠各引擎的带外取消手段。

pub mod batch;
pub mod buffer;
pub mod config;
pub mod datacmp;
pub mod driver;
pub mod export;
pub mod reconnect;
pub mod redis_cmd;
pub mod schema;
pub mod tabledef;
pub mod ssh;
pub mod value;
pub mod xlsx;
pub mod xlsx_read;

pub use buffer::ResultBuffer;
pub use ssh::{SshConfig, Tunnel};
pub use config::{AccessMode, ConnectionConfig, Engine};
pub use driver::{CancelHandle, CheckedCancelHandle, Driver, ExecEvent, ExecSummary};
pub mod query_cancel;
pub use schema::{SchemaKind, SchemaNode, SchemaPath};
pub use value::{Column, Value};
