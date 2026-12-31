//! Single audit surface for every `unsafe` block in this crate.
//!
//! Each function below is a thin safe wrapper around one specific FFmpeg
//! interaction that rsmpeg does not currently expose with a safe API. By
//! quarantining the `unsafe` to this file, the rest of the crate is
//! built entirely on rsmpeg's safe wrappers (`#![deny(unsafe_code)]`
//! catches any new `unsafe` block elsewhere).
//!
//! If rsmpeg gains safe equivalents (e.g. an `AVAudioFifo::write_frame`
//! or `AVCodecParameters::set_codec_tag`), replace these helpers and
//! drop the file-level `allow`.

#![allow(unsafe_code)]

use std::ffi::{CStr, CString};
use std::ptr::NonNull;

use rsmpeg::avcodec::AVCodecParameters;
use rsmpeg::avfilter::AVFilterGraph;
use rsmpeg::avformat::{AVFormatContextOutput, AVStream};
use rsmpeg::avutil::{AVAudioFifo, AVDictionary, AVDictionaryRef, AVFrame};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;

/// Whether two channel layouts are semantically identical - the same
/// channels in the same positions (not just the same count). Returns
/// `false` on the rare comparison error so callers fall back to the safe
/// path. `decoder.ch_layout` is exposed as the raw `ffi::AVChannelLayout`,
/// which rsmpeg's safe `AVChannelLayout::equal` cannot be called on
/// directly.
pub(crate) fn channel_layouts_equal(a: &ffi::AVChannelLayout, b: &ffi::AVChannelLayout) -> bool {
    // SAFETY: `a` and `b` are valid references to initialized
    // `AVChannelLayout`s that outlive this call; `av_channel_layout_compare`
    // only reads them and retains no pointer. It returns 0 when equal, a
    // positive value when different, and a negative AVERROR on bad input;
    // only 0 counts as equal.
    unsafe { ffi::av_channel_layout_compare(a, b) == 0 }
}

/// Give an unspecified channel order the default layout for its channel
/// count, as `audio::default_unspecified_layout` does for a decoder.
pub(crate) fn default_unspecified_layout(codecpar: &mut AVCodecParameters) {
    if codecpar.ch_layout.order == ffi::AV_CHANNEL_ORDER_UNSPEC {
        // SAFETY: `codecpar` is valid for the exclusive borrow. A layout with
        // an unspecified order owns no memory, so nothing leaks when
        // `av_channel_layout_default` overwrites it.
        unsafe {
            let layout = &raw mut (*codecpar.as_mut_ptr()).ch_layout;
            ffi::av_channel_layout_default(layout, (*layout).nb_channels);
        }
    }
}

/// The registered name of `id`, such as `h264` or `pcm_s16le`.
pub(crate) fn codec_name(id: ffi::AVCodecID) -> &'static CStr {
    // SAFETY: `avcodec_get_name` never returns NULL: it returns a static
    // string from the codec descriptor table, or "unknown_codec".
    unsafe { CStr::from_ptr(ffi::avcodec_get_name(id)) }
}

/// The name and long name of `id` from the codec descriptor table, such
/// as `("mp3", Some("MP3 (MPEG audio layer 3)"))`. Unlike a decoder name,
/// they do not depend on the decoders that the FFmpeg build has. `None`
/// when `id` has no descriptor.
pub(crate) fn codec_descriptor(
    id: ffi::AVCodecID,
) -> Option<(&'static CStr, Option<&'static CStr>)> {
    // SAFETY: `avcodec_descriptor_get` returns NULL or a pointer into a
    // static table that lives for the whole program. A descriptor's `name`
    // is never NULL, but its `long_name` may be.
    unsafe {
        let desc = ffi::avcodec_descriptor_get(id).as_ref()?;
        let long_name = (!desc.long_name.is_null()).then(|| CStr::from_ptr(desc.long_name));
        Some((CStr::from_ptr(desc.name), long_name))
    }
}

