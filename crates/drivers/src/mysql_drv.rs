//! MySQL / MariaDB 驱动（同步 `mysql` crate）。`query_iter` 本身流式读取。
//! 取消：另开连接执行 `KILL QUERY <connection_id>`。

use core_db::batch::{should_flush, FLUSH_ROWS};
use core_db::{CancelHandle, CheckedCancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath, Value};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder};
use sqlkit::Dialect;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// 只限制辅助连接；从实际连接成功的选项复制，保留 host、认证和 TLS。
fn cancel_opts(opts: &OptsBuilder, timeout: Duration) -> OptsBuilder {
    opts.clone().tcp_connect_timeout(Some(timeout)).read_timeout(Some(timeout)).write_timeout(Some(timeout))
}

fn kill_query(opts: OptsBuilder, id: u32) -> Result<(), String> {
    let mut conn = Conn::new(opts).map_err(|e| e.to_string())?;
    conn.query_drop(format!("KILL QUERY {id}")).map_err(|e| e.to_string())
}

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

/// 把 information_schema.COLUMNS 的 EXTRA / COLUMN_COMMENT 转成 `ColumnDef::extra`：MODIFY COLUMN 时必须原样带上的列属性。
/// 只认能写回列定义的几项：`auto_increment`、`on update <表达式>`、`INVISIBLE`；
/// `DEFAULT_GENERATED`（MySQL 8 标记默认值是表达式）不是 SQL，`VIRTUAL / STORED GENERATED`（生成列）这里写不回去，都跳过。
/// 注释按 MySQL 字面量规则转义（单引号、反斜杠）；空注释不生成 COMMENT。什么都没有时为 None。
fn column_extra(extra: &str, comment: &str) -> Option<String> {
    let words: Vec<&str> = extra.split_whitespace().collect();
    let mut parts: Vec<String> = vec![];
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        if w.eq_ignore_ascii_case("auto_increment") {
            parts.push("AUTO_INCREMENT".into());
        } else if w.eq_ignore_ascii_case("invisible") {
            parts.push("INVISIBLE".into());
        } else if w.eq_ignore_ascii_case("on") && words.get(i + 1).is_some_and(|u| u.eq_ignore_ascii_case("update")) {
            if let Some(v) = words.get(i + 2) {
                parts.push(format!("ON UPDATE {v}"));
            }
            i += 3;
            continue;
        }
        i += 1;
    }
    if !comment.is_empty() {
        parts.push(format!("COMMENT {}", sqlkit::dml::literal(Dialect::Mysql, &sqlkit::dml::Lit::Text(comment.to_string()))));
    }
    if parts.is_empty() { None } else { Some(parts.join(" ")) }
}

