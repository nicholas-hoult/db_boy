//! Redis 驱动：每条语句是一行命令；回复由 `core_db::redis_cmd::to_table` 转成表格。
//! 树：库(db0..)→键（SCAN，最多 2000 个，附 TYPE），点键按类型生成读取命令。

use core_db::redis_cmd::{Resp, split_command, to_table};
use core_db::{CancelHandle, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath};
use redis::{Connection, Value as R};
use sqlkit::Dialect;
use std::sync::Arc;
use std::time::Duration;

const MAX_KEYS: usize = 2000;

pub struct RedisDriver {
    conn: Connection,
}

pub fn url_of(c: &ConnectionConfig) -> String {
    let enc = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    let auth = match (c.user.is_empty(), c.password.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!(":{}@", enc(&c.password)),
        (false, true) => format!("{}@", enc(&c.user)),
        (false, false) => format!("{}:{}@", enc(&c.user), enc(&c.password)),
    };
    let db = c.database.trim().parse::<u32>().unwrap_or(0);
    format!("redis://{auth}{}:{}/{db}", c.host, c.port.unwrap_or(6379))
}

impl RedisDriver {
    pub fn connect(c: &ConnectionConfig) -> Result<Self, String> {
        let client = redis::Client::open(url_of(c)).map_err(|e| e.to_string())?;
        let conn = client.get_connection_with_timeout(Duration::from_secs(10)).map_err(|e| e.to_string())?;
        Ok(Self { conn })
    }
}

fn to_resp(v: R) -> Resp {
    match v {
        R::Nil => Resp::Nil,
        R::Int(i) => Resp::Int(i),
        R::BulkString(b) => Resp::Bytes(b),
        R::Array(a) | R::Set(a) => Resp::Array(a.into_iter().map(to_resp).collect()),
        R::SimpleString(s) => Resp::Text(s),
        R::Okay => Resp::Text("OK".into()),
        R::Map(m) => Resp::Map(m.into_iter().map(|(k, v)| (to_resp(k), to_resp(v))).collect()),
        R::Double(f) => Resp::Float(f),
        R::Boolean(b) => Resp::Bool(b),
        R::VerbatimString { text, .. } => Resp::Text(text),
        other => Resp::Text(format!("{other:?}")),
    }
}

impl Driver for RedisDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn ping(&mut self) -> Result<(), String> {
        redis::cmd("PING").query::<String>(&mut self.conn).map(|_| ()).map_err(|e| e.to_string())
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        match path.len() {
            0 => {
                // CONFIG 可能被禁用（托管 Redis 常见），失败就按默认 16 个库
                let n = redis::cmd("CONFIG").arg("GET").arg("databases").query::<Vec<String>>(&mut self.conn).ok().and_then(|v| v.get(1).and_then(|s| s.parse::<usize>().ok())).unwrap_or(16);
                Ok((0..n).map(|i| SchemaNode::new(SchemaKind::Database, format!("db{i}"))).collect())
            }
            _ => {
                let db: u32 = path[0].trim_start_matches("db").parse().map_err(|_| sqlkit::errcode::coded("库名不合法", "err.redis_db", &[]))?;
                redis::cmd("SELECT").arg(db).query::<()>(&mut self.conn).map_err(|e| e.to_string())?;
                let (mut cursor, mut keys) = (0u64, Vec::<String>::new());
                loop {
                    let (next, batch): (u64, Vec<String>) = redis::cmd("SCAN").arg(cursor).arg("COUNT").arg(500).query(&mut self.conn).map_err(|e| e.to_string())?;
                    keys.extend(batch);
                    cursor = next;
                    if cursor == 0 || keys.len() >= MAX_KEYS {
                        break;
                    }
                }
                keys.truncate(MAX_KEYS);
                keys.sort();
                let mut pipe = redis::pipe();
                for k in &keys {
                    pipe.cmd("TYPE").arg(k);
                }
                let types: Vec<String> = if keys.is_empty() { vec![] } else { pipe.query(&mut self.conn).map_err(|e| e.to_string())? };
                Ok(keys
                    .into_iter()
                    .zip(types)
                    .map(|(k, t)| {
                        let mut n = SchemaNode::new(SchemaKind::Table, k);
                        n.expandable = false;
                        n.detail = t;
                        n
                    })
                    .collect())
            }
        }
    }

    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
        let words = split_command(sql)?;
        let Some(name) = words.first() else { return Ok(ExecSummary::default()) };
        let mut cmd = redis::cmd(name);
        for a in &words[1..] {
            cmd.arg(a.as_str());
        }
        let reply = cmd.query::<R>(&mut self.conn).map_err(|e| e.to_string())?;
        let (cols, rows) = to_table(&name.to_ascii_lowercase(), &words[1..], &to_resp(reply));
        let n = rows.len() as u64;
        let mut sum = ExecSummary { rows_returned: n, ..Default::default() };
        if !sink(ExecEvent::Columns(cols)) || !sink(ExecEvent::Rows(rows)) {
            sum.cancelled = true;
        }
        Ok(sum)
    }

    fn cancel_handle(&self) -> CancelHandle {
        // Redis 命令是原子的、通常极快；没有带外取消手段
        Arc::new(|| {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_db::Engine;

    /// 为什么测：URL 拼错会表现为密码里的 @ : / 把主机切歪，连不上或连到错误的库。
    #[test]
    fn url_encodes_credentials_and_db_index() {
        let mut c = ConnectionConfig::new("r", "r", Engine::Redis);
        c.host = "cache.local".into();
        c.password = "p@ss:w/rd".into();
        c.database = "3".into();
        assert_eq!(url_of(&c), "redis://:p%40ss%3Aw%2Frd@cache.local:6379/3");
        c.user = "app".into();
        assert!(url_of(&c).starts_with("redis://app:p%40ss"));
        c.password.clear();
        c.user.clear();
        c.database = "oops".into();
        assert_eq!(url_of(&c), "redis://cache.local:6379/0");
    }

    #[test]
    fn replies_convert_to_resp() {
        assert_eq!(to_resp(R::Okay), Resp::Text("OK".into()));
        assert_eq!(to_resp(R::Nil), Resp::Nil);
        assert_eq!(to_resp(R::Array(vec![R::Int(1), R::BulkString(b"x".to_vec())])), Resp::Array(vec![Resp::Int(1), Resp::Bytes(b"x".to_vec())]));
    }

    /// 需要真实服务器：`DBBOY_TEST_REDIS_URL=redis://127.0.0.1/ cargo test -p drivers -- --ignored`
    #[test]
    #[ignore]
    fn live_roundtrip() {
        let url = std::env::var("DBBOY_TEST_REDIS_URL").expect("缺少 DBBOY_TEST_REDIS_URL");
        let c = ConnectionConfig::from_url("t", &url).unwrap();
        let mut d = RedisDriver::connect(&c).unwrap();
        d.ping().unwrap();
        d.execute("SET db_boy_test hello", &mut |_| true).unwrap();
        let mut got = vec![];
        d.execute("GET db_boy_test", &mut |e| {
            if let ExecEvent::Rows(r) = e {
                got = r;
            }
            true
        })
        .unwrap();
        assert_eq!(got[0][0].to_plain(), "hello");
        d.execute("DEL db_boy_test", &mut |_| true).unwrap();
    }
}
