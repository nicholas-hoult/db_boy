//! #28：使用真实 GPUI 列表、连接行和按钮测布局。未悬停时操作按钮不占宽，长名称才能用满行；
//! 悬停后按钮展开，仍须留在侧栏内且点得到。测试只用内存 Store 与合成连接。
//! `cargo test -p db_boy --features snapshot sidebar_tests -- --nocapture`

use super::query_state_tests::fixture_shell;
use super::{Modal, Shell};
use gpui_kit::{Context, Entity, Modifiers, Render, TestAppContext, Window, div, px};
use gpui_kit::prelude::*;

struct SidebarFixture {
    shell: Entity<Shell>,
    width: f32,
}

impl Render for SidebarFixture {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().w(px(self.width)).h(px(200.)).child(self.shell.update(cx, |shell, cx| shell.render_sidebar(window, cx).into_any_element()))
    }
}

#[gpui_kit::test]
fn long_connection_name_keeps_actions_inside_sidebar(cx: &mut TestAppContext) {
    cx.update(|cx| gpui_kit::init(cx));
    for width in [200., 280., 520.] {
        for group in ["", "开发"] {
            for name in ["very_long_database_connection_name_".repeat(10), "用于验证长连接名称截断与按钮可见性的演示数据库".repeat(10), "shop".to_string()] {
                let row_index = if group.is_empty() { 0 } else { 1 };
                let (fixture, visual) = cx.add_window_view(|window, cx| {
                    let shell = cx.new(|cx| fixture_shell(&name, group, window, cx));
                    SidebarFixture { shell, width }
                });
                visual.update(|window, cx| window.draw(cx).clear(cx));
                let row = visual.debug_bounds(if row_index == 0 { "sidebar-row-0" } else { "sidebar-row-1" }).unwrap();
                let actions = visual.debug_bounds(if row_index == 0 { "sidebar-actions-0" } else { "sidebar-actions-1" }).unwrap();
                let label = visual.debug_bounds(if row_index == 0 { "sidebar-name-0" } else { "sidebar-name-1" }).unwrap();
                eprintln!("SIDEBAR width={width} grouped={} name_chars={} row={row:?} label={label:?} actions={actions:?}", !group.is_empty(), name.chars().count());
                assert!(row.right() <= px(width), "连接行超出侧栏：{row:?}");
                assert!(actions.right() <= row.right(), "操作组超出连接行：{actions:?}");
                assert!(actions.right() <= row.right() + px(1.), "操作组超出连接行：{actions:?}");
                assert!(actions.size.width >= px(64.), "三个 20px 按钮加两个 2px 间距不能被压缩：{actions:?}");
                if name.chars().count() > 20 {
                    assert!(label.size.width >= px(70.), "长连接名没有用掉让出的宽度：width={width} {label:?}");
                    assert!(label.right() > actions.left() + px(8.), "名字没有铺到按钮下面，按钮仍在占位：{label:?} {actions:?}");
                }
                visual.simulate_mouse_move(row.center(), None, Modifiers::default());
                visual.update(|window, cx| window.draw(cx).clear(cx));
                let actions = visual.debug_bounds(if row_index == 0 { "sidebar-actions-0" } else { "sidebar-actions-1" }).unwrap();
                visual.simulate_click(gpui_kit::point(actions.left() + px(10.), actions.center().y), Modifiers::default());
                fixture.read_with(visual, |fixture, cx| {
                    assert!(matches!(fixture.shell.read(cx).modal, Modal::Conn(_)), "编辑按钮未打开连接表单");
                });
            }
        }
    }
}
