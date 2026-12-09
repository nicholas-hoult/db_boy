//! MySQL / MariaDB 驱动（同步 `mysql` crate）。`query_iter` 本身流式读取。
//! 取消：另开连接执行 `KILL QUERY <connection_id>`。

use core_db::{CancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath, Value};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder};
use sqlkit::Dialect;
use std::sync::Arc;

const BATCH: usize = 2000;

// #20：Database 限定浏览范围；留空才枚举全部库。它不是跨库 SQL 的权限边界。
fn database_nodes(database: &str, enumerate: impl FnOnce() -> Result<Vec<String>, String>) -> Result<Vec<SchemaNode>, String> {
    let names = if database.is_empty() { enumerate()? } else { vec![database.to_string()] };
    Ok(names.into_iter().map(|name| SchemaNode::new(SchemaKind::Database, name)).collect())
}

pub struct MysqlDriver {
    conn: Conn,
    opts: OptsBuilder,
}

fn opts_of(c: &ConnectionConfig) -> OptsBuilder {
    OptsBuilder::new()
        .ip_or_hostname(Some(c.host.clone()))
        .tcp_port(c.port.unwrap_or(3306))
        .user(if c.user.is_empty() { None } else { Some(c.user.clone()) })
        .pass(if c.password.is_empty() { None } else { Some(c.password.clone()) })
        .db_name(if c.database.is_empty() { None } else { Some(c.database.clone()) })
        .tcp_connect_timeout(Some(std::time::Duration::from_secs(10)))
}

/// TLS 选项：不校验的模式（prefer / require）加密但不验证证书（与 libpq / libmysqlclient 一致）；
/// verify-ca 校验证书链，verify-full 再校验主机名；给了根证书就信任它。
fn ssl_opts_of(c: &ConnectionConfig, pol: &sqlkit::sslmode::TlsPolicy) -> mysql::SslOpts {
    let mut o = mysql::SslOpts::default();
    if !pol.verify_chain {
        o = o.with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true);
    } else if !pol.verify_host {
        o = o.with_danger_skip_domain_validation(true);
    }
    let root = c.ssl_root_cert.trim();
    if !root.is_empty() {
        o = o.with_root_cert_path(Some(std::path::PathBuf::from(root)));
    }
    o
}

/// 服务器已经以「用户名密码错 / 没有权限 / 库不存在 / 主机不允许」回应：说明握手已经成功，换另一种方式（明文）重试没有意义，
/// 只会多记一次失败登录——启用了「失败次数锁定账号」的服务器会把输错一次密码记成两次。
fn is_credentials_error(code: u16) -> bool {
    matches!(code, 1044 | 1045 | 1049 | 1130)
}

impl MysqlDriver {
    /// 按 `c.ssl_mode`（空 = prefer）决定是否加密、是否校验证书，见 `sqlkit::sslmode`；逻辑与 PostgreSQL 驱动一致。
    pub fn connect(c: &ConnectionConfig) -> Result<Self, String> {
        use sqlkit::sslmode::{policy, Attempt};
        let pol = policy(&c.ssl_mode, !c.ssl_root_cert.trim().is_empty())?;
        let mut last_err = String::new();
        for attempt in pol.attempts() {
            // 明确指定：没有 ssl_opts 就是明文，有就必须 TLS（服务器不支持会报错，不会悄悄退回明文）
            let opts = match attempt {
                Attempt::Plain => opts_of(c).ssl_opts(None::<mysql::SslOpts>),
                Attempt::Tls => opts_of(c).ssl_opts(Some(ssl_opts_of(c, &pol))),
            };
            match Conn::new(opts.clone()) {
                Ok(conn) => return Ok(Self { conn, opts }),
                Err(e) => {
                    let stop = matches!(&e, mysql::Error::MySqlError(me) if is_credentials_error(me.code));
                    last_err = crate::error_chain(&e);
                    if stop {
                        break;
                    }
                }
            }
        }
        Err(last_err)
    }
}

