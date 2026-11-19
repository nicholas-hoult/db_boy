//! Explain 可视化：点"执行计划"后，结果出来时把计划还原成缩进树弹出来，
//! 标出全表扫描和自身成本最高的一步。解析在 sqlkit::plan（纯函数），这里只管取数和画。
//! 原始结果仍留在网格里，弹窗关掉就能看到。

use sqlkit::plan::{self, Plan};

use super::*;

pub(super) struct PlanState {
    pub plan: Plan,
    pub hot: Option<usize>,
}

impl Shell {
    /// 计划语句执行完后调用：从结果缓冲区读出文本，按引擎解析，能解析就弹窗。
    pub(super) fn show_plan(&mut self, tab: u64, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let engine = self.tab_conn(ix).and_then(|c| self.connections.iter().find(|x| x.id == c)).map(|c| c.engine);
        let parsed = {
            let table = self.tabs[ix].table.read(cx);
            let buf = &table.delegate().buffer;
            let cell = |r: usize, c: usize| buf.row(r).and_then(|row| row.get(c)).map(|v| v.display()).unwrap_or_default();
            let n = buf.len();
            match engine {
                Some(Engine::Sqlite) => {
                    let rows: Vec<(i64, i64, String)> = (0..n).map(|r| (cell(r, 0).parse().unwrap_or(0), cell(r, 1).parse().unwrap_or(0), cell(r, 3))).collect();
                    Some(plan::parse_sqlite(&rows))
                }
                Some(Engine::Postgres) => Some(plan::parse_pg(&(0..n).map(|r| cell(r, 0)).collect::<Vec<_>>())),
                Some(Engine::ClickHouse) => Some(plan::parse_indented(&(0..n).map(|r| cell(r, 0)).collect::<Vec<_>>())),
                Some(Engine::Mysql) => {
                    let cols: Vec<String> = buf.columns.iter().map(|c| c.name.clone()).collect();
                    let rows: Vec<Vec<String>> = (0..n).map(|r| (0..cols.len()).map(|c| cell(r, c)).collect()).collect();
                    Some(plan::parse_mysql(&cols, &rows))
                }
                _ => None,
            }
        };
        let Some(plan) = parsed.filter(|p| !p.nodes.is_empty()) else { return };
        let hot = plan::hottest(&plan.nodes);
        self.modal = Modal::Plan(Box::new(PlanState { plan, hot }));
        cx.notify();
    }

    pub(super) fn render_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Plan(p) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let full_scans = p.plan.nodes.iter().filter(|n| n.full_scan).count();
        let mut list = v_flex().py_2();
        for (i, n) in p.plan.nodes.iter().enumerate() {
            let hot = p.hot == Some(i);
            let mut row = v_flex()
                .px_4()
                .py_1()
                .pl(px(16. + 18. * n.depth as f32))
                .when(hot, |d| d.bg(theme.primary.opacity(0.14)))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().font_family(mono.clone()).text_sm().font_weight(FontWeight::SEMIBOLD).text_color(if n.full_scan { theme.danger } else { theme.foreground }).child(n.label.clone()))
                        .when(n.full_scan, |d| d.child(div().text_xs().px_1p5().rounded_sm().bg(theme.danger.opacity(0.16)).text_color(theme.danger).child(self.t("plan.full_scan"))))
                        .when(hot, |d| d.child(div().text_xs().px_1p5().rounded_sm().bg(theme.primary.opacity(0.22)).text_color(theme.foreground).child(self.t("plan.hottest")))),
                );
            if !n.meta.is_empty() {
                row = row.child(div().font_family(mono.clone()).text_xs().text_color(theme.muted_foreground).child(n.meta.clone()));
            }
            for d in &n.detail {
                row = row.child(div().font_family(mono.clone()).text_xs().text_color(theme.muted_foreground).child(d.clone()));
            }
            list = list.child(row);
        }
        let mut body = v_flex()
            .child(h_flex().px_4().py_3().gap_2().items_center().border_b_1().border_color(theme.border).child(Icon::new(IconName::Activity).size_4().text_color(theme.muted_foreground)).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("plan.title"))).when(full_scans > 0, |d| {
                d.child(div().text_xs().text_color(theme.danger).child(format!("{} × {}", full_scans, self.t("plan.full_scan"))))
            }))
            .child(list);
        if !p.plan.footer.is_empty() {
            let mut foot = v_flex().px_4().py_2().border_t_1().border_color(theme.border);
            for l in &p.plan.footer {
                foot = foot.child(div().font_family(mono.clone()).text_xs().text_color(theme.muted_foreground).child(l.clone()));
            }
            body = body.child(foot);
        }
        let footer = h_flex().gap_2().justify_end().px_5().py_3().border_t_1().border_color(theme.border).child(Button::new("plan-close").ghost().small().label(self.t("plan.close")).on_click(cx.listener(|this, _, _, cx| {
            this.modal = Modal::None;
            cx.notify();
        })));
        Some(self.overlay_with_footer(window, cx, 720., body, footer).into_any_element())
    }
}
