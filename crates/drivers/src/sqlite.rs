//! SQLite 驱动（rusqlite，bundled）。
//!
//! 为什么要集成测试：流式分批、取消、类型映射错了，表现为网格缺行、数字变文本、取消按钮无效。

use core_db::{CancelHandle, Column, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath, Value};
use rusqlite::{Connection, types::ValueRef};
use sqlkit::Dialect;
use std::sync::Arc;

pub struct SqliteDriver {
    conn: Connection,
}

const BATCH: usize = 2000;

impl SqliteDriver {
    pub fn open(path: &str) -> Result<Self, String> {
        let conn = if path.is_empty() || path == ":memory:" { Connection::open_in_memory() } else { Connection::open(path) }
            .map_err(|e| e.to_string())?;
        Ok(Self { conn })
    }
}

fn to_value(v: ValueRef) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Int(i),
        ValueRef::Real(f) => Value::Float(f),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).as_ref().into()),
        ValueRef::Blob(b) => Value::Bytes(Arc::from(b)),
    }
}

impl Driver for SqliteDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }

    fn ping(&mut self) -> Result<(), String> {
        self.conn.query_row("select 1", [], |_| Ok(())).map_err(|e| e.to_string())
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        let q = |sql: &str, f: &dyn Fn(&rusqlite::Row) -> rusqlite::Result<SchemaNode>| -> Result<Vec<SchemaNode>, String> {
            let mut st = self.conn.prepare(sql).map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| f(r)).map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
        };
        match path.len() {
            0 => q("select name from pragma_database_list order by seq", &|r| Ok(SchemaNode::new(SchemaKind::Database, r.get::<_, String>(0)?))),
            1 => {
                let db = path[0].replace('"', "\"\"");
                q(
                    &format!("select name, type from \"{db}\".sqlite_master where type in ('table','view') and name not like 'sqlite_%' order by type desc, name"),
                    &|r| {
                        let t: String = r.get(1)?;
                        Ok(SchemaNode::new(if t == "view" { SchemaKind::View } else { SchemaKind::Table }, r.get::<_, String>(0)?))
                    },
                )
            }
            _ => {
                let db = path[0].replace('\'', "''");
                let t = path[1].replace('\'', "''");
                let mut cols = q(&format!("select name, type, pk from pragma_table_info('{t}', '{db}')"), &|r| {
                    let mut n = SchemaNode::new(SchemaKind::Column, r.get::<_, String>(0)?);
                    n.detail = r.get::<_, String>(1)?;
                    n.primary_key = r.get::<_, i64>(2)? > 0;
                    Ok(n)
                })?;
                let idx = q(&format!("select name from pragma_index_list('{t}', '{db}')"), &|r| Ok(SchemaNode::new(SchemaKind::Index, r.get::<_, String>(0)?)))?;
                cols.extend(idx);
                Ok(cols)
            }
        }
    }

    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
        let mut st = self.conn.prepare(sql).map_err(|e| e.to_string())?;
        let ncols = st.column_count();
        let mut sum = ExecSummary::default();
        if ncols == 0 {
            let n = st.execute([]).map_err(|e| e.to_string())?;
            sum.rows_affected = Some(n as u64);
            return Ok(sum);
        }
        let cols: Vec<Column> = st
            .columns()
            .iter()
            .map(|c| Column { name: c.name().to_string(), type_name: c.decl_type().unwrap_or("").to_string() })
            .collect();
        if !sink(ExecEvent::Columns(cols)) {
            sum.cancelled = true;
            return Ok(sum);
        }
        let mut rows = st.query([]).map_err(|e| e.to_string())?;
        let mut batch = Vec::with_capacity(BATCH);
        loop {
            match rows.next() {
                Ok(Some(r)) => {
                    batch.push((0..ncols).map(|i| r.get_ref(i).map(to_value).unwrap_or(Value::Null)).collect());
                    sum.rows_returned += 1;
                    if batch.len() >= BATCH && !sink(ExecEvent::Rows(std::mem::take(&mut batch))) {
                        sum.cancelled = true;
                        return Ok(sum);
                    }
                }
                Ok(None) => break,
                Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::OperationInterrupted => {
                    sum.cancelled = true;
                    break;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        if !batch.is_empty() {
            sink(ExecEvent::Rows(batch));
        }
        Ok(sum)
    }

    fn table_defs(&mut self, schema: &str) -> Result<Vec<sqlkit::diff::TableDef>, String> {
        use core_db::tabledef::{RawCol, RawFk, RawIdx, assemble};
        let sq = |s: &str| s.replace('\'', "''");
        let db = sq(schema);
        let tables: Vec<String> = {
            let mut st = self.conn.prepare(&format!("select name from \"{}\".sqlite_master where type='table' and name not like 'sqlite_%' order by name", schema.replace('"', "\"\""))).map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let (mut cols, mut idxs, mut fks) = (vec![], vec![], vec![]);
        let mut ddls: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for t in &tables {
            let tq = sq(t);
            // 建表语句连同这张表的触发器：设计器判断「重建表会丢什么」要用
            let ddl: Option<String> = self
                .conn
                .query_row(&format!("select group_concat(sql, ';\n') from \"{}\".sqlite_master where tbl_name = '{tq}' and type in ('table', 'trigger')", schema.replace('"', "\"\"")), [], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            if let Some(ddl) = ddl {
                ddls.insert(t.clone(), ddl);
            }
            let mut st = self.conn.prepare(&format!("select name, type, \"notnull\", dflt_value, pk from pragma_table_info('{tq}', '{db}') order by cid")).map_err(|e| e.to_string())?;
            let rows = st
                .query_map([], |r| Ok(RawCol { table: t.clone(), name: r.get(0)?, type_name: r.get::<_, String>(1)?, nullable: r.get::<_, i64>(2)? == 0, default: r.get(3)?, pk: r.get::<_, i64>(4)? > 0, extra: None }))
                .map_err(|e| e.to_string())?;
            for r in rows {
                cols.push(r.map_err(|e| e.to_string())?);
            }
            // 只收用户建的索引（origin = 'c'）；主键/唯一约束的自动索引不单独出现
            let created: Vec<(String, bool)> = {
                let mut st = self.conn.prepare(&format!("select name, \"unique\" from pragma_index_list('{tq}', '{db}') where origin = 'c' order by seq")).map_err(|e| e.to_string())?;
                let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))).map_err(|e| e.to_string())?;
                rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
            };
            for (name, unique) in created {
                let mut st = self.conn.prepare(&format!("select name from pragma_index_info('{}', '{db}') order by seqno", sq(&name))).map_err(|e| e.to_string())?;
                let rows = st.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
                for c in rows {
                    idxs.push(RawIdx { table: t.clone(), index: name.clone(), column: c.map_err(|e| e.to_string())?, unique });
                }
            }
            let mut st = self.conn.prepare(&format!("select id, \"table\", \"from\", \"to\" from pragma_foreign_key_list('{tq}', '{db}') order by id, seq")).map_err(|e| e.to_string())?;
            let rows = st
                .query_map([], |r| Ok(RawFk { table: t.clone(), constraint: r.get::<_, i64>(0)?.to_string(), ref_table: r.get(1)?, column: r.get(2)?, ref_column: r.get::<_, Option<String>>(3)?.unwrap_or_default() }))
                .map_err(|e| e.to_string())?;
            for r in rows {
                fks.push(r.map_err(|e| e.to_string())?);
            }
        }
        let mut defs = assemble(&tables, cols, idxs, fks);
        for def in &mut defs {
            def.native_ddl = ddls.remove(&def.name);
        }
        Ok(defs)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let h = self.conn.get_interrupt_handle();
        Arc::new(move || h.interrupt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(d: &mut SqliteDriver, sql: &str) -> (Vec<Column>, Vec<Vec<Value>>, ExecSummary) {
        let (mut cols, mut rows) = (vec![], vec![]);
        let s = d
            .execute(sql, &mut |e| {
                match e {
                    ExecEvent::Columns(c) => cols = c,
                    ExecEvent::Rows(r) => rows.extend(r),
                }
                true
            })
            .unwrap();
        (cols, rows, s)
    }

    fn exec_all(d: &mut SqliteDriver, stmts: &[String]) {
        for s in stmts.iter().filter(|s| !s.trim_start().starts_with("--")) {
            run(d, s);
        }
    }

    /// 表设计器：SQLite 改列类型 + 改名要走「重建表」，旧数据必须原样拷过去。
    #[test]
    fn designer_rebuild_preserves_data_on_a_real_database() {
        use sqlkit::designer::{plan, EditedColumn};
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table t(id integer primary key, name text, qty integer)");
        run(&mut d, "insert into t(name, qty) values ('a', 1), ('b', 2), ('c', 3)");
        let original = d.table_defs("main").unwrap().into_iter().find(|t| t.name == "t").unwrap().columns;
        let mut edited: Vec<EditedColumn> = original.iter().map(|c| EditedColumn { orig: Some(c.name.clone()), def: c.clone() }).collect();
        edited[1].def.name = "title".into();
        edited[2].def.type_name = "real".into();
        edited.push(EditedColumn { orig: None, def: sqlkit::diff::ColumnDef { name: "extra".into(), type_name: "text".into(), nullable: true, default: Some("'x'".into()), pk: false, extra: None } });
        let stmts = plan(sqlkit::Dialect::Sqlite, "t", &original, &edited).unwrap();
        exec_all(&mut d, &stmts);
        let (cols, rows, _) = run(&mut d, "select id, title, qty, extra from t order by id");
        assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "title", "qty", "extra"]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1][1], Value::Text("b".into()));
        assert_eq!(rows[2][3], Value::Text("x".into()));
    }

    /// 表设计器：SQLite 的增量路径（改名/加列/删列）直接可用，且不动数据。
    #[test]
    fn designer_incremental_ops_run_on_a_real_database() {
        use sqlkit::designer::{plan, EditedColumn};
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table t(id integer primary key, name text, junk text)");
        run(&mut d, "insert into t(name, junk) values ('a', 'z')");
        let original = d.table_defs("main").unwrap().into_iter().find(|t| t.name == "t").unwrap().columns;
        let mut edited: Vec<EditedColumn> = original.iter().map(|c| EditedColumn { orig: Some(c.name.clone()), def: c.clone() }).collect();
        edited[1].def.name = "label".into();
        edited.remove(2);
        edited.push(EditedColumn { orig: None, def: sqlkit::diff::ColumnDef { name: "n".into(), type_name: "integer".into(), nullable: true, default: None, pk: false, extra: None } });
        exec_all(&mut d, &plan(sqlkit::Dialect::Sqlite, "t", &original, &edited).unwrap());
        let (cols, rows, _) = run(&mut d, "select * from t");
        assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "label", "n"]);
        assert_eq!(rows[0][1], Value::Text("a".into()));
    }

    /// 表设计器改索引：在真实 SQLite 上跑生成的语句。
    /// 为什么测：SQLite 改列类型要重建表，旧索引随旧表消失；若只靠单测里的字符串断言，
    /// 「语句看着对、实际索引丢了」发现不了。这里直接查 sqlite_master 和数据。
    #[test]
    fn designer_index_changes_survive_a_table_rebuild_on_a_real_database() {
        use sqlkit::designer::{plan_all, EditedColumn, EditedIndex};
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table t(id integer primary key, name text, qty integer)");
        run(&mut d, "create index i_name on t(name)");
        run(&mut d, "create index i_qty on t(qty)");
        run(&mut d, "insert into t(name, qty) values ('a', 1), ('b', 2)");
        let def = d.table_defs("main").unwrap().into_iter().find(|t| t.name == "t").unwrap();
        let mut cols: Vec<EditedColumn> = def.columns.iter().map(|c| EditedColumn { orig: Some(c.name.clone()), def: c.clone() }).collect();
        cols[2].def.type_name = "text".into(); // 改列类型 → 重建表
        // 保留 i_name、删掉 i_qty、新增唯一索引 u_name_qty
        let idx = vec![
            EditedIndex { orig: Some("i_name".into()), def: def.indexes.iter().find(|i| i.name == "i_name").unwrap().clone() },
            EditedIndex { orig: None, def: sqlkit::diff::IndexDef { name: "u_name_qty".into(), columns: vec!["name".into(), "qty".into()], unique: true } },
        ];
        exec_all(&mut d, &plan_all(sqlkit::Dialect::Sqlite, "t", &def.columns, &cols, &def.indexes, &idx, &def.foreign_keys, def.native_ddl.as_deref()).unwrap());
        let (_, rows, _) = run(&mut d, "select name from sqlite_master where type = 'index' and tbl_name = 't' and name not like 'sqlite_%' order by name");
        let names: Vec<String> = rows.iter().map(|r| match &r[0] { Value::Text(s) => s.to_string(), v => format!("{v:?}") }).collect();
        assert_eq!(names, ["i_name", "u_name_qty"], "i_qty 被删、i_name 重建后仍在、新索引已建");
        let (_, rows, _) = run(&mut d, "select count(*) from t");
        assert_eq!(rows[0][0], Value::Int(2), "重建表不能丢数据");
    }

    /// 表设计器改列类型（SQLite 重建表）后，外键约束还在。
    /// 为什么测：单测只看生成的字符串；这里查 `pragma foreign_key_list`，确认数据库真的还认这条外键。
    #[test]
    fn designer_rebuild_keeps_foreign_keys_on_a_real_database() {
        use sqlkit::designer::{plan_all, EditedColumn};
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table customers(id integer primary key)");
        run(&mut d, "create table t(id integer primary key, customer_id integer references customers(id), note text)");
        run(&mut d, "insert into customers(id) values (1)");
        run(&mut d, "insert into t(customer_id, note) values (1, 'x')");
        let def = d.table_defs("main").unwrap().into_iter().find(|t| t.name == "t").unwrap();
        assert_eq!(def.foreign_keys.len(), 1, "前提：原表有一条外键");
        let mut cols: Vec<EditedColumn> = def.columns.iter().map(|c| EditedColumn { orig: Some(c.name.clone()), def: c.clone() }).collect();
        cols[2].def.type_name = "varchar(20)".into(); // 改类型 → 重建表
        exec_all(&mut d, &plan_all(sqlkit::Dialect::Sqlite, "t", &def.columns, &cols, &def.indexes, &[], &def.foreign_keys, def.native_ddl.as_deref()).unwrap());
        let (_, rows, _) = run(&mut d, "select \"table\", \"from\", \"to\" from pragma_foreign_key_list('t')");
        assert_eq!(rows.len(), 1, "重建表后外键还在");
        assert_eq!(rows[0][0], Value::Text("customers".into()));
        assert_eq!(rows[0][1], Value::Text("customer_id".into()));
        let (_, rows, _) = run(&mut d, "select count(*) from t");
        assert_eq!(rows[0][0], Value::Int(1), "重建表不能丢数据");
    }

    /// 表设计器在 SQLite 上改类型要重建表；带 CHECK / AUTOINCREMENT / 触发器 / 外键动作的表，重建会悄悄丢掉它们。
    /// 为什么测：判断依赖驱动从 sqlite_master 读到的原始建表语句，字符串单测测不到「驱动真读到了」。
    /// 这里在真实库上验证：读到了语句、危险的表被拒绝（且库里原表一字未动）、普通表照常重建。
    #[test]
    fn designer_refuses_a_rebuild_that_would_lose_constraints_on_a_real_database() {
        use sqlkit::designer::{plan_all, EditedColumn};
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table parent(id integer primary key)");
        run(&mut d, "create table risky(id integer primary key autoincrement, qty integer check (qty >= 0), p integer references parent(id) on delete cascade)");
        run(&mut d, "create table logged(id integer primary key, v text)");
        run(&mut d, "create trigger logged_ai after insert on logged begin select 1; end");
        run(&mut d, "create table plain(id integer primary key, v text)");
        let defs = d.table_defs("main").unwrap();
        let get = |n: &str| defs.iter().find(|t| t.name == n).unwrap().clone();
        let retype = |def: &sqlkit::diff::TableDef, col: usize| -> Result<Vec<String>, &'static str> {
            let mut cols: Vec<EditedColumn> = def.columns.iter().map(|c| EditedColumn { orig: Some(c.name.clone()), def: c.clone() }).collect();
            cols[col].def.type_name = "varchar(20)".into();
            plan_all(sqlkit::Dialect::Sqlite, &def.name, &def.columns, &cols, &def.indexes, &[], &def.foreign_keys, def.native_ddl.as_deref())
        };
        assert!(get("risky").native_ddl.unwrap().to_lowercase().contains("autoincrement"), "驱动读到了原始建表语句");
        assert_eq!(retype(&get("risky"), 1), Err("designer.err_sqlite_rebuild_loss"), "CHECK / AUTOINCREMENT / ON DELETE");
        assert_eq!(retype(&get("logged"), 1), Err("designer.err_sqlite_rebuild_loss"), "触发器会随旧表一起没");
        let stmts = retype(&get("plain"), 1).expect("普通表照常重建");
        exec_all(&mut d, &stmts);
        let (_, rows, _) = run(&mut d, "select type from pragma_table_info('plain') where name = 'v'");
        assert_eq!(rows[0][0], Value::Text("varchar(20)".into()));
    }

    /// 数据概要：统计 SQL 真能在数据库里跑，并且数字对。
    #[test]
    fn profile_sql_runs_and_counts_are_right() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table t(id integer primary key, tag text, ok boolean)");
        run(&mut d, "insert into t(tag, ok) values ('a', 1), ('a', 0), (null, 1), ('b', null)");
        let defs = d.table_defs("main").unwrap();
        let cols: Vec<(String, String)> = defs[0].columns.iter().map(|c| (c.name.clone(), c.type_name.clone())).collect();
        let sql = sqlkit::inspect::profile_sql(sqlkit::Dialect::Sqlite, "t", &cols).unwrap();
        let (_, rows, _) = run(&mut d, &sql);
        let tag = rows.iter().find(|r| r[0] == Value::Text("tag".into())).unwrap();
        assert_eq!(tag[1], Value::Int(4)); // 总行数
        assert_eq!(tag[2], Value::Int(3)); // 非空
        assert_eq!(tag[3], Value::Int(1)); // 空值
        assert_eq!(tag[4], Value::Int(2)); // 去重
        assert_eq!(tag[5], Value::Text("a".into()));
        assert_eq!(tag[6], Value::Text("b".into()));
    }

    /// 数据生成：生成的 INSERT 在真实库里能执行，行数、NOT NULL、唯一约束都满足。
    #[test]
    fn generated_inserts_execute_and_respect_constraints() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table u(id integer primary key, email text not null unique, name text not null, joined date, active boolean)");
        let cols: Vec<sqlkit::datagen::GenColumn> = d.table_defs("main").unwrap()[0].columns.iter().map(|c| sqlkit::datagen::GenColumn { name: c.name.clone(), type_name: c.type_name.clone(), nullable: c.nullable, pk: c.pk }).collect();
        let stmts = sqlkit::datagen::generate(sqlkit::Dialect::Sqlite, "u", &cols, 250, 42, 0, 100);
        exec_all(&mut d, &stmts);
        let (_, rows, _) = run(&mut d, "select count(*), count(distinct email) from u");
        assert_eq!(rows[0][0], Value::Int(250));
        assert_eq!(rows[0][1], Value::Int(250));
    }

    /// 数据比对：比对两张真实的表，把生成的同步语句在目标表上执行后，再比对必须完全一致
    /// （这是"同步语句真的能让两边一致"的端到端证明，覆盖新增、修改、删除、NULL、引号）。
    #[test]
    fn data_sync_round_trip_makes_the_tables_identical() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table src(id integer primary key, name text, score real, note text)");
        run(&mut d, "create table dst(id integer primary key, name text, score real, note text)");
        run(&mut d, "insert into src values (1,'a',1.5,null),(2,'it''s',2,'x'),(3,'c',3,''),(4,'d',null,'y')");
        run(&mut d, "insert into dst values (1,'a',1.5,null),(2,'old',2,'x'),(3,'c',3,null),(9,'gone',9,'z')");
        let fetch = |d: &mut SqliteDriver, t: &str| {
            let (cols, rows, _) = run(d, &format!("select * from {t}"));
            core_db::datacmp::to_table(&cols, &rows).0
        };
        let key = vec!["id".to_string()];
        let diff = sqlkit::datadiff::compare(&fetch(&mut d, "src"), &fetch(&mut d, "dst"), &key).unwrap();
        assert_eq!((diff.only_src.len(), diff.only_dst.len(), diff.changed.len(), diff.same), (1, 1, 2, 1), "{diff:?}");
        let stmts = sqlkit::datadiff::sync_sql(sqlkit::Dialect::Sqlite, "\"dst\"", &diff, sqlkit::datadiff::SyncOpts::default());
        assert_eq!(stmts.len(), 4);
        for s in &stmts {
            run(&mut d, s);
        }
        let after = sqlkit::datadiff::compare(&fetch(&mut d, "src"), &fetch(&mut d, "dst"), &key).unwrap();
        assert!(after.is_identical(), "同步后仍有差异：{after:?}");
        assert_eq!(after.same, 4);
    }

    #[test]
    fn types_map_correctly() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        let (cols, rows, _) = run(&mut d, "select 1 as i, 2.5 as f, 'x' as t, null as n, x'ff' as b");
        assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["i", "f", "t", "n", "b"]);
        assert_eq!(rows[0][0], Value::Int(1));
        assert_eq!(rows[0][1], Value::Float(2.5));
        assert_eq!(rows[0][2], Value::Text("x".into()));
        assert_eq!(rows[0][3], Value::Null);
        assert!(matches!(rows[0][4], Value::Bytes(_)));
    }

    #[test]
    fn streams_in_batches_without_losing_rows() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        let mut batches = 0;
        let mut total = 0;
        d.execute("with recursive c(x) as (select 1 union all select x+1 from c where x<5001) select x from c", &mut |e| {
            if let ExecEvent::Rows(r) = e {
                batches += 1;
                total += r.len();
            }
            true
        })
        .unwrap();
        assert_eq!(total, 5001);
        assert_eq!(batches, 3);
    }

    #[test]
    fn sink_false_stops_early() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        let s = d.execute("with recursive c(x) as (select 1 union all select x+1 from c where x<100000) select x from c", &mut |e| !matches!(e, ExecEvent::Rows(_))).unwrap();
        assert!(s.cancelled);
        assert!(s.rows_returned < 100000);
    }

    #[test]
    fn dml_reports_affected_and_schema_lists() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        run(&mut d, "create table t(id integer primary key, name text)");
        let (_, _, s) = run(&mut d, "insert into t(name) values ('a'),('b')");
        assert_eq!(s.rows_affected, Some(2));
        let top = d.schema(&vec![]).unwrap();
        assert_eq!(top[0].name, "main");
        let tables = d.schema(&vec!["main".into()]).unwrap();
        assert_eq!(tables[0].name, "t");
        let cols = d.schema(&vec!["main".into(), "t".into()]).unwrap();
        assert!(cols.iter().any(|c| c.name == "id" && c.primary_key));
    }

    #[test]
    fn table_defs_reads_columns_pk_indexes_and_foreign_keys() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        for sql in [
            "create table customers(id integer primary key, name text not null default 'x')",
            "create table orders(id integer primary key, customer_id integer not null references customers(id), amount real)",
            "create unique index idx_orders_amount on orders(amount, customer_id)",
        ] {
            run(&mut d, sql);
        }
        let defs = d.table_defs("main").unwrap();
        assert_eq!(defs.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["customers", "orders"]);
        let c = &defs[0];
        assert!(c.columns[0].pk && !c.columns[1].pk);
        assert!(!c.columns[1].nullable);
        assert_eq!(c.columns[1].default.as_deref(), Some("'x'"));
        let o = &defs[1];
        assert_eq!(o.indexes.len(), 1);
        assert_eq!((o.indexes[0].name.as_str(), o.indexes[0].unique, o.indexes[0].columns.clone()), ("idx_orders_amount", true, vec!["amount".to_string(), "customer_id".to_string()]));
        assert_eq!(o.foreign_keys.len(), 1);
        assert_eq!((o.foreign_keys[0].ref_table.as_str(), o.foreign_keys[0].columns.clone(), o.foreign_keys[0].ref_columns.clone()), ("customers", vec!["customer_id".to_string()], vec!["id".to_string()]));
    }

    #[test]
    fn bad_sql_returns_error() {
        let mut d = SqliteDriver::open(":memory:").unwrap();
        assert!(d.execute("selec 1", &mut |_| true).is_err());
    }
}
