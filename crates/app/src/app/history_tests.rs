//! #23：历史窗口外部点击必须关闭，内部点击不能关闭或透传到背景。
//! 使用真实 GPUI 鼠标事件和生产 render_history；只用内存 Store 与合成记录，不访问用户数据。

use super::{Modal, Shell};
use gpui_kit::{Context, Entity, Modifiers, Render, TestAppContext, Window, div, point, px};
use gpui_kit::prelude::*;

struct HistoryFixture {
    shell: Entity<Shell>,
    background_clicks: usize,
}

impl Render for HistoryFixture {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let modal = self.shell.update(cx, |shell, cx| shell.render_history(window, cx));
        div().size_full().relative()
            .child(div().id("background").size_full().on_click(cx.listener(|this, _, _, cx| {
                this.background_clicks += 1;
                cx.notify();
            })))
            .children(modal)
    }
}

#[gpui_kit::test]
fn history_outside_click_dismisses_without_background_click(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (fixture, visual) = cx.add_window_view(|window, cx| {
        let shell = cx.new(|cx| {
            let mut shell = super::query_state_tests::fixture_shell("shop", "", window, cx);
            shell.open_history(window, cx);
            shell
        });
        HistoryFixture { shell, background_clicks: 0 }
    });
    visual.update(|window, cx| window.draw(cx).clear(cx));
    visual.simulate_click(point(px(1.), px(1.)), Modifiers::default());
    visual.update(|window, cx| window.draw(cx).clear(cx));
    fixture.read_with(visual, |fixture, cx| {
        assert!(matches!(fixture.shell.read(cx).modal, Modal::None), "点击历史窗口外没有关闭");
        assert_eq!(fixture.background_clicks, 0, "关闭历史的点击透传到了背景");
    });
    visual.simulate_click(point(px(1.), px(1.)), Modifiers::default());
    fixture.read_with(visual, |fixture, _| assert_eq!(fixture.background_clicks, 1, "关闭后不能继续点击背景"));
}

#[gpui_kit::test]
fn history_inside_click_preserves_history(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (fixture, visual) = cx.add_window_view(|window, cx| {
        let shell = cx.new(|cx| {
            let mut shell = super::query_state_tests::fixture_shell("shop", "", window, cx);
            shell.open_history(window, cx);
            shell
        });
        HistoryFixture { shell, background_clicks: 0 }
    });
    visual.update(|window, cx| window.draw(cx).clear(cx));
    let viewport = visual.update(|window, _| window.viewport_size());
    visual.simulate_click(point(viewport.width / 2., px(110.)), Modifiers::default());
    fixture.read_with(visual, |fixture, cx| {
        assert!(matches!(fixture.shell.read(cx).modal, Modal::History(_)), "窗口内部点击不应关闭历史");
        assert_eq!(fixture.background_clicks, 0);
    });
    // 搜索框仍可接受真实键盘输入，不能因为加了外部点击关闭而失去内部焦点。
    visual.simulate_input("select");
    fixture.read_with(visual, |fixture, cx| {
        let Modal::History(history) = &fixture.shell.read(cx).modal else { panic!("搜索时历史被关闭") };
        assert_eq!(history.search.read(cx).value().as_str(), "select");
    });
}

#[gpui_kit::test]
fn history_item_click_still_opens_sql(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    let (fixture, visual) = cx.add_window_view(|window, cx| {
        let shell = cx.new(|cx| {
            let mut shell = super::query_state_tests::fixture_shell("shop", "", window, cx);
            shell.open_history(window, cx);
            if let Modal::History(history) = &mut shell.modal {
                history.items = vec![store::HistoryItem { id: 1, conn_id: "fixture".into(), sql: "select 42".into(), at_ms: 0, elapsed_ms: 1, rows: 1, ok: true }];
            }
            shell
        });
        HistoryFixture { shell, background_clicks: 0 }
    });
    visual.update(|window, cx| window.draw(cx).clear(cx));
    let row = visual.debug_bounds("history-item-0").unwrap();
    visual.simulate_click(row.center(), Modifiers::default());
    fixture.read_with(visual, |fixture, cx| {
        let shell = fixture.shell.read(cx);
        assert!(matches!(shell.modal, Modal::None));
        assert_eq!(shell.tabs.len(), 1);
        assert_eq!(shell.tabs[0].editor.read(cx).value().as_str(), "select 42");
        assert_eq!(shell.tabs[0].conn.as_deref(), Some("fixture"));
        assert_eq!(fixture.background_clicks, 0);
    });
}
