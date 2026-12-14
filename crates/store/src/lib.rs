//! 本地存储。为什么单独测：连接丢了/密码写进明文库/历史无限增长，用户都会直接感知。

pub mod import;
pub mod keymap;
pub mod session;

use core_db::{AccessMode, ConnectionConfig, Engine};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::sync::Mutex;

/// 密码存取抽象：生产用钥匙串，测试用内存。
pub trait SecretStore: Send + Sync {
    fn set(&self, id: &str, secret: &str) -> Result<(), String>;
    fn get(&self, id: &str) -> Option<String>;
    fn delete(&self, id: &str);
}

pub struct Keychain;
const SERVICE: &str = "db_boy";

impl SecretStore for Keychain {
    fn set(&self, id: &str, secret: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, id).and_then(|e| e.set_password(secret)).map_err(|e| e.to_string())
    }
    fn get(&self, id: &str) -> Option<String> {
        keyring::Entry::new(SERVICE, id).ok()?.get_password().ok()
    }
    fn delete(&self, id: &str) {
        if let Ok(e) = keyring::Entry::new(SERVICE, id) {
            let _ = e.delete_credential();
        }
    }
}

#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<String, String>>);

impl SecretStore for MemorySecrets {
    fn set(&self, id: &str, secret: &str) -> Result<(), String> {
        self.0.lock().unwrap().insert(id.into(), secret.into());
        Ok(())
    }
    fn get(&self, id: &str) -> Option<String> {
        self.0.lock().unwrap().get(id).cloned()
    }
    fn delete(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryItem {
    pub id: i64,
    pub conn_id: String,
    pub sql: String,
    pub at_ms: i64,
    pub elapsed_ms: i64,
    pub rows: i64,
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snippet {
    pub id: i64,
    pub name: String,
    pub sql: String,
}

pub struct Store {
    db: Connection,
    secrets: Box<dyn SecretStore>,
}

pub const HISTORY_LIMIT: i64 = 5000;

impl Store {
    pub fn open(path: &str, secrets: Box<dyn SecretStore>) -> Result<Self, String> {
        let db = if path == ":memory:" { Connection::open_in_memory() } else { Connection::open(path) }.map_err(|e| e.to_string())?;
        db.execute_batch(
            "create table if not exists connections(id text primary key, ord integer, json text not null);
             create table if not exists history(id integer primary key autoincrement, conn_id text, sql text, at_ms integer, elapsed_ms integer, rows integer, ok integer);
             create table if not exists snippets(id integer primary key autoincrement, name text, sql text);
             create table if not exists settings(k text primary key, v text);",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { db, secrets })
    }

    // ---- 连接 ----
    pub fn save_connection(&self, c: &ConnectionConfig) -> Result<(), String> {
        let json = serde_json::to_string(c).map_err(|e| e.to_string())?; // password 被 serde(skip)
        let ord: i64 = self.db.query_row("select coalesce((select ord from connections where id=?1), (select coalesce(max(ord),0)+1 from connections))", [&c.id], |r| r.get(0)).map_err(|e| e.to_string())?;
        self.db.execute("insert into connections(id, ord, json) values(?1,?2,?3) on conflict(id) do update set json=excluded.json", params![c.id, ord, json]).map_err(|e| e.to_string())?;
        if c.password.is_empty() { self.secrets.delete(&c.id) } else { self.secrets.set(&c.id, &c.password)? }
        Ok(())
    }

    pub fn list_connections(&self) -> Result<Vec<ConnectionConfig>, String> {
        let mut st = self.db.prepare("select json from connections order by ord").map_err(|e| e.to_string())?;
        let rows = st.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        let mut out = vec![];
        for j in rows {
            let mut c: ConnectionConfig = serde_json::from_str(&j.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            c.password = self.secrets.get(&c.id).unwrap_or_default();
            out.push(c);
        }
        Ok(out)
    }

    pub fn delete_connection(&self, id: &str) -> Result<(), String> {
        self.db.execute("delete from connections where id=?1", [id]).map_err(|e| e.to_string())?;
        self.secrets.delete(id);
        Ok(())
    }

    // ---- 历史 ----
    pub fn add_history(&self, h: &HistoryItem) -> Result<(), String> {
        self.db.execute("insert into history(conn_id,sql,at_ms,elapsed_ms,rows,ok) values(?1,?2,?3,?4,?5,?6)", params![h.conn_id, h.sql, h.at_ms, h.elapsed_ms, h.rows, h.ok]).map_err(|e| e.to_string())?;
        // 只保留最近 HISTORY_LIMIT 条
        self.db.execute("delete from history where id <= (select max(id) from history) - ?1", [HISTORY_LIMIT]).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn history(&self, search: &str, limit: i64) -> Result<Vec<HistoryItem>, String> {
        // 搜索词按字面匹配：`%` / `_` 是 LIKE 的通配符，搜 `100%` 或 `user_id` 不能把别的语句也带出来
        let pattern = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let mut st = self.db.prepare("select id,conn_id,sql,at_ms,elapsed_ms,rows,ok from history where sql like ?1 escape '\\' order by at_ms desc, id desc limit ?2").map_err(|e| e.to_string())?;
        let v = st
            .query_map(params![pattern, limit], |r| Ok(HistoryItem { id: r.get(0)?, conn_id: r.get(1)?, sql: r.get(2)?, at_ms: r.get(3)?, elapsed_ms: r.get(4)?, rows: r.get(5)?, ok: r.get(6)? }))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        Ok(v)
    }

    /// 批量导入历史（来自其他客户端）：同一连接、同一 SQL、同一时间的记录已存在就跳过，所以重复导入不会翻倍。返回新增条数。
    pub fn import_history(&self, items: &[HistoryItem]) -> Result<usize, String> {
        let mut added = 0;
        for h in items {
            let exists: bool = self.db.query_row("select exists(select 1 from history where conn_id=?1 and sql=?2 and at_ms=?3)", params![h.conn_id, h.sql, h.at_ms], |r| r.get(0)).map_err(|e| e.to_string())?;
            if exists {
                continue;
            }
            self.db.execute("insert into history(conn_id,sql,at_ms,elapsed_ms,rows,ok) values(?1,?2,?3,?4,?5,?6)", params![h.conn_id, h.sql, h.at_ms, h.elapsed_ms, h.rows, h.ok]).map_err(|e| e.to_string())?;
            added += 1;
        }
        // 与 add_history 一致：只保留最近 HISTORY_LIMIT 条
        self.db.execute("delete from history where id <= (select max(id) from history) - ?1", [HISTORY_LIMIT]).map_err(|e| e.to_string())?;
        Ok(added)
    }

    /// 批量导入片段：名称和 SQL 都相同的已存在就跳过。返回新增条数。
    pub fn import_snippets(&self, items: &[(String, String)]) -> Result<usize, String> {
        let mut added = 0;
        for (name, sql) in items {
            let exists: bool = self.db.query_row("select exists(select 1 from snippets where name=?1 and sql=?2)", params![name, sql], |r| r.get(0)).map_err(|e| e.to_string())?;
            if !exists {
                self.save_snippet(name, sql)?;
                added += 1;
            }
        }
        Ok(added)
    }

    // ---- 片段 ----
    pub fn save_snippet(&self, name: &str, sql: &str) -> Result<i64, String> {
        self.db.execute("insert into snippets(name,sql) values(?1,?2)", params![name, sql]).map_err(|e| e.to_string())?;
        Ok(self.db.last_insert_rowid())
    }
    pub fn snippets(&self) -> Result<Vec<Snippet>, String> {
        let mut st = self.db.prepare("select id,name,sql from snippets order by name").map_err(|e| e.to_string())?;
        st.query_map([], |r| Ok(Snippet { id: r.get(0)?, name: r.get(1)?, sql: r.get(2)? })).map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }
    pub fn delete_snippet(&self, id: i64) -> Result<(), String> {
        self.db.execute("delete from snippets where id=?1", [id]).map(|_| ()).map_err(|e| e.to_string())
    }

    // ---- 命名密钥（AI key 等；同样进钥匙串，不落库）----
    pub fn set_secret(&self, name: &str, value: &str) -> Result<(), String> {
        let key = format!("secret:{name}");
        if value.is_empty() { self.secrets.delete(&key); Ok(()) } else { self.secrets.set(&key, value) }
    }
    pub fn secret(&self, name: &str) -> String {
        self.secrets.get(&format!("secret:{name}")).unwrap_or_default()
    }

    // ---- 设置 ----
    pub fn set_setting(&self, k: &str, v: &str) -> Result<(), String> {
        self.db.execute("insert into settings(k,v) values(?1,?2) on conflict(k) do update set v=excluded.v", params![k, v]).map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn setting(&self, k: &str) -> Option<String> {
        self.db.query_row("select v from settings where k=?1", [k], |r| r.get(0)).ok()
    }
}

/// 应用数据目录：~/Library/Application Support/db_boy
pub fn data_dir() -> std::path::PathBuf {
    // DBBOY_HOME 用于自查/测试，避免污染真实数据
    let p = match std::env::var("DBBOY_HOME") {
        Ok(d) => std::path::PathBuf::from(d),
        Err(_) => std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join("Library/Application Support/db_boy"),
    };
    let _ = std::fs::create_dir_all(&p);
    p
}

#[allow(dead_code)]
fn _assert_types(_: Engine, _: AccessMode) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::open(":memory:", Box::new(MemorySecrets::default())).unwrap()
    }

    #[test]
    fn password_goes_to_secrets_not_db() {
        let s = store();
        let mut c = ConnectionConfig::new("a", "prod", Engine::Postgres);
        c.password = "hunter2".into();
        s.save_connection(&c).unwrap();
        let json: String = s.db.query_row("select json from connections where id='a'", [], |r| r.get(0)).unwrap();
        assert!(!json.contains("hunter2"), "密码不能进库：{json}");
        assert_eq!(s.list_connections().unwrap()[0].password, "hunter2");
    }

    /// 为什么测：旧版本存的连接 JSON 没有 ssl 字段；读不出来会让升级后所有连接丢失。同时确认 ssl 设置能存取。
    #[test]
    fn ssl_settings_roundtrip_and_old_json_still_loads() {
        let s = store();
        let mut c = ConnectionConfig::new("a", "prod", Engine::Postgres);
        c.ssl_mode = "verify-full".into();
        c.ssl_root_cert = "/etc/ca.pem".into();
        s.save_connection(&c).unwrap();
        let got = &s.list_connections().unwrap()[0];
        assert_eq!((got.ssl_mode.as_str(), got.ssl_root_cert.as_str()), ("verify-full", "/etc/ca.pem"));
        let mut v: serde_json::Value = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("ssl_mode");
        v.as_object_mut().unwrap().remove("ssl_root_cert");
        let old: ConnectionConfig = serde_json::from_value(v).unwrap();
        assert_eq!(old.ssl_mode, "");
    }

    fn hist(conn: &str, sql: &str, at: i64) -> HistoryItem {
        HistoryItem { id: 0, conn_id: conn.into(), sql: sql.into(), at_ms: at, elapsed_ms: 5, rows: 1, ok: true }
    }

    /// 为什么测：重复点"从 DBX 导入"不能让历史翻倍；导入的是更早的记录，必须按时间排，不能因为后插入就排到最新。
    #[test]
    fn imported_history_is_deduplicated_and_ordered_by_time() {
        let s = store();
        s.add_history(&hist("c1", "select now", 2_000)).unwrap();
        let batch = vec![hist("dbx-a", "select old", 1_000), hist("dbx-a", "select older", 500)];
        assert_eq!(s.import_history(&batch).unwrap(), 2);
        assert_eq!(s.import_history(&batch).unwrap(), 0, "再导一次不新增");
        let h = s.history("", 10).unwrap();
        assert_eq!(h.iter().map(|x| x.sql.as_str()).collect::<Vec<_>>(), ["select now", "select old", "select older"], "按时间倒序，而不是按插入顺序");
        assert_eq!((h[1].conn_id.as_str(), h[1].elapsed_ms, h[1].ok), ("dbx-a", 5, true));
    }

    /// 同一条 SQL 在不同连接、不同时间执行是不同的历史，不能被误当成重复。
    #[test]
    fn history_search_matches_wildcard_characters_literally() {
        // 搜索词里的 `%` `_` 原来是 LIKE 通配符：搜 `user_id` 会带出 `userXid`，搜 `100%` 会带出所有含 100 的语句
        let s = store();
        for (i, q) in ["select user_id from t", "select userXid from t", "update t set p = 100%", "update t set p = 1000", "select 'a\\b'", "select 'ab'"].iter().enumerate() {
            s.add_history(&hist("c", q, i as i64)).unwrap();
        }
        let find = |k: &str| s.history(k, 10).unwrap().into_iter().map(|h| h.sql).collect::<Vec<_>>();
        assert_eq!(find("user_id"), ["select user_id from t"]);
        assert_eq!(find("100%"), ["update t set p = 100%"]);
        assert_eq!(find("a\\b"), ["select 'a\\b'"]);
        assert_eq!(find("").len(), 6, "空搜索词仍然返回全部");
        assert_eq!(find("USERXID"), ["select userXid from t"], "仍然不分大小写");
    }

    #[test]
    fn history_dedup_distinguishes_connection_and_time() {
        let s = store();
        let batch = vec![hist("a", "select 1", 1), hist("b", "select 1", 1), hist("a", "select 1", 2)];
        assert_eq!(s.import_history(&batch).unwrap(), 3);
    }

    #[test]
    fn imported_snippets_are_deduplicated_by_name_and_sql() {
        let s = store();
        s.save_snippet("mine", "select 1").unwrap();
        let batch = vec![("mine".to_string(), "select 1".to_string()), ("mine".to_string(), "select 2".to_string()), ("other".to_string(), "select 1".to_string())];
        assert_eq!(s.import_snippets(&batch).unwrap(), 2, "同名同 SQL 的跳过，同名不同 SQL 的保留");
        assert_eq!(s.import_snippets(&batch).unwrap(), 0);
        assert_eq!(s.snippets().unwrap().len(), 3);
    }

    #[test]
    fn connections_keep_order_and_update_in_place() {
        let s = store();
        for id in ["a", "b", "c"] {
            s.save_connection(&ConnectionConfig::new(id, id, Engine::Sqlite)).unwrap();
        }
        let mut b = ConnectionConfig::new("b", "renamed", Engine::Sqlite);
        b.access = AccessMode::ReadOnly;
        s.save_connection(&b).unwrap();
        let l = s.list_connections().unwrap();
        assert_eq!(l.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a", "renamed", "c"]);
        assert_eq!(l[1].access, AccessMode::ReadOnly);
        s.delete_connection("a").unwrap();
        assert_eq!(s.list_connections().unwrap().len(), 2);
    }

    #[test]
    fn history_search_order_and_cap() {
        let s = store();
        for i in 0..(HISTORY_LIMIT + 10) {
            s.add_history(&HistoryItem { id: 0, conn_id: "a".into(), sql: format!("select {i}"), at_ms: i, elapsed_ms: 1, rows: 1, ok: true }).unwrap();
        }
        let all = s.history("", 100000).unwrap();
        assert_eq!(all.len() as i64, HISTORY_LIMIT);
        assert_eq!(all[0].sql, format!("select {}", HISTORY_LIMIT + 9)); // 最新在前
        assert_eq!(s.history("select 5009", 10).unwrap().len(), 1);
    }

    #[test]
    fn named_secrets_live_in_the_secret_store_not_the_database() {
        let s = store();
        s.set_secret("ai-api-key", "sk-123").unwrap();
        assert_eq!(s.secret("ai-api-key"), "sk-123");
        s.set_setting("ai_model", "gpt-x").unwrap();
        // 库里任何表都不应出现密钥
        let dump: String = s.db.query_row("select group_concat(k || '=' || v) from settings", [], |r| r.get(0)).unwrap();
        assert!(!dump.contains("sk-123"));
        s.set_secret("ai-api-key", "").unwrap(); // 置空 = 删除
        assert_eq!(s.secret("ai-api-key"), "");
    }

    #[test]
    fn snippets_and_settings() {
        let s = store();
        let id = s.save_snippet("计数", "select count(*) from t").unwrap();
        assert_eq!(s.snippets().unwrap()[0].name, "计数");
        s.delete_snippet(id).unwrap();
        assert!(s.snippets().unwrap().is_empty());
        assert_eq!(s.setting("lang"), None);
        s.set_setting("lang", "zh").unwrap();
        s.set_setting("lang", "en").unwrap();
        assert_eq!(s.setting("lang").as_deref(), Some("en"));
    }
}
