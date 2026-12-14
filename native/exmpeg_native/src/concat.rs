//! Concatenation of multiple inputs into one output container without
//! re-encoding. Replaces `ffmpeg -f concat -i list.txt -c copy out`.
//!
//! Every input is opened, checked against the first input, and closed
//! before the first packet is written. The copy then reopens the inputs
//! one at a time, stream-copies their packets to the output, and moves
//! pts/dts from the input's own start time to the cumulative duration of
//! the preceding inputs, so the resulting timeline starts at zero and has
//! no gap at a join.
//!
//! All inputs must share the same stream layout (same number of streams,
//! same codec id per stream index) and the same codec parameters: the
//! same profile per stream, sample rate, sample format, and channel
//! layout per audio stream, size, pixel format, sample aspect ratio, and
//! H.264 or HEVC parameter sets per video stream, and the data of each
//! attachment. A parameter that the probe left unset is not compared.
//! Mismatches return
//! `:invalid_request`.

use std::ffi::CStr;
use std::path::Path;

use rsmpeg::avcodec::AVCodecParameters;
use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput, AVOutputFormat, AVStream};
use rsmpeg::avutil::{av_cmp_q, av_rescale_q, get_pix_fmt_name, get_sample_fmt_name};
use rsmpeg::ffi;
use rustler::types::LocalPid;
use rustler::{Env, NifMap};

use crate::atomic_output;
use crate::cancel::CancelGuard;
use crate::errors::NativeError;
use crate::ffi_helpers;
use crate::progress::ProgressEmitter;
use crate::remux::{add_copy_stream, copy_sample_aspect_ratio};

const AV_TIME_BASE_Q: ffi::AVRational = ffi::AVRational {
    num: 1,
    den: ffi::AV_TIME_BASE as i32,
};

#[derive(Default, NifMap)]
pub(crate) struct ConcatOpts {
    /// Optional pid that receives throttled `{:exmpeg_progress, %{...}}`
    /// messages during the copy loop.
    pub(crate) progress: Option<LocalPid>,
}

#[derive(Debug, NifMap)]
pub(crate) struct ConcatStats {
    pub(crate) packets_written: u64,
    pub(crate) inputs_joined: u32,
    pub(crate) streams_copied: u32,
    pub(crate) duration_s: f64,
}

pub(crate) fn concat<P: AsRef<Path>>(
    env: Env<'_>,
    sources: &[crate::input::InputSource],
    output_path: P,
    opts: &ConcatOpts,
) -> Result<ConcatStats, NativeError> {
    if sources.is_empty() {
        return Err(NativeError::new(
            "invalid_request",
            "concat requires at least one input",
        ));
    }

    let output_path = output_path.as_ref();
    let out_url = atomic_output::to_cstring(output_path)?;

    // No muxer matches the output extension: surface `unsupported` rather
    // than the generic io_error `create` would otherwise produce.
    if AVOutputFormat::guess_format(None, Some(&out_url), None).is_none() {
        return Err(
            NativeError::new("unsupported", "no muxer for the output extension")
                .with_detail("output", output_path.display().to_string()),
        );
    }

    let mut output = AVFormatContextOutput::create(&out_url)?;
    let mut cancel = CancelGuard::new(env);

    // Check every input before the first packet is written: stream copy
    // writes the first input's codec parameters into the output header,
    // so a later input that differs would be corrupt. Each checked input
    // is closed again, so only two inputs are open at any time.
    let first = open_input(&sources[0])?;
    for source in &sources[1..] {
        cancel.check()?;
        assert_layout_matches(&first, &open_input(source)?, &source.describe())?;
    }

    for in_stream in first.streams() {
        add_copy_stream(&mut output, in_stream);
    }
    let streams_copied = first.streams().len();

    let mut header_opts = None;
    output
        .write_header(&mut header_opts)
        .map_err(crate::errors::classify_write_header_error)?;

    // Snapshot the muxer's chosen output time_base. Some muxers (notably
    // mp4) override what we requested at new_stream time; we rescale
    // every packet into the actual time_base before writing.
    let out_time_bases: Vec<ffi::AVRational> =
        output.streams().iter().map(|s| s.time_base).collect();

    // Cumulative offset per stream, in that stream's output time_base.
    let mut pts_offset: Vec<i64> = vec![0; streams_copied];
    let mut ends = vec![StreamEnd::default(); streams_copied];
    let mut packets_written: u64 = 0;
    let mut total_duration_s: f64 = 0.0;
    // For concat the input duration is unknown up front (we'd need to
    // sum every input's container duration before opening), so report
    // `0.0` and let the caller infer progress from packet count.
    let mut progress = ProgressEmitter::new(env, opts.progress, "concat", 0.0);

    // The copy reopens the checked inputs one at a time.
    for input in std::iter::once(Ok(first)).chain(sources[1..].iter().map(open_input)) {
        let mut input = input?;
        process_input(
            &mut input,
            &mut output,
            &out_time_bases,
            &pts_offset,
            &mut ends,
            &mut packets_written,
            &mut cancel,
        )?;
        advance_offsets(
            &input,
            &out_time_bases,
            &mut pts_offset,
            &ends,
            &mut total_duration_s,
        );
        progress.tick(packets_written, total_duration_s);
    }

    output.write_trailer()?;
    progress.finish(packets_written, total_duration_s);

    Ok(ConcatStats {
        packets_written,
        inputs_joined: sources.len() as u32,
        streams_copied: streams_copied as u32,
        duration_s: total_duration_s,
    })
}

