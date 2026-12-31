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
//! H.264 or HEVC framing and parameter sets per video stream, and each
//! attachment. A parameter that the probe left unset matches any value,
//! and each input is checked against the first input that sets it.
//! Mismatches return `:invalid_request`.

use std::ffi::CStr;
use std::path::Path;

use rsmpeg::avcodec::AVCodecParameters;
use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput, AVOutputFormat, AVStream};
use rsmpeg::avutil::{
    AVChannelLayout, av_cmp_q, av_rescale_q, get_media_type_string, get_pix_fmt_name,
    get_sample_fmt_name,
};
use rsmpeg::ffi;
use rustler::types::LocalPid;
use rustler::{Env, NifMap};

use crate::atomic_output;
use crate::cancel::CancelGuard;
use crate::errors::NativeError;
use crate::ffi_helpers;
use crate::progress::ProgressEmitter;
use crate::remux::{add_copy_stream, copy_sample_aspect_ratio, takes_packet};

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
    // is closed again, so only one input is open at a time.
    let first = open_input(&sources[0])?;
    let mut expected: Vec<StreamParams> = first
        .streams()
        .iter()
        .map(|stream| StreamParams::read(stream))
        .collect();
    for in_stream in first.streams() {
        add_copy_stream(&mut output, in_stream);
    }
    let streams_copied = first.streams().len();
    let mut timings = Vec::with_capacity(sources.len());
    timings.push(InputTiming::read(first, &mut cancel)?);
    for source in &sources[1..] {
        cancel.check()?;
        let input = open_input(source)?;
        check_input(&mut expected, &input, &source.describe())?;
        timings.push(InputTiming::read(input, &mut cancel)?);
    }

    atomic_output::write_header(&mut output).map_err(crate::errors::classify_write_header_error)?;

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
    // Some durations depend on the last packet, so the total stays
    // unknown until the copy ends.
    let mut progress = ProgressEmitter::new(env, opts.progress, "concat", 0.0);

    // The copy reopens the checked inputs one at a time.
    for (source, timing) in sources.iter().zip(timings) {
        cancel.check()?;
        packets_written += process_input(
            &mut open_input(source)?,
            &timing,
            &mut output,
            &out_time_bases,
            &pts_offset,
            &mut ends,
            &mut cancel,
        )?;
        advance_offsets(
            timing.duration,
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

/// The shared origin and duration use AV_TIME_BASE units. Each video
/// track's first presentation time stays in that track's own time base.
struct InputTiming {
    start: i64,
    duration: i64,
    matroska_end: Option<i64>,
    video_starts: Vec<Option<i64>>,
}

impl InputTiming {
    fn read(
        mut input: AVFormatContextInput,
        cancel: &mut CancelGuard<'_>,
    ) -> Result<Self, NativeError> {
        let mut timing = Self {
            start: if input.start_time == ffi::AV_NOPTS_VALUE {
                0
            } else {
                input.start_time
            },
            duration: input.duration,
            matroska_end: None,
            video_starts: Vec::new(),
        };
        if input.iformat().name() != c"matroska,webm" {
            return Ok(timing);
        }

        // In an open GOP the demuxer reports the first keyframe, but
        // frames decoded after it can show first. Read the reorder window
        // during the check pass so the copy needs no packet buffer.
        let mut remaining: Vec<_> = input
            .streams()
            .iter()
            .map(|stream| {
                let delay = stream.codecpar().video_delay;
                if delay > 0 { delay + 1 } else { 0 }
            })
            .collect();
        let mut pending = remaining.iter().copied().map(i64::from).sum::<i64>();
        if pending > 0 {
            timing.video_starts.resize(remaining.len(), None);
        }
        while pending > 0 {
            cancel.check()?;
            let Some(packet) = input.read_packet()? else {
                break;
            };
            let idx = packet.stream_index as usize;
            if idx >= remaining.len() || remaining[idx] == 0 {
                continue;
            }
            pending -= 1;
            remaining[idx] -= 1;
            if packet.pts != ffi::AV_NOPTS_VALUE {
                let first = &mut timing.video_starts[idx];
                *first = Some(first.map_or(packet.pts, |pts| pts.min(packet.pts)));
                let pts = av_rescale_q(packet.pts, input.streams()[idx].time_base, AV_TIME_BASE_Q);
                timing.start = timing.start.min(pts);
            }
        }

        // Matroska segments can retain the source end timestamp as
        // their duration. Use the end of the packets we actually write.
        if timing.start != 0 {
            if input.duration > timing.start.max(0) {
                timing.matroska_end = Some(input.duration);
            }
            timing.duration = 0;
        }
        Ok(timing)
    }
}

fn process_input(
    input: &mut AVFormatContextInput,
    timing: &InputTiming,
    output: &mut AVFormatContextOutput,
    out_time_bases: &[ffi::AVRational],
    pts_offset: &[i64],
    ends: &mut [StreamEnd],
    cancel: &mut CancelGuard<'_>,
) -> Result<u64, NativeError> {
    let mut packets_written = 0;
    // Move the input to a zero origin before the cumulative offset, as
    // `ffmpeg -f concat` does. An MPEG-TS capture or an MP4 with an
    // edit-list offset starts well after zero, and that start would
    // otherwise stay in the join as a gap. One origin for the whole
    // container, not one per stream, so the streams of an input keep
    // their offsets to each other.
    let origin: Vec<i64> = out_time_bases
        .iter()
        .map(|&tb| av_rescale_q(timing.start, AV_TIME_BASE_Q, tb))
        .collect();
    // Where each stream's next packet decodes in this input. None before
    // its first packet.
    let mut next_dts: Vec<Option<NextDts>> = vec![None; out_time_bases.len()];
    // The ASF muxer ends the process on a packet that decodes before an
    // earlier one, also one of another stream, and MPEG-TS and MPEG-PS
    // inputs hold such packets.
    let interleave = output.oformat().name() == c"asf";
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
        if idx >= out_time_bases.len() || !takes_packet(output, &packet) {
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
            // Decode from the earliest frame in an open GOP, or a
            // leading frame can get pushed forward by the dts check.
            let pts = match (next_dts[idx], timing.video_starts.get(idx)) {
                (None, Some(Some(first))) => av_rescale_q(*first, in_tb, out_tb) + offset,
                _ => packet.pts,
            };
            packet.set_dts(NextDts::predict(next_dts[idx], pts, duration, delay));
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
            let mut until = shown + duration;
            // Without a packet duration the container may be our only
            // record of the last frame's end. Shift it like a pts.
            if packet.duration == 0
                && let Some(stop) = timing.matroska_end
            {
                until = until.max(av_rescale_q(stop, AV_TIME_BASE_Q, out_tb) + offset);
            }
            end.present = Some(end.present.map_or(until, |p| p.max(until)));
        }
        packet.set_stream_index(idx as i32);

        // `write_frame` (non-interleaved) is required across input
        // boundaries: libavformat's interleaved buffer reorders packets
        // across calls by dts, so the buffered tail of input N gets
        // flushed AFTER we begin adjusting offsets for input N+1, which
        // surfaces as non-monotonic dts. Each input is already correctly
        // interleaved by the demuxer, so handing packets to the muxer in
        // arrival order produces a valid output, except for ASF.
        if interleave {
            output.interleaved_write_frame(&mut packet)?;
        } else {
            output.write_frame(&mut packet)?;
        }
        packets_written += 1;
    }
    Ok(packets_written)
}

/// Where the next packet of a stream decodes in one input, for a packet
/// that comes without a dts. The first frame decodes `video_delay` frame
/// steps before it shows, as the ffmpeg CLI predicts. Each later frame
/// decodes one step later, but never past its pts.
#[derive(Clone, Copy)]
struct NextDts {
    dts: i64,
    step: i64,
}

impl NextDts {
    /// The dts of a packet that has none, at `pts` for `duration`.
    fn predict(next: Option<Self>, pts: i64, duration: i64, delay: i64) -> i64 {
        // In an open GOP a frame can show before the first keyframe.
        next.map_or(pts - delay * duration, |next| next.dts.min(pts))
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
    duration_ticks: i64,
    out_time_bases: &[ffi::AVRational],
    pts_offset: &mut [i64],
    ends: &[StreamEnd],
    total_duration_s: &mut f64,
) {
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

    // For a missing duration or a shifted Matroska segment, start
    // every stream at the latest presentation end we wrote. Advancing
    // each stream separately would lose sync when audio ends earlier.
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

/// Check the streams of `input` against `expected`, the parameters of
/// the inputs before it, and add to `expected` each parameter that only
/// `input` sets, so the inputs after it are checked against it too.
fn check_input(
    expected: &mut [StreamParams],
    input: &AVFormatContextInput,
    path: &str,
) -> Result<(), NativeError> {
    if input.streams().len() != expected.len() {
        return Err(NativeError::new(
            "invalid_request",
            "input stream count does not match the first input",
        )
        .with_detail("path", path.to_owned())
        .with_detail("field", "stream_count")
        .with_detail("expected", expected.len().to_string())
        .with_detail("got", input.streams().len().to_string()));
    }
    for (idx, (params, stream)) in expected.iter_mut().zip(input.streams()).enumerate() {
        if let Err(mismatch) = params.unify(&StreamParams::read(stream)) {
            return Err(NativeError::new(
                "invalid_request",
                format!(
                    "input stream {} does not match the inputs before it",
                    mismatch.field
                ),
            )
            .with_detail("path", path.to_owned())
            .with_detail("stream", idx.to_string())
            .with_detail("field", mismatch.field)
            .with_detail("expected", mismatch.expected)
            .with_detail("got", mismatch.got));
        }
    }
    Ok(())
}

/// The parameters of a stream that every input must share. Packets are
/// rescaled to the output time base, but their payloads are copied as
/// they are, so every parameter a decoder reads from the header must
/// match. `None` is a parameter the probe left unset (unknown profile,
/// zero size, rate, or aspect ratio, no format, no channels). It matches
/// any value, as `ffmpeg -f concat` joins such inputs.
struct StreamParams {
    codec_id: ffi::AVCodecID,
    codec_type: ffi::AVMediaType,
    profile: Option<i32>,
    media: MediaParams,
}

enum MediaParams {
    Audio(AudioParams),
    Video(VideoParams),
    /// Dialogue packets refer to styles by name in the script header.
    SubtitleStyles(Vec<u8>),
    /// Stream copy writes only the first input's attachments, such as the
    /// fonts of its subtitles, so a later input with another font would
    /// lose it.
    Attachment {
        data: Vec<u8>,
        filename: String,
    },
    Other,
}

struct AudioParams {
    sample_rate: Option<i32>,
    sample_format: Option<i32>,
    channel_layout: Option<AVChannelLayout>,
    vorbis_setup: Option<Vec<u8>>,
}

struct VideoParams {
    width: Option<i32>,
    height: Option<i32>,
    pixel_format: Option<i32>,
    /// The output shows every input at the first input's ratio, so a
    /// later input with another one would play stretched.
    sample_aspect_ratio: Option<ffi::AVRational>,
    /// For H.264 and HEVC, the absence of an avcC or hvcC record means
    /// Annex B. Its start codes cannot mix with length-prefixed packets,
    /// even when the parameter sets match.
    parameter_sets: Option<Vec<u8>>,
}

/// A parameter in which an input differs from the inputs before it.
struct Mismatch {
    field: &'static str,
    expected: String,
    got: String,
}

impl StreamParams {
    fn read(stream: &AVStream) -> Self {
        let codecpar = stream.codecpar();
        let par: &AVCodecParameters = &codecpar;
        let set = |value: i32, unset: i32| (value != unset).then_some(value);
        // FFmpeg reports Matroska covers as video. Compare them as
        // attachments so a regular video with the same codec cannot match.
        let (codec_type, extradata) = match ffi_helpers::attached_picture(stream) {
            Some(picture) => (ffi::AVMEDIA_TYPE_ATTACHMENT, picture),
            None => (par.codec_type, ffi_helpers::extradata(par)),
        };
        let media = match codec_type {
            ffi::AVMEDIA_TYPE_AUDIO => {
                let layout = par.ch_layout();
                MediaParams::Audio(AudioParams {
                    vorbis_setup: (par.codec_id == ffi::AV_CODEC_ID_VORBIS)
                        .then(|| vorbis_setup(extradata).unwrap_or_else(|| extradata.to_vec())),
                    sample_rate: set(par.sample_rate, 0),
                    sample_format: set(par.format, -1),
                    channel_layout: (layout.nb_channels != 0)
                        .then(|| AVChannelLayout::clone(&layout)),
                })
            }
            ffi::AVMEDIA_TYPE_VIDEO => {
                let sar = copy_sample_aspect_ratio(stream);
                let config_record =
                    matches!(par.codec_id, ffi::AV_CODEC_ID_H264 | ffi::AV_CODEC_ID_HEVC)
                        && extradata.first() == Some(&1);
                MediaParams::Video(VideoParams {
                    width: set(par.width, 0),
                    height: set(par.height, 0),
                    pixel_format: set(par.format, -1),
                    sample_aspect_ratio: (sar.num != 0).then_some(sar),
                    parameter_sets: config_record.then(|| extradata.to_vec()),
                })
            }
            ffi::AVMEDIA_TYPE_ATTACHMENT => MediaParams::Attachment {
                data: extradata.to_vec(),
                filename: filename(stream),
            },
            ffi::AVMEDIA_TYPE_SUBTITLE
                if matches!(par.codec_id, ffi::AV_CODEC_ID_ASS | ffi::AV_CODEC_ID_SSA) =>
            {
                MediaParams::SubtitleStyles(subtitle_styles(extradata))
            }
            _ => MediaParams::Other,
        };
        Self {
            codec_id: par.codec_id,
            codec_type,
            profile: set(par.profile, ffi::AV_PROFILE_UNKNOWN),
            media,
        }
    }

    /// Compare `got` with these parameters, the first that differs as a
    /// `Mismatch`. Otherwise take each parameter from `got` that these
    /// leave unset.
    fn unify(&mut self, got: &Self) -> Result<(), Mismatch> {
        if self.codec_id != got.codec_id {
            let name = |id| ffi_helpers::codec_name(id).to_string_lossy().into_owned();
            return Err(Mismatch {
                field: "codec_id",
                expected: name(self.codec_id),
                got: name(got.codec_id),
            });
        }
        // FFmpeg gives a stream it has no codec for, such as a text
        // attachment or a timecode track, the codec id `none`.
        if self.codec_type != got.codec_type {
            let name = name_or_number(get_media_type_string);
            return Err(Mismatch {
                field: "codec_type",
                expected: name(&self.codec_type),
                got: name(&got.codec_type),
            });
        }
        unify(
            "profile",
            &mut self.profile,
            got.profile.as_ref(),
            i32::eq,
            i32::to_string,
        )?;
        match (&mut self.media, &got.media) {
            (MediaParams::SubtitleStyles(header), MediaParams::SubtitleStyles(other))
                if header != other =>
            {
                Err(Mismatch {
                    field: "extradata",
                    expected: "first subtitle styles".to_owned(),
                    got: "different subtitle styles".to_owned(),
                })
            }
            (MediaParams::Audio(audio), MediaParams::Audio(got)) => audio.unify(got),
            (MediaParams::Video(video), MediaParams::Video(got)) => video.unify(got),
            (
                MediaParams::Attachment { data, filename },
                MediaParams::Attachment {
                    data: got_data,
                    filename: got_filename,
                },
            ) if data != got_data => Err(Mismatch {
                field: "attachment",
                expected: filename.clone(),
                got: got_filename.clone(),
            }),
            _ => Ok(()),
        }
    }
}

/// The 30-byte identification header packs both block sizes into byte 28.
/// Skip the Xiph-laced comment and compare the sizes with the codebooks.
fn vorbis_setup(data: &[u8]) -> Option<Vec<u8>> {
    let mut rest = data.strip_prefix(&[2, 30])?;
    let mut skip = 30_usize;
    loop {
        let &byte = rest.split_off_first()?;
        skip = skip.checked_add(usize::from(byte))?;
        if byte != 255 {
            break;
        }
    }
    let setup = rest.get(skip..)?.strip_prefix(b"\x05vorbis")?;
    Some([&rest[28..29], setup].concat())
}

impl AudioParams {
    fn unify(&mut self, got: &Self) -> Result<(), Mismatch> {
        unify(
            "sample_rate",
            &mut self.sample_rate,
            got.sample_rate.as_ref(),
            i32::eq,
            i32::to_string,
        )?;
        unify(
            "sample_format",
            &mut self.sample_format,
            got.sample_format.as_ref(),
            i32::eq,
            name_or_number(get_sample_fmt_name),
        )?;
        unify(
            "channel_layout",
            &mut self.channel_layout,
            got.channel_layout.as_ref(),
            same_channels,
            describe,
        )?;
        if self.vorbis_setup != got.vorbis_setup {
            return Err(Mismatch {
                field: "extradata",
                expected: "first Vorbis decoder settings".to_owned(),
                got: "different Vorbis decoder settings".to_owned(),
            });
        }
        // A layout with an order names the channels that a bare count
        // leaves open.
        let unspec = |layout: &AVChannelLayout| layout.order == ffi::AV_CHANNEL_ORDER_UNSPEC;
        if self.channel_layout.as_ref().is_some_and(unspec)
            && got
                .channel_layout
                .as_ref()
                .is_some_and(|layout| !unspec(layout))
        {
            self.channel_layout.clone_from(&got.channel_layout);
        }
        Ok(())
    }
}

impl VideoParams {
    fn unify(&mut self, got: &Self) -> Result<(), Mismatch> {
        unify(
            "width",
            &mut self.width,
            got.width.as_ref(),
            i32::eq,
            i32::to_string,
        )?;
        unify(
            "height",
            &mut self.height,
            got.height.as_ref(),
            i32::eq,
            i32::to_string,
        )?;
        unify(
            "pixel_format",
            &mut self.pixel_format,
            got.pixel_format.as_ref(),
            i32::eq,
            name_or_number(get_pix_fmt_name),
        )?;
        unify(
            "sample_aspect_ratio",
            &mut self.sample_aspect_ratio,
            got.sample_aspect_ratio.as_ref(),
            |a, b| av_cmp_q(*a, *b) == 0,
            |sar| format!("{}:{}", sar.num, sar.den),
        )?;
        if self.parameter_sets != got.parameter_sets {
            let show = |sets: &Option<Vec<u8>>| match sets {
                Some(record) => format!("{record:02x?}"),
                None => "Annex B".to_owned(),
            };
            return Err(Mismatch {
                field: "extradata",
                expected: show(&self.parameter_sets),
                got: show(&got.parameter_sets),
            });
        }
        Ok(())
    }
}

/// Compare one parameter with the value the inputs before it set, or take
/// it from `got` when they left it unset.
fn unify<T: Clone>(
    field: &'static str,
    expected: &mut Option<T>,
    got: Option<&T>,
    same: impl Fn(&T, &T) -> bool,
    show: impl Fn(&T) -> String,
) -> Result<(), Mismatch> {
    match (expected.as_ref(), got) {
        (Some(e), Some(g)) if !same(e, g) => Err(Mismatch {
            field,
            expected: show(e),
            got: show(g),
        }),
        (None, Some(g)) => {
            *expected = Some(g.clone());
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A layout with unspecified order (a plain WAVEFORMATEX header) carries
/// only a channel count, so it matches any layout with that count.
fn same_channels(a: &AVChannelLayout, b: &AVChannelLayout) -> bool {
    if a.order == ffi::AV_CHANNEL_ORDER_UNSPEC || b.order == ffi::AV_CHANNEL_ORDER_UNSPEC {
        a.nb_channels == b.nb_channels
    } else {
        ffi_helpers::channel_layouts_equal(a, b)
    }
}

fn describe(layout: &AVChannelLayout) -> String {
    layout
        .describe()
        .map_or_else(|_| String::new(), |c| c.to_string_lossy().into_owned())
}

/// The name of a media type or a sample or pixel format, or its number
/// when it has none.
fn name_or_number(name: fn(i32) -> Option<&'static CStr>) -> impl Fn(&i32) -> String {
    move |&format| {
        name(format).map_or_else(|| format.to_string(), |c| c.to_string_lossy().into_owned())
    }
}

/// ASS and SSA also carry the title, comments and editor state in the
/// header. Only keep the fields that define how dialogue is drawn.
fn subtitle_styles(header: &[u8]) -> Vec<u8> {
    const KEYS: &[&[u8]] = &[
        b"Style",
        b"Format",
        b"ScriptType",
        b"Language",
        b"PlayResX",
        b"PlayResY",
        b"LayoutResX",
        b"LayoutResY",
        b"WrapStyle",
        b"ScaledBorderAndShadow",
        b"YCbCr Matrix",
        b"Collisions",
        b"Timer",
        b"Kerning",
    ];
    // Encoded bytes can form bracketed lines. Only a section name ends the payload.
    const OTHER_SECTIONS: &[&[u8]] = &[
        b"[Script Info]",
        b"[V4 Styles]",
        b"[V4+ Styles]",
        b"[V4++ Styles]",
        b"[Events]",
        b"[Aegisub Project Garbage]",
        b"[Aegisub Extradata]",
    ];
    let mut styles = Vec::new();
    let mut embedded = false;
    for line in header
        .split(|&b| b == b'\n' || b == b'\r')
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty())
    {
        if line.eq_ignore_ascii_case(b"[Fonts]") || line.eq_ignore_ascii_case(b"[Graphics]") {
            embedded = true;
        } else if embedded
            && OTHER_SECTIONS
                .iter()
                .any(|name| line.eq_ignore_ascii_case(name))
        {
            embedded = false;
        }
        let key = line.split(|&byte| byte == b':').next().unwrap_or_default();
        if embedded || KEYS.iter().any(|name| key.eq_ignore_ascii_case(name)) {
            styles.extend_from_slice(line);
            styles.push(b'\n');
        }
    }
    styles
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

    fn audio(layout: &CStr) -> StreamParams {
        StreamParams {
            codec_id: ffi::AV_CODEC_ID_PCM_S16LE,
            codec_type: ffi::AVMEDIA_TYPE_AUDIO,
            profile: None,
            media: MediaParams::Audio(AudioParams {
                vorbis_setup: None,
                sample_rate: Some(48_000),
                sample_format: Some(ffi::AV_SAMPLE_FMT_S16),
                channel_layout: AVChannelLayout::from_string(layout),
            }),
        }
    }

    #[test]
    fn a_channel_count_takes_the_layout_of_a_later_input() {
        // A plain WAV header names only the channel count, so it matches
        // both layouts, but the two layouts do not match each other.
        let mut expected = audio(c"2C");
        assert!(expected.unify(&audio(c"stereo")).is_ok());
        let mismatch = expected.unify(&audio(c"FL+LFE")).unwrap_err();
        assert_eq!(
            (mismatch.field, mismatch.expected.as_str()),
            ("channel_layout", "stereo")
        );
    }

    #[test]
    fn streams_without_a_codec_differ_in_their_type() {
        let stream = |codec_type, media| StreamParams {
            codec_id: ffi::AV_CODEC_ID_NONE,
            codec_type,
            profile: None,
            media,
        };
        let mut font = stream(
            ffi::AVMEDIA_TYPE_ATTACHMENT,
            MediaParams::Attachment {
                data: b"font".to_vec(),
                filename: "font.ttf".to_owned(),
            },
        );
        let timecode = stream(ffi::AVMEDIA_TYPE_DATA, MediaParams::Other);
        let mismatch = font.unify(&timecode).unwrap_err();
        assert_eq!(
            (
                mismatch.field,
                mismatch.expected.as_str(),
                mismatch.got.as_str()
            ),
            ("codec_type", "attachment", "data")
        );
    }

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
