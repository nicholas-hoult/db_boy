pub mod ai;
pub mod clickhouse_drv;
pub mod duckdb_drv;
pub mod dump;
pub mod mysql_drv;
pub mod postgres_drv;
pub mod redis_drv;
pub mod sqlite;

use core_db::{ConnectionConfig, Driver, Engine};

/// 把错误的来源链拼成一句话：`外层: 内层: 更内层`。很多库（如 tokio-postgres）的 Display 只写最外层，
/// 真正的原因（域名解析失败 / 连接被拒绝 / 超时）在 `source()` 里；不拼的话用户只看到「error connecting to server」。
/// 内层文字已经被外层包含时不重复拼。
pub(crate) fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let t = c.to_string();
        if !t.is_empty() && !out.contains(&t) {
            out.push_str(": ");
            out.push_str(&t);
        }
        cur = c.source();
    }
    out
}

#[cfg(test)]
mod chain_tests {
    use super::error_chain;
    use std::fmt;

    #[derive(Debug)]
    struct E(&'static str, Option<Box<E>>);
    impl fmt::Display for E {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for E {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|e| e as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn appends_the_causes_in_order() {
        let e = E("error connecting to server", Some(Box::new(E("failed to lookup address", Some(Box::new(E("nodename nor servname provided", None)))))));
        assert_eq!(error_chain(&e), "error connecting to server: failed to lookup address: nodename nor servname provided");
    }

    #[test]
    fn does_not_repeat_text_the_outer_error_already_contains() {
        let e = E("db error: ERROR: relation \"t\" does not exist", Some(Box::new(E("ERROR: relation \"t\" does not exist", None))));
        assert_eq!(error_chain(&e), "db error: ERROR: relation \"t\" does not exist");
    }

    #[test]
    fn a_plain_error_is_unchanged_and_empty_causes_are_skipped() {
        assert_eq!(error_chain(&E("boom", None)), "boom");
        assert_eq!(error_chain(&E("boom", Some(Box::new(E("", None))))), "boom");
    }
}

/// 按引擎打开驱动（阻塞，需在后台线程调用）。
pub fn open(c: &ConnectionConfig) -> Result<Box<dyn Driver>, String> {
    Ok(match c.engine {
        Engine::Sqlite => Box::new(sqlite::SqliteDriver::open(&c.database)?),
        Engine::Postgres => Box::new(postgres_drv::PostgresDriver::connect(c)?),
        Engine::Mysql => Box::new(mysql_drv::MysqlDriver::connect(c)?),
        Engine::ClickHouse => Box::new(clickhouse_drv::ClickHouseDriver::connect(c)?),
        Engine::Redis => Box::new(redis_drv::RedisDriver::connect(c)?),
        Engine::DuckDb => Box::new(duckdb_drv::DuckDbDriver::open(&c.database)?),
    })
}
