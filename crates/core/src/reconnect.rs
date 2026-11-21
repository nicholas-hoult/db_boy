//! 判断一条错误是不是「连接断了」。是 → 工作线程重连并把刚才的命令重试一次；否则原样报错。
//!
//! 为什么单独测：判断过宽会把 SQL 语法错误当成断线，反复重连并重复执行写语句；
//! 判断过窄则用户睡了一觉回来每条查询都报 "server has gone away"，必须手动断开重连。

/// 只认「连接层」的错误特征（不含 SQL 语义错误）。
pub fn is_connection_lost(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    [
        "server has gone away",
        "lost connection",
        "connection closed",
        "connection reset",
        "connection refused",
        "broken pipe",
        "connection is closed",
        "connection timed out",
        "terminating connection",
        "the database system is shutting down",
        "can't connect to mysql server",
        "error communicating with the server",
        "unexpected eof",
        "early eof",
        // mysql crate：连接被服务器杀掉 / 对端关闭时的真实报错（联调抓到的，原来认不出来）
        "server disconnected",
        "failed to fill whole buffer",
        "end of file",
        "not connected",
        "closed connection",
        "os error 54",
        "os error 32",
    ]
    .iter()
    .any(|p| e.contains(p))
}

/// 重试一次是否安全：只重试读，写语句重复执行可能造成重复数据
pub fn safe_to_retry(kind: sqlkit::classify::Kind) -> bool {
    matches!(kind, sqlkit::classify::Kind::Read | sqlkit::classify::Kind::Other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlkit::classify::Kind;

    #[test]
    fn recognizes_real_world_disconnect_messages() {
        for m in [
            "MySQL server has gone away",
            "Lost connection to MySQL server during query",
            "error communicating with the server: Broken pipe (os error 32)",
            "connection closed",
            "terminating connection due to administrator command",
            "unexpected EOF while reading",
            "Connection reset by peer (os error 54)",
            // 真实 MySQL 8.4：KILL 掉连接之后的报错
            "IoError { server disconnected }",
            "IoError { failed to fill whole buffer }",
        ] {
            assert!(is_connection_lost(m), "{m}");
        }
    }

    #[test]
    fn sql_errors_are_not_disconnects() {
        for m in [
            "syntax error at or near \"selec\"",
            "no such table: users",
            "duplicate key value violates unique constraint",
            "relation \"x\" does not exist",
            "permission denied for table orders",
            "column \"a\" must appear in the GROUP BY clause",
        ] {
            assert!(!is_connection_lost(m), "{m}");
        }
    }

    #[test]
    fn only_reads_are_retried_automatically() {
        assert!(safe_to_retry(Kind::Read));
        assert!(!safe_to_retry(Kind::Write));
        assert!(!safe_to_retry(Kind::Destructive));
        assert!(!safe_to_retry(Kind::Ddl));
    }
}
