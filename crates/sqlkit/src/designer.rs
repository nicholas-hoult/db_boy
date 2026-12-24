//! 表设计器：把「编辑后的列清单」翻译成可审查的 ALTER 语句。
//!
//! 为什么单独测：这是会在生产库上执行的 DDL。把「改名」误判成「删一列再加一列」
//! 会丢数据；SQLite 不能直接改列类型，必须重建表且要把旧数据拷过去；
//! 重名/空名/漏默认值要在生成前就拦住，而不是让数据库报一个看不懂的错。

use crate::diff::{to_sql, Change, ColumnDef, ForeignKey, IndexDef};
use crate::Dialect;

/// 编辑中的一列。`orig` 是它在原表里的列名（新增的列为 None）——靠它区分改名和删后新增。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedColumn {
    pub orig: Option<String>,
    pub def: ColumnDef,
}

/// 编辑中的一个索引。`orig` 是它在原表里的索引名（新增的为 None）——靠它区分「改了定义」和「新增」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedIndex {
    pub orig: Option<String>,
    pub def: IndexDef,
}

/// extra（MySQL 的自增 / 注释等）也参与比较；界面不编辑它，调用方要把原列的 extra 带进编辑后的列，否则会被当成「删掉了」。
fn same_def(a: &ColumnDef, b: &ColumnDef) -> bool {
    a.type_name.trim().eq_ignore_ascii_case(b.type_name.trim()) && a.nullable == b.nullable && a.default.as_deref().map(str::trim) == b.default.as_deref().map(str::trim) && a.extra.as_deref().map(str::trim) == b.extra.as_deref().map(str::trim)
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
    plan_columns(d, table, original, edited, &[], None)
}

/// `plan` 的内部版本：多带原表的外键，SQLite 重建表时用来把外键带到新表上。
fn plan_columns(d: Dialect, table: &str, original: &[ColumnDef], edited: &[EditedColumn], fks: &[ForeignKey], ddl: Option<&str>) -> Result<Vec<String>, &'static str> {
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
        if ddl.is_some_and(|s| !rebuild_losses(s).is_empty()) {
            return Err("designer.err_sqlite_rebuild_loss");
        }
        return rebuild_sqlite(table, original, edited, fks);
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
                // 只有 extra 不同时 PG 上无事可做，to_sql 返回空串
                let sql = to_sql(d, &Change::AlterColumn { table: table.into(), from, to: e.def.clone() });
                if !sql.is_empty() {
                    out.push(sql);
                }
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

