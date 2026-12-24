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
    /// 连接用了 TLS 时保存同一个连接器，取消请求（另开连接）要用同样的方式
    tls: Option<postgres_native_tls::MakeTlsConnector>,
}

/// 按 sslmode 策略构造 TLS 连接器。不校验的模式（prefer/require）与 libpq 一致：加密但不验证证书；
/// verify-ca 校验证书链，verify-full 再校验主机名；给了根证书时只信任该证书。
fn make_connector(c: &ConnectionConfig, pol: &sqlkit::sslmode::TlsPolicy) -> Result<postgres_native_tls::MakeTlsConnector, String> {
    let mut b = native_tls::TlsConnector::builder();
    if !pol.verify_chain {
        b.danger_accept_invalid_certs(true).danger_accept_invalid_hostnames(true);
    } else if !pol.verify_host {
        b.danger_accept_invalid_hostnames(true);
    }
    if !c.ssl_root_cert.trim().is_empty() {
        let pem = std::fs::read(c.ssl_root_cert.trim()).map_err(|e| sqlkit::errcode::coded(format!("读取根证书失败 {}：{e}", c.ssl_root_cert), "err.pg_cert_read", &[&c.ssl_root_cert, &e.to_string()]))?;
        let cert = native_tls::Certificate::from_pem(&pem).map_err(|e| sqlkit::errcode::coded(format!("根证书不是有效的 PEM：{e}"), "err.pg_cert_pem", &[&e.to_string()]))?;
        b.add_root_certificate(cert);
        if pol.verify_chain {
            b.disable_built_in_roots(true);
        }
    }
    let tls = b.build().map_err(|e| crate::error_chain(&e))?;
    Ok(postgres_native_tls::MakeTlsConnector::new(tls))
}

/// 服务器已经以「密码错 / 库不存在」回应：说明握手已成功，换另一种方式（明文）重试只会多记一次失败登录
/// （启用了「失败次数锁定账号」的服务器会把输错一次密码记成两次）。
/// 注意不能包含 28000：pg_hba「no encryption」的拒绝也是 28000，`allow` 模式下明文先试被拒后必须还能退到 TLS。
fn is_credentials_sqlstate(code: &str) -> bool {
    matches!(code, "28P01" | "3D000")
}

