//! 把 `palette` 的令牌落到 gpui-kit 的主题上，并注册打包的等宽字体。
//! 界面里所有颜色都来自 `cx.theme()`，不在视图里写死十六进制（连接色条除外，那是用户数据）。

use std::borrow::Cow;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use palette::{DARK, LIGHT, Palette};

pub const MONO: &str = "JetBrains Mono";

pub fn load_fonts(cx: &mut App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/JetBrainsMono-Bold.ttf")),
    ];
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        eprintln!("字体注册失败：{e}");
    }
}

fn c(hex: u32) -> Hsla {
    Rgba { r: ((hex >> 16) & 0xff) as f32 / 255.0, g: ((hex >> 8) & 0xff) as f32 / 255.0, b: (hex & 0xff) as f32 / 255.0, a: 1.0 }.into()
}

/// 用品牌配色覆盖默认主题（先切到对应明暗，再覆盖颜色）。
pub fn apply(cx: &mut App, dark: bool) {
    Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    let p: Palette = if dark { DARK } else { LIGHT };
    Theme::update(cx, |t| {
        let k = &mut t.colors;
        k.background = c(p.bg);
        k.foreground = c(p.text);
        k.border = c(p.border);
        k.input = c(p.border);
        k.ring = c(p.accent);
        k.caret = c(p.accent);
        k.selection = c(p.accent).opacity(0.28);
        k.link = c(p.accent_text);
        k.link_hover = c(p.accent_text);
        k.link_active = c(p.accent_text);

        k.muted = c(p.surface);
        k.muted_foreground = c(p.muted);
        k.accent = c(p.surface_hi);
        k.accent_foreground = c(p.text_strong);
        k.popover = c(p.surface);
        k.popover_foreground = c(p.text);
        k.group_box = c(p.surface);
        k.overlay = gpui_kit::black().opacity(if dark { 0.55 } else { 0.28 });

        k.primary = c(p.accent);
        k.primary_hover = c(p.accent).opacity(0.9);
        k.primary_active = c(p.accent).opacity(0.8);
        k.primary_foreground = c(p.accent_fg);
        k.button_primary = c(p.accent);
        k.button_primary_hover = c(p.accent).opacity(0.9);
        k.button_primary_active = c(p.accent).opacity(0.8);
        k.button_primary_foreground = c(p.accent_fg);
        k.secondary = c(p.surface_hi);
        k.secondary_hover = c(p.surface_hi);
        k.secondary_active = c(p.border);
        k.secondary_foreground = c(p.text);

        k.sidebar = c(p.sidebar);
        k.sidebar_foreground = c(p.text);
        k.sidebar_border = c(p.border);
        k.sidebar_accent = c(p.surface_hi);
        k.sidebar_accent_foreground = c(p.text_strong);
        k.sidebar_primary = c(p.accent);
        k.sidebar_primary_foreground = c(p.accent_fg);

        k.list = c(p.bg);
        k.list_even = c(p.bg);
        k.list_head = c(p.surface);
        k.list_hover = c(p.surface_hi);
        k.list_active = c(p.accent_tint);
        k.list_active_border = c(p.accent);

        k.table = c(p.bg);
        k.table_even = c(p.bg);
        k.table_head = c(p.sidebar);
        k.table_head_foreground = c(p.muted);
        k.table_hover = c(p.surface);
        k.table_active = c(p.accent_tint);
        k.table_active_border = c(p.accent);
        k.table_row_border = c(p.border).opacity(0.6);
        k.table_foot = c(p.sidebar);
        k.table_foot_foreground = c(p.muted);

        k.tab_bar = c(p.sidebar);
        k.tab = c(p.sidebar);
        k.tab_active = c(p.bg);
        k.tab_foreground = c(p.muted);
        k.tab_active_foreground = c(p.text_strong);
        k.title_bar = c(p.sidebar);
        k.title_bar_border = c(p.border);
        k.status_bar = c(p.sidebar);
        k.status_bar_border = c(p.border);
        k.scrollbar = gpui_kit::transparent_black();
        k.scrollbar_thumb = c(p.muted).opacity(0.35);
        k.scrollbar_thumb_hover = c(p.muted).opacity(0.6);

        k.success = c(p.success);
        k.success_foreground = c(p.accent_fg);
        k.danger = c(p.danger);
        k.danger_foreground = c(p.text_strong);
        k.button_danger = c(p.danger);
        k.button_danger_foreground = c(p.text_strong);
        k.warning = c(p.warning);
        k.warning_foreground = c(p.accent_fg);
        k.info = c(p.info);

        t.mono_font_family = MONO.into();
        t.radius = px(5.);
    });
}