fn open_input(source: &crate::input::InputSource) -> Result<AVFormatContextInput, NativeError> {
    source
        .clone()
        .open()
        .map_err(|e| e.with_detail("path", source.describe()))
}

/// The written packets of a stream so far, in its output time_base.
#[derive(Clone, Copy, Default)]
struct StreamEnd {
    /// The dts of the last packet. The next one must decode after it.
    dts: Option<i64>,
    /// The latest pts plus duration. The next input starts there when
    /// its container has no duration.
    present: Option<i64>,
}

fn process_input(
    input: &mut AVFormatContextInput,
    output: &mut AVFormatContextOutput,
    out_time_bases: &[ffi::AVRational],
    pts_offset: &[i64],
    ends: &mut [StreamEnd],
    packets_written: &mut u64,
    cancel: &mut CancelGuard<'_>,
) -> Result<(), NativeError> {
    // Move the input to a zero origin before the cumulative offset, as
    // `ffmpeg -f concat` does. An MPEG-TS capture or an MP4 with an
    // edit-list offset starts well after zero, and that start would
    // otherwise stay in the join as a gap. One origin for the whole
    // container, not one per stream, so the streams of an input keep
    // their offsets to each other.
    let start_time = if input.start_time == ffi::AV_NOPTS_VALUE {
        0
    } else {
        input.start_time
    };
    let origin: Vec<i64> = out_time_bases
        .iter()
        .map(|&tb| av_rescale_q(start_time, AV_TIME_BASE_Q, tb))
        .collect();
    // Where each stream's next packet decodes in this input. None before
    // its first packet.
    let mut next_dts: Vec<Option<NextDts>> = vec![None; out_time_bases.len()];
    // How far past the last dts of a stream the next one must be. The
    // muxer takes an equal dts in a subtitle or data stream, and in every
    // stream of a muxer that allows it, such as Matroska.
    let nonstrict = output.oformat().flags & ffi::AVFMT_TS_NONSTRICT as i32 != 0;
    let dts_step: Vec<i64> = output
        .streams()
        .iter()
        .map(|stream| {
            let kind = stream.codecpar().codec_type;
            i64::from(
                !(nonstrict
                    || kind == ffi::AVMEDIA_TYPE_SUBTITLE
                    || kind == ffi::AVMEDIA_TYPE_DATA),
            )
        })
        .collect();
    while let Some(mut packet) = input.read_packet()? {
        cancel.check()?;
        let idx = packet.stream_index as usize;
        if idx >= out_time_bases.len() {
            continue;
        }
        let in_tb = input.streams()[idx].time_base;
        let out_tb = out_time_bases[idx];

        // Rescale into the output time_base first, then offset (also in
        // output time_base). Mixing scales by applying the offset before
        // the rescale loses monotonicity whenever in_tb and out_tb
        // differ.
        packet.rescale_ts(in_tb, out_tb);

        let offset = pts_offset[idx] - origin[idx];
        if packet.pts != ffi::AV_NOPTS_VALUE {
            packet.set_pts(packet.pts + offset);
        }
        if packet.dts != ffi::AV_NOPTS_VALUE {
            packet.set_dts(packet.dts + offset);
        }

        let duration = packet.duration.max(1);

        // Matroska stores no dts, so its demuxer leaves the dts of the
        // first frames of a B-frame stream unset. Left unset, the muxer
        // guesses from the pts of the previous input and writes a dts
        // that goes backward.
        if packet.dts == ffi::AV_NOPTS_VALUE && packet.pts != ffi::AV_NOPTS_VALUE {
            let delay = i64::from(input.streams()[idx].codecpar().video_delay);
            packet.set_dts(NextDts::predict(next_dts[idx], packet.pts, duration, delay));
        }

        if packet.dts != ffi::AV_NOPTS_VALUE {
            // Step from the dts before a join moves it, so the predicted
            // frames after it stay before the first frame's pts.
            next_dts[idx] = Some(NextDts::after(next_dts[idx], packet.dts, duration));

            // At a join, AAC priming (a negative first pts) or the decode
            // delay of B-frames can put a packet at or before the last
            // one of the previous input. As the ffmpeg CLI does, move
            // just that packet to the first dts the muxer takes, with its
            // pts no earlier than its dts. Shifting the packets after it
            // as well would add a delay at every join.
            if let Some(last) = ends[idx].dts
                && packet.dts < last + dts_step[idx]
            {
                packet.set_dts(last + dts_step[idx]);
                if packet.pts != ffi::AV_NOPTS_VALUE {
                    packet.set_pts(packet.pts.max(packet.dts));
                }
            }

            let shown = if packet.pts == ffi::AV_NOPTS_VALUE {
                packet.dts
            } else {
                packet.pts
            };
            let end = &mut ends[idx];
            end.dts = Some(packet.dts);
            end.present = Some(
                end.present
                    .map_or(shown + duration, |p| p.max(shown + duration)),
            );
        }
        packet.set_stream_index(idx as i32);

        // `write_frame` (non-interleaved) is required across input
        // boundaries: libavformat's interleaved buffer reorders packets
        // across calls by dts, so the buffered tail of input N gets
        // flushed AFTER we begin adjusting offsets for input N+1, which
        // surfaces as non-monotonic dts. Each input is already correctly
        // interleaved by the demuxer, so handing packets to the muxer in
        // arrival order produces a valid output.
        output.write_frame(&mut packet)?;
        *packets_written += 1;
    }
    Ok(())
}