pub fn convert(v: mysql::Value) -> Value {
    use mysql::Value as M;
    match v {
        M::NULL => Value::Null,
        M::Bytes(b) => match String::from_utf8(b) {
            Ok(s) => Value::Text(s.into()),
            Err(e) => Value::Bytes(Arc::from(e.into_bytes())),
        },
        M::Int(i) => Value::Int(i),
        M::UInt(u) => i64::try_from(u).map(Value::Int).unwrap_or_else(|_| Value::Text(u.to_string().into())),
        M::Float(f) => Value::Float(f as f64),
        M::Double(f) => Value::Float(f),
        M::Date(y, mo, d, h, mi, s, us) => {
            if h == 0 && mi == 0 && s == 0 && us == 0 {
                Value::Text(format!("{y:04}-{mo:02}-{d:02}").into())
            } else {
                Value::Text(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}").into())
            }
        }
        M::Time(neg, days, h, mi, s, _) => Value::Text(format!("{}{:02}:{mi:02}:{s:02}", if neg { "-" } else { "" }, days * 24 + h as u32).into()),
    }
}

/// 文本协议下所有值都是字节串，整数列也会变成 Text。按列类型把它还原成数字：
/// 否则 MySQL 的整数主键和 PG 的 Int 对不上（数据比对会把整张表都报成差异），网格也没法按数值处理。
/// 无符号大数超出 i64、DECIMAL（要保精度）、字符串列都保持原样。
pub fn convert_typed(v: mysql::Value, ty: mysql::consts::ColumnType) -> Value {
    use mysql::consts::ColumnType as T;
    if let mysql::Value::Bytes(b) = &v {
        let text = std::str::from_utf8(b).ok();
        match ty {
            T::MYSQL_TYPE_TINY | T::MYSQL_TYPE_SHORT | T::MYSQL_TYPE_LONG | T::MYSQL_TYPE_LONGLONG | T::MYSQL_TYPE_INT24 | T::MYSQL_TYPE_YEAR => {
                if let Some(i) = text.and_then(|s| s.parse::<i64>().ok()) {
                    return Value::Int(i);
                }
            }
            T::MYSQL_TYPE_FLOAT | T::MYSQL_TYPE_DOUBLE => {
                if let Some(f) = text.and_then(|s| s.parse::<f64>().ok()).filter(|f| f.is_finite()) {
                    return Value::Float(f);
                }
            }
            _ => {}
        }
    }
    convert(v)
}

