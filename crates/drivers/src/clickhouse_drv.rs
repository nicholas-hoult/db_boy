//! ClickHouse 驱动：走 HTTP 接口，响应用 `JSONCompactEachRowWithNamesAndTypes`（逐行一个 JSON 数组），天然可流式。
//! 取消：另发 `KILL QUERY WHERE query_id = …`。

use core_db::{CancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath, Value};
use serde_json::Value as J;
use sqlkit::Dialect;
use sqlkit::errcode::coded;
use std::io::BufRead;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BATCH: usize = 2000;

pub struct ClickHouseDriver {
    agent: ureq::Agent,
    base: String,
    user: String,
    password: String,
    db: String,
    seq: u64,
    tag: String,
    current: Arc<Mutex<String>>,
}

fn pct(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// JSON 值 → Value；`ty` 是 ClickHouse 类型名。64 位整数在 JSON 里是带引号的字符串，能放进 i64 就还原成整数。
pub fn json_to_value(v: &J, ty: &str) -> Value {
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => n.as_i64().map(Value::Int).unwrap_or_else(|| n.as_f64().map(Value::Float).unwrap_or_else(|| Value::Text(n.to_string().into()))),
        J::String(s) if ty.contains("Int") && !ty.contains("Array") => s.parse::<i64>().map(Value::Int).unwrap_or_else(|_| Value::Text(s.as_str().into())),
        J::String(s) => Value::Text(s.as_str().into()),
        other => Value::Json(other.to_string().into()),
    }
}

/// 读取 `JSONCompactEachRowWithNamesAndTypes` 流：第一行列名，第二行类型，其余每行一条记录。
/// 返回读到的行数；空响应（INSERT / DDL）返回 0 且不发列事件。
pub fn read_rows(reader: impl BufRead, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<(u64, bool), String> {
    let mut lines = reader.lines();
    let Some(names) = lines.next() else { return Ok((0, false)) };
    let names: Vec<String> = serde_json::from_str(&names.map_err(|e| e.to_string())?).map_err(|e| coded(format!("列名解析失败：{e}"), "err.ch_names", &[&e.to_string()]))?;
    let types: Vec<String> = serde_json::from_str(&lines.next().ok_or_else(|| coded("响应缺少类型行", "err.ch_no_types", &[]))?.map_err(|e| e.to_string())?).map_err(|e| coded(format!("类型解析失败：{e}"), "err.ch_types", &[&e.to_string()]))?;
    let cols = names.iter().zip(types.iter()).map(|(n, t)| Column { name: n.clone(), type_name: t.clone() }).collect();
    if !sink(ExecEvent::Columns(cols)) {
        return Ok((0, true));
    }
    let (mut batch, mut total) = (Vec::with_capacity(BATCH), 0u64);
    for line in lines {
        let line = line.map_err(|e| e.to_string())?;
        if line.is_empty() {
            continue;
        }
        let row: Vec<J> = serde_json::from_str(&line).map_err(|e| coded(format!("行解析失败：{e}"), "err.ch_row", &[&e.to_string()]))?;
        batch.push(row.iter().enumerate().map(|(i, v)| json_to_value(v, types.get(i).map(String::as_str).unwrap_or(""))).collect());
        total += 1;
        if batch.len() >= BATCH && !sink(ExecEvent::Rows(std::mem::take(&mut batch))) {
            return Ok((total, true));
        }
    }
    if !batch.is_empty() {
        sink(ExecEvent::Rows(batch));
    }
    Ok((total, false))
}

impl ClickHouseDriver {
    pub fn connect(c: &ConnectionConfig) -> Result<Self, String> {
        let port = c.port.unwrap_or(8123);
        let scheme = if matches!(port, 8443 | 443) { "https" } else { "http" };
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(10))).http_status_as_error(false).build().into();
        let mut d = Self {
            agent,
            base: format!("{scheme}://{}:{port}", c.host),
            user: if c.user.is_empty() { "default".into() } else { c.user.clone() },
            password: c.password.clone(),
            db: if c.database.is_empty() { "default".into() } else { c.database.clone() },
            seq: 0,
            tag: format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)),
            current: Arc::new(Mutex::new(String::new())),
        };
        d.ping()?;
        Ok(d)
    }

    fn query_all(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let mut rows = vec![];
        self.execute(sql, &mut |e| {
            if let ExecEvent::Rows(r) = e {
                rows.extend(r);
            }
            true
        })?;
        Ok(rows)
    }
}

impl Driver for ClickHouseDriver {
    fn dialect(&self) -> Dialect {
        Dialect::ClickHouse
    }

