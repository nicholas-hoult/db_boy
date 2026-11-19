//! 列值筛选弹窗：在「列」弹窗里点某列的漏斗，列出这一列的不同取值（来自已加载的行）和出现次数，
//! 勾选后生成 `col IN (...)` / 排除模式，合并进过滤框并重新查询（筛选由数据库执行，不受已加载行数限制）。
//! 取值统计和条件拼装在 sqlkit::colfilter（纯函数，已单测）。

use std::collections::HashSet;

use sqlkit::colfilter::{self, Tally};

use super::*;

/// 最多列出多少个不同取值
const CAP: usize = 500;

pub(super) struct VfState {
    pub tab: u64,
    pub name: String,
    pub tally: Tally,
    pub picked: HashSet<usize>,
    pub exclude: bool,
    pub search: Entity<InputState>,
    pub _sub: Subscription,
}

impl Shell {
    pub(super) fn open_value_filter(&mut self, tab: u64, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let (name, tally) = {
            let d = self.tabs[ix].table.read(cx).delegate();
            let name = d.columns.get(col).map(|c| c.name.to_string()).unwrap_or_default();
            let buf = &d.buffer;
            let vals = (0..buf.len()).filter_map(|r| buf.cell(r, col).and_then(|v| v.to_lit()));
            (name, colfilter::tally(vals, CAP))
        };
        let ph = tr(self.lang, "vf.search");
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
        let sub = cx.subscribe_in(&search, window, |_, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        });
        search.update(cx, |s, cx| s.focus(window, cx));
        self.modal = Modal::ValueFilter(Box::new(VfState { tab, name, tally, picked: HashSet::new(), exclude: false, search, _sub: sub }));
        cx.notify();
    }

    pub(super) fn apply_value_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Modal::ValueFilter(v) = &self.modal else { return };
        let Some(ix) = self.tabs.iter().position(|t| t.id == v.tab) else { return };
        let mut picked: Vec<usize> = v.picked.iter().copied().collect();
        picked.sort_unstable();
        let picks: Vec<sqlkit::dml::Lit> = picked.into_iter().filter_map(|i| v.tally.entries.get(i).map(|e| e.lit.clone())).collect();
        let dialect = self.tab_conn(ix).and_then(|c| self.connections.iter().find(|x| x.id == c)).map(|c| c.engine.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
        let Some(cond) = colfilter::condition(dialect, &v.name, &picks, v.exclude) else { return };
        let filter = self.tabs[ix].filter.clone();
        let merged = colfilter::combine(&filter.read(cx).value(), &cond);
        filter.update(cx, |s, cx| s.set_value(merged, window, cx));
        self.modal = Modal::None;
        self.requery(ix, cx);
        cx.notify();
    }

    pub(super) fn render_value_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::ValueFilter(v) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let needle = v.search.read(cx).value().to_string();
        let shown = colfilter::search(&v.tally.entries, &needle);
        let rows: Vec<AnyElement> = shown
            .iter()
            .map(|&i| {
                let e = &v.tally.entries[i];
                let on = v.picked.contains(&i);
                let is_null = matches!(e.lit, sqlkit::dml::Lit::Null);
                h_flex()
                    .id(("vf-row", i))
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Modal::ValueFilter(v) = &mut this.modal {
                            if !v.picked.remove(&i) {
                                v.picked.insert(i);
                            }
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .size(px(15.))
                            .flex_shrink_0()
                            .rounded(px(3.))
                            .border_1()
                            .border_color(if on { theme.primary } else { theme.border })
                            .when(on, |d| d.bg(theme.primary).flex().items_center().justify_center().child(Icon::new(IconName::Check).size_3().text_color(theme.primary_foreground))),
                    )
                    .child(div().flex_1().min_w_0().truncate().font_family(crate::theme::MONO).text_sm().when(is_null, |d| d.italic().text_color(theme.muted_foreground)).child(e.label.clone()))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(i18n::fmt_count(self.lang, e.count as u64)))
                    .into_any_element()
            })
            .collect();
        let exclude = v.exclude;
        let any_picked = !v.picked.is_empty();
        let shown_for_all = shown.clone();
        let mut body = v_flex()
            .p_5()
            .gap_3()
            .child(h_flex().gap_2().items_center().child(Icon::new(IconName::ListFilter).size_4().text_color(theme.muted_foreground)).child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{} · {}", self.t("vf.title"), v.name))))
            .child(div().text_xs().text_color(theme.muted_foreground).child(self.t("vf.hint")))
            .child(Input::new(&v.search))
            .child(
                h_flex()
                    .gap_1()
                    .child(Button::new("vf-all").ghost().xsmall().label(self.t("vf.all")).on_click(cx.listener(move |this, _, _, cx| {
                        if let Modal::ValueFilter(v) = &mut this.modal {
                            v.picked.extend(shown_for_all.iter().copied());
                        }
                        cx.notify();
                    })))
                    .child(Button::new("vf-none").ghost().xsmall().label(self.t("vf.none")).on_click(cx.listener(|this, _, _, cx| {
                        if let Modal::ValueFilter(v) = &mut this.modal {
                            v.picked.clear();
                        }
                        cx.notify();
                    }))),
            )
            .child(v_flex().id("vf-list").max_h(px(320.)).overflow_y_scroll().gap_0p5().children(rows));
        if v.tally.truncated {
            body = body.child(div().text_xs().text_color(theme.warning).child(trf(self.lang, "vf.truncated", &[&CAP.to_string()])));
        }
        let footer = h_flex()
            .gap_2()
            .px_5()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_1()
                    .child(Button::new("vf-inc").small().when(!exclude, |b| b.primary()).when(exclude, |b| b.ghost()).label(self.t("vf.include")).on_click(cx.listener(|this, _, _, cx| {
                        if let Modal::ValueFilter(v) = &mut this.modal {
                            v.exclude = false;
                        }
                        cx.notify();
                    })))
                    .child(Button::new("vf-exc").small().when(exclude, |b| b.primary()).when(!exclude, |b| b.ghost()).label(self.t("vf.exclude")).on_click(cx.listener(|this, _, _, cx| {
                        if let Modal::ValueFilter(v) = &mut this.modal {
                            v.exclude = true;
                        }
                        cx.notify();
                    }))),
            )
            .child(div().flex_1())
            .child(Button::new("vf-cancel").ghost().small().label(self.t("conn.cancel")).on_click(cx.listener(|this, _, _, cx| {
                this.modal = Modal::None;
                cx.notify();
            })))
            .child(Button::new("vf-apply").primary().small().disabled(!any_picked).label(self.t("vf.apply")).on_click(cx.listener(|this, _, w, cx| this.apply_value_filter(w, cx))));
        Some(self.overlay_with_footer(window, cx, 460., body, footer).into_any_element())
    }
}
