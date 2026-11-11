//! PostgreSQL 驱动（同步 `postgres` crate）。
//!
//! 流式：事务内 `DECLARE CURSOR` + 分批 `FETCH`，用文本协议拿值再按列类型还原，
//! 不把整表读进内存。EXPLAIN/SHOW 等不能声明游标的语句回退为一次性读取。
//! 取消：`cancel_token` 另开连接发取消请求。

use core_db::{CancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath, Value};
use postgres::{Client, NoTls, SimpleQueryMessage, SimpleQueryRow};
use sqlkit::Dialect;
use std::sync::Arc;

const BATCH: usize = 2000;

pub struct PostgresDriver {
    client: Client,
    cancel: postgres::CancelToken,
    tls: bool,
}

fn connect_tls(cfg: &postgres::Config) -> Result<Client, String> {
    let tls = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).build().map_err(|e| e.to_string())?;
    cfg.connect(postgres_native_tls::MakeTlsConnector::new(tls)).map_err(|e| e.to_string())
}

impl PostgresDriver {
    /// `ssl`: disable 走明文；其余先尝试 TLS，失败再回退明文（等同 prefer）。
    pub fn connect(c: &ConnectionConfig, ssl_mode: &str) -> Result<Self, String> {
        let mut cfg = postgres::Config::new();
        cfg.host(&c.host).port(c.port.unwrap_or(5432));
        if !c.user.is_empty() {
            cfg.user(&c.user);
        }
        if !c.password.is_empty() {
            cfg.password(&c.password);
        }
        if !c.database.is_empty() {
            cfg.dbname(&c.database);
        }
        cfg.connect_timeout(std::time::Duration::from_secs(10)).application_name("db_boy");
        let (client, tls) = if ssl_mode == "disable" {
            (cfg.connect(NoTls).map_err(|e| e.to_string())?, false)
        } else {
            match connect_tls(&cfg) {
                Ok(c) => (c, true),
                Err(_) if ssl_mode != "require" => (cfg.connect(NoTls).map_err(|e| e.to_string())?, false),
                Err(e) => return Err(e),
            }
        };
        let cancel = client.cancel_token();
        Ok(Self { client, cancel, tls })
    }
}

/// 文本值 → Value，按列类型名还原数字/布尔/JSON。纯函数，单测覆盖。
pub fn text_to_value(type_name: &str, raw: Option<&str>) -> Value {
    let Some(s) = raw else { return Value::Null };
    match type_name {
        "int2" | "int4" | "int8" | "oid" => s.parse().map(Value::Int).unwrap_or_else(|_| Value::Text(s.into())),
        "float4" | "float8" => s.parse().map(Value::Float).unwrap_or_else(|_| Value::Text(s.into())),
        "bool" => Value::Bool(s == "t" || s == "true"),
        "json" | "jsonb" => Value::Json(s.into()),
        _ => Value::Text(s.into()),
    }
}

fn row_values(types: &[String], r: &SimpleQueryRow) -> Vec<Value> {
    (0..types.len()).map(|i| text_to_value(&types[i], r.get(i))).collect()
}

