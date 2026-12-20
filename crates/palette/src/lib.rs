//! 配色令牌。设计决定（#1）：
//! - 唯一品牌色是琥珀（终端光标 / 磷光屏的颜色），用于主按钮、选中态、活动标签；
//! - 中性色是偏蓝的墨黑阶梯（深色）与冷灰阶梯（浅色），不用框架默认的 slate，也不用奶油底；
//! - 语义色（成功/危险/警告/信息）和品牌色分开，避免"琥珀 = 警告"的混淆。
//!
//! 为什么要测：配色是"选出来的"，不是随手填的。对比度写成测试，改色时不会悄悄把文字改得看不清。

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub id: &'static str,
    pub name: &'static str,
    pub dark: bool,
    pub bg: u32,          // 主工作区
    pub sidebar: u32,     // 侧栏（比主区更沉）
    pub surface: u32,     // 弹层、卡片
    pub surface_hi: u32,  // 悬停
    pub border: u32,
    pub text: u32,
    pub text_strong: u32,
    pub muted: u32,
    pub accent: u32,      // 琥珀填充（按钮底、色条）
    pub accent_fg: u32,   // 琥珀底上的字
    pub accent_text: u32, // 琥珀色文字（在 bg 上要可读）
    pub accent_tint: u32, // 选中行/悬停的淡琥珀底
    pub success: u32,
    pub danger: u32,
    pub warning: u32,
    pub info: u32,
    pub json: u32,
}

pub const DARK: Palette = Palette {
    id: "db_boy-dark",
    name: "db_boy Dark",
    dark: true,
    bg: 0x0E1114,
    sidebar: 0x090B0D,
    surface: 0x161A1F,
    surface_hi: 0x1D232A,
    border: 0x252C34,
    text: 0xD6DBE1,
    text_strong: 0xF1F4F7,
    muted: 0x808B98,
    accent: 0xF0A030,
    accent_fg: 0x1A1204,
    accent_text: 0xF0A030,
    accent_tint: 0x261E10,
    success: 0x4CC38A,
    danger: 0xF2666F,
    warning: 0xFF8A3D,
    info: 0x5AA9F0,
    json: 0x5CC8C0,
};

pub const LIGHT: Palette = Palette {
    id: "db_boy-light",
    name: "db_boy Light",
    dark: false,
    bg: 0xF5F6F7,
    sidebar: 0xEBEDEF,
    surface: 0xFFFFFF,
    surface_hi: 0xE4E8EB,
    border: 0xD6DBE0,
    text: 0x1B2128,
    text_strong: 0x0B0F13,
    muted: 0x59646F,
    accent: 0xF0A030,
    accent_fg: 0x1A1204,
    accent_text: 0x9A5800,
    accent_tint: 0xFBEBD0,
    success: 0x12805A,
    danger: 0xC8323C,
    warning: 0xA84E08,
    info: 0x1F6FBF,
    json: 0x0E7C75,
};

/// 内置主题预设。第一项是默认的 db_boy 深色；其余是流行的社区配色（各自保留自己的强调色）。
pub const PRESETS: &[Palette] = &[DARK, LIGHT, DRACULA, TOKYO_NIGHT, GRUVBOX, CATPPUCCIN];

pub fn by_id(id: &str) -> Option<&'static Palette> {
    PRESETS.iter().find(|p| p.id == id)
}

pub const DRACULA: Palette = Palette {
    id: "dracula",
    name: "Dracula",
    dark: true,
    bg: 0x282A36,
    sidebar: 0x21222C,
    surface: 0x343746,
    surface_hi: 0x3E4155,
    border: 0x44475A,
    text: 0xF8F8F2,
    text_strong: 0xFFFFFF,
    muted: 0x9AA5D0,
    accent: 0xBD93F9,
    accent_fg: 0x181822,
    accent_text: 0xBD93F9,
    accent_tint: 0x3A3556,
    success: 0x50FA7B,
    danger: 0xFF6E6E,
    warning: 0xFFB86C,
    info: 0x8BE9FD,
    json: 0x8BE9FD,
};

pub const TOKYO_NIGHT: Palette = Palette {
    id: "tokyo-night",
    name: "Tokyo Night",
    dark: true,
    bg: 0x1A1B26,
    sidebar: 0x16161E,
    surface: 0x24283B,
    surface_hi: 0x2F344D,
    border: 0x3B4261,
    text: 0xC0CAF5,
    text_strong: 0xE0E6FF,
    muted: 0x8991BC,
    accent: 0x7AA2F7,
    accent_fg: 0x10131F,
    accent_text: 0x7AA2F7,
    accent_tint: 0x1F263F,
    success: 0x9ECE6A,
    danger: 0xF7768E,
    warning: 0xE0AF68,
    info: 0x7DCFFF,
    json: 0x73DACA,
};

pub const GRUVBOX: Palette = Palette {
    id: "gruvbox",
    name: "Gruvbox",
    dark: true,
    bg: 0x282828,
    sidebar: 0x1D2021,
    surface: 0x34302F,
    surface_hi: 0x423D39,
    border: 0x504945,
    text: 0xEBDBB2,
    text_strong: 0xFBF1C7,
    muted: 0xB1A390,
    accent: 0xFABD2F,
    accent_fg: 0x1D2021,
    accent_text: 0xFABD2F,
    accent_tint: 0x393224,
    success: 0xB8BB26,
    danger: 0xFB5D4A,
    warning: 0xFE8019,
    info: 0x83A598,
    json: 0x8EC07C,
};

