//! 结果网格：TableDelegate 只持有 ResultBuffer，渲染只触及可见行（虚拟滚动由 gpui-kit 的 DataTable 负责）。

use core_db::{ResultBuffer, Value};
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::*;
use gpui_kit::*;

pub struct GridDelegate {
    pub buffer: ResultBuffer,
    pub columns: Vec<Column>,
    pub numeric: Vec<bool>,
    pub empty_text: SharedString,
}

impl GridDelegate {
    pub fn new(limit: usize, empty_text: SharedString) -> Self {
        Self { buffer: ResultBuffer::new(limit), columns: vec![], numeric: vec![], empty_text }
    }

    pub fn reset(&mut self, limit: usize) {
        self.buffer = ResultBuffer::new(limit);
        self.columns.clear();
        self.numeric.clear();
    }

    pub fn set_columns(&mut self, cols: &[core_db::Column]) {
        // 列宽按列名长度估算，不遍历数据（性能：TRD §3.2）
        self.columns = cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let w = (c.name.chars().count() as f32 * 8.0 + 40.0).clamp(90.0, 280.0);
                Column::new(format!("c{i}"), c.name.clone()).width(px(w)).resizable(true).sortable()
            })
            .collect();
        self.numeric = cols.iter().map(|c| matches!(c.type_name.to_lowercase().as_str(), "int" | "int2" | "int4" | "int8" | "integer" | "bigint" | "smallint" | "float4" | "float8" | "real" | "double" | "numeric" | "decimal" | "long" | "longlong" | "short" | "tiny" | "float" | "newdecimal")).collect();
    }
}

impl TableDelegate for GridDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.buffer.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _w: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let theme = cx.theme();
        let v = self.buffer.cell(row_ix, col_ix);
        let right = matches!(v, Some(Value::Int(_) | Value::Float(_))) || self.numeric.get(col_ix).copied().unwrap_or(false);
        let base = div().size_full().flex().items_center().overflow_hidden().whitespace_nowrap().font_family(theme.mono_font_family.clone());
        let base = if right { base.justify_end() } else { base };
        match v {
            None => base,
            Some(Value::Null) => base.text_color(theme.muted_foreground.opacity(0.6)).italic().child("NULL"),
            Some(Value::Bool(b)) => base.text_color(if *b { theme.success } else { theme.danger }).child(b.to_string()),
            Some(Value::Json(s)) => base.text_color(theme.warning).child(truncate(s)),
            Some(Value::Bytes(_)) => base.text_color(theme.muted_foreground).child(v.unwrap().display()),
            Some(other) => base.child(truncate(&other.display())),
        }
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
