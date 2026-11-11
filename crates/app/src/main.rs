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
            titlebar: Some(TitlebarOptions { title: Some("db_boy".into()), ..Default::default() }),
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
