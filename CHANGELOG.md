# Changelog

## 0.10.1 - 2026-12-31

### Security

- `extract_frame/3` and `extract_audio/3` handle an input whose picture
  size, sample rate or channel count changes on the way. Before, they read
  the changed frame in the old format, past the end of its memory. The
  output could then hold other data of the BEAM, or the BEAM crashed.
  `extract_frame/3` now writes the frame at its own size, and
  `extract_audio/3` returns
  `{:error, %Exmpeg.Error{reason: :unsupported}}`.
- The README no longer says that you can pass a user's filter string as the
  `:video_filter` of `transcode/3`. Some filters of FFmpeg have memory
  bugs that a filter string can reach, and they run inside the BEAM. Write
  the string yourself, or run FFmpeg for your users in a separate,
  sandboxed OS process.
- FFmpeg ends the process on some inputs instead of returning an error,
  and the BEAM ends with it. exmpeg now returns
  `{:error, %Exmpeg.Error{reason: :unsupported}}` before that happens for
  raw Bayer video with an odd height and XYZ video with undefined color
  primaries in `transcode/3`, and for audio that an FLV output has no
  header for in `remux/3`, `concat/3` and `transcode/3`.
- `remux/3`, `concat/3` and `transcode/3` return for an input with empty
  packets, such as an empty WebVTT cue, and an MPEG-PS output (`.mpg`,
  `.vob`). Before, the call could run without end and fill the log.

### Changed

- `transcode/3` returns `:unsupported` when the output container can't
  hold one of the codecs, like `remux/3` and `concat/3`. Before, it
  returned `:io_error`.
- `transcode/3` without `:fps` leaves a gap in the video as a gap, as the
  `ffmpeg` CLI does for MP4 and Matroska. Before, it filled each gap with
  copies of the last frame, so a small file with a long gap kept the call
  busy and filled the disk. Pass `:fps` for an output with a constant rate.

### Fixed

- A plain WAV fits into an FLV output. Before, the BEAM crashed.
- `concat/3` joins MPEG-TS and MPEG-PS inputs into an ASF or WMV output.
  Before, the BEAM crashed.
- An MP4 output of `transcode/3` shows its last frame. Before, players hid
  it.
- `transcode/3` lets the encoder choose its keyframes. Before, each frame
  kept the type it had in the input, so a ProRes, MJPEG or FFV1 input gave
  only keyframes. A test clip with `libx264` was more than twice as large
  as it is now.
- `probe/1` works in a source build against an FFmpeg that was configured
  with `--enable-small`, and returns `long_name: nil`. Before, it crashed
  the BEAM.
- A `language` in `:tags` counts again for an Ogg output of `remux/3` and
  `transcode/3`. In 0.10.0, the language of the input's track replaced it.

## 0.10.0 - 2026-12-23

### Changed

- Breaking: `start_s` of `remux/3` and `timestamp_s` of
  `extract_frame/3` count from the start of the input, like
  `ffmpeg -ss`, and so does the `timestamp_s` that `extract_frame/3`
  returns. Before, they were raw timestamps, so `duration_s: 1` on an
  MPEG-TS file that starts at 1.4 s wrote an empty file and still
  returned `{:ok, _}`. Nothing changes for an input that starts at zero.
- exmpeg accepts Rustler 0.37 and newer for a source build. Before, Mix
  refused exmpeg next to a dependency that needs Rustler 0.37. The
  README now says that a source build needs `:rustler` in your own deps.
- `duration_s` in the result of `transcode/3` is where the output ends.
  Before, it was the duration of the input, also when a `:video_filter`
  such as `setpts=2*PTS` made the output longer.
- The precompiled NIFs bring their codec libraries (LAME, Opus, libvpx and
  WebP), so you install no system package. Before, the NIF did not load on a
  host without them, and Ubuntu 22.04 and Debian 12 have no package with
  the `libvpx.so.9` that it needed.
- The precompiled NIF for aarch64 Linux needs glibc 2.35 (was 2.38), like
  the one for x86_64. It now runs on Ubuntu 22.04 and Debian 12.

### Fixed

- `remux/3`, `concat/3`, and `transcode/3` keep the language of each
  track and its flags, such as default and forced. Before, a player saw
  every track without a language. An `.m4a` file with cover art now also
  copies to `.m4a`; before, it failed with `:unsupported`.
