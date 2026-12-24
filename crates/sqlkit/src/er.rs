//! ER 图布局：把表排成网格、把外键解析成连线、算连线端点。纯函数，界面只负责画。
//!
//! 为什么单独测：布局错了表现为表框互相重叠、连线指向不存在的表（崩溃或乱线）、
//! 自引用外键连成一条看不见的零长度线。

use crate::diff::TableDef;

pub const BOX_W: f32 = 230.0;
pub const HEADER_H: f32 = 32.0;
pub const ROW_H: f32 = 22.0;
pub const GAP_X: f32 = 90.0;
pub const GAP_Y: f32 = 56.0;
pub const PAD: f32 = 32.0;
/// 一张表最多画多少列（超出的折叠成「… 还有 n 列」）
pub const MAX_ROWS: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub table: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// 画出的列数（≤ MAX_ROWS）
    pub rows: usize,
    pub hidden: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    /// 外键起点在 from 表里的列下标（已限制在可见行内）
    pub from_row: usize,
}

pub fn layout(tables: &[TableDef]) -> (Vec<Node>, Vec<Edge>, (f32, f32)) {
    let n = tables.len();
    let cols = ((n as f32).sqrt().ceil() as usize).max(1);
    let heights: Vec<(usize, usize, f32)> = tables
        .iter()
        .map(|t| {
            let rows = t.columns.len().min(MAX_ROWS);
            let hidden = t.columns.len() - rows;
            (rows, hidden, HEADER_H + ROW_H * (rows + usize::from(hidden > 0)) as f32 + 6.0)
        })
        .collect();
    let mut nodes = vec![];
    let (mut y, mut width) = (PAD, 0f32);
    for (r, chunk) in heights.chunks(cols).enumerate() {
        let row_h = chunk.iter().map(|h| h.2).fold(0f32, f32::max);
        for (c, (rows, hidden, h)) in chunk.iter().enumerate() {
            let x = PAD + c as f32 * (BOX_W + GAP_X);
            nodes.push(Node { table: r * cols + c, x, y, w: BOX_W, h: *h, rows: *rows, hidden: *hidden });
            width = width.max(x + BOX_W);
        }
        y += row_h + GAP_Y;
    }
    let mut edges = vec![];
    for (i, t) in tables.iter().enumerate() {
        for fk in &t.foreign_keys {
            let Some(j) = tables.iter().position(|o| o.name == fk.ref_table) else { continue };
            let first = fk.columns.first().and_then(|c| t.columns.iter().position(|x| &x.name == c)).unwrap_or(0);
            edges.push(Edge { from: i, to: j, from_row: first.min(MAX_ROWS.saturating_sub(1)) });
        }
    }
    (nodes, edges, (width + PAD, (y - GAP_Y).max(0.0) + PAD))
}

/// 连线两端：((x1, y1), (x2, y2))，以及起点在表的哪一侧（true = 右侧）。
pub fn anchors(nodes: &[Node], e: &Edge) -> ((f32, f32), (f32, f32), bool) {
    let (a, b) = (&nodes[e.from], &nodes[e.to]);
    let y1 = a.y + HEADER_H + ROW_H * (e.from_row as f32 + 0.5);
    let y2 = b.y + HEADER_H / 2.0;
    if a.x < b.x {
        ((a.x + a.w, y1), (b.x, y2), true)
    } else if a.x > b.x {
        ((a.x, y1), (b.x + b.w, y2), false)
    } else {
        // 同一列（含自引用）：从右侧出、右侧入，画成向外的弧
        ((a.x + a.w, y1), (b.x + b.w, y2), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{ColumnDef, ForeignKey};

    fn t(name: &str, ncols: usize) -> TableDef {
        TableDef { name: name.into(), columns: (0..ncols).map(|i| ColumnDef { name: format!("c{i}"), type_name: "int".into(), nullable: true, default: None, pk: i == 0, extra: None }).collect(), indexes: vec![], foreign_keys: vec![], native_ddl: None }
    }

    fn overlaps(a: &Node, b: &Node) -> bool {
        a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
    }

    #[test]
    fn boxes_never_overlap_and_fit_in_canvas() {
        let tables: Vec<TableDef> = (0..11).map(|i| t(&format!("t{i}"), (i * 3) % 17 + 1)).collect();
        let (nodes, _, (w, h)) = layout(&tables);
        assert_eq!(nodes.len(), 11);
        for (i, a) in nodes.iter().enumerate() {
            assert!(a.x + a.w <= w && a.y + a.h <= h, "框超出画布");
            for b in &nodes[i + 1..] {
                assert!(!overlaps(a, b), "表框重叠：{} 和 {}", a.table, b.table);
            }
        }
    }

    #[test]
    fn many_columns_are_folded() {
        let (nodes, _, _) = layout(&[t("wide", 40)]);
        assert_eq!((nodes[0].rows, nodes[0].hidden), (MAX_ROWS, 40 - MAX_ROWS));
        assert!(nodes[0].h > HEADER_H + ROW_H * MAX_ROWS as f32, "要多留一行放「还有 n 列」");
    }

    #[test]
    fn edges_resolve_by_name_and_skip_unknown_targets() {
        let mut a = t("orders", 3);
        a.foreign_keys.push(ForeignKey { columns: vec!["c2".into()], ref_table: "customers".into(), ref_columns: vec!["c0".into()] });
        a.foreign_keys.push(ForeignKey { columns: vec!["c1".into()], ref_table: "ghost".into(), ref_columns: vec!["x".into()] });
        let (_, edges, _) = layout(&[a, t("customers", 2)]);
        assert_eq!(edges, vec![Edge { from: 0, to: 1, from_row: 2 }]);
    }

    #[test]
    fn anchors_pick_facing_sides() {
        let mut a = t("a", 3);
        a.foreign_keys.push(ForeignKey { columns: vec!["c1".into()], ref_table: "b".into(), ref_columns: vec!["c0".into()] });
        let tables = vec![a, t("b", 2)];
        let (nodes, edges, _) = layout(&tables);
        // a 在左，b 在右：从 a 的右边出，进 b 的左边
        let ((x1, y1), (x2, y2), right) = anchors(&nodes, &edges[0]);
        assert!(right);
        assert_eq!(x1, nodes[0].x + nodes[0].w);
        assert_eq!(x2, nodes[1].x);
        assert_eq!(y1, nodes[0].y + HEADER_H + ROW_H * 1.5);
        assert_eq!(y2, nodes[1].y + HEADER_H / 2.0);
    }

    #[test]
    fn self_reference_is_not_zero_length() {
        let mut a = t("tree", 3);
        a.foreign_keys.push(ForeignKey { columns: vec!["c1".into()], ref_table: "tree".into(), ref_columns: vec!["c0".into()] });
        let (nodes, edges, _) = layout(&[a]);
        let ((x1, y1), (x2, y2), _) = anchors(&nodes, &edges[0]);
        assert!(x1 == x2 && y1 != y2, "自引用的两端在同一侧，高度不同，不会是一个点");
    }

    #[test]
    fn empty_schema_is_fine() {
        let (nodes, edges, (w, h)) = layout(&[]);
        assert!(nodes.is_empty() && edges.is_empty());
        assert!(w >= 0.0 && h >= 0.0);
    }
}