/// FFmpeg puts a cover image in the stream's attached packet.
pub(crate) fn attached_picture(stream: &AVStream) -> Option<&[u8]> {
    if stream.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 == 0 {
        return None;
    }
    let packet = &stream.attached_pic;
    if packet.data.is_null() || packet.size <= 0 {
        return Some(&[]);
    }
    // SAFETY: the stream owns this packet and its buffer of `size` bytes.
    // The slice borrows the stream and cannot outlive it.
    Some(unsafe { std::slice::from_raw_parts(packet.data, packet.size as usize) })
}

/// The out-of-band codec extradata of `params`, empty when it has none.
pub(crate) fn extradata(params: &AVCodecParameters) -> &[u8] {
    if params.extradata.is_null() || params.extradata_size <= 0 {
        return &[];
    }
    // SAFETY: a non-NULL `extradata` points to at least `extradata_size`
    // bytes owned by `params`, and the returned slice borrows `params`,
    // so the bytes outlive it.
    unsafe { std::slice::from_raw_parts(params.extradata, params.extradata_size as usize) }
}

/// Zero the `codec_tag` field of an `AVCodecParameters` so the muxer
/// picks the correct fourCC for the output container. Required when
/// remuxing between containers that use different tags for the same
/// codec (e.g. Matroska -> MP4); rsmpeg does not expose a safe setter
/// for this single i32 field.
pub(crate) fn clear_codec_tag(params: &mut AVCodecParameters) {
    // SAFETY: `as_mut_ptr()` returns a unique, valid pointer for the
    // duration of the `&mut` borrow. `codec_tag` is a plain `u32` field
    // (no allocation, no references); writing it is a single primitive
    // store.
    unsafe {
        (*params.as_mut_ptr()).codec_tag = 0;
    }
}

/// Set the sample aspect ratio of an `AVCodecParameters`; rsmpeg does
/// not expose a safe setter for this field.
pub(crate) fn set_sample_aspect_ratio(params: &mut AVCodecParameters, sar: ffi::AVRational) {
    // SAFETY: `as_mut_ptr()` returns a unique, valid pointer for the
    // duration of the `&mut` borrow. `sample_aspect_ratio` is a plain
    // two-int struct (no allocation, no references).
    unsafe {
        (*params.as_mut_ptr()).sample_aspect_ratio = sar;
    }
}

/// Append every sample of `frame` to `fifo`. `frame` must already match
/// the FIFO's sample format and channel count.
pub(crate) fn write_fifo_frame(fifo: &mut AVAudioFifo, frame: &AVFrame) -> Result<(), RsmpegError> {
    // SAFETY: `frame.extended_data` is a valid `*mut *mut u8` array of
    // per-channel pointers for `frame.nb_samples` samples (rsmpeg
    // guarantees this on a frame returned from `get_buffer`).
    // `av_audio_fifo_write` copies the data out and retains no pointer.
    unsafe { fifo.write(frame.extended_data.cast_const(), frame.nb_samples) }
}

/// Fill `frame` with `frame.nb_samples` samples from `fifo`. `frame`
/// must have buffers from `get_buffer` in the FIFO's sample format, and
/// the FIFO must hold at least `frame.nb_samples` samples, so the read
/// fills the whole frame.
pub(crate) fn read_fifo_into_frame(
    fifo: &mut AVAudioFifo,
    frame: &mut AVFrame,
) -> Result<(), RsmpegError> {
    // SAFETY: see `write_fifo_frame`; the frame's buffers hold
    // `nb_samples` samples and `av_audio_fifo_read` writes at most that
    // many.
    unsafe { fifo.read(frame.extended_data.cast_const(), frame.nb_samples) }.map(drop)
}

