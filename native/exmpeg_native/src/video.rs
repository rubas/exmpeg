//! Shared helpers for the paths that encode video frames
//! (`extract_frame`, `transcode`).

use rsmpeg::avcodec::AVCodecRef;

pub(crate) fn pick_pix_fmt(codec: &AVCodecRef<'static>, src: i32) -> i32 {
    if let Some(fmts) = codec.pix_fmts() {
        if fmts.contains(&src) {
            return src;
        }
        if let Some(first) = fmts.first() {
            return *first;
        }
    }
    src
}

/// The output size for the requested width and height. A missing one
/// follows from the source aspect ratio. Both are even, also without a
/// resize, because encoders that take yuv420p reject an odd size.
pub(crate) fn resolve_target_size(
    src_w: i32,
    src_h: i32,
    w: Option<i32>,
    h: Option<i32>,
) -> (i32, i32) {
    let (w, h) = match (w, h) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => {
            let h = (i64::from(w) * i64::from(src_h) / i64::from(src_w.max(1))) as i32;
            (w, h)
        }
        (None, Some(h)) => {
            let w = (i64::from(h) * i64::from(src_w) / i64::from(src_h.max(1))) as i32;
            (w, h)
        }
        (None, None) => (src_w, src_h),
    };
    (round_even(w), round_even(h))
}

fn round_even(n: i32) -> i32 {
    // Round down to the nearest even value, clamping to 2 for inputs
    // <= 1. `1 & !1` is 0 (which is an invalid video dimension), so the
    // guard must catch 1 as well as 0 and negative values.
    if n <= 1 { 2 } else { n & !1 }
}
