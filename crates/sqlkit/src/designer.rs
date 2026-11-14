//! 表设计器：把「编辑后的列清单」翻译成可审查的 ALTER 语句。
//!
//! 为什么单独测：这是会在生产库上执行的 DDL。把「改名」误判成「删一列再加一列」
//! 会丢数据；SQLite 不能直接改列类型，必须重建表且要把旧数据拷过去；
//! 重名/空名/漏默认值要在生成前就拦住，而不是让数据库报一个看不懂的错。

use crate::diff::{to_sql, Change, ColumnDef};
use crate::Dialect;

/// 编辑中的一列。`orig` 是它在原表里的列名（新增的列为 None）——靠它区分改名和删后新增。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedColumn {
    pub orig: Option<String>,
    pub def: ColumnDef,
}

fn same_def(a: &ColumnDef, b: &ColumnDef) -> bool {
    a.type_name.trim().eq_ignore_ascii_case(b.type_name.trim()) && a.nullable == b.nullable && a.default.as_deref().map(str::trim) == b.default.as_deref().map(str::trim)
}

fn validate(edited: &[EditedColumn]) -> Result<(), &'static str> {
    let mut seen: Vec<String> = vec![];
    for e in edited {
        let n = e.def.name.trim();
        if n.is_empty() {
            return Err("designer.err_empty_name");
        }
        if e.def.type_name.trim().is_empty() {
            return Err("designer.err_empty_type");
        }
        let low = n.to_lowercase();
        if seen.contains(&low) {
            return Err("designer.err_dup_name");
        }
        seen.push(low);
    }
    if edited.is_empty() {
        return Err("designer.err_no_columns");
    }
    Ok(())
}

/// 生成把 `original` 改成 `edited` 的语句序列。顺序：改名 → 改定义 → 新增 → 删除（删除放最后，中途失败不会先丢数据）。
/// 错误值是 i18n 键。
pub fn plan(d: Dialect, table: &str, original: &[ColumnDef], edited: &[EditedColumn]) -> Result<Vec<String>, &'static str> {
    validate(edited)?;
    let q = |s: &str| d.quote_ident(s);
    let find_orig = |name: &str| original.iter().find(|c| c.name == name);

    let kept: Vec<&str> = edited.iter().filter_map(|e| e.orig.as_deref()).collect();
    let dropped: Vec<&ColumnDef> = original.iter().filter(|c| !kept.contains(&c.name.as_str())).collect();
    let pk_before: Vec<&str> = original.iter().filter(|c| c.pk).map(|c| c.name.as_str()).collect();
    // 比较主键时用新名字对应的旧名字，避免改名被当成主键变化
    let pk_after: Vec<&str> = edited.iter().filter(|e| e.def.pk).map(|e| e.orig.as_deref().unwrap_or(e.def.name.as_str())).collect();
    let pk_changed = {
        let mut a = pk_before.clone();
        let mut b = pk_after.clone();
        a.sort();
        b.sort();
        a != b || edited.iter().any(|e| e.def.pk && e.orig.is_none())
    };
    let any_alter = edited.iter().any(|e| e.orig.as_deref().and_then(find_orig).is_some_and(|o| !same_def(o, &e.def)));

    if d == Dialect::Sqlite && (any_alter || pk_changed) {
        return rebuild_sqlite(table, original, edited);
    }

    let mut out = vec![];
    for e in edited {
        if let Some(o) = e.orig.as_deref().and_then(find_orig) {
            if o.name != e.def.name {
                out.push(format!("ALTER TABLE {} RENAME COLUMN {} TO {};", q(table), q(&o.name), q(&e.def.name)));
            }
        }
    }
    for e in edited {
        if let Some(o) = e.orig.as_deref().and_then(find_orig) {
            if !same_def(o, &e.def) {
                let from = ColumnDef { name: e.def.name.clone(), ..o.clone() };
                out.push(to_sql(d, &Change::AlterColumn { table: table.into(), from, to: e.def.clone() }));
            }
        }
    }
    if pk_changed {
        let cols: Vec<String> = edited.iter().filter(|e| e.def.pk).map(|e| q(&e.def.name)).collect();
        match d {
            Dialect::Mysql => out.push(format!("ALTER TABLE {} DROP PRIMARY KEY{};", q(table), if cols.is_empty() { String::new() } else { format!(", ADD PRIMARY KEY ({})", cols.join(", ")) })),
            _ => {
                if !pk_before.is_empty() {
                    out.push(format!("ALTER TABLE {} DROP CONSTRAINT {};", q(table), q(&format!("{table}_pkey"))));
                }
                if !cols.is_empty() {
                    out.push(format!("ALTER TABLE {} ADD PRIMARY KEY ({});", q(table), cols.join(", ")));
                }
            }
        }
    }
    for e in edited.iter().filter(|e| e.orig.is_none()) {
        if d == Dialect::Sqlite && !e.def.nullable && e.def.default.is_none() {
            return Err("designer.err_sqlite_notnull");
        }
        out.push(to_sql(d, &Change::AddColumn { table: table.into(), col: e.def.clone() }));
    }
    for c in dropped {
        out.push(to_sql(d, &Change::DropColumn { table: table.into(), name: c.name.clone() }));
    }
    Ok(out)
}