- `extract_frame/3` finds the frame in a container without an index, such
  as MPEG-TS and FLV. Before, the seek could land between two keyframes,
  so it returned a later frame, or `:decode_error` near the end.
- `remux/3` without `start_s` keeps the first AAC packet, which comes
  before zero. Before, the output lost its first 1024 samples.
- A WAV file over 4 GiB is written as RF64. Before, its header had wrong
  sizes and the call still returned `{:ok, _}`. A smaller file stays a
  normal WAV and has 36 more bytes in its header.
- `transcode/3` to `libopus` works from 44.1 kHz audio without
  `:sample_rate`. It picks the closest rate that the encoder accepts, as
  `extract_audio/3` does. Before, it failed with `:io_error`.
- A `:progress` process or an `Exmpeg.Buffer` of another node returns
  `:invalid_request`. Before, the call raised.
- `extract_frame/3` no longer replaces the destination when its caller
  died while a large image was encoded.

## 0.9.0 - 2026-12-23

### Fixed

- `concat/3` reports the playback time of Matroska segments that keep
  the source timestamps. Before, it counted their start times again
  and left gaps before later segments.
- `concat/3` keeps subtitle lines that start at the same time
  together. Before, each further line started a millisecond after the
  one before it.
- `concat/3` rejects Matroska inputs whose attachments differ, such as
  the font of their subtitles, with `:invalid_request`. Before, the
  output kept only the first input's attachments, so a later input lost
  its font.
- `concat/3` rejects video inputs whose sample aspect ratios differ,
  with `:invalid_request`. Before, the output showed every input at
  the first input's ratio, so a 4:3 clip after a 16:9 one played
  stretched.
- `concat/3` checks each codec parameter against the first input that
  sets it. Before, when the first input left a parameter unset, such as
  the aspect ratio of an MP4 or the size of an MPEG-TS part cut inside a
  GOP, later inputs that differed in it joined without an error.
- `concat/3` joins Matroska files whose video has B-frames, such as
  libx264 output with default settings, also when the durations of its
  first frames differ. Before, it failed with `:io_error`.
- `remux/3`, `concat/3`, and the copied streams of `transcode/3` keep
  the stream's sample aspect ratio and a Matroska attachment. Before, a
  video whose container set the aspect ratio, such as a 4:3 frame shown
  at 16:9, came out with square pixels, and a Matroska file with an
  attached font failed: `remux/3` with `:unsupported`, `transcode/3`
  with `:io_error`.

### Changed

- The NIF uses rustler 0.39, which catches a panic in a resource
  callback, so it can no longer crash the BEAM.
- CI uses OTP 29.2 (was 29.1.3), which fixes GHSA-c27v-55x7-wfvf in
  `public_key` and six other OTP advisories.

## 0.8.1 - 2026-12-02

### Security

- `transcode/3` returns `{:error, %Exmpeg.Error{reason: :unsupported}}`
  when the video frames change size or pixel format mid-stream, such as
  with `video_filter: "scale=w='if(lt(n,5),iw,iw/2)':h=-2:eval=frame"`.
  Before, a source build against FFmpeg 9.0.2 or older handed the
  smaller frame to an encoder that reads frames at the size it opened
  with. FFmpeg 9.0.3 rejects such a frame too, so the precompiled NIFs
  of 0.8.0 return an `:encode_error` instead.

## 0.8.0 - 2026-12-02

### Security

- Breaking: `transcode/3` rejects a `:video_filter` that reaches outside
  the filter graph. Before, a filter string could draw a local file into
  the output (`movie=/etc/passwd:f=tty`), send an HTTP request
  (`movie=http\://host/path`), write a file (`psnr=stats_file=/path`), or,
  in a source build against a distro FFmpeg, load a plugin library from a
  path (`frei0r`, `ladspa`). Now the call returns
  `{:error, %Exmpeg.Error{reason: :invalid_request}}` before FFmpeg
  creates any filter, and `details` names the `"filter"`, plus the
  `"option"` when only the option is blocked. The README section
  "Untrusted input" lists what the check covers.
- A `:video_filter` that FFmpeg cannot link to the video source, such as
  `[in]anull,anullsink;nullsrc`, returns
  `{:error, %Exmpeg.Error{reason: :invalid_request}}`. Before, the NIF
  freed memory twice on that error path and aborted the BEAM.
- The precompiled NIFs bundle FFmpeg 9.0.3 (was 9.0.2), a point release
  with overflow and bounds fixes in decoders, demuxers, and filters. The
  release build checks the FFmpeg source against a pinned SHA-256.

