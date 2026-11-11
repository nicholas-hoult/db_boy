//! db_boy 的命令行与 MCP 服务。`exec` 负责带权限检查地执行查询，`mcp` 负责协议，两者都不依赖界面。

pub mod exec;
pub mod mcp;
