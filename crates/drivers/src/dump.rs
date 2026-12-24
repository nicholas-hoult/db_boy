//! 整库导出 / 库间传输的核心：把某个 schema 的「表结构 + 数据」变成一串 SQL 语句。
//!
//! 为什么单独测：导出的 SQL 会被拿去在另一个库里重放。表顺序错（先建有外键的表）会在
//! Postgres/MySQL 上直接失败；转义错会丢数据或注入；空表被漏掉会让目标库缺表。

use core_db::export::insert_statements;
use core_db::{Driver, ExecEvent};
use sqlkit::Dialect;
use sqlkit::diff::{TableDef, ddl};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DumpStats {
    pub tables: usize,
    pub rows: u64,
}

/// 按外键依赖排序：被引用的表在前。有环时（自引用/互相引用）剩下的按原顺序追加。
pub fn order_tables(tables: &[TableDef]) -> Vec<usize> {
    let n = tables.len();
    let deps: Vec<Vec<usize>> = tables.iter().enumerate().map(|(i, t)| t.foreign_keys.iter().filter_map(|f| tables.iter().position(|o| o.name == f.ref_table)).filter(|j| *j != i).collect()).collect();
    let (mut done, mut order) = (vec![false; n], vec![]);
    loop {
        let before = order.len();
        for i in 0..n {
            if !done[i] && deps[i].iter().all(|j| done[*j]) {
                done[i] = true;
                order.push(i);
            }
        }
        if order.len() == before {
            break;
        }
    }
    order.extend((0..n).filter(|i| !done[*i]));
    order
}