pub const CATPPUCCIN: Palette = Palette {
    id: "catppuccin-mocha",
    name: "Catppuccin Mocha",
    dark: true,
    bg: 0x1E1E2E,
    sidebar: 0x181825,
    surface: 0x2B2C3D,
    surface_hi: 0x373950,
    border: 0x45475A,
    text: 0xCDD6F4,
    text_strong: 0xF2F5FF,
    muted: 0x979DB5,
    accent: 0xCBA6F7,
    accent_fg: 0x181825,
    accent_text: 0xCBA6F7,
    accent_tint: 0x312B45,
    success: 0xA6E3A1,
    danger: 0xF38BA8,
    warning: 0xFAB387,
    info: 0x89B4FA,
    json: 0x94E2D5,
};

fn lin(c: u8) -> f64 {
    let c = c as f64 / 255.0;
    if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn luminance(rgb: u32) -> f64 {
    0.2126 * lin((rgb >> 16) as u8) + 0.7152 * lin((rgb >> 8) as u8) + 0.0722 * lin(rgb as u8)
}

/// WCAG 对比度，1.0 ~ 21.0
pub fn contrast(a: u32, b: u32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 选中单元格的高亮透明度。
/// 为什么不能不透明：表格组件把高亮层画在单元格内容上面，不透明就把格子里的字整个盖住（#26）。
pub const SELECTED_CELL_ALPHA: f32 = 0.35;

/// 把 `top` 以 `alpha` 的不透明度盖在 `bottom` 上，返回混合后的 0xRRGGBB。
pub fn blend(top: u32, bottom: u32, alpha: f32) -> u32 {
    let ch = |shift: u32| {
        let (t, b) = (((top >> shift) & 0xff) as f32, ((bottom >> shift) & 0xff) as f32);
        (t * alpha + b * (1.0 - alpha)).round().clamp(0.0, 255.0) as u32
    };
    ch(16) << 16 | ch(8) << 8 | ch(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn each(f: impl Fn(&Palette, &str)) {
        for p in PRESETS {
            f(p, p.id);
        }
    }

    #[test]
    fn preset_ids_are_unique_and_lookup_works() {
        let mut ids: Vec<_> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), PRESETS.len());
        assert_eq!(by_id("dracula").map(|p| p.name), Some("Dracula"));
        assert!(by_id("nope").is_none());
        assert_eq!(PRESETS[0].id, "db_boy-dark", "第一项必须是默认主题");
    }

    #[test]
    fn body_text_is_comfortably_readable_everywhere() {
        each(|p, n| {
            for (name, bg) in [("bg", p.bg), ("sidebar", p.sidebar), ("surface", p.surface)] {
                assert!(contrast(p.text, bg) >= 9.0, "{n}: text on {name} = {:.1}", contrast(p.text, bg));
                assert!(contrast(p.muted, bg) >= 4.5, "{n}: muted on {name} = {:.1}", contrast(p.muted, bg));
            }
        });
    }

    #[test]
    fn accent_works_as_fill_and_as_text() {
        each(|p, n| {
            assert!(contrast(p.accent_fg, p.accent) >= 7.0, "{n}: 琥珀按钮上的字 = {:.1}", contrast(p.accent_fg, p.accent));
            assert!(contrast(p.accent_text, p.bg) >= 4.5, "{n}: 琥珀文字 on bg = {:.1}", contrast(p.accent_text, p.bg));
            assert!(contrast(p.text, p.accent_tint) >= 9.0, "{n}: 选中行上的字 = {:.1}", contrast(p.text, p.accent_tint));
        });
    }

    #[test]
    fn semantic_colors_are_legible_as_text_on_bg() {
        each(|p, n| {
            for (name, c) in [("success", p.success), ("danger", p.danger), ("warning", p.warning), ("info", p.info), ("json", p.json)] {
                assert!(contrast(c, p.bg) >= 4.5, "{n}: {name} on bg = {:.1}", contrast(c, p.bg));
            }
        });
    }

    #[test]
    fn surfaces_are_distinguishable_from_each_other() {
        each(|p, n| {
            assert!(contrast(p.bg, p.sidebar) >= 1.03, "{n}: 侧栏与主区分不出来");
            assert!(contrast(p.border, p.bg) >= 1.1, "{n}: 边框看不见");
        });
    }

    #[test]
    fn brand_accent_is_not_a_semantic_color() {
        // 品牌琥珀不能和"警告"色撞车，否则用户分不清"这是品牌装饰"还是"这是告警"
        each(|p, n| assert_ne!(p.accent_text, p.warning, "{n}"));
        assert!(contrast(DARK.accent, DARK.warning) >= 1.0);
        assert!((DARK.accent >> 16) != (DARK.warning >> 16) || DARK.accent != DARK.warning);
    }

    // 选中格子后，高亮层盖在文字上：文字必须仍可读，高亮也要看得出来。
    // 错了在界面上就是点一下格子，里面的数据像消失了。
    #[test]
    fn selected_cell_keeps_text_readable_and_highlight_visible() {
        each(|p, n| {
            let text_under = blend(p.accent_tint, p.text, SELECTED_CELL_ALPHA);
            let bg_under = blend(p.accent_tint, p.bg, SELECTED_CELL_ALPHA);
            assert!(contrast(text_under, bg_under) >= 4.5, "{n}: 选中格子里的字 = {:.1}", contrast(text_under, bg_under));
            assert!(contrast(bg_under, p.bg) >= 1.02, "{n}: 选中高亮与背景分不出来 = {:.3}", contrast(bg_under, p.bg));
        });
    }

    #[test]
    fn blend_mixes_channels() {
        assert_eq!(blend(0xFFFFFF, 0x000000, 0.5), 0x808080);
        assert_eq!(blend(0x102030, 0xFFFFFF, 1.0), 0x102030);
        assert_eq!(blend(0x102030, 0xFFFFFF, 0.0), 0xFFFFFF);
    }
}
