//! 把各驱动查出来的"一行一列 / 一行一个索引列 / 一行一个外键列"原始行组装成 TableDef。
//!
//! 为什么单独测：三个驱动共用这段分组逻辑。分错会表现为：复合主键丢列、多列索引被拆成多个、
//! 复合外键变成多个单列外键，导出的 DDL 或 Schema diff 随之错误。

use sqlkit::diff::{ColumnDef, ForeignKey, IndexDef, TableDef};

pub struct RawCol {
    pub table: String,
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub pk: bool,
}

/// 一行 = 某个索引的一列（调用方保证按列顺序给）
pub struct RawIdx {
    pub table: String,
    pub index: String,
    pub column: String,
    pub unique: bool,
}

/// 一行 = 某个外键约束的一列（按列顺序给）
pub struct RawFk {
    pub table: String,
    pub constraint: String,
    pub column: String,
    pub ref_table: String,
    pub ref_column: String,
}

pub fn assemble(tables: &[String], cols: Vec<RawCol>, idxs: Vec<RawIdx>, fks: Vec<RawFk>) -> Vec<TableDef> {
    tables
        .iter()
        .map(|t| {
            let columns = cols.iter().filter(|c| &c.table == t).map(|c| ColumnDef { name: c.name.clone(), type_name: c.type_name.clone(), nullable: c.nullable, default: c.default.clone(), pk: c.pk }).collect();
            let mut indexes: Vec<IndexDef> = vec![];
            for r in idxs.iter().filter(|r| &r.table == t) {
                match indexes.iter_mut().find(|i| i.name == r.index) {
                    Some(i) => i.columns.push(r.column.clone()),
                    None => indexes.push(IndexDef { name: r.index.clone(), columns: vec![r.column.clone()], unique: r.unique }),
                }
            }
            let mut foreign_keys: Vec<(String, ForeignKey)> = vec![];
            for r in fks.iter().filter(|r| &r.table == t) {
                match foreign_keys.iter_mut().find(|(n, _)| *n == r.constraint) {
                    Some((_, f)) => {
                        f.columns.push(r.column.clone());
                        f.ref_columns.push(r.ref_column.clone());
                    }
                    None => foreign_keys.push((r.constraint.clone(), ForeignKey { columns: vec![r.column.clone()], ref_table: r.ref_table.clone(), ref_columns: vec![r.ref_column.clone()] })),
                }
            }
            TableDef { name: t.clone(), columns, indexes, foreign_keys: foreign_keys.into_iter().map(|(_, f)| f).collect() }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc(t: &str, n: &str, pk: bool) -> RawCol {
        RawCol { table: t.into(), name: n.into(), type_name: "int".into(), nullable: !pk, default: None, pk }
    }

    #[test]
    fn groups_columns_by_table_keeping_order_and_composite_pk() {
        let defs = assemble(&["a".into(), "b".into()], vec![rc("a", "x", true), rc("b", "z", false), rc("a", "y", true)], vec![], vec![]);
        assert_eq!(defs[0].columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["x", "y"]);
        assert!(defs[0].columns.iter().all(|c| c.pk));
        assert_eq!(defs[1].columns.len(), 1);
    }

    #[test]
    fn multi_column_index_is_one_index() {
        let i = |c: &str| RawIdx { table: "t".into(), index: "idx".into(), column: c.into(), unique: true };
        let defs = assemble(&["t".into()], vec![rc("t", "a", false)], vec![i("a"), i("b")], vec![]);
        assert_eq!(defs[0].indexes.len(), 1);
        assert_eq!(defs[0].indexes[0].columns, ["a", "b"]);
        assert!(defs[0].indexes[0].unique);
    }

    #[test]
    fn composite_foreign_key_is_one_constraint_and_two_constraints_stay_two() {
        let f = |c: &str, n: &str, rc: &str| RawFk { table: "t".into(), constraint: n.into(), column: c.into(), ref_table: "p".into(), ref_column: rc.into() };
        let defs = assemble(&["t".into()], vec![], vec![], vec![f("a1", "fk1", "x"), f("a2", "fk1", "y"), f("b", "fk2", "z")]);
        assert_eq!(defs[0].foreign_keys.len(), 2);
        assert_eq!(defs[0].foreign_keys[0].columns, ["a1", "a2"]);
        assert_eq!(defs[0].foreign_keys[0].ref_columns, ["x", "y"]);
    }

    #[test]
    fn tables_without_anything_still_appear() {
        let defs = assemble(&["empty".into()], vec![], vec![], vec![]);
        assert_eq!(defs.len(), 1);
        assert!(defs[0].columns.is_empty());
    }
}
