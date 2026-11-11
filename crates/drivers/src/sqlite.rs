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
        for t in &tables {
            let tq = sq(t);
            let mut st = self.conn.prepare(&format!("select name, type, \"notnull\", dflt_value, pk from pragma_table_info('{tq}', '{db}') order by cid")).map_err(|e| e.to_string())?;
            let rows = st
                .query_map([], |r| Ok(RawCol { table: t.clone(), name: r.get(0)?, type_name: r.get::<_, String>(1)?, nullable: r.get::<_, i64>(2)? == 0, default: r.get(3)?, pk: r.get::<_, i64>(4)? > 0 }))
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
        Ok(assemble(&tables, cols, idxs, fks))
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