/// `out` 每次收到一组语句（建表，或最多 `batch` 条 INSERT）；返回 Err 则中止。
pub fn dump(driver: &mut dyn Driver, schema: &str, dialect: Dialect, batch: usize, out: &mut dyn FnMut(Vec<String>) -> Result<(), String>) -> Result<DumpStats, String> {
    let defs = driver.table_defs(schema)?;
    let mut stats = DumpStats::default();
    for i in order_tables(&defs) {
        let t = &defs[i];
        out(vec![ddl(dialect, t)])?;
        stats.tables += 1;
        let select = format!("SELECT * FROM {}", dialect.quote_ident(&t.name));
        let mut cols = vec![];
        let mut pending: Vec<String> = vec![];
        let mut err: Option<String> = None;
        driver.execute(&select, &mut |e| match e {
            ExecEvent::Columns(c) => {
                cols = c;
                true
            }
            ExecEvent::Rows(rows) => {
                stats.rows += rows.len() as u64;
                // 100 行合成一条多行 INSERT：比逐行快得多（远程库的往返次数少两个数量级）
                pending.extend(insert_statements(dialect, &t.name, &cols, &rows, 100));
                while pending.len() >= batch {
                    let chunk: Vec<String> = pending.drain(..batch).collect();
                    if let Err(e) = out(chunk) {
                        err = Some(e);
                        return false;
                    }
                }
                true
            }
        })?;
        if let Some(e) = err {
            return Err(e);
        }
        if !pending.is_empty() {
            out(pending)?;
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::SqliteDriver;
    use sqlkit::diff::{ColumnDef, ForeignKey};

    fn exec(d: &mut SqliteDriver, sql: &str) {
        d.execute(sql, &mut |_| true).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn count(d: &mut SqliteDriver, table: &str) -> i64 {
        let mut n = 0;
        d.execute(&format!("select count(*) from \"{table}\""), &mut |e| {
            if let ExecEvent::Rows(r) = e {
                if let core_db::Value::Int(i) = r[0][0] {
                    n = i;
                }
            }
            true
        })
        .unwrap();
        n
    }

    fn t(name: &str, fk: Option<&str>) -> TableDef {
        TableDef {
            name: name.into(),
            columns: vec![ColumnDef { name: "id".into(), type_name: "int".into(), nullable: false, default: None, pk: true, extra: None }],
            indexes: vec![],
            foreign_keys: fk.map(|r| vec![ForeignKey { columns: vec!["id".into()], ref_table: r.into(), ref_columns: vec!["id".into()] }]).unwrap_or_default(),
            native_ddl: None,
        }
    }

    #[test]
    fn referenced_tables_come_first() {
        let tables = vec![t("items", Some("orders")), t("orders", Some("customers")), t("customers", None)];
        let o = order_tables(&tables);
        let pos = |n: &str| o.iter().position(|i| tables[*i].name == n).unwrap();
        assert!(pos("customers") < pos("orders") && pos("orders") < pos("items"));
    }

    #[test]
    fn cycles_and_self_references_do_not_hang_or_drop_tables() {
        let tables = vec![t("a", Some("b")), t("b", Some("a")), t("tree", Some("tree")), t("plain", None)];
        let o = order_tables(&tables);
        assert_eq!(o.len(), 4);
        let mut s = o.clone();
        s.sort();
        assert_eq!(s, vec![0, 1, 2, 3]);
        assert!(o.iter().position(|i| *i == 3).unwrap() < o.iter().position(|i| *i == 0).unwrap(), "无依赖的表先出");
    }

    /// 整条链路：源库 → SQL 语句流 → 在全新的目标库重放 → 数据一致。
    #[test]
    fn dump_then_replay_reproduces_the_database() {
        let mut src = SqliteDriver::open(":memory:").unwrap();
        for sql in [
            "create table customers(id integer primary key, name text not null)",
            "create table orders(id integer primary key, customer_id integer references customers(id), note text, amount real)",
            "create table empty_one(id integer primary key)",
            "insert into customers values (1,'Ada'),(2,'it''s \"quoted\"'),(3,'换行\n中文')",
            "insert into orders values (1,1,NULL,9.5),(2,2,'x;y',0.25),(3,3,'semi;colon',100)",
        ] {
            exec(&mut src, sql);
        }
        let mut statements: Vec<String> = vec![];
        let stats = dump(&mut src, "main", Dialect::Sqlite, 2, &mut |chunk| {
            statements.extend(chunk);
            Ok(())
        })
        .unwrap();
        assert_eq!(stats, DumpStats { tables: 3, rows: 6 });
        // 客户表必须先于订单表出现
        let ix = |needle: &str| statements.iter().position(|s| s.contains(needle)).unwrap();
        assert!(ix("CREATE TABLE \"customers\"") < ix("CREATE TABLE \"orders\""));

        let mut dst = SqliteDriver::open(":memory:").unwrap();
        for s in &statements {
            exec(&mut dst, s);
        }
        assert_eq!((count(&mut dst, "customers"), count(&mut dst, "orders"), count(&mut dst, "empty_one")), (3, 3, 0));
        // 特殊字符原样回来
        let mut names = vec![];
        dst.execute("select name from customers order by id", &mut |e| {
            if let ExecEvent::Rows(r) = e {
                names.extend(r.into_iter().map(|row| row[0].to_plain()));
            }
            true
        })
        .unwrap();
        assert_eq!(names, ["Ada", "it's \"quoted\"", "换行\n中文"]);
        // 外键定义也被保留
        let defs = dst.table_defs("main").unwrap();
        assert_eq!(defs.iter().find(|d| d.name == "orders").unwrap().foreign_keys.len(), 1);
    }

    #[test]
    fn inserts_are_merged_batched_and_sink_error_aborts() {
        let mut src = SqliteDriver::open(":memory:").unwrap();
        exec(&mut src, "create table t(id integer primary key)");
        exec(&mut src, "insert into t select x from (with recursive c(x) as (select 1 union all select x+1 from c where x<25) select x from c)");
        let mut sizes = vec![];
        dump(&mut src, "main", Dialect::Sqlite, 10, &mut |c| {
            sizes.push(c.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(sizes, vec![1, 1]); // 建表 + 25 行合成 1 条多行 INSERT
        let r = dump(&mut src, "main", Dialect::Sqlite, 10, &mut |_| Err("磁盘满".into()));
        assert_eq!(r.unwrap_err(), "磁盘满");
    }
}
