//! Schema diff：比较两份表结构，生成把「左」迁移成「右」的变更与 SQL。
//!
//! 为什么单独测：这是会被拿去在生产库上执行的 DDL。漏掉删除/多生成一条 DROP、
//! 类型大小写不同被当成变更、或标识符没转义，都是事故。

use crate::Dialect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub pk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDef {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDef {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub indexes: Vec<IndexDef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    AddTable(TableDef),
    DropTable(String),
    AddColumn { table: String, col: ColumnDef },
    DropColumn { table: String, name: String },
    AlterColumn { table: String, from: ColumnDef, to: ColumnDef },
    AddIndex { table: String, idx: IndexDef },
    DropIndex { table: String, name: String },
}

fn same_col(a: &ColumnDef, b: &ColumnDef) -> bool {
    a.type_name.trim().eq_ignore_ascii_case(b.type_name.trim()) && a.nullable == b.nullable && a.default.as_deref().map(str::trim) == b.default.as_deref().map(str::trim)
}

/// 把「左」迁移成「右」。顺序：先建（表/列/索引），再改，最后删——迁移中途失败时不会先丢数据。
pub fn diff(left: &[TableDef], right: &[TableDef]) -> Vec<Change> {
    let (mut adds, mut alters, mut drops) = (vec![], vec![], vec![]);
    for r in right {
        match left.iter().find(|l| l.name == r.name) {
            None => {
                adds.push(Change::AddTable(r.clone()));
                for idx in &r.indexes {
                    adds.push(Change::AddIndex { table: r.name.clone(), idx: idx.clone() });
                }
            }
            Some(l) => {
                for c in &r.columns {
                    match l.columns.iter().find(|x| x.name == c.name) {
                        None => adds.push(Change::AddColumn { table: r.name.clone(), col: c.clone() }),
                        Some(old) if !same_col(old, c) => alters.push(Change::AlterColumn { table: r.name.clone(), from: old.clone(), to: c.clone() }),
                        _ => {}
                    }
                }
                for c in &l.columns {
                    if !r.columns.iter().any(|x| x.name == c.name) {
                        drops.push(Change::DropColumn { table: r.name.clone(), name: c.name.clone() });
                    }
                }
                for i in &r.indexes {
                    match l.indexes.iter().find(|x| x.name == i.name) {
                        None => adds.push(Change::AddIndex { table: r.name.clone(), idx: i.clone() }),
                        Some(old) if old != i => {
                            drops.push(Change::DropIndex { table: r.name.clone(), name: old.name.clone() });
                            adds.push(Change::AddIndex { table: r.name.clone(), idx: i.clone() });
                        }
                        _ => {}
                    }
                }
                for i in &l.indexes {
                    if !r.indexes.iter().any(|x| x.name == i.name) {
                        drops.push(Change::DropIndex { table: r.name.clone(), name: i.name.clone() });
                    }
                }
            }
        }
    }
    for l in left {
        if !right.iter().any(|r| r.name == l.name) {
            drops.push(Change::DropTable(l.name.clone()));
        }
    }
    // 删除里：索引、列先于表
    drops.sort_by_key(|c| match c {
        Change::DropIndex { .. } => 0,
        Change::DropColumn { .. } => 1,
        _ => 2,
    });
    adds.into_iter().chain(alters).chain(drops).collect()
}

fn col_sql(d: Dialect, c: &ColumnDef) -> String {
    let mut s = format!("{} {}", d.quote_ident(&c.name), c.type_name);
    if !c.nullable {
        s.push_str(" NOT NULL");
    }
    if let Some(def) = &c.default {
        s.push_str(&format!(" DEFAULT {def}"));
    }
    s
}

pub fn to_sql(d: Dialect, c: &Change) -> String {
    let q = |s: &str| d.quote_ident(s);
    match c {
        Change::AddTable(t) => {
            let mut lines: Vec<String> = t.columns.iter().map(|c| format!("  {}", col_sql(d, c))).collect();
            let pks: Vec<String> = t.columns.iter().filter(|c| c.pk).map(|c| q(&c.name)).collect();
            if !pks.is_empty() {
                lines.push(format!("  PRIMARY KEY ({})", pks.join(", ")));
            }
            format!("CREATE TABLE {} (\n{}\n);", q(&t.name), lines.join(",\n"))
        }
        Change::DropTable(t) => format!("DROP TABLE {};", q(t)),
        Change::AddColumn { table, col } => format!("ALTER TABLE {} ADD COLUMN {};", q(table), col_sql(d, col)),
        Change::DropColumn { table, name } => format!("ALTER TABLE {} DROP COLUMN {};", q(table), q(name)),
        Change::AlterColumn { table, from, to } => match d {
            Dialect::Postgres => {
                let n = q(&to.name);
                let mut parts = vec![];
                if !from.type_name.trim().eq_ignore_ascii_case(to.type_name.trim()) {
                    parts.push(format!("ALTER COLUMN {n} TYPE {}", to.type_name));
                }
                if from.nullable != to.nullable {
                    parts.push(format!("ALTER COLUMN {n} {} NOT NULL", if to.nullable { "DROP" } else { "SET" }));
                }
                if from.default != to.default {
                    parts.push(match &to.default {
                        Some(v) => format!("ALTER COLUMN {n} SET DEFAULT {v}"),
                        None => format!("ALTER COLUMN {n} DROP DEFAULT"),
                    });
                }
                format!("ALTER TABLE {} {};", q(table), parts.join(", "))
            }
            Dialect::Mysql => format!("ALTER TABLE {} MODIFY COLUMN {};", q(table), col_sql(d, to)),
            Dialect::Sqlite => format!("-- SQLite 不支持 ALTER COLUMN，需要重建表 {}：{}", q(table), col_sql(d, to)),
        },
        Change::AddIndex { table, idx } => format!("CREATE {}INDEX {} ON {} ({});", if idx.unique { "UNIQUE " } else { "" }, q(&idx.name), q(table), idx.columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")),
        Change::DropIndex { table, name } => match d {
            Dialect::Mysql => format!("DROP INDEX {} ON {};", q(name), q(table)),
            _ => format!("DROP INDEX {};", q(name)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(n: &str, t: &str) -> ColumnDef {
        ColumnDef { name: n.into(), type_name: t.into(), nullable: true, default: None, pk: false }
    }
    fn table(n: &str, cols: Vec<ColumnDef>) -> TableDef {
        TableDef { name: n.into(), columns: cols, indexes: vec![] }
    }

    #[test]
    fn identical_schemas_have_no_changes_even_if_type_case_differs() {
        let a = vec![table("t", vec![col("id", "INTEGER")])];
        let b = vec![table("t", vec![col("id", "integer")])];
        assert!(diff(&a, &b).is_empty());
    }

    #[test]
    fn detects_add_and_drop_table() {
        let a = vec![table("old", vec![col("id", "int")])];
        let b = vec![table("new", vec![col("id", "int")])];
        let ch = diff(&a, &b);
        assert!(ch.contains(&Change::DropTable("old".into())));
        assert!(ch.iter().any(|c| matches!(c, Change::AddTable(t) if t.name == "new")));
    }

    #[test]
    fn detects_column_add_drop_alter() {
        let a = vec![table("t", vec![col("id", "int"), col("gone", "text"), col("n", "int")])];
        let mut changed = col("n", "bigint");
        changed.nullable = false;
        let b = vec![table("t", vec![col("id", "int"), col("n", "bigint"), col("fresh", "text")])];
        let b = vec![TableDef { columns: vec![b[0].columns[0].clone(), changed.clone(), b[0].columns[2].clone()], ..b[0].clone() }];
        let ch = diff(&a, &b);
        assert!(ch.contains(&Change::DropColumn { table: "t".into(), name: "gone".into() }));
        assert!(ch.contains(&Change::AddColumn { table: "t".into(), col: col("fresh", "text") }));
        assert!(ch.iter().any(|c| matches!(c, Change::AlterColumn { to, .. } if to == &changed)));
        assert_eq!(ch.len(), 3);
    }

    #[test]
    fn detects_index_changes() {
        let mut a = table("t", vec![col("id", "int")]);
        let mut b = a.clone();
        a.indexes.push(IndexDef { name: "old_idx".into(), columns: vec!["id".into()], unique: false });
        b.indexes.push(IndexDef { name: "new_idx".into(), columns: vec!["id".into()], unique: true });
        let ch = diff(&[a], &[b]);
        assert!(ch.contains(&Change::DropIndex { table: "t".into(), name: "old_idx".into() }));
        assert!(ch.iter().any(|c| matches!(c, Change::AddIndex { idx, .. } if idx.name == "new_idx")));
    }

    #[test]
    fn drops_are_ordered_after_adds_for_safety() {
        // 先建后删：迁移中途失败时不会先丢数据
        let a = vec![table("old", vec![col("id", "int")])];
        let b = vec![table("new", vec![col("id", "int")])];
        let ch = diff(&a, &b);
        let add = ch.iter().position(|c| matches!(c, Change::AddTable(_))).unwrap();
        let drop = ch.iter().position(|c| matches!(c, Change::DropTable(_))).unwrap();
        assert!(add < drop);
    }

    #[test]
    fn sql_generation_quotes_and_dialects() {
        let c = Change::AddColumn { table: "t".into(), col: ColumnDef { name: "n".into(), type_name: "int".into(), nullable: false, default: Some("0".into()), pk: false } };
        assert_eq!(to_sql(Dialect::Postgres, &c), "ALTER TABLE \"t\" ADD COLUMN \"n\" int NOT NULL DEFAULT 0;");
        assert_eq!(to_sql(Dialect::Mysql, &c), "ALTER TABLE `t` ADD COLUMN `n` int NOT NULL DEFAULT 0;");
        assert_eq!(to_sql(Dialect::Postgres, &Change::DropTable("t".into())), "DROP TABLE \"t\";");
        assert_eq!(to_sql(Dialect::Postgres, &Change::DropColumn { table: "t".into(), name: "c".into() }), "ALTER TABLE \"t\" DROP COLUMN \"c\";");
        let idx = Change::AddIndex { table: "t".into(), idx: IndexDef { name: "i".into(), columns: vec!["a".into(), "b".into()], unique: true } };
        assert_eq!(to_sql(Dialect::Postgres, &idx), "CREATE UNIQUE INDEX \"i\" ON \"t\" (\"a\", \"b\");");
        assert_eq!(to_sql(Dialect::Mysql, &Change::DropIndex { table: "t".into(), name: "i".into() }), "DROP INDEX `i` ON `t`;");
        assert_eq!(to_sql(Dialect::Postgres, &Change::DropIndex { table: "t".into(), name: "i".into() }), "DROP INDEX \"i\";");
    }

    #[test]
    fn create_table_includes_primary_key() {
        let mut id = col("id", "integer");
        id.pk = true;
        id.nullable = false;
        let t = table("users", vec![id, col("name", "text")]);
        assert_eq!(to_sql(Dialect::Postgres, &Change::AddTable(t)), "CREATE TABLE \"users\" (\n  \"id\" integer NOT NULL,\n  \"name\" text,\n  PRIMARY KEY (\"id\")\n);");
    }

    #[test]
    fn alter_column_differs_per_dialect() {
        let from = col("n", "int");
        let mut to = col("n", "bigint");
        to.nullable = false;
        let c = Change::AlterColumn { table: "t".into(), from, to };
        assert_eq!(to_sql(Dialect::Postgres, &c), "ALTER TABLE \"t\" ALTER COLUMN \"n\" TYPE bigint, ALTER COLUMN \"n\" SET NOT NULL;");
        assert_eq!(to_sql(Dialect::Mysql, &c), "ALTER TABLE `t` MODIFY COLUMN `n` bigint NOT NULL;");
    }
}