## 0.7.0 - 2026-11-12

### Changed

- Breaking: `Exmpeg.probe/1` now reports `codec` and `codec_long_name`
  the way ffprobe reports `codec_name` and `codec_long_name`: the codec
  name, such as `"mp3"` and `"av1"`, not the name of the first decoder,
  such as `"mp3float"` and `"libdav1d"`. The value no longer depends on
  the decoders in the FFmpeg build, so a source build and the precompiled
  NIF report the same name. Names that were already codec names, such as
  `"h264"`, `"aac"`, `"vp9"`, `"opus"`, and `"pcm_s16le"`, stay the
  same.

### Fixed

- `extract_audio/3` and `transcode/3` re-encode a plain mono or stereo
  WAV again. Before, every call that resampled or re-encoded such a file,
  for example to `.mp3`, `.m4a`, or `.opus`, returned
  `{:error, %Exmpeg.Error{reason: :io_error}}` with the message
  ``AVERROR(-1668179713): `Input changed` ``. The WAV leaves its channel
  layout unspecified, and the decoder now gets the default layout for its
  channel count, as in the `ffmpeg` CLI.
- The README lists `libwebpmux3` among the runtime libraries of the
  precompiled NIFs. A host without it cannot load the NIF.

### Security

- The precompiled NIFs bundle FFmpeg 9.0.2 (was 9.0.1). It fixes three
  heap writes that a crafted file reaches in the APAC, Cook, and VVC
  decoders: CVE-2026-125267, CVE-2026-125203, and CVE-2026-125244. Source
  builds (`EXMPEG_BUILD=1`) get the fixes from the FFmpeg 9.0.2 of the
  host.

## 0.6.0 - 2026-09-23

### Changed

- Breaking for source builds (`EXMPEG_BUILD=1`): the NIF now needs FFmpeg
  9 shared libraries and no longer builds against FFmpeg 8. Install FFmpeg
  9 and its dev packages before you compile. Precompiled-NIF consumers
  are unaffected.
- Source builds need access to GitHub again. `rsmpeg` comes from our fork
  `rubas/rsmpeg` at a pinned revision, not from crates.io, until an rsmpeg
  release on crates.io supports FFmpeg 9.
- The precompiled NIFs bundle FFmpeg 9.0.1 (was 8.1.3). The bundled
  libraries have the new FFmpeg 9 major versions, for example
  `libavcodec.so.63` and `libavutil.so.61`. `Exmpeg.version/0` reports
  the FFmpeg 9 library versions: `avformat` and `avcodec` 63.x and
  `avutil` 61.x (was 62.x and 60.x).

## 0.5.0 - 2026-09-23

### Changed

- `concat/3` rejects inputs whose codec parameters differ. It returns
  `{:error, %Exmpeg.Error{reason: :invalid_request}}` when a stream's
  profile, sample rate, sample format, channel layout, size, pixel format,
  or H.264/HEVC parameter sets (avcC or hvcC) differ from the first input.
  Before, such a join succeeded and played wrong, for example PCM at
  44100 Hz joined with 48000 Hz. A parameter that the probe could not read
  is not compared. The error details name the `"field"`, `"expected"`, and
  `"got"`, and the `"stream"` for a per-stream field. A stream count or
  codec mismatch, which 0.4.1 already rejected, now also has the
  `"field"` detail (`"stream_count"` or `"codec_id"`). A codec mismatch
  gives codec names such as `"h264"` in `"expected"` and `"got"`, not
  numeric codec ids. Concat checks every input before it writes the
  output. To join such inputs, transcode them to the same parameters
  first.
- `transcode/3` output timestamps change. Video keeps the timestamps the
  source and the filter graph produce, and re-encoded audio starts at the
  timestamp of its first decoded frame. Before, video frames were
  restamped at a fixed cadence and audio started at 0. The packet times now
  match the `ffmpeg` CLI for the same command. A source with a negative
  start time now gives output that starts at zero.
- Source builds (`EXMPEG_BUILD=1`) require Rust 1.98 or newer (was 1.91).
  Precompiled-NIF consumers are unaffected.
- The precompiled NIFs bundle FFmpeg 8.1.3 (was 8.1). It includes upstream
  bounds and overflow fixes in decoders and demuxers.
