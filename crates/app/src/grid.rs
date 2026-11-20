//! 结果网格：TableDelegate 只持有 ResultBuffer，渲染只触及可见行（虚拟滚动由 gpui-kit 的 DataTable 负责）。

use core_db::{ResultBuffer, Value};
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use sqlkit::collayout::ColumnLayout;
use std::sync::mpsc::Sender;
use crate::worker::Event;
use gpui_kit::component::*;
use gpui_kit::{prelude::FluentBuilder as _, *};

pub struct GridDelegate {
    pub buffer: ResultBuffer,
    pub columns: Vec<Column>,
    pub numeric: Vec<bool>,
    pub types: Vec<String>,
    pub empty_text: SharedString,
    pub tab: u64,
    pub events: Option<Sender<Event>>,
    /// 列布局（隐藏 / 固定）。`columns`、`types`、缓冲区都按数据列序；`shown[i]` 是显示层第 i 列对应的数据列序
    pub layout: ColumnLayout,
    pub shown: Vec<usize>,
    /// 结果内搜索的命中（数据行, 数据列），按先行后列排序；`hit_set` 供渲染 O(1) 判断
    pub hits: Vec<(usize, usize)>,
    pub hit_set: std::collections::HashSet<(usize, usize)>,
    /// 当前选中的命中（`hits` 下标）
    pub hit_cur: Option<usize>,
}

impl GridDelegate {
    pub fn new(limit: usize, empty_text: SharedString, tab: u64, events: Sender<Event>) -> Self {
        Self { tab, events: Some(events), buffer: ResultBuffer::new(limit), columns: vec![], numeric: vec![], types: vec![], empty_text, layout: ColumnLayout::default(), shown: vec![], hits: vec![], hit_set: Default::default(), hit_cur: None }
    }

    pub fn reset(&mut self, limit: usize) {
        self.buffer = ResultBuffer::new(limit);
        self.columns.clear();
        self.numeric.clear();
        self.types.clear();
        self.shown.clear();
        self.set_hits(vec![], None);
    }

    pub fn set_hits(&mut self, hits: Vec<(usize, usize)>, cur: Option<usize>) {
        self.hit_set = hits.iter().copied().collect();
        self.hits = hits;
        self.hit_cur = cur;
    }

    pub fn set_layout(&mut self, layout: ColumnLayout) {
        self.layout = layout;
        self.recompute_shown();
    }

    fn recompute_shown(&mut self) {
        let names: Vec<String> = self.columns.iter().map(|c| c.name.to_string()).collect();
        self.shown = self.layout.visible_order(&names);
    }

    /// 首批数据到达后，按前 100 行 + 列名估算列宽（只看样本，不遍历全表）
    pub fn fit_from_sample(&mut self) {
        let n = self.buffer.len().min(100);
        for (ci, col) in self.columns.iter_mut().enumerate() {
            // 按显示宽度估（中文一个字算两格），不是按字符个数
            let ty = self.types.get(ci).map(|t| sqlkit::collayout::display_width(t)).unwrap_or(0);
            let mut chars = sqlkit::collayout::display_width(&col.name) + ty + 2;
            for r in 0..n {
                if let Some(v) = self.buffer.cell(r, ci) {
                    chars = chars.max(sqlkit::collayout::display_width(&v.display()).min(60));
                }
            }
            col.width = px((chars as f32 * 8.2 + 36.0).clamp(80.0, 460.0));
        }
    }

