use gpui_kit::assets::Assets;
use gpui_kit::*;

fn main() {
    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1360.), px(860.)), cx)),
            titlebar: Some(TitlebarOptions { title: Some("db_boy".into()), ..Default::default() }),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |_window, cx| cx.new(|_| Empty)).expect("无法打开窗口");
        cx.activate(true);
    });
}

struct Empty;
impl Render for Empty {
    fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}
