use serde::{Deserialize, Serialize};
use sqlkit::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    Sqlite,
    Postgres,
    Mysql,
    ClickHouse,
    Redis,
    DuckDb,
}

impl Engine {
    pub fn dialect(self) -> Dialect {
        match self {
            Engine::Sqlite => Dialect::Sqlite,
            Engine::Postgres => Dialect::Postgres,
            Engine::Mysql => Dialect::Mysql,
            // ClickHouse 接受标准双引号标识符；Redis 没有 SQL，方言不会被用到
            // DuckDB 与 Postgres 一样用双引号标识符
            Engine::ClickHouse => Dialect::ClickHouse,
            Engine::Redis | Engine::DuckDb => Dialect::Postgres,
        }
    }

    /// 是否用本地文件（没有主机/端口）
    pub fn is_file(self) -> bool {
        matches!(self, Engine::Sqlite | Engine::DuckDb)
    }

    /// 是否用 SQL 查询（Redis 用命令行）
    pub fn is_sql(self) -> bool {
        !matches!(self, Engine::Redis)
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Sqlite => "SQLite",
            Engine::Postgres => "PostgreSQL",
            Engine::Mysql => "MySQL",
            Engine::ClickHouse => "ClickHouse",
            Engine::Redis => "Redis",
            Engine::DuckDb => "DuckDB",
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Engine::Sqlite | Engine::DuckDb => None,
            Engine::Postgres => Some(5432),
            Engine::Mysql => Some(3306),
            Engine::ClickHouse => Some(8123),
            Engine::Redis => Some(6379),
        }
    }

    pub fn from_scheme(s: &str) -> Option<Engine> {
        match s {
            "postgres" | "postgresql" => Some(Engine::Postgres),
            "mysql" | "mariadb" => Some(Engine::Mysql),
            "sqlite" | "sqlite3" => Some(Engine::Sqlite),
            "duckdb" => Some(Engine::DuckDb),
            "clickhouse" | "clickhouse+http" | "ch" => Some(Engine::ClickHouse),
            "redis" | "rediss" | "valkey" => Some(Engine::Redis),
            _ => None,
        }
    }
}

/// 访问模式：只读拦截一切写入；读写允许 DML 与建/改结构，拦截破坏性语句（DROP / TRUNCATE / 无 WHERE 的 UPDATE、DELETE）；完全不拦截（破坏性仍要二次确认）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AccessMode {
    ReadOnly,
    #[default]
    ReadWrite,
    Full,
}

impl AccessMode {
    /// 两个模式里更严的那个（用于「服务器上限」∩「连接自身设置」）。
    pub fn stricter(self, other: AccessMode) -> AccessMode {
        let rank = |m: AccessMode| match m {
            AccessMode::ReadOnly => 0,
            AccessMode::ReadWrite => 1,
            AccessMode::Full => 2,
        };
        if rank(self) <= rank(other) { self } else { other }
    }

    /// 是否允许终止服务器上的别的会话。只读连接不行：`SELECT pg_terminate_backend(..)` 在分类上是读语句，
    /// 不能靠语句分类拦住，所以单独判断。
    pub fn allows_kill(self) -> bool {
        self != AccessMode::ReadOnly
    }

    /// 该模式下语句是否允许执行
    pub fn allows(self, kind: sqlkit::classify::Kind) -> bool {
        use sqlkit::classify::Kind::*;
        match self {
            AccessMode::ReadOnly => matches!(kind, Read | Other),
            AccessMode::ReadWrite => !matches!(kind, Destructive),
            AccessMode::Full => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub engine: Engine,
    pub host: String,
    pub port: Option<u16>,
    pub user: String,
    /// 明文密码只在内存；落盘时由 store 放进钥匙串
    #[serde(skip)]
    pub password: String,
    /// 库名；SQLite 为文件路径
    pub database: String,
    pub group: String,
    /// 色条，用来区分生产/测试，0xRRGGBB
    pub color: u32,
    pub access: AccessMode,
    /// SSH 隧道（可选）；旧配置里没有这个字段，反序列化为 None
    #[serde(default)]
    pub ssh: Option<crate::ssh::SshConfig>,
    /// PostgreSQL / MySQL 的 sslmode（disable/allow/prefer/require/verify-ca/verify-full），空 = prefer
    #[serde(default)]
    pub ssl_mode: String,
    /// PostgreSQL 根证书（PEM 文件路径），用于 verify-ca / verify-full
    #[serde(default)]
    pub ssl_root_cert: String,
    /// 运行期：经 SSH 隧道时 `host` 已被改成 127.0.0.1，这里保存原主机名，TLS 校验证书主机名用它。不落盘。
    #[serde(skip)]
    pub tls_host: String,
}

impl ConnectionConfig {
    pub fn new(id: impl Into<String>, name: impl Into<String>, engine: Engine) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            engine,
            host: "127.0.0.1".into(),
            port: engine.default_port(),
            user: String::new(),
            password: String::new(),
            database: String::new(),
            group: String::new(),
            color: 0x6EA8FE,
            access: AccessMode::ReadWrite,
            ssh: None,
            ssl_mode: String::new(),
            ssl_root_cert: String::new(),
            tls_host: String::new(),
        }
    }

