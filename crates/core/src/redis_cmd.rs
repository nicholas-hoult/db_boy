//! Redis 命令层（纯逻辑，不依赖 redis crate）：命令行拆分、危险度分类、按类型生成读取命令、回复转表格。
//!
//! 为什么单独测：Redis 没有 SQL，访问模式（只读/读写/完全）全靠这里的分类兜底。
//! 把 `DEL` 误判成读，只读连接上就能删数据；把 `FLUSHALL` 误判成普通写，就不会二次确认。

use crate::value::{Column, Value};
use sqlkit::classify::Kind;

/// 按行拆命令；空行与 `#` 开头的行忽略。
pub fn split_lines(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect()
}

/// shell 风格拆词：支持 "双引号"（含 \" \\ \n 转义）与 '单引号'（原样）。
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        None => return Err(sqlkit::errcode::coded("双引号没有闭合", "err.redis_dq", &[])),
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some('n') => cur.push('\n'),
                            Some('t') => cur.push('\t'),
                            Some('r') => cur.push('\r'),
                            Some(o) => cur.push(o),
                            None => return Err(sqlkit::errcode::coded("转义不完整", "err.redis_escape", &[])),
                        },
                        Some(o) => cur.push(o),
                    }
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        None => return Err(sqlkit::errcode::coded("单引号没有闭合", "err.redis_sq", &[])),
                        Some('\'') => break,
                        Some(o) => cur.push(o),
                    }
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

const READ: &[&str] = &[
    "get", "mget", "strlen", "getrange", "exists", "type", "ttl", "pttl", "expiretime", "keys", "scan", "randomkey", "dbsize", "hget", "hmget", "hgetall", "hkeys", "hvals", "hlen", "hexists", "hscan", "hstrlen", "lrange", "llen", "lindex", "lpos", "smembers", "sismember", "smismember", "scard",
    "srandmember", "sscan", "sinter", "sunion", "sdiff", "zrange", "zrevrange", "zrangebyscore", "zrevrangebyscore", "zrangebylex", "zcard", "zscore", "zmscore", "zrank", "zrevrank", "zcount", "zlexcount", "zscan", "xrange", "xrevrange", "xlen", "xread", "xinfo", "info", "ping", "echo",
    "time", "lastsave", "memory", "object", "pfcount", "bitcount", "bitpos", "getbit", "dump", "geopos", "geodist", "geohash", "georadius_ro", "geosearch", "select", "client", "config", "command", "slowlog", "latency", "role", "publish_noop",
];

const DESTRUCTIVE: &[&str] = &["flushall", "flushdb", "del", "unlink", "shutdown", "debug", "failover", "replicaof", "slaveof", "cluster", "script", "eval", "evalsha", "function", "acl", "module", "migrate", "restore", "rename", "renamenx"];

/// 命令危险度。未知命令一律按「写」，宁可多拦不可漏拦。
pub fn redis_kind(line: &str) -> Kind {
    let Ok(words) = split_command(line) else { return Kind::Write };
    let Some(first) = words.first() else { return Kind::Other };
    let name = first.to_ascii_lowercase();
    let sub = words.get(1).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    // 有些命令按子命令区分：CONFIG GET 是读，CONFIG SET/REWRITE/RESETSTAT 是危险写；CLIENT LIST 是读，CLIENT KILL 写
    match name.as_str() {
        "config" => return if sub == "get" { Kind::Read } else { Kind::Destructive },
        "client" => return if matches!(sub.as_str(), "list" | "info" | "getname" | "id") { Kind::Read } else { Kind::Write },
        "memory" | "object" | "xinfo" | "slowlog" | "latency" | "command" => return if matches!(sub.as_str(), "reset" | "flush") { Kind::Write } else { Kind::Read },
        "script" | "function" => return Kind::Destructive,
        _ => {}
    }
    if DESTRUCTIVE.contains(&name.as_str()) {
        Kind::Destructive
    } else if READ.contains(&name.as_str()) {
        Kind::Read
    } else {
        Kind::Write
    }
}

