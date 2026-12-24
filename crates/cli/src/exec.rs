//! 带访问模式检查的查询执行（CLI 与 MCP 共用）。
//!
//! 为什么单独测：这是给脚本和 AI 代理用的入口，权限拦截就是最后一道防线。
//! 只读模式放过一条 DELETE、或者服务器上限没压住连接自身的"完全权限"，都是事故。

use core_db::{AccessMode, ConnectionConfig, Driver, Engine, ExecEvent, Value};
use serde_json::{Value as J, json};
use sqlkit::classify::{Kind, classify};
use std::time::Instant;

#[derive(Debug)]
pub struct Output {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
    pub rows_affected: Option<u64>,
    pub elapsed_ms: u64,
}

pub fn value_to_json(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => json!(b),
        Value::Int(i) => json!(i),
        Value::Float(f) if f.is_finite() => json!(f),
        Value::Float(_) => J::Null,
        Value::Text(s) => json!(s.as_ref()),
        Value::Json(s) => serde_json::from_str(s).unwrap_or_else(|_| json!(s.as_ref())),
        Value::Bytes(b) => json!(format!("0x{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())),
    }
}

impl Output {
    pub fn to_json(&self) -> J {
        json!({
            "columns": self.columns,
            "rows": self.rows.iter().map(|r| r.iter().map(value_to_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
            "row_count": self.rows.len(),
            "truncated": self.truncated,
            "rows_affected": self.rows_affected,
            "elapsed_ms": self.elapsed_ms,
        })
    }
}

fn statements(engine: Engine, sql: &str) -> Vec<String> {
    if engine == Engine::Redis { core_db::redis_cmd::split_lines(sql) } else { sqlkit::split::split_for(engine.dialect(), sql).into_iter().map(|s| s.text).collect() }
}

fn kind_of(engine: Engine, stmt: &str) -> Kind {
    if engine == Engine::Redis { core_db::redis_cmd::redis_kind(stmt) } else { classify(stmt) }
}

/// 在**打开连接之前**检查所有语句，权限不够就直接拒绝，不产生任何副作用。
pub fn check(cfg: &ConnectionConfig, sql: &str, cap: AccessMode) -> Result<Vec<String>, String> {
    let stmts = statements(cfg.engine, sql);
    if stmts.is_empty() {
        return Err("没有可执行的语句".into());
    }
    let effective = cfg.access.stricter(cap);
    for s in &stmts {
        let k = kind_of(cfg.engine, s);
        if !effective.allows(k) {
            return Err(format!("已拦截：连接「{}」当前的有效权限是 {effective:?}，不允许执行这类语句（{k:?}）：{}", cfg.name, s.chars().take(80).collect::<String>()));
        }
    }
    Ok(stmts)
}

pub fn run_query(cfg: &ConnectionConfig, sql: &str, limit: usize, cap: AccessMode) -> Result<Output, String> {
    let stmts = check(cfg, sql, cap)?;
    let mut driver = drivers::open(cfg)?;
    run_on(driver.as_mut(), &stmts, limit)
}

/// 在已打开的驱动上顺序执行，返回最后一条语句的结果。
pub fn run_on(driver: &mut dyn Driver, stmts: &[String], limit: usize) -> Result<Output, String> {
    let started = Instant::now();
    let mut out = Output { columns: vec![], rows: vec![], truncated: false, rows_affected: None, elapsed_ms: 0 };
    for s in stmts {
        out.columns.clear();
        out.rows.clear();
        out.truncated = false;
        let sum = driver.execute(s, &mut |e| match e {
            ExecEvent::Columns(c) => {
                out.columns = c.into_iter().map(|c| c.name).collect();
                true
            }
            ExecEvent::Rows(mut r) => {
                let room = limit.saturating_sub(out.rows.len());
                if r.len() > room {
                    r.truncate(room);
                    out.truncated = true;
                }
                out.rows.extend(r);
                !out.truncated
            }
        })?;
        out.rows_affected = sum.rows_affected;
    }
    out.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite(access: AccessMode) -> (ConnectionConfig, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("dbboy-cli-test-{}-{:?}.db", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_file(&path);
        let mut d = drivers::sqlite::SqliteDriver::open(path.to_str().unwrap()).unwrap();
        d.execute("create table t(id integer primary key, name text)", &mut |_| true).unwrap();
        d.execute("insert into t(name) values ('a'),('b'),('c')", &mut |_| true).unwrap();
        let mut c = ConnectionConfig::new("c1", "测试库", Engine::Sqlite);
        c.database = path.to_string_lossy().to_string();
        c.access = access;
        (c, path)
    }

    #[test]
    fn select_works_and_serializes_to_json() {
        let (c, p) = sqlite(AccessMode::ReadOnly);
        let o = run_query(&c, "select id, name from t order by id", 100, AccessMode::Full).unwrap();
        assert_eq!(o.columns, ["id", "name"]);
        let j = o.to_json();
        assert_eq!(j["row_count"], 3);
        assert_eq!(j["rows"][0], json!([1, "a"]));
        assert_eq!(j["truncated"], false);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn row_limit_truncates_and_flags_it() {
        let (c, p) = sqlite(AccessMode::ReadOnly);
        let o = run_query(&c, "select * from t", 2, AccessMode::Full).unwrap();
        assert_eq!((o.rows.len(), o.truncated), (2, true));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn read_only_blocks_writes_before_touching_the_database() {
        let (c, p) = sqlite(AccessMode::ReadOnly);
        for sql in ["delete from t where id = 1", "drop table t", "insert into t(name) values ('x')", "select 1; delete from t where id=1"] {
            assert!(run_query(&c, sql, 10, AccessMode::Full).is_err(), "{sql}");
        }
        let o = run_query(&c, "select count(*) from t", 10, AccessMode::Full).unwrap();
        assert_eq!(o.rows[0][0], Value::Int(3), "被拦截的语句不能有任何副作用");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn server_cap_overrides_a_permissive_connection() {
        let (c, p) = sqlite(AccessMode::Full);
        // 连接自己是「完全权限」，但 MCP 服务器只开了只读 → 必须拦
        assert!(run_query(&c, "update t set name = 'x' where id = 1", 10, AccessMode::ReadOnly).is_err());
        assert!(run_query(&c, "update t set name = 'x' where id = 1", 10, AccessMode::ReadWrite).is_ok());
        // 读写上限下，破坏性语句（无 WHERE）仍然拦
        assert!(run_query(&c, "delete from t", 10, AccessMode::ReadWrite).is_err());
        assert!(run_query(&c, "delete from t", 10, AccessMode::Full).is_ok());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn redis_commands_use_redis_classification() {
        let mut c = ConnectionConfig::new("r", "cache", Engine::Redis);
        c.access = AccessMode::ReadOnly;
        // 检查发生在连接之前：被拦的命令根本不会去连 Redis
        assert!(check(&c, "DEL k", AccessMode::Full).is_err());
        assert!(check(&c, "FLUSHALL", AccessMode::Full).is_err());
        assert!(check(&c, "GET k", AccessMode::Full).is_ok());
        assert!(check(&c, "GET a\nSET b 1", AccessMode::Full).is_err());
    }

    #[test]
    fn empty_input_is_rejected() {
        let (c, p) = sqlite(AccessMode::Full);
        assert!(run_query(&c, "  ;  ", 10, AccessMode::Full).is_err());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn json_conversion_edge_cases() {
        assert_eq!(value_to_json(&Value::Float(f64::NAN)), J::Null);
        assert_eq!(value_to_json(&Value::Json("{\"a\":1}".into())), json!({"a": 1}));
        assert_eq!(value_to_json(&Value::Json("not json".into())), json!("not json"));
        assert_eq!(value_to_json(&Value::Bytes(vec![0xde, 0xad].into())), json!("0xdead"));
    }
}