    /// 从 URL 构造（粘贴 URL 新建连接）。
    pub fn from_url(id: impl Into<String>, url: &str) -> Result<Self, String> {
        let u = sqlkit::url::parse(url)?;
        let engine = Engine::from_scheme(&u.scheme).ok_or_else(|| sqlkit::errcode::coded(format!("暂不支持的协议：{}", u.scheme), "err.scheme_unsupported", &[&u.scheme]))?;
        let host = u.host.clone().unwrap_or_default();
        let database = u.database.clone().unwrap_or_default();
        let name = match engine {
            e if e.is_file() => database.rsplit('/').next().unwrap_or("file").to_string(),
            _ => format!("{}{}", if host.is_empty() { "db" } else { &host }, if database.is_empty() { String::new() } else { format!("/{database}") }),
        };
        let mut c = Self::new(id, name, engine);
        c.host = host;
        c.port = u.port.or(engine.default_port());
        c.user = u.user.unwrap_or_default();
        c.password = u.password.unwrap_or_default();
        c.database = database;
        for (k, v) in &u.params {
            match k.as_str() {
                "sslmode" => c.ssl_mode = v.clone(),
                "sslrootcert" => c.ssl_root_cert = v.clone(),
                // MySQL 的写法：?ssl-mode=VERIFY_IDENTITY&ssl-ca=/path/ca.pem
                "ssl-mode" | "ssl_mode" if engine == Engine::Mysql => {
                    c.ssl_mode = sqlkit::sslmode::from_mysql(v).ok_or_else(|| sqlkit::errcode::coded(format!("不支持的 ssl-mode：{v}（可选 DISABLED / PREFERRED / REQUIRED / VERIFY_CA / VERIFY_IDENTITY）"), "err.mysql_ssl_mode", &[v.as_str()]))?.to_string()
                }
                "ssl-ca" | "sslca" if engine == Engine::Mysql => c.ssl_root_cert = v.clone(),
                _ => {}
            }
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlkit::classify::Kind;

    // 为什么单独测：ClickHouse 的方言一旦退回 PG，拼出的字面量不转义反斜杠，文本里的 `\` 能把字符串提前闭合
    #[test]
    fn clickhouse_engine_uses_its_own_dialect() {
        assert_eq!(Engine::ClickHouse.dialect(), Dialect::ClickHouse);
        assert_eq!(Engine::Postgres.dialect(), Dialect::Postgres);
        assert_eq!(Engine::DuckDb.dialect(), Dialect::Postgres);
    }

    #[test]
    fn only_read_only_connections_may_not_kill_sessions() {
        assert!(!AccessMode::ReadOnly.allows_kill());
        assert!(AccessMode::ReadWrite.allows_kill());
        assert!(AccessMode::Full.allows_kill());
    }

    #[test]
    fn stricter_picks_the_lower_privilege() {
        use AccessMode::*;
        assert_eq!(Full.stricter(ReadOnly), ReadOnly);
        assert_eq!(ReadOnly.stricter(Full), ReadOnly);
        assert_eq!(ReadWrite.stricter(Full), ReadWrite);
        assert_eq!(Full.stricter(Full), Full);
    }

    #[test]
    fn access_mode_gates() {
        assert!(AccessMode::ReadOnly.allows(Kind::Read));
        assert!(!AccessMode::ReadOnly.allows(Kind::Write));
        assert!(!AccessMode::ReadOnly.allows(Kind::Destructive));
        assert!(AccessMode::ReadWrite.allows(Kind::Write));
        assert!(AccessMode::ReadWrite.allows(Kind::Ddl), "读写模式要能建表（导入 CSV 就需要）");
        assert!(!AccessMode::ReadWrite.allows(Kind::Destructive));
        assert!(!AccessMode::ReadOnly.allows(Kind::Ddl));
        assert!(AccessMode::Full.allows(Kind::Destructive));
    }

    #[test]
    fn new_engines_parse_from_urls() {
        let c = ConnectionConfig::from_url("1", "redis://:secret@cache.local:6380/2").unwrap();
        assert_eq!((c.engine, c.port, c.password.as_str(), c.database.as_str()), (Engine::Redis, Some(6380), "secret", "2"));
        let c = ConnectionConfig::from_url("1", "clickhouse://default@ch.local/analytics").unwrap();
        assert_eq!((c.engine, c.port, c.database.as_str()), (Engine::ClickHouse, Some(8123), "analytics"));
        assert!(Engine::ClickHouse.is_sql() && !Engine::Redis.is_sql());
        assert!(Engine::DuckDb.is_file() && Engine::Sqlite.is_file() && !Engine::Redis.is_file());
        let c = ConnectionConfig::from_url("1", "duckdb:///data/a.duckdb").unwrap();
        assert_eq!((c.engine, c.database.as_str()), (Engine::DuckDb, "/data/a.duckdb"));
    }

    /// 为什么测：MySQL 的 ssl-mode 写成 VERIFY_IDENTITY 却被忽略，会按 prefer 连接，等于静默降级安全级别；写错的值要报错而不是猜。
    #[test]
    fn mysql_url_ssl_parameters() {
        let c = ConnectionConfig::from_url("1", "mysql://u:p@h/db?ssl-mode=VERIFY_IDENTITY&ssl-ca=/etc/ca.pem").unwrap();
        assert_eq!((c.ssl_mode.as_str(), c.ssl_root_cert.as_str()), ("verify-full", "/etc/ca.pem"));
        assert_eq!(ConnectionConfig::from_url("1", "mysql://u:p@h/db?ssl-mode=REQUIRED").unwrap().ssl_mode, "require");
        assert_eq!(ConnectionConfig::from_url("1", "mysql://u:p@h/db").unwrap().ssl_mode, "");
        assert!(ConnectionConfig::from_url("1", "mysql://u:p@h/db?ssl-mode=VERIFY_FULL").is_err());
    }

    /// 为什么测：写错的 ssl-mode 报错要能按界面语言翻译；按片段取出键名和参数精确比较，不做子串匹配。
    #[test]
    fn bad_mysql_ssl_mode_error_carries_translation_key() {
        let e = ConnectionConfig::from_url("1", "mysql://u:p@h/db?ssl-mode=VERIFY_FULL").unwrap_err();
        let got = std::cell::RefCell::new(Vec::new());
        sqlkit::errcode::replace(&e, |_, k, a| {
            got.borrow_mut().push((k.to_string(), a.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
            String::new()
        });
        assert_eq!(got.into_inner(), vec![("err.mysql_ssl_mode".to_string(), vec!["VERIFY_FULL".to_string()])], "{e:?}");
    }

    /// 为什么测：URL 里的 sslmode / sslrootcert 丢了，用户写了 verify-full 实际却按 prefer 连接，等于静默降级安全级别。
    #[test]
    fn from_url_keeps_ssl_params() {
        let c = ConnectionConfig::from_url("1", "postgres://u:p@h/db?sslmode=verify-full&sslrootcert=/etc/ca.pem").unwrap();
        assert_eq!((c.ssl_mode.as_str(), c.ssl_root_cert.as_str()), ("verify-full", "/etc/ca.pem"));
        let c = ConnectionConfig::from_url("1", "postgres://u:p@h/db").unwrap();
        assert_eq!(c.ssl_mode, "");
    }

    #[test]
    fn from_url_fills_defaults() {
        let c = ConnectionConfig::from_url("1", "postgres://bob:pw@h/shop").unwrap();
        assert_eq!((c.engine, c.port, c.user.as_str(), c.password.as_str(), c.database.as_str()), (Engine::Postgres, Some(5432), "bob", "pw", "shop"));
        assert!(ConnectionConfig::from_url("1", "oracle://h/x").is_err());
        let s = ConnectionConfig::from_url("2", "sqlite:///a/b.db").unwrap();
        assert_eq!((s.engine, s.name.as_str()), (Engine::Sqlite, "b.db"));
    }
}