/// Attach container-level metadata tags (`title`, `artist`, `encoder`,
/// etc.) to an output context. Entries whose key or value contain a
/// NUL byte are silently skipped — they cannot survive a round-trip
/// through libavformat's C-string-based dictionary.
///
/// Call it once every stream is added: Ogg has no container tags, so its
/// muxer copies them to each stream, where a language of the input would
/// win over the caller's.
pub(crate) fn set_format_metadata(output: &mut AVFormatContextOutput, tags: &[(String, String)]) {
    let mut dict: Option<AVDictionary> = None;
    for (k, v) in tags {
        let (Ok(key), Ok(val)) = (CString::new(k.as_str()), CString::new(v.as_str())) else {
            continue;
        };
        dict = Some(match dict.take() {
            None => AVDictionary::new(&key, &val, 0),
            Some(existing) => existing.set(&key, &val, 0),
        });
    }
    if let Some(dict) = dict {
        let is_ogg = matches!(
            output.oformat().name().to_bytes(),
            b"ogg" | b"oga" | b"ogv" | b"opus" | b"spx"
        );
        if is_ogg && dict.get(c"language", None, 0).is_some() {
            clear_stream_languages(output);
        }
        // SAFETY: `AVDictionary::into_raw` transfers ownership of the
        // underlying `*mut AVDictionary` allocation. We assign it to
        // `output.metadata`, which libavformat takes ownership of and
        // frees at `avformat_free_context` time. The previous metadata
        // pointer (if any) is overwritten; on a freshly-created output
        // context that field is NULL.
        unsafe {
            (*output.as_mut_ptr()).metadata = dict.into_raw().as_ptr();
        }
    }
}

/// Remove the language of every stream of `output`.
fn clear_stream_languages(output: &mut AVFormatContextOutput) {
    // SAFETY: `streams` holds `nb_streams` valid pointers, and a value of
    // NULL makes `av_dict_set` delete the key from the stream's own
    // dictionary, which may be NULL.
    unsafe {
        let ctx = output.as_mut_ptr();
        for i in 0..(*ctx).nb_streams as usize {
            let stream = *(*ctx).streams.add(i);
            ffi::av_dict_set(
                &raw mut (*stream).metadata,
                c"language".as_ptr(),
                std::ptr::null(),
                0,
            );
        }
    }
}

/// A filter in a filter graph description: its name and the names of the
/// options it sets. A positional option gets the name of the option at
/// its position, as FFmpeg resolves it.
pub(crate) struct ParsedFilter {
    pub(crate) name: String,
    pub(crate) options: Vec<String>,
}