- `remux/3` with `:duration_s` ends each stream on its decode timestamp,
  like `ffmpeg -t -c copy`. A B-frame video stream keeps its in-window
  frames and the frames they reference, so the cut can run a few frames
  past the window.
- `rsmpeg` resolves from crates.io (`=0.18.0`), not from a git revision. A
  source build no longer fetches from GitHub.
- CI uses Elixir 1.20.4, OTP 29.1.1, and Rust 1.98.1. `mix.exs` keeps
  `elixir: "~> 1.17"` as the minimum version.
- Dev and test dependencies (`ex_doc`, `ex_dna`, `ex_slop`) and the Cargo
  lockfile take compatible releases. The runtime deps do not move:
  `rustler_precompiled` stays 0.9.0 and `rustler` stays 0.38.0.
- The `:video_filter` option of `transcode/3` is documented.
- The README states that the open of an input, and so `probe/1`, cannot be
  cancelled. The FFmpeg defaults limit only the stream analysis, not the
  container header read.

### Fixed

- The precompiled macOS (Apple Silicon) NIF loads again. The archive now
  ships `libavdevice`, which the NIF loads. No bundled library loads
  `libX11`, and every bundled library finds its siblings through
  `@loader_path`.
- Audio re-encoding in `transcode/3` and `extract_audio/3` could abort the
  VM with `free(): invalid pointer`. A channel layout was copied into
  uninitialised memory.
- `extract_audio/3` progress messages report the number of muxed packets
  in `packets_written`, not the sample count.
- `concat/3` moves each input from its own start time to the end of the
  previous input. The output starts at zero and has no gap at a join,
  also for MPEG-TS segments and MP4 files with an edit-list offset.
- `transcode/3` checks for a dead caller while the video filter graph
  drains, so a long `tpad` or `reverse` stops within about 100 ms.
- `transcode/3` re-encodes into Matroska and other global-header
  containers with out-of-band codec headers. libx264 into `.mkv` no longer
  fails with `:io_error`.
- `transcode/3` keeps a source frame rate that only the container carries
  (FFV1, VP8, VP9, MJPEG, ProRes) instead of converting to 25 fps.
- `transcode/3` and `extract_frame/3` keep the sample aspect ratio, also
  one that only the container carries. A resize with both `:width` and
  `:height` in another proportion keeps the display aspect ratio, as the
  `ffmpeg` `scale` filter does.
- `transcode/3` keeps the timestamps a custom `:video_filter` produces
  (`setpts`, `select`, `tpad`, variable frame rate). A frame whose
  timestamp does not advance is dropped, as in the `ffmpeg` CLI.
- `transcode/3` re-encodes a raw H.264 stream that carries no timestamps.
- `transcode/3` keeps the offset of a re-encoded audio or video stream
  that starts later than the other streams, and keeps a gap inside
  re-encoded audio in line with the video.

### Removed

- The Hex package no longer ships `usage-rules.md`. The `Exmpeg`
  moduledoc documents the public API.

## 0.4.1 - 2026-06-17

### Changed

- Build and test against FFmpeg 8.1 (was 8.0.1): the CI verification
  build, the distributed precompiled-NIF release artefacts, and the local
  `devenv` toolchain now all target FFmpeg 8.1. The pinned rsmpeg
  revision compiles unchanged against 8.1's libavformat 62.x, so there is
  no source or API change. Consumers building from source
  (`EXMPEG_BUILD=1`) should link against an FFmpeg 8.x install;
  precompiled-NIF consumers are unaffected.

## 0.4.0 - 2026-06-11

### Added

- `Exmpeg.load_buffer/1` returns an opaque, reusable `Exmpeg.Buffer` for
  in-memory input. Unlike `{:memory, binary}`, which copies the whole
  binary into the NIF on every call, a buffer copies the bytes once into
  a refcounted native resource; passing it to later operations (or as
  repeated `concat/3` inputs) is then a refcount bump, not another copy.
  A buffer is accepted anywhere an input source is.

### Changed

- `transcode/3` no longer silently downmixes a surround (>2-channel)
  source to stereo when `:channels` is omitted and the audio is
  re-encoded. It now returns `{:error, %Exmpeg.Error{reason:
  :invalid_request}}` and requires an explicit `:channels` (1 or 2),
  matching `extract_audio/3`. Mono/stereo sources are unaffected.
- Updated `rustler` to 0.38. Source builds (`EXMPEG_BUILD=1`) now require
  Rust 1.91 or newer (rustler 0.38 raised its MSRV). Precompiled-NIF
  consumers are unaffected.
