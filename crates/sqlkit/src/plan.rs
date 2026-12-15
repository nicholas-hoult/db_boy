//! 执行计划解析：把各引擎 EXPLAIN 的输出还原成带层级的节点列表（#1 Explain 可视化）。
//!
//! 为什么单独测：计划是按缩进 / parent 编号表达的树，缩进算错一层，界面上就是
//! 子节点挂到别的父节点下，看计划的人会得出错误的结论。成本要换算成"自身成本"
//! （总成本减去子节点总成本），否则最顶层永远是最贵的，高亮毫无意义。
//! 无 IO，无 UI 依赖。

/// 计划里的一个节点。`depth` 0 为根。
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub depth: usize,
    /// 算子名，如 `Seq Scan on t`、`SCAN t`
    pub label: String,
    /// 标题后面的括号信息，如 `(cost=0.00..5.00 rows=100 width=4)`
    pub meta: String,
    /// Filter / Sort Key 之类的附加行
    pub detail: Vec<String>,
    /// 总成本（含子节点），只有 PG 有
    pub cost: Option<f64>,
    /// 估计行数
    pub rows: Option<f64>,
    /// 没走索引的全表扫描
    pub full_scan: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub nodes: Vec<PlanNode>,
    /// 缩进为 0 的收尾行，如 `Planning Time: 0.1 ms`
    pub footer: Vec<String>,
}

fn node(depth: usize, label: &str) -> PlanNode {
    PlanNode { depth, label: label.to_string(), meta: String::new(), detail: Vec::new(), cost: None, rows: None, full_scan: false }
}