/// 列和索引一起规划。索引语句的顺序：先删（含「改了定义」的旧索引）→ 列语句 → 再建，
/// 这样删列之前旧索引已不在，新索引建在新增 / 改名后的列上。错误值是 i18n 键。
#[allow(clippy::too_many_arguments)]
pub fn plan_all(d: Dialect, table: &str, original: &[ColumnDef], edited: &[EditedColumn], original_idx: &[IndexDef], edited_idx: &[EditedIndex], original_fks: &[ForeignKey], original_ddl: Option<&str>) -> Result<Vec<String>, &'static str> {
    let mut out_cols = plan_columns(d, table, original, edited, original_fks, original_ddl)?;

    // 索引里写的列名：已经是新列名就用它；写的是被改名的旧列名，按改名后的新名字算；都不是就是不存在的列
    let new_names: Vec<&str> = edited.iter().map(|e| e.def.name.as_str()).collect();
    let renames: Vec<(&str, &str)> = edited.iter().filter_map(|e| e.orig.as_deref().map(|o| (o, e.def.name.as_str()))).filter(|(o, n)| o != n).collect();
    let resolve = |c: &str| -> Option<String> {
        if new_names.contains(&c) {
            return Some(c.to_string());
        }
        renames.iter().find(|(o, _)| *o == c).map(|(_, n)| n.to_string())
    };

    let mut seen: Vec<String> = vec![];
    let mut resolved: Vec<EditedIndex> = vec![];
    for e in edited_idx {
        let name = e.def.name.trim();
        if name.is_empty() {
            return Err("designer.err_idx_name");
        }
        if e.def.columns.is_empty() || e.def.columns.iter().any(|c| c.trim().is_empty()) {
            return Err("designer.err_idx_cols");
        }
        let low = name.to_lowercase();
        if seen.contains(&low) {
            return Err("designer.err_idx_dup");
        }
        seen.push(low);
        let cols: Option<Vec<String>> = e.def.columns.iter().map(|c| resolve(c.trim())).collect();
        let cols = cols.ok_or("designer.err_idx_unknown_col")?;
        resolved.push(EditedIndex { orig: e.orig.clone(), def: IndexDef { name: name.to_string(), columns: cols, unique: e.def.unique } });
    }

    // 原有索引按改名后的列名比较；引用了已删列的原索引保持原样（它必然不等于任何编辑结果，要么被删、要么被上面的校验拦下）
    let mapped_orig = |i: &IndexDef| IndexDef { name: i.name.clone(), columns: i.columns.iter().map(|c| resolve(c).unwrap_or_else(|| c.clone())).collect(), unique: i.unique };
    let kept: Vec<&str> = resolved.iter().filter_map(|e| e.orig.as_deref()).collect();

    let mut drops: Vec<String> = vec![];
    let mut adds: Vec<IndexDef> = vec![];
    let mut unchanged: Vec<IndexDef> = vec![];
    for o in original_idx {
        if !kept.contains(&o.name.as_str()) {
            drops.push(to_sql(d, &Change::DropIndex { table: table.into(), name: o.name.clone() }));
        }
    }
    for e in &resolved {
        match e.orig.as_deref().and_then(|n| original_idx.iter().find(|o| o.name == n)) {
            Some(o) if mapped_orig(o) == e.def => unchanged.push(e.def.clone()),
            Some(o) => {
                drops.push(to_sql(d, &Change::DropIndex { table: table.into(), name: o.name.clone() }));
                adds.push(e.def.clone());
            }
            None => adds.push(e.def.clone()),
        }
    }

    // SQLite 重建表（DROP TABLE + 改名）会带走旧索引：没被用户删掉、没改动的也要重新建出来，所以不用再提醒手动重建
    if d == Dialect::Sqlite && out_cols.iter().any(|s| s.starts_with("DROP TABLE")) {
        out_cols.retain(|s| !s.starts_with("-- 注意：重建表不会带上"));
        let mut all = unchanged;
        all.append(&mut adds);
        adds = all;
    }

    let mut out = drops;
    out.append(&mut out_cols);
    out.extend(adds.into_iter().map(|idx| to_sql(d, &Change::AddIndex { table: table.into(), idx })));
    Ok(out)
}

/// SQLite 重建表会丢掉的、设计器没建模的内容。扫原库建表语句（连同触发器）里的关键字，
/// 跳过字符串、带引号的标识符和注释；返回命中的关键字（大写、去重、按出现顺序）。
pub fn rebuild_losses(ddl: &str) -> Vec<&'static str> {
    const WATCHED: [&str; 12] = ["CHECK", "AUTOINCREMENT", "UNIQUE", "GENERATED", "AS", "COLLATE", "WITHOUT", "STRICT", "DELETE", "UPDATE", "CONFLICT", "TRIGGER"];
    let chars: Vec<char> = ddl.chars().collect();
    let mut found: Vec<&'static str> = vec![];
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            // 字符串和带引号的标识符：跳到配对的收尾引号（连写两个引号是转义）
            '\'' | '"' | '`' => {
                i += 1;
                while i < chars.len() {
                    if chars[i] == c {
                        if chars.get(i + 1) == Some(&c) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            '[' => {
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                i += 1;
            }
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            }
            c if c.is_ascii_alphanumeric() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect::<String>().to_ascii_uppercase();
                if let Some(k) = WATCHED.iter().find(|k| **k == word) {
                    if !found.contains(k) {
                        found.push(k);
                    }
                }
            }
            _ => i += 1,
        }
    }
    found
}

