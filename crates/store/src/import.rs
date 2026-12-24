//! 从其他客户端导入连接：DBeaver（data-sources.json）。
//!
//! 为什么单独测：导入错了会表现为连接指到错误的主机/库，或把生产库当成测试库
//! （没有只读保护）。DBeaver 把密码单独加密存放，这里**不读取密码**，导入后需用户补填。

use core_db::{AccessMode, ConnectionConfig, Engine, SshConfig};
use serde_json::Value as J;

/// 从其他客户端带过来的一个编辑器标签页。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedTab {
    pub title: String,
    pub conn: Option<String>,
    pub sql: String,
}

#[derive(Debug, Default)]
pub struct ImportResult {
    pub connections: Vec<ConnectionConfig>,
    /// 没能带过来密码、需要用户补填的连接名（密码被加密存放或根本没保存）
    pub needs_password: Vec<String>,
    /// 暂不支持的连接（名称 + 原因）
    pub skipped: Vec<String>,
    /// 会话：打开的标签页（空 SQL 与重复的已去掉）、当前标签在 `tabs` 里的位置、执行历史、已保存的 SQL 文件（名称, SQL）
    pub tabs: Vec<ImportedTab>,
    pub active_tab: Option<usize>,
    pub history: Vec<crate::HistoryItem>,
    pub snippets: Vec<(String, String)>,
}

/// 把 `2026-10-15T17:26:06.123Z` 这种 UTC 时间转成毫秒时间戳；格式不认识返回 None。
pub fn iso_to_ms(s: &str) -> Option<i64> {
    let s = s.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, mo, da): (i64, i64, i64) = (d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    if d.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&da) {
        return None;
    }
    let (hms, frac) = match time.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time, ""),
    };
    let mut t = hms.split(':');
    let (h, mi, se): (i64, i64, i64) = (t.next()?.parse().ok()?, t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    if t.next().is_some() || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    // 小数位按"秒的小数"取前 3 位并右补零：".12" 是 120 毫秒，不是 12 毫秒
    let ms: i64 = if frac.is_empty() { 0 } else { format!("{:0<3}", frac.chars().take(3).collect::<String>()).parse().ok()? };
    // 公历日期 → 自 1970-01-01 起的天数（Howard Hinnant 的 days_from_civil）
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + se * 1000 + ms)
}

/// provider / driver 是 DBeaver 自己写的标识，可信；URL 里的库名、主机名可能带着别的引擎的名字
/// （MySQL 连到名为 `postgres_backup` 的库，原来会被认成 Postgres，导入后连到完全不同的引擎）。
/// 所以先看前两者，认不出再只看 URL 的协议部分（`jdbc:xxx`）。
fn engine_of(provider: &str, driver: &str, url: &str) -> Option<Engine> {
    engine_in(&format!("{provider} {driver}")).or_else(|| engine_in(&url.splitn(3, ':').take(2).collect::<Vec<_>>().join(":")))
}

