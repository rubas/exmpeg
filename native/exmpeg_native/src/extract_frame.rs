//! Single-frame extraction: open an input, seek to a timestamp, decode
//! one video frame, optionally rescale via `swscale`, and write it as an
//! image (`.jpg`, `.png`, `.bmp`, …) via the `image2` muxer.
//!
//! Replaces `ffmpeg -ss T -i in -frames:v 1 out.jpg`. Built entirely on
//! rsmpeg's safe wrappers — no `unsafe` in this module.

use std::path::Path;

use rsmpeg::avcodec::{AVCodec, AVCodecContext};
use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput};
use rsmpeg::avutil::{AVDictionary, AVFrame, av_mul_q, av_rescale_q, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use rustler::{Env, NifMap};

use crate::atomic_output;
use crate::cancel::CancelGuard;
use crate::errors::NativeError;
use crate::input::start_in_tb;

#[derive(Debug, Default, NifMap)]
pub(crate) struct ExtractFrameOpts {
    /// Where the frame should be captured, in seconds from the start of
    /// the input. `0.0` for the first frame.
    pub(crate) timestamp_s: Option<f64>,
    /// Optional target width in pixels. When set without `:height`, the
    /// height is scaled proportionally.
    pub(crate) width: Option<i32>,
    /// Optional target height in pixels. When set without `:width`, the
    /// width is scaled proportionally.
    pub(crate) height: Option<i32>,
}

#[derive(Debug, NifMap)]
pub(crate) struct ExtractFrameStats {
    pub(crate) width: i32,
    pub(crate) height: i32,
    /// Pts of the extracted frame, in seconds from the start of the
    /// input like the `timestamp_s` option. `0.0` when the source stream
    /// carries no pts (`pts_known == false`); see `pts_known` to
    /// distinguish that from a frame at t=0.
    pub(crate) timestamp_s: f64,
    /// `true` when `timestamp_s` is derived from the source frame's
    /// pts; `false` when the source stream has no pts and the field
    /// falls back to `0.0`.
    pub(crate) pts_known: bool,
    pub(crate) codec: String,
}

pub(crate) fn extract_frame<Q: AsRef<Path>>(
    env: Env<'_>,
    source: crate::input::InputSource,
    output_path: Q,
    opts: &ExtractFrameOpts,
) -> Result<ExtractFrameStats, NativeError> {
    let output_path = output_path.as_ref();
    let out_url = atomic_output::to_cstring(output_path)?;

    let mut input = source.open()?;
    let mut cancel = CancelGuard::new(env);

    let (video_index, decoder_codec) = find_video_stream(&input)?;

    // Drop the immutable borrow before any mutable use of `input` (seek
    // / read_packet). `apply_codecpar` only reads the parameters block,
    // so collapsing it into this scope keeps the codecpar reference
    // off the stack afterwards.
    let stream_time_base = input.streams()[video_index].time_base;
    let stream_sar = input.streams()[video_index].sample_aspect_ratio;
    let mut decoder = AVCodecContext::new(&decoder_codec);
    {
        let codecpar = input.streams()[video_index].codecpar();
        decoder.apply_codecpar(&codecpar)?;
    }
    decoder.set_time_base(stream_time_base);
    decoder.open(None)?;

    let target_s = opts.timestamp_s.unwrap_or(0.0);
    let origin = start_in_tb(input.start_time, stream_time_base);
    let target_pts = origin.saturating_add(
        (target_s * f64::from(stream_time_base.den) / f64::from(stream_time_base.num)).round()
            as i64,
    );
    if target_s > 0.0 {
        seek_to_keyframe(&mut input, video_index, origin, target_pts, &mut cancel)?;
    }

    let frame = decode_target_frame(
        &mut input,
        &mut decoder,
        video_index,
        (target_s > 0.0).then_some(target_pts),
        &mut cancel,
    )?;

    let encoder_codec_id = pick_image_codec(output_path)?;
    let encoder_codec = AVCodec::find_encoder(encoder_codec_id).ok_or_else(|| {
        NativeError::new("unsupported", "encoder not built into FFmpeg")
            .with_detail("codec_id", format!("{encoder_codec_id:?}"))
    })?;

    let (target_w, target_h) = resolve_target_size(decoder.width, decoder.height, opts);
    let encoder_pix_fmt = pick_encoder_pix_fmt(&encoder_codec, decoder.pix_fmt);

    // Capture the source pts before transferring ownership into
    // `scale_frame` — the returned frame preserves it, but reporting it
    // back to the caller is clearer when we just remember the value.
    let source_pts = frame.pts;
    let scaled_frame = scale_frame(
        frame,
        decoder.pix_fmt,
        decoder.width,
        decoder.height,
        encoder_pix_fmt,
        target_w,
        target_h,
    )?;

    let mut encoder = AVCodecContext::new(&encoder_codec);
    encoder.set_width(target_w);
    encoder.set_height(target_h);
    encoder.set_pix_fmt(encoder_pix_fmt);
    encoder.set_time_base(ffi::AVRational { num: 1, den: 25 });
    // FFmpeg 8 tightened mjpeg's pix_fmt rules: encoding into a
    // non-full-range YUV (yuv420p) without lowering the standards
    // strictness returns AVERROR(EINVAL). `FF_COMPLIANCE_UNOFFICIAL`
    // matches what the `ffmpeg` CLI does by default for image output.
    encoder.set_strict_std_compliance(ffi::FF_COMPLIANCE_UNOFFICIAL);
    // Keep the source display aspect ratio in the JFIF density or PNG pHYs.
    encoder.set_sample_aspect_ratio(output_sar(stream_sar, &decoder, target_w, target_h));
    encoder.open(None)?;

    let mut output = AVFormatContextOutput::create(&out_url)?;
    let codec_name;
    {
        let mut out_stream = output.new_stream();
        out_stream.set_codecpar(encoder.extract_codecpar());
        out_stream.set_time_base(encoder.time_base);
        codec_name = encoder_codec.name().to_string_lossy().into_owned();
    }

    // image2 defaults to a filename pattern (`out%03d.jpg`) and warns
    // when one isn't found. `update=1` tells it the filename is literal
    // and the muxer should overwrite a single file - same flag the
    // `ffmpeg` CLI sets implicitly for `-frames:v 1`.
    let mut header_opts = Some(AVDictionary::new(c"update", c"1", 0));
    output.write_header(&mut header_opts)?;

    // The `None` flushes the encoder.
    for frame in [Some(&scaled_frame), None] {
        encoder.send_frame(frame)?;
        loop {
            match encoder.receive_packet() {
                Ok(mut packet) => {
                    packet.set_stream_index(0);
                    output.interleaved_write_frame(&mut packet)?;
                }
                Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => break,
                Err(err) => return Err(err.into()),
            }
        }
    }
    output.write_trailer()?;

    let (observed_pts, pts_known) = if source_pts == ffi::AV_NOPTS_VALUE {
        (0.0, false)
    } else {
        let secs = (source_pts - origin) as f64 * f64::from(stream_time_base.num)
            / f64::from(stream_time_base.den);
        (secs, true)
    };

    // The scale and the encode of a large image take seconds and check
    // nothing. A new guard, because `cancel` skips a check that comes
    // soon after its last one.
    CancelGuard::new(env).check()?;

    Ok(ExtractFrameStats {
        width: target_w,
        height: target_h,
        timestamp_s: observed_pts,
        pts_known,
        codec: codec_name,
    })
}

/// Sample aspect ratio of the still image. The container SAR wins over
/// the bitstream one, as in `av_guess_sample_aspect_ratio`. A resize that
/// is not proportional changes the pixel shape, so the scale factors fold
/// into the SAR the way the `scale` filter does and the display aspect
/// ratio stays. An unknown SAR (0/1) stays unknown.
fn output_sar(
    stream_sar: ffi::AVRational,
    decoder: &AVCodecContext,
    target_w: i32,
    target_h: i32,
) -> ffi::AVRational {
    let src_sar = if stream_sar.num > 0 {
        stream_sar
    } else {
        decoder.sample_aspect_ratio
    };
    av_mul_q(
        av_mul_q(src_sar, ra(decoder.width, target_w)),
        ra(target_h, decoder.height),
    )
}

fn find_video_stream(
    input: &AVFormatContextInput,
) -> Result<(usize, rsmpeg::avcodec::AVCodecRef<'static>), NativeError> {
    match input.find_best_stream(ffi::AVMEDIA_TYPE_VIDEO) {
        Ok(Some(pair)) => Ok(pair),
        Ok(None) => Err(NativeError::new(
            "invalid_request",
            "input contains no video stream",
        )),
        Err(err) => Err(err.into()),
    }
}

/// Seek to a keyframe at or before `target`. MPEG-TS has no index, so its
/// demuxer stops at the target itself, inside a GOP. The decoder then skips
/// to the next keyframe, or finds none before the end of the file. So step
/// back, twice as far each time, until a keyframe comes before the target.
/// Without one after `start`, decode from the first packet.
fn seek_to_keyframe(
    input: &mut AVFormatContextInput,
    video_index: usize,
    start: i64,
    target: i64,
    cancel: &mut CancelGuard<'_>,
) -> Result<(), NativeError> {
    let seek = |input: &mut AVFormatContextInput, from: i64| {
        let backward = ffi::AVSEEK_FLAG_BACKWARD as i32;
        // FLV fails on a seek before its first index entry.
        input
            .seek(video_index as i32, from, backward)
            .or_else(|_| input.seek(video_index as i32, start, backward))
    };
    // A second, or one tick where a tick is longer.
    let mut step = av_rescale_q(1, ra(1, 1), input.streams()[video_index].time_base).max(1);
    let mut from = target;
    while from > start {
        seek(input, from)?;
        if keyframe_comes_before(input, video_index, target, cancel)? {
            // The check read packets that the decoder needs.
            return Ok(seek(input, from)?);
        }
        from = from.saturating_sub(step);
        step = step.saturating_mul(2);
    }
    // The first packet can have a decode time before `start`.
    Ok(seek(input, i64::MIN / 2)?)
}

/// Whether the next keyframe of the video stream shows at or before `target`.
fn keyframe_comes_before(
    input: &mut AVFormatContextInput,
    video_index: usize,
    target: i64,
    cancel: &mut CancelGuard<'_>,
) -> Result<bool, NativeError> {
    while let Some(packet) = input.read_packet()? {
        cancel.check()?;
        if packet.stream_index as usize == video_index
            && packet.flags & ffi::AV_PKT_FLAG_KEY as i32 != 0
        {
            let shown = if packet.pts == ffi::AV_NOPTS_VALUE {
                packet.dts
            } else {
                packet.pts
            };
            return Ok(shown <= target);
        }
    }
    Ok(false)
}

fn decode_target_frame(
    input: &mut AVFormatContextInput,
    decoder: &mut AVCodecContext,
    video_index: usize,
    target_pts: Option<i64>,
    cancel: &mut CancelGuard<'_>,
) -> Result<AVFrame, NativeError> {
    // Without a target the first frame wins.
    let reached = |frame: &AVFrame| {
        let pts = if frame.pts == ffi::AV_NOPTS_VALUE {
            frame.best_effort_timestamp
        } else {
            frame.pts
        };
        target_pts.is_none_or(|target| pts >= target)
    };

    // Track the most recently decoded frame so that a request past the
    // end of the file still returns the closest available frame rather
    // than an error. For codecs with no decoder delay (mjpeg, png) the
    // flush phase emits nothing, so the fallback has to be primed in
    // the main loop too.
    let mut last_seen: Option<AVFrame> = None;

    while let Some(packet) = input.read_packet()? {
        cancel.check()?;
        if packet.stream_index as usize != video_index {
            continue;
        }

        decoder.send_packet(Some(&packet))?;

        loop {
            match decoder.receive_frame() {
                Ok(frame) => {
                    if reached(&frame) {
                        return Ok(frame);
                    }
                    last_seen = Some(frame);
                }
                Err(RsmpegError::DecoderDrainError | RsmpegError::DecoderFlushedError) => break,
                Err(err) => return Err(err.into()),
            }
        }
    }

    // Flush the decoder and drain every buffered frame. Codecs with
    // decoder delay (B-frames, certain audio codecs) return more than
    // one frame after `send_packet(None)`; the single-call version
    // could return an earlier frame before the buffered target frame
    // was emitted.
    decoder.send_packet(None)?;
    loop {
        match decoder.receive_frame() {
            Ok(frame) => {
                if reached(&frame) {
                    return Ok(frame);
                }
                last_seen = Some(frame);
            }
            Err(RsmpegError::DecoderDrainError | RsmpegError::DecoderFlushedError) => break,
            Err(err) => return Err(err.into()),
        }
    }

    if let Some(frame) = last_seen {
        return Ok(frame);
    }

    Err(NativeError::new(
        "decode_error",
        "decoder produced no frames at or after the requested timestamp",
    ))
}

fn pick_image_codec(output_path: &Path) -> Result<ffi::AVCodecID, NativeError> {
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    match ext.as_deref() {
        Some("jpg" | "jpeg") => Ok(ffi::AV_CODEC_ID_MJPEG),
        Some("png") => Ok(ffi::AV_CODEC_ID_PNG),
        Some("bmp") => Ok(ffi::AV_CODEC_ID_BMP),
        Some("webp") => Ok(ffi::AV_CODEC_ID_WEBP),
        Some(other) => Err(NativeError::new(
            "invalid_request",
            "unsupported image extension; use .jpg, .png, .bmp or .webp",
        )
        .with_detail("extension", other.to_owned())),
        None => Err(NativeError::new(
            "invalid_request",
            "output path must have a recognised image extension (.jpg, .png, .bmp, .webp)",
        )),
    }
}

fn pick_encoder_pix_fmt(codec: &rsmpeg::avcodec::AVCodecRef<'static>, src: i32) -> i32 {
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

fn resolve_target_size(src_w: i32, src_h: i32, opts: &ExtractFrameOpts) -> (i32, i32) {
    match (opts.width, opts.height) {
        (Some(w), Some(h)) => (round_even(w), round_even(h)),
        (Some(w), None) => {
            let scaled = (i64::from(w) * i64::from(src_h) / i64::from(src_w.max(1))) as i32;
            (round_even(w), round_even(scaled))
        }
        (None, Some(h)) => {
            let scaled = (i64::from(h) * i64::from(src_w) / i64::from(src_h.max(1))) as i32;
            (round_even(scaled), round_even(h))
        }
        // No resize requested: still snap the source dimensions to
        // even values. Encoders targeting yuv420p (the default pix_fmt
        // for h264 / jpeg / png) reject odd width or height, which
        // happens with a few oddly-cropped source files in the wild.
        (None, None) => (round_even(src_w), round_even(src_h)),
    }
}

#[inline]
fn round_even(n: i32) -> i32 {
    // Round down to the nearest even value, clamping to 2 for inputs
    // <= 1. `1 & !1` is 0 (which is an invalid video dimension), so the
    // guard must catch 1 as well as 0 and negative values.
    if n <= 1 { 2 } else { n & !1 }
}

#[allow(clippy::too_many_arguments)]
fn scale_frame(
    src: AVFrame,
    src_pix_fmt: i32,
    src_w: i32,
    src_h: i32,
    dst_pix_fmt: i32,
    dst_w: i32,
    dst_h: i32,
) -> Result<AVFrame, NativeError> {
    // No conversion needed: the decoded frame already matches the
    // encoder's pix_fmt and target dimensions. We own the frame here,
    // so handing it on saves an allocation and avoids needing a copy.
    if src_pix_fmt == dst_pix_fmt && src_w == dst_w && src_h == dst_h {
        return Ok(src);
    }

    let mut sws = SwsContext::get_context(
        src_w,
        src_h,
        src_pix_fmt,
        dst_w,
        dst_h,
        dst_pix_fmt,
        rsmpeg::ffi::SWS_BILINEAR,
        None,
        None,
        None,
    )
    .ok_or_else(|| NativeError::new("runtime_error", "failed to allocate sws context"))?;

    let mut dst = AVFrame::new();
    dst.set_width(dst_w);
    dst.set_height(dst_h);
    dst.set_format(dst_pix_fmt);
    dst.alloc_buffer()?;

    sws.scale_frame(&src, 0, src_h, &mut dst)?;
    dst.set_pts(src.pts);
    Ok(dst)
}