- Widened the `rustler_precompiled` requirement to `~> 0.9` (already
  resolved to 0.9.0).
- Bumped dev/test dependencies (`credo`, `ex_doc`, `ex_dna`, `ex_slop`)
  and refreshed transitive Rust crate versions and GitHub Actions pins.

### Security

- Output paths that look like a protocol URL (`http://`, `ftp://`,
  `rtmp://`, `tcp://`, ...) are now rejected with `:invalid_request`
  before any work, closing a write-side SSRF where libavformat would open
  a network write from a caller-controlled destination. Local paths
  (including Windows drive letters) are unaffected.
- Every input is now opened with FFmpeg's `protocol_whitelist` pinned.
  `{:memory, binary}` inputs are restricted to `crypto,data` (no
  filesystem, no network) and filesystem-path inputs to
  `file,crypto,data`. This closes an SSRF / local-file-disclosure vector
  where a crafted manifest demuxer (HLS, DASH, `concat`) could drive
  libavformat into opening attacker-controlled URLs from untrusted media.

### Performance

- `extract_audio/3` skips the resampler and the sample FIFO when the
  decoded audio already matches the target format, rate, and channel
  layout and the encoder accepts arbitrary chunk sizes (the PCM case),
  sending each decoded frame straight to the encoder. Output is
  unchanged; the conversion path is unaffected.

### Fixed

- `remux/3`'s closing progress message now reports the real final
  `current_pts_s` (the largest written packet pts) instead of `0.0` when
  no `:duration_s` was given, so a subscriber rendering
  `current_pts_s / total_duration_s` sees ~100% at completion rather than
  0%.
- A Rust panic mid-write no longer leaks the `.partial` file on disk. The
  output write now arms an RAII guard that removes the partial on any
  early exit, including a panic unwind (which `catch_unwind` only catches
  one frame up), and is disarmed only after the rename onto the
  destination succeeds.
- `extract_audio/3` to `.opus` / `.ogg` at a sample rate other than
  48 kHz no longer produces a file whose container duration is wrong. The
  Ogg muxer pins Opus streams to a `1/48000` time_base, so encoder
  packets are now rescaled into the muxer's chosen stream time_base
  before writing (previously a 16 kHz extraction reported ~3x short).
  WAV/MP3/M4A/FLAC are unaffected (the rescale is an identity there).
- `transcode/3` with a mix of copied and re-encoded streams no longer
  desyncs them when the source does not start at timestamp 0 (MPEG-TS
  captures, edit-list offsets). Re-encoded streams use zero-based
  counters; copied packets now have the container start time subtracted
  too, so both share a zero origin while keeping their true inter-stream
  offset.
- Disk writes now use a per-call unique partial path
  (`<stem>.partial.<nonce>.<ext>`) instead of a deterministic one. Two
  concurrent writes to the same destination (duplicate jobs, a retry
  racing a slow first attempt, two nodes on shared storage) no longer
  share a partial file, so one call can no longer unlink or rename
  another's in-progress output. The guarantee is now
  last-complete-rename-wins: every observable destination state is a
  complete file.
- Several inputs that passed option validation but then raised inside the
  NIF decode now return `{:error, %Exmpeg.Error{reason: :invalid_request}}`
  as the contract promises: an `:fps` component past the i32 range, a
  bitrate past the i64 range, a non-UTF-8 path/output binary, and an opts
  list containing a non-`{key, value}` element.
- `transcode/3` with a custom `:video_filter` that has no `fps` filter no
  longer corrupts output timing. Filtered frames are now stepped by one
  frame interval in the encoder time_base instead of by a bare `1`, so a
  chain like `crop=...` keeps the real duration instead of collapsing the
  stream to a few microseconds. The default filter chain is unaffected.
- `concat/3` no longer corrupts timing when an input's container
  duration is unknown (mkv/webm from a non-seekable sink such as
  MediaRecorder or an interrupted capture). The per-stream offset is now
  advanced from the tracked end of the written packets instead of being
  left in place, so the following input no longer overlaps and trips the
  monotonic-dts ratchet (which flattened its real inter-frame gaps).
  `duration_s` now reports the summed input durations instead of `0.0`.
- `remux/3` and `concat/3` now return `{:error, %Exmpeg.Error{reason:
  :unsupported}}` for an unknown output extension or a codec the chosen
  container cannot hold (e.g. h264 into `.wav`), matching the documented
  contract, instead of the generic `:io_error` they returned before.
