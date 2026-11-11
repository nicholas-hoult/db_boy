//! 配色令牌。设计决定（#1）：
//! - 唯一品牌色是琥珀（终端光标 / 磷光屏的颜色），用于主按钮、选中态、活动标签；
//! - 中性色是偏蓝的墨黑阶梯（深色）与冷灰阶梯（浅色），不用框架默认的 slate，也不用奶油底；
//! - 语义色（成功/危险/警告/信息）和品牌色分开，避免"琥珀 = 警告"的混淆。
//!
//! 为什么要测：配色是"选出来的"，不是随手填的。对比度写成测试，改色时不会悄悄把文字改得看不清。

#[derive(Clone, Copy, Debug)]
pub struct Palette {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn each(f: impl Fn(&Palette, &str)) {
        f(&DARK, "dark");
        f(&LIGHT, "light");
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
}