fn engine_in(text: &str) -> Option<Engine> {
    let all = text.to_lowercase();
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
    let root: J = serde_json::from_str(json).map_err(|e| sqlkit::errcode::coded(format!("不是合法的 data-sources.json：{e}"), "err.dbeaver_json", &[&e.to_string()]))?;
    let conns = root.get("connections").and_then(|c| c.as_object()).ok_or_else(|| sqlkit::errcode::coded("找不到 connections 字段", "err.dbeaver_no_connections", &[]))?;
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
    std::fs::copy(db_path, tmp.join(name)).map_err(|e| sqlkit::errcode::coded(format!("无法读取 {}：{e}", db_path.display()), "err.import_read", &[&db_path.display().to_string(), &e.to_string()]))?;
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

/// 读取 DBX 的会话数据（打开的标签页、历史、已保存 SQL）。这些表在旧版本里可能不存在，缺了就当没有。
fn read_dbx_session(db: &rusqlite::Connection, res: &mut ImportResult) {
    use crate::session::MAX_TABS;
    // ---- 打开的标签页：app_state.open_tabs（JSON）----
    if let Ok(json) = db.query_row("select value_json from app_state where key = 'open_tabs'", [], |r| r.get::<_, String>(0)) {
        if let Ok(v) = serde_json::from_str::<J>(&json) {
            let active_id = s(&v, "activeTabId");
            let mut seen: std::collections::HashSet<(Option<String>, String)> = Default::default();
            for t in v.get("tabs").and_then(|t| t.as_array()).into_iter().flatten() {
                let sql = s(t, "sql");
                if sql.trim().is_empty() {
                    continue;
                }
                let conn = Some(s(t, "connectionId")).filter(|c| !c.is_empty()).map(|c| format!("dbx-{c}"));
                if !seen.insert((conn.clone(), sql.clone())) {
                    continue;
                }
                if res.tabs.len() >= MAX_TABS {
                    break;
                }
                if !active_id.is_empty() && s(t, "id") == active_id {
                    res.active_tab = Some(res.tabs.len());
                }
                let title = Some(s(t, "title")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "DBX".into());
                res.tabs.push(ImportedTab { title, conn, sql });
            }
        }
    }
    // ---- 执行历史 ----
    if let Ok(mut st) = db.prepare("select connection_id, sql_text, executed_at, execution_time_ms, success, affected_rows from history order by executed_at") {
        let rows = st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<i64>>(4)?, r.get::<_, Option<i64>>(5)?)));
        for (conn, sql, at, ms, ok, affected) in rows.into_iter().flatten().flatten() {
            let (Some(sql), Some(at)) = (sql.filter(|q| !q.trim().is_empty()), at.as_deref().and_then(iso_to_ms)) else { continue };
            res.history.push(crate::HistoryItem { id: 0, conn_id: conn.filter(|c| !c.is_empty()).map(|c| format!("dbx-{c}")).unwrap_or_default(), sql, at_ms: at, elapsed_ms: ms.unwrap_or(0), rows: affected.unwrap_or(0), ok: ok.unwrap_or(1) != 0 });
        }
    }
    // ---- 已保存的 SQL 文件 → 片段 ----
    if let Ok(mut st) = db.prepare("select name, sql_text from saved_sql_files order by order_index, name") {
        let rows = st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)));
        for (name, sql) in rows.into_iter().flatten().flatten() {
            if let (Some(name), Some(sql)) = (name, sql.filter(|q| !q.trim().is_empty())) {
                res.snippets.push((name, sql));
            }
        }
    }
}