/// 把 information_schema.COLUMNS 的 COLUMN_DEFAULT 转成能直接写进列定义的 SQL 片段（`DEFAULT <它>`）。
/// 为什么要转：MySQL 对字面量默认值返回不带引号的原文——varchar 默认 `abc` 原样拼成 `DEFAULT abc`，
/// MySQL 把它当列名报错；表达式默认值（EXTRA 含 `DEFAULT_GENERATED`）在 MySQL 8 里要写成 `DEFAULT (expr)`。
/// MariaDB 返回的字面量已经带引号（`'abc'`），无默认值时返回字符串 `NULL`。
fn column_default_sql(default: Option<&str>, extra: &str, column_type: &str) -> Option<String> {
    let v = default?;
    let upper = v.trim().to_ascii_uppercase();
    let ty = column_type.trim().to_ascii_lowercase();
    // 时间类型的 CURRENT_TIMESTAMP / NOW() 等可以不加括号（MySQL 5.7 也不标 DEFAULT_GENERATED）
    let is_now = upper.starts_with("CURRENT_TIMESTAMP") || upper.starts_with("NOW(") || upper.starts_with("LOCALTIME");
    if is_now && (ty.starts_with("timestamp") || ty.starts_with("datetime")) {
        return Some(v.to_string());
    }
    if extra.split_whitespace().any(|w| w.eq_ignore_ascii_case("DEFAULT_GENERATED")) {
        return Some(format!("({v})"));
    }
    // MariaDB：已经是带引号的字面量 / `NULL`；位串字面量 b'1'
    if v.starts_with('\'') || (v.len() > 2 && (v.starts_with("b'") || v.starts_with("B'"))) {
        return Some(v.to_string());
    }
    if upper == "NULL" {
        return None;
    }
    let numeric = ["tinyint", "smallint", "mediumint", "int", "bigint", "decimal", "numeric", "float", "double", "real", "year"].iter().any(|t| ty.starts_with(t));
    if numeric && sqlkit::dml::is_number_literal(v) {
        return Some(v.to_string());
    }
    Some(sqlkit::dml::literal(Dialect::Mysql, &sqlkit::dml::Lit::Text(v.to_string())))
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
        let mut res = match self.conn.query_iter(sql) {
            Ok(res) => res,
            // KILL QUERY 也可能在服务器返回首个结果包前发生（如 SELECT SLEEP）。
            Err(mysql::Error::MySqlError(e)) if e.code == 1317 => {
                sum.cancelled = true;
                return Ok(sum);
            }
            Err(e) => return Err(e.to_string()),
        };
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
        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(FLUSH_ROWS);
        let mut last_flush = Instant::now();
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
            // 按行数或时间交付：慢速读行时也要定期回到 sink，取消才能被及时发现（#24）
            if should_flush(batch.len(), last_flush.elapsed()) {
                let keep_going = sink(ExecEvent::Rows(std::mem::take(&mut batch)));
                last_flush = Instant::now();
                if !keep_going {
                    sum.cancelled = true;
                    // 不能让 res 正常析构：它会把服务器还没发完的结果逐行读完，期间一直阻塞。
                    // 忘掉它，连接上留着未读完的数据，由调用方按 abandoned 丢弃并重连。
                    std::mem::forget(res);
                    sum.abandoned = true;
                    return Ok(sum);
                }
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
            .query::<(String, String, String, String, Option<String>, String, Option<String>, Option<String>), _>(format!("select table_name, column_name, column_type, is_nullable, column_default, column_key, extra, column_comment from information_schema.columns where table_schema = '{sc}' order by table_name, ordinal_position"))
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(table, name, type_name, nullable, default, key, extra, comment)| {
                let extra = extra.unwrap_or_default();
                let default = column_default_sql(default.as_deref(), &extra, &type_name);
                RawCol { table, name, type_name, nullable: nullable == "YES", default, pk: key == "PRI", extra: column_extra(&extra, &comment.unwrap_or_default()) }
            })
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
        let cancel = self.checked_cancel_handle();
        Arc::new(move || {
            let _ = cancel();
        })
    }

    fn checked_cancel_handle(&self) -> CheckedCancelHandle {
        let id = self.conn.connection_id();
        let opts = cancel_opts(&self.opts, CANCEL_TIMEOUT);
        Arc::new(move || kill_query(opts.clone(), id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysql::Value as M;

    // 取消必须走真实 mysql 客户端和本地合成协议；错了会把 1317 显示成查询失败，或吞掉停止失败。
    // 所有 listener 仅绑定回环地址，不使用环境里的数据库连接。
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::{Duration, Instant};

    fn write_packet(stream: &mut TcpStream, seq: u8, payload: &[u8]) {
        let len = payload.len() as u32;
        stream.write_all(&[len as u8, (len >> 8) as u8, (len >> 16) as u8, seq]).unwrap();
        stream.write_all(payload).unwrap();
    }

    fn read_packet(stream: &mut TcpStream) -> Vec<u8> {
        let mut header = [0; 4];
        stream.read_exact(&mut header).unwrap();
        let len = header[0] as usize | (header[1] as usize) << 8 | (header[2] as usize) << 16;
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).unwrap();
        payload
    }

    fn greeting(stream: &mut TcpStream) {
        greeting_with_version(stream, 10);
    }

    fn greeting_with_version(stream: &mut TcpStream, version: u8) {
        let caps = 0x0008_a201u32; // PROTOCOL_41、SECURE_CONNECTION、PLUGIN_AUTH 等
        let mut payload = vec![version];
        payload.extend_from_slice(b"8.0.36-synthetic\0");
        payload.extend_from_slice(&42u32.to_le_bytes());
        payload.extend_from_slice(b"12345678\0");
        payload.extend_from_slice(&(caps as u16).to_le_bytes());
        payload.push(45); // utf8mb4
        payload.extend_from_slice(&2u16.to_le_bytes()); // autocommit
        payload.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
        payload.push(21);
        payload.extend_from_slice(&[0; 10]);
        payload.extend_from_slice(b"abcdefghijkl\0mysql_native_password\0");
        write_packet(stream, 0, &payload);
    }

    fn handshake(stream: &mut TcpStream) {
        greeting(stream);
        let _response = read_packet(stream);
        write_packet(stream, 2, &[0, 0, 0, 2, 0, 0, 0]);
    }

    fn error_packet(code: u16, message: &str) -> Vec<u8> {
        let mut payload = vec![0xff];
        payload.extend_from_slice(&code.to_le_bytes());
        payload.extend_from_slice(b"#HY000");
        payload.extend_from_slice(message.as_bytes());
        payload
    }

    fn synthetic_opts(listener: &TcpListener) -> OptsBuilder {
        OptsBuilder::new()
            .ip_or_hostname(Some("127.0.0.1"))
            .tcp_port(listener.local_addr().unwrap().port())
            .prefer_socket(false)
            .max_allowed_packet(Some(1024 * 1024))
            .read_timeout(Some(Duration::from_secs(2)))
            .write_timeout(Some(Duration::from_secs(2)))
            .tcp_connect_timeout(Some(Duration::from_secs(2)))
    }

    #[test]
    fn interrupted_before_query_iter_returns_is_cancelled_and_connection_is_reusable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            handshake(&mut stream);
            assert_eq!(read_packet(&mut stream), b"\x03SELECT SLEEP(30)");
            write_packet(&mut stream, 1, &error_packet(1317, "Query execution was interrupted"));
            assert_eq!(read_packet(&mut stream), b"\x03DO 1");
            write_packet(&mut stream, 1, &[0, 0, 0, 2, 0, 0, 0]);
            assert_eq!(read_packet(&mut stream), b"\x01"); // COM_QUIT，只随客户端正常析构
        });
        let mut driver = MysqlDriver { conn: Conn::new(opts.clone()).unwrap(), opts };
        let interrupted = driver.execute("SELECT SLEEP(30)", &mut |_| panic!("取消前不应发送结果"));
        // 即便断言失败也正常关闭 socket，让合成服务线程结束。
        let next = driver.execute("DO 1", &mut |_| true);
        drop(driver);
        server.join().unwrap();
        let summary = interrupted.expect("1317 必须返回取消摘要而不是查询错误");
        assert!(summary.cancelled);
        assert_eq!(summary.rows_returned, 0);
        assert!(!next.unwrap().cancelled);
    }

    fn lenenc_str(out: &mut Vec<u8>, s: &str) {
        out.push(s.len() as u8);
        out.extend_from_slice(s.as_bytes());
    }

    /// 单列文本结果：列定义 + `rows` 行，每行之间停 `gap`，模拟慢速读行。
    /// 客户端中途断开时写入失败，直接结束，不 panic。返回实际写出的行数。
    fn stream_slow_rows(stream: &mut TcpStream, rows: usize, gap: Duration) -> usize {
        let mut seq = 1u8;
        let mut send = |stream: &mut TcpStream, payload: &[u8]| -> bool {
            let len = payload.len() as u32;
            let ok = stream.write_all(&[len as u8, (len >> 8) as u8, (len >> 16) as u8, seq]).is_ok() && stream.write_all(payload).is_ok();
            seq = seq.wrapping_add(1);
            ok
        };
        assert!(send(stream, &[1])); // 列数
        let mut def = Vec::new();
        for s in ["def", "", "", "", "c", "c"] {
            lenenc_str(&mut def, s);
        }
        def.push(0x0c);
        def.extend_from_slice(&45u16.to_le_bytes());
        def.extend_from_slice(&255u32.to_le_bytes());
        def.push(0xfd); // VAR_STRING
        def.extend_from_slice(&[0, 0, 0, 0, 0]);
        assert!(send(stream, &def));
        assert!(send(stream, &[0xfe, 0, 0, 2, 0])); // 列定义结束的 EOF
        let mut sent = 0;
        for i in 0..rows {
            let mut row = Vec::new();
            lenenc_str(&mut row, &format!("row-{i}"));
            if !send(stream, &row) {
                return sent;
            }
            sent += 1;
            thread::sleep(gap);
        }
        send(stream, &[0xfe, 0, 0, 2, 0]);
        sent
    }

    // #24 复发：服务器慢慢吐行时，点“停止”要在一个批次间隔内生效，不能等整个结果读完。
    // 错了在界面上就是停止按钮红着、查询继续跑几百秒。
    #[test]
    fn cancel_while_rows_are_streaming_returns_promptly_and_abandons_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            assert_eq!(read_packet(&mut stream), b"\x03SELECT c FROM slow");
            stream_slow_rows(&mut stream, 40, Duration::from_millis(100))
        });
        let mut driver = MysqlDriver { conn: Conn::new(opts.clone()).unwrap(), opts };
        let started = Instant::now();
        let mut got_rows = 0usize;
        let summary = driver
            .execute("SELECT c FROM slow", &mut |ev| match ev {
                ExecEvent::Columns(_) => true,
                ExecEvent::Rows(r) => {
                    got_rows += r.len();
                    false // 用户点了停止
                }
            })
            .unwrap();
        let exec_elapsed = started.elapsed();
        let drop_started = Instant::now();
        drop(driver);
        let drop_elapsed = drop_started.elapsed();
        let sent = server.join().unwrap();
        assert!(exec_elapsed < Duration::from_millis(1500), "取消后 execute 仍花了 {exec_elapsed:?}，说明在等剩余行");
        assert!(summary.cancelled);
        assert!(summary.abandoned, "结果没读完，必须标记连接作废");
        assert!(got_rows >= 1 && got_rows < 40, "只应交出已读到的行，实际 {got_rows}");
        assert!(drop_elapsed < Duration::from_millis(500), "丢弃连接不应排空剩余结果，实际 {drop_elapsed:?}");
        assert!(sent < 40, "服务器不应被读完整个结果集，实际写出 {sent} 行");
    }

    // 回归：不取消时，慢速结果完整读完，连接保持可用，不被标记为作废。
    #[test]
    fn slow_result_without_cancel_is_fully_read_and_not_abandoned() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            handshake(&mut stream);
            assert_eq!(read_packet(&mut stream), b"\x03SELECT c FROM slow");
            stream_slow_rows(&mut stream, 6, Duration::from_millis(60));
            let _ = read_packet(&mut stream); // COM_QUIT
        });
        let mut driver = MysqlDriver { conn: Conn::new(opts.clone()).unwrap(), opts };
        let mut got_rows = 0usize;
        let summary = driver
            .execute("SELECT c FROM slow", &mut |ev| {
                if let ExecEvent::Rows(r) = ev {
                    got_rows += r.len();
                }
                true
            })
            .unwrap();
        drop(driver);
        server.join().unwrap();
        assert_eq!(got_rows, 6);
        assert_eq!(summary.rows_returned, 6);
        assert!(!summary.cancelled);
        assert!(!summary.abandoned);
    }

    #[test]
    fn ordinary_query_error_is_returned_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            handshake(&mut stream);
            assert_eq!(read_packet(&mut stream), b"\x03invalid SQL");
            write_packet(&mut stream, 1, &error_packet(1064, "synthetic syntax error"));
            assert_eq!(read_packet(&mut stream), b"\x01");
        });
        let mut driver = MysqlDriver { conn: Conn::new(opts.clone()).unwrap(), opts };
        let result = driver.execute("invalid SQL", &mut |_| true);
        drop(driver);
        server.join().unwrap();
        assert_eq!(result.unwrap_err(), "MySqlError { ERROR 1064 (HY000): synthetic syntax error }");
    }

    #[test]
    fn cancel_timeouts_do_not_change_normal_query_or_other_connection_options() {
        let cfg = ConnectionConfig::from_url("synthetic", "mysql://test:secret@127.0.0.1:3307/test").unwrap();
        for tls in [None, Some(mysql::SslOpts::default().with_root_cert_path(Some(std::path::PathBuf::from("synthetic-ca.pem"))).with_danger_skip_domain_validation(true))] {
            let opts = opts_of(&cfg).ssl_opts(tls).prefer_socket(false).init(vec!["SET @synthetic = 1"]);
            let normal: mysql::Opts = opts.clone().into();
            assert_eq!(normal.get_tcp_connect_timeout(), Some(Duration::from_secs(10)));
            assert_eq!(normal.get_read_timeout(), None);
            assert_eq!(normal.get_write_timeout(), None);
            let cancelled: mysql::Opts = cancel_opts(&opts, CANCEL_TIMEOUT).into();
            assert_eq!(cancelled.get_tcp_connect_timeout(), Some(Duration::from_secs(5)));
            assert_eq!(cancelled.get_read_timeout(), Some(&Duration::from_secs(5)));
            assert_eq!(cancelled.get_write_timeout(), Some(&Duration::from_secs(5)));
            let restored: mysql::Opts = OptsBuilder::from_opts(cancelled)
                .tcp_connect_timeout(normal.get_tcp_connect_timeout())
                .read_timeout(normal.get_read_timeout().copied())
                .write_timeout(normal.get_write_timeout().copied())
                .into();
            assert_eq!(restored, normal, "取消只准改三个超时，必须保留 host/TLS/认证/其他选项");
            assert_eq!(mysql::Opts::from(opts), normal, "原选项不能被修改");
        }
    }

    #[test]
    fn cancel_connection_handshake_wait_is_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            // 不发握手，直到客户端完成；红灯也最多阻塞 500ms，不拖慢测试。
            let _ = done_rx.recv_timeout(Duration::from_millis(500));
        });
        let start = Instant::now();
        let result = kill_query(cancel_opts(&opts, Duration::from_millis(80)), 42);
        let elapsed = start.elapsed();
        let _ = done_tx.send(());
        server.join().unwrap();
        eprintln!("synthetic handshake timeout elapsed={elapsed:?}, result={result:?}");
        assert!(result.is_err(), "握手失败必须上报");
        assert!(elapsed < Duration::from_millis(400), "辅助连接没有应用短测试预算: {elapsed:?}");
    }

    #[test]
    fn cancel_connection_authentication_error_is_returned_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            greeting(&mut stream);
            let _response = read_packet(&mut stream);
            write_packet(&mut stream, 2, &error_packet(1045, "synthetic access denied"));
        });
        let result = kill_query(cancel_opts(&opts, Duration::from_secs(1)), 42);
        server.join().unwrap();
        assert_eq!(result.unwrap_err(), "MySqlError { ERROR 1045 (HY000): synthetic access denied }");
    }

    #[test]
    fn cancel_connection_invalid_protocol_error_is_returned_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // 协议 v9 是已知无效输入；在发送任何认证/KILL 前就会被客户端拒绝。
            greeting_with_version(&mut stream, 9);
            // 等客户端先关连接再退出：服务端先关时，客户端偶尔先读到连接断开，报的就不是协议错误（12-24 iMac 30 次里见过 1 次）
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let _ = stream.read(&mut [0u8; 64]);
        });
        let result = kill_query(cancel_opts(&opts, Duration::from_secs(1)), 42);
        server.join().unwrap();
        let expected = mysql::Error::DriverError(mysql::DriverError::UnsupportedProtocol(9)).to_string();
        assert_eq!(result.unwrap_err(), expected);
    }

    #[test]
    fn cancel_kill_error_is_returned_unchanged() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            handshake(&mut stream);
            assert_eq!(read_packet(&mut stream), b"\x03KILL QUERY 42");
            write_packet(&mut stream, 1, &error_packet(1095, "synthetic kill denied"));
            assert_eq!(read_packet(&mut stream), b"\x01");
        });
        let result = kill_query(cancel_opts(&opts, Duration::from_secs(1)), 42);
        server.join().unwrap();
        assert_eq!(result.unwrap_err(), "MySqlError { ERROR 1095 (HY000): synthetic kill denied }");
    }

    #[test]
    fn cancel_kill_reply_wait_is_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            handshake(&mut stream);
            assert_eq!(read_packet(&mut stream), b"\x03KILL QUERY 42");
            let _ = done_rx.recv_timeout(Duration::from_millis(500));
        });
        let start = Instant::now();
        let result = kill_query(cancel_opts(&opts, Duration::from_millis(80)), 42);
        let elapsed = start.elapsed();
        let _ = done_tx.send(());
        server.join().unwrap();
        eprintln!("synthetic KILL reply timeout elapsed={elapsed:?}, result={result:?}");
        assert!(result.is_err(), "KILL 不回应必须上报失败");
        assert!(elapsed < Duration::from_millis(400), "KILL 回复等待没有应用短测试预算: {elapsed:?}");
    }

    #[test]
    fn checked_and_legacy_handles_only_kill_query_and_keep_original_connection_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let opts = synthetic_opts(&listener);
        let server = thread::spawn(move || {
            let (mut original, _) = listener.accept().unwrap();
            original.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            handshake(&mut original);
            for denied in [false, true, true] {
                let (mut auxiliary, _) = listener.accept().unwrap();
                auxiliary.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                handshake(&mut auxiliary);
                assert_eq!(read_packet(&mut auxiliary), b"\x03KILL QUERY 42");
                if denied {
                    write_packet(&mut auxiliary, 1, &error_packet(1095, "synthetic kill denied"));
                } else {
                    write_packet(&mut auxiliary, 1, &[0, 0, 0, 2, 0, 0, 0]);
                }
                assert_eq!(read_packet(&mut auxiliary), b"\x01");
            }
            assert_eq!(read_packet(&mut original), b"\x03DO 1");
            write_packet(&mut original, 1, &[0, 0, 0, 2, 0, 0, 0]);
            assert_eq!(read_packet(&mut original), b"\x01");
        });
        let mut driver = MysqlDriver { conn: Conn::new(opts.clone()).unwrap(), opts };
        let checked = driver.checked_cancel_handle();
        let success = checked();
        let denied = checked();
        driver.cancel_handle()(); // 旧接口按约定忽略错误，但仍执行相同的 KILL QUERY。
        let next = driver.execute("DO 1", &mut |_| true);
        drop(driver);
        server.join().unwrap();
        assert_eq!(success, Ok(()));
        assert_eq!(denied.unwrap_err(), "MySqlError { ERROR 1095 (HY000): synthetic kill denied }");
        assert!(!next.unwrap().cancelled);
    }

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

    /// 为什么测：EXTRA / COLUMN_COMMENT 转出来的片段会原样拼进 MODIFY COLUMN / CREATE TABLE。
    /// 漏了 auto_increment 或注释，改列类型后 id 不再自增、注释被清空；把 DEFAULT_GENERATED 这类标记当 SQL 拼进去，
    /// 用户在设计器里改任何一列都会报语法错；注释里的单引号 / 反斜杠没转义，语句会断掉或注释被改写。
    // 为什么单独测：默认值拼错，表设计器改列 / Schema 同步生成的 MODIFY、CREATE TABLE 在 MySQL 上直接报错（或把文本当列名）
    #[test]
    fn column_default_is_quoted_only_when_it_is_a_text_literal() {
        // MySQL：字面量不带引号返回
        assert_eq!(column_default_sql(Some("abc"), "", "varchar(20)").as_deref(), Some("'abc'"));
        assert_eq!(column_default_sql(Some("it's"), "", "varchar(20)").as_deref(), Some("'it''s'"));
        assert_eq!(column_default_sql(Some("0"), "", "int"), Some("0".into()));
        assert_eq!(column_default_sql(Some("1.50"), "", "decimal(10,2)"), Some("1.50".into()));
        // 数字列上的非数字文本（如枚举化的 int 不会出现，但防御）仍加引号
        assert_eq!(column_default_sql(Some("x"), "", "int").as_deref(), Some("'x'"));
        // 日期是文本字面量
        assert_eq!(column_default_sql(Some("2024-01-01"), "", "date").as_deref(), Some("'2024-01-01'"));
        // 时间类型的 CURRENT_TIMESTAMP 原样（MySQL 8 带 DEFAULT_GENERATED、5.7 不带）
        assert_eq!(column_default_sql(Some("CURRENT_TIMESTAMP"), "DEFAULT_GENERATED", "timestamp").as_deref(), Some("CURRENT_TIMESTAMP"));
        assert_eq!(column_default_sql(Some("CURRENT_TIMESTAMP(3)"), "", "datetime(3)").as_deref(), Some("CURRENT_TIMESTAMP(3)"));
        // 其它表达式默认值要加括号
        assert_eq!(column_default_sql(Some("uuid()"), "DEFAULT_GENERATED", "varchar(36)").as_deref(), Some("(uuid())"));
        // 无默认值
        assert_eq!(column_default_sql(None, "", "int"), None);
    }

    #[test]
    fn mariadb_defaults_are_already_literals() {
        assert_eq!(column_default_sql(Some("'abc'"), "", "varchar(20)").as_deref(), Some("'abc'"));
        assert_eq!(column_default_sql(Some("NULL"), "", "varchar(20)"), None);
        assert_eq!(column_default_sql(Some("current_timestamp()"), "", "timestamp").as_deref(), Some("current_timestamp()"));
        assert_eq!(column_default_sql(Some("b'1'"), "", "bit(1)").as_deref(), Some("b'1'"));
    }

    #[test]
    fn column_extra_keeps_writable_attributes_and_comment() {
        assert_eq!(column_extra("auto_increment", "主键").as_deref(), Some("AUTO_INCREMENT COMMENT '主键'"));
        assert_eq!(column_extra("DEFAULT_GENERATED on update CURRENT_TIMESTAMP", "").as_deref(), Some("ON UPDATE CURRENT_TIMESTAMP"));
        assert_eq!(column_extra("on update CURRENT_TIMESTAMP(3)", "").as_deref(), Some("ON UPDATE CURRENT_TIMESTAMP(3)"));
        // MariaDB 的写法
        assert_eq!(column_extra("on update current_timestamp()", "").as_deref(), Some("ON UPDATE current_timestamp()"));
        assert_eq!(column_extra("auto_increment INVISIBLE", "").as_deref(), Some("AUTO_INCREMENT INVISIBLE"));
    }

    #[test]
    fn column_extra_skips_non_sql_markers_generated_columns_and_empty_comment() {
        assert_eq!(column_extra("", ""), None);
        assert_eq!(column_extra("DEFAULT_GENERATED", ""), None);
        assert_eq!(column_extra("VIRTUAL GENERATED", ""), None);
        assert_eq!(column_extra("STORED GENERATED", "c").as_deref(), Some("COMMENT 'c'"));
    }

    #[test]
    fn column_extra_escapes_the_comment_as_a_mysql_literal() {
        assert_eq!(column_extra("", r"it's a\b").as_deref(), Some(r"COMMENT 'it''s a\\b'"));
    }
}
