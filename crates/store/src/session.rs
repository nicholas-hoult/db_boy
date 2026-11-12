//! 会话恢复：把打开的标签页（标题、连接、SQL）存起来，下次启动还原。
//!
//! 为什么单独测：这份数据在每次启动时读取。解析不了的脏数据必须安静地当作"没有会话"，
//! 绝不能让应用起不来；SQL 过长/标签过多要有上限，否则启动会被拖慢。

use serde::{Deserialize, Serialize};

pub const MAX_TABS: usize = 30;
pub const MAX_SQL_BYTES: usize = 200 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTab {
    pub title: String,
    pub conn: Option<String>,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Session {
    pub tabs: Vec<SessionTab>,
    pub active: usize,
}

fn clip(mut s: String) -> String {
    if s.len() > MAX_SQL_BYTES {
        let mut cut = MAX_SQL_BYTES;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

pub fn encode(s: &Session) -> String {
    let mut s = s.clone();
    s.tabs.truncate(MAX_TABS);
    for t in &mut s.tabs {
        t.sql = clip(std::mem::take(&mut t.sql));
    }
    s.active = s.active.min(s.tabs.len().saturating_sub(1));
    serde_json::to_string(&s).unwrap_or_default()
}

/// 解析失败返回空会话，不报错。
pub fn decode(json: &str) -> Session {
    let mut s: Session = serde_json::from_str(json).unwrap_or_default();
    s.tabs.truncate(MAX_TABS);
    for t in &mut s.tabs {
        t.sql = clip(std::mem::take(&mut t.sql));
    }
    s.active = s.active.min(s.tabs.len().saturating_sub(1));
    s
}

/// 是否只有一个空标签（这种会话没必要存/恢复）
pub fn is_trivial(s: &Session) -> bool {
    s.tabs.iter().all(|t| t.sql.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(sql: &str) -> SessionTab {
        SessionTab { title: "新建查询 1".into(), conn: Some("c1".into()), sql: sql.into() }
    }

    #[test]
    fn round_trips_including_unicode_and_newlines() {
        let s = Session { tabs: vec![tab("SELECT '中文';\n-- 注释"), SessionTab { title: "DDL x".into(), conn: None, sql: "x".into() }], active: 1 };
        assert_eq!(decode(&encode(&s)), s);
    }

    #[test]
    fn garbage_or_empty_input_is_an_empty_session() {
        for bad in ["", "not json", "{\"tabs\": 5}", "[]", "null"] {
            assert_eq!(decode(bad), Session::default(), "{bad}");
        }
    }

    #[test]
    fn limits_tab_count_and_sql_size_and_clamps_active() {
        let many = Session { tabs: (0..100).map(|i| tab(&format!("select {i}"))).collect(), active: 99 };
        let d = decode(&encode(&many));
        assert_eq!(d.tabs.len(), MAX_TABS);
        assert_eq!(d.active, MAX_TABS - 1);
        let huge = Session { tabs: vec![tab(&"中".repeat(200_000))], active: 0 };
        let d = decode(&encode(&huge));
        assert!(d.tabs[0].sql.len() <= MAX_SQL_BYTES);
        assert!(d.tabs[0].sql.chars().all(|c| c == '中'), "截断必须落在字符边界上，不能产生乱码");
    }

    #[test]
    fn trivial_sessions_are_detected() {
        assert!(is_trivial(&Session { tabs: vec![tab("  \n")], active: 0 }));
        assert!(is_trivial(&Session::default()));
        assert!(!is_trivial(&Session { tabs: vec![tab(""), tab("select 1")], active: 0 }));
    }
}
