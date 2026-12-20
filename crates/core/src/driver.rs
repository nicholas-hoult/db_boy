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
    /// 取消时服务器仍在发结果，驱动没有把剩余结果读完就返回；这条连接上还有未读完的数据，
    /// 调用方必须丢弃它并重连，不能再拿来执行下一条语句。
    pub abandoned: bool,
}

/// 带外取消：可在任意线程调用，让正在执行的查询尽快结束。
pub type CancelHandle = Arc<dyn Fn() + Send + Sync>;

/// 带取消请求结果的兼容入口；Ok 仅表示请求已发送，查询结束仍以 execute 返回为准。
pub type CheckedCancelHandle = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

pub trait Driver: Send {
    fn dialect(&self) -> Dialect;
    fn ping(&mut self) -> Result<(), String>;
    /// 懒加载的 schema 树：空路径列出顶层，其余按路径展开
    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String>;
    /// 流式执行；`sink` 返回 false 则中止（视为取消）。
    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String>;
    /// 某个 schema 下所有表的完整结构（列/可空/默认值/主键/索引/外键），用于 DDL、ER 图、Schema 对比
    fn table_defs(&mut self, _schema: &str) -> Result<Vec<sqlkit::diff::TableDef>, String> {
        Err(sqlkit::errcode::coded("该驱动暂不支持读取完整表结构", "err.defs_unsupported", &[]))
    }
    /// 取消句柄，需在执行前取得
    fn cancel_handle(&self) -> CancelHandle;

    /// 旧驱动默认只报告“已尝试”，不把它当作服务端已停止的确认。
    fn checked_cancel_handle(&self) -> CheckedCancelHandle {
        let cancel = self.cancel_handle();
        Arc::new(move || {
            cancel();
            Ok(())
        })
    }
}