/// SQLite 重建表：建新表 → 拷数据 → 删旧表 → 改名。只拷「原来就有」的列，新增列走默认值。
fn rebuild_sqlite(table: &str, original: &[ColumnDef], edited: &[EditedColumn]) -> Result<Vec<String>, &'static str> {
    let d = Dialect::Sqlite;
    let q = |s: &str| d.quote_ident(s);
    if edited.iter().any(|e| e.orig.is_none() && !e.def.nullable && e.def.default.is_none()) {
        return Err("designer.err_sqlite_notnull");
    }
    let tmp = format!("{table}__new");
    let defs: Vec<ColumnDef> = edited.iter().map(|e| e.def.clone()).collect();
    let create = to_sql(d, &Change::AddTable(crate::diff::TableDef { name: tmp.clone(), columns: defs, indexes: vec![], foreign_keys: vec![] }));
    let pairs: Vec<(&str, &str)> = edited.iter().filter_map(|e| e.orig.as_deref().filter(|o| original.iter().any(|c| c.name == *o)).map(|o| (o, e.def.name.as_str()))).collect();
    let mut out = vec![create];
    if !pairs.is_empty() {
        out.push(format!(
            "INSERT INTO {} ({}) SELECT {} FROM {};",
            q(&tmp),
            pairs.iter().map(|(_, n)| q(n)).collect::<Vec<_>>().join(", "),
            pairs.iter().map(|(o, _)| q(o)).collect::<Vec<_>>().join(", "),
            q(table)
        ));
    }
    out.push(format!("DROP TABLE {};", q(table)));
    out.push(format!("ALTER TABLE {} RENAME TO {};", q(&tmp), q(table)));
    out.push("-- 注意：重建表不会带上原有索引，需要的话请重新创建。".into());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(n: &str, t: &str) -> ColumnDef {
        ColumnDef { name: n.into(), type_name: t.into(), nullable: true, default: None, pk: false }
    }
    fn keep(c: &ColumnDef) -> EditedColumn {
        EditedColumn { orig: Some(c.name.clone()), def: c.clone() }
    }
    fn base() -> Vec<ColumnDef> {
        vec![ColumnDef { pk: true, nullable: false, ..col("id", "integer") }, col("name", "text"), col("note", "text")]
    }

    #[test]
    fn no_edits_no_statements() {
        let o = base();
        let e: Vec<_> = o.iter().map(keep).collect();
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            assert_eq!(plan(d, "t", &o, &e).unwrap(), Vec::<String>::new());
        }
    }

    #[test]
    fn rename_is_a_rename_not_drop_plus_add() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.name = "full_name".into();
        let sql = plan(Dialect::Postgres, "t", &o, &e).unwrap();
        assert_eq!(sql, vec![r#"ALTER TABLE "t" RENAME COLUMN "name" TO "full_name";"#]);
    }

    #[test]
    fn add_and_drop_with_drop_last() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e.remove(2); // 删 note
        e.push(EditedColumn { orig: None, def: col("age", "integer") });
        let sql = plan(Dialect::Mysql, "t", &o, &e).unwrap();
        assert_eq!(sql, vec!["ALTER TABLE `t` ADD COLUMN `age` integer;", "ALTER TABLE `t` DROP COLUMN `note`;"]);
    }

    #[test]
    fn type_change_per_dialect() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.type_name = "varchar(50)".into();
        assert_eq!(plan(Dialect::Postgres, "t", &o, &e).unwrap(), vec![r#"ALTER TABLE "t" ALTER COLUMN "name" TYPE varchar(50);"#]);
        assert_eq!(plan(Dialect::Mysql, "t", &o, &e).unwrap(), vec!["ALTER TABLE `t` MODIFY COLUMN `name` varchar(50);"]);
    }

    #[test]
    fn sqlite_type_change_rebuilds_table_and_copies_data() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.type_name = "varchar(50)".into();
        e[1].def.name = "title".into(); // 改名 + 改类型一起
        let sql = plan(Dialect::Sqlite, "t", &o, &e).unwrap();
        assert!(sql[0].starts_with(r#"CREATE TABLE "t__new""#), "{sql:?}");
        assert!(sql[0].contains(r#""title" varchar(50)"#));
        assert_eq!(sql[1], r#"INSERT INTO "t__new" ("id", "title", "note") SELECT "id", "name", "note" FROM "t";"#);
        assert_eq!(sql[2], r#"DROP TABLE "t";"#);
        assert_eq!(sql[3], r#"ALTER TABLE "t__new" RENAME TO "t";"#);
    }

    #[test]
    fn sqlite_plain_rename_add_drop_stay_incremental() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.name = "n2".into();
        e.remove(2);
        e.push(EditedColumn { orig: None, def: col("x", "text") });
        let sql = plan(Dialect::Sqlite, "t", &o, &e).unwrap();
        assert!(sql.iter().all(|s| !s.contains("DROP TABLE")), "{sql:?}");
        assert_eq!(sql.len(), 3);
    }

    #[test]
    fn primary_key_change() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.pk = true;
        e[1].def.nullable = false;
        let sql = plan(Dialect::Postgres, "t", &o, &e).unwrap();
        assert!(sql.contains(&r#"ALTER TABLE "t" DROP CONSTRAINT "t_pkey";"#.to_string()), "{sql:?}");
        assert!(sql.contains(&r#"ALTER TABLE "t" ADD PRIMARY KEY ("id", "name");"#.to_string()), "{sql:?}");
        let sql = plan(Dialect::Mysql, "t", &o, &e).unwrap();
        assert!(sql.contains(&"ALTER TABLE `t` DROP PRIMARY KEY, ADD PRIMARY KEY (`id`, `name`);".to_string()), "{sql:?}");
    }

    #[test]
    fn renaming_a_pk_column_is_not_a_pk_change() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[0].def.name = "uid".into();
        let sql = plan(Dialect::Postgres, "t", &o, &e).unwrap();
        assert_eq!(sql, vec![r#"ALTER TABLE "t" RENAME COLUMN "id" TO "uid";"#]);
    }

    #[test]
    fn invalid_input_is_rejected_before_any_sql() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.name = "  ".into();
        assert_eq!(plan(Dialect::Postgres, "t", &o, &e).unwrap_err(), "designer.err_empty_name");
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[2].def.name = "NAME".into(); // 与 name 重名（不区分大小写）
        assert_eq!(plan(Dialect::Postgres, "t", &o, &e).unwrap_err(), "designer.err_dup_name");
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.type_name = "".into();
        assert_eq!(plan(Dialect::Postgres, "t", &o, &e).unwrap_err(), "designer.err_empty_type");
        assert_eq!(plan(Dialect::Postgres, "t", &o, &[]).unwrap_err(), "designer.err_no_columns");
    }

    #[test]
    fn sqlite_cannot_add_not_null_column_without_default() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e.push(EditedColumn { orig: None, def: ColumnDef { nullable: false, ..col("must", "integer") } });
        assert_eq!(plan(Dialect::Sqlite, "t", &o, &e).unwrap_err(), "designer.err_sqlite_notnull");
        e[3].def.default = Some("0".into());
        assert!(plan(Dialect::Sqlite, "t", &o, &e).is_ok());
    }

    #[test]
    fn identifiers_are_quoted() {
        let o = vec![col("a\"b", "text")];
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[0].def.name = "c d".into();
        let sql = plan(Dialect::Postgres, "we\"ird", &o, &e).unwrap();
        assert_eq!(sql, vec![r#"ALTER TABLE "we""ird" RENAME COLUMN "a""b" TO "c d";"#]);
    }
}