/// PostgreSQL 文本格式（每行一个 `QUERY PLAN` 单元格）。
pub fn parse_pg(lines: &[String]) -> Plan {
    let mut plan = Plan::default();
    // 已打开的 `->` 节点的缩进，用来数当前行嵌套了几层；不依赖固定的 6 格步长
    let mut stack: Vec<usize> = Vec::new();
    for raw in lines {
        if raw.trim().is_empty() {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        let text = raw.trim();
        if let Some(rest) = text.strip_prefix("->") {
            while stack.last().is_some_and(|&top| top >= indent) {
                stack.pop();
            }
            let depth = stack.len() + 1;
            stack.push(indent);
            plan.nodes.push(pg_node(depth, rest.trim()));
        } else if plan.nodes.is_empty() {
            plan.nodes.push(pg_node(0, text));
        } else if indent == 0 {
            plan.footer.push(text.to_string());
        } else if !plan.footer.is_empty() {
            // 收尾部分的缩进行（`JIT:` 下面的 `Functions: 3` / `Options: …`）属于收尾，不能挂到最后一个计划节点上
            plan.footer.push(format!("  {text}"));
        } else if let Some(last) = plan.nodes.last_mut() {
            last.detail.push(text.to_string());
        }
    }
    plan
}

fn pg_node(depth: usize, text: &str) -> PlanNode {
    let (label, meta) = match text.find("(cost=") {
        Some(p) => (text[..p].trim(), text[p..].trim()),
        None => (text, ""),
    };
    let mut n = node(depth, label);
    n.meta = meta.to_string();
    if let Some(rest) = meta.strip_prefix("(cost=") {
        // "0.00..5.00 rows=100 width=4)"
        if let Some((_, after)) = rest.split_once("..") {
            n.cost = after.split(|c: char| c.is_whitespace() || c == ')').next().and_then(|s| s.parse().ok());
        }
        if let Some((_, after)) = rest.split_once("rows=") {
            n.rows = after.split(|c: char| !(c.is_ascii_digit() || c == '.')).next().and_then(|s| s.parse().ok());
        }
    }
    n.full_scan = label.starts_with("Seq Scan") || label.starts_with("Parallel Seq Scan");
    n
}

/// SQLite `EXPLAIN QUERY PLAN`：(id, parent, detail)，按 parent 还原树（先序）。
pub fn parse_sqlite(rows: &[(i64, i64, String)]) -> Plan {
    let mut plan = Plan::default();
    // 孤儿（parent 不存在）当根；同级保持原始顺序
    let ids: std::collections::HashSet<i64> = rows.iter().map(|r| r.0).collect();
    fn walk(rows: &[(i64, i64, String)], ids: &std::collections::HashSet<i64>, parent: Option<i64>, depth: usize, out: &mut Vec<PlanNode>) {
        for (id, p, detail) in rows {
            let is_child = match parent {
                Some(pid) => *p == pid,
                None => !ids.contains(p) || p == id,
            };
            if !is_child || (parent.is_some() && id == p) {
                continue;
            }
            let mut n = node(depth, detail);
            n.full_scan = sqlite_full_scan(detail);
            out.push(n);
            walk(rows, ids, Some(*id), depth + 1, out);
        }
    }
    walk(rows, &ids, None, 0, &mut plan.nodes);
    plan
}

fn sqlite_full_scan(detail: &str) -> bool {
    let d = detail.trim();
    let Some(rest) = d.strip_prefix("SCAN") else { return false };
    if rest.contains("CONSTANT ROW") {
        return false;
    }
    // SCAN t USING INDEX … 是扫索引，不算没走索引
    !rest.contains(" USING ")
}

/// MySQL 表格式 EXPLAIN：每行一个节点，没有层级。
pub fn parse_mysql(columns: &[String], rows: &[Vec<String>]) -> Plan {
    let col = |name: &str| columns.iter().position(|c| c.eq_ignore_ascii_case(name));
    let (c_table, c_type, c_key, c_rows, c_extra, c_sel) = (col("table"), col("type"), col("key"), col("rows"), col("extra"), col("select_type"));
    let get = |row: &Vec<String>, ix: Option<usize>| -> Option<String> {
        ix.and_then(|i| row.get(i)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && s != "NULL")
    };
    let mut plan = Plan::default();
    for row in rows {
        let table = get(row, c_table).or_else(|| get(row, c_sel)).unwrap_or_default();
        let ty = get(row, c_type);
        let label = match &ty {
            Some(t) => format!("{table} · {t}"),
            None => table,
        };
        let mut n = node(0, &label);
        n.rows = get(row, c_rows).and_then(|s| s.parse().ok());
        n.full_scan = ty.as_deref() == Some("ALL");
        if let Some(k) = get(row, c_key) {
            n.detail.push(format!("key: {k}"));
        }
        if let Some(e) = get(row, c_extra) {
            n.detail.push(e);
        }
        plan.nodes.push(n);
    }
    plan
}

/// 按缩进表达层级的纯文本计划（ClickHouse：每级两个空格）。
pub fn parse_indented(lines: &[String]) -> Plan {
    let mut plan = Plan::default();
    for raw in lines {
        if raw.trim().is_empty() {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        plan.nodes.push(node(indent / 2, raw.trim()));
    }
    plan
}

/// 每个节点的自身成本 = 总成本 − 直接子节点总成本（不小于 0）。没有成本的节点是 None。
pub fn self_costs(nodes: &[PlanNode]) -> Vec<Option<f64>> {
    nodes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let total = n.cost?;
            let mut children = 0.0;
            for m in &nodes[i + 1..] {
                if m.depth <= n.depth {
                    break;
                }
                if m.depth == n.depth + 1 {
                    children += m.cost.unwrap_or(0.0);
                }
            }
            Some((total - children).max(0.0))
        })
        .collect()
}

