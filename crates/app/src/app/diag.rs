//! SQL 诊断界面：编辑器每次改动后重新扫描，状态栏显示错误 / 警告 / 提示的数量，点开看列表并跳到对应位置。
//! 规则在 sqlkit::lint（纯函数，已单测）；这里只管取文本、取方言、展示。

use sqlkit::lint::{self, Finding, Severity};

use super::*;

/// 超过这个长度的脚本不扫描，免得每次按键都卡
const MAX_LEN: usize = 200_000;

/// 状态栏用的计数：(错误, 警告, 提示)
pub(super) type Counts = (usize, usize, usize);

pub(super) struct LintItem {
    pub line: u32,
    pub col: u32,
    pub sev: Severity,
    pub code: &'static str,
    pub snippet: String,
}

pub(super) struct LintState {
    pub tab: u64,
    pub items: Vec<LintItem>,
}

fn counts(f: &[Finding]) -> Counts {
    let n = |s: Severity| f.iter().filter(|x| x.severity == s).count();
    (n(Severity::Error), n(Severity::Warn), n(Severity::Hint))
}

impl Shell {
    /// 当前标签的扫描结果；Redis 没有 SQL，超长脚本不扫。
    fn lint_findings(&self, ix: usize, cx: &App) -> (String, Vec<Finding>) {
        let Some(t) = self.tabs.get(ix) else { return (String::new(), vec![]) };
        let text = t.editor.read(cx).value().to_string();
        let engine = t.conn.as_ref().and_then(|c| self.connections.iter().find(|x| x.id == *c)).map(|c| c.engine);
        if engine == Some(Engine::Redis) || text.len() > MAX_LEN {
            return (text, vec![]);
        }
        let d = engine.map(|e| e.dialect()).unwrap_or(sqlkit::Dialect::Postgres);
        let f = lint::lint(d, &text);
        (text, f)
    }

    /// 当前计数。状态栏重绘时现算：打开文件、插入片段、格式化走的是 set_value，不发变更事件，不能只靠缓存。
    pub(super) fn lint_counts(&self, ix: usize, cx: &App) -> Counts {
        counts(&self.lint_findings(ix, cx).1)
    }

    /// 编辑器内容变了：重算计数，变了才通知界面重绘（按键不该每次都重画整个窗口）。
    pub(super) fn refresh_lint(&mut self, tab: u64, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab) else { return };
        let c = self.lint_counts(ix, cx);
        if self.tabs[ix].lint != c {
            self.tabs[ix].lint = c;
            cx.notify();
        }
    }

    pub(super) fn open_lint(&mut self, cx: &mut Context<Self>) {
        let ix = self.active;
        let (text, f) = self.lint_findings(ix, cx);
        let Some(t) = self.tabs.get(ix) else { return };
        let items = f
            .iter()
            .map(|x| {
                let (line, col) = lint::line_col(&text, x.start);
                let snippet: String = text[x.start..x.end].chars().take(60).collect();
                LintItem { line: line as u32, col: col as u32, sev: x.severity, code: x.code, snippet }
            })
            .collect();
        self.modal = Modal::Lint(Box::new(LintState { tab: t.id, items }));
        cx.notify();
    }

    /// 把光标挪到某条问题的位置（行列都从 1 开始），并关闭弹窗
    fn jump_to_lint(&mut self, tab: u64, line: u32, col: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = Modal::None;
        if let Some(t) = self.tabs.iter().find(|t| t.id == tab) {
            t.editor.update(cx, |e, cx| {
                let mut p = e.cursor_position();
                p.line = line.saturating_sub(1);
                p.character = col.saturating_sub(1);
                e.set_cursor_position(p, window, cx);
            });
        }
        cx.notify();
    }

    /// 状态栏上的计数小标签；没有问题时不显示
    pub(super) fn render_lint_chip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (e, w, h) = self.lint_counts(self.active, cx);
        if e + w + h == 0 {
            return None;
        }
        let theme = cx.theme().clone();
        let part = |n: usize, icon: IconName, color: Hsla| {
            (n > 0).then(|| h_flex().gap_1().items_center().text_color(color).child(Icon::new(icon).size_3()).child(n.to_string()))
        };
        Some(
            h_flex()
                .id("lint-chip")
                .gap_2()
                .px_1p5()
                .h(px(20.))
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.accent))
                .on_click(cx.listener(|this, _, _, cx| this.open_lint(cx)))
                .children(part(e, IconName::CircleX, theme.danger))
                .children(part(w, IconName::TriangleAlert, theme.warning))
                .children(part(h, IconName::Info, theme.muted_foreground))
                .into_any_element(),
        )
    }

    pub(super) fn render_lint(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::Lint(s) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let tab = s.tab;
        let rows: Vec<AnyElement> = s
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let (icon, color) = match it.sev {
                    Severity::Error => (IconName::CircleX, theme.danger),
                    Severity::Warn => (IconName::TriangleAlert, theme.warning),
                    Severity::Hint => (IconName::Info, theme.muted_foreground),
                };
                let (line, col) = (it.line, it.col);
                h_flex()
                    .id(("lint-row", i))
                    .gap_2()
                    .p_2()
                    .items_start()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, w, cx| this.jump_to_lint(tab, line, col, w, cx)))
                    .child(div().pt_0p5().text_color(color).child(Icon::new(icon).size_4()))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().child(self.t(match it.code {
                                "unterminated" => "lint.unterminated",
                                "paren_open" => "lint.paren_open",
                                "paren_close" => "lint.paren_close",
                                "trailing_comma" => "lint.trailing_comma",
                                "empty_in" => "lint.empty_in",
                                "eq_null" => "lint.eq_null",
                                "no_where" => "lint.no_where",
                                _ => "lint.like_prefix",
                            })))
                            .child(div().text_xs().text_color(theme.muted_foreground).font_family(crate::theme::MONO).truncate().child(format!("{} · {}", trf(self.lang, "lint.at", &[&line.to_string(), &col.to_string()]), it.snippet.replace('\n', " ")))),
                    )
                    .into_any_element()
            })
            .collect();
        let body = v_flex()
            .p_5()
            .gap_3()
            .child(h_flex().gap_2().items_center().child(Icon::new(IconName::TriangleAlert).size_4().text_color(theme.warning)).child(div().font_weight(FontWeight::SEMIBOLD).child(self.t("lint.title"))))
            .child(v_flex().id("lint-list").max_h(px(360.)).overflow_y_scroll().gap_0p5().children(rows));
        let footer = h_flex().justify_end().px_5().py_3().border_t_1().border_color(theme.border).child(Button::new("lint-close").primary().small().label(self.t("plan.close")).on_click(cx.listener(|this, _, _, cx| {
            this.modal = Modal::None;
            cx.notify();
        })));
        Some(self.overlay_with_footer(window, cx, 520., body, footer).into_any_element())
    }
}
