//! 行详情里的二进制字段：类型 + 大小标题，下面是十六进制转储（前 256 字节）。
//! 识别与转储在 sqlkit::hexview（纯函数）；复制按钮复制完整十六进制（见 render_detail）。

use sqlkit::hexview;

use super::*;

const SHOWN: usize = 256;

impl Shell {
    pub(super) fn render_bytes_block(&self, b: &[u8], muted: Hsla, muted_fg: Hsla) -> AnyElement {
        let kind = hexview::sniff(b).map(|k| k.label().to_string()).unwrap_or_else(|| self.t("bin.unknown").to_string());
        let mut block = v_flex()
            .gap_1()
            .child(div().text_xs().font_weight(FontWeight::MEDIUM).child(format!("{} · {} B", kind, i18n::fmt_count(self.lang, b.len() as u64))))
            .child(
                v_flex().p_2().rounded_md().bg(muted).overflow_hidden().children(
                    hexview::dump(b, SHOWN, 8).into_iter().map(|l| div().font_family(crate::theme::MONO).text_xs().whitespace_nowrap().child(l)),
                ),
            );
        if b.len() > SHOWN {
            block = block.child(div().text_xs().text_color(muted_fg).child(trf(self.lang, "bin.truncated", &[&SHOWN.to_string()])));
        }
        block.into_any_element()
    }
}
