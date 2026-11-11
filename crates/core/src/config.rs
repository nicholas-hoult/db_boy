use serde::{Deserialize, Serialize};
use sqlkit::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    Sqlite,
    Postgres,
    Mysql,
}

impl Engine {
    pub fn dialect(self) -> Dialect {
        match self {
            Engine::Sqlite => Dialect::Sqlite,
            Engine::Postgres => Dialect::Postgres,
            Engine::Mysql => Dialect::Mysql,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Sqlite => "SQLite",
            Engine::Postgres => "PostgreSQL",
            Engine::Mysql => "MySQL",
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Engine::Sqlite => None,
            Engine::Postgres => Some(5432),
            Engine::Mysql => Some(3306),
        }
    }

    pub fn from_scheme(s: &str) -> Option<Engine> {
        match s {
            "postgres" | "postgresql" => Some(Engine::Postgres),
            "mysql" | "mariadb" => Some(Engine::Mysql),
            "sqlite" | "sqlite3" => Some(Engine::Sqlite),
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
        }
    }

    /// 从 URL 构造（粘贴 URL 新建连接）。
    pub fn from_url(id: impl Into<String>, url: &str) -> Result<Self, String> {
        let u = sqlkit::url::parse(url)?;
        let engine = Engine::from_scheme(&u.scheme).ok_or_else(|| format!("暂不支持的协议：{}", u.scheme))?;
        let host = u.host.clone().unwrap_or_default();
        let database = u.database.clone().unwrap_or_default();
        let name = match engine {
            Engine::Sqlite => database.rsplit('/').next().unwrap_or("sqlite").to_string(),
            _ => format!("{}{}", if host.is_empty() { "db" } else { &host }, if database.is_empty() { String::new() } else { format!("/{database}") }),
        };
        let mut c = Self::new(id, name, engine);
        c.host = host;
        c.port = u.port.or(engine.default_port());
        c.user = u.user.unwrap_or_default();
        c.password = u.password.unwrap_or_default();
        c.database = database;
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlkit::classify::Kind;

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
    fn from_url_fills_defaults() {
        let c = ConnectionConfig::from_url("1", "postgres://bob:pw@h/shop").unwrap();
        assert_eq!((c.engine, c.port, c.user.as_str(), c.password.as_str(), c.database.as_str()), (Engine::Postgres, Some(5432), "bob", "pw", "shop"));
        assert!(ConnectionConfig::from_url("1", "oracle://h/x").is_err());
        let s = ConnectionConfig::from_url("2", "sqlite:///a/b.db").unwrap();
        assert_eq!((s.engine, s.name.as_str()), (Engine::Sqlite, "b.db"));
    }
}
