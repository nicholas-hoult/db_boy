pub mod ai;
pub mod clickhouse_drv;
pub mod duckdb_drv;
pub mod dump;
pub mod mysql_drv;
pub mod postgres_drv;
pub mod redis_drv;
pub mod sqlite;

use core_db::{ConnectionConfig, Driver, Engine};

/// 按引擎打开驱动（阻塞，需在后台线程调用）。
pub fn open(c: &ConnectionConfig) -> Result<Box<dyn Driver>, String> {
    Ok(match c.engine {
        Engine::Sqlite => Box::new(sqlite::SqliteDriver::open(&c.database)?),
        Engine::Postgres => Box::new(postgres_drv::PostgresDriver::connect(c, "prefer")?),
        Engine::Mysql => Box::new(mysql_drv::MysqlDriver::connect(c)?),
        Engine::ClickHouse => Box::new(clickhouse_drv::ClickHouseDriver::connect(c)?),
        Engine::Redis => Box::new(redis_drv::RedisDriver::connect(c)?),
        Engine::DuckDb => Box::new(duckdb_drv::DuckDbDriver::open(&c.database)?),
    })
}
