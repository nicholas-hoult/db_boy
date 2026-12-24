//! 侧栏搜索时按需补取表列表：判定「哪些 schema / 库还要发一次加载」。
//!
//! 背景：侧栏搜索只在已加载的层级里找，从没展开过的 schema 还没取过表列表，里面的表搜不到。
//! 做法（12-06 按推荐默认，用户可随时改）：只在搜索词非空时，对当前已连上的连接里
//! 「既没加载过、也不在加载中」的 schema 发一次加载；不在连接建立时预取全部。
//!
//! 为什么单独测：这一步错了在界面上要么是「搜不到没展开过的 schema 里的表」（该取的没取），
//! 要么是每敲一个字就把所有 schema 重新查一遍、连接的工作线程被排满，用户自己的 SQL 迟迟不执行（重复取）。
//! 判定和 GPUI 无关，放在这里才能在 Linux CI 上跑。

/// 一个可展开的顶层容器（schema 或库）及其加载状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaSlot<'a> {
    /// 所属连接 id
    pub conn: &'a str,
    /// schema / 库名
    pub name: &'a str,
    /// 表列表已经到手
    pub loaded: bool,
    /// 已经发过请求、结果还没回来（或者已被展开、展开时已经发过）
    pub requested: bool,
}

/// 返回要发起加载的 `(连接, schema)`，按输入顺序、去重。
///
/// `filter` 是侧栏搜索框的原文；判定「有没有在搜」与侧栏过滤一致：
/// 侧栏用 `to_lowercase()` 后判空、不做 trim，所以只有空格也算在搜（它确实会过滤树）。
pub fn schemas_to_prefetch<'a>(filter: &str, slots: &[SchemaSlot<'a>]) -> Vec<(&'a str, &'a str)> {
    if filter.to_lowercase().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(&'a str, &'a str)> = Vec::new();
    for s in slots {
        if s.loaded || s.requested {
            continue;
        }
        if out.iter().any(|&(c, n)| c == s.conn && n == s.name) {
            continue;
        }
        out.push((s.conn, s.name));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot<'a>(conn: &'a str, name: &'a str, loaded: bool, requested: bool) -> SchemaSlot<'a> {
        SchemaSlot { conn, name, loaded, requested }
    }

    #[test]
    fn empty_filter_fetches_nothing() {
        let slots = [slot("c1", "public", false, false), slot("c1", "sales", false, false)];
        assert!(schemas_to_prefetch("", &slots).is_empty());
    }

    #[test]
    fn only_unloaded_and_not_requested() {
        let slots = [
            slot("c1", "public", true, false),
            slot("c1", "sales", false, false),
            slot("c1", "hr", false, true),
            slot("c2", "main", false, false),
            slot("c2", "temp", true, true),
        ];
        assert_eq!(schemas_to_prefetch("ord", &slots), vec![("c1", "sales"), ("c2", "main")]);
    }

    #[test]
    fn repeated_calls_do_not_refetch_once_marked() {
        // 调用方把返回的 schema 记为 requested 后，再敲字不会再发
        let mut slots = vec![slot("c1", "a", false, false), slot("c1", "b", false, false)];
        let first: Vec<(String, String)> = schemas_to_prefetch("o", &slots).into_iter().map(|(c, n)| (c.to_string(), n.to_string())).collect();
        assert_eq!(first.len(), 2);
        for s in &mut slots {
            if first.iter().any(|(c, n)| c == s.conn && n == s.name) {
                s.requested = true;
            }
        }
        assert!(schemas_to_prefetch("or", &slots).is_empty());
        assert!(schemas_to_prefetch("ord", &slots).is_empty());
        // 结果回来后（loaded）也不会再发
        for s in &mut slots {
            s.requested = false;
            s.loaded = true;
        }
        assert!(schemas_to_prefetch("orde", &slots).is_empty());
    }

    #[test]
    fn duplicate_slots_in_one_call_are_merged() {
        let slots = [slot("c1", "sales", false, false), slot("c1", "sales", false, false), slot("c2", "sales", false, false)];
        assert_eq!(schemas_to_prefetch("x", &slots), vec![("c1", "sales"), ("c2", "sales")]);
    }

    #[test]
    fn case_and_whitespace_match_sidebar_filter() {
        // 侧栏：filter = 原文.to_lowercase()，非空即过滤（不 trim）
        let slots = [slot("c1", "sales", false, false)];
        assert_eq!(schemas_to_prefetch("ORDERS", &slots), schemas_to_prefetch("orders", &slots));
        assert_eq!(schemas_to_prefetch("ORDERS", &slots), vec![("c1", "sales")]);
        assert_eq!(schemas_to_prefetch(" ", &slots), vec![("c1", "sales")]);
        assert!(schemas_to_prefetch("", &slots).is_empty());
    }
}