/// Where the next packet of a stream decodes in one input, for a packet
/// that comes without a dts. The first frame decodes `video_delay` frame
/// steps before it shows, as the ffmpeg CLI predicts, and each later one
/// a step after the one before it.
#[derive(Clone, Copy)]
struct NextDts {
    dts: i64,
    step: i64,
}

impl NextDts {
    /// The dts of a packet that has none, at `pts` for `duration`.
    fn predict(next: Option<Self>, pts: i64, duration: i64, delay: i64) -> i64 {
        next.map_or(pts - delay * duration, |next| next.dts)
    }

    /// The dts after a packet at `dts`. The step is the duration of the
    /// stream's first frame in the input. A later frame's duration says
    /// nothing about when the next one decodes: in decode order a P-frame
    /// comes before the B-frames that show before it, so its duration, if
    /// long, would put their dts past their pts.
    fn after(next: Option<Self>, dts: i64, duration: i64) -> Self {
        let step = next.map_or(duration, |next| next.step);
        Self {
            dts: dts + step,
            step,
        }
    }
}

fn advance_offsets(
    input: &AVFormatContextInput,
    out_time_bases: &[ffi::AVRational],
    pts_offset: &mut [i64],
    ends: &[StreamEnd],
    total_duration_s: &mut f64,
) {
    let duration_ticks = input.duration; // in AV_TIME_BASE units.
    if duration_ticks > 0 {
        // Container duration is known: use it as the increment for every
        // stream. This sidesteps per-packet bookkeeping (which is fragile
        // across timestamp gaps, dts-leading-pts B-frame streams, and
        // packets with `AV_NOPTS_VALUE`).
        let dur_s = duration_ticks as f64 / f64::from(ffi::AV_TIME_BASE);
        *total_duration_s += dur_s;
        for (idx, tb) in out_time_bases.iter().enumerate() {
            let increment = (dur_s * f64::from(tb.den) / f64::from(tb.num)).round() as i64;
            pts_offset[idx] += increment;
        }
        return;
    }

    // Unknown container duration (mkv/webm from a non-seekable sink:
    // MediaRecorder, an interrupted capture). `process_input` tracks
    // the presentation end of every stream: its latest pts plus that
    // packet's duration, the absolute output-time end this input reached.
    // Advance the offset to that end so the next input starts cleanly
    // after it.
    //
    // Use one segment end - the latest end across all streams - and
    // advance *every* stream to it, mirroring the known-duration path
    // (which adds the same increment to each stream). Advancing each
    // stream to its own end instead would offset streams by different
    // wall-clock amounts when they end at slightly different times (audio
    // is often a little shorter than video because of encoder padding),
    // so the next input's audio would start before/after its video and
    // the segment boundary would lose A/V sync.
    let mut segment_end_s = *total_duration_s;
    for (end, tb) in ends.iter().zip(out_time_bases) {
        if let Some(present) = end.present {
            let present_s = present as f64 * f64::from(tb.num) / f64::from(tb.den);
            if present_s > segment_end_s {
                segment_end_s = present_s;
            }
        }
    }
    for (idx, tb) in out_time_bases.iter().enumerate() {
        let end_ticks = (segment_end_s * f64::from(tb.den) / f64::from(tb.num)).round() as i64;
        // Never move an offset backwards.
        if end_ticks > pts_offset[idx] {
            pts_offset[idx] = end_ticks;
        }
    }
    *total_duration_s = segment_end_s;
}