    fn ping(&mut self) -> Result<(), String> {
        self.execute("SELECT 1", &mut |_| true).map(|_| ())
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('\'', "\\'");
        match path.len() {
            0 => Ok(self.query_all("SHOW DATABASES")?.into_iter().map(|r| SchemaNode::new(SchemaKind::Database, r[0].to_plain())).collect()),
            1 => Ok(self
                .query_all(&format!("SELECT name, engine FROM system.tables WHERE database = '{}' ORDER BY name", esc(&path[0])))?
                .into_iter()
                .map(|r| SchemaNode::new(if r[1].to_plain().contains("View") { SchemaKind::View } else { SchemaKind::Table }, r[0].to_plain()))
                .collect()),
            _ => Ok(self
                .query_all(&format!("SELECT name, type, is_in_primary_key FROM system.columns WHERE database = '{}' AND table = '{}' ORDER BY position", esc(&path[0]), esc(&path[1])))?
                .into_iter()
                .map(|r| {
                    let mut n = SchemaNode::new(SchemaKind::Column, r[0].to_plain());
                    n.detail = r[1].to_plain();
                    n.primary_key = matches!(r[2], Value::Int(1) | Value::Bool(true)) || r[2].to_plain() == "1";
                    n
                })
                .collect()),
        }
    }

    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
        self.seq += 1;
        let qid = format!("dbboy-{}-{}", self.tag, self.seq);
        *self.current.lock().unwrap() = qid.clone();
        let url = format!("{}/?database={}&query_id={qid}&default_format=JSONCompactEachRowWithNamesAndTypes&output_format_json_quote_64bit_integers=1", self.base, pct(&self.db));
        let mut resp = self.agent.post(&url).header("X-ClickHouse-User", &self.user).header("X-ClickHouse-Key", &self.password).send(sql).map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(body.trim().to_string());
        }
        let written: Option<u64> = resp.headers().get("x-clickhouse-summary").and_then(|v| v.to_str().ok()).and_then(|s| serde_json::from_str::<J>(s).ok()).and_then(|j| j.get("written_rows").and_then(|w| w.as_str().and_then(|s| s.parse().ok()).or_else(|| w.as_u64())));
        let (rows, cancelled) = read_rows(std::io::BufReader::new(resp.body_mut().as_reader()), sink)?;
        let mut sum = ExecSummary { rows_returned: rows, cancelled, ..Default::default() };
        if rows == 0 {
            sum.rows_affected = written;
        }
        Ok(sum)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let (agent, base, user, pw, cur) = (self.agent.clone(), self.base.clone(), self.user.clone(), self.password.clone(), self.current.clone());
        Arc::new(move || {
            let qid = cur.lock().unwrap().clone();
            if qid.is_empty() {
                return;
            }
            let _ = agent.post(&format!("{base}/")).header("X-ClickHouse-User", &user).header("X-ClickHouse-Key", &pw).send(format!("KILL QUERY WHERE query_id = '{qid}' ASYNC"));
        })
    }
}

#[cfg(test)]
mod tests {
    // 为什么单独测：这些报错直接显示给用户，英文 / 日文界面不该弹中文；按片段取键名精确比较
    #[test]
    fn malformed_responses_report_translatable_errors() {
        let key = |input: &str| {
            let e = read_rows(std::io::Cursor::new(input.as_bytes().to_vec()), &mut |_| true).unwrap_err();
            let keys = std::cell::RefCell::new(Vec::new());
            sqlkit::errcode::replace(&e, |_, k, _| {
                keys.borrow_mut().push(k.to_string());
                String::new()
            });
            keys.into_inner()
        };
        assert_eq!(key("not json\n"), vec!["err.ch_names"]);
        assert_eq!(key("[\"a\"]\n"), vec!["err.ch_no_types"]);
        assert_eq!(key("[\"a\"]\nnot json\n"), vec!["err.ch_types"]);
        assert_eq!(key("[\"a\"]\n[\"Int32\"]\n{oops\n"), vec!["err.ch_row"]);
    }

    use super::*;
    use std::io::{Cursor, Read, Write};
    use std::net::TcpListener;

    fn collect(body: &str) -> (Vec<Column>, Vec<Vec<Value>>, u64) {
        let (mut cols, mut rows) = (vec![], vec![]);
        let (n, _) = read_rows(Cursor::new(body.as_bytes().to_vec()), &mut |e| {
            match e {
                ExecEvent::Columns(c) => cols = c,
                ExecEvent::Rows(r) => rows.extend(r),
            }
            true
        })
        .unwrap();
        (cols, rows, n)
    }

    /// 为什么测：ClickHouse 的 UInt64 在 JSON 里是字符串；还原错了数字列会变成文本、右对齐和排序全错。
    #[test]
    fn parses_names_types_and_rows_with_type_aware_values() {
        let body = "[\"id\",\"name\",\"score\",\"tags\",\"big\"]\n[\"UInt64\",\"String\",\"Float64\",\"Array(String)\",\"UInt64\"]\n[\"42\",\"Ada\",1.5,[\"a\",\"b\"],\"18446744073709551615\"]\n[\"7\",null,2,[],\"1\"]\n";
        let (cols, rows, n) = collect(body);
        assert_eq!(n, 2);
        assert_eq!(cols[0], Column { name: "id".into(), type_name: "UInt64".into() });
        assert_eq!(rows[0][0], Value::Int(42));
        assert_eq!(rows[0][1], Value::Text("Ada".into()));
        assert_eq!(rows[0][2], Value::Float(1.5));
        assert!(matches!(&rows[0][3], Value::Json(j) if &**j == "[\"a\",\"b\"]"));
        assert_eq!(rows[0][4], Value::Text("18446744073709551615".into()), "超出 i64 的保持文本，不能溢出");
        assert_eq!(rows[1][1], Value::Null);
        assert_eq!(rows[1][2], Value::Int(2));
    }

