//! 批量设置：在「列」弹窗里点某列的替换图标，把当前结果里所有行的这一列统一改成一个值。
//! 语句 = `UPDATE 表 SET 列 = 值 WHERE (基础查询自己的条件) AND (过滤框里的条件)`，弹窗里实时预览，确认后执行。
//! 范围计算、拒绝规则（带 LIMIT / 别名 / 没有任何条件 / 过滤框含分号注释）在 sqlkit::bulk（纯函数，已单测）。

use sqlkit::bulk::{self, BulkError};
use sqlkit::dml::Lit;

use super::*;

pub(super) struct BulkState {
    pub tab: u64,
    pub column: String,
    /// 这一列第一行的值，用来推断输入的文字该当数字还是文本
    pub hint: core_db::Value,
    pub value: Entity<InputState>,
    pub null: bool,
    pub table_sql: String,
    pub dialect: sqlkit::Dialect,
    /// 基础查询自己的 WHERE（或不能批量更新的原因）
    pub base: Result<Option<String>, BulkError>,
    pub loaded: usize,
    pub truncated: bool,
    pub _sub: Subscription,
}

fn err_key(e: BulkError) -> &'static str {
    match e {
        BulkError::Limited => "bulk.err_limited",
        BulkError::Alias => "bulk.err_alias",
        BulkError::NoSet => "bulk.err_set",
        BulkError::NoScope => "bulk.err_scope",
        BulkError::BadFilter => "bulk.err_filter",
        BulkError::BadBase => "bulk.err_base",
    }
}