    pub fn set_columns(&mut self, cols: &[core_db::Column], order: &[(String, bool)]) {
        // 列宽按列名长度估算，不遍历数据（性能：TRD §3.2）
        self.columns = cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let w = ((sqlkit::collayout::display_width(&c.name) + sqlkit::collayout::display_width(&c.type_name) + 2) as f32 * 8.0 + 44.0).clamp(96.0, 320.0);
                {
                    let col = Column::new(format!("c{i}"), c.name.clone()).width(px(w)).resizable(true).sortable();
                    match order.iter().find(|(n, _)| *n == c.name) {
                        Some((_, true)) => col.descending(),
                        Some((_, false)) => col.ascending(),
                        None => col,
                    }
                }
            })
            .collect();
        self.types = cols.iter().map(|c| c.type_name.to_lowercase()).collect();
        self.recompute_shown();
        self.numeric = cols.iter().map(|c| matches!(c.type_name.to_lowercase().as_str(), "int" | "int2" | "int4" | "int8" | "integer" | "bigint" | "smallint" | "float4" | "float8" | "real" | "double" | "numeric" | "decimal" | "long" | "longlong" | "short" | "tiny" | "float" | "newdecimal")).collect();
    }
}

impl TableDelegate for GridDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.shown.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.buffer.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let data_ix = self.shown[col_ix];
        let c = self.columns[data_ix].clone();
        if self.layout.is_pinned(&c.name) { c.fixed_left() } else { c }
    }

    fn perform_sort(&mut self, col_ix: usize, sort: ColumnSort, _w: &mut Window, _cx: &mut Context<TableState<Self>>) {
        let dir = match sort {
            ColumnSort::Default => 0,
            ColumnSort::Ascending => 1,
            ColumnSort::Descending => 2,
        };
        if let Some(tx) = &self.events {
            let _ = tx.send(Event::Sort { tab: self.tab, col: self.shown.get(col_ix).copied().unwrap_or(col_ix), dir });
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _w: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let col_ix = self.shown.get(col_ix).copied().unwrap_or(col_ix);
        let theme = cx.theme();
        let v = self.buffer.cell(row_ix, col_ix);
        let right = matches!(v, Some(Value::Int(_) | Value::Float(_))) || self.numeric.get(col_ix).copied().unwrap_or(false);
        let base = div().size_full().flex().items_center().overflow_hidden().whitespace_nowrap().font_family(theme.mono_font_family.clone());
        let base = if right { base.justify_end() } else { base };
        let base = if self.hit_set.is_empty() || !self.hit_set.contains(&(row_ix, col_ix)) {
            base
        } else if self.hit_cur.and_then(|i| self.hits.get(i)) == Some(&(row_ix, col_ix)) {
            base.bg(theme.primary.opacity(0.45))
        } else {
            base.bg(theme.primary.opacity(0.18))
        };
        match v {
            None => base,
            Some(Value::Null) => base.text_color(theme.muted_foreground.opacity(0.6)).italic().child("NULL"),
            Some(Value::Bool(b)) => base.text_color(if *b { theme.success } else { theme.danger }).child(b.to_string()),
            Some(Value::Json(s)) => base.text_color(theme.warning).child(truncate(s)),
            Some(Value::Bytes(_)) => base.text_color(theme.muted_foreground).child(v.unwrap().display()),
            Some(other) => base.child(truncate(&other.display())),
        }
    }

    fn render_th(&mut self, col_ix: usize, _w: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let col_ix = self.shown.get(col_ix).copied().unwrap_or(col_ix);
        let theme = cx.theme();
        let name = self.columns[col_ix].name.clone();
        let ty = self.types.get(col_ix).cloned().unwrap_or_default();
        let right = self.numeric.get(col_ix).copied().unwrap_or(false);
        let h = div().size_full().flex().items_center().gap_1p5().overflow_hidden().whitespace_nowrap();
        let _ = right;
        h.child(div().font_weight(FontWeight::MEDIUM).text_color(theme.foreground).child(name))
            .when(!ty.is_empty(), |d| d.child(div().text_xs().font_family(crate::theme::MONO).text_color(theme.muted_foreground.opacity(0.75)).child(ty)))
    }

    fn render_empty(&mut self, _w: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_color(cx.theme().muted_foreground).child(self.empty_text.clone())
    }
}

/// 单元格只显示前 300 个字符，完整内容在行详情里看（避免超长文本拖慢排版）
fn truncate(s: &str) -> String {
    let mut it = s.char_indices().skip(300);
    match it.next() {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.replace('\n', "⏎"),
    }
}