fn assert_layout_matches(
    first: &AVFormatContextInput,
    input: &AVFormatContextInput,
    path: &str,
) -> Result<(), NativeError> {
    if input.streams().len() != first.streams().len() {
        return Err(NativeError::new(
            "invalid_request",
            "input stream count does not match the first input",
        )
        .with_detail("path", path.to_owned())
        .with_detail("field", "stream_count")
        .with_detail("expected", first.streams().len().to_string())
        .with_detail("got", input.streams().len().to_string()));
    }
    for (idx, (a, b)) in first.streams().iter().zip(input.streams()).enumerate() {
        if let Some((field, expected, got)) = stream_mismatch(a, b) {
            return Err(NativeError::new(
                "invalid_request",
                format!("input stream {field} does not match the first input"),
            )
            .with_detail("path", path.to_owned())
            .with_detail("stream", idx.to_string())
            .with_detail("field", field)
            .with_detail("expected", expected)
            .with_detail("got", got));
        }
    }
    Ok(())
}

/// The first parameter in which the stream `got` differs from `expected`,
/// as `(field, expected, got)`. Packets are rescaled to the output time
/// base, but their payloads are copied as they are, so every parameter a
/// decoder reads from the header must match. A parameter the probe left
/// unset (unknown profile, zero size, rate, or aspect ratio, no format, no
/// channels) is not compared, as `ffmpeg -f concat` joins such inputs.
fn stream_mismatch(
    expected_stream: &AVStream,
    got_stream: &AVStream,
) -> Option<(&'static str, String, String)> {
    let (expected_par, got_par) = (expected_stream.codecpar(), got_stream.codecpar());
    let (expected, got): (&AVCodecParameters, &AVCodecParameters) = (&expected_par, &got_par);
    let known = |e: i32, g: i32, unset: i32| e != unset && g != unset && e != g;
    let int = |field, e: i32, g: i32, unset| {
        known(e, g, unset).then(|| (field, e.to_string(), g.to_string()))
    };
    let named = |field, e: i32, g: i32, name: fn(i32) -> Option<&'static CStr>| {
        let show =
            |v: i32| name(v).map_or_else(|| v.to_string(), |c| c.to_string_lossy().into_owned());
        known(e, g, -1).then(|| (field, show(e), show(g)))
    };
    let layout = |p: &AVCodecParameters| {
        p.ch_layout()
            .describe()
            .map_or_else(|_| String::new(), |c| c.to_string_lossy().into_owned())
    };
    // The output shows every input at the first input's ratio, so a later
    // input with another one would play stretched.
    let (e_sar, g_sar) = (
        copy_sample_aspect_ratio(expected_stream),
        copy_sample_aspect_ratio(got_stream),
    );
    let ratio = |sar: ffi::AVRational| format!("{}:{}", sar.num, sar.den);
    let (e_layout, g_layout) = (&expected.ch_layout, &got.ch_layout);
    // A layout with unspecified order (a plain WAVEFORMATEX header) carries
    // only a channel count, so it matches any layout with that count.
    let layout_differs = if e_layout.order == ffi::AV_CHANNEL_ORDER_UNSPEC
        || g_layout.order == ffi::AV_CHANNEL_ORDER_UNSPEC
    {
        known(e_layout.nb_channels, g_layout.nb_channels, 0)
    } else {
        !ffi_helpers::channel_layouts_equal(e_layout, g_layout)
    };
    // Stream copy keeps only the first input's out-of-band parameter sets
    // (an avcC or hvcC record, version byte 1). Annex B extradata is not
    // compared: those streams repeat their parameter sets in band.
    let (e_extra, g_extra) = (
        ffi_helpers::extradata(expected),
        ffi_helpers::extradata(got),
    );
    let config_records = matches!(
        expected.codec_id,
        ffi::AV_CODEC_ID_H264 | ffi::AV_CODEC_ID_HEVC
    ) && e_extra.first() == Some(&1)
        && g_extra.first() == Some(&1);

    (expected.codec_id != got.codec_id)
        .then(|| {
            let name = |id| ffi_helpers::codec_name(id).to_string_lossy().into_owned();
            ("codec_id", name(expected.codec_id), name(got.codec_id))
        })
        .or_else(|| {
            int(
                "profile",
                expected.profile,
                got.profile,
                ffi::AV_PROFILE_UNKNOWN,
            )
        })
        .or_else(|| match expected.codec_type {
            ffi::AVMEDIA_TYPE_AUDIO => int("sample_rate", expected.sample_rate, got.sample_rate, 0)
                .or_else(|| {
                    named(
                        "sample_format",
                        expected.format,
                        got.format,
                        get_sample_fmt_name,
                    )
                })
                .or_else(|| {
                    layout_differs.then(|| ("channel_layout", layout(expected), layout(got)))
                }),
            ffi::AVMEDIA_TYPE_VIDEO => int("width", expected.width, got.width, 0)
                .or_else(|| int("height", expected.height, got.height, 0))
                .or_else(|| {
                    named(
                        "pixel_format",
                        expected.format,
                        got.format,
                        get_pix_fmt_name,
                    )
                })
                .or_else(|| {
                    (e_sar.num != 0 && g_sar.num != 0 && av_cmp_q(e_sar, g_sar) != 0)
                        .then(|| ("sample_aspect_ratio", ratio(e_sar), ratio(g_sar)))
                })
                .or_else(|| {
                    (config_records && e_extra != g_extra).then(|| {
                        (
                            "extradata",
                            format!("{e_extra:02x?}"),
                            format!("{g_extra:02x?}"),
                        )
                    })
                }),
            // Stream copy writes only the first input's attachments, such
            // as the fonts of its subtitles, so a later input with another
            // font would lose it.
            ffi::AVMEDIA_TYPE_ATTACHMENT => (e_extra != g_extra).then(|| {
                (
                    "attachment",
                    filename(expected_stream),
                    filename(got_stream),
                )
            }),
            _ => None,
        })
}

/// The file name tag of an attachment stream, empty when it has none.
fn filename(stream: &AVStream) -> String {
    stream
        .metadata()
        .and_then(|tags| {
            tags.get(c"filename", None, 0)
                .map(|tag| tag.value().to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicted_dts_stay_before_the_pts_of_reordered_frames() {
        // The first three frames of a stream with a decode delay of
        // three, in decode order and without a dts: the I-frame at 0 ms,
        // a P-frame at 80 ms that shows for 170 ms, and a B-frame at 40 ms.
        // The demuxer gives the next frame the dts 0, the smallest pts.
        let mut next = None;
        let mut dts = Vec::new();
        for (pts, duration) in [(0, 10), (80, 170), (40, 10)] {
            let predicted = NextDts::predict(next, pts, duration, 3);
            next = Some(NextDts::after(next, predicted, duration));
            dts.push(predicted);
        }
        assert_eq!(dts, [-30, -20, -10]);
    }
}
