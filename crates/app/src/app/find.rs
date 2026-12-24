//! 结果内搜索：在当前标签页已加载的行里找关键字，高亮命中并上下跳转（纯逻辑在 sqlkit::gridsearch，已单测）。
//! 不发查询：只搜内存里的行；NULL 和二进制不参与；隐藏的列不搜。

use sqlkit::gridsearch::{self, Dir, SearchOpts};

use super::*;

impl Shell {
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let ph = tr(self.lang, "find.placeholder");
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
            self.find_sub = Some(cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
                InputEvent::Change => this.recompute_find(cx),
                InputEvent::PressEnter { .. } => this.find_step(Dir::Next, cx),
                _ => {}
            }));
            self.find = Some(input);
        }
        self.find_open = true;
        if let Some(f) = &self.find {
            f.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn close_find(&mut self, cx: &mut Context<Self>) {
        self.find_open = false;
        if let Some(t) = self.tabs.get(self.active) {
            t.table.update(cx, |tb, cx| {
                tb.delegate_mut().set_hits(vec![], None);
                cx.notify();
            });
        }
        cx.notify();
    }

    /// 关键字或选项变了：重新扫描当前标签页，选中第一个命中并滚过去
    pub(super) fn recompute_find(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.find.clone() else { return };
        let needle = input.read(cx).value().to_string();
        let opts = SearchOpts { case_sensitive: self.find_case };
        let Some(t) = self.tabs.get(self.active) else { return };
        let table = t.table.clone();
        table.update(cx, |tb, cx| {
            let d = tb.delegate_mut();
            let hits = {
                let cols: Vec<usize> = d.shown.clone();
                let buf = &d.buffer;
                gridsearch::find_matches(
                    buf.len(),
                    &cols,
                    |r, c| match buf.cell(r, c) {
                        None | Some(core_db::Value::Null) | Some(core_db::Value::Bytes(_)) => None,
                        // 文本直接借用，不为每格复制一份（百万行级搜索的主要分配）
                        Some(core_db::Value::Text(s)) | Some(core_db::Value::Json(s)) => Some(std::borrow::Cow::Borrowed(&**s)),
                        Some(v) => Some(std::borrow::Cow::Owned(v.display())),
                    },
                    &needle,
                    opts,
                )
            };
            let cur = gridsearch::step(hits.len(), None, Dir::Next);
            d.set_hits(hits, cur);
            cx.notify();
        });
        self.jump_to_hit(cx);
        cx.notify();
    }

    pub(super) fn find_step(&mut self, dir: Dir, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(self.active) else { return };
        t.table.update(cx, |tb, cx| {
            let d = tb.delegate_mut();
            let cur = gridsearch::step(d.hits.len(), d.hit_cur, dir);
            d.hit_cur = cur;
            cx.notify();
        });
        self.jump_to_hit(cx);
        cx.notify();
    }

    /// 把当前命中滚进视野（行 + 显示层列号）
    fn jump_to_hit(&mut self, cx: &mut Context<Self>) {
        let Some(t) = self.tabs.get(self.active) else { return };
        t.table.update(cx, |tb, cx| {
            let d = tb.delegate();
            let Some((r, c)) = d.hit_cur.and_then(|i| d.hits.get(i)).copied() else { return };
            let col_ix = d.shown.iter().position(|&x| x == c);
            tb.scroll_to_row(r, cx);
            if let Some(ci) = col_ix {
                tb.scroll_to_col(ci, cx);
            }
        });
    }

    pub(super) fn render_find_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.find_open {
            return None;
        }
        let input = self.find.clone()?;
        let theme = cx.theme().clone();
        let (n, cur) = {
            let d = self.tabs.get(self.active)?.table.read(cx).delegate();
            (d.hits.len(), d.hit_cur)
        };
        let has_text = !input.read(cx).value().is_empty();
        let label = if !has_text {
            String::new()
        } else if n == 0 {
            self.t("find.none").to_string()
        } else {
            format!("{}/{}", cur.map(|c| c + 1).unwrap_or(0), i18n::fmt_count(self.lang, n as u64))
        };
        let case = self.find_case;
        Some(
            h_flex()
                .h(px(34.))
                .px_3()
                .gap_2()
                .items_center()
                .flex_shrink_0()
                .child(Icon::new(IconName::Search).size_4().text_color(theme.muted_foreground))
                .child(div().flex_1().child(Input::new(&input).appearance(false)))
                .child(div().text_xs().font_family(crate::theme::MONO).text_color(if has_text && n == 0 { theme.warning } else { theme.muted_foreground }).child(label))
                .child(Button::new("find-case").ghost().xsmall().icon(IconName::CaseSensitive).tooltip(self.t("find.case")).selected(case).on_click(cx.listener(|this, _, _, cx| {
                    this.find_case = !this.find_case;
                    this.recompute_find(cx);
                })))
                .child(Button::new("find-prev").ghost().xsmall().icon(IconName::ChevronUp).tooltip(self.t("find.prev")).on_click(cx.listener(|this, _, _, cx| this.find_step(Dir::Prev, cx))))
                .child(Button::new("find-next").ghost().xsmall().icon(IconName::ChevronDown).tooltip(self.t("find.next")).on_click(cx.listener(|this, _, _, cx| this.find_step(Dir::Next, cx))))
                .child(Button::new("find-close").ghost().xsmall().icon(IconName::X).on_click(cx.listener(|this, _, _, cx| this.close_find(cx))))
                .into_any_element(),
        )
    }
}
