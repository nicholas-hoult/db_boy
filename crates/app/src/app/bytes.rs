//! 行详情里的二进制字段：类型 + 大小（图片再加宽高）标题，PNG/JPEG/GIF/WebP 直接画出来，下面是十六进制转储（前 256 字节）。
//! 识别与转储在 sqlkit::hexview（纯函数）；复制按钮复制完整十六进制（见 render_detail）。

use std::sync::Arc;

use sqlkit::hexview::{self, Raster};

use super::*;

const SHOWN: usize = 256;
/// 预览框的最大尺寸
const BOX_W: f32 = 280.;
const BOX_H: f32 = 200.;
/// 太小的图（比如 16×16 图标）放大到最长边至少这么多，不然看不清
const MIN_SIDE: f32 = 64.;

impl Shell {
    pub(super) fn render_bytes_block(&self, b: &[u8], muted: Hsla, muted_fg: Hsla) -> AnyElement {
        let kind = hexview::sniff(b).map(|k| k.label().to_string()).unwrap_or_else(|| self.t("bin.unknown").to_string());
        let dims = hexview::dimensions(b);
        let title = match dims {
            Some((w, h)) => format!("{} · {} B · {}×{}", kind, i18n::fmt_count(self.lang, b.len() as u64), w, h),
            None => format!("{} · {} B", kind, i18n::fmt_count(self.lang, b.len() as u64)),
        };
        let mut block = v_flex().gap_1().child(div().text_xs().font_weight(FontWeight::MEDIUM).child(title));
        if let Some(r) = hexview::raster(b) {
            let format = match r {
                Raster::Png => ImageFormat::Png,
                Raster::Jpeg => ImageFormat::Jpeg,
                Raster::Gif => ImageFormat::Gif,
                Raster::Webp => ImageFormat::Webp,
            };
            let (w, h) = dims.map(|(w, h)| hexview::fit_size(w, h, BOX_W, BOX_H, MIN_SIDE)).unwrap_or((BOX_W, BOX_H));
            let failed = self.t("bin.decode_failed");
            block = block.child(
                div().p_1().rounded_md().bg(muted).child(
                    img(Arc::new(Image::from_bytes(format, b.to_vec())))
                        .w(px(w))
                        .h(px(h))
                        .object_fit(ObjectFit::Contain)
                        .with_fallback(move || div().text_xs().text_color(muted_fg).whitespace_nowrap().child(failed).into_any_element()),
                ),
            );
        }
        block = block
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
