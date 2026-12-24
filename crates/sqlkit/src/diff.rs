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
    /// MySQL 改列（`MODIFY COLUMN` 会用新定义整个替换旧列）时必须原样带上的列属性，已是 SQL 片段：
    /// `AUTO_INCREMENT`、`ON UPDATE CURRENT_TIMESTAMP`、`COMMENT '注释'` 等，由 MySQL 驱动读 EXTRA / COLUMN_COMMENT 组装。
    /// 其它方言恒为 None；只在 MySQL 方言的 SQL 里拼出来。
    pub extra: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexDef {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub columns: Vec<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDef {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub indexes: Vec<IndexDef>,
    /// 外键（用于 DDL 与 ER 图；Schema diff 暂不比较外键）
    pub foreign_keys: Vec<ForeignKey>,
    /// 原库里的建表语句（连同这张表的触发器），只有 SQLite 驱动会填；设计器用它判断重建表会丢什么
    pub native_ddl: Option<String>,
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

/// 列定义是否相同。extra（MySQL 的自增 / 注释等）也参与比较：注释改了也要同步；
/// 非 MySQL 两边都是 None，不会因此多出差异。
fn same_col(a: &ColumnDef, b: &ColumnDef) -> bool {
    a.type_name.trim().eq_ignore_ascii_case(b.type_name.trim()) && a.nullable == b.nullable && a.default.as_deref().map(str::trim) == b.default.as_deref().map(str::trim) && a.extra.as_deref().map(str::trim) == b.extra.as_deref().map(str::trim)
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
                            // 同名索引变了：必须先删旧的、紧接着建新的。DROP 放进最后的「删」组、CREATE 放进最前的「建」组的话，
                            // 先执行 CREATE 会报同名索引已存在；继续执行后面的 DROP 又会把仅剩的这个索引删掉
                            alters.push(Change::DropIndex { table: r.name.clone(), name: old.name.clone() });
                            alters.push(Change::AddIndex { table: r.name.clone(), idx: i.clone() });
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

/// Schema 对比的方向：把「目标」改成和「源」一致所需的变更（源是参照，目标被修改，语句在目标库上执行）。
/// 单独起名是因为 `diff(left, right)` 的参数顺序很容易写反：反了的话，在目标库上执行会得到一堆「已存在 / 不存在」的报错。
pub fn changes_to_match(target: &[TableDef], source: &[TableDef]) -> Vec<Change> {
    diff(target, source)
}

/// 一条可以直接执行的语句
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStmt {
    /// 不带结尾分号
    pub sql: String,
    /// 会丢数据：DROP TABLE / DROP COLUMN
    pub destructive: bool,
}

/// 变更 → 可直接执行的语句（保持 `diff` 的顺序：先建、再改、最后删）。
/// 第二个返回值是无法自动执行、需要人工处理的说明（SQLite 不支持 ALTER COLUMN，只有一条注释）。
pub fn sync_statements(d: Dialect, changes: &[Change]) -> (Vec<SyncStmt>, Vec<String>) {
    let (mut run, mut manual) = (vec![], vec![]);
    for c in changes {
        let sql = to_sql(d, c);
        let sql = sql.trim();
        // 空语句：这条变更在目标方言上无事可做（见 to_sql 的 AlterColumn）
        if sql.is_empty() {
            continue;
        }
        if sql.starts_with("--") {
            manual.push(sql.trim_start_matches("--").trim().to_string());
            continue;
        }
        run.push(SyncStmt { sql: sql.trim_end_matches(';').trim_end().to_string(), destructive: matches!(c, Change::DropTable(_) | Change::DropColumn { .. }) });
    }
    (run, manual)
}

/// 一张表的完整 DDL：CREATE TABLE + 各索引
pub fn ddl(d: Dialect, t: &TableDef) -> String {
    let mut parts = vec![to_sql(d, &Change::AddTable(t.clone()))];
    for idx in &t.indexes {
        parts.push(to_sql(d, &Change::AddIndex { table: t.name.clone(), idx: idx.clone() }));
    }
    parts.join("\n")
}

fn col_sql(d: Dialect, c: &ColumnDef) -> String {
    let mut s = format!("{} {}", d.quote_ident(&c.name), c.type_name);
    if !c.nullable {
        s.push_str(" NOT NULL");
    }
    if let Some(def) = &c.default {
        s.push_str(&format!(" DEFAULT {def}"));
    }
    // MySQL 的 MODIFY COLUMN 不带这些就会把它们删掉；CREATE TABLE 也带上，同步建表时保留自增 / 注释
    if d == Dialect::Mysql {
        if let Some(x) = c.extra.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            s.push(' ');
            s.push_str(x);
        }
    }
    s
}

/// 一条变更的 SQL。非 MySQL 方言的 AlterColumn 若只有 extra（MySQL 专有属性）不同，
/// 无事可做，返回空串（`sync_statements` 会跳过它）。
pub fn to_sql(d: Dialect, c: &Change) -> String {
    let q = |s: &str| d.quote_ident(s);
    match c {
        Change::AddTable(t) => {
            let mut lines: Vec<String> = t.columns.iter().map(|c| format!("  {}", col_sql(d, c))).collect();
            let pks: Vec<String> = t.columns.iter().filter(|c| c.pk).map(|c| q(&c.name)).collect();
            if !pks.is_empty() {
                lines.push(format!("  PRIMARY KEY ({})", pks.join(", ")));
            }
            for fk in &t.foreign_keys {
                lines.push(format!(
                    "  FOREIGN KEY ({}) REFERENCES {} ({})",
                    fk.columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", "),
                    q(&fk.ref_table),
                    fk.ref_columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")
                ));
            }
            format!("CREATE TABLE {} (\n{}\n);", q(&t.name), lines.join(",\n"))
        }
        Change::DropTable(t) => format!("DROP TABLE {};", q(t)),
        Change::AddColumn { table, col } => format!("ALTER TABLE {} ADD COLUMN {};", q(table), col_sql(d, col)),
        Change::DropColumn { table, name } => format!("ALTER TABLE {} DROP COLUMN {};", q(table), q(name)),
        // 只有 extra（MySQL 专有的自增 / 注释等）不同：别的方言上无事可做（源是 MySQL、目标是 PG / SQLite 的 Schema 对比）
        Change::AlterColumn { from, to, .. } if d != Dialect::Mysql && from.extra != to.extra && same_col(&ColumnDef { extra: None, ..from.clone() }, &ColumnDef { extra: None, ..to.clone() }) => String::new(),
        Change::AlterColumn { table, from, to } => match d {
            Dialect::Postgres | Dialect::ClickHouse => {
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
        ColumnDef { name: n.into(), type_name: t.into(), nullable: true, default: None, pk: false, extra: None }
    }
    fn table(n: &str, cols: Vec<ColumnDef>) -> TableDef {
        TableDef { name: n.into(), columns: cols, indexes: vec![], foreign_keys: vec![], native_ddl: None }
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

    /// 为什么测：同名索引改了列或唯一性，原来生成「CREATE INDEX i …」在前、「DROP INDEX i」在最后。
    /// 用户在目标库上同步时第一条就报「索引 i 已存在」；若继续执行，最后的 DROP 把索引整个删掉，迁移后反而没有索引。
    #[test]
    fn changed_index_with_the_same_name_is_dropped_right_before_it_is_recreated() {
        let mut a = table("t", vec![col("a", "int")]);
        let mut b = a.clone();
        a.indexes.push(IndexDef { name: "i".into(), columns: vec!["a".into()], unique: false });
        let new_idx = IndexDef { name: "i".into(), columns: vec!["a".into()], unique: true };
        b.indexes.push(new_idx.clone());
        assert_eq!(diff(&[a], &[b]), vec![Change::DropIndex { table: "t".into(), name: "i".into() }, Change::AddIndex { table: "t".into(), idx: new_idx }]);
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
        let c = Change::AddColumn { table: "t".into(), col: ColumnDef { name: "n".into(), type_name: "int".into(), nullable: false, default: Some("0".into()), pk: false, extra: None } };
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
    fn create_table_includes_foreign_keys_and_ddl_with_indexes_is_complete() {
        let mut orders = table("orders", vec![col("id", "integer"), col("customer_id", "integer")]);
        orders.foreign_keys.push(ForeignKey { columns: vec!["customer_id".into()], ref_table: "customers".into(), ref_columns: vec!["id".into()] });
        let sql = to_sql(Dialect::Postgres, &Change::AddTable(orders));
        assert!(sql.contains("  FOREIGN KEY (\"customer_id\") REFERENCES \"customers\" (\"id\")"), "{sql}");
    }

    #[test]
    fn full_ddl_lists_table_then_indexes() {
        let mut t = table("t", vec![col("a", "int")]);
        t.indexes.push(IndexDef { name: "idx_a".into(), columns: vec!["a".into()], unique: false });
        let ddl = ddl(Dialect::Sqlite, &t);
        assert!(ddl.starts_with("CREATE TABLE \"t\""));
        assert!(ddl.ends_with("CREATE INDEX \"idx_a\" ON \"t\" (\"a\");"));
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

    #[test]
    fn changes_to_match_modifies_the_target_not_the_source() {
        let source = vec![table("t", vec![col("id", "int")]), table("u", vec![col("id", "int")])];
        let target = vec![table("t", vec![col("id", "int")])];
        // 目标缺 u：要在目标上建 u，而不是删什么
        assert_eq!(changes_to_match(&target, &source), vec![Change::AddTable(table("u", vec![col("id", "int")]))]);
        // 反过来（目标比源多一张表）才是删
        assert_eq!(changes_to_match(&source, &target), vec![Change::DropTable("u".into())]);
    }

    #[test]
    fn sync_statements_strip_semicolons_and_flag_destructive_ones() {
        let changes = vec![
            Change::AddTable(table("n", vec![col("id", "int")])),
            Change::AddColumn { table: "t".into(), col: col("x", "text") },
            Change::DropColumn { table: "t".into(), name: "old".into() },
            Change::DropTable("gone".into()),
        ];
        let (run, manual) = sync_statements(Dialect::Postgres, &changes);
        assert!(manual.is_empty());
        assert_eq!(run.len(), 4);
        assert!(run.iter().all(|s| !s.sql.ends_with(';')), "{run:?}");
        assert!(run[0].sql.starts_with("CREATE TABLE \"n\""));
        assert_eq!(run.iter().map(|s| s.destructive).collect::<Vec<_>>(), vec![false, false, true, true]);
        assert_eq!(run[3].sql, "DROP TABLE \"gone\"");
    }

    #[test]
    fn sync_statements_keep_the_order_of_the_changes() {
        let changes = vec![Change::DropTable("a".into()), Change::DropTable("b".into()), Change::DropTable("c".into())];
        let (run, _) = sync_statements(Dialect::Mysql, &changes);
        assert_eq!(run.iter().map(|s| s.sql.as_str()).collect::<Vec<_>>(), vec!["DROP TABLE `a`", "DROP TABLE `b`", "DROP TABLE `c`"]);
    }

    fn mysql_id() -> ColumnDef {
        ColumnDef { name: "id".into(), type_name: "int".into(), nullable: false, default: None, pk: true, extra: Some("AUTO_INCREMENT COMMENT '主键'".into()) }
    }

    /// 为什么测：MySQL 的 MODIFY COLUMN 用新定义整个替换旧列。原来只拼「类型 + NOT NULL + DEFAULT」，
    /// 用户在表设计器里把 id 从 int 改成 bigint，或用 Schema 对比同步，id 的自增和列注释就被悄悄删掉了
    /// （之后插入不再自动编号、数据字典里的中文注释全空）。
    #[test]
    fn mysql_modify_column_keeps_auto_increment_and_comment() {
        let from = mysql_id();
        let to = ColumnDef { type_name: "bigint".into(), ..mysql_id() };
        let c = Change::AlterColumn { table: "t".into(), from, to };
        assert_eq!(to_sql(Dialect::Mysql, &c), "ALTER TABLE `t` MODIFY COLUMN `id` bigint NOT NULL AUTO_INCREMENT COMMENT '主键';");
        // PG 不认 extra，只改类型
        assert_eq!(to_sql(Dialect::Postgres, &c), "ALTER TABLE \"t\" ALTER COLUMN \"id\" TYPE bigint;");
    }

    /// 为什么测：只改了注释也是差异，Schema 对比要能同步过去；反过来两边都没有 extra（PG / SQLite）不能多出差异。
    #[test]
    fn comment_only_change_is_an_alter_and_none_on_both_sides_is_not() {
        let a = vec![table("t", vec![ColumnDef { extra: Some("COMMENT 'a'".into()), ..col("n", "int") }])];
        let b = vec![table("t", vec![ColumnDef { extra: Some("COMMENT 'b'".into()), ..col("n", "int") }])];
        let ch = diff(&a, &b);
        assert_eq!(ch.len(), 1, "{ch:?}");
        assert_eq!(to_sql(Dialect::Mysql, &ch[0]), "ALTER TABLE `t` MODIFY COLUMN `n` int COMMENT 'b';");
        assert!(diff(&[table("t", vec![col("n", "int")])], &[table("t", vec![col("n", "int")])]).is_empty());
    }

    /// 为什么测：源是 MySQL、目标是 PG / SQLite 时，只有 MySQL 专有属性不同的列不该生成 `ALTER TABLE "t" ;` 这种空语句去执行，
    /// 也不该在 SQLite 上多出一条「需要手动重建表」的提示。
    #[test]
    fn extra_only_difference_generates_nothing_on_other_dialects() {
        let c = Change::AlterColumn { table: "t".into(), from: col("n", "int"), to: ColumnDef { extra: Some("COMMENT 'x'".into()), ..col("n", "int") } };
        for d in [Dialect::Postgres, Dialect::Sqlite] {
            assert_eq!(to_sql(d, &c), "", "{d:?}");
            let (run, manual) = sync_statements(d, std::slice::from_ref(&c));
            assert!(run.is_empty() && manual.is_empty(), "{d:?} {run:?} {manual:?}");
        }
        assert_eq!(to_sql(Dialect::Mysql, &c), "ALTER TABLE `t` MODIFY COLUMN `n` int COMMENT 'x';");
    }

    /// 为什么测：同步建表 / 导出 DDL 时也要保留自增和注释，否则新表的 id 不再自动编号；其它方言不拼。
    #[test]
    fn create_table_keeps_mysql_extra_only_on_mysql() {
        let t = table("users", vec![mysql_id()]);
        assert_eq!(to_sql(Dialect::Mysql, &Change::AddTable(t.clone())), "CREATE TABLE `users` (\n  `id` int NOT NULL AUTO_INCREMENT COMMENT '主键',\n  PRIMARY KEY (`id`)\n);");
        assert_eq!(to_sql(Dialect::Postgres, &Change::AddTable(t)), "CREATE TABLE \"users\" (\n  \"id\" int NOT NULL,\n  PRIMARY KEY (\"id\")\n);");
    }

    #[test]
    fn sqlite_alter_column_needs_manual_handling_and_is_not_executed() {
        let from = col("a", "int");
        let to = col("a", "text");
        let changes = vec![Change::AlterColumn { table: "t".into(), from, to }, Change::AddColumn { table: "t".into(), col: col("b", "int") }];
        let (run, manual) = sync_statements(Dialect::Sqlite, &changes);
        assert_eq!(run.len(), 1);
        assert!(run[0].sql.contains("ADD COLUMN"));
        assert_eq!(manual.len(), 1);
        assert!(manual[0].contains("SQLite"), "{manual:?}");
        assert!(!manual[0].starts_with("--"));
    }
}