    #[test]
    fn empty_body_is_a_statement_without_result_set() {
        let (cols, rows, n) = collect("");
        assert!(cols.is_empty() && rows.is_empty() && n == 0);
    }

    #[test]
    fn large_results_are_batched_and_sink_false_stops() {
        let mut body = String::from("[\"x\"]\n[\"UInt32\"]\n");
        for i in 0..4500 {
            body.push_str(&format!("[\"{i}\"]\n"));
        }
        let mut batches = vec![];
        let (n, cancelled) = read_rows(Cursor::new(body.clone().into_bytes()), &mut |e| {
            if let ExecEvent::Rows(r) = e {
                batches.push(r.len());
            }
            true
        })
        .unwrap();
        assert_eq!((n, batches), (4500, vec![2000, 2000, 500]));
        assert!(!cancelled);
        let (_, stopped) = read_rows(Cursor::new(body.into_bytes()), &mut |e| !matches!(e, ExecEvent::Rows(_))).unwrap();
        assert!(stopped);
    }

    #[test]
    fn malformed_lines_are_errors_not_panics() {
        assert!(read_rows(Cursor::new(b"not json\n".to_vec()), &mut |_| true).is_err());
        assert!(read_rows(Cursor::new(b"[\"a\"]\n[\"Int8\"]\n{oops\n".to_vec()), &mut |_| true).is_err());
    }

    /// 起一个本地假 HTTP 服务器，走完整驱动路径：认证头、库名、query_id、SQL 正文、摘要头、流式解析。
    fn serve_once(status: &str, headers: &str, body: &str) -> (u16, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let resp = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let mut got = String::new();
            loop {
                let n = s.read(&mut buf).unwrap();
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
                if let Some(p) = got.find("\r\n\r\n") {
                    let len: usize = got[..p].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                    if got.len() >= p + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            s.write_all(resp.as_bytes()).unwrap();
            got
        });
        (port, h)
    }

    fn cfg(port: u16) -> ConnectionConfig {
        let mut c = ConnectionConfig::new("t", "t", core_db::Engine::ClickHouse);
        c.host = "127.0.0.1".into();
        c.port = Some(port);
        c.user = "bob".into();
        c.password = "pw".into();
        c.database = "my db".into();
        c
    }

    fn driver_for(port: u16) -> ClickHouseDriver {
        let c = cfg(port);
        ClickHouseDriver {
            agent: ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(5))).http_status_as_error(false).build().into(),
            base: format!("http://127.0.0.1:{port}"),
            user: c.user,
            password: c.password,
            db: c.database,
            seq: 0,
            tag: "t".into(),
            current: Arc::new(Mutex::new(String::new())),
        }
    }

    #[test]
    fn full_round_trip_against_a_fake_server() {
        let (port, srv) = serve_once("200 OK", "", "[\"n\"]\n[\"UInt8\"]\n[1]\n[2]\n");
        let mut d = driver_for(port);
        let mut rows = 0;
        let sum = d.execute("select n from t", &mut |e| {
            if let ExecEvent::Rows(r) = e {
                rows += r.len();
            }
            true
        })
        .unwrap();
        assert_eq!((rows, sum.rows_returned), (2, 2));
        let req = srv.join().unwrap();
        let lower = req.to_ascii_lowercase();
        assert!(req.starts_with("POST /?database=my%20db&query_id=dbboy-t-1&"), "{req}");
        assert!(lower.contains("x-clickhouse-user: bob") && lower.contains("x-clickhouse-key: pw"), "{req}");
        assert!(req.ends_with("select n from t"), "SQL 要原样放在请求体里：{req}");
    }

    #[test]
    fn server_errors_surface_the_message() {
        let (port, _srv) = serve_once("404 Not Found", "", "Code: 60. DB::Exception: Table default.nope doesn't exist.\n");
        let mut d = driver_for(port);
        let e = d.execute("select * from nope", &mut |_| true).unwrap_err();
        assert!(e.contains("Table default.nope doesn't exist"), "{e}");
    }

    #[test]
    fn dml_reports_written_rows_from_the_summary_header() {
        let (port, _srv) = serve_once("200 OK", "X-ClickHouse-Summary: {\"read_rows\":\"0\",\"written_rows\":\"3\"}\r\n", "");
        let mut d = driver_for(port);
        let s = d.execute("insert into t values (1),(2),(3)", &mut |_| true).unwrap();
        assert_eq!(s.rows_affected, Some(3));
    }
}