/// 自身成本最高的节点下标；成本不足两个或全为 0 时没有"最贵"可言。
pub fn hottest(nodes: &[PlanNode]) -> Option<usize> {
    let costs = self_costs(nodes);
    if costs.iter().flatten().count() < 2 {
        return None;
    }
    let mut best: Option<(usize, f64)> = None;
    for (i, c) in costs.iter().enumerate() {
        if let Some(c) = c {
            if *c > 0.0 && best.is_none_or(|(_, b)| *c > b) {
                best = Some((i, *c));
            }
        }
    }
    best.map(|b| b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(|l| l.to_string()).collect()
    }

    const PG: &str = "Limit  (cost=0.00..1.50 rows=10 width=4)
  ->  Sort  (cost=10.00..12.00 rows=100 width=4)
        Sort Key: a
        ->  Seq Scan on t  (cost=0.00..5.00 rows=100 width=4)
              Filter: (a > 1)
Planning Time: 0.1 ms";

    #[test]
    fn pg_levels_follow_arrows() {
        let p = parse_pg(&lines(PG));
        let shape: Vec<(usize, &str)> = p.nodes.iter().map(|n| (n.depth, n.label.as_str())).collect();
        assert_eq!(shape, vec![(0, "Limit"), (1, "Sort"), (2, "Seq Scan on t")]);
    }

    #[test]
    fn pg_cost_and_rows_use_total_cost() {
        let p = parse_pg(&lines(PG));
        assert_eq!(p.nodes[1].cost, Some(12.0));
        assert_eq!(p.nodes[1].rows, Some(100.0));
        assert_eq!(p.nodes[1].meta, "(cost=10.00..12.00 rows=100 width=4)");
    }

    #[test]
    fn pg_detail_lines_attach_to_their_node_and_footer_is_separate() {
        let p = parse_pg(&lines(PG));
        assert_eq!(p.nodes[1].detail, vec!["Sort Key: a"]);
        assert_eq!(p.nodes[2].detail, vec!["Filter: (a > 1)"]);
        assert_eq!(p.footer, vec!["Planning Time: 0.1 ms"]);
    }

    #[test]
    fn pg_seq_scan_is_full_scan_index_scan_is_not() {
        let p = parse_pg(&lines("Nested Loop  (cost=0.00..9.00 rows=1 width=4)\n  ->  Seq Scan on a  (cost=0.00..1.00 rows=1 width=4)\n  ->  Index Scan using i on b  (cost=0.00..8.00 rows=1 width=4)"));
        assert!(!p.nodes[0].full_scan);
        assert!(p.nodes[1].full_scan);
        assert!(!p.nodes[2].full_scan);
        // 两个兄弟都是 depth 1
        assert_eq!((p.nodes[1].depth, p.nodes[2].depth), (1, 1));
    }

    #[test]
    fn pg_sibling_after_deep_branch_pops_back() {
        let p = parse_pg(&lines("A  (cost=0.00..9.00 rows=1 width=4)\n  ->  B  (cost=0.00..4.00 rows=1 width=4)\n        ->  C  (cost=0.00..3.00 rows=1 width=4)\n  ->  D  (cost=0.00..4.00 rows=1 width=4)"));
        let d: Vec<usize> = p.nodes.iter().map(|n| n.depth).collect();
        assert_eq!(d, vec![0, 1, 2, 1]);
    }

    #[test]
    fn pg_node_without_cost_keeps_whole_text_as_label() {
        let p = parse_pg(&lines("Result"));
        assert_eq!(p.nodes[0].label, "Result");
        assert_eq!(p.nodes[0].cost, None);
    }

    #[test]
    fn sqlite_tree_is_rebuilt_from_parent_ids() {
        let rows = vec![(2, 0, "SCAN a".to_string()), (3, 2, "SEARCH b USING INDEX ib (id=?)".to_string()), (7, 0, "USE TEMP B-TREE FOR ORDER BY".to_string())];
        let p = parse_sqlite(&rows);
        let shape: Vec<(usize, &str)> = p.nodes.iter().map(|n| (n.depth, n.label.as_str())).collect();
        assert_eq!(shape, vec![(0, "SCAN a"), (1, "SEARCH b USING INDEX ib (id=?)"), (0, "USE TEMP B-TREE FOR ORDER BY")]);
    }

    #[test]
    fn sqlite_orphan_parent_becomes_root() {
        let p = parse_sqlite(&[(5, 99, "SCAN t".to_string())]);
        assert_eq!(p.nodes.len(), 1);
        assert_eq!(p.nodes[0].depth, 0);
    }

    #[test]
    fn sqlite_full_scan_only_when_no_index_used() {
        assert!(sqlite_full_scan("SCAN t"));
        assert!(sqlite_full_scan("SCAN TABLE t"));
        assert!(!sqlite_full_scan("SCAN t USING INDEX i"));
        assert!(!sqlite_full_scan("SCAN t USING COVERING INDEX i"));
        assert!(!sqlite_full_scan("SCAN CONSTANT ROW"));
        assert!(!sqlite_full_scan("SEARCH t USING INTEGER PRIMARY KEY (rowid=?)"));
    }

    #[test]
    fn mysql_rows_become_flat_nodes_and_all_is_full_scan() {
        let cols: Vec<String> = ["id", "select_type", "table", "type", "possible_keys", "key", "key_len", "ref", "rows", "Extra"].iter().map(|s| s.to_string()).collect();
        let row = |t: &str, ty: &str, key: &str, rows: &str, extra: &str| -> Vec<String> {
            ["1", "SIMPLE", t, ty, "NULL", key, "NULL", "NULL", rows, extra].iter().map(|s| s.to_string()).collect()
        };
        let p = parse_mysql(&cols, &[row("a", "ALL", "NULL", "1000", "Using where"), row("b", "ref", "ib", "3", "NULL")]);
        assert_eq!(p.nodes.len(), 2);
        assert_eq!(p.nodes[0].label, "a · ALL");
        assert!(p.nodes[0].full_scan);
        assert_eq!(p.nodes[0].rows, Some(1000.0));
        assert_eq!(p.nodes[0].detail, vec!["Using where"]);
        assert!(!p.nodes[1].full_scan);
        assert_eq!(p.nodes[1].detail, vec!["key: ib"]);
    }

    #[test]
    fn indented_uses_two_spaces_per_level() {
        let p = parse_indented(&lines("Expression (Projection)\n  Filter\n    ReadFromMergeTree (t)\n  Other"));
        let d: Vec<usize> = p.nodes.iter().map(|n| n.depth).collect();
        assert_eq!(d, vec![0, 1, 2, 1]);
    }

    #[test]
    fn self_cost_subtracts_direct_children_only() {
        let p = parse_pg(&lines("A  (cost=0.00..100.00 rows=1 width=4)\n  ->  B  (cost=0.00..90.00 rows=1 width=4)\n        ->  C  (cost=0.00..80.00 rows=1 width=4)"));
        assert_eq!(self_costs(&p.nodes), vec![Some(10.0), Some(10.0), Some(80.0)]);
    }

    #[test]
    fn self_cost_never_negative() {
        // 估计误差下子节点之和可能超过父节点
        let p = parse_pg(&lines("A  (cost=0.00..5.00 rows=1 width=4)\n  ->  B  (cost=0.00..3.00 rows=1 width=4)\n  ->  C  (cost=0.00..3.00 rows=1 width=4)"));
        assert_eq!(self_costs(&p.nodes)[0], Some(0.0));
    }

    #[test]
    fn hottest_picks_highest_self_cost_not_the_root() {
        let p = parse_pg(&lines("A  (cost=0.00..100.00 rows=1 width=4)\n  ->  B  (cost=0.00..90.00 rows=1 width=4)\n        ->  C  (cost=0.00..80.00 rows=1 width=4)"));
        assert_eq!(hottest(&p.nodes), Some(2));
    }

    #[test]
    fn hottest_is_none_without_costs() {
        assert_eq!(hottest(&parse_sqlite(&[(1, 0, "SCAN t".to_string()), (2, 0, "SCAN u".to_string())]).nodes), None);
        assert_eq!(hottest(&parse_pg(&lines("A  (cost=0.00..1.00 rows=1 width=4)")).nodes), None);
    }
    #[test]
    fn indented_lines_after_the_footer_stay_in_the_footer() {
        // 开了 JIT 的真实 EXPLAIN ANALYZE：`JIT:` 下面缩进的几行属于收尾，原来被当成最后一个节点的附加行
        let lines: Vec<String> = [
            "Seq Scan on t  (cost=0.00..5.00 rows=100 width=4) (actual time=0.01..0.05 rows=100 loops=1)",
            "Planning Time: 0.1 ms",
            "JIT:",
            "  Functions: 3",
            "  Options: Inlining false, Optimization false",
            "Execution Time: 12.3 ms",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let p = parse_pg(&lines);
        assert_eq!(p.nodes.len(), 1);
        assert!(p.nodes[0].detail.is_empty(), "{:?}", p.nodes[0].detail);
        assert_eq!(p.footer, ["Planning Time: 0.1 ms", "JIT:", "  Functions: 3", "  Options: Inlining false, Optimization false", "Execution Time: 12.3 ms"]);
    }
}