/// 按键的类型（TYPE 命令的返回）生成"查看内容"的命令。
pub fn read_command(key_type: &str, key: &str) -> String {
    let k = if key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.' | '/')) && !key.is_empty() { key.to_string() } else { format!("\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\"")) };
    match key_type {
        "string" => format!("GET {k}"),
        "hash" => format!("HGETALL {k}"),
        "list" => format!("LRANGE {k} 0 499"),
        "set" => format!("SMEMBERS {k}"),
        "zset" => format!("ZRANGE {k} 0 499 WITHSCORES"),
        "stream" => format!("XRANGE {k} - + COUNT 200"),
        _ => format!("TYPE {k}"),
    }
}

/// 与具体 redis crate 解耦的回复类型
#[derive(Debug, Clone, PartialEq)]
pub enum Resp {
    Nil,
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Bytes(Vec<u8>),
    Array(Vec<Resp>),
    Map(Vec<(Resp, Resp)>),
}

fn scalar(r: &Resp) -> Value {
    match r {
        Resp::Nil => Value::Null,
        Resp::Int(i) => Value::Int(*i),
        Resp::Float(f) => Value::Float(*f),
        Resp::Bool(b) => Value::Bool(*b),
        Resp::Text(s) => Value::Text(s.as_str().into()),
        Resp::Bytes(b) => match std::str::from_utf8(b) {
            Ok(s) => Value::Text(s.into()),
            Err(_) => Value::Bytes(b.clone().into()),
        },
        Resp::Array(a) => Value::Json(format!("[{}]", a.iter().map(|x| scalar(x).display()).collect::<Vec<_>>().join(", ")).into()),
        Resp::Map(m) => Value::Json(format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", scalar(k).display(), scalar(v).display())).collect::<Vec<_>>().join(", ")).into()),
    }
}

fn col(n: &str) -> Column {
    Column { name: n.into(), type_name: String::new() }
}

/// 回复 → (列, 行)。`name` 是小写命令名，`args` 是其后的参数（用来识别 WITHSCORES）。
pub fn to_table(name: &str, args: &[String], r: &Resp) -> (Vec<Column>, Vec<Vec<Value>>) {
    let pairs = matches!(name, "hgetall" | "config") || args.iter().any(|a| a.eq_ignore_ascii_case("withscores"));
    match r {
        Resp::Array(items) if pairs && items.len() % 2 == 0 => {
            let headers = if name == "hgetall" || name == "config" { ["field", "value"] } else { ["member", "score"] };
            (vec![col(headers[0]), col(headers[1])], items.chunks(2).map(|p| vec![scalar(&p[0]), scalar(&p[1])]).collect())
        }
        Resp::Array(items) => (vec![col("#"), col("value")], items.iter().enumerate().map(|(i, v)| vec![Value::Int(i as i64), scalar(v)]).collect()),
        Resp::Map(m) => (vec![col("field"), col("value")], m.iter().map(|(k, v)| vec![scalar(k), scalar(v)]).collect()),
        other => (vec![col("value")], vec![vec![scalar(other)]]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_arguments() {
        assert_eq!(split_command(r#"SET greeting "hello world" EX 10"#).unwrap(), ["SET", "greeting", "hello world", "EX", "10"]);
        assert_eq!(split_command("SET k 'it''s'").unwrap(), ["SET", "k", "its"]); // 单引号相邻拼接
        assert_eq!(split_command(r#"SET k "a\"b\n""#).unwrap(), ["SET", "k", "a\"b\n"]);
        assert_eq!(split_command("  GET   k  ").unwrap(), ["GET", "k"]);
        assert_eq!(split_command(r#"SET k """#).unwrap(), ["SET", "k", ""]); // 空串参数要保留
    }

    #[test]
    fn unterminated_quotes_are_errors() {
        assert!(split_command(r#"SET k "oops"#).is_err());
        assert!(split_command("SET k 'oops").is_err());
    }

    #[test]
    fn lines_skip_blank_and_comments() {
        assert_eq!(split_lines("GET a\n\n# note\n  SET b 1  \n"), ["GET a", "SET b 1"]);
    }

    #[test]
    fn classification_is_fail_safe() {
        assert_eq!(redis_kind("get k"), Kind::Read);
        assert_eq!(redis_kind("HGETALL h"), Kind::Read);
        assert_eq!(redis_kind("SET k v"), Kind::Write);
        assert_eq!(redis_kind("lpush l a"), Kind::Write);
        assert_eq!(redis_kind("DEL k"), Kind::Destructive);
        assert_eq!(redis_kind("FLUSHALL"), Kind::Destructive);
        assert_eq!(redis_kind("flushdb async"), Kind::Destructive);
        assert_eq!(redis_kind("SOMETHINGNEW x"), Kind::Write, "未知命令要按写处理");
        assert_eq!(redis_kind(""), Kind::Other);
        assert_eq!(redis_kind(r#"SET "unterminated"#), Kind::Write);
    }

    #[test]
    fn subcommands_change_the_verdict() {
        assert_eq!(redis_kind("CONFIG GET maxmemory"), Kind::Read);
        assert_eq!(redis_kind("CONFIG SET maxmemory 1"), Kind::Destructive);
        assert_eq!(redis_kind("CLIENT LIST"), Kind::Read);
        assert_eq!(redis_kind("CLIENT KILL 1.2.3.4:5"), Kind::Write);
        assert_eq!(redis_kind("EVAL \"return 1\" 0"), Kind::Destructive, "脚本能做任何事");
    }

    #[test]
    fn access_modes_gate_redis_correctly() {
        use crate::config::AccessMode::*;
        assert!(ReadOnly.allows(redis_kind("GET k")));
        assert!(!ReadOnly.allows(redis_kind("SET k v")));
        assert!(!ReadOnly.allows(redis_kind("DEL k")));
        assert!(ReadWrite.allows(redis_kind("SET k v")));
        assert!(!ReadWrite.allows(redis_kind("FLUSHALL")));
        assert!(Full.allows(redis_kind("FLUSHALL")));
    }

    #[test]
    fn read_commands_per_type_and_key_quoting() {
        assert_eq!(read_command("string", "user:1"), "GET user:1");
        assert_eq!(read_command("hash", "h"), "HGETALL h");
        assert_eq!(read_command("zset", "z"), "ZRANGE z 0 499 WITHSCORES");
        assert_eq!(read_command("string", "has space"), "GET \"has space\"");
        assert_eq!(read_command("string", "q\"uote"), "GET \"q\\\"uote\"");
        assert_eq!(read_command("weird", "k"), "TYPE k");
        // 生成的命令必须能被拆回原来的 key
        assert_eq!(split_command(&read_command("string", "has space")).unwrap(), ["GET", "has space"]);
        assert_eq!(split_command(&read_command("string", "q\"uote")).unwrap(), ["GET", "q\"uote"]);
    }

    #[test]
    fn replies_become_tables() {
        let (c, r) = to_table("get", &[], &Resp::Text("v".into()));
        assert_eq!((c.len(), r), (1, vec![vec![Value::Text("v".into())]]));
        let (c, r) = to_table("get", &[], &Resp::Nil);
        assert_eq!((c[0].name.as_str(), r[0][0].clone()), ("value", Value::Null));
        let (c, r) = to_table("lrange", &[], &Resp::Array(vec![Resp::Text("a".into()), Resp::Text("b".into())]));
        assert_eq!(c.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["#", "value"]);
        assert_eq!(r[1], vec![Value::Int(1), Value::Text("b".into())]);
    }

    #[test]
    fn hgetall_and_withscores_are_paired() {
        let flat = Resp::Array(vec![Resp::Text("f1".into()), Resp::Text("v1".into()), Resp::Text("f2".into()), Resp::Text("v2".into())]);
        let (c, r) = to_table("hgetall", &[], &flat);
        assert_eq!(c.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["field", "value"]);
        assert_eq!(r.len(), 2);
        let (c, _) = to_table("zrange", &["z".into(), "0".into(), "-1".into(), "WITHSCORES".into()], &flat);
        assert_eq!(c[0].name, "member");
        // 奇数个元素不可能是配对，退回按序号展示，不丢数据
        let odd = Resp::Array(vec![Resp::Text("a".into())]);
        assert_eq!(to_table("hgetall", &[], &odd).1.len(), 1);
    }

    #[test]
    fn binary_values_stay_binary() {
        let (_, r) = to_table("get", &[], &Resp::Bytes(vec![0xff, 0xfe]));
        assert!(matches!(r[0][0], Value::Bytes(_)));
    }
}