impl Driver for MysqlDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Mysql
    }

    fn ping(&mut self) -> Result<(), String> {
        self.conn.ping().map_err(|e| e.to_string())
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('\'', "''");
        match path.len() {
            0 => {
                let opts = mysql::Opts::from(self.opts.clone());
                database_nodes(opts.get_db_name().unwrap_or_default(), || {
                    self.conn.query("select schema_name from information_schema.schemata order by 1").map_err(|e| e.to_string())
                })
            }
            1 => {
                let v: Vec<(String, String)> = self
                    .conn
                    .query(format!("select table_name, table_type from information_schema.tables where table_schema = '{}' order by table_type, table_name", esc(&path[0])))
                    .map_err(|e| e.to_string())?;
                Ok(v.into_iter().map(|(n, t)| SchemaNode::new(if t == "VIEW" { SchemaKind::View } else { SchemaKind::Table }, n)).collect())
            }
            _ => {
                let (d, t) = (esc(&path[0]), esc(&path[1]));
                let cols: Vec<(String, String, String)> = self
                    .conn
                    .query(format!("select column_name, column_type, column_key from information_schema.columns where table_schema = '{d}' and table_name = '{t}' order by ordinal_position"))
                    .map_err(|e| e.to_string())?;
                let mut out: Vec<SchemaNode> = cols
                    .into_iter()
                    .map(|(n, ty, k)| {
                        let mut s = SchemaNode::new(SchemaKind::Column, n);
                        s.detail = ty;
                        s.primary_key = k == "PRI";
                        s
                    })
                    .collect();
                let idx: Vec<String> = self.conn.query(format!("select distinct index_name from information_schema.statistics where table_schema = '{d}' and table_name = '{t}'")).map_err(|e| e.to_string())?;
                out.extend(idx.into_iter().map(|n| SchemaNode::new(SchemaKind::Index, n)));
                Ok(out)
            }
        }
    }

    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
        let mut sum = ExecSummary::default();
        let mut res = self.conn.query_iter(sql).map_err(|e| e.to_string())?;
        let cols = res.columns();
        let cols = cols.as_ref();
        if cols.is_empty() {
            sum.rows_affected = Some(res.affected_rows());
            return Ok(sum);
        }
        let n = cols.len();
        let types: Vec<mysql::consts::ColumnType> = cols.iter().map(|c| c.column_type()).collect();
        let columns: Vec<Column> = cols.iter().map(|c| Column { name: c.name_str().to_string(), type_name: format!("{:?}", c.column_type()).trim_start_matches("MYSQL_TYPE_").to_lowercase() }).collect();
        if !sink(ExecEvent::Columns(columns)) {
            sum.cancelled = true;
            return Ok(sum);
        }
        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(BATCH);
        for row in res.by_ref() {
            let row = match row {
                Ok(r) => r,
                // 1317 = Query execution was interrupted（被 KILL QUERY）
                Err(mysql::Error::MySqlError(e)) if e.code == 1317 => {
                    sum.cancelled = true;
                    break;
                }
                Err(e) => return Err(e.to_string()),
            };
            batch.push((0..n).map(|i| convert_typed(row.as_ref(i).cloned().unwrap_or(mysql::Value::NULL), types[i])).collect());
            sum.rows_returned += 1;
            if batch.len() >= BATCH && !sink(ExecEvent::Rows(std::mem::take(&mut batch))) {
                sum.cancelled = true;
                // 提前结束需要把剩余结果读完/丢弃，由 drop 处理；通过 KILL 更快（调用方会调 cancel_handle）
                return Ok(sum);
            }
        }
        if !batch.is_empty() {
            sink(ExecEvent::Rows(batch));
        }
        Ok(sum)
    }

    fn table_defs(&mut self, schema: &str) -> Result<Vec<sqlkit::diff::TableDef>, String> {
        use core_db::tabledef::{RawCol, RawFk, RawIdx, assemble};
        let sc = schema.replace('\\', "\\\\").replace('\'', "''");
        let tables: Vec<String> = self.conn.query(format!("select table_name from information_schema.tables where table_schema = '{sc}' and table_type = 'BASE TABLE' order by 1")).map_err(|e| e.to_string())?;
        let cols: Vec<RawCol> = self
            .conn
            .query::<(String, String, String, String, Option<String>, String), _>(format!("select table_name, column_name, column_type, is_nullable, column_default, column_key from information_schema.columns where table_schema = '{sc}' order by table_name, ordinal_position"))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(table, name, type_name, nullable, default, key)| RawCol { table, name, type_name, nullable: nullable == "YES", default, pk: key == "PRI" })
            .collect();
        let idxs: Vec<RawIdx> = self
            .conn
            .query::<(String, String, String, i64), _>(format!("select table_name, index_name, column_name, non_unique from information_schema.statistics where table_schema = '{sc}' and index_name <> 'PRIMARY' order by table_name, index_name, seq_in_index"))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(table, index, column, non_unique)| RawIdx { table, index, column, unique: non_unique == 0 })
            .collect();
        let fks: Vec<RawFk> = self
            .conn
            .query::<(String, String, String, String, String), _>(format!("select table_name, constraint_name, column_name, referenced_table_name, referenced_column_name from information_schema.key_column_usage where table_schema = '{sc}' and referenced_table_name is not null order by table_name, constraint_name, ordinal_position"))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(table, constraint, column, ref_table, ref_column)| RawFk { table, constraint, column, ref_table, ref_column })
            .collect();
        Ok(assemble(&tables, cols, idxs, fks))
    }

    fn cancel_handle(&self) -> CancelHandle {
        let id = self.conn.connection_id();
        let opts = self.opts.clone();
        Arc::new(move || {
            if let Ok(mut c) = Conn::new(opts.clone()) {
                let _ = c.query_drop(format!("KILL QUERY {id}"));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysql::Value as M;

    // #20：单独测试库树范围，不依赖 MySQL 服务。错了时界面会忽略 Database，列出服务器上的全部库。
    #[test]
    fn configured_database_excludes_other_databases() {
        let nodes = database_nodes("shop", || Ok(vec!["account".into(), "shop".into(), "mysql".into()])).unwrap();
        assert_eq!(nodes, vec![SchemaNode::new(SchemaKind::Database, "shop")]);
        assert!(nodes[0].expandable);
    }

    #[test]
    fn configured_database_skips_server_enumeration() {
        let nodes = database_nodes("shop", || Err("不应枚举全部库".into())).unwrap();
        assert_eq!(nodes, vec![SchemaNode::new(SchemaKind::Database, "shop")]);
    }

    #[test]
    fn configured_database_preserves_its_exact_name() {
        for database in ["Sales", "客户库", "a'b\\c", " shop "] {
            let nodes = database_nodes(database, || Ok(vec!["other".into()])).unwrap();
            assert_eq!(nodes, vec![SchemaNode::new(SchemaKind::Database, database)]);
        }
    }

    #[test]
    fn empty_database_keeps_server_enumeration() {
        let names = vec!["account".to_string(), "shop".to_string()];
        let nodes = database_nodes("", || Ok(names.clone())).unwrap();
        assert_eq!(nodes, names.into_iter().map(|name| SchemaNode::new(SchemaKind::Database, name)).collect::<Vec<_>>());
        assert!(database_nodes("", || Ok(vec![])).unwrap().is_empty());
        assert_eq!(database_nodes("", || Err("无权枚举".into())), Err("无权枚举".into()));
    }

    #[test]
    fn connection_options_keep_configured_database() {
        let mut cfg = ConnectionConfig::new("test", "test", core_db::Engine::Mysql);
        cfg.database = "shop".into();
        let opts = mysql::Opts::from(opts_of(&cfg));
        assert_eq!(opts.get_db_name(), Some("shop"));
        cfg.database.clear();
        assert_eq!(mysql::Opts::from(opts_of(&cfg)).get_db_name(), None);
    }

    /// 为什么测：MySQL 文本协议返回 Bytes，类型映射错了会让文本变成乱码/二进制，大无符号数溢出。
    #[test]
    fn credentials_errors_are_not_retried_in_another_transport() {
        // 1045 Access denied、1044 库权限、1049 未知库、1130 主机不允许：握手已成功，别重试
        for code in [1044u16, 1045, 1049, 1130] {
            assert!(is_credentials_error(code), "{code}");
        }
        // 3159 服务器强制加密（allow 模式下明文先试会得到它，必须还能退到 TLS）、2026 SSL 连接错误、0：要继续尝试
        for code in [3159u16, 2026, 2003, 0] {
            assert!(!is_credentials_error(code), "{code}");
        }
    }

    #[test]
    fn value_conversion() {
        assert_eq!(convert(M::NULL), Value::Null);
        assert_eq!(convert(M::Bytes(b"hi".to_vec())), Value::Text("hi".into()));
        assert!(matches!(convert(M::Bytes(vec![0xff, 0xfe])), Value::Bytes(_)));
        assert_eq!(convert(M::UInt(u64::MAX)), Value::Text(u64::MAX.to_string().into()));
        assert_eq!(convert(M::UInt(7)), Value::Int(7));
        assert_eq!(convert(M::Date(2026, 11, 12, 0, 0, 0, 0)), Value::Text("2026-11-12".into()));
        assert_eq!(convert(M::Date(2026, 11, 12, 1, 2, 3, 0)), Value::Text("2026-11-12 01:02:03".into()));
        assert_eq!(convert(M::Time(true, 1, 2, 3, 4, 0)), Value::Text("-26:03:04".into()));
    }

    /// 为什么测：文本协议把整数列也返回成字节串；不按列类型还原，整数主键就是 Text("1")，和 PG 的 Int(1) 对不上，
    /// 数据比对会把整张表都报成「只在源里 + 只在目标里」（联调时真实发生过）。
    #[test]
    fn typed_conversion_restores_numbers_from_text_protocol() {
        use mysql::consts::ColumnType as T;
        let b = |s: &str| M::Bytes(s.as_bytes().to_vec());
        assert_eq!(convert_typed(b("42"), T::MYSQL_TYPE_LONG), Value::Int(42));
        assert_eq!(convert_typed(b("-7"), T::MYSQL_TYPE_TINY), Value::Int(-7));
        assert_eq!(convert_typed(b("9"), T::MYSQL_TYPE_LONGLONG), Value::Int(9));
        assert_eq!(convert_typed(b("2026"), T::MYSQL_TYPE_YEAR), Value::Int(2026));
        assert_eq!(convert_typed(b("1.5"), T::MYSQL_TYPE_DOUBLE), Value::Float(1.5));
        assert_eq!(convert_typed(b("1.1"), T::MYSQL_TYPE_FLOAT), Value::Float(1.1));
        // 超出 i64 的无符号数、DECIMAL（保精度）、字符串列：保持文本
        assert_eq!(convert_typed(b("18446744073709551615"), T::MYSQL_TYPE_LONGLONG), Value::Text("18446744073709551615".into()));
        assert_eq!(convert_typed(b("10.50"), T::MYSQL_TYPE_NEWDECIMAL), Value::Text("10.50".into()));
        assert_eq!(convert_typed(b("42"), T::MYSQL_TYPE_VAR_STRING), Value::Text("42".into()));
        // 无法解析、NULL、二进制协议已经是数字的情况
        assert_eq!(convert_typed(b("abc"), T::MYSQL_TYPE_LONG), Value::Text("abc".into()));
        assert_eq!(convert_typed(b("nan"), T::MYSQL_TYPE_DOUBLE), Value::Text("nan".into()));
        assert_eq!(convert_typed(M::NULL, T::MYSQL_TYPE_LONG), Value::Null);
        assert_eq!(convert_typed(M::Int(5), T::MYSQL_TYPE_LONG), Value::Int(5));
    }

    // #20：真实驱动路径验证默认库、根节点和表列表一致。只读元数据，不创建或删除库表。
    #[test]
    #[ignore]
    fn live_database_scope() {
        let url = std::env::var("DBBOY_TEST_MYSQL_URL").expect("缺少 DBBOY_TEST_MYSQL_URL");
        let mut cfg = ConnectionConfig::from_url("t", &url).unwrap();
        assert!(!cfg.database.is_empty(), "测试 URL 必须指定数据库");
        let mut d = MysqlDriver::connect(&cfg).unwrap();
        let current: Option<String> = d.conn.query_first("select database()").unwrap();
        assert_eq!(current.as_deref(), Some(cfg.database.as_str()));
        let expected = vec![SchemaNode::new(SchemaKind::Database, cfg.database.clone())];
        assert_eq!(d.schema(&vec![]).unwrap(), expected);
        let tables = d.schema(&vec![cfg.database.clone()]).unwrap();
        assert!(tables.iter().all(|n| matches!(n.kind, SchemaKind::Table | SchemaKind::View)));

        cfg.database.clear();
        let mut server = MysqlDriver::connect(&cfg).unwrap();
        let all = server.schema(&vec![]).unwrap();
        assert!(all.contains(&expected[0]));
        // 手动 USE 只改变 SQL 默认库，不应把连接的库树范围也悄悄切走。
        if let Some(other) = all.iter().find(|n| n.name != expected[0].name) {
            d.conn.query_drop(format!("USE `{}`", other.name.replace('`', "``"))).unwrap();
            assert_eq!(d.schema(&vec![]).unwrap(), expected);
        }
    }

    /// `DBBOY_TEST_MYSQL_URL=mysql://u:p@h/db cargo test -p drivers -- --ignored`
    #[test]
    #[ignore]
    fn live_query() {
        let url = std::env::var("DBBOY_TEST_MYSQL_URL").expect("缺少 DBBOY_TEST_MYSQL_URL");
        let cfg = ConnectionConfig::from_url("t", &url).unwrap();
        let mut d = MysqlDriver::connect(&cfg).unwrap();
        d.ping().unwrap();
        let mut total = 0;
        d.execute("select 1 union select 2", &mut |e| {
            if let ExecEvent::Rows(r) = e {
                total += r.len();
            }
            true
        })
        .unwrap();
        assert_eq!(total, 2);
    }
}
