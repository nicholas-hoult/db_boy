//! 从其他客户端导入连接：DBeaver（data-sources.json）。
//!
//! 为什么单独测：导入错了会表现为连接指到错误的主机/库，或把生产库当成测试库
//! （没有只读保护）。DBeaver 把密码单独加密存放，这里**不读取密码**，导入后需用户补填。

use core_db::{AccessMode, ConnectionConfig, Engine, SshConfig};
use serde_json::Value as J;

#[derive(Debug, Default)]
pub struct ImportResult {
    pub connections: Vec<ConnectionConfig>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
