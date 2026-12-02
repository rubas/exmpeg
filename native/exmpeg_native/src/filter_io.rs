//! Rejects a filter graph that reaches outside the graph: a filter or an
//! option that reads or writes a file or URL, loads a plugin or a model,
//! opens a socket, or captures the screen. It also rejects the filters
//! that wait on the wall clock inside FFmpeg, where a cancel cannot stop
//! them.
//!
//! A `:video_filter` may come from an end user, so the check runs before
//! FFmpeg creates any filter. A filter opens its files when it
//! initializes, and `AVFilterGraph::parse_ptr` initializes every filter,
//! so a check after the parse would come too late.
//!
//! The lists cover every filter of FFmpeg 9.0, including the filters that
//! need an external library or another OS. `AGENTS.md` says how to keep
//! them current.

use std::ffi::CStr;

use crate::errors::NativeError;
use crate::ffi_helpers;

/// Filters that need a file, a URL, a plugin, a socket, or the screen, or
/// that wait on the wall clock.
const BLOCKED_FILTERS: &[&str] = &[
    // Open a file or URL as an input.
    "movie",
    "amovie",
    "subtitles",
    "ass",
    // Read their data from a file.
    "lut1d",
    "lut3d",
    "removelogo",
    "find_rect",
    "fsync",
    "fieldhint",
    "nnedi",
    "arnndn",
    "vidstabtransform",
    "sofalizer",
    "ocio",
    "lensfun",
    "ocr",
    // Load a model, a shader, or an OpenCL program from a file.
    "dnn_processing",
    "dnn_detect",
    "dnn_classify",
    "sr",
    "derain",
    "libvmaf",
    "libvmaf_cuda",
    "asr",
    "whisper",
    "libplacebo",
    "program_opencl",
    "openclsrc",
    "xfade_opencl",
    "ocv",
    // Load a plugin library from a path.
    "frei0r",
    "frei0r_src",
    "ladspa",
    "lv2",
    // Write a file, by default to the working directory.
    "vidstabdetect",
    // Read commands from a file, and send commands that change the
    // options of other filters while the graph runs.
    "sendcmd",
    "asendcmd",
    // Listen on a network socket for commands.
    "zmq",
    "azmq",
    // Capture the screen (Windows).
    "ddagrab",
    "gfxcapture",
    "vsrc_amf",
    // Sleep until a wall-clock time or at the pace of the timestamps. The
    // options allow any length, and the NIF checks for a cancel only
    // between frames.
    "cue",
    "acue",
    "realtime",
    "arealtime",
];

/// Options that read or write a file, on filters that work without them.
const BLOCKED_OPTIONS: &[(&str, &[&str])] = &[
    ("drawtext", &["fontfile", "textfile"]),
    ("drawvg", &["file"]),
    ("qrencode", &["textfile"]),
    ("qrencodesrc", &["textfile"]),
    ("flite", &["textfile"]),
    ("showcqt", &["fontfile", "axisfile"]),
    ("cover_rect", &["cover"]),
    ("life", &["filename", "f"]),
    ("cellauto", &["filename", "f"]),
    ("curves", &["psfile", "plot"]),
    ("selectivecolor", &["psfile"]),
    ("paletteuse", &["debug_kdtree"]),
    ("deshake", &["filename"]),
    ("signature", &["filename"]),
    ("metadata", &["file"]),
    ("ametadata", &["file"]),
    ("psnr", &["stats_file", "f"]),
    ("ssim", &["stats_file", "f"]),
    ("ssim360", &["stats_file", "f"]),
    ("xpsnr", &["stats_file", "f"]),
    ("vmafmotion", &["stats_file"]),
    ("loudnorm", &["stats_file"]),
    ("firequalizer", &["dumpfile"]),
];

/// Checks the filter graph description `spec`, exactly as it goes to
/// `parse_ptr`.
pub(crate) fn check(spec: &CStr) -> Result<(), NativeError> {
    let filters = ffi_helpers::parse_filter_graph(spec).map_err(|err| {
        NativeError::new("invalid_request", "failed to parse video_filter spec")
            .with_detail("reason", err.to_string())
    })?;
    for filter in filters {
        if BLOCKED_FILTERS.contains(&filter.name.as_str()) {
            return Err(NativeError::new(
                "invalid_request",
                "video_filter uses a filter that exmpeg blocks",
            )
            .with_detail("filter", filter.name));
        }
        let Some((_, blocked)) = BLOCKED_OPTIONS
            .iter()
            .find(|(name, _)| *name == filter.name)
        else {
            continue;
        };
        if let Some(option) = filter
            .options
            .iter()
            .find(|o| blocked.contains(&o.as_str()))
        {
            return Err(NativeError::new(
                "invalid_request",
                "video_filter sets a filter option that exmpeg blocks",
            )
            .with_detail("option", option.clone())
            .with_detail("filter", filter.name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(spec: &CStr) -> (String, Option<String>) {
        let err = check(spec).expect_err("spec should be rejected");
        assert_eq!(err.r#type, "invalid_request");
        (
            err.details["filter"].clone(),
            err.details.get("option").cloned(),
        )
    }

    #[test]
    fn rejects_a_movie_source_in_any_chain() {
        assert_eq!(
            rejected(c"movie=/etc/passwd:f=tty[m];[in][m]overlay").0,
            "movie"
        );
        assert_eq!(
            rejected(c"null;amovie=http\\://example.com/a.mp3").0,
            "amovie"
        );
    }

    #[test]
    fn rejects_a_quoted_or_named_instance_of_a_blocked_filter() {
        assert_eq!(rejected(c"'movie'=/etc/passwd").0, "movie");
        assert_eq!(rejected(c"frei0r@fx=filter_name=/tmp/x.so").0, "frei0r");
    }

    #[test]
    fn rejects_a_file_option_given_by_name() {
        let (filter, option) = rejected(c"curves=preset=vintage:psfile=/etc/passwd");
        assert_eq!(
            (filter.as_str(), option.as_deref()),
            ("curves", Some("psfile"))
        );
    }

    #[test]
    fn rejects_a_file_option_given_by_position() {
        // `stats_file` is the first option of `psnr`.
        let (filter, option) = rejected(c"split[a][b];[a][b]psnr=/tmp/stats.log");
        assert_eq!(
            (filter.as_str(), option.as_deref()),
            ("psnr", Some("stats_file"))
        );
    }

    #[test]
    fn accepts_filters_without_file_options() {
        assert!(check(c"crop=iw:ih-8:0:4,scale=80:-2,format=0").is_ok());
        assert!(check(c"curves=preset=vintage,format=0").is_ok());
        assert!(check(c"split[a][b];[a][b]psnr,format=0").is_ok());
    }

    #[test]
    fn rejects_an_unparsable_spec() {
        let err = check(c"crop=iw:ih[").expect_err("spec should not parse");
        assert_eq!(err.message, "failed to parse video_filter spec");
    }
}
