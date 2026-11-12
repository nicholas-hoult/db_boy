//! db_boy：Rust + GPUI 原生数据库管理器（#1）。

mod app;
mod completion;
mod grid;
mod theme;
mod worker;

use gpui_kit::assets::AllAssets;
use gpui_kit::*;

fn main() {
    #[cfg(feature = "snapshot")]
    let snapshot_dir = std::env::args().skip_while(|a| a != "--snapshot").nth(1).map(std::path::PathBuf::from);
    gpui_kit::application().with_assets(AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        theme::load_fonts(cx);
        let keymap_error = app::bind_keys(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1360.), px(860.)), cx)),
            // 标题栏与内容一体：系统标题栏透明、内容铺到窗口顶，红绿灯落在侧栏顶部；顶部一条 38px 的区域既是侧栏标题也是拖动窗口的把手
            titlebar: Some(TitlebarOptions { title: Some("db_boy".into()), appears_transparent: true, traffic_light_position: Some(point(px(14.), px(13.))) }),
            ..Default::default()
        };
        let (window, shell) = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| app::Shell::new(window, cx, keymap_error.clone()))).expect("无法打开窗口");
        cx.activate(true);
        #[cfg(feature = "snapshot")]
        if let Some(dir) = snapshot_dir.clone() {
            app::snapshot_run(dir, window, shell.clone(), cx);
        }
        let _ = (window, shell);
    });
}
