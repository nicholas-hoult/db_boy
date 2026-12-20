//! 历史面板：可搜索，每条显示「多久以前 · 连接名 · 耗时 · 行数」，点击在**它当时的连接**上新开标签。
//! 原来的面板只列最近 200 条的第一行：没有搜索（存储层早就支持）、看不出时间和连接，点击还在当前标签的连接上打开——
//! A 库跑过的语句在 B 库的标签页里点一下就会连到 B 库。

use store::HistoryItem;

use super::*;

pub(super) struct HistState {
    pub items: Vec<HistoryItem>,
    pub search: Entity<InputState>,
    pub _sub: Subscription,
}

const LIMIT: i64 = 200;

impl Shell {
    pub(super) fn open_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.store.history("", LIMIT).unwrap_or_default();
        let ph = tr(self.lang, "history.search");
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(ph));
        let sub = cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                this.reload_history(cx);
            }
        });
        search.update(cx, |s, cx| s.focus(window, cx));
        self.modal = Modal::History(Box::new(HistState { items, search, _sub: sub }));
        cx.notify();
    }

    /// 按搜索框里的文字重新查（每次输入都查：历史最多几百条，SQLite 的 LIKE 瞬间完成）
    pub(super) fn reload_history(&mut self, cx: &mut Context<Self>) {
        let Modal::History(h) = &self.modal else { return };
        let q = h.search.read(cx).value().to_string();
        let found = self.store.history(q.trim(), LIMIT).unwrap_or_default();
        if let Modal::History(h) = &mut self.modal {
            h.items = found;
        }
        cx.notify();
    }

    /// 在这条记录当时的连接上新开标签；那个连接已被删除时才退回当前标签的连接
    fn open_history_item(&mut self, sql: &str, conn_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let conn = if self.connections.iter().any(|c| c.id == conn_id) { Some(conn_id.to_string()) } else { self.tabs.get(self.active).and_then(|t| t.conn.clone()) };
        self.modal = Modal::None;
        self.new_tab(conn, sql, window, cx);
        cx.notify();
    }

    pub(super) fn render_history(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Modal::History(h) = &self.modal else { return None };
        let theme = cx.theme().clone();
        let searching = !h.search.read(cx).value().trim().is_empty();
        let now = now_ms();
        let rows: Vec<AnyElement> = h
            .items
            .iter()
            .enumerate()
            .map(|(i, it)| {
                let (sql, conn_id) = (it.sql.clone(), it.conn_id.clone());
                let ago = i18n::fmt_ago(self.lang, ((now - it.at_ms).max(0) / 1000) as u64);
                let conn = self.connections.iter().find(|c| c.id == it.conn_id).map(|c| c.name.clone());
                let mut meta: Vec<String> = vec![ago];
                meta.extend(conn);
                meta.push(format!("{} ms", it.elapsed_ms));
                meta.push(if it.ok { trf(self.lang, "history.rows", &[&i18n::fmt_count(self.lang, it.rows.max(0) as u64)]) } else { self.t("history.failed").to_string() });
                v_flex()
                    .id(("hist", i))
                    .debug_selector(move || format!("history-item-{i}"))
                    .px_3()
                    .py_2()
                    .gap_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.accent))
                    .child(div().font_family(theme.mono_font_family.clone()).text_sm().truncate().child(it.sql.lines().next().unwrap_or("").to_string()))
                    .child(div().text_xs().truncate().text_color(if it.ok { theme.muted_foreground } else { theme.danger }).child(meta.join(" · ")))
                    .on_click(cx.listener(move |this, _, w, cx| this.open_history_item(&sql, &conn_id, w, cx)))
                    .into_any_element()
            })
            .collect();
        let empty = rows.is_empty();
        let body = v_flex()
            .child(div().p_4().pb_2().text_lg().font_weight(FontWeight::SEMIBOLD).child(self.t("history.title")))
            .child(div().px_4().pb_2().child(Input::new(&h.search)))
            .child(v_flex().p_2().max_h(px(480.)).id("hist-list").overflow_y_scroll().children(rows))
            .when(empty, |d| d.child(div().p_6().text_center().text_sm().text_color(theme.muted_foreground).child(self.t(if searching { "history.no_match" } else { "history.empty" }))));
        Some(self.overlay(cx, 640., body).into_any_element())
    }
}
