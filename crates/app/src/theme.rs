//! 把 `palette` 的令牌落到 gpui-kit 的主题上，并注册打包的等宽字体。
//! 界面里所有颜色都来自 `cx.theme()`，不在视图里写死十六进制（连接色条除外，那是用户数据）。

use std::borrow::Cow;

use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use palette::Palette;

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

fn hex(v: u32) -> String {
    format!("#{:06X}", v & 0xFFFFFF)
}

/// 代码高亮配色：全部取自调色板，换主题时编辑器和界面一起变，不再用组件库自带的一套。
/// 分工：关键字 = 品牌琥珀（粗），函数 = info，字符串 = success，数字/布尔 = warning，类型 = json 青，
/// 注释 = muted 斜体，标识符保持正文色，标点退成 muted，让 SQL 的骨架（关键字）最醒目。
pub fn highlight_theme(p: &Palette) -> Result<HighlightTheme, String> {
    let st = |color: u32, style: Option<&str>, weight: Option<u16>| {
        let mut m = serde_json::json!({ "color": hex(color) });
        if let Some(s) = style {
            m["font_style"] = s.into();
        }
        if let Some(w) = weight {
            m["font_weight"] = w.into();
        }
        m
    };
    let v = serde_json::json!({
        "name": p.name,
        "appearance": if p.dark { "dark" } else { "light" },
        "style": {
            "editor.foreground": hex(p.text),
            "editor.line_number": hex(p.muted),
            "editor.active_line_number": hex(p.text_strong),
            "editor.active_line.background": hex(p.surface),
            "syntax": {
                "keyword": st(p.accent_text, None, Some(500)),
                "function": st(p.info, None, None),
                "string": st(p.success, None, None),
                "string.escape": st(p.warning, None, None),
                "number": st(p.warning, None, None),
                "boolean": st(p.warning, None, None),
                "constant": st(p.warning, None, None),
                "type": st(p.json, None, None),
                "comment": st(p.muted, Some("italic"), None),
                "comment_doc": st(p.muted, Some("italic"), None),
                "operator": st(p.muted, None, None),
                "punctuation": st(p.muted, None, None),
                "punctuation.bracket": st(p.muted, None, None),
                "punctuation.delimiter": st(p.muted, None, None),
                "variable": st(p.text, None, None),
                "property": st(p.text, None, None),
                "attribute": st(p.json, None, None),
                "label": st(p.json, None, None)
            }
        }
    });
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// 用某个配色预设覆盖默认主题（先切到对应明暗，再覆盖颜色）。
pub fn apply(cx: &mut App, p: &Palette) {
    Theme::change(if p.dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    let (dark, p) = (p.dark, *p);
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
        k.table_even = c(p.bg).blend(c(p.surface).opacity(0.55));
        k.table_head = c(p.surface);
        k.table_head_foreground = c(p.muted);
        k.table_hover = c(p.surface);
        // 表格组件把选中高亮画在内容上面，必须半透明，否则盖住格子里的字（#26）
        k.table_active = c(p.accent_tint).opacity(palette::SELECTED_CELL_ALPHA);
        k.table_active_border = c(p.accent);
        k.table_row_border = c(p.border).opacity(0.3);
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

        match highlight_theme(&p) {
            Ok(h) => t.highlight_theme = std::sync::Arc::new(h),
            Err(e) => eprintln!("高亮配色生成失败，沿用默认：{e}"),
        }
        t.mono_font_family = MONO.into();
        t.radius = px(5.);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::highlighter::ThemeStyle;

    fn color_of(s: Option<ThemeStyle>) -> Option<Hsla> {
        s.and_then(|s| HighlightStyle::from(s).color)
    }

    /// 为什么测：高亮配色是 JSON 反序列化出来的，字段名或颜色格式写错会静默回退成组件库默认色（上线后才发现"高亮没统一"）。
    /// 这里确认：每个内置主题都能生成，且关键字取的是该主题自己的强调色。
    #[::core::prelude::v1::test]
    fn highlight_theme_follows_every_palette() {
        for p in palette::PRESETS {
            let h = highlight_theme(p).unwrap_or_else(|e| panic!("{} 高亮主题生成失败：{e}", p.id));
            assert_eq!(color_of(h.keyword), Some(c(p.accent_text)), "{} 关键字颜色", p.id);
            assert_eq!(color_of(h.string), Some(c(p.success)), "{} 字符串颜色", p.id);
            assert_eq!(color_of(h.comment), Some(c(p.muted)), "{} 注释颜色", p.id);
            assert_ne!(color_of(h.keyword), color_of(h.string), "{} 关键字与字符串必须可区分", p.id);
        }
    }
}