/// Parse `spec` with FFmpeg's own graph parser, without creating a filter.
/// `AVFilterGraph::parse_ptr` runs the same parser, so it creates exactly
/// these filters with these options from the same string.
pub(crate) fn parse_filter_graph(spec: &CStr) -> Result<Vec<ParsedFilter>, RsmpegError> {
    let mut graph = AVFilterGraph::new();
    let mut segment = std::ptr::null_mut();
    // SAFETY: `graph` is a valid, allocated graph, and `spec` a valid C
    // string; both outlive the call. The parser only allocates the
    // segment and keeps `graph` for logging. On failure it frees what it
    // allocated and leaves `segment` NULL.
    let ret = unsafe {
        ffi::avfilter_graph_segment_parse(graph.as_mut_ptr(), spec.as_ptr(), 0, &raw mut segment)
    };
    if ret < 0 {
        return Err(RsmpegError::from(ret));
    }

    let mut filters = Vec::new();
    // SAFETY: on success `segment` points to a segment with at least one
    // chain, and each chain has at least one filter: the parser fails on
    // an empty description and starts a chain only at a filter. So both
    // arrays are non-NULL and hold `nb_chains` and `nb_filters` valid
    // pointers. Every `filter_name` is a C string, and `opts` is NULL or a
    // valid dictionary. We copy what we need, then free the segment once;
    // nothing borrows from it afterwards.
    unsafe {
        let seg = &*segment;
        for &chain in std::slice::from_raw_parts(seg.chains, seg.nb_chains) {
            let chain = &*chain;
            for &params in std::slice::from_raw_parts(chain.filters, chain.nb_filters) {
                let params = &*params;
                let options = NonNull::new(params.opts).map_or_else(Vec::new, |opts| {
                    AVDictionaryRef::from_raw(opts)
                        .iter()
                        .map(|entry| entry.key().to_string_lossy().into_owned())
                        .collect()
                });
                filters.push(ParsedFilter {
                    name: CStr::from_ptr(params.filter_name)
                        .to_string_lossy()
                        .into_owned(),
                    options,
                });
            }
        }
        ffi::avfilter_graph_segment_free(&raw mut segment);
    }
    Ok(filters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    fn read_codec_tag(params: &AVCodecParameters) -> u32 {
        // SAFETY: `as_ptr()` is a valid pointer for the lifetime of the
        // `&` borrow. `codec_tag` is a plain `u32` field, no allocation,
        // no references; reading it is a single primitive load.
        unsafe { (*params.as_ptr()).codec_tag }
    }

    #[test]
    fn clear_codec_tag_zeros_the_field() {
        let mut params = AVCodecParameters::new();
        // SAFETY: same justification as `clear_codec_tag` itself - we
        // need a non-zero start state to prove the helper zeroes it.
        unsafe {
            (*params.as_mut_ptr()).codec_tag = 0x6134_706D; // "mp4a"
        }
        assert_eq!(read_codec_tag(&params), 0x6134_706D);

        clear_codec_tag(&mut params);
        assert_eq!(read_codec_tag(&params), 0);
    }

    fn read_metadata_entry<'a>(output: &'a AVFormatContextOutput, key: &CStr) -> Option<&'a CStr> {
        // SAFETY: `as_ptr()` is valid for the borrow. `av_dict_get` is
        // safe to call against a NULL dictionary pointer (it returns
        // NULL). The returned entry borrows from the dictionary; we
        // immediately re-borrow as a `&CStr` tied to `output`'s
        // lifetime.
        unsafe {
            let metadata = (*output.as_ptr()).metadata;
            let entry = rsmpeg::ffi::av_dict_get(metadata, key.as_ptr(), std::ptr::null(), 0);
            if entry.is_null() {
                return None;
            }
            Some(CStr::from_ptr((*entry).value))
        }
    }

    #[test]
    fn set_format_metadata_round_trips_tags() {
        // Use an .mp4 path to pick a real muxer; we never write the
        // file (no `write_header` call), so it never touches disk.
        let url = CString::new("/tmp/exmpeg_ffi_helpers_test.mp4").unwrap();
        let mut output = AVFormatContextOutput::create(&url).expect("muxer alloc");

        let tags = vec![
            ("title".to_owned(), "demo".to_owned()),
            ("artist".to_owned(), "exmpeg".to_owned()),
        ];
        set_format_metadata(&mut output, &tags);

        assert_eq!(read_metadata_entry(&output, c"title"), Some(c"demo"));
        assert_eq!(read_metadata_entry(&output, c"artist"), Some(c"exmpeg"));
    }

    #[test]
    fn set_format_metadata_skips_entries_with_nul_bytes() {
        let url = CString::new("/tmp/exmpeg_ffi_helpers_nul.mp4").unwrap();
        let mut output = AVFormatContextOutput::create(&url).expect("muxer alloc");

        let tags = vec![
            ("title".to_owned(), "ok".to_owned()),
            ("bad\0key".to_owned(), "dropped".to_owned()),
            ("bad_value".to_owned(), "x\0y".to_owned()),
        ];
        set_format_metadata(&mut output, &tags);

        assert_eq!(read_metadata_entry(&output, c"title"), Some(c"ok"));
        assert_eq!(read_metadata_entry(&output, c"bad_value"), None);
    }
}
