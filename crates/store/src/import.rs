//! 从其他客户端导入连接：DBeaver（data-sources.json）。
//!
//! 为什么单独测：导入错了会表现为连接指到错误的主机/库，或把生产库当成测试库
//! （没有只读保护）。DBeaver 把密码单独加密存放，这里**不读取密码**，导入后需用户补填。

use core_db::{AccessMode, ConnectionConfig, Engine, SshConfig};
use serde_json::Value as J;

#[derive(Debug, Default)]
pub struct ImportResult {
    pub connections: Vec<ConnectionConfig>,
    /// 没能带过来密码、需要用户补填的连接名（密码被加密存放或根本没保存）
    pub needs_password: Vec<String>,
    /// 暂不支持的连接（名称 + 原因）
    pub skipped: Vec<String>,
}

fn engine_of(provider: &str, driver: &str, url: &str) -> Option<Engine> {
    let all = format!("{provider} {driver} {url}").to_lowercase();
    if all.contains("postgres") || all.contains("cockroach") {
        Some(Engine::Postgres)
    } else if all.contains("mysql") || all.contains("mariadb") {
        Some(Engine::Mysql)
    } else if all.contains("sqlite") {
        Some(Engine::Sqlite)
    } else {
        None
    }
}

fn s(v: &J, k: &str) -> String {
    match v.get(k) {
        Some(J::String(x)) => x.clone(),
        Some(J::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn parse_dbeaver(json: &str) -> Result<ImportResult, String> {
    let root: J = serde_json::from_str(json).map_err(|e| format!("不是合法的 data-sources.json：{e}"))?;
    let conns = root.get("connections").and_then(|c| c.as_object()).ok_or("找不到 connections 字段")?;
    let mut res = ImportResult::default();
    for (id, c) in conns {
        let name = s(c, "name");
        let name = if name.is_empty() { id.clone() } else { name };
        let cfg = c.get("configuration").cloned().unwrap_or(J::Null);
        let url = s(&cfg, "url");
        let Some(engine) = engine_of(&s(c, "provider"), &s(c, "driver"), &url) else {
            res.skipped.push(format!("{name}（暂不支持 {}）", s(c, "provider")));
            continue;
        };
        let mut out = ConnectionConfig::new(format!("dbeaver-{id}"), name, engine);
        out.group = s(c, "folder");
        if engine == Engine::Sqlite {
            // jdbc:sqlite:/path/to.db，或 database 字段
            out.database = url.strip_prefix("jdbc:sqlite:").map(str::to_string).filter(|p| !p.is_empty()).unwrap_or_else(|| s(&cfg, "database"));
            out.host = String::new();
        } else {
            out.host = s(&cfg, "host");
            out.port = s(&cfg, "port").parse().ok().or(engine.default_port());
            out.database = s(&cfg, "database");
            out.user = s(&cfg, "user");
        }
        // 连接类型：生产库默认只读 + 红色，避免导入后误改
        match s(&cfg, "type").as_str() {
            "prod" => {
                out.color = 0xF0616D;
                out.access = AccessMode::ReadOnly;
            }
            "test" => out.color = 0xF5A524,
            "dev" => out.color = 0x34C38F,
            _ => {}
        }
        if let Some(ssh) = cfg.pointer("/handlers/ssh_tunnel").filter(|h| h.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false)) {
            let p = ssh.get("properties").unwrap_or(&J::Null);
            let mut sc = SshConfig::new(s(p, "host"));
            sc.port = s(p, "port").parse().unwrap_or(22);
            sc.user = s(p, "user");
            sc.key_path = Some(s(p, "keyPath")).filter(|k| !k.is_empty());
            out.ssh = Some(sc);
        }
        res.connections.push(out);
    }
    Ok(res)
}

/// DBX 的 `db_type` → 引擎。返回 None 表示 db_boy 暂不支持。
fn dbx_engine(db_type: &str) -> Option<Engine> {
    match db_type.to_ascii_lowercase().as_str() {
        "sqlite" => Some(Engine::Sqlite),
        "postgres" | "postgresql" | "redshift" | "cockroachdb" | "opengauss" | "gaussdb" | "kingbase" | "highgo" | "vastbase" | "uxdb" => Some(Engine::Postgres),
        "mysql" | "mariadb" | "tidb" | "oceanbase" | "doris" | "starrocks" | "goldendb" => Some(Engine::Mysql),
        "clickhouse" => Some(Engine::ClickHouse),
        "redis" => Some(Engine::Redis),
        _ => None,
    }
}

fn parse_color(s: &str) -> Option<u32> {
    let h = s.trim().strip_prefix('#')?;
    if h.len() == 6 { u32::from_str_radix(h, 16).ok() } else { None }
}

/// 读取 DBX 的 `dbx.db`（SQLite）里的连接。先把数据库连同 -wal/-shm 复制到临时目录再只读打开，
/// 绝不碰原文件。不读取被加密的密码（`secret_enc`）；明文保存的会带过来。
pub fn parse_dbx(db_path: &std::path::Path) -> Result<ImportResult, String> {
    let tmp = std::env::temp_dir().join(format!("dbboy-dbx-import-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let name = db_path.file_name().ok_or("路径不合法")?;
    std::fs::copy(db_path, tmp.join(name)).map_err(|e| format!("无法读取 {}：{e}", db_path.display()))?;
    for ext in ["-wal", "-shm"] {
        let mut src = db_path.as_os_str().to_owned();
        src.push(ext);
        let mut dst = tmp.join(name).into_os_string();
        dst.push(ext);
        let _ = std::fs::copy(&src, &dst);
    }
    let result = read_dbx(&tmp.join(name));
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn read_dbx(path: &std::path::Path) -> Result<ImportResult, String> {
    let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = db
        .prepare("select id, config_json from connections")
        .map_err(|_| "这不是 DBX 的数据库（找不到 connections 表）".to_string())?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    // 明文保存的密码（旧版）：connection_secrets.secret；加密的 secret_enc 解不了
    let mut plain: std::collections::HashMap<String, String> = Default::default();
    if let Ok(mut st) = db.prepare("select connection_id, key, secret from connection_secrets where key like '%password%' and length(secret) > 0") {
        if let Ok(it) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(2)?))) {
            for r in it.flatten() {
                plain.entry(r.0).or_insert(r.1);
            }
        }
    }
    let mut res = ImportResult::default();
    for (id, json) in rows {
        let c: J = match serde_json::from_str(&json) {
            Ok(c) => c,
            Err(_) => {
                res.skipped.push(format!("{id}（配置无法解析）"));
                continue;
            }
        };
        let name = s(&c, "name");
        let name = if name.is_empty() { id.clone() } else { name };
        let db_type = s(&c, "db_type");
        let Some(engine) = dbx_engine(&db_type) else {
            res.skipped.push(format!("{name}（暂不支持 {db_type}）"));
            continue;
        };
        let mut out = ConnectionConfig::new(format!("dbx-{id}"), name.clone(), engine);
        if engine == Engine::Sqlite {
            // DBX 把 SQLite 文件路径放在 host 里
            out.database = s(&c, "host");
            out.host = String::new();
            out.port = None;
        } else {
            out.host = s(&c, "host");
            let port: u16 = s(&c, "port").parse().unwrap_or(0);
            out.port = if port == 0 { engine.default_port() } else { Some(port) };
            out.database = s(&c, "database");
            out.user = s(&c, "username");
            let pw = Some(s(&c, "password")).filter(|p| !p.is_empty()).or_else(|| plain.get(&id).cloned());
            match pw {
                Some(p) => out.password = p,
                None => res.needs_password.push(name.clone()),
            }
        }
        if let Some(col) = parse_color(&s(&c, "color")) {
            out.color = col;
        }
        let truthy = |k: &str| c.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        if truthy("is_production") {
            out.access = AccessMode::ReadOnly;
            out.color = 0xF0616D;
        }
        if truthy("read_only") {
            out.access = AccessMode::ReadOnly;
        }
        res.connections.push(out);
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_dbx(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("dbboy-fake-dbx-{}-{tag}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let db = rusqlite::Connection::open(&p).unwrap();
        db.execute_batch(
            "create table connections(id text primary key, config_json text not null);
             create table connection_secrets(connection_id text not null, key text not null, secret text not null, secret_enc text, primary key(connection_id, key));",
        )
        .unwrap();
        let ins = |id: &str, cfg: &str| db.execute("insert into connections values(?1, ?2)", rusqlite::params![id, cfg]).unwrap();
        ins("s1", r#"{"name":"notes","db_type":"sqlite","host":"/Users/me/notes.db","port":0,"username":"","password":"","database":null}"#);
        ins("p1", r##"{"name":"shop","db_type":"postgres","host":"db.example.com","port":5433,"username":"app","password":"inline-pw","database":"shop","color":"#34c38f"}"##);
        ins("p2", r#"{"name":"prod","db_type":"postgres","host":"prod.example.com","port":0,"username":"ro","password":"","database":"main","is_production":true}"#);
        ins("m1", r#"{"name":"legacy-mysql","db_type":"mysql","host":"10.0.0.5","port":3306,"username":"root","password":"","database":"app","read_only":true}"#);
        ins("o1", r#"{"name":"ora","db_type":"oracle","host":"o"}"#);
        ins("bad", "not json");
        db.execute("insert into connection_secrets values('m1','password','from-secrets','encrypted-blob')", []).unwrap();
        db.execute("insert into connection_secrets values('p2','password','','only-encrypted')", []).unwrap();
        p
    }

    /// 为什么测：DBX 的数据是用户真实的生产库配置。导入错了会表现为连到错误的主机，或把生产库当成可写。
    #[test]
    fn dbx_connections_are_mapped_with_ports_colors_and_sqlite_paths() {
        let r = parse_dbx(&fake_dbx("map")).unwrap();
        let by = |n: &str| r.connections.iter().find(|c| c.name == n).unwrap();
        let s = by("notes");
        assert_eq!((s.engine, s.database.as_str(), s.host.as_str(), s.port), (Engine::Sqlite, "/Users/me/notes.db", "", None));
        let p = by("shop");
        assert_eq!((p.engine, p.host.as_str(), p.port, p.user.as_str(), p.database.as_str(), p.color), (Engine::Postgres, "db.example.com", Some(5433), "app", "shop", 0x34C38F));
        assert_eq!(by("prod").port, Some(5432), "端口 0 要换成默认端口");
    }

    #[test]
    fn production_and_read_only_flags_become_read_only_access() {
        let r = parse_dbx(&fake_dbx("flags")).unwrap();
        let by = |n: &str| r.connections.iter().find(|c| c.name == n).unwrap();
        assert_eq!((by("prod").access, by("prod").color), (AccessMode::ReadOnly, 0xF0616D));
        assert_eq!(by("legacy-mysql").access, AccessMode::ReadOnly);
        assert_eq!(by("shop").access, AccessMode::ReadWrite);
    }

    #[test]
    fn passwords_come_from_config_or_plaintext_secrets_and_encrypted_ones_are_reported() {
        let r = parse_dbx(&fake_dbx("pw")).unwrap();
        let by = |n: &str| r.connections.iter().find(|c| c.name == n).unwrap();
        assert_eq!(by("shop").password, "inline-pw");
        assert_eq!(by("legacy-mysql").password, "from-secrets");
        assert_eq!(by("prod").password, "");
        assert_eq!(r.needs_password, vec!["prod".to_string()], "只有被加密的才需要补填；SQLite 不需要密码");
    }

    #[test]
    fn unsupported_and_broken_entries_are_reported() {
        let r = parse_dbx(&fake_dbx("skip")).unwrap();
        assert_eq!(r.connections.len(), 4);
        assert_eq!(r.skipped.len(), 2);
        assert!(r.skipped.iter().any(|s| s.contains("ora") && s.contains("oracle")));
    }

    #[test]
    fn the_original_file_is_never_modified_and_ids_are_stable() {
        let p = fake_dbx("ro");
        let before = std::fs::metadata(&p).unwrap().modified().unwrap();
        let a = parse_dbx(&p).unwrap();
        let b = parse_dbx(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), before);
        assert_eq!(a.connections.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), b.connections.iter().map(|c| c.id.clone()).collect::<Vec<_>>());
        assert!(a.connections.iter().all(|c| c.id.starts_with("dbx-")));
    }

    #[test]
    fn non_dbx_databases_give_a_clear_error() {
        let p = std::env::temp_dir().join(format!("dbboy-not-dbx-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        rusqlite::Connection::open(&p).unwrap().execute_batch("create table x(a)").unwrap();
        assert!(parse_dbx(&p).unwrap_err().contains("不是 DBX"));
        assert!(parse_dbx(std::path::Path::new("/no/such/file.db")).is_err());
    }

    const SAMPLE: &str = r#"{
      "folders": {"Prod": {}},
      "connections": {
        "pg-1": {"provider":"postgresql","driver":"postgres-jdbc","name":"shop prod","folder":"Prod",
          "configuration":{"host":"db.example.com","port":"5433","database":"shop","user":"app","url":"jdbc:postgresql://db.example.com:5433/shop","type":"prod",
            "handlers":{"ssh_tunnel":{"type":"tunnel","enabled":true,"properties":{"host":"bastion","port":2200,"user":"deploy","keyPath":"/k/id"}}}}},
        "my-1": {"provider":"mysql","driver":"mysql8","name":"local","configuration":{"host":"localhost","port":3306,"type":"dev"}},
        "lite": {"provider":"sqlite","driver":"sqlite_jdbc","name":"notes","configuration":{"url":"jdbc:sqlite:/Users/me/notes.db"}},
        "ora": {"provider":"oracle","driver":"oracle_thin","name":"legacy","configuration":{"host":"o"}}
      }}"#;

    #[test]
    fn maps_engines_hosts_ports_and_folders() {
        let r = parse_dbeaver(SAMPLE).unwrap();
        assert_eq!(r.connections.len(), 3);
        let pg = r.connections.iter().find(|c| c.name == "shop prod").unwrap();
        assert_eq!((pg.engine, pg.host.as_str(), pg.port, pg.database.as_str(), pg.user.as_str(), pg.group.as_str()), (Engine::Postgres, "db.example.com", Some(5433), "shop", "app", "Prod"));
        let my = r.connections.iter().find(|c| c.name == "local").unwrap();
        assert_eq!((my.engine, my.port), (Engine::Mysql, Some(3306)));
    }

    #[test]
    fn production_connections_become_read_only_and_red() {
        let r = parse_dbeaver(SAMPLE).unwrap();
        let pg = r.connections.iter().find(|c| c.name == "shop prod").unwrap();
        assert_eq!(pg.access, AccessMode::ReadOnly);
        assert_eq!(pg.color, 0xF0616D);
        let my = r.connections.iter().find(|c| c.name == "local").unwrap();
        assert_eq!(my.access, AccessMode::ReadWrite);
    }

    #[test]
    fn sqlite_path_comes_from_jdbc_url() {
        let r = parse_dbeaver(SAMPLE).unwrap();
        let s = r.connections.iter().find(|c| c.name == "notes").unwrap();
        assert_eq!((s.engine, s.database.as_str()), (Engine::Sqlite, "/Users/me/notes.db"));
    }

    #[test]
    fn ssh_tunnel_settings_are_carried_over_but_password_is_not() {
        let r = parse_dbeaver(SAMPLE).unwrap();
        let pg = r.connections.iter().find(|c| c.name == "shop prod").unwrap();
        let ssh = pg.ssh.as_ref().unwrap();
        assert_eq!((ssh.host.as_str(), ssh.port, ssh.user.as_str(), ssh.key_path.as_deref()), ("bastion", 2200, "deploy", Some("/k/id")));
        assert!(r.connections.iter().all(|c| c.password.is_empty()));
    }

    #[test]
    fn unsupported_engines_are_reported_not_silently_dropped() {
        let r = parse_dbeaver(SAMPLE).unwrap();
        assert_eq!(r.skipped.len(), 1);
        assert!(r.skipped[0].contains("legacy"));
    }

    #[test]
    fn ids_are_stable_so_reimport_updates_instead_of_duplicating() {
        let a = parse_dbeaver(SAMPLE).unwrap();
        let b = parse_dbeaver(SAMPLE).unwrap();
        let ids = |r: &ImportResult| r.connections.iter().map(|c| c.id.clone()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ids(&a), ids(&b));
    }

    #[test]
    fn garbage_input_is_an_error() {
        assert!(parse_dbeaver("not json").is_err());
        assert!(parse_dbeaver("{}").is_err());
    }
}
