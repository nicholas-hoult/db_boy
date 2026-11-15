//! 结果网格的列布局：隐藏哪些列、把哪些列固定在左侧，以及它们的持久化。
//!
//! 为什么单独测：网格里的列序号会和数据缓冲区的列序号错位——隐藏一列后，
//! 显示层的第 2 列可能是数据里的第 3 列。映射错了，UI 上就是"表头写着 name，下面却是 email 的值"，
//! 排序、复制、编辑还会作用到另一列。隐藏光所有列、坏掉的持久化内容也不能让网格变空白或崩溃。

/// 用户对一份结果（同一连接 + 同一条查询）的列布局偏好
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnLayout {
    pub hidden: Vec<String>,
    pub pinned: Vec<String>,
}

impl ColumnLayout {
    pub fn is_default(&self) -> bool {
        self.hidden.is_empty() && self.pinned.is_empty()
    }

    pub fn is_hidden(&self, name: &str) -> bool {
        self.hidden.iter().any(|h| h == name)
    }

    pub fn is_pinned(&self, name: &str) -> bool {
        self.pinned.iter().any(|p| p == name)
    }

    /// 切换隐藏。要隐藏的是最后一个可见列时拒绝（返回 false），否则网格会变成空白
    pub fn toggle_hidden(&mut self, name: &str, all: &[String]) -> bool {
        if self.is_hidden(name) {
            self.hidden.retain(|h| h != name);
            return true;
        }
        let remaining = all.iter().filter(|c| !self.is_hidden(c) && c.as_str() != name).count();
        if remaining == 0 {
            return false;
        }
        self.hidden.push(name.to_string());
        true
    }

    pub fn toggle_pinned(&mut self, name: &str) {
        if self.is_pinned(name) {
            self.pinned.retain(|p| p != name);
        } else {
            self.pinned.push(name.to_string());
        }
    }

    pub fn show_all(&mut self) {
        self.hidden.clear();
    }

    /// 显示顺序：固定列在前（按原列序），其余按原列序；隐藏的列不出现。
    /// 返回的是"数据里的列序号"，下标 i 就是显示层的第 i 列。
    pub fn visible_order(&self, names: &[String]) -> Vec<usize> {
        let shown = |i: &usize| !self.is_hidden(&names[*i]);
        let mut order: Vec<usize> = (0..names.len()).filter(|i| shown(i) && self.is_pinned(&names[*i])).collect();
        order.extend((0..names.len()).filter(|i| shown(i) && !self.is_pinned(&names[*i])));
        order
    }

    pub fn encode(&self) -> String {
        serde_json::json!({ "hidden": self.hidden, "pinned": self.pinned }).to_string()
    }

    /// 解析持久化的内容；坏数据一律当作默认布局，不报错（偏好丢了不该影响使用）
    pub fn decode(s: &str) -> Self {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else { return Self::default() };
        let list = |k: &str| v.get(k).and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        Self { hidden: list("hidden"), pinned: list("pinned") }
    }
}

/// 持久化键：连接 + 查询文本。同一条 `SELECT * FROM t` 在同一连接下总是同一份布局
pub fn storage_key(conn: &str, sql: &str) -> String {
    // FNV-1a：稳定（std 的 DefaultHasher 不保证跨版本稳定），键要能跨启动、跨升级
    let norm: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut h: u64 = 0xcbf29ce484222325;
    for b in norm.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("cols:{conn}:{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn default_layout_shows_every_column_in_order() {
        let l = ColumnLayout::default();
        assert_eq!(l.visible_order(&names(&["id", "name", "email"])), vec![0, 1, 2]);
    }

    #[test]
    fn hidden_columns_are_skipped_and_indexes_point_at_the_data() {
        let mut l = ColumnLayout::default();
        let all = names(&["id", "name", "email"]);
        assert!(l.toggle_hidden("name", &all));
        // 显示层第 1 列是数据里的第 2 列（email），不是第 1 列
        assert_eq!(l.visible_order(&all), vec![0, 2]);
    }

    #[test]
    fn pinned_columns_move_to_the_front_keeping_original_order() {
        let mut l = ColumnLayout::default();
        let all = names(&["id", "name", "email", "age"]);
        l.toggle_pinned("age");
        l.toggle_pinned("name");
        assert_eq!(l.visible_order(&all), vec![1, 3, 0, 2]);
    }

    #[test]
    fn hidden_wins_over_pinned() {
        let mut l = ColumnLayout::default();
        let all = names(&["id", "name"]);
        l.toggle_pinned("name");
        l.toggle_hidden("name", &all);
        assert_eq!(l.visible_order(&all), vec![0]);
    }

    #[test]
    fn cannot_hide_the_last_visible_column() {
        let mut l = ColumnLayout::default();
        let all = names(&["a", "b"]);
        assert!(l.toggle_hidden("a", &all));
        assert!(!l.toggle_hidden("b", &all), "隐藏最后一列会让网格空白");
        assert_eq!(l.visible_order(&all), vec![1]);
        // 取消隐藏总是允许
        assert!(l.toggle_hidden("a", &all));
        assert_eq!(l.visible_order(&all), vec![0, 1]);
    }

    #[test]
    fn toggle_pinned_twice_unpins() {
        let mut l = ColumnLayout::default();
        l.toggle_pinned("x");
        assert!(l.is_pinned("x"));
        l.toggle_pinned("x");
        assert!(l.is_default());
    }

    #[test]
    fn show_all_clears_hidden_but_keeps_pinned() {
        let mut l = ColumnLayout::default();
        let all = names(&["a", "b", "c"]);
        l.toggle_hidden("a", &all);
        l.toggle_pinned("c");
        l.show_all();
        assert!(l.hidden.is_empty());
        assert!(l.is_pinned("c"));
    }

    #[test]
    fn layout_naming_a_column_that_no_longer_exists_is_harmless() {
        // 表结构变了，旧偏好里的列已不存在：不能 panic，也不能把别的列隐藏
        let l = ColumnLayout { hidden: names(&["gone"]), pinned: names(&["also_gone"]) };
        assert_eq!(l.visible_order(&names(&["id", "name"])), vec![0, 1]);
    }

    #[test]
    fn encode_decode_round_trip() {
        let l = ColumnLayout { hidden: names(&["a", "名字"]), pinned: names(&["id"]) };
        assert_eq!(ColumnLayout::decode(&l.encode()), l);
    }

    #[test]
    fn decode_tolerates_garbage() {
        assert_eq!(ColumnLayout::decode(""), ColumnLayout::default());
        assert_eq!(ColumnLayout::decode("not json"), ColumnLayout::default());
        assert_eq!(ColumnLayout::decode("[1,2]"), ColumnLayout::default());
        assert_eq!(ColumnLayout::decode(r#"{"hidden":"x","pinned":[1,"a"]}"#), ColumnLayout { hidden: vec![], pinned: names(&["a"]) });
    }

    #[test]
    fn storage_key_ignores_whitespace_but_not_connection_or_text() {
        let a = storage_key("c1", "SELECT  *\nFROM t");
        assert_eq!(a, storage_key("c1", "SELECT * FROM t"));
        assert_ne!(a, storage_key("c2", "SELECT * FROM t"));
        assert_ne!(a, storage_key("c1", "SELECT * FROM u"));
    }
}