impl PostgresDriver {
    /// 按 `c.ssl_mode`（libpq 语义，空 = prefer）决定是否加密、是否校验证书，见 `sqlkit::sslmode`。
    pub fn connect(c: &ConnectionConfig) -> Result<Self, String> {
        use sqlkit::sslmode::{policy, Attempt};
        let pol = policy(&c.ssl_mode, !c.ssl_root_cert.trim().is_empty())?;
        let mut cfg = postgres::Config::new();
        // 经 SSH 隧道时 host 是 127.0.0.1：用原主机名做 TLS 主机名校验，实际连接地址走 hostaddr
        match (c.tls_host.is_empty(), c.host.parse::<std::net::IpAddr>()) {
            (false, Ok(ip)) => {
                cfg.host(&c.tls_host).hostaddr(ip);
            }
            _ => {
                cfg.host(&c.host);
            }
        }
        cfg.port(c.port.unwrap_or(5432));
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
        let mut last_err = String::new();
        for attempt in pol.attempts() {
            // 必须明确告诉驱动这一次是「必须 TLS」还是「必须明文」：驱动默认是 Prefer，服务器不支持 TLS 时会悄悄退回明文，
            // 于是 require / verify-ca / verify-full 在服务器没开 SSL（或 SSL 握手被中间人拦掉）时会静默以明文连接，用户却以为加密了
            let r = match attempt {
                Attempt::Plain => {
                    cfg.ssl_mode(postgres::config::SslMode::Disable);
                    cfg.connect(NoTls).map(|cl| (cl, None))
                }
                Attempt::Tls => {
                    cfg.ssl_mode(postgres::config::SslMode::Require);
                    let conn = make_connector(c, &pol)?;
                    cfg.connect(conn.clone()).map(|cl| (cl, Some(conn)))
                }
            };
            match r {
                Ok((client, tls)) => {
                    let cancel = client.cancel_token();
                    return Ok(Self { client, cancel, tls });
                }
                Err(e) => {
                    let stop = e.code().is_some_and(|c| is_credentials_sqlstate(c.code()));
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

fn pg_rows(c: &mut Client, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let msgs = c.simple_query(sql).map_err(|e| crate::error_chain(&e))?;
    Ok(msgs
        .into_iter()
        .filter_map(|m| if let SimpleQueryMessage::Row(r) = m { Some((0..r.len()).map(|i| r.get(i).map(str::to_string)).collect()) } else { None })
        .collect())
}

/// 解析 pg_indexes.indexdef：`CREATE [UNIQUE] INDEX n ON s.t USING btree (a, b DESC)` → (是否唯一, 列)
pub fn parse_pg_indexdef(def: &str) -> (bool, Vec<String>) {
    let unique = def.to_ascii_uppercase().starts_with("CREATE UNIQUE");
    let after = def.find(" USING ").map(|p| &def[p..]).unwrap_or(def);
    let (Some(open), Some(close)) = (after.find('('), after.rfind(')')) else { return (unique, vec![]) };
    // 按顶层逗号切分（表达式索引里的函数调用括号内的逗号不切）
    let (mut cols, mut depth, mut cur) = (vec![], 0i32, String::new());
    for ch in after[open + 1..close].chars() {
        match ch {
            '(' => {
                depth += 1;
                cur.push(ch)
            }
            ')' => {
                depth -= 1;
                cur.push(ch)
            }
            ',' if depth == 0 => cols.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    cols.push(cur);
    let cols = cols
        .into_iter()
        .map(|c| {
            let c = c.trim();
            let c = c.strip_suffix(" DESC").or_else(|| c.strip_suffix(" ASC")).unwrap_or(c).trim();
            c.trim_matches('"').to_string()
        })
        .filter(|c| !c.is_empty())
        .collect();
    (unique, cols)
}

fn row_values(types: &[String], r: &SimpleQueryRow) -> Vec<Value> {
    (0..types.len()).map(|i| text_to_value(&types[i], r.get(i))).collect()
}

impl Driver for PostgresDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn ping(&mut self) -> Result<(), String> {
        self.client.simple_query("select 1").map(|_| ()).map_err(|e| crate::error_chain(&e))
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        let esc = |s: &str| s.replace('\'', "''");
        let rows = |c: &mut Client, sql: String| -> Result<Vec<Vec<Option<String>>>, String> {
            let msgs = c.simple_query(&sql).map_err(|e| crate::error_chain(&e))?;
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
        let stmt = self.client.prepare(sql).map_err(|e| crate::error_chain(&e))?;
        if stmt.columns().is_empty() {
            let n = self.client.execute(&stmt, &[]).map_err(|e| crate::error_chain(&e))?;
            sum.rows_affected = Some(n);
            return Ok(sum);
        }
        let types: Vec<String> = stmt.columns().iter().map(|c| c.type_().name().to_string()).collect();
        let cols: Vec<Column> = stmt.columns().iter().map(|c| Column { name: c.name().to_string(), type_name: c.type_().name().to_string() }).collect();
        if !sink(ExecEvent::Columns(cols)) {
            sum.cancelled = true;
            return Ok(sum);
        }
        let mut tx = self.client.transaction().map_err(|e| crate::error_chain(&e))?;
        let declared = tx.batch_execute(&format!("DECLARE db_boy_cur NO SCROLL CURSOR FOR {sql}")).is_ok();
        if !declared {
            // 不能声明游标（EXPLAIN / SHOW 等）：回退一次性读取。失败的事务需要先结束。
            drop(tx);
            let msgs = self.client.simple_query(sql).map_err(|e| crate::error_chain(&e))?;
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
                Err(e) => return Err(crate::error_chain(&e)),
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

    fn table_defs(&mut self, schema: &str) -> Result<Vec<sqlkit::diff::TableDef>, String> {
        use core_db::tabledef::{RawCol, RawFk, RawIdx, assemble};
        let sc = schema.replace('\'', "''");
        let g = |r: &[Option<String>], i: usize| r.get(i).cloned().flatten().unwrap_or_default();
        let tables: Vec<String> = pg_rows(&mut self.client, &format!("select table_name from information_schema.tables where table_schema = '{sc}' and table_type = 'BASE TABLE' order by 1"))?.iter().map(|r| g(r, 0)).collect();
        let pks: Vec<(String, String)> = pg_rows(
            &mut self.client,
            &format!("select tc.table_name, k.column_name from information_schema.table_constraints tc join information_schema.key_column_usage k on k.constraint_name = tc.constraint_name and k.table_schema = tc.table_schema and k.table_name = tc.table_name where tc.constraint_type = 'PRIMARY KEY' and tc.table_schema = '{sc}'"),
        )?
        .iter()
        .map(|r| (g(r, 0), g(r, 1)))
        .collect();
        let cols = pg_rows(&mut self.client, &format!("select table_name, column_name, data_type, is_nullable, column_default from information_schema.columns where table_schema = '{sc}' order by table_name, ordinal_position"))?
            .into_iter()
            .map(|r| RawCol { pk: pks.contains(&(g(&r, 0), g(&r, 1))), table: g(&r, 0), name: g(&r, 1), type_name: g(&r, 2), nullable: g(&r, 3) == "YES", default: r.get(4).cloned().flatten(), extra: None })
            .collect();
        let mut idxs = vec![];
        for r in pg_rows(&mut self.client, &format!("select tablename, indexname, indexdef from pg_indexes where schemaname = '{sc}' order by tablename, indexname"))? {
            let name = g(&r, 1);
            if name.ends_with("_pkey") {
                continue;
            }
            let (unique, columns) = parse_pg_indexdef(&g(&r, 2));
            for c in columns {
                idxs.push(RawIdx { table: g(&r, 0), index: name.clone(), column: c, unique });
            }
        }
        let fks = pg_rows(
            &mut self.client,
            &format!("select tc.table_name, tc.constraint_name, kcu.column_name, ccu.table_name, ccu.column_name from information_schema.table_constraints tc join information_schema.key_column_usage kcu on tc.constraint_name = kcu.constraint_name and tc.table_schema = kcu.table_schema join information_schema.constraint_column_usage ccu on ccu.constraint_name = tc.constraint_name and ccu.table_schema = tc.table_schema where tc.constraint_type = 'FOREIGN KEY' and tc.table_schema = '{sc}' order by tc.table_name, tc.constraint_name, kcu.ordinal_position"),
        )?
        .into_iter()
        .map(|r| RawFk { table: g(&r, 0), constraint: g(&r, 1), column: g(&r, 2), ref_table: g(&r, 3), ref_column: g(&r, 4) })
        .collect();
        Ok(assemble(&tables, cols, idxs, fks))
    }

    fn cancel_handle(&self) -> CancelHandle {
        let tok = self.cancel.clone();
        let tls = self.tls.clone();
        Arc::new(move || match &tls {
            Some(conn) => {
                let _ = tok.cancel_query(conn.clone());
            }
            None => {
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

    #[test]
    fn indexdef_parsing() {
        assert_eq!(parse_pg_indexdef("CREATE INDEX idx ON public.t USING btree (a, b DESC)"), (false, vec!["a".into(), "b".into()]));
        assert_eq!(parse_pg_indexdef("CREATE UNIQUE INDEX u ON public.t USING btree (\"Mixed Case\")"), (true, vec!["Mixed Case".into()]));
        // 表达式索引里函数调用的逗号不能被切开
        assert_eq!(parse_pg_indexdef("CREATE INDEX e ON t USING btree (lower(coalesce(a, b)), c)").1, vec!["lower(coalesce(a, b))".to_string(), "c".to_string()]);
        assert_eq!(parse_pg_indexdef("garbage"), (false, vec![]));
    }

    /// 为什么测：连不上时用户只看到「error connecting to server」，域名解析失败 / 被拒绝 / 超时全分不出来。
    /// `.invalid` 是保留的顶级域，解析必然失败，不依赖外网。
    #[test]
    fn credentials_sqlstates_are_not_retried_in_another_transport() {
        assert!(is_credentials_sqlstate("28P01")); // invalid_password
        assert!(is_credentials_sqlstate("3D000")); // invalid_catalog_name
        // pg_hba 的「no encryption」拒绝也是 28000：必须还能退到 TLS
        assert!(!is_credentials_sqlstate("28000"));
        assert!(!is_credentials_sqlstate("08006"));
        assert!(!is_credentials_sqlstate(""));
    }

    #[test]
    fn connect_failure_says_why() {
        let cfg = ConnectionConfig::from_url("t", "postgres://u:p@no-such-host.invalid:5432/x").unwrap();
        let e = match PostgresDriver::connect(&cfg) {
            Ok(_) => panic!("不可能连上"),
            Err(e) => e,
        };
        eprintln!("CONNECT_ERR = {e:?}");
        assert_eq!(sqlkit::hint::connect_hint(&e), Some("hint.dns"), "真实的解析失败报错应能给出提示：{e}");
        assert!(e.contains("no-such-host") || e.to_lowercase().contains("lookup") || e.to_lowercase().contains("resolve") || e.to_lowercase().contains("not known") || e.to_lowercase().contains("nodename"), "连接失败的报错里没有任何具体原因：{e}");
    }

    /// 需要真实服务器：`DBBOY_TEST_PG_URL=postgres://u:p@h/db cargo test -p drivers -- --ignored`
    #[test]
    #[ignore]
    fn live_stream_and_schema() {
        let url = std::env::var("DBBOY_TEST_PG_URL").expect("缺少 DBBOY_TEST_PG_URL");
        let cfg = ConnectionConfig::from_url("t", &url).unwrap();
        let mut d = PostgresDriver::connect(&cfg).unwrap();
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