/// SQLite 重建表：建新表 → 拷数据 → 删旧表 → 改名。只拷「原来就有」的列，新增列走默认值。
fn rebuild_sqlite(table: &str, original: &[ColumnDef], edited: &[EditedColumn], fks: &[ForeignKey]) -> Result<Vec<String>, &'static str> {
    let d = Dialect::Sqlite;
    let q = |s: &str| d.quote_ident(s);
    if edited.iter().any(|e| e.orig.is_none() && !e.def.nullable && e.def.default.is_none()) {
        return Err("designer.err_sqlite_notnull");
    }
    let tmp = format!("{table}__new");
    let defs: Vec<ColumnDef> = edited.iter().map(|e| e.def.clone()).collect();
    // 外键跟着列走：列被改名就用新名字，列被删掉这条外键也就没了
    let new_name = |c: &str| edited.iter().find(|e| e.orig.as_deref() == Some(c)).map(|e| e.def.name.clone());
    let foreign_keys: Vec<ForeignKey> = fks
        .iter()
        .filter_map(|f| {
            let columns: Option<Vec<String>> = f.columns.iter().map(|c| new_name(c)).collect();
            columns.map(|columns| ForeignKey { columns, ref_table: f.ref_table.clone(), ref_columns: f.ref_columns.clone() })
        })
        .collect();
    let create = to_sql(d, &Change::AddTable(crate::diff::TableDef { name: tmp.clone(), columns: defs, indexes: vec![], foreign_keys, native_ddl: None }));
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
        ColumnDef { name: n.into(), type_name: t.into(), nullable: true, default: None, pk: false, extra: None }
    }
    fn keep(c: &ColumnDef) -> EditedColumn {
        EditedColumn { orig: Some(c.name.clone()), def: c.clone() }
    }
    fn base() -> Vec<ColumnDef> {
        vec![ColumnDef { pk: true, nullable: false, ..col("id", "integer") }, col("name", "text"), col("note", "text")]
    }

    fn ix(n: &str, cols: &[&str], unique: bool) -> IndexDef {
        IndexDef { name: n.into(), columns: cols.iter().map(|c| c.to_string()).collect(), unique }
    }
    fn keep_ix(i: &IndexDef) -> EditedIndex {
        EditedIndex { orig: Some(i.name.clone()), def: i.clone() }
    }
    fn new_ix(i: IndexDef) -> EditedIndex {
        EditedIndex { orig: None, def: i }
    }
    #[test]
    fn rebuild_losses_finds_constraints_the_designer_cannot_keep() {
        let has = |ddl: &str, k: &str| rebuild_losses(ddl).contains(&k);
        assert!(has("CREATE TABLE t (a INTEGER, b INT CHECK (b > 0))", "CHECK"));
        assert!(has("create table t (id integer primary key autoincrement)", "AUTOINCREMENT"));
        assert!(has("CREATE TABLE t (a TEXT UNIQUE)", "UNIQUE"));
        assert!(has("CREATE TABLE t (a TEXT, UNIQUE (a))", "UNIQUE"));
        assert!(has("CREATE TABLE t (a INT, b INT GENERATED ALWAYS AS (a * 2))", "GENERATED"));
        assert!(has("CREATE TABLE t (a INT, b INT AS (a * 2) STORED)", "AS"));
        assert!(has("CREATE TABLE t (a TEXT COLLATE NOCASE)", "COLLATE"));
        assert!(has("CREATE TABLE t (a INT) WITHOUT ROWID", "WITHOUT"));
        assert!(has("CREATE TABLE t (a INT) STRICT", "STRICT"));
        assert!(has("CREATE TABLE t (p INT REFERENCES p(id) ON DELETE CASCADE)", "DELETE"));
        assert!(has("CREATE TABLE t (p INT REFERENCES p(id) ON UPDATE SET NULL)", "UPDATE"));
        assert!(has("CREATE TABLE t (a INT);\nCREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END", "TRIGGER"));
        assert!(has("CREATE TABLE t (a INT PRIMARY KEY ON CONFLICT REPLACE)", "CONFLICT"));
    }

    #[test]
    fn rebuild_losses_ignores_plain_tables_quotes_comments_and_longer_words() {
        assert!(rebuild_losses("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'x', p INT REFERENCES parent(id))").is_empty());
        // 字符串、带引号的列名、注释里出现关键字不算
        assert!(rebuild_losses("CREATE TABLE t (a TEXT DEFAULT 'check unique', \"unique\" INT, `check` INT, [delete] INT)").is_empty());
        assert!(rebuild_losses("CREATE TABLE t (\n  a INT -- unique check\n, /* autoincrement */ b INT)").is_empty());
        // 只是名字里带关键字
        assert!(rebuild_losses("CREATE TABLE t (update_time INT, unique_id INT, checked INT, as_of INT)").is_empty());
        assert!(rebuild_losses("").is_empty());
    }

    #[test]
    fn rebuild_losses_reports_each_keyword_once_in_order() {
        assert_eq!(rebuild_losses("CREATE TABLE t (a INT UNIQUE, b INT CHECK (b>0), c INT UNIQUE)"), vec!["UNIQUE", "CHECK"]);
    }

    fn ddl_plan(ddl: Option<&str>, e: &[EditedColumn]) -> Result<Vec<String>, &'static str> {
        plan_all(Dialect::Sqlite, "t", &base(), e, &[], &[], &[], ddl)
    }

    #[test]
    fn sqlite_type_change_is_refused_when_the_rebuild_would_lose_constraints() {
        let o = base();
        let mut e: Vec<EditedColumn> = o.iter().map(keep).collect();
        e[1].def.type_name = "varchar(50)".into();
        let ddl = "CREATE TABLE t (id integer primary key autoincrement, name text, note text CHECK (length(note) < 9))";
        assert_eq!(ddl_plan(Some(ddl), &e), Err("designer.err_sqlite_rebuild_loss"));
        // 主键变化同样要重建
        let mut p: Vec<EditedColumn> = o.iter().map(keep).collect();
        p[1].def.pk = true;
        assert_eq!(ddl_plan(Some(ddl), &p), Err("designer.err_sqlite_rebuild_loss"));
    }

    #[test]
    fn sqlite_type_change_still_rebuilds_when_nothing_would_be_lost_or_ddl_unknown() {
        let o = base();
        let mut e: Vec<EditedColumn> = o.iter().map(keep).collect();
        e[1].def.type_name = "varchar(50)".into();
        let plain = "CREATE TABLE t (id integer primary key, name text, note text)";
        assert!(ddl_plan(Some(plain), &e).unwrap().iter().any(|s| s.starts_with("DROP TABLE")));
        assert!(ddl_plan(None, &e).unwrap().iter().any(|s| s.starts_with("DROP TABLE")));
    }

    #[test]
    fn constraints_do_not_block_edits_that_need_no_rebuild() {
        let o = base();
        let ddl = Some("CREATE TABLE t (id integer primary key autoincrement, name text unique, note text)");
        // 只改名、只加列、只删列都走 ALTER，不重建，不该被拒
        let mut renamed: Vec<EditedColumn> = o.iter().map(keep).collect();
        renamed[2].def.name = "memo".into();
        assert_eq!(ddl_plan(ddl, &renamed).unwrap(), vec!["ALTER TABLE \"t\" RENAME COLUMN \"note\" TO \"memo\";".to_string()]);
        let mut added: Vec<EditedColumn> = o.iter().map(keep).collect();
        added.push(EditedColumn { orig: None, def: col("extra", "text") });
        assert!(ddl_plan(ddl, &added).is_ok());
        let dropped: Vec<EditedColumn> = o.iter().take(2).map(keep).collect();
        assert!(ddl_plan(ddl, &dropped).is_ok());
    }

    #[test]
    fn constraints_do_not_block_other_dialects() {
        let o = base();
        let mut e: Vec<EditedColumn> = o.iter().map(keep).collect();
        e[1].def.type_name = "varchar(50)".into();
        let ddl = Some("CREATE TABLE t (a int check (a > 0))");
        assert!(plan_all(Dialect::Postgres, "t", &o, &e, &[], &[], &[], ddl).is_ok());
        assert!(plan_all(Dialect::Mysql, "t", &o, &e, &[], &[], &[], ddl).is_ok());
    }

    fn all(d: Dialect, o: &[ColumnDef], e: &[EditedColumn], oi: &[IndexDef], ei: &[EditedIndex]) -> Result<Vec<String>, &'static str> {
        plan_all(d, "t", o, e, oi, ei, &[], None)
    }
    fn all_fk(d: Dialect, o: &[ColumnDef], e: &[EditedColumn], fks: &[ForeignKey]) -> Result<Vec<String>, &'static str> {
        plan_all(d, "t", o, e, &[], &[], fks, None)
    }
    fn fk(cols: &[&str], t: &str, rcols: &[&str]) -> ForeignKey {
        ForeignKey { columns: cols.iter().map(|c| c.to_string()).collect(), ref_table: t.into(), ref_columns: rcols.iter().map(|c| c.to_string()).collect() }
    }

    // 为什么测：SQLite 改列类型要重建表。重建时若不带上外键，表上的外键约束会悄悄消失，
    // 之后删父表行不再被拦、ER 图里的连线也没了——而用户只是改了一个列的类型。
    #[test]
    fn sqlite_rebuild_keeps_the_foreign_keys() {
        let o = vec![ColumnDef { pk: true, nullable: false, ..col("id", "integer") }, col("customer_id", "integer"), col("note", "text")];
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[2].def.type_name = "varchar(10)".into(); // 改别的列 → 重建表
        let sql = all_fk(Dialect::Sqlite, &o, &e, &[fk(&["customer_id"], "customers", &["id"])]).unwrap();
        let create = sql.iter().find(|s| s.starts_with("CREATE TABLE")).expect("重建表要先建新表");
        assert!(create.contains(r#"FOREIGN KEY ("customer_id") REFERENCES "customers" ("id")"#), "{create}");
    }

    #[test]
    fn sqlite_rebuild_follows_a_renamed_fk_column() {
        let o = vec![ColumnDef { pk: true, nullable: false, ..col("id", "integer") }, col("customer_id", "integer")];
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.name = "cust".into();
        e[1].def.type_name = "bigint".into();
        let sql = all_fk(Dialect::Sqlite, &o, &e, &[fk(&["customer_id"], "customers", &["id"])]).unwrap();
        let create = sql.iter().find(|s| s.starts_with("CREATE TABLE")).unwrap();
        assert!(create.contains(r#"FOREIGN KEY ("cust") REFERENCES "customers" ("id")"#), "{create}");
    }

    #[test]
    fn sqlite_rebuild_drops_a_fk_whose_column_was_removed() {
        let o = vec![ColumnDef { pk: true, nullable: false, ..col("id", "integer") }, col("customer_id", "integer"), col("note", "text")];
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e.remove(1); // 删掉外键列
        e[1].def.type_name = "varchar(10)".into(); // 同时触发重建
        let sql = all_fk(Dialect::Sqlite, &o, &e, &[fk(&["customer_id"], "customers", &["id"])]).unwrap();
        let create = sql.iter().find(|s| s.starts_with("CREATE TABLE")).unwrap();
        assert!(!create.contains("FOREIGN KEY"), "{create}");
    }

    #[test]
    fn other_dialects_never_touch_foreign_keys() {
        // PG / MySQL 增量改列，不重建表，外键本来就在
        let o = vec![ColumnDef { pk: true, nullable: false, ..col("id", "integer") }, col("customer_id", "integer"), col("note", "text")];
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[2].def.type_name = "varchar(10)".into();
        for d in [Dialect::Postgres, Dialect::Mysql] {
            let sql = all_fk(d, &o, &e, &[fk(&["customer_id"], "customers", &["id"])]).unwrap();
            assert!(!sql.iter().any(|s| s.contains("FOREIGN KEY") || s.starts_with("CREATE TABLE")), "{d:?} {sql:?}");
        }
    }

    // 为什么测：索引改动没动时不该生成任何语句，否则「打开设计器什么都没改」也会弹出一串 DROP / CREATE INDEX；
    // 而索引变动夹在列变动中间，顺序错了会在生产库上报错（给还没加的列建索引、删了列再删它的索引）。
    #[test]
    fn untouched_indexes_add_nothing() {
        let o = base();
        let e: Vec<_> = o.iter().map(keep).collect();
        let oi = vec![ix("i_name", &["name"], false), ix("u_note", &["note", "name"], true)];
        let ei: Vec<_> = oi.iter().map(keep_ix).collect();
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            assert_eq!(all(d, &o, &e, &oi, &ei).unwrap(), Vec::<String>::new(), "{d:?}");
        }
    }

    #[test]
    fn new_index_is_created_after_the_column_statements() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e.push(EditedColumn { orig: None, def: col("age", "integer") });
        let ei = vec![new_ix(ix("i_age", &["age"], false))];
        let sql = all(Dialect::Postgres, &o, &e, &[], &ei).unwrap();
        assert_eq!(sql, vec![r#"ALTER TABLE "t" ADD COLUMN "age" integer;"#, r#"CREATE INDEX "i_age" ON "t" ("age");"#]);
    }

    #[test]
    fn removed_index_is_dropped_before_the_column_statements() {
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e.remove(2); // 删 note 列
        let oi = vec![ix("i_note", &["note"], false)];
        let sql = all(Dialect::Mysql, &o, &e, &oi, &[]).unwrap();
        assert_eq!(sql, vec!["DROP INDEX `i_note` ON `t`;", "ALTER TABLE `t` DROP COLUMN `note`;"]);
    }

    #[test]
    fn changed_index_is_dropped_then_recreated_under_the_new_definition() {
        let o = base();
        let e: Vec<_> = o.iter().map(keep).collect();
        let oi = vec![ix("i_name", &["name"], false)];
        // 改成唯一 + 多一列；同时改名
        let ei = vec![EditedIndex { orig: Some("i_name".into()), def: ix("u_name_note", &["name", "note"], true) }];
        let sql = all(Dialect::Postgres, &o, &e, &oi, &ei).unwrap();
        assert_eq!(sql, vec![r#"DROP INDEX "i_name";"#, r#"CREATE UNIQUE INDEX "u_name_note" ON "t" ("name", "note");"#]);
    }

    #[test]
    fn renaming_an_indexed_column_does_not_touch_the_index() {
        // 数据库在 RENAME COLUMN 时会自动更新索引；索引框里还写着旧列名也不该报错、不该重建
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.name = "full_name".into();
        let oi = vec![ix("i_name", &["name"], false)];
        let ei: Vec<_> = oi.iter().map(keep_ix).collect(); // 仍写旧列名 name
        let sql = all(Dialect::Postgres, &o, &e, &oi, &ei).unwrap();
        assert_eq!(sql, vec![r#"ALTER TABLE "t" RENAME COLUMN "name" TO "full_name";"#]);
    }

    #[test]
    fn index_validation_errors_are_i18n_keys() {
        let o = base();
        let e: Vec<_> = o.iter().map(keep).collect();
        let run = |ei: Vec<EditedIndex>| all(Dialect::Postgres, &o, &e, &[], &ei);
        assert_eq!(run(vec![new_ix(ix("  ", &["name"], false))]), Err("designer.err_idx_name"));
        assert_eq!(run(vec![new_ix(ix("i", &[], false))]), Err("designer.err_idx_cols"));
        assert_eq!(run(vec![new_ix(ix("i", &["nope"], false))]), Err("designer.err_idx_unknown_col"));
        assert_eq!(run(vec![new_ix(ix("i", &["name"], false)), new_ix(ix("I", &["note"], false))]), Err("designer.err_idx_dup"));
    }

    #[test]
    fn index_still_pointing_at_a_dropped_column_is_rejected() {
        // 删了 note 列、却还留着引用它的索引：生成语句前就拦住，而不是让数据库报错
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e.remove(2);
        let oi = vec![ix("i_note", &["note"], false)];
        let ei: Vec<_> = oi.iter().map(keep_ix).collect();
        assert_eq!(all(Dialect::Postgres, &o, &e, &oi, &ei), Err("designer.err_idx_unknown_col"));
    }

    #[test]
    fn sqlite_rebuild_recreates_the_surviving_indexes() {
        // SQLite 改列类型要重建表，旧索引随旧表一起没了：必须把保留的索引重新建出来，而不是只留一句「注意」
        let o = base();
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[1].def.type_name = "varchar(20)".into();
        let oi = vec![ix("i_name", &["name"], false), ix("i_gone", &["note"], false)];
        let ei = vec![keep_ix(&oi[0])]; // 用户删掉了 i_gone
        let sql = all(Dialect::Sqlite, &o, &e, &oi, &ei).unwrap();
        assert!(sql.iter().any(|s| s.starts_with("DROP TABLE")), "{sql:?}");
        assert_eq!(sql.last().unwrap(), r#"CREATE INDEX "i_name" ON "t" ("name");"#, "{sql:?}");
        assert!(!sql.iter().any(|s| s.contains("i_gone") && s.starts_with("CREATE")), "{sql:?}");
        assert!(!sql.iter().any(|s| s.starts_with("-- 注意：重建表不会带上")), "已经重新建出来了，就不该再提醒用户手动重建：{sql:?}");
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

    /// 为什么测：MySQL 的 MODIFY COLUMN 会整列替换。用户在设计器里只把 id 改成 bigint、或把 name 改成可空，
    /// 原来生成的语句不带 AUTO_INCREMENT / COMMENT，执行后 id 不再自增、注释被清空，界面上却没有任何提示。
    #[test]
    fn mysql_type_or_null_change_keeps_auto_increment_and_comment() {
        let o = vec![
            ColumnDef { pk: true, nullable: false, extra: Some("AUTO_INCREMENT COMMENT '编号'".into()), ..col("id", "int") },
            ColumnDef { nullable: false, extra: Some("COMMENT '姓名'".into()), ..col("name", "varchar(20)") },
        ];
        let mut e: Vec<_> = o.iter().map(keep).collect();
        e[0].def.type_name = "bigint".into();
        e[1].def.nullable = true;
        assert_eq!(
            plan(Dialect::Mysql, "t", &o, &e).unwrap(),
            vec!["ALTER TABLE `t` MODIFY COLUMN `id` bigint NOT NULL AUTO_INCREMENT COMMENT '编号';", "ALTER TABLE `t` MODIFY COLUMN `name` varchar(20) COMMENT '姓名';"]
        );
        // 什么都没改：带 extra 的列不该被当成变了
        let untouched: Vec<_> = o.iter().map(keep).collect();
        assert_eq!(plan(Dialect::Mysql, "t", &o, &untouched).unwrap(), Vec::<String>::new());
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
