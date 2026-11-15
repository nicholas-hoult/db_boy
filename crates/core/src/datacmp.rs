//! 把查询结果转成数据比对用的表（`sqlkit::datadiff::DataTable`）。
//!
//! 为什么单独测：二进制列没法用 SQL 字面量可靠地写回，也很难比较；
//! 若悄悄把它们转成文本，同步语句会把 BLOB 写成一串十六进制文本，等于破坏目标数据。
//! 所以这类列整列剔除，并告诉调用方哪些列被剔除了。

use crate::value::{Column, Value};
use sqlkit::datadiff::DataTable;

/// 返回 (表, 因含二进制值而剔除的列名)
pub fn to_table(cols: &[Column], rows: &[Vec<Value>]) -> (DataTable, Vec<String>) {
    let drop: Vec<bool> = (0..cols.len()).map(|i| rows.iter().any(|r| matches!(r.get(i), Some(Value::Bytes(_))))).collect();
    let keep: Vec<usize> = (0..cols.len()).filter(|&i| !drop[i]).collect();
    let columns = keep.iter().map(|&i| cols[i].name.clone()).collect();
    let rows = rows.iter().map(|r| keep.iter().map(|&i| r.get(i).and_then(Value::to_lit).unwrap_or(sqlkit::dml::Lit::Null)).collect()).collect();
    let dropped = (0..cols.len()).filter(|&i| drop[i]).map(|i| cols[i].name.clone()).collect();
    (DataTable { columns, rows }, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlkit::dml::Lit;

    fn col(n: &str) -> Column {
        Column { name: n.into(), type_name: String::new() }
    }

    #[test]
    fn binary_columns_are_dropped_whole_and_reported() {
        let cols = [col("id"), col("blob"), col("name")];
        let rows = vec![vec![Value::Int(1), Value::Bytes(vec![1u8, 2].into()), Value::Text("a".into())], vec![Value::Int(2), Value::Null, Value::Text("b".into())]];
        let (t, dropped) = to_table(&cols, &rows);
        assert_eq!(t.columns, vec!["id", "name"]);
        assert_eq!(dropped, vec!["blob"]);
        assert_eq!(t.rows[1], vec![Lit::Int(2), Lit::Text("b".into())], "第二行的 blob 是 NULL，但列仍整体剔除，行宽要一致");
    }

    #[test]
    fn values_map_to_literals_and_json_becomes_text() {
        let cols = [col("a"), col("b"), col("c"), col("d")];
        let rows = vec![vec![Value::Bool(true), Value::Float(1.5), Value::Json("{\"x\":1}".into()), Value::Null]];
        let (t, dropped) = to_table(&cols, &rows);
        assert!(dropped.is_empty());
        assert_eq!(t.rows[0], vec![Lit::Bool(true), Lit::Float(1.5), Lit::Text("{\"x\":1}".into()), Lit::Null]);
    }
}
