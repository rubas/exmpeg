//! Stream-copy remuxing: read packets from an input container and write
//! them to an output container without re-encoding. Replaces
//! `ffmpeg -i in.mkv -c copy out.mp4` and the common
//! `-ss START -t DURATION -c copy` cut-without-reencode pattern.

use std::path::Path;

use rsmpeg::avcodec::AVPacket;
use rsmpeg::avformat::{AVFormatContextOutput, AVOutputFormat, AVStream};
use rsmpeg::avutil::AVDictionary;
use rsmpeg::ffi;
use rustler::types::LocalPid;
use rustler::{Env, NifMap};

use crate::atomic_output;
use crate::cancel::CancelGuard;
use crate::errors::NativeError;
use crate::ffi_helpers;
use crate::input::start_in_tb;
use crate::progress::ProgressEmitter;

/// How far past the `:duration_s` window the copy loop keeps reading
/// before giving up on streams that never crossed it (a stream that ended
/// early). Generous relative to real interleaving lag (well under a
/// second), so a lagging stream's in-window packets are never dropped,
/// while a bounded cut stays bounded instead of scanning to EOF.
const WINDOW_SLACK_S: f64 = 10.0;

/// Caller-supplied options for `remux`.
#[derive(Default, NifMap)]
pub(crate) struct RemuxOpts {
    /// Optional offset in seconds from the start of the input. Packets
    /// with a pts/dts before it are dropped. Skips keyframe alignment:
    /// container readers expect the first packet of a video stream to be a
    /// keyframe, so callers that need precise cuts should pass a value that
    /// lands on or before one.
    pub(crate) start_s: Option<f64>,
    /// Optional duration in seconds. A stream ends at its first packet
    /// whose dts is at least `start_s + duration_s`, like
    /// `ffmpeg -t -c copy`. A B-frame stream keeps its last reorder group
    /// whole, so a few frames can present up to the reorder delay past
    /// the window.
    pub(crate) duration_s: Option<f64>,
    /// Skip every audio stream (equivalent to `ffmpeg -an`).
    pub(crate) drop_audio: Option<bool>,
    /// Skip every video stream (equivalent to `ffmpeg -vn`).
    pub(crate) drop_video: Option<bool>,
    /// Skip every subtitle stream (equivalent to `ffmpeg -sn`).
    pub(crate) drop_subtitles: Option<bool>,
    /// Container-level metadata to attach to the output (title, artist,
    /// encoder, comment, etc.).
    pub(crate) tags: Option<Vec<(String, String)>>,
    /// Optional pid that receives throttled `{:exmpeg_progress, %{...}}`
    /// messages during the copy loop.
    pub(crate) progress: Option<LocalPid>,
}

/// Summary returned to Elixir. `packets_written` is what the muxer
/// accepted; `packets_dropped` is the count filtered out by the
/// start/duration window.
#[derive(Debug, NifMap)]
pub(crate) struct RemuxStats {
    pub(crate) packets_written: u64,
    pub(crate) packets_dropped: u64,
    pub(crate) streams_copied: u32,
}

/// The sample aspect ratio that a stream copy of `input` carries. The
/// container's ratio wins over the bitstream's, as in the ffmpeg CLI.
pub(crate) fn copy_sample_aspect_ratio(input: &AVStream) -> ffi::AVRational {
    if input.sample_aspect_ratio.num == 0 {
        input.codecpar().sample_aspect_ratio
    } else {
        input.sample_aspect_ratio
    }
}

/// Add an output stream that stream-copies `input` and return its index.
/// Besides the codec parameters it carries the stream's sample aspect
/// ratio, since Matroska and MP4 derive the display size from it.
pub(crate) fn add_copy_stream(output: &mut AVFormatContextOutput, input: &AVStream) -> i32 {
    // The muxer rejects a stream whose SAR differs from the one in its
    // codec parameters.
    let sar = copy_sample_aspect_ratio(input);
    let flv = output.oformat().name() == c"flv";

    let mut out_stream = output.new_stream();
    {
        let mut codecpar = out_stream.codecpar_mut();
        codecpar.copy(&input.codecpar());
        // Let the muxer choose the right fourCC for the output container
        // (mandatory when crossing container boundaries with the same
        // codec).
        ffi_helpers::clear_codec_tag(&mut codecpar);
        ffi_helpers::set_sample_aspect_ratio(&mut codecpar, sar);
        // The FLV muxer knows mono and stereo by their layout, and a plain
        // WAV has only a channel count.
        if flv {
            ffi_helpers::default_unspecified_layout(&mut codecpar);
        }
    }
    out_stream.set_time_base(input.time_base);
    out_stream.set_sample_aspect_ratio(sar);
    out_stream.set_disposition(input.disposition);
    // Matroska needs the file name and MIME type tags of an attachment.
    // Other streams keep only their language: in Ogg the rest would
    // override the caller's `:tags`, and Matroska track statistics go
    // stale once a cut or a join changes the packets.
    if input.codecpar().codec_type == ffi::AVMEDIA_TYPE_ATTACHMENT {
        out_stream.set_metadata(input.metadata().map(|tags| tags.clone()));
    } else {
        out_stream.set_metadata(language_tag(input));
    }
    out_stream.index
}