- `remux/3` with `:duration_s` no longer truncates other streams when one
  stream reaches the window edge first. Each kept stream now ends
  individually; the copy loop stops only once every kept stream has
  passed the window (or the input hits EOF), so interleaved audio is not
  cut short relative to video. Packets with no pts are bounded by their
  dts instead of bypassing the window check.
- Long-running operations (`remux/3`, `extract_frame/3`,
  `extract_audio/3`, `concat/3`, `transcode/3`) now stop when the calling
  process dies. They check caller liveness on a ~100 ms throttle and, on
  a dead caller, remove the partial output and return
  `{:error, %Exmpeg.Error{reason: :cancelled}}` instead of running the
  dirty-scheduler job to completion. Adds the new `:cancelled` error
  reason.

## 0.3.0 - 2026-05-20

Initial public release. Native Elixir bindings for FFmpeg 8 via the
`rsmpeg` Rust crate, packaged as a Rustler NIF - in-process calls
instead of shelling out to the `ffmpeg` / `ffprobe` CLIs.

### Operations

- `Exmpeg.version/0` - linked FFmpeg sub-library versions and configure
  flags.
- `Exmpeg.probe/1` - container + per-stream metadata (`ffprobe`).
- `Exmpeg.remux/3` - stream copy between containers with optional
  `start_s` / `duration_s` window, `:drop_audio` / `:drop_video` /
  `:drop_subtitles`, and a `:tags` keyword/map for container metadata.
- `Exmpeg.extract_frame/3` - single-frame thumbnail at a timestamp,
  written as `.jpg` / `.png` / `.bmp` / `.webp`, with optional
  aspect-preserving resize.
- `Exmpeg.extract_audio/3` - decoded audio to `.wav`, `.mp3`,
  `.m4a` / `.aac`, `.opus` / `.ogg`, or `.flac`, with optional
  sample-rate / channel-count / bitrate selection. Sample rate snaps to
  the encoder's supported list when needed (e.g. libopus
  8/12/16/24/48 kHz).
- `Exmpeg.concat/3` - join multiple inputs sharing the same stream
  layout into a single output without re-encoding.
- `Exmpeg.transcode/3` - per-stream re-encode with codec / bitrate /
  scale / fps / sample-rate selection driven by an `AVFilterGraph`, plus
  a raw `:video_filter` filter-graph spec. Streams marked `"copy"` are
  stream-copied.

### Inputs and progress

- **Memory inputs** - every read-side operation accepts
  `{:memory, binary}` in place of a filesystem path, backed by a custom
  `AVIOContextCustom` with read + seek callbacks so demuxers that seek
  (`mp4` `moov`, `matroska` cues) work without a temp file.
- **Progress callbacks** - `remux/3`, `extract_audio/3`, `concat/3`, and
  `transcode/3` accept `progress: pid()` and send throttled
  `{:exmpeg_progress, %{...}}` messages plus a final tick after
  `write_trailer`.

### Packaging

- Precompiled NIFs for `aarch64-apple-darwin`,
  `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`; other
  targets build from source with `EXMPEG_BUILD=1`.
- The precompiled tarballs bundle an **LGPL-only** FFmpeg 8 (libmp3lame,
  libopus, libvpx; no `--enable-gpl`), so they redistribute cleanly
  under this package's MIT license. H.264 / H.265 software encoding
  (`libx264` / `libx265`, GPL) is not in the precompiled binaries and
  returns `:unsupported`; build from source against a GPL-enabled
  FFmpeg 8 to use them. H.264/H.265 decoding is unaffected.

### Safety

- The Rust crate is built on rsmpeg's safe wrappers with
  `#![deny(unsafe_code)]` at the root. All `unsafe` is confined to
  `ffi_helpers.rs`, each block carrying a `SAFETY:` comment.
- Every NIF entry point is wrapped in `run_with_panic_protection`, so a
  Rust panic surfaces as `{:error, %{type: "nif_panic"}}` instead of
  crashing the BEAM.
- Size options (`:width` / `:height` / `:sample_rate`) are bounded at
  the API boundary so an absurd value cannot trigger an out-of-memory
  allocation inside the NIF.
- Disk writes are atomic: operations write a `<stem>.partial.<ext>`
  sibling and rename onto the destination only after the muxer trailer
  is written; a mid-encode failure removes the partial.