impl Driver for PostgresDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn ping(&mut self) -> Result<(), String> {
        self.client.simple_query("select 1").map(|_| ()).map_err(|e| e.to_string())
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        let esc = |s: &str| s.replace('\'', "''");
        let rows = |c: &mut Client, sql: String| -> Result<Vec<Vec<Option<String>>>, String> {
            let msgs = c.simple_query(&sql).map_err(|e| e.to_string())?;
            Ok(msgs
                .into_iter()
                .filter_map(|m| if let SimpleQueryMessage::Row(r) = m { Some((0..r.len()).map(|i| r.get(i).map(str::to_string)).collect()) } else { None })
                .collect())
        };
        match path.len() {
            0 => Ok(rows(&mut self.client, "select schema_name from information_schema.schemata where schema_name not like 'pg\\_%' and schema_name <> 'information_schema' order by 1".into())?
                .into_iter()
                .map(|r| SchemaNode::new(SchemaKind::Schema, r[0].clone().unwrap_or_default()))
                .collect()),
            1 => Ok(rows(&mut self.client, format!("select table_name, table_type from information_schema.tables where table_schema = '{}' order by table_type, table_name", esc(&path[0])))?
                .into_iter()
                .map(|r| SchemaNode::new(if r[1].as_deref() == Some("VIEW") { SchemaKind::View } else { SchemaKind::Table }, r[0].clone().unwrap_or_default()))
                .collect()),
            _ => {
                let (s, t) = (esc(&path[0]), esc(&path[1]));
                let mut out: Vec<SchemaNode> = rows(
                    &mut self.client,
                    format!(
                        "select c.column_name, c.data_type, exists(select 1 from information_schema.table_constraints tc join information_schema.key_column_usage k on k.constraint_name = tc.constraint_name and k.table_schema = tc.table_schema where tc.constraint_type = 'PRIMARY KEY' and tc.table_schema = c.table_schema and tc.table_name = c.table_name and k.column_name = c.column_name) from information_schema.columns c where c.table_schema = '{s}' and c.table_name = '{t}' order by c.ordinal_position"
                    ),
                )?
                .into_iter()
                .map(|r| {
                    let mut n = SchemaNode::new(SchemaKind::Column, r[0].clone().unwrap_or_default());
                    n.detail = r[1].clone().unwrap_or_default();
                    n.primary_key = r[2].as_deref() == Some("t");
                    n
                })
                .collect();
                out.extend(
                    rows(&mut self.client, format!("select indexname from pg_indexes where schemaname = '{s}' and tablename = '{t}' order by 1"))?
                        .into_iter()
                        .map(|r| SchemaNode::new(SchemaKind::Index, r[0].clone().unwrap_or_default())),
                );
                Ok(out)
            }
        }
    }

    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
        let mut sum = ExecSummary::default();
        let stmt = self.client.prepare(sql).map_err(|e| e.to_string())?;
        if stmt.columns().is_empty() {
            let n = self.client.execute(&stmt, &[]).map_err(|e| e.to_string())?;
            sum.rows_affected = Some(n);
            return Ok(sum);
        }
        let types: Vec<String> = stmt.columns().iter().map(|c| c.type_().name().to_string()).collect();
        let cols: Vec<Column> = stmt.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: c.type_().name().to_string() }).collect();
        if !sink(ExecEvent::Columns(cols)) {
            sum.cancelled = true;
            return Ok(sum);
        }
        let mut tx = self.client.transaction().map_err(|e| e.to_string())?;
        let declared = tx.batch_execute(&format!("DECLARE db_boy_cur NO SCROLL CURSOR FOR {sql}")).is_ok();
        if !declared {
            // 不能声明游标（EXPLAIN / SHOW 等）：回退一次性读取。失败的事务需要先结束。
            drop(tx);
            let msgs = self.client.simple_query(sql).map_err(|e| e.to_string())?;
            let rows: Vec<Vec<Value>> = msgs.iter().filter_map(|m| if let SimpleQueryMessage::Row(r) = m { Some(row_values(&types, r)) } else { None }).collect();
            sum.rows_returned = rows.len() as u64;
            for chunk in rows.chunks(BATCH) {
                if !sink(ExecEvent::Rows(chunk.to_vec())) {
                    sum.cancelled = true;
                    break;
                }
            }
            return Ok(sum);
        }
        loop {
            let msgs = match tx.simple_query(&format!("FETCH {BATCH} FROM db_boy_cur")) {
                Ok(m) => m,
                Err(e) if e.code().map(|c| c.code()) == Some("57014") => {
                    sum.cancelled = true;
                    break;
                }
                Err(e) => return Err(e.to_string()),
            };
            let rows: Vec<Vec<Value>> = msgs.iter().filter_map(|m| if let SimpleQueryMessage::Row(r) = m { Some(row_values(&types, r)) } else { None }).collect();
            if rows.is_empty() {
                break;
            }
            let n = rows.len();
            sum.rows_returned += n as u64;
            if !sink(ExecEvent::Rows(rows)) {
                sum.cancelled = true;
                break;
            }
            if n < BATCH {
                break;
            }
        }
        let _ = tx.rollback();
        Ok(sum)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let tok = self.cancel.clone();
        let tls = self.tls;
        Arc::new(move || {
            if tls {
                if let Ok(c) = native_tls::TlsConnector::builder().danger_accept_invalid_certs(true).build() {
                    let _ = tok.cancel_query(postgres_native_tls::MakeTlsConnector::new(c));
                }
            } else {
                let _ = tok.cancel_query(NoTls);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 为什么测：类型还原错了，数字列会按文本排序/右对齐失效，布尔显示成 t/f。
    #[test]
    fn text_values_restore_types() {
        assert_eq!(text_to_value("int4", Some("42")), Value::Int(42));
        assert_eq!(text_to_value("float8", Some("1.5")), Value::Float(1.5));
        assert_eq!(text_to_value("bool", Some("t")), Value::Bool(true));
        assert_eq!(text_to_value("bool", Some("f")), Value::Bool(false));
        assert!(matches!(text_to_value("jsonb", Some("{}")), Value::Json(_)));
        assert_eq!(text_to_value("text", None), Value::Null);
        assert_eq!(text_to_value("numeric", Some("1.10")), Value::Text("1.10".into())); // numeric 保留精度
        assert_eq!(text_to_value("int8", Some("oops")), Value::Text("oops".into()));
    }

    /// 需要真实服务器：`DBBOY_TEST_PG_URL=postgres://u:p@h/db cargo test -p drivers -- --ignored`
    #[test]
    #[ignore]
    fn live_stream_and_schema() {
        let url = std::env::var("DBBOY_TEST_PG_URL").expect("缺少 DBBOY_TEST_PG_URL");
        let cfg = ConnectionConfig::from_url("t", &url).unwrap();
        let mut d = PostgresDriver::connect(&cfg, "prefer").unwrap();
        d.ping().unwrap();
        let mut total = 0;
        d.execute("select g from generate_series(1, 5001) g", &mut |e| {
            if let ExecEvent::Rows(r) = e {
                total += r.len();
            }
            true
        })
        .unwrap();
        assert_eq!(total, 5001);
        assert!(!d.schema(&vec![]).unwrap().is_empty());
    }
}