impl Shell {
    pub(super) fn open_bulk_edit(&mut self, tab: u64, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let Some((cfg, t)) = self.target_of(ix) else {
            return self.bulk_toast("edit.not_single", cx);
        };
        if !cfg.access.allows(Kind::Write) {
            return self.bulk_toast("blocked.readonly", cx);
        }
        let base = self.tabs[ix].base_sql.clone().unwrap_or_default();
        let (column, hint, loaded) = {
            let d = self.tabs[ix].table.read(cx).delegate();
            let column = d.columns.get(col).map(|c| c.name.to_string()).unwrap_or_default();
            (column, d.buffer.cell(0, col).cloned().unwrap_or(core_db::Value::Null), d.buffer.len())
        };
        let truncated = self.tabs[ix].summary.is_some_and(|s| s.2);
        let dialect = cfg.engine.dialect();
        let table_sql = sqlkit::dml::qualified(dialect, t.schema.as_deref(), &t.name);
        let ph = tr(self.lang, "bulk.value_ph");
        let value = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
        let sub = cx.subscribe_in(&value, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::Change => cx.notify(),
            // 回车执行；条件不满足（值为空、过滤没应用等）时 apply_bulk 自己会拒绝
            InputEvent::PressEnter { .. } => this.apply_bulk(cx),
            _ => {}
        });
        value.update(cx, |s, cx| s.focus(window, cx));
        self.modal = Modal::Bulk(Box::new(BulkState { tab, column, hint, value, null: false, table_sql, dialect, base: bulk::base_where(&base), loaded, truncated, _sub: sub }));
        cx.notify();
    }

    fn bulk_toast(&mut self, key: &'static str, cx: &mut Context<Self>) {
        self.toast = Some(tr(self.lang, key).to_string());
        self.toast_ok = false;
        cx.notify();
    }

    /// 当前输入对应的语句，或不能执行的原因
    pub(super) fn bulk_sql(&self, cx: &App) -> Result<String, BulkError> {
        let Modal::Bulk(v) = &self.modal else { return Err(BulkError::NoSet) };
        let ix = self.tabs.iter().position(|t| t.id == v.tab).ok_or(BulkError::NoSet)?;
        let base = v.base.clone()?;
        let lit = if v.null { Lit::Null } else { v.hint.lit_like(&v.value.read(cx).value()) };
        let filter = self.tabs[ix].filter.read(cx).value().to_string();
        bulk::build_bulk_update(v.dialect, &v.table_sql, &[(v.column.as_str(), lit)], base.as_deref(), &filter)
    }

    /// 过滤框里的文字还没应用到结果（没按回车）：表格里显示的行和语句会改的行不一致，不允许执行
    fn bulk_stale(&self, cx: &App) -> bool {
        let Modal::Bulk(v) = &self.modal else { return false };
        self.tabs.iter().find(|t| t.id == v.tab).is_some_and(|t| t.filter.read(cx).value().trim() != t.applied_filter.trim())
    }

    #[cfg(feature = "snapshot")]
    pub(super) fn bulk_stale_for_snapshot(&self, cx: &App) -> bool {
        self.bulk_stale(cx)
    }

    pub(super) fn apply_bulk(&mut self, cx: &mut Context<Self>) {
        let empty = matches!(&self.modal, Modal::Bulk(v) if !v.null && v.value.read(cx).value().trim().is_empty());
        if empty || self.bulk_stale(cx) {
            return;
        }
        let Ok(sql) = self.bulk_sql(cx) else { return };
        let Modal::Bulk(v) = &self.modal else { return };
        let Some(ix) = self.tabs.iter().position(|t| t.id == v.tab) else { return };
        self.apply_update(ix, sql, cx);
    }

    pub(super) fn render_bulk(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Bulk(v) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let sql = self.bulk_sql(cx);
        let stale = self.bulk_stale(cx);
        let null = v.null;
        // 值留空会把整列设成空字符串，太容易误操作：要清空请选 NULL
        let need_value = !null && v.value.read(cx).value().trim().is_empty();
        let ok = sql.is_ok() && !stale && !need_value;
        let mut body = v_flex()
            .p_5()
            .gap_3()
            .child(h_flex().gap_2().items_center().child(Icon::new(IconName::Replace).size_4().text_color(theme.muted_foreground)).child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{} · {}", self.t("bulk.title"), v.column))))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("bulk.hint")))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Button::new("bulk-val").small().when(!null, |b| b.primary()).when(null, |b| b.ghost()).label(self.t("bulk.as_value")).on_click(cx.listener(|this, _, _, cx| {
                        if let Modal::Bulk(v) = &mut this.modal {
                            v.null = false;
                        }
                        cx.notify();
                    })))
                    .child(Button::new("bulk-null").small().when(null, |b| b.primary()).when(!null, |b| b.ghost()).label("NULL").on_click(cx.listener(|this, _, _, cx| {
                        if let Modal::Bulk(v) = &mut this.modal {
                            v.null = true;
                        }
                        cx.notify();
                    })))
                    .child(div().flex_1().when(null, |d| d.opacity(0.4)).child(Input::new(&v.value).disabled(null))),
            );
        body = match &sql {
            Ok(s) => body.child(div().p_3().rounded_md().bg(theme.muted).font_family(crate::theme::MONO).text_xs().child(s.clone())),
            Err(e) => body.child(h_flex().gap_2().items_start().text_color(theme.danger).child(Icon::new(IconName::CircleX).size_4()).child(div().flex_1().min_w_0().text_sm().child(self.t(err_key(*e))))),
        };
        if need_value {
            body = body.child(div().text_xs().text_color(theme.warning).child(self.t("bulk.need_value")));
        }
        if stale {
            body = body.child(h_flex().gap_2().items_start().text_color(theme.warning).child(Icon::new(IconName::TriangleAlert).size_4()).child(div().flex_1().min_w_0().text_sm().child(self.t("bulk.stale"))));
        }
        let rows = trf(self.lang, "bulk.rows", &[&i18n::fmt_count(self.lang, v.loaded as u64)]);
        body = body.child(div().text_xs().text_color(theme.muted_foreground).child(rows));
        if v.truncated {
            body = body.child(div().text_xs().text_color(theme.warning).child(self.t("bulk.truncated")));
        }
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Button::new("bulk-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })))
            .child(Button::new("bulk-apply").primary().small().disabled(!ok).label(self.t("bulk.apply")).on_click(cx.listener(|this, _, _, cx| this.apply_bulk(cx))));
        Some(self.overlay_with_footer(window, cx, 560., body, footer).into_any_element())
    }
}