/// Whether the muxer takes `packet`. An MPEG-PS muxer waits without end for
/// the data of a last packet that has none, such as an empty WebVTT cue.
pub(crate) fn takes_packet(output: &AVFormatContextOutput, packet: &AVPacket) -> bool {
    packet.size > 0
        || ![c"mpeg", c"vcd", c"svcd", c"vob", c"dvd"].contains(&output.oformat().name())
}

/// The language of `stream` as the only tag, `None` when it has none. MP4
/// says `und` for that, and in Ogg it would override the caller's `:tags`.
pub(crate) fn language_tag(stream: &AVStream) -> Option<AVDictionary> {
    let tags = stream.metadata()?;
    let language = tags
        .get(c"language", None, 0)
        .filter(|tag| tag.value() != c"und")?;
    Some(AVDictionary::new(c"language", language.value(), 0))
}

#[allow(clippy::too_many_lines)] // Setup -> per-stream map -> copy loop is naturally linear.
pub(crate) fn remux<Q: AsRef<Path>>(
    env: Env<'_>,
    source: crate::input::InputSource,
    output_path: Q,
    opts: &RemuxOpts,
) -> Result<RemuxStats, NativeError> {
    let output_path = output_path.as_ref();
    let out_url = atomic_output::to_cstring(output_path)?;

    let mut input = source.open()?;

    // No muxer matches the output extension (e.g. `out.xyz`). Surface
    // this as `unsupported` per the documented contract, before `create`
    // would fail with a generic AVERROR(EINVAL) that maps to io_error.
    if AVOutputFormat::guess_format(None, Some(&out_url), None).is_none() {
        return Err(
            NativeError::new("unsupported", "no muxer for the output extension")
                .with_detail("output", output_path.display().to_string()),
        );
    }

    let mut output = AVFormatContextOutput::create(&out_url)?;

    let drop_audio = opts.drop_audio.unwrap_or(false);
    let drop_video = opts.drop_video.unwrap_or(false);
    let drop_subtitles = opts.drop_subtitles.unwrap_or(false);

    // Map input stream index -> Some(output stream index) when kept,
    // None when filtered out. Packets from a `None` slot are dropped at
    // read time.
    let mut stream_map: Vec<Option<i32>> = Vec::with_capacity(input.streams().len());
    // Whether each output stream's window completion gates the
    // `:duration_s` copy loop, indexed by output stream index. Only
    // audio/video have a continuous timestamped cadence that reliably
    // crosses the cut; subtitle/data/attachment streams are sparse or
    // carry no pts, so they would never flip `done` and would force the
    // loop to read to EOF. They do not gate termination (their in-window
    // packets are still written).
    let mut window_gated: Vec<bool> = Vec::new();

    for in_stream in input.streams() {
        let in_codecpar = in_stream.codecpar();
        let codec_type = in_codecpar.codec_type;
        if should_drop(codec_type, drop_audio, drop_video, drop_subtitles) {
            stream_map.push(None);
            continue;
        }

        stream_map.push(Some(add_copy_stream(&mut output, in_stream)));
        window_gated
            .push(codec_type == ffi::AVMEDIA_TYPE_AUDIO || codec_type == ffi::AVMEDIA_TYPE_VIDEO);
    }

    let streams_copied = stream_map.iter().filter(|s| s.is_some()).count() as u32;
    if streams_copied == 0 {
        return Err(NativeError::new(
            "invalid_request",
            "remux dropped every input stream; nothing left to write",
        ));
    }

    if let Some(tags) = opts.tags.as_ref() {
        ffi_helpers::set_format_metadata(&mut output, tags);
    }

    atomic_output::write_header(&mut output).map_err(crate::errors::classify_write_header_error)?;

    let start_s = opts.start_s.unwrap_or(0.0);
    let end_s = opts.duration_s.map(|d| whole_micros(start_s + d));
    let start_s = whole_micros(start_s);

    let mut packets_written: u64 = 0;
    let mut packets_dropped: u64 = 0;
    // Largest pts (in seconds) of any packet actually written, so the
    // closing tick reports the real end position rather than 0.0.
    let mut last_written_pts_s = 0.0;
    // Per output-stream end-of-window flag. With `:duration_s`, a gated
    // (audio/video) stream ends individually when the dts of its first
    // packet passes the window; the loop only stops once every gated
    // stream is done (or the input hits EOF), so an interleaved stream
    // that lags (B-frame video can run ahead of audio) is not truncated
    // by another reaching the end first. Non-gated streams start `done`
    // so they neither block termination nor cause the loop to read to
    // EOF.
    let mut done: Vec<bool> = window_gated.iter().map(|&gated| !gated).collect();
    let mut progress =
        ProgressEmitter::from_av_duration(env, opts.progress, "remux", input.duration);
    let mut cancel = CancelGuard::new(env);

    while let Some(mut packet) = input.read_packet()? {
        cancel.check()?;
        let in_index = packet.stream_index as usize;
        let Some(out_index) = stream_map.get(in_index).copied().flatten() else {
            // Stream was filtered out via drop_audio/video/subtitles.
            packets_dropped += 1;
            continue;
        };
        if !takes_packet(&output, &packet) {
            packets_dropped += 1;
            continue;
        }

        let in_stream = &input.streams()[in_index];
        let tb = in_stream.time_base;
        // The window counts from the start of the input, like `ffmpeg -ss`.
        // Subtract in ticks, so a packet right on an edge stays there.
        let origin = start_in_tb(input.start_time, tb);
        let secs = |ts: i64| {
            (ts != ffi::AV_NOPTS_VALUE)
                .then(|| whole_micros((ts - origin) as f64 * f64::from(tb.num) / f64::from(tb.den)))
        };
        let pts_s = secs(packet.pts);
        let dts_s = secs(packet.dts);

        // The start check reads pts and the end check reads dts, each
        // with the other as a fallback, as `ffmpeg -ss S -t D -c copy`
        // does. Dts is monotonic in decode order, so the end check stops
        // a B-frame stream only after its last in-window frame and the
        // references that frame needs. Without a start offset nothing is
        // too early: AAC priming comes before the start of the input.
        if start_s > 0.0
            && let Some(ts) = pts_s.or(dts_s)
            && ts < start_s
        {
            packets_dropped += 1;
            continue;
        }
        if let (Some(end), Some(ts)) = (end_s, dts_s.or(pts_s))
            && ts >= end
        {
            packets_dropped += 1;
            if window_gated[out_index as usize] {
                done[out_index as usize] = true;
            }
            // Stop once every gated stream has crossed the window, or
            // once we are well past it. The slack guards the case the
            // per-stream flags cannot: a gated stream that ends
            // *before* the window (a short audio track, for example)
            // never crosses, so without this a bounded cut would keep
            // reading to EOF. Interleaving lag in a sane file is well
            // under this slack, so no in-window packet of a lagging
            // stream is dropped.
            if done.iter().all(|&d| d) || ts >= end + WINDOW_SLACK_S {
                break;
            }
            continue;
        }

        let out_tb = output.streams()[out_index as usize].time_base;
        packet.rescale_ts(tb, out_tb);
        packet.set_stream_index(out_index);

        output.interleaved_write_frame(&mut packet)?;
        packets_written += 1;
        if let Some(pts) = pts_s
            && pts > last_written_pts_s
        {
            last_written_pts_s = pts;
        }
        progress.tick(packets_written, pts_s.unwrap_or(0.0));
    }

    output.write_trailer()?;
    progress.finish(packets_written, last_written_pts_s);

    Ok(RemuxStats {
        packets_written,
        packets_dropped,
        streams_copied,
    })
}

/// Round to a microsecond, so a packet right on an edge of the window
/// compares as equal: `0.1 + 0.2` is a little more than 0.3.
fn whole_micros(seconds: f64) -> f64 {
    (seconds * 1e6).round() / 1e6
}

pub(crate) fn should_drop(
    codec_type: i32,
    drop_audio: bool,
    drop_video: bool,
    drop_subtitles: bool,
) -> bool {
    match codec_type {
        ffi::AVMEDIA_TYPE_AUDIO => drop_audio,
        ffi::AVMEDIA_TYPE_VIDEO => drop_video,
        ffi::AVMEDIA_TYPE_SUBTITLE => drop_subtitles,
        _ => false,
    }
}