fn read_dbx(path: &std::path::Path) -> Result<ImportResult, String> {
    let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    let rows: Vec<(String, String)> = db
        .prepare("select id, config_json from connections")
        .map_err(|_| sqlkit::errcode::coded("这不是 DBX 的数据库（找不到 connections 表）", "err.not_dbx", &[]))?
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
    read_dbx_session(&db, &mut res);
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

    /// 在假 DBX 库里加上会话相关的表和数据（结构与真实 DBX 一致：app_state.open_tabs 是 JSON）。
    fn fake_dbx_with_session(tag: &str) -> std::path::PathBuf {
        let p = fake_dbx(tag);
        let db = rusqlite::Connection::open(&p).unwrap();
        db.execute_batch(
            "create table app_state(key text primary key, value_json text not null);
             create table history(id text primary key, connection_id text, connection_name text, database text, sql_text text, executed_at text, execution_time_ms integer, success integer, error text, activity_kind text, operation text, target text, affected_rows integer, source text);
             create table saved_sql_files(id text primary key, connection_id text, folder_id text, name text, database_name text, sql_text text, order_index integer);",
        )
        .unwrap();
        let tabs = r#"{"tabs":[
            {"id":"t1","title":"orders","connectionId":"s1","database":"main","sql":"select 1","mode":"query"},
            {"id":"t2","title":"orders again","connectionId":"s1","database":"main","sql":"select 1","mode":"data"},
            {"id":"t3","title":"blank","connectionId":"s1","sql":"   ","mode":"query"},
            {"id":"t4","title":"loose","connectionId":"","sql":"select 2","mode":"query"}
          ],"activeTabId":"t4","groups":[],"focusedGroupId":"g"}"#;
        db.execute("insert into app_state values('open_tabs', ?1)", [tabs]).unwrap();
        db.execute("insert into app_state values('editor_settings', '{}')", []).unwrap();
        let h = |id: &str, conn: &str, sql: &str, at: &str, ms: i64, ok: i64, rows: Option<i64>| {
            db.execute("insert into history(id,connection_id,sql_text,executed_at,execution_time_ms,success,affected_rows,source) values(?1,?2,?3,?4,?5,?6,?7,'sql')", rusqlite::params![id, conn, sql, at, ms, ok, rows]).unwrap();
        };
        h("h1", "s1", "select 1", "2026-10-15T17:26:06.123Z", 12, 1, Some(1));
        h("h2", "s1", "selec 1", "2026-10-15T17:26:10.000Z", 3, 0, None);
        h("h3", "s1", "   ", "2026-10-15T17:27:00.000Z", 1, 1, None);
        db.execute("insert into saved_sql_files values('f1','s1',null,'query_1.sql','main','select 3',0)", []).unwrap();
        db.execute("insert into saved_sql_files values('f2','s1',null,'empty.sql','main','  ',1)", []).unwrap();
        p
    }

    /// 为什么测：转错一位，导入的历史会排到错误的时间，和本机新产生的历史顺序混在一起。期望值由 Python calendar.timegm 独立算出。
    #[test]
    fn iso_timestamps_convert_to_epoch_ms() {
        assert_eq!(iso_to_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_to_ms("2026-10-15T17:26:06.123Z"), Some(1792085166123));
        assert_eq!(iso_to_ms("2026-10-15T17:26:06Z"), Some(1792085166000));
        assert_eq!(iso_to_ms("2000-02-29T00:00:00.000Z"), Some(951782400000), "闰日");
        assert_eq!(iso_to_ms("2026-10-15T17:26:06.12Z"), Some(1792085166120), "小数位不足 3 位要补齐，不能当成 12 毫秒");
        assert_eq!(iso_to_ms("not a date"), None);
        assert_eq!(iso_to_ms("2026-13-40T00:00:00Z"), None);
        assert_eq!(iso_to_ms(""), None);
    }

    /// 为什么测：标签页是用户的"工作现场"。丢了连接绑定，标签会在错误的库上执行；空标签和重复标签会把标签栏塞满。
    #[test]
    fn dbx_open_tabs_become_session_tabs_bound_to_imported_connections() {
        let r = parse_dbx(&fake_dbx_with_session("tabs")).unwrap();
        assert_eq!(
            r.tabs,
            vec![
                ImportedTab { title: "orders".into(), conn: Some("dbx-s1".into()), sql: "select 1".into() },
                ImportedTab { title: "loose".into(), conn: None, sql: "select 2".into() },
            ],
            "空 SQL 的标签和 (连接, SQL) 重复的标签要去掉"
        );
        assert_eq!(r.active_tab, Some(1), "当前标签要指向去重后的位置");
    }

    #[test]
    fn dbx_history_keeps_time_duration_and_result_and_skips_blank_sql() {
        let r = parse_dbx(&fake_dbx_with_session("hist")).unwrap();
        assert_eq!(r.history.len(), 2);
        let a = r.history.iter().find(|h| h.sql == "select 1").unwrap();
        assert_eq!((a.conn_id.as_str(), a.at_ms, a.elapsed_ms, a.rows, a.ok), ("dbx-s1", 1792085166123, 12, 1, true));
        let b = r.history.iter().find(|h| h.sql == "selec 1").unwrap();
        assert_eq!((b.rows, b.ok), (0, false));
    }

    #[test]
    fn dbx_saved_sql_files_become_snippets() {
        let r = parse_dbx(&fake_dbx_with_session("snip")).unwrap();
        assert_eq!(r.snippets, vec![("query_1.sql".to_string(), "select 3".to_string())]);
    }

    /// 为什么测：旧版本 DBX 没有这些表。会话读不到不能让连接导入失败。
    #[test]
    fn missing_session_tables_do_not_break_connection_import() {
        let r = parse_dbx(&fake_dbx("nosession")).unwrap();
        assert_eq!(r.connections.len(), 4);
        assert!(r.tabs.is_empty() && r.history.is_empty() && r.snippets.is_empty() && r.active_tab.is_none());
    }

    /// 为什么测：DBX 的会话里可能有成千上万字符的 SQL 和上百个标签，不设上限会拖慢导入和之后每次启动。
    #[test]
    fn imported_tabs_are_capped() {
        let p = fake_dbx("cap");
        let db = rusqlite::Connection::open(&p).unwrap();
        db.execute_batch("create table app_state(key text primary key, value_json text not null)").unwrap();
        let tabs: Vec<String> = (0..80).map(|i| format!(r#"{{"id":"t{i}","title":"t{i}","connectionId":"s1","sql":"select {i}"}}"#)).collect();
        db.execute("insert into app_state values('open_tabs', ?1)", [format!(r#"{{"tabs":[{}],"activeTabId":"t79"}}"#, tabs.join(","))]).unwrap();
        drop(db);
        let r = parse_dbx(&p).unwrap();
        assert_eq!(r.tabs.len(), crate::session::MAX_TABS);
        assert_eq!(r.active_tab, None, "当前标签被截掉时不指向任何标签");
    }

    /// 用本机真实的 DBX 库验证（默认忽略；`cargo test -p store real_dbx -- --ignored --nocapture`）。
    /// 只打印数量，不打印任何 SQL、连接名或凭据。
    #[test]
    #[ignore]
    fn real_dbx_session_counts() {
        let p = std::path::PathBuf::from(std::env::var("HOME").unwrap()).join("Library/Application Support/com.dbx.app/dbx.db");
        if !p.exists() {
            println!("本机没有 DBX 库，跳过");
            return;
        }
        let r = parse_dbx(&p).unwrap();
        let bound = r.tabs.iter().filter(|t| t.conn.is_some()).count();
        let known = r.tabs.iter().filter(|t| t.conn.as_ref().is_some_and(|c| r.connections.iter().any(|x| &x.id == c))).count();
        println!("REAL connections={} tabs={} (绑定连接={} 其中连接在本次导入里={}) active={:?} history={} snippets={}", r.connections.len(), r.tabs.len(), bound, known, r.active_tab, r.history.len(), r.snippets.len());
        assert!(known == bound, "有标签绑定的连接不在导入的连接里：会话会指向不存在的连接");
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
    fn engine_comes_from_provider_not_from_names_inside_the_url() {
        // MySQL 连到名为 postgres_backup 的库：原来整串里搜 "postgres" 会认成 Postgres
        let j = r#"{"connections":{
            "a":{"provider":"mysql","driver":"mysql8","name":"m","configuration":{"host":"h","url":"jdbc:mysql://h:3306/postgres_backup"}},
            "b":{"provider":"sqlite","driver":"sqlite_jdbc","name":"s","configuration":{"url":"jdbc:sqlite:/data/mysql_dump.db"}},
            "c":{"provider":"oracle","driver":"oracle_thin","name":"o","configuration":{"url":"jdbc:oracle:thin:@h/postgres"}},
            "d":{"name":"u","configuration":{"url":"jdbc:postgresql://h/mysql"}}}}"#;
        let r = parse_dbeaver(j).unwrap();
        let by = |n: &str| r.connections.iter().find(|c| c.name == n).map(|c| c.engine);
        assert_eq!(by("m"), Some(Engine::Mysql));
        assert_eq!(by("s"), Some(Engine::Sqlite));
        assert_eq!(by("o"), None, "Oracle 要进 skipped，不能因为库名带 postgres 被认成 Postgres");
        assert!(r.skipped.iter().any(|x| x.contains("o（")), "{:?}", r.skipped);
        // provider / driver 都没写时，退回看 URL 的协议部分
        assert_eq!(by("u"), Some(Engine::Postgres));
    }

    #[test]
    fn timestamps_with_multibyte_fraction_are_rejected_not_panicking() {
        // 小数位里有多字节字符：原来 `&frac[..3]` 切在字符中间会 panic
        assert_eq!(iso_to_ms("2026-10-15T17:26:06.éééZ"), None);
        assert_eq!(iso_to_ms("2026-10-15T17:26:06.12Z"), iso_to_ms("2026-10-15T17:26:06Z").map(|t| t + 120));
    }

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

    /// 按片段取出错误里的全部翻译键（精确比较，不做子串匹配）
    fn keys_of(e: &str) -> Vec<String> {
        let keys = std::cell::RefCell::new(Vec::new());
        sqlkit::errcode::replace(e, |_, k, _| {
            keys.borrow_mut().push(k.to_string());
            String::new()
        });
        keys.into_inner()
    }

    #[test]
    fn import_errors_carry_translation_keys() {
        // 导入失败的提示要按界面语言翻译（英文界面不该弹中文）
        assert_eq!(keys_of(&parse_dbeaver("not json").unwrap_err()), vec!["err.dbeaver_json".to_string()]);
        assert_eq!(keys_of(&parse_dbeaver("{}").unwrap_err()), vec!["err.dbeaver_no_connections".to_string()]);
        assert_eq!(keys_of(&parse_dbx(std::path::Path::new("/no/such/file.db")).unwrap_err()), vec!["err.import_read".to_string()]);
        let p = std::env::temp_dir().join(format!("dbboy-not-dbx-keys-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        rusqlite::Connection::open(&p).unwrap().execute_batch("create table x(a)").unwrap();
        assert_eq!(keys_of(&parse_dbx(&p).unwrap_err()), vec!["err.not_dbx".to_string()]);
        // 读不到文件时，译文要拿到路径和原始报错两个参数
        let e = parse_dbx(std::path::Path::new("/no/such/file.db")).unwrap_err();
        let args = std::cell::RefCell::new(Vec::new());
        sqlkit::errcode::replace(&e, |_, _, a| {
            *args.borrow_mut() = a.iter().map(|s| s.to_string()).collect();
            String::new()
        });
        let args = args.into_inner();
        assert_eq!(args.len(), 2, "{e:?}");
        assert_eq!(args[0], "/no/such/file.db");
    }
}
