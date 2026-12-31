//! The one way a frame reaches an encoder.

use rsmpeg::avcodec::AVCodecContext;
use rsmpeg::avutil::AVFrame;
use rsmpeg::ffi;

use crate::errors::NativeError;
use crate::ffi_helpers;

/// Send `frame` to `encoder`, or `None` to flush it.
///
/// A stream can change its format from one frame to the next, but an
/// encoder reads each frame in the format it was opened with. FFmpeg
/// checks only the size and pixel format of video, and that only since
/// 9.0.3. So a frame that differs from the encoder stops here.
pub(crate) fn send_frame(
    encoder: &mut AVCodecContext,
    frame: Option<&AVFrame>,
) -> Result<(), NativeError> {
    if let Some(frame) = frame {
        check_format(encoder, frame)?;
    }
    Ok(encoder.send_frame(frame)?)
}

fn check_format(encoder: &AVCodecContext, frame: &AVFrame) -> Result<(), NativeError> {
    if encoder.codec_type == ffi::AVMEDIA_TYPE_VIDEO {
        if (frame.width, frame.height, frame.format)
            == (encoder.width, encoder.height, encoder.pix_fmt)
        {
            return Ok(());
        }
        return Err(NativeError::new(
            "unsupported",
            "video frames change size or pixel format mid-stream",
        )
        .with_detail("frame", format!("{}x{}", frame.width, frame.height))
        .with_detail("encoder", format!("{}x{}", encoder.width, encoder.height)));
    }
    if (frame.format, frame.sample_rate) == (encoder.sample_fmt, encoder.sample_rate)
        && ffi_helpers::channel_layouts_equal(&frame.ch_layout, &encoder.ch_layout)
    {
        return Ok(());
    }
    let describe = |rate, channels| format!("{rate} Hz, {channels} channels");
    Err(NativeError::new(
        "unsupported",
        "audio frames change sample format, sample rate or channel layout mid-stream",
    )
    .with_detail(
        "frame",
        describe(frame.sample_rate, frame.ch_layout.nb_channels),
    )
    .with_detail(
        "encoder",
        describe(encoder.sample_rate, encoder.ch_layout.nb_channels),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsmpeg::avcodec::AVCodec;
    use rsmpeg::avutil::AVChannelLayout;

    fn audio_frame(format: i32, sample_rate: i32, channels: i32) -> AVFrame {
        let mut frame = AVFrame::new();
        frame.set_nb_samples(64);
        frame.set_format(format);
        frame.set_sample_rate(sample_rate);
        frame.set_ch_layout(AVChannelLayout::from_nb_channels(channels).into_inner());
        frame.get_buffer(0).unwrap();
        frame
    }

    #[test]
    fn takes_only_audio_in_the_format_of_the_encoder() {
        let codec = AVCodec::find_encoder(ffi::AV_CODEC_ID_PCM_S16LE).unwrap();
        let mut encoder = AVCodecContext::new(&codec);
        encoder.set_sample_fmt(ffi::AV_SAMPLE_FMT_S16);
        encoder.set_sample_rate(44_100);
        encoder.set_ch_layout(AVChannelLayout::from_nb_channels(2).into_inner());
        encoder.open(None).unwrap();

        for (format, rate, channels) in [
            (ffi::AV_SAMPLE_FMT_S16, 44_100, 1),
            (ffi::AV_SAMPLE_FMT_S16, 48_000, 2),
            (ffi::AV_SAMPLE_FMT_U8, 44_100, 2),
        ] {
            let frame = audio_frame(format, rate, channels);
            let err = send_frame(&mut encoder, Some(&frame)).unwrap_err();
            assert_eq!(err.r#type, "unsupported");
        }
        let frame = audio_frame(ffi::AV_SAMPLE_FMT_S16, 44_100, 2);
        send_frame(&mut encoder, Some(&frame)).unwrap();
    }

    #[test]
    fn takes_only_video_in_the_size_and_pixel_format_of_the_encoder() {
        let codec = AVCodec::find_encoder(ffi::AV_CODEC_ID_PNG).unwrap();
        let mut encoder = AVCodecContext::new(&codec);
        encoder.set_width(16);
        encoder.set_height(16);
        encoder.set_pix_fmt(ffi::AV_PIX_FMT_RGB24);
        encoder.set_time_base(ffi::AVRational { num: 1, den: 25 });
        encoder.open(None).unwrap();

        let video_frame = |width, height, format| {
            let mut frame = AVFrame::new();
            frame.set_width(width);
            frame.set_height(height);
            frame.set_format(format);
            frame.alloc_buffer().unwrap();
            frame
        };
        for (width, height, format) in [
            (8, 16, ffi::AV_PIX_FMT_RGB24),
            (16, 8, ffi::AV_PIX_FMT_RGB24),
            (16, 16, ffi::AV_PIX_FMT_GRAY8),
        ] {
            let frame = video_frame(width, height, format);
            let err = send_frame(&mut encoder, Some(&frame)).unwrap_err();
            assert_eq!(err.r#type, "unsupported");
        }
        let frame = video_frame(16, 16, ffi::AV_PIX_FMT_RGB24);
        send_frame(&mut encoder, Some(&frame)).unwrap();
    }
}
