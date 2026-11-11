use crate::schema::{SchemaNode, SchemaPath};
use crate::value::{Column, Value};
use sqlkit::Dialect;
use std::sync::Arc;

#[derive(Debug)]
pub enum ExecEvent {
    /// 结果集的列（先于任何行；DML 无此事件）
    Columns(Vec<Column>),
    /// 一批行；sink 返回 false 表示调用方不再需要，驱动应立即停止
    Rows(Vec<Vec<Value>>),
}

#[derive(Debug, Default, Clone)]
pub struct ExecSummary {
    pub rows_affected: Option<u64>,
    pub rows_returned: u64,
    pub cancelled: bool,
}

/// 带外取消：可在任意线程调用，让正在执行的查询尽快结束。
pub type CancelHandle = Arc<dyn Fn() + Send + Sync>;

pub trait Driver: Send {
    fn dialect(&self) -> Dialect;
    fn ping(&mut self) -> Result<(), String>;
    /// 懒加载的 schema 树：空路径列出顶层，其余按路径展开
    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String>;
    /// 流式执行；`sink` 返回 false 则中止（视为取消）。
    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String>;
    /// 取消句柄，需在执行前取得
    fn cancel_handle(&self) -> CancelHandle;
}
