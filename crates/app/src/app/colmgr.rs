//! 结果网格的列管理：隐藏 / 固定列，按「连接 + 查询」持久化（纯逻辑在 sqlkit::collayout，已单测）。

use sqlkit::collayout::{self, ColumnLayout};

use super::*;

impl Shell {
    /// 这个标签页的布局持久化键；只有「用户亲手执行的单条 SELECT」才有（排序 / 过滤不改变它）
    pub(super) fn layout_key(&self, ix: usize) -> Option<String> {
        let t = self.tabs.get(ix)?;
        let sql = t.base_sql.as_ref()?;
        Some(collayout::storage_key(&self.tab_conn(ix)?, sql))
    }

    pub(super) fn saved_layout(&self, ix: usize) -> ColumnLayout {
        self.layout_key(ix).and_then(|k| self.store.setting(&k)).map(|s| ColumnLayout::decode(&s)).unwrap_or_default()
    }

    /// 改布局：写进委托、刷新表格、落盘
    pub(super) fn edit_layout(&mut self, tab: u64, cx: &mut Context<Self>, f: impl FnOnce(&mut ColumnLayout, &[String]) -> bool) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let key = self.layout_key(ix);
        let table = self.tabs[ix].table.clone();
        let mut saved = None;
        let mut ok = true;
        table.update(cx, |table, cx| {
            let names: Vec<String> = table.delegate().columns.iter().map(|c| c.name.to_string()).collect();
            let mut layout = table.delegate().layout.clone();
            ok = f(&mut layout, &names);
            saved = Some(layout.clone());
            table.delegate_mut().set_layout(layout);
            table.refresh(cx);
        });
        if !ok {
            self.toast = Some(self.t("grid.col_last").to_string());
            self.toast_ok = false;
        } else if let (Some(k), Some(l)) = (key, saved) {
            let _ = self.store.set_setting(&k, &l.encode());
        }
        cx.notify();
    }

    pub(super) fn render_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Columns { tab } = &self.modal else { return None };
        let tab = *tab;
        let ix = self.tabs.iter().position(|t| t.id == tab)?;
        let theme = cx.theme().clone();
        let (cols, layout): (Vec<(String, String)>, ColumnLayout) = {
            let d = self.tabs[ix].table.read(cx).delegate();
            (d.columns.iter().enumerate().map(|(i, c)| (c.name.to_string(), d.types.get(i).cloned().unwrap_or_default())).collect(), d.layout.clone())
        };
        // 批量设置只对「单表查询 + 有写权限」可用；不可用时直接置灰，不要等用户点了才弹提示
        let can_bulk = self.target_of(ix).is_some_and(|(cfg, _)| cfg.access.allows(Kind::Write));
        let rows: Vec<AnyElement> = cols
            .into_iter()
            .enumerate()
            .map(|(i, (name, ty))| {
                let (hidden, pinned) = (layout.is_hidden(&name), layout.is_pinned(&name));
                let (n1, n2) = (name.clone(), name.clone());
                h_flex()
                    .h(px(32.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(5.))
                    .hover(|s| s.bg(theme.accent))
                    .child(Button::new(("col-eye", i)).ghost().xsmall().icon(if hidden { IconName::EyeOff } else { IconName::Eye }).tooltip(self.t("grid.col_hide")).on_click(cx.listener(move |this, _, _, cx| {
                        let n = n1.clone();
                        this.edit_layout(tab, cx, move |l, all| l.toggle_hidden(&n, all));
                    })))
                    .child(div().flex_1().min_w_0().truncate().text_sm().when(hidden, |d| d.text_color(theme.muted_foreground.opacity(0.6))).child(name))
                    .child(div().text_xs().font_family(crate::theme::MONO).text_color(theme.muted_foreground.opacity(0.75)).child(ty))
                    .child(Button::new(("col-filter", i)).ghost().xsmall().icon(IconName::ListFilter).tooltip(self.t("vf.tip")).on_click(cx.listener(move |this, _, w, cx| this.open_value_filter(tab, i, w, cx))))
                    .child(Button::new(("col-bulk", i)).ghost().xsmall().icon(IconName::Replace).tooltip(self.t(if can_bulk { "bulk.tip" } else { "bulk.tip_off" })).disabled(!can_bulk).on_click(cx.listener(move |this, _, w, cx| this.open_bulk_edit(tab, i, w, cx))))
                    .child(Button::new(("col-pin", i)).ghost().xsmall().icon(if pinned { IconName::PinOff } else { IconName::Pin }).tooltip(self.t("grid.col_pin")).on_click(cx.listener(move |this, _, _, cx| {
                        let n = n2.clone();
                        this.edit_layout(tab, cx, move |l, _| {
                            l.toggle_pinned(&n);
                            true
                        });
                    })))
                    .into_any_element()
            })
            .collect();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("grid.columns")))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("grid.columns_hint")))
            .child(v_flex().gap_0p5().children(rows));
        let footer = h_flex()
            .gap_2()
            .justify_end()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(Button::new("col-none").ghost().small().label(self.t("grid.hide_all")).on_click(cx.listener(move |this, _, _, cx| {
                this.edit_layout(tab, cx, |l, all| {
                    l.hide_all(all);
                    true
                });
            })))
            .child(Button::new("col-all").ghost().small().label(self.t("grid.show_all")).on_click(cx.listener(move |this, _, _, cx| {
                this.edit_layout(tab, cx, |l, _| {
                    l.show_all();
                    true
                });
            })))
            .child(Button::new("col-done").primary().small().label(self.t("settings.done")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })));
        Some(self.overlay_with_footer(window, cx, 460., body, footer).into_any_element())
    }
}
