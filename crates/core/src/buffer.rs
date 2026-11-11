//! 结果缓冲：按块追加，UI 只按行号随机读取。
//!
//! 为什么单独测：百万行结果靠它撑住。行号→(块,偏移)算错，表现为网格滚动时错行/空行/崩溃；
//! 截断逻辑错了，表现为内存无限涨。

use crate::value::{Column, Value};

pub type Row = Vec<Value>;

#[derive(Debug, Default)]
pub struct ResultBuffer {
    pub columns: Vec<Column>,
    chunks: Vec<Vec<Row>>,
    len: usize,
    /// 行数上限；达到后不再接收并标记 truncated
    limit: usize,
    pub truncated: bool,
}

impl ResultBuffer {
    pub const CHUNK: usize = 2048;

    pub fn new(limit: usize) -> Self {
        Self { limit, ..Default::default() }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 追加行，返回是否还能继续接收（false = 已达上限，调用方应停止拉取）。
    pub fn push_rows(&mut self, rows: Vec<Row>) -> bool {
        for r in rows {
            if self.len >= self.limit {
                self.truncated = true;
                return false;
            }
            match self.chunks.last_mut() {
                Some(c) if c.len() < Self::CHUNK => c.push(r),
                _ => self.chunks.push({
                    let mut c = Vec::with_capacity(Self::CHUNK);
                    c.push(r);
                    c
                }),
            }
            self.len += 1;
        }
        self.len < self.limit
    }

    pub fn row(&self, i: usize) -> Option<&Row> {
        if i >= self.len {
            return None;
        }
        self.chunks.get(i / Self::CHUNK)?.get(i % Self::CHUNK)
    }

    pub fn cell(&self, row: usize, col: usize) -> Option<&Value> {
        self.row(row)?.get(col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize) -> Vec<Row> {
        (0..n).map(|i| vec![Value::Int(i as i64)]).collect()
    }

    #[test]
    fn random_access_across_chunks() {
        let mut b = ResultBuffer::new(usize::MAX);
        b.push_rows(rows(ResultBuffer::CHUNK * 2 + 5));
        assert_eq!(b.len(), ResultBuffer::CHUNK * 2 + 5);
        for i in [0, 1, ResultBuffer::CHUNK - 1, ResultBuffer::CHUNK, ResultBuffer::CHUNK * 2 + 4] {
            assert_eq!(b.cell(i, 0), Some(&Value::Int(i as i64)), "row {i}");
        }
        assert!(b.row(b.len()).is_none());
    }

    #[test]
    fn appending_in_small_batches_keeps_order() {
        let mut b = ResultBuffer::new(usize::MAX);
        for k in 0..10 {
            b.push_rows((0..700).map(|i| vec![Value::Int((k * 700 + i) as i64)]).collect());
        }
        assert_eq!(b.cell(6999, 0), Some(&Value::Int(6999)));
        assert_eq!(b.cell(2048, 0), Some(&Value::Int(2048)));
    }

    #[test]
    fn limit_truncates_and_signals_stop() {
        let mut b = ResultBuffer::new(100);
        let more = b.push_rows(rows(150));
        assert!(!more);
        assert_eq!(b.len(), 100);
        assert!(b.truncated);
    }

    #[test]
    fn exact_limit_is_not_truncated_until_overflow() {
        let mut b = ResultBuffer::new(10);
        assert!(!b.push_rows(rows(10)));
        assert!(!b.truncated);
        b.push_rows(rows(1));
        assert!(b.truncated);
    }
}
