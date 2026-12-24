use anyhow::{Result, anyhow};
#[cfg(unix)]
use libc;
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
};
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

use crate::{
    common::{HideConsole, TickUnit, ToRunTimeTicks},
    device_profile::{AudioCodec, VideoCodec},
    playback::hw_accel::{Accelerator, HdrTreatment, NoAccel, TonemapOptions},
};
use remux_sdks::remux::{
    EncodingPreset, HardwareAccelerationType, MediaSourceInfo, MediaStream,
    MediaStreamType, VideoRangeType,
};

use super::{
    codec::{CodecTarget, EncodeQuality, VideoEncoder, video_encode_args},
    session::{SegmentContainer, TranscodeSession, TranscodeState},
};

/// Assumed source video bitrate when the probe couldn't tell (live feeds,
/// failed probes). Hardware encoders treat `-b:v` as a target, so without
/// this a high client cap (100+ Mbps on a LAN) would become the encode rate.
const UNKNOWN_SOURCE_VIDEO_BITRATE: u32 = 5_000_000;

/// Pick the video bitrate for a transcode: the lowest of the source bitrate
/// (or `UNKNOWN_SOURCE_VIDEO_BITRATE` when unknown), the client's requested
/// `VideoBitRate` and its `MaxStreamingBitrate`. Zero, negative and
/// out-of-range values are treated as unknown.
pub(crate) fn effective_video_bitrate(
    source_bitrate: Option<i64>,
    requested_bitrate: Option<i64>,
    max_bitrate: Option<i64>,
) -> u32 {
    let known = |value: Option<i64>| {
        value
            .and_then(|value| u32::try_from(value).ok())
            .filter(|&value| value > 0)
    };
    [
        known(source_bitrate).unwrap_or(UNKNOWN_SOURCE_VIDEO_BITRATE),
        known(requested_bitrate).unwrap_or(u32::MAX),
        known(max_bitrate).unwrap_or(u32::MAX),
    ]
    .into_iter()
    .min()
    .unwrap_or(UNKNOWN_SOURCE_VIDEO_BITRATE)
}

pub async fn detect_hardware_acceleration() -> HardwareAccelerationType {
    let detected = probe_hw_accel().await;
    info!(hw_accel = ?detected, "Hardware acceleration detected");
    detected
}

/// Detect the VAAPI driver name for the primary DRM render node.
/// Returns "iHD" for Intel (vendor 0x8086), empty string for others.
/// Probe the VAAPI device by running ffmpeg in verbose mode and inspecting
/// the driver string it reports.  Mirrors Jellyfin's `CheckVaapiDeviceByDriverName`.
///
/// Returns "iHD" for Intel iHD driver, "i965" for Intel legacy, or "" if
/// the device is unavailable or the driver is unknown.
pub async fn detect_vaapi_driver(vaapi_device: &str) -> String {
    let device = if vaapi_device.is_empty() {
        "/dev/dri/renderD128"
    } else {
        vaapi_device
    };

    let result = tokio::process::Command::new(crate::tools::ffmpeg())
        .args([
            "-v",
            "verbose",
            "-hide_banner",
            "-init_hw_device",
            &format!("vaapi=va:{device}"),
        ])
        .hide_console()
        .output()
        .await;

    let output = match result {
        Ok(o) => String::from_utf8_lossy(&o.stderr).into_owned(),
        Err(e) => {
            warn!("Could not probe VAAPI device for driver detection: {e}");
            return String::new();
        }
    };

    if output.contains("Intel iHD driver") {
        "iHD".to_string()
    } else if output.contains("Intel i965 driver") {
        "i965".to_string()
    } else {
        String::new()
    }
}

/// Probe whether ffmpeg can derive an OpenCL device from the VAAPI device and
/// has `tonemap_opencl`. Mirrors Jellyfin's `IsOpenclFullSupported`: without
/// an OpenCL runtime (e.g. no intel-compute-runtime) the derive fails.
pub async fn detect_opencl_tonemap(vaapi_device: &str, vaapi_driver: &str) -> bool {
    let device = if vaapi_device.is_empty() {
        "/dev/dri/renderD128"
    } else {
        vaapi_device
    };
    let driver_opt = if vaapi_driver.is_empty() {
        String::new()
    } else {
        format!(",driver={vaapi_driver}")
    };

    let filters = match tokio::process::Command::new(crate::tools::ffmpeg())
        .args(["-hide_banner", "-filters"])
        .hide_console()
        .output()
        .await
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(e) => {
            warn!("Could not list ffmpeg filters for OpenCL detection: {e}");
            return false;
        }
    };
    if !filters
        .split_whitespace()
        .any(|w| w == "tonemap_opencl")
    {
        return false;
    }

    match tokio::process::Command::new(crate::tools::ffmpeg())
        .args([
            "-v",
            "error",
            "-hide_banner",
            "-init_hw_device",
            &format!("vaapi=va:{device}{driver_opt}"),
            "-init_hw_device",
            "opencl=ocl@va",
            "-f",
            "lavfi",
            "-i",
            "nullsrc=s=64x64",
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ])
        .hide_console()
        .output()
        .await
    {
        Ok(o) => o
            .status
            .success(),
        Err(e) => {
            warn!("Could not probe OpenCL device: {e}");
            false
        }
    }
}

/// Probe whether the VAAPI device decodes HEVC Main 10, which Intel Gen9 and
/// older GPUs can't. Encodes a few 10-bit frames with libx265 and decodes them
/// with the same `-hwaccel vaapi` + `scale_vaapi` shape a transcode uses: when
/// the GPU can't decode them, ffmpeg falls back to CPU frames that
/// `scale_vaapi` rejects, and exits with an error. Returns true when the
/// sample can't be made (no libx265), leaving hardware decode the default.
pub async fn detect_hevc_10bit_hw_decode(
    vaapi_device: &str,
    vaapi_driver: &str,
) -> bool {
    use tokio::io::AsyncWriteExt;

    let device = if vaapi_device.is_empty() {
        "/dev/dri/renderD128"
    } else {
        vaapi_device
    };
    let driver_opt = if vaapi_driver.is_empty() {
        String::new()
    } else {
        format!(",driver={vaapi_driver}")
    };

    let sample = match tokio::process::Command::new(crate::tools::ffmpeg())
        .args([
            "-v",
            "error",
            "-hide_banner",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x240:r=24",
            "-frames:v",
            "3",
            "-c:v",
            "libx265",
            "-pix_fmt",
            "yuv420p10le",
            "-x265-params",
            "log-level=none",
            "-f",
            "hevc",
            "-",
        ])
        .hide_console()
        .output()
        .await
    {
        Ok(o)
            if o.status
                .success()
                && !o
                    .stdout
                    .is_empty() =>
        {
            o.stdout
        }
        Ok(_) => return true,
        Err(e) => {
            warn!("Could not make an HEVC Main 10 sample: {e}");
            return true;
        }
    };

    let mut child = match tokio::process::Command::new(crate::tools::ffmpeg())
        .args([
            "-v",
            "error",
            "-hide_banner",
            "-init_hw_device",
            &format!("vaapi=va:{device}{driver_opt}"),
            "-filter_hw_device",
            "va",
            "-hwaccel",
            "vaapi",
            "-hwaccel_output_format",
            "vaapi",
            "-f",
            "hevc",
            "-i",
            "-",
            "-vf",
            "scale_vaapi=format=nv12",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .hide_console()
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Could not probe HEVC Main 10 hardware decode: {e}");
            return true;
        }
    };
    if let Some(mut stdin) = child
        .stdin
        .take()
    {
        let _ = stdin
            .write_all(&sample)
            .await;
    }
    match child
        .wait()
        .await
    {
        Ok(status) => status.success(),
        Err(e) => {
            warn!("Could not probe HEVC Main 10 hardware decode: {e}");
            true
        }
    }
}

async fn probe_hw_accel() -> HardwareAccelerationType {
    let supported = match tokio::process::Command::new(crate::tools::ffmpeg())
        .args(["-hide_banner", "-hwaccels"])
        .hide_console()
        .output()
        .await
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout).to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!(
                "ffmpeg not found — transcoding and hardware acceleration detection will not work. \
                 Set the FFMPEG_PATH environment variable to the ffmpeg binary path."
            );
            String::new()
        }
        Err(e) => {
            warn!("Could not run ffmpeg to detect hwaccels: {e}");
            String::new()
        }
    };

    select_hw_accel(
        &supported,
        |p| std::path::Path::new(p).exists(),
        || {
            std::fs::read_to_string("/sys/class/drm/renderD128/device/vendor")
                .ok()
                .map(|s| {
                    s.trim()
                        .to_string()
                })
        },
    )
}

pub(crate) fn select_hw_accel(
    hwaccels_output: &str,
    device_exists: impl Fn(&str) -> bool,
    drm_vendor: impl Fn() -> Option<String>,
) -> HardwareAccelerationType {
    let has = |name: &str| {
        hwaccels_output
            .lines()
            .any(|l| l.trim() == name)
    };

    let has_render_node = device_exists("/dev/dri/renderD128");
    let is_intel = drm_vendor().as_deref() == Some("0x8086");

    if has("cuda") && device_exists("/dev/nvidia0") {
        HardwareAccelerationType::Nvenc
    } else if has("qsv") && has_render_node && is_intel {
        HardwareAccelerationType::Qsv
    } else if has("vaapi") && has_render_node {
        HardwareAccelerationType::Vaapi
    } else if has("videotoolbox") && cfg!(target_os = "macos") {
        HardwareAccelerationType::VideoToolbox
    } else if has("v4l2m2m") && device_exists("/dev/video0") {
        HardwareAccelerationType::V4l2m2m
    } else if has("rkmpp") && device_exists("/dev/mpp_service") {
        HardwareAccelerationType::Rkmpp
    } else {
        HardwareAccelerationType::None
    }
}

/// Max seconds to buffer ahead of the current playback position.
const MAX_BUFFER_SECS: u32 = 300;
/// Seconds behind the playback position before a segment is eligible for deletion.
const SEGMENT_KEEP_SECS: u32 = 30;
/// How far back a live stream can be rewound or paused: the length of its
/// sliding HLS playlist.
const LIVE_REWIND_SECS: u32 = 30 * 60;

/// Send SIGSTOP/SIGCONT to a process by PID on Unix.
#[cfg(unix)]
fn send_signal(pid: u32, sig: libc::c_int) {
    unsafe { libc::kill(pid as libc::pid_t, sig) };
}
#[cfg(not(unix))]
fn send_signal(_pid: u32, _sig: i32) {}

/// Spawn the buffer-throttle task. It pauses/resumes ffmpeg so it never
/// encodes more than MAX_BUFFER_SECS ahead of what the client has requested.
///
/// A live stream is never paused: the source keeps sending, so a stopped
/// ffmpeg falls behind or loses the connection, and a client that sends no
/// progress reports would read as "nothing played" and stall after
/// MAX_BUFFER_SECS. Jellyfin throttles only recorded files. Its segments are
/// kept for LIVE_REWIND_SECS (ffmpeg's sliding playlist deletes them), so a
/// viewer can pause and rewind.
///
/// `start_index` is this run's `-start_number` (see `segment_start_index`):
/// segment file names are numbered from the seek position, not from 0, so
/// it must be subtracted from whatever index ffmpeg has reached before
/// converting to a duration — otherwise a seek into the middle of a long
/// file reads as already having buffered the seek offset itself and pauses
/// ffmpeg almost immediately.
fn spawn_buffer_monitor(
    output_dir: PathBuf,
    segment_length: u32,
    start_index: u32,
    playback_offset_secs: Arc<AtomicU32>,
    ffmpeg_pid: Arc<AtomicU32>,
    mut stop_rx: tokio::sync::oneshot::Receiver<()>,
    play_session_id: String,
    is_live: bool,
) {
    tokio::spawn(async move {
        let mut paused = false;
        let mut ticks: u32 = 0;
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            }
            ticks += 1;

            let pid = ffmpeg_pid.load(Ordering::Relaxed);
            let buffered_secs = buffered_secs_from_segments(
                highest_segment_index(&output_dir),
                start_index,
                segment_length,
            );
            // playback_offset_secs is how far the client has actually played
            // relative to the start of this transcode session (from progress reports).
            let playback_secs = playback_offset_secs.load(Ordering::Relaxed);

            let ahead = buffered_secs.saturating_sub(playback_secs);

            if !is_live && pid != 0 && !paused && ahead >= MAX_BUFFER_SECS {
                debug!(play_session_id, pid, ahead, "Buffer full — pausing ffmpeg");
                #[cfg(unix)]
                send_signal(pid, libc::SIGSTOP);
                paused = true;
            } else if pid != 0
                && paused
                && ahead < MAX_BUFFER_SECS.saturating_sub(segment_length * 2)
            {
                debug!(
                    play_session_id,
                    pid, ahead, "Buffer drained — resuming ffmpeg"
                );
                #[cfg(unix)]
                send_signal(pid, libc::SIGCONT);
                paused = false;
            }

            // Every 30 seconds, delete segments that are no longer needed.
            if ticks % 30 == 0 {
                if let Some(cutoff_idx) =
                    cleanup_cutoff(is_live, playback_secs, segment_length)
                {
                    delete_old_segments(&output_dir, cutoff_idx);
                }
            }
        }

        // Ensure ffmpeg isn't left paused when we stop monitoring.
        if paused {
            let pid = ffmpeg_pid.load(Ordering::Relaxed);
            if pid != 0 {
                #[cfg(unix)]
                send_signal(pid, libc::SIGCONT);
            }
        }
    });
}

/// The segment index below which segments can be deleted, if any: a few
/// seconds behind the playback position of a recorded stream. A live stream
/// has none, as its sliding playlist (see `LIVE_REWIND_SECS`) already deletes
/// what it no longer lists, and clients may report no position at all.
fn cleanup_cutoff(
    is_live: bool,
    playback_secs: u32,
    segment_length: u32,
) -> Option<u32> {
    if is_live || playback_secs <= SEGMENT_KEEP_SECS {
        return None;
    }
    let cutoff = (playback_secs - SEGMENT_KEEP_SECS) / segment_length.max(1);
    (cutoff > 0).then_some(cutoff)
}

/// Parses the numeric index out of a segment filename — `segment_00042.ts`,
/// `segment_00042.m4s`, etc. Extension-agnostic on purpose: HEVC-copy
/// sessions write fMP4 `.m4s` segments instead of `.ts`, and every caller
/// here only cares about the index, not the container.
fn segment_index(name: &str) -> Option<u32> {
    name.rsplit('_')
        .next()?
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// Delete segment files whose index is less than `cutoff_idx`.
fn delete_old_segments(dir: &PathBuf, cutoff_idx: u32) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(idx) = segment_index(&name.to_string_lossy()) else {
            continue;
        };
        if idx < cutoff_idx {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Highest segment index currently on disk, or `None` if there are no
/// segments yet. Used instead of a file count so the buffer-ahead
/// calculation in `spawn_buffer_monitor` stays correct after
/// `delete_old_segments` starts pruning old segments (file count would
/// then undercount how far ffmpeg has actually gotten).
fn highest_segment_index(dir: &PathBuf) -> Option<u32> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            segment_index(
                &e.file_name()
                    .to_string_lossy(),
            )
        })
        .max()
}

/// The HLS segment index a seek offset lands on — this session's
/// `-start_number` / `#EXT-X-MEDIA-SEQUENCE` base. Segment files are named
/// from this index, not from 0, so anything comparing segment indexes across
/// a seek (the buffer monitor, the playlist) must account for it.
fn segment_start_index(start_time_ticks: Option<i64>, segment_length: u32) -> u32 {
    start_time_ticks
        .map(|t| (t as f64 / 10_000_000.0 / segment_length as f64).floor() as u32)
        .unwrap_or(0)
}

/// Seconds of ffmpeg output currently buffered, given the highest segment
/// index found on disk. `start_index` (see `segment_start_index`) must be
/// subtracted first: segment numbering is absolute (offset by the seek
/// position), while the buffer-ahead comparison against `playback_secs`
/// needs a duration relative to where this run started.
fn buffered_secs_from_segments(
    highest_index: Option<u32>,
    start_index: u32,
    segment_length: u32,
) -> u32 {
    highest_index.map_or(0, |idx| {
        (idx.saturating_sub(start_index) + 1) * segment_length
    })
}

/// Keyframe placement for re-encoded HLS video, so every segment is as long
/// as the playlist declares. `-hls_time` can only cut on a keyframe, and an
/// encoder left to itself uses its own GOP (x264: 250 frames, ~10.4 s at
/// 24 fps). The playlist is synthetic and fixed-length, and a seek or restart
/// maps segment N to `N * segment_length`, so longer segments desync the
/// client's timeline from the content.
///
/// Mirrors Jellyfin's `GetHlsVideoKeyFrameArguments`: forced keyframes, plus a
/// GOP of one segment where the encoder ignores forced keyframes (QSV, NVENC,
/// AMF, RKMPP, SVT-AV1) or to keep scene-cut keyframes from shifting the next
/// forced one out of its segment.
fn hls_keyframe_args(
    codec: &str,
    segment_length: u32,
    frame_rate: Option<f32>,
) -> Vec<String> {
    let force_keyframes = || {
        vec![
            "-force_key_frames:0".to_string(),
            format!("expr:gte(t,n_forced*{segment_length})"),
        ]
    };
    let gop = || {
        let frames = frame_rate
            .filter(|fps| *fps > 0.0)
            .map(|fps| (segment_length as f32 * fps).ceil() as u32)
            .filter(|frames| *frames > 0)?;
        Some(vec![
            "-g:v:0".to_string(),
            frames.to_string(),
            "-keyint_min:v:0".to_string(),
            frames.to_string(),
        ])
    };
    let gop_only = ["_qsv", "_nvenc", "_amf", "_rkmpp"]
        .iter()
        .any(|sfx| codec.ends_with(sfx))
        || codec == "libsvtav1";
    if gop_only {
        return gop().unwrap_or_default();
    }
    let mut args = force_keyframes();
    match codec {
        "libx264" => args.extend(["-sc_threshold:v:0".to_string(), "0".to_string()]),
        c if c.ends_with("_vaapi") || c == "libx265" => {}
        _ => args.extend(gop().unwrap_or_default()),
    }
    args
}

/// Audio bitrate when the client asks for none, as Jellyfin sizes it
/// (`EncodingHelper.GetAudioBitrateParam`): 640 kbps for 5.1 and up, else
/// 128 kbps per channel.
fn default_audio_bitrate(channels: Option<u32>) -> u32 {
    match channels {
        Some(c) if c >= 6 => 640_000,
        Some(c) if c > 0 => c * 128_000,
        _ => 128_000,
    }
}

/// A stream of the input, picked by its place among the input's embedded
/// streams of its type: ffmpeg's `0:a:N` / `0:s:N`. Built only from the probe,
/// so a client's stream index (numbered from a filename guess before the
/// probe, or an external subtitle's) never reaches ffmpeg as an input index.
/// Jellyfin maps by place in the file the same way (`EncodingHelper.FindIndex`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputTrack {
    kind: char,
    position: usize,
}

impl InputTrack {
    /// `stream` of `source` (its probe), or `None` for an external stream or
    /// one that isn't audio or a subtitle.
    pub fn of(source: &MediaSourceInfo, stream: &MediaStream) -> Option<Self> {
        let kind = match stream.type_ {
            MediaStreamType::Audio => 'a',
            MediaStreamType::Subtitle => 's',
            _ => return None,
        };
        if stream.is_external {
            return None;
        }
        let same_type = std::mem::discriminant(&stream.type_);
        let position = source
            .media_streams
            .iter()
            .filter(|s| {
                std::mem::discriminant(&s.type_) == same_type
                    && !s.is_external
                    && s.index < stream.index
            })
            .count();
        Some(Self { kind, position })
    }

    /// The embedded subtitle numbered `index` in `source`, if there is one.
    pub fn subtitle(source: &MediaSourceInfo, index: Option<i64>) -> Option<Self> {
        let index = index.filter(|&i| i >= 0)?;
        source
            .media_streams
            .iter()
            .find(|s| s.index == index && matches!(s.type_, MediaStreamType::Subtitle))
            .and_then(|s| Self::of(source, s))
    }

    #[cfg(test)]
    pub(crate) fn nth_audio(position: usize) -> Self {
        Self {
            kind: 'a',
            position,
        }
    }

    #[cfg(test)]
    pub(crate) fn nth_subtitle(position: usize) -> Self {
        Self {
            kind: 's',
            position,
        }
    }
}

impl std::fmt::Display for InputTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "0:{}:{}", self.kind, self.position)
    }
}

/// Parameters for starting a new HLS transcode job.
pub struct TranscodeParams {
    pub input_url: String,
    /// The probe found the input to be HLS, whatever its URL says.
    pub input_is_hls: bool,
    pub output_dir: PathBuf,
    pub video_codec: CodecTarget,
    pub audio_codec: CodecTarget,
    pub segment_length: u32, // seconds (default 6)
    pub start_time_ticks: Option<i64>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub video_bitrate: Option<u32>,
    pub audio_bitrate: Option<u32>,
    pub audio_channels: Option<u32>,
    /// The audio track to map, from the probe; `None` keeps ffmpeg's default.
    pub audio_track: Option<InputTrack>,
    /// The subtitle to burn in, from the probe.
    pub subtitle_track: Option<InputTrack>,
    pub burn_subtitle: bool,
    /// Native dimensions of the subtitle bitmap (PGS canvas size), used to
    /// scale the subtitle to match the output video resolution.
    pub subtitle_width: Option<u32>,
    pub subtitle_height: Option<u32>,
    pub encoding_preset: Option<EncodingPreset>,
    /// Codec of the source video stream (e.g. "hevc", "h264"), used to apply
    /// codec-specific output flags such as `-tag:v hvc1` for HEVC in HLS.
    pub source_video_codec: Option<String>,
    /// Codec of the source audio stream (e.g. "aac", "ac3"), used to apply
    /// codec-specific bitstream filters such as `aac_adtstoasc` when copying.
    pub source_audio_codec: Option<String>,
    /// HEVC sample-entry tag (`hvc1`/`hev1`) resolved from the client's
    /// DeviceProfile; see `DeviceProfileExt::hevc_copy_tag`.
    pub hevc_copy_tag: Option<String>,
    /// The segment container chosen from the client's profile, or `None`
    /// for the HEVC rule of `SegmentContainer::for_codecs`; see
    /// `TranscodeSession::segment_container`.
    pub segment_container: Option<SegmentContainer>,
    /// Frame rate of the source video, used to size the GOP of encoders that
    /// ignore forced keyframes; see `hls_keyframe_args`.
    pub source_frame_rate: Option<f32>,
    pub accelerator: Box<dyn Accelerator>,
    /// HDR type of the source video, used to decide whether tone-mapping or
    /// SDR colour-space override is needed.
    pub source_video_range_type: Option<VideoRangeType>,
    /// Software HDR→SDR tonemapping via tonemapx filter (CPU).
    pub enable_tonemapping: bool,
    /// Hardware HDR→SDR tonemapping via tonemap_vaapi (Intel VAAPI/QSV only).
    pub enable_vpp_tonemapping: bool,
    /// Algorithm for tonemapx: hable, reinhard, mobius, bt2390, bt2446a, none.
    pub tonemapping_algorithm: String,
    /// Desaturation coefficient for tonemapx.
    pub tonemapping_desat: f32,
    /// Peak luminance for tonemapx (nits). 0 = auto.
    pub tonemapping_peak: f32,
    /// When false, HEVC encoding requests fall back to H.264.
    pub allow_hevc_encoding: bool,
    /// When false, AV1 encoding requests fall back to H.264.
    pub allow_av1_encoding: bool,
    /// CRF quality for software H.264 (libx264).
    pub h264_crf: u32,
    /// True for live TV / RTSP streams — disables seeking and enables auto-restart on exit.
    pub is_live: bool,
    /// Apply `loudnorm=I=-14:TP=-1:LRA=11` when transcoding audio. Has no effect
    /// when audio_codec is "copy". See EncodingOptions::normalize_audio_loudness.
    pub normalize_audio_loudness: bool,
}

impl Default for TranscodeParams {
    fn default() -> Self {
        Self {
            input_url: String::new(),
            input_is_hls: false,
            output_dir: PathBuf::new(),
            video_codec: CodecTarget::Copy,
            audio_codec: CodecTarget::Transcode("aac".into()),
            segment_length: 6,
            start_time_ticks: None,
            max_width: None,
            max_height: None,
            video_bitrate: None,
            audio_bitrate: None,
            audio_channels: None,
            audio_track: None,
            subtitle_track: None,
            burn_subtitle: false,
            subtitle_width: None,
            subtitle_height: None,
            encoding_preset: None,
            source_video_codec: None,
            source_audio_codec: None,
            hevc_copy_tag: None,
            segment_container: None,
            source_frame_rate: None,
            accelerator: Box::new(NoAccel),
            source_video_range_type: None,
            enable_tonemapping: false,
            enable_vpp_tonemapping: false,
            tonemapping_algorithm: "hable".to_string(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 0.0,
            allow_hevc_encoding: false,
            allow_av1_encoding: false,
            h264_crf: 23,
            is_live: false,
            normalize_audio_loudness: false,
        }
    }
}

/// Sample-entry tag for a stream-copied HEVC track. The real decision belongs
/// to `DeviceProfileExt::hevc_copy_tag`, which weighs the client's declared
/// constraints against the source's own fourcc at PlaybackInfo time and hands
/// the answer down on the transcode URL. This only narrows that answer back to
/// the two legal values, falling back to `hvc1` for requests that carry no tag
/// at all — a direct hit on the stream endpoint, or a session predating the
/// parameter.
fn hevc_copy_tag(tag: Option<&str>) -> &str {
    match tag {
        Some(t) if t.eq_ignore_ascii_case("hev1") => "hev1",
        _ => "hvc1",
    }
}

/// Return the expected output video dimensions based on transcode params.
fn output_dimensions(params: &TranscodeParams) -> (Option<u32>, Option<u32>) {
    (params.max_width, params.max_height)
}

/// Build a scale filter string for FFmpeg, if needed.
fn build_scale_filter(params: &TranscodeParams) -> Option<String> {
    match (params.max_width, params.max_height) {
        (Some(w), Some(h)) => Some(format!(
            "scale='min({},iw)':'min({},ih)':force_original_aspect_ratio=decrease",
            w, h
        )),
        (Some(w), None) => Some(format!("scale='min({},iw)':-2", w)),
        (None, Some(h)) => Some(format!("scale=-2:'min({},ih)'", h)),
        _ => None,
    }
}

/// Build a VAAPI hardware scale filter for QSV/VAAPI transcoding.
///
/// Both QSV and plain VAAPI decode via `-hwaccel vaapi`, so frames live in
/// VAAPI GPU memory either way — we must use `scale_vaapi` instead of the CPU
/// `scale` filter. Always returns `Some` — at minimum a format-conversion
/// pass keeps the pool sized/formatted consistently for whatever the
/// accelerator's `hw_filter_suffix` does next (a further hop into QSV memory,
/// or nothing at all for a native VAAPI encoder).
/// `extra_hw_frames=24` follows Jellyfin's recommendation for VAAPI VPP pools.
///
/// GPU tone mappers need the 10-bit P010 surface: fed NV12, `tonemap_vaapi`
/// reads the truncated 8-bit PQ samples as full-range HDR and outputs a solid
/// cyan frame. Scale to P010 on those paths and let the tone map emit NV12,
/// as Jellyfin does.
fn build_vaapi_scale_filter(
    treatment: HdrTreatment,
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> String {
    let fmt = match treatment {
        HdrTreatment::VppTonemap | HdrTreatment::OclTonemap => "p010",
        _ => "nv12",
    };
    match (max_width, max_height) {
        (Some(w), Some(h)) => format!(
            "scale_vaapi=w='min({w},iw)':h='min({h},ih)':format={fmt}:extra_hw_frames=24:force_original_aspect_ratio=decrease"
        ),
        (Some(w), None) => {
            format!("scale_vaapi=w='min({w},iw)':h=-2:format={fmt}:extra_hw_frames=24")
        }
        (None, Some(h)) => {
            format!("scale_vaapi=w=-2:h='min({h},ih)':format={fmt}:extra_hw_frames=24")
        }
        _ => format!("scale_vaapi=format={fmt}:extra_hw_frames=24"),
    }
}

/// Main-video chain for QSV when frames stay on the GPU from decode to encode:
/// `scale_vaapi` on the VAAPI-decoded surface, then the accelerator's suffix
/// (VPP tone map, BT.709 relabel, or plain `hwmap` into QSV memory). Used for
/// both the `-vf` path and the `overlay_qsv` main branch — QSV-only, since
/// `overlay_qsv` has no VAAPI equivalent (see `supports_gpu_resident_overlay`).
fn build_vaapi_main_video(
    accel: &dyn Accelerator,
    treatment: HdrTreatment,
    tonemap: &TonemapOptions,
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> String {
    let scale = build_vaapi_scale_filter(treatment, max_width, max_height);
    match accel.hw_filter_suffix(treatment, tonemap) {
        Some(suffix) => format!("{scale},{suffix}"),
        None => scale,
    }
}

/// True when the pipeline keeps frames in GPU memory end to end on QSV or
/// plain VAAPI — both decode via `-hwaccel vaapi`. Only an explicit software
/// tone map, or a source decoded in software because the GPU can't decode it
/// (`Accelerator::decodes_in_software`), puts frames on the CPU; every other
/// HDR treatment stays resident for scale/tone-map purposes. This is *not* the right check for
/// subtitle burn-in GPU residency — `overlay_qsv` has no VAAPI equivalent, so
/// that decision uses `Accelerator::supports_gpu_resident_overlay` instead,
/// which stays QSV-only.
fn hw_gpu_resident(accel: &dyn Accelerator, treatment: HdrTreatment) -> bool {
    matches!(
        accel.as_type(),
        HardwareAccelerationType::Qsv | HardwareAccelerationType::Vaapi
    ) && treatment != HdrTreatment::SwTonemap
        && !accel.decodes_in_software()
}

/// Build the main video processing chain for a CPU-based subtitle overlay.
///
/// Applies optional scaling and, for HDR sources, the appropriate colour treatment:
/// - `do_sw_tonemap` → tonemapx (outputs yuv420p SDR)
/// - HDR without tonemap → setparams clears BT.2020/PQ metadata + format=yuv420p
/// - SDR → plain scale (or empty string if no scale needed)
fn build_cpu_main_video_filters(
    scale: Option<String>,
    hdr: bool,
    do_sw_tonemap: bool,
    algo: &str,
    desat: f32,
    peak: f32,
) -> String {
    let scale_part = scale.unwrap_or_default();
    if !hdr {
        return scale_part;
    }
    let hdr_part = if do_sw_tonemap {
        format!(
            "tonemapx=tonemap={algo}:desat={desat:.1}:peak={peak:.1}:t=bt709:m=bt709:p=bt709:format=yuv420p"
        )
    } else {
        "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,format=yuv420p"
            .to_string()
    };
    if scale_part.is_empty() {
        hdr_part
    } else {
        format!("{scale_part},{hdr_part}")
    }
}

/// Compose a filter_complex string for a CPU-based (non-QSV) subtitle overlay.
///
/// Places `sub_preproc` on the subtitle stream, composites it over `main_video`
/// via `overlay`, then optionally passes through `hw_suffix` (e.g.
/// `format=nv12,hwupload` for VAAPI) before the final `[v]` output.
fn build_cpu_overlay_complex(
    sub: InputTrack,
    sub_preproc: &str,
    main_video: &str,
    hw_suffix: Option<&str>,
) -> String {
    let overlay = "overlay=eof_action=pass:repeatlast=0";
    if main_video.is_empty() {
        match hw_suffix {
            Some(suf) => format!(
                "[{sub}]{sub_preproc}[sub];[0:v:0][sub]{overlay}[vraw];[vraw]{suf}[v]"
            ),
            None => {
                format!("[{sub}]{sub_preproc}[sub];[0:v:0][sub]{overlay}[v]")
            }
        }
    } else {
        match hw_suffix {
            Some(suf) => format!(
                "[{sub}]{sub_preproc}[sub];[0:v:0]{main_video}[main];[main][sub]{overlay}[vraw];[vraw]{suf}[v]"
            ),
            None => format!(
                "[{sub}]{sub_preproc}[sub];[0:v:0]{main_video}[main];[main][sub]{overlay}[v]"
            ),
        }
    }
}

fn is_hdr(range_type: Option<&VideoRangeType>) -> bool {
    matches!(
        range_type,
        Some(VideoRangeType::Hdr10)
            | Some(VideoRangeType::Hdr10Plus)
            | Some(VideoRangeType::Hlg)
            | Some(VideoRangeType::Dovi)
            | Some(VideoRangeType::DoviWithHdr10)
            | Some(VideoRangeType::DoviWithHlg)
            | Some(VideoRangeType::DoviWithEl)
            | Some(VideoRangeType::DoviWithHdr10Plus)
            | Some(VideoRangeType::DoviWithElHdr10Plus)
    )
}

fn is_hls_input_url(input_url: &str) -> bool {
    let Ok(url) = url::Url::parse(input_url) else {
        return false;
    };
    let path = url
        .path()
        .to_ascii_lowercase();
    let is_hls_endpoint = path.ends_with("/hls");
    path.ends_with(".m3u8")
        // Stream relays expose their HLS manifest through a generic endpoint
        // such as `/api/manifest?url=https://origin/live.m3u8`, or through
        // `/hls?url=...` where the target may have no extension at all.
        || url.query_pairs().any(|(name, value)| {
            name.eq_ignore_ascii_case("url")
                && url::Url::parse(&value).ok().is_some_and(|target| {
                    let target_path = target.path().to_ascii_lowercase();
                    target_path.ends_with(".m3u8")
                        || (is_hls_endpoint && !target_path.ends_with(".mpd"))
                })
        })
}

/// FFmpeg HTTP input options, checked against the resolved input string (what
/// FFmpeg actually opens), not the originating `StreamDescriptor`.
///
/// HTTP persistence is disabled for HLS because some stream proxies redirect a
/// manifest to a different host. FFmpeg otherwise tries to reuse the proxy
/// connection for the redirected host and aborts the input.
/// `-http_persistent` is an option of FFmpeg's HLS demuxer only; passing it for
/// any other input makes FFmpeg abort with "Option http_persistent not found".
/// Plain HTTP inputs are already non-persistent by default.
///
/// The reconnect options are intentionally omitted for HLS: FFmpeg's HLS
/// demuxer opens the playlists and segments itself, while `-reconnect_streamed`
/// can leave proxied master playlists waiting indefinitely before the first
/// rendition is opened.
pub(crate) fn ffmpeg_http_input_args(input_url: &str) -> &'static [&'static str] {
    ffmpeg_http_input_args_for(input_url, false)
}

/// `ffmpeg_http_input_args`, for an input the probe already found to be HLS
/// (`input_is_hls`) though its URL doesn't say so, such as a relay URL that
/// redirects to the playlist.
fn ffmpeg_http_input_args_for(
    input_url: &str,
    input_is_hls: bool,
) -> &'static [&'static str] {
    match url::Url::parse(input_url) {
        Ok(url)
            if matches!(url.scheme(), "http" | "https")
                && (input_is_hls || is_hls_input_url(input_url)) =>
        {
            &["-http_persistent", "0"]
        }
        Ok(url) if matches!(url.scheme(), "http" | "https") => &[
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_delay_max",
            "5",
        ],
        _ => &[],
    }
}

pub(crate) fn add_hls_extension_compat_args(
    args: &mut Vec<String>,
    input_url: &str,
    input_is_hls: bool,
) {
    if input_is_hls || is_hls_input_url(input_url) {
        args.extend([
            "-allowed_extensions".into(),
            "ALL".into(),
            "-allowed_segment_extensions".into(),
            "ALL".into(),
            "-extension_picky".into(),
            "0".into(),
        ]);
    }
}

/// The HLS transcoder's input: the Matroska lean view of our own stream link
/// (see [`crate::mkv_lean`]), except for a live stream.
fn transcoder_input(params: &TranscodeParams) -> String {
    if params.is_live {
        params
            .input_url
            .clone()
    } else {
        crate::stream::lean_input(&params.input_url).into_owned()
    }
}

/// Build the ffmpeg CLI args for an HLS transcode.
pub(crate) fn build_hls_args(params: &TranscodeParams) -> Vec<String> {
    let accel = params
        .accelerator
        .as_ref();
    let is_hw = accel.is_hw();
    let hdr = is_hdr(
        params
            .source_video_range_type
            .as_ref(),
    );

    // The API layer must explicitly select a video encoder after checking
    // server and user permissions. Never turn a constrained copy request back
    // into a transcode here merely because SubtitleMethod=Encode was supplied.
    let burn_subtitle_filter = params.burn_subtitle
        && params
            .subtitle_track
            .is_some()
        && !params
            .video_codec
            .is_copy();

    // Tone-map decision (only applies to HDR + transcode, never to copy). On
    // QSV the subtitle overlay runs on the GPU after tone mapping, so
    // burn-in doesn't affect the choice there; other VPP-tonemap-capable
    // accelerators (VAAPI) have no GPU-resident overlay and still need to
    // fall back to software tone mapping when burning a subtitle in.
    let treatment = HdrTreatment::for_source(
        hdr,
        accel,
        params.enable_tonemapping,
        params.enable_vpp_tonemapping,
        burn_subtitle_filter,
    );
    let do_sw_tonemap = treatment == HdrTreatment::SwTonemap;

    let video_encoder = VideoEncoder::for_target(&params.video_codec, accel);
    // fMP4 (fragmented MP4) is required for HEVC on iOS Safari per Apple's HLS
    // authoring specification.  MPEG-TS cannot carry HEVC correctly in HLS.
    // Other output goes in fMP4 when the client's profile prefers it. Shared
    // with TranscodeSession so segment paths and playlists agree.
    let segment_container = params
        .segment_container
        .unwrap_or_else(|| {
            SegmentContainer::for_codecs(
                video_encoder.is_copy(),
                params
                    .source_video_codec
                    .as_deref(),
                false,
            )
        });
    let use_fmp4 = segment_container == SegmentContainer::Fmp4;
    // The HEVC sample-entry tag and Dolby Vision handling below only apply to
    // an HEVC copy into fMP4.
    let is_hevc_copy = use_fmp4
        && video_encoder.is_copy()
        && params
            .source_video_codec
            .as_deref()
            .and_then(|s| {
                s.parse::<VideoCodec>()
                    .ok()
            })
            .is_some_and(|c| c.is_hevc());

    let ffmpeg_audio_codec = match params.audio_codec {
        CodecTarget::Copy => {
            // IMPORTANT: do not remove this override.
            //
            // Some codecs can't be carried in the segment container (TrueHD,
            // FLAC, and PCM have no MPEG-TS stream type). FFmpeg either errors
            // out or silently drops the audio track when you try to mux them.
            // Clients (iOS Safari, ExoPlayer) then see a broken/silent stream.
            //
            // The client asked for "copy" because it trusts the server to only
            // honour that when the codec can actually be carried in the
            // container. We must downgrade to AAC here; do not "fix" this by
            // removing the override thinking the client knows best. The HLS
            // handler applies the same rule first so it can enforce the audio
            // transcoding permission.
            if segment_container.can_copy_audio(
                params
                    .source_audio_codec
                    .as_deref(),
            ) {
                "copy"
            } else {
                "aac"
            }
        }
        _ => "aac",
    };

    // A live channel is joined mid-stream: copying its HEVC into fMP4 needs
    // the picture size, which only comes with the next keyframe's parameter
    // sets. With a short probe ffmpeg gives up before that keyframe and the
    // mp4 muxer fails with "dimensions not set". Probing stops as soon as
    // every stream is known, so this only waits when it has to.
    let (analyzeduration, probesize) = if params.is_live {
        ("10000000", "20000000")
    } else {
        ("1000000", "1000000")
    };
    // Info level, each line tagged with its level: the hls muxer's "Opening
    // 'segment_N.ts' for writing" is how `run_ffmpeg` learns a segment is
    // complete, and only error lines are kept for reporting (see
    // `ffmpeg_line`). No banner or progress stats, which are info too.
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostats".into(),
        "-v".into(),
        "level+info".into(),
        "-analyzeduration".into(),
        analyzeduration.into(),
        "-probesize".into(),
        probesize.into(),
    ];

    args.extend(
        accel.decode_input_args(
            params
                .source_video_codec
                .as_deref(),
            treatment,
            burn_subtitle_filter,
        ),
    );

    // Input seek (fast, before -i) — not applicable to live streams. None
    // at zero: a seek makes the Matroska demuxer load its index from the end
    // of the file, a read a remote source pays for before the first frame.
    if !params.is_live {
        if let Some(ticks) = params
            .start_time_ticks
            .filter(|ticks| *ticks > 0)
        {
            let secs = ticks as f64 / 10_000_000.0;
            args.extend(["-ss".into(), format!("{:.6}", secs)]);
        }
    }

    // RTSP reliability: force TCP transport and set a 5 s connection timeout
    if params.is_live
        && params
            .input_url
            .starts_with("rtsp://")
    {
        args.extend([
            "-rtsp_transport".into(),
            "tcp".into(),
            "-timeout".into(),
            "5000000".into(),
        ]);
    }

    add_hls_extension_compat_args(&mut args, &params.input_url, params.input_is_hls);

    args.extend(
        ffmpeg_http_input_args_for(&params.input_url, params.input_is_hls)
            .iter()
            .map(|s| (*s).into()),
    );

    args.extend([
        "-copyts".into(),
        "-i".into(),
        transcoder_input(params),
        "-avoid_negative_ts".into(),
        "disabled".into(),
        "-max_muxing_queue_size".into(),
        "2048".into(),
    ]);

    let tonemap = TonemapOptions {
        algorithm: &params.tonemapping_algorithm,
        desat: params.tonemapping_desat,
        peak: params.tonemapping_peak,
    };
    let hw_suffix = accel.hw_filter_suffix(treatment, &tonemap);

    // Stream mapping
    if burn_subtitle_filter {
        if let Some(sub) = params.subtitle_track {
            // Image subtitle (PGS/DVD): bitmap overlay via filter_complex.
            // Scale subtitle bitmap to output dimensions (matching Jellyfin's approach).
            // When output size is known, scale to that; otherwise pass through as-is.
            let (out_w, out_h) = output_dimensions(params);
            let sub_scale = match (out_w, out_h) {
                (Some(w), Some(h)) => format!("scale={w}:{h}:fast_bilinear"),
                (Some(w), None) => format!("scale={w}:-1:fast_bilinear"),
                (None, Some(h)) => format!("scale=-1:{h}:fast_bilinear"),
                _ => String::new(),
            };

            // PGS bitmaps are BGRA; bare `scale` converts to a pixel format
            // compatible with overlay before any resize step (mirrors Jellyfin).
            let sub_preproc = if sub_scale.is_empty() {
                "scale".to_string()
            } else {
                format!("scale,{sub_scale}")
            };

            let filter = if is_hw
                && accel.supports_gpu_resident_overlay()
                && treatment != HdrTreatment::SwTonemap
            {
                // QSV path: keep VAAPI hw decode throughout. Sub is prepared on CPU
                // (format=bgra) then uploaded to the QSV device. overlay_qsv composites
                // both surfaces on-GPU — no CPU round-trip for video frames. Any tone
                // map or BT.709 relabel happens on the main branch before the overlay,
                // so tonemap_vaapi never sees CPU overlay output.
                // Mirrors Jellyfin's GetIntelQsvVaapiVidFiltersPrefered graphical-sub path.
                // QSV-only: `overlay_qsv` has no VAAPI equivalent (see
                // `supports_gpu_resident_overlay`), so plain VAAPI never
                // reaches this branch — `HdrTreatment::for_source` already
                // forces `SwTonemap` for it whenever a subtitle is burned in.
                let sub_upload =
                    "format=bgra,hwupload=derive_device=qsv:extra_hw_frames=64";
                let overlay_size = match (out_w, out_h) {
                    (Some(w), Some(h)) => format!(":w={w}:h={h}"),
                    _ => String::new(),
                };
                let overlay_qsv =
                    format!("overlay_qsv=eof_action=pass:repeatlast=0{overlay_size}");
                let main_video = build_vaapi_main_video(
                    accel,
                    treatment,
                    &tonemap,
                    params.max_width,
                    params.max_height,
                );
                format!(
                    "[{sub}]{sub_preproc},{sub_upload}[sub];\
                     [0:v:0]{main_video}[vmain];\
                     [vmain][sub]{overlay_qsv}[v]"
                )
            } else {
                let main_video = build_cpu_main_video_filters(
                    build_scale_filter(params),
                    hdr,
                    do_sw_tonemap,
                    &params.tonemapping_algorithm,
                    params.tonemapping_desat,
                    params.tonemapping_peak,
                );
                build_cpu_overlay_complex(
                    sub,
                    &sub_preproc,
                    &main_video,
                    hw_suffix.as_deref(),
                )
            };
            args.extend(["-filter_complex".into(), filter]);
            args.extend(["-map".into(), "[v]".into()]);
            if let Some(audio) = params.audio_track {
                args.extend(["-map".into(), audio.to_string()]);
            } else {
                args.extend(["-map".into(), "0:a?".into()]);
            }
        }
    } else {
        // QSV/VAAPI scale on the GPU whenever frames are VAAPI-resident; only
        // the SW tonemap path decodes to CPU memory and needs the CPU scale filter.
        let scale_filter = if !video_encoder.is_copy() {
            if hw_gpu_resident(accel, treatment) {
                Some(build_vaapi_scale_filter(
                    treatment,
                    params.max_width,
                    params.max_height,
                ))
            } else {
                build_scale_filter(params)
            }
        } else {
            None
        };
        let vf = match (&scale_filter, &hw_suffix) {
            (Some(s), Some(suf)) => Some(format!("{s},{suf}")),
            (Some(s), None) => Some(s.clone()),
            (None, Some(suf)) if !video_encoder.is_copy() => Some(suf.clone()),
            _ => None,
        };
        let vf = if hdr && !video_encoder.is_copy() {
            if do_sw_tonemap {
                // Software tonemapx: CPU filter, output SDR. Rebuild filter chain
                // from scale + tonemapx (bypassing hw_suffix which carries hwupload
                // or format conversions that conflict with tonemapx).
                let algo = &params.tonemapping_algorithm;
                let desat = params.tonemapping_desat;
                let peak = params.tonemapping_peak;
                let out_fmt = if !accel.is_hw()
                    || accel.as_type() == HardwareAccelerationType::V4l2m2m
                {
                    "yuv420p"
                } else {
                    "nv12"
                };
                let tonemapx = format!(
                    "tonemapx=tonemap={algo}:desat={desat:.1}:peak={peak:.1}:t=bt709:m=bt709:p=bt709:format={out_fmt}"
                );
                let upload = if accel.as_type() == HardwareAccelerationType::Vaapi {
                    ",hwupload"
                } else {
                    ""
                };
                Some(match scale_filter.as_deref() {
                    Some(s) => format!("{s},{tonemapx}{upload}"),
                    None => format!("{tonemapx}{upload}"),
                })
            } else if hw_gpu_resident(accel, treatment) {
                // GPU-resident tone map/relabel (VPP, OpenCL, or BT.709
                // clamp) is already fully embedded in hw_suffix above.
                vf
            } else {
                // No tone mapping: rewrite colour metadata so clients treat output as SDR.
                let setparams =
                    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709";
                Some(match vf {
                    Some(f) => format!("{setparams},{f}"),
                    None => setparams.to_string(),
                })
            }
        } else {
            vf
        };
        if let Some(ref filter) = vf {
            args.extend(["-vf".into(), filter.clone()]);
        }
        if let Some(audio) = params.audio_track {
            // `?`: an audio-only input (music) has no video to map.
            args.extend([
                "-map".into(),
                "0:v:0?".into(),
                "-map".into(),
                audio.to_string(),
            ]);
        } else {
            // ffmpeg picks the streams itself; keep it from picking a
            // subtitle the output can't carry, as Jellyfin does without
            // media info.
            args.push("-sn".into());
        }
    }

    // Video codec
    let quality = EncodeQuality {
        preset: params
            .encoding_preset
            .unwrap_or_default()
            .to_string(),
        h264_crf: params.h264_crf,
        video_bitrate: params.video_bitrate,
    };
    args.extend(video_encode_args(&video_encoder, &quality, true));
    if video_encoder.is_copy() {
        if is_hevc_copy {
            args.extend([
                "-tag:v".into(),
                hevc_copy_tag(
                    params
                        .hevc_copy_tag
                        .as_deref(),
                )
                .into(),
            ]);
            // Strip embedded Dolby Vision RPU NALs only when the source is actually DoVi;
            // dovi_rpu only supports hevc/av1 and will crash ffmpeg on any other codec.
            let is_dovi = params
                .source_video_range_type
                .as_ref()
                .is_some_and(VideoRangeType::is_dolby_vision);
            if is_dovi {
                args.extend(["-bsf:v".into(), "dovi_rpu=strip=1".into()]);
            }
        }
    }
    if !video_encoder.is_copy() {
        args.extend(hls_keyframe_args(
            video_encoder.ffmpeg_name(),
            params.segment_length,
            params.source_frame_rate,
        ));
    }

    // Audio codec
    args.extend(["-c:a".into(), ffmpeg_audio_codec.into()]);
    if ffmpeg_audio_codec == "copy" {
        // AAC streams from IPTV sources often use ADTS framing, which is not
        // valid inside MP4/fMP4 containers. Apply the reframing filter when copying.
        if params
            .source_audio_codec
            .as_deref()
            .and_then(|s| {
                s.parse::<AudioCodec>()
                    .ok()
            })
            .as_ref()
            .map(AudioCodec::needs_adts_reframe)
            .unwrap_or(false)
        {
            args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
        }
    } else {
        let audio_bitrate = params
            .audio_bitrate
            .unwrap_or_else(|| default_audio_bitrate(params.audio_channels));
        args.extend(["-b:a".into(), audio_bitrate.to_string()]);
        if let Some(ch) = params.audio_channels {
            args.extend(["-ac".into(), ch.to_string()]);
        }
        if params.normalize_audio_loudness {
            args.extend(["-af".into(), "loudnorm=I=-14:TP=-1:LRA=11".into()]);
        }
    }

    // HLS output
    let playlist = params
        .output_dir
        .join("main.m3u8");
    let seg_ext = if use_fmp4 { "m4s" } else { "ts" };
    let segment = params
        .output_dir
        .join(format!("segment_%05d.{}", seg_ext));

    let start_number =
        segment_start_index(params.start_time_ticks, params.segment_length);

    args.extend([
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        params
            .segment_length
            .to_string(),
        "-start_number".into(),
        start_number.to_string(),
        "-hls_segment_filename".into(),
        segment
            .to_string_lossy()
            .into_owned(),
    ]);

    if params.is_live {
        // A sliding window of LIVE_REWIND_SECS: the playlist only lists the
        // segments still kept, and ffmpeg deletes the ones that fall out of
        // it, so a client never asks for a segment that is gone.
        args.extend([
            "-hls_list_size".into(),
            (LIVE_REWIND_SECS
                / params
                    .segment_length
                    .max(1))
            .to_string(),
            "-hls_flags".into(),
            "delete_segments".into(),
        ]);
    } else {
        // Keep all segments for the playback session: EVENT playlists grow
        // for the duration of it and let clients start from its beginning.
        args.extend([
            "-hls_playlist_type".into(),
            "event".into(),
            "-hls_list_size".into(),
            "0".into(),
        ]);
    }

    if use_fmp4 {
        // Apple HLS spec: HEVC must be delivered in fMP4/CMAF segments, not MPEG-TS.
        // Other video goes in fMP4 when the client prefers it.
        // Use just the filename for init; ffmpeg places it alongside the segments.
        //
        // -start_at_zero: shifts all timestamps so the first DTS = 0.
        // movflags=+frag_discont: writes each fragment's actual decode time into
        // MOOF::TRAF::TFDT so A/V sync is correct across discontinuities.
        args.extend([
            "-hls_segment_type".into(),
            "fmp4".into(),
            "-hls_fmp4_init_filename".into(),
            "init.mp4".into(),
            "-start_at_zero".into(),
            "-hls_segment_options".into(),
            "movflags=+frag_discont".into(),
        ]);
    }

    args.push(
        playlist
            .to_string_lossy()
            .into_owned(),
    );

    args
}

/// Spawn an ffmpeg process, drain its stderr to DEBUG logs, and wait for it
/// to finish (or be killed via `kill_rx`).  Returns the exit result and the
/// accumulated stderr text for error reporting.
/// One line of ffmpeg's level-tagged stderr (`-v level+info`).
#[derive(Debug, PartialEq, Eq)]
enum FfmpegLine {
    /// The hls muxer opened segment N for writing, so N-1 is complete.
    SegmentOpened(u32),
    /// An error, fatal or panic line, with its level tag taken out: what
    /// `-v error` used to print.
    Error(String),
    /// Anything else at info or warning level.
    Other,
}

fn ffmpeg_line(line: &str) -> FfmpegLine {
    for tag in ["[error] ", "[fatal] ", "[panic] "] {
        if let Some(at) = line.find(tag) {
            return FfmpegLine::Error(format!(
                "{}{}",
                &line[..at],
                &line[at + tag.len()..]
            ));
        }
    }
    if line.contains("[info] Opening '")
        && let Some(name) = line
            .rsplit_once("Opening '")
            .and_then(|(_, rest)| rest.strip_suffix("' for writing"))
            .and_then(|path| {
                path.rsplit(['/', '\\'])
                    .next()
            })
        && (name.ends_with(".ts") || name.ends_with(".m4s"))
        && let Some(idx) = segment_index(name)
    {
        return FfmpegLine::SegmentOpened(idx);
    }
    FfmpegLine::Other
}

async fn run_ffmpeg(
    args: Vec<String>,
    env_overrides: Vec<(String, String)>,
    segment_tx: Arc<tokio::sync::watch::Sender<Option<u32>>>,
    kill_rx: tokio::sync::oneshot::Receiver<()>,
    monitor_stop_tx: tokio::sync::oneshot::Sender<()>,
    ffmpeg_pid_out: Arc<AtomicU32>,
    output_dir: std::path::PathBuf,
) -> (
    Option<std::result::Result<std::process::ExitStatus, std::io::Error>>,
    String,
) {
    let mut cmd = tokio::process::Command::new(crate::tools::ffmpeg());
    cmd.hide_console();
    cmd.args(&args)
        .stderr(Stdio::piped());
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    let child = cmd.spawn();

    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = monitor_stop_tx.send(());
            return (Some(Err(e)), String::new());
        }
    };

    let pid = child
        .id()
        .unwrap_or(0);
    ffmpeg_pid_out.store(pid, Ordering::Relaxed);
    if pid > 0 {
        let _ = tokio::fs::write(output_dir.join(".pid"), pid.to_string()).await;
    }
    let stderr = child
        .stderr
        .take();

    let (stderr_tx, stderr_rx) = tokio::sync::oneshot::channel::<String>();
    if let Some(stderr) = stderr {
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            let mut buf = String::new();
            while let Ok(Some(line)) = lines
                .next_line()
                .await
            {
                if line.is_empty() {
                    continue;
                }
                match ffmpeg_line(&line) {
                    FfmpegLine::SegmentOpened(idx) => {
                        segment_tx.send_replace(Some(idx));
                    }
                    FfmpegLine::Error(line) => {
                        let line = crate::playback::probe::redact_urls_in(&line);
                        debug!("ffmpeg: {}", line);
                        buf.push_str(&line);
                        buf.push('\n');
                    }
                    FfmpegLine::Other => {}
                }
            }
            let _ = stderr_tx.send(buf);
        });
    } else {
        let _ = stderr_tx.send(String::new());
    }

    let pid = ffmpeg_pid_out.load(Ordering::Relaxed);
    let result = tokio::select! {
        r = child.wait() => Some(r),
        _ = kill_rx => {
            // Resume if the buffer monitor paused ffmpeg so kill() can land.
            #[cfg(unix)]
            send_signal(pid, libc::SIGCONT);
            let _ = child.kill().await;
            let _ = child.wait().await;
            None
        }
    };

    let _ = monitor_stop_tx.send(());
    let stderr_out = stderr_rx
        .await
        .unwrap_or_default();
    (result, stderr_out)
}

/// Start an HLS transcode job by spawning ffmpeg.
/// If hardware-accelerated encoding fails, automatically retries once with
/// software encoding so a broken HW driver doesn't permanently block playback.
pub async fn start_transcode(
    session: Arc<RwLock<TranscodeSession>>,
    params: TranscodeParams,
) -> Result<()> {
    {
        let mut s = session
            .write()
            .await;
        // Stopped before it started: don't recreate the removed output dir.
        if s.stopped {
            return Ok(());
        }
        s.state = TranscodeState::Running;
        let _ = s
            .state_tx
            .send(TranscodeState::Running);
        // The last run's segments are gone: none of this run's is complete.
        s.segment_tx
            .send_replace(None);
    }

    tokio::fs::create_dir_all(&params.output_dir)
        .await
        .map_err(|e| anyhow!("Failed to create output dir: {}", e))?;

    let session_clone = session.clone();
    tokio::spawn(async move {
        let mut params = params;
        let mut sw_fallback = false;
        let mut live_restarts = 0u32;
        const MAX_LIVE_RESTARTS: u32 = 10;

        loop {
            let args = build_hls_args(&params);
            // Whether this run decodes on the GPU. Software tone mapping and a
            // CPU subtitle overlay already decode on the CPU, so a failure
            // there has no GPU decode to drop.
            let hw_decoded = args
                .iter()
                .any(|a| a == "-hwaccel");
            debug!(
                "ffmpeg args: {}",
                crate::playback::probe::redact_urls_in(&args.join(" "))
            );

            let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
            let (monitor_stop_tx, monitor_stop_rx) =
                tokio::sync::oneshot::channel::<()>();

            let ffmpeg_pid = Arc::new(AtomicU32::new(0));
            let output_dir = {
                let mut s = session_clone
                    .write()
                    .await;
                // Stopped between runs: don't respawn, and wake a stop that
                // signalled the run that had just exited.
                if s.stopped {
                    debug!(session_id = %s.id, "transcode stopped before ffmpeg spawn");
                    s.wait_done
                        .notify_one();
                    break;
                }
                s.start_time_secs = params
                    .start_time_ticks
                    .map(|t| (t / 10_000_000) as u32)
                    .unwrap_or(0);
                // A new ffmpeg run rewrites timestamps from its own
                // start; offsets probed from the previous run's
                // segments must not survive into this one.
                if let Ok(mut cache) = s
                    .subtitle_offset_cache
                    .lock()
                {
                    cache.clear();
                }
                s.kill_tx = Some(kill_tx);
                spawn_buffer_monitor(
                    s.output_dir
                        .clone(),
                    s.segment_length,
                    segment_start_index(params.start_time_ticks, s.segment_length),
                    s.playback_offset_secs
                        .clone(),
                    ffmpeg_pid.clone(),
                    monitor_stop_rx,
                    s.id.clone(),
                    params.is_live,
                );
                s.output_dir
                    .clone()
            };

            let env_overrides: Vec<(String, String)> = params
                .accelerator
                .env_overrides()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            let segment_tx = {
                let s = session_clone
                    .read()
                    .await;
                s.segment_tx
                    .send_replace(None);
                s.segment_tx
                    .clone()
            };
            let (result, stderr_out) = run_ffmpeg(
                args,
                env_overrides,
                segment_tx,
                kill_rx,
                monitor_stop_tx,
                ffmpeg_pid,
                output_dir,
            )
            .await;

            let using_hw = params
                .accelerator
                .is_hw();

            // If HW accel caused the failure, first retry with software decode
            // and hardware encode (a source the GPU can't decode, which
            // `hw_accel::for_source` didn't know about), then once with
            // software encoding.
            if !sw_fallback
                && using_hw
                && hw_decoded
                && matches!(&result, Some(Ok(s)) if !s.success())
                && params
                    .accelerator
                    .decode_in_software()
            {
                warn!(
                    accel = ?params.accelerator.as_type(),
                    stderr = stderr_out.trim(),
                    "HW-accelerated transcode failed — retrying with software decoding"
                );
                let _ = tokio::fs::remove_dir_all(&params.output_dir).await;
                let _ = tokio::fs::create_dir_all(&params.output_dir).await;
                continue;
            }
            if !sw_fallback
                && using_hw
                && matches!(&result, Some(Ok(s)) if !s.success())
            {
                warn!(
                    accel = ?params.accelerator.as_type(),
                    stderr = stderr_out.trim(),
                    "HW-accelerated transcode failed — retrying with software encoding"
                );
                // Clean partial output so the retry starts fresh.
                let _ = tokio::fs::remove_dir_all(&params.output_dir).await;
                let _ = tokio::fs::create_dir_all(&params.output_dir).await;
                params.accelerator = Box::new(NoAccel);
                // VPP tonemap can't run without HW; preserve the user's intent by
                // activating software tonemapping so HDR content isn't washed out.
                if params.enable_vpp_tonemapping {
                    params.enable_tonemapping = true;
                }
                sw_fallback = true;
                continue;
            }

            let mut s = session_clone
                .write()
                .await;
            s.kill_tx = None;

            // Live streams: auto-restart on unexpected exit; only stop when killed.
            if params.is_live {
                match result {
                    None => {
                        debug!(session_id = %s.id, "live stream killed by session stop");
                        s.wait_done
                            .notify_one();
                        break;
                    }
                    Some(r) => {
                        let (status_str, stderr_str) = match &r {
                            Ok(st) => (
                                format!("{st}"),
                                stderr_out
                                    .trim()
                                    .to_string(),
                            ),
                            Err(e) => ("error".to_string(), e.to_string()),
                        };
                        if live_restarts < MAX_LIVE_RESTARTS {
                            live_restarts += 1;
                            warn!(
                                session_id = %s.id,
                                status = %status_str,
                                restart = live_restarts,
                                stderr = %stderr_str,
                                "live stream ffmpeg exited unexpectedly, restarting"
                            );
                            drop(s);
                            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                            continue;
                        } else {
                            let err_msg = format!(
                                "live stream ffmpeg exited after {MAX_LIVE_RESTARTS} restarts \
                                 (status {status_str}): {stderr_str}"
                            );
                            error!(session_id = %s.id, error = %err_msg, "Live stream failed");
                            s.state = TranscodeState::Error(err_msg.clone());
                            let _ = s
                                .state_tx
                                .send(TranscodeState::Error(err_msg));
                            s.wait_done
                                .notify_one();
                            break;
                        }
                    }
                }
            }

            match result {
                Some(Ok(status)) if status.success() => {
                    s.state = TranscodeState::Complete;
                    let _ = s
                        .state_tx
                        .send(TranscodeState::Complete);
                    info!(session_id = %s.id, sw_fallback, "Transcode completed successfully");
                }
                Some(Ok(status)) => {
                    let err_msg = format!(
                        "ffmpeg exited with status {}: {}",
                        status,
                        stderr_out.trim()
                    );
                    error!(session_id = %s.id, error = %err_msg, "Transcode failed");
                    s.state = TranscodeState::Error(err_msg.clone());
                    let _ = s
                        .state_tx
                        .send(TranscodeState::Error(err_msg));
                }
                Some(Err(e)) => {
                    let err_msg = format!("Failed to wait for ffmpeg: {}", e);
                    error!(session_id = %s.id, error = %err_msg, "Transcode error");
                    s.state = TranscodeState::Error(err_msg.clone());
                    let _ = s
                        .state_tx
                        .send(TranscodeState::Error(err_msg));
                }
                None => {
                    debug!(session_id = %s.id, "ffmpeg killed by session stop");
                }
            }

            s.wait_done
                .notify_one();
            break;
        }
    });

    Ok(())
}

/// Parameters for a progressive (non-HLS) transcode that streams to stdout.
pub struct ProgressiveTranscodeParams {
    pub input_url: String,
    /// See `TranscodeParams::input_is_hls`.
    pub input_is_hls: bool,
    pub container: String, // "mp4", "ts", "mkv", "webm"
    pub video_codec: CodecTarget,
    pub audio_codec: CodecTarget,
    pub start_time_ticks: Option<i64>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub video_bitrate: Option<u32>,
    pub audio_bitrate: Option<u32>,
    pub audio_channels: Option<u32>,
    /// The audio track to map, from the probe; `None` keeps ffmpeg's default.
    pub audio_track: Option<InputTrack>,
    /// The subtitle to burn in, from the probe.
    pub subtitle_track: Option<InputTrack>,
    pub burn_subtitle: bool,
    pub subtitle_width: Option<u32>,
    pub subtitle_height: Option<u32>,
    pub encoding_preset: Option<EncodingPreset>,
    pub source_video_codec: Option<String>,
    pub source_audio_codec: Option<String>,
    /// Frame rate of the source video, used to size the GOP of encoders that
    /// ignore forced keyframes; see `hls_keyframe_args`.
    pub source_frame_rate: Option<f32>,
    /// See `TranscodeParams::hevc_copy_tag`.
    pub hevc_copy_tag: Option<String>,
    pub accelerator: Box<dyn Accelerator>,
    pub source_video_range_type: Option<VideoRangeType>,
    pub enable_tonemapping: bool,
    pub enable_vpp_tonemapping: bool,
    pub tonemapping_algorithm: String,
    pub tonemapping_desat: f32,
    pub tonemapping_peak: f32,
    pub allow_hevc_encoding: bool,
    pub allow_av1_encoding: bool,
    pub h264_crf: u32,
    /// Apply `loudnorm=I=-14:TP=-1:LRA=11` when transcoding audio. Has no effect
    /// when audio_codec is "copy". See EncodingOptions::normalize_audio_loudness.
    pub normalize_audio_loudness: bool,
}

/// Build the ffmpeg CLI args for a progressive transcode piped to stdout.
/// Container ffmpeg writes a progressive stream in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgressiveFormat {
    Mpegts,
    Webm,
    Matroska,
    Mp4,
}

impl ProgressiveFormat {
    /// The requested container, except that copied video into MP4 would need
    /// bitstream filters, so it is promoted to Matroska instead.
    pub(crate) fn for_request(container: &str, copy_video: bool) -> Self {
        let requested = match container {
            "ts" | "mpegts" => Self::Mpegts,
            "webm" => Self::Webm,
            "mkv" | "matroska" => Self::Matroska,
            _ => Self::Mp4,
        };
        if copy_video && requested == Self::Mp4 {
            Self::Matroska
        } else {
            requested
        }
    }

    fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Mpegts => "mpegts",
            Self::Webm => "webm",
            Self::Matroska => "matroska",
            Self::Mp4 => "mp4",
        }
    }

    /// Whether source audio can be stream-copied into this container. MPEG-TS
    /// and MP4 follow the HLS segment rules; WebM only carries Opus and
    /// Vorbis. Unknown codecs are assumed copyable.
    pub(crate) fn can_copy_audio(self, source_audio_codec: Option<&str>) -> bool {
        match self {
            Self::Matroska => true,
            Self::Mp4 => SegmentContainer::Fmp4.can_copy_audio(source_audio_codec),
            Self::Mpegts => SegmentContainer::Ts.can_copy_audio(source_audio_codec),
            Self::Webm => match source_audio_codec.and_then(|s| {
                s.parse::<AudioCodec>()
                    .ok()
            }) {
                Some(AudioCodec::Opus | AudioCodec::Vorbis | AudioCodec::Other(_))
                | None => true,
                Some(_) => false,
            },
        }
    }

    /// Codec to encode audio to when the source can't be copied.
    pub(crate) fn fallback_audio_codec(self) -> &'static str {
        match self {
            Self::Webm => "opus",
            _ => "aac",
        }
    }
}

/// Lock-free live progress tracker for a progressive FFmpeg transcode/remux.
#[derive(Debug)]
pub struct ProgressiveProgress {
    pub runtime_ticks: i64,
    pub start_time_ticks: i64,
    pub container: String,
    pub bitrate: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub audio_channels: Option<i32>,
    pub hardware_acceleration_type: Option<String>,
    out_time_us: AtomicI64,
    saw_out_time_us: AtomicBool,
    fps_bits: AtomicU64,
}

impl ProgressiveProgress {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runtime_ticks: i64,
        start_time_ticks: i64,
        container: impl Into<String>,
        bitrate: Option<i64>,
        width: Option<i32>,
        height: Option<i32>,
        audio_channels: Option<i32>,
        hardware_acceleration_type: Option<String>,
    ) -> Self {
        Self {
            runtime_ticks,
            start_time_ticks,
            container: container.into(),
            bitrate,
            width,
            height,
            audio_channels,
            hardware_acceleration_type,
            out_time_us: AtomicI64::new(-1),
            saw_out_time_us: AtomicBool::new(false),
            fps_bits: AtomicU64::new(0),
        }
    }

    /// Parse a single `key=value` line emitted by FFmpeg `-progress pipe:2`.
    pub fn update_from_progress_line(&self, line: &str) {
        let Some((key, value)) = line
            .trim()
            .split_once('=')
        else {
            return;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "out_time_us" => {
                if let Ok(us) = value.parse::<i64>()
                    && us >= 0
                {
                    self.saw_out_time_us
                        .store(true, Ordering::Relaxed);
                    self.out_time_us
                        .store(us, Ordering::Relaxed);
                }
            }
            "out_time_ms" => {
                // FFmpeg's progress writer emits microseconds in `out_time_ms`;
                // use it as a live fallback whenever `out_time_us` has not been seen.
                if !self
                    .saw_out_time_us
                    .load(Ordering::Relaxed)
                    && let Ok(us) = value.parse::<i64>()
                    && us >= 0
                {
                    self.out_time_us
                        .store(us, Ordering::Relaxed);
                }
            }
            "fps" => {
                if let Ok(fps) = value.parse::<f64>()
                    && fps.is_finite()
                    && fps > 0.0
                {
                    self.fps_bits
                        .store(fps.to_bits(), Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }

    /// Mark the transcode as cleanly completed (called only when FFmpeg exits with status 0).
    pub fn mark_completed(&self) {
        if self.runtime_ticks > 0 {
            let remaining_ticks = self
                .runtime_ticks
                .saturating_sub(self.start_time_ticks)
                .max(0);
            let end_us = remaining_ticks.saturating_add(9) / 10;
            self.out_time_us
                .store(end_us, Ordering::Relaxed);
        }
    }

    pub fn completion_percentage(&self) -> Option<f64> {
        if self.runtime_ticks <= 0 {
            return None;
        }
        let out_time_us = self
            .out_time_us
            .load(Ordering::Relaxed);
        if out_time_us < 0 {
            return None;
        }
        // 1 Jellyfin tick = 100 ns = 0.1 us, so 1 us = 10 ticks.
        let transcoded_ticks = self
            .start_time_ticks
            .saturating_add(out_time_us.saturating_mul(10));
        Some(
            (transcoded_ticks as f64 / self.runtime_ticks as f64 * 100.0)
                .clamp(0.0, 100.0),
        )
    }

    pub fn framerate(&self) -> Option<f32> {
        let bits = self
            .fps_bits
            .load(Ordering::Relaxed);
        if bits == 0 {
            None
        } else {
            Some(f64::from_bits(bits) as f32)
        }
    }
}

fn is_ffmpeg_progress_line(line: &str) -> bool {
    let Some((key, _)) = line
        .trim()
        .split_once('=')
    else {
        return false;
    };
    let key = key.trim();
    matches!(
        key,
        "frame"
            | "fps"
            | "bitrate"
            | "total_size"
            | "out_time_us"
            | "out_time_ms"
            | "out_time"
            | "dup_frames"
            | "drop_frames"
            | "speed"
            | "progress"
    ) || key.starts_with("stream_")
}

pub(crate) fn build_progressive_args(
    params: &ProgressiveTranscodeParams,
) -> Vec<String> {
    let accel = params
        .accelerator
        .as_ref();
    let is_hw = accel.is_hw();
    let hdr = is_hdr(
        params
            .source_video_range_type
            .as_ref(),
    );

    // The API layer must explicitly select a video encoder after checking
    // server and user permissions. Never turn a constrained copy request back
    // into a transcode here merely because SubtitleMethod=Encode was supplied.
    let burn_subtitle_filter = params.burn_subtitle
        && params
            .subtitle_track
            .is_some()
        && !params
            .video_codec
            .is_copy();

    let treatment = HdrTreatment::for_source(
        hdr,
        accel,
        params.enable_tonemapping,
        params.enable_vpp_tonemapping,
        burn_subtitle_filter,
    );
    let do_sw_tonemap = treatment == HdrTreatment::SwTonemap;

    let video_encoder = VideoEncoder::for_target(&params.video_codec, accel);
    let ffmpeg_audio_codec = match &params.audio_codec {
        CodecTarget::Copy => "copy",
        CodecTarget::Transcode(codec) => match codec.as_str() {
            "libopus" | "opus" => "libopus",
            "mp3" => "libmp3lame",
            other => other,
        },
    };

    let format =
        ProgressiveFormat::for_request(&params.container, video_encoder.is_copy())
            .ffmpeg_name();

    let mut args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-progress".into(),
        "pipe:2".into(),
        "-analyzeduration".into(),
        "5000000".into(),
        "-probesize".into(),
        "5000000".into(),
    ];
    add_hls_extension_compat_args(&mut args, &params.input_url, params.input_is_hls);
    args.extend(
        ffmpeg_http_input_args_for(&params.input_url, params.input_is_hls)
            .iter()
            .map(|s| (*s).into()),
    );

    args.extend(
        accel.decode_input_args(
            params
                .source_video_codec
                .as_deref(),
            treatment,
            burn_subtitle_filter,
        ),
    );

    // Input seek (fast, before -i); none at zero, as in `build_hls_args`.
    if let Some(ticks) = params
        .start_time_ticks
        .filter(|ticks| *ticks > 0)
    {
        let secs = ticks as f64 / 10_000_000.0;
        args.extend(["-ss".into(), format!("{:.6}", secs)]);
    }

    args.extend([
        "-i".into(),
        crate::stream::lean_input(&params.input_url).into_owned(),
    ]);

    let tonemap = TonemapOptions {
        algorithm: &params.tonemapping_algorithm,
        desat: params.tonemapping_desat,
        peak: params.tonemapping_peak,
    };
    let hw_suffix = accel.hw_filter_suffix(treatment, &tonemap);

    // Stream mapping
    let scale_filter = if !video_encoder.is_copy() {
        if hw_gpu_resident(accel, treatment) {
            Some(build_vaapi_scale_filter(
                treatment,
                params.max_width,
                params.max_height,
            ))
        } else {
            let tp = TranscodeParams {
                max_width: params.max_width,
                max_height: params.max_height,
                ..Default::default()
            };
            build_scale_filter(&tp)
        }
    } else {
        None
    };

    if burn_subtitle_filter {
        if let Some(sub) = params.subtitle_track {
            // Image subtitle (PGS/DVD): bitmap overlay via filter_complex.
            let (out_w, out_h) = (params.max_width, params.max_height);
            let sub_scale = match (out_w, out_h) {
                (Some(w), Some(h)) => format!("scale={w}:{h}:fast_bilinear"),
                (Some(w), None) => format!("scale={w}:-1:fast_bilinear"),
                (None, Some(h)) => format!("scale=-1:{h}:fast_bilinear"),
                _ => String::new(),
            };
            let sub_preproc = if sub_scale.is_empty() {
                "scale".to_string()
            } else {
                format!("scale,{sub_scale}")
            };

            let filter = if is_hw
                && accel.supports_gpu_resident_overlay()
                && treatment != HdrTreatment::SwTonemap
            {
                // QSV path: overlay_qsv keeps video in GPU memory throughout;
                // tone map / relabel runs on the main branch before the overlay.
                // QSV-only: see the equivalent comment in build_hls_args.
                let sub_upload =
                    "format=bgra,hwupload=derive_device=qsv:extra_hw_frames=64";
                let overlay_size = match (out_w, out_h) {
                    (Some(w), Some(h)) => format!(":w={w}:h={h}"),
                    _ => String::new(),
                };
                let overlay_qsv =
                    format!("overlay_qsv=eof_action=pass:repeatlast=0{overlay_size}");
                let main_video =
                    build_vaapi_main_video(accel, treatment, &tonemap, out_w, out_h);
                format!(
                    "[{sub}]{sub_preproc},{sub_upload}[sub];\
                     [0:v:0]{main_video}[vmain];\
                     [vmain][sub]{overlay_qsv}[v]"
                )
            } else {
                let main_video = build_cpu_main_video_filters(
                    scale_filter.clone(),
                    hdr,
                    do_sw_tonemap,
                    &params.tonemapping_algorithm,
                    params.tonemapping_desat,
                    params.tonemapping_peak,
                );
                build_cpu_overlay_complex(
                    sub,
                    &sub_preproc,
                    &main_video,
                    hw_suffix.as_deref(),
                )
            };
            args.extend(["-filter_complex".into(), filter]);
            args.extend(["-map".into(), "[v]".into()]);
            if let Some(audio) = params.audio_track {
                args.extend(["-map".into(), audio.to_string()]);
            } else {
                args.extend(["-map".into(), "0:a?".into()]);
            }
        }
    } else {
        let vf = match (&scale_filter, &hw_suffix) {
            (Some(s), Some(suf)) => Some(format!("{s},{suf}")),
            (Some(s), None) => Some(s.clone()),
            (None, Some(suf)) if !video_encoder.is_copy() => Some(suf.clone()),
            _ => None,
        };
        let vf = if hdr && !video_encoder.is_copy() {
            if do_sw_tonemap {
                let algo = &params.tonemapping_algorithm;
                let desat = params.tonemapping_desat;
                let peak = params.tonemapping_peak;
                let out_fmt = if !accel.is_hw()
                    || accel.as_type() == HardwareAccelerationType::V4l2m2m
                {
                    "yuv420p"
                } else {
                    "nv12"
                };
                let tonemapx = format!(
                    "tonemapx=tonemap={algo}:desat={desat:.1}:peak={peak:.1}:t=bt709:m=bt709:p=bt709:format={out_fmt}"
                );
                let upload = if accel.as_type() == HardwareAccelerationType::Vaapi {
                    ",hwupload"
                } else {
                    ""
                };
                Some(match scale_filter.as_deref() {
                    Some(s) => format!("{s},{tonemapx}{upload}"),
                    None => format!("{tonemapx}{upload}"),
                })
            } else if hw_gpu_resident(accel, treatment) {
                vf
            } else {
                let setparams =
                    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709";
                Some(match vf {
                    Some(f) => format!("{setparams},{f}"),
                    None => setparams.to_string(),
                })
            }
        } else {
            vf
        };
        if let Some(ref filter) = vf {
            args.extend(["-vf".into(), filter.clone()]);
        }
        // Text subtitles are delivered separately; mapping one into the mp4
        // output makes ffmpeg fail ("no encoder for codec none").
        if let Some(audio) = params.audio_track {
            // `?`: an audio-only input (music) has no video to map.
            args.extend([
                "-map".into(),
                "0:v:0?".into(),
                "-map".into(),
                audio.to_string(),
            ]);
        } else {
            // ffmpeg picks the streams itself; keep it from picking a
            // subtitle the output can't carry, as Jellyfin does without
            // media info.
            args.push("-sn".into());
        }
    }

    // Video
    let quality = EncodeQuality {
        preset: params
            .encoding_preset
            .unwrap_or_default()
            .to_string(),
        h264_crf: params.h264_crf,
        video_bitrate: params.video_bitrate,
    };
    args.extend(video_encode_args(&video_encoder, &quality, false));
    if video_encoder.is_copy() {
        // Apply the HEVC sample-entry tag the client asked for.
        if params
            .source_video_codec
            .as_deref()
            .and_then(|s| {
                s.parse::<VideoCodec>()
                    .ok()
            })
            .as_ref()
            .map(VideoCodec::is_hevc)
            .unwrap_or(false)
        {
            args.extend([
                "-tag:v".into(),
                hevc_copy_tag(
                    params
                        .hevc_copy_tag
                        .as_deref(),
                )
                .into(),
            ]);
        }
    }

    // Audio
    args.extend(["-c:a".into(), ffmpeg_audio_codec.into()]);
    if ffmpeg_audio_codec == "copy" {
        if params
            .source_audio_codec
            .as_deref()
            .and_then(|s| {
                s.parse::<AudioCodec>()
                    .ok()
            })
            .as_ref()
            .map(AudioCodec::needs_adts_reframe)
            .unwrap_or(false)
        {
            args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
        }
    } else {
        if let Some(bitrate) = params.audio_bitrate {
            args.extend(["-b:a".into(), bitrate.to_string()]);
        }
        if let Some(ch) = params.audio_channels {
            args.extend(["-ac".into(), ch.to_string()]);
        }
        if params.normalize_audio_loudness {
            args.extend(["-af".into(), "loudnorm=I=-14:TP=-1:LRA=11".into()]);
        }
    }

    // Format-specific flags
    args.extend(["-strict".into(), "unofficial".into()]);
    if format == "mp4" {
        // Force a keyframe every 2 s (and size GOP from the source frame rate
        // on encoders that ignore forced keyframes) and flush packets
        // immediately so fragmented MP4 clients (e.g. Media3/ExoPlayer)
        // receive their first keyframe-aligned `moof` well before muxer
        // startup watchdogs expire.
        if !video_encoder.is_copy() {
            args.extend(hls_keyframe_args(
                video_encoder.ffmpeg_name(),
                2,
                params.source_frame_rate,
            ));
        }
        args.extend([
            "-movflags".into(),
            "frag_keyframe+empty_moov+default_base_moof".into(),
            "-flush_packets".into(),
            "1".into(),
        ]);
    }

    args.extend(["-f".into(), format.into(), "pipe:1".into()]);

    args
}

/// Start a progressive transcode that returns a readable byte stream.
pub fn start_progressive_transcode(
    params: ProgressiveTranscodeParams,
    progress: Option<Arc<ProgressiveProgress>>,
) -> Result<
    impl futures::Stream<Item = std::result::Result<bytes::Bytes, std::io::Error>>,
> {
    let args = build_progressive_args(&params);
    debug!(
        "ffmpeg progressive args: {}",
        crate::playback::probe::redact_urls_in(&args.join(" "))
    );

    let env_overrides = params
        .accelerator
        .env_overrides();
    let mut cmd = tokio::process::Command::new(crate::tools::ffmpeg());
    cmd.hide_console();
    cmd.args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn ffmpeg: {}", e))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Failed to capture ffmpeg stdout"))?;

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Failed to capture ffmpeg stderr"))?;

    // Log stderr line-by-line at DEBUG and reap child when done.
    tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines
            .next_line()
            .await
        {
            if let Some(ref prog) = progress {
                prog.update_from_progress_line(&line);
            }
            if !line.is_empty() && !is_ffmpeg_progress_line(&line) {
                debug!("ffmpeg: {}", crate::playback::probe::redact_urls_in(&line));
            }
        }
        match child
            .wait()
            .await
        {
            Ok(status) if !status.success() => {
                if status.code() == Some(224) {
                    debug!(
                        "progressive ffmpeg exited after client disconnect: {}",
                        status
                    )
                } else {
                    error!("progressive ffmpeg exited: {}", status)
                }
            }
            Ok(status) => {
                if let Some(ref prog) = progress {
                    prog.mark_completed();
                }
                debug!("progressive ffmpeg exited: {}", status);
            }
            Err(e) => error!("progressive ffmpeg wait error: {}", e),
        }
    });

    info!(
        "Starting progressive transcode (container={}, vcodec={}, acodec={})",
        params.container, params.video_codec, params.audio_codec
    );

    Ok(tokio_util::io::ReaderStream::new(stdout))
}

/// Generate the variant (child) HLS playlist server-side as a VOD playlist.
///
/// Lists ALL segments from time 0 to the end of the media so HLS.js can seek
/// to any position immediately. Each segment URL includes `runtimeTicks` and
/// `actualSegmentLengthTicks` query params so the segment handler knows the
/// cumulative position when it needs to restart FFmpeg.
pub fn generate_variant_playlist(
    session: &TranscodeSession,
    query_string: &str,
) -> String {
    let runtime_ticks = session.runtime_ticks;
    let segment_length = session.segment_length;
    let play_session_id = &session.id;
    let use_fmp4 = session.use_fmp4();
    // fMP4 segments require HLS version 7; standard TS segments need version 6.
    let version = if use_fmp4 { 7u32 } else { 6u32 };
    let seg_ext = if use_fmp4 { "m4s" } else { "ts" };

    let extra_qs = if query_string.is_empty() {
        String::new()
    } else {
        format!("&{}", query_string)
    };

    if runtime_ticks <= 0 || segment_length == 0 {
        // Fallback: single long segment (shouldn't happen in practice)
        let mut buf = format!(
            "#EXTM3U\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n\
             #EXT-X-VERSION:{version}\n\
             #EXT-X-TARGETDURATION:{seg}\n\
             #EXT-X-MEDIA-SEQUENCE:0\n",
            version = version,
            seg = segment_length,
        );
        if use_fmp4 {
            buf.push_str(&format!(
                "#EXT-X-MAP:URI=\"init.mp4?PlaySessionId={}\"\n",
                play_session_id
            ));
        }
        buf.push_str(&format!(
            "#EXTINF:{seg}.000000, nodesc\n\
             segment_00000.{ext}?PlaySessionId={psid}{qs}\n\
             #EXT-X-ENDLIST\n",
            seg = segment_length,
            ext = seg_ext,
            psid = play_session_id,
            qs = extra_qs,
        ));
        return buf;
    }

    let seg_length_ticks = (segment_length as i64)
        .to_ticks(TickUnit::Seconds)
        .unwrap_or(0);
    let whole_segments = runtime_ticks / seg_length_ticks;
    let remaining_ticks = runtime_ticks % seg_length_ticks;
    let total_segments = whole_segments + if remaining_ticks > 0 { 1 } else { 0 };

    let target_duration = segment_length + 1; // +1 to cover keyframe-boundary drift (HLS spec: must be >= any segment duration)

    let mut buf = String::with_capacity(total_segments as usize * 120);
    buf.push_str("#EXTM3U\n");
    buf.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    buf.push_str(&format!("#EXT-X-VERSION:{}\n", version));
    buf.push_str(&format!("#EXT-X-TARGETDURATION:{}\n", target_duration));
    buf.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    // No EXT-X-START: this playlist always describes the whole title from
    // segment 0, and the client seeks by requesting the segment at its resume
    // position (that request starts ffmpeg there). A start offset in the
    // playlist makes a client that honours it request a segment that does not
    // exist yet, and one that ignores it request segment 0 first and then seek
    // — restarting the transcode twice.
    if use_fmp4 {
        buf.push_str(&format!(
            "#EXT-X-MAP:URI=\"init.mp4?PlaySessionId={}\"\n",
            play_session_id
        ));
    }

    let mut cumulative_ticks: i64 = 0;
    for i in 0..total_segments {
        let length_ticks = if i < whole_segments {
            seg_length_ticks
        } else {
            remaining_ticks
        };
        let length_secs = length_ticks as f64 / 10_000_000.0;

        buf.push_str(&format!("#EXTINF:{:.6}, nodesc\n", length_secs));
        buf.push_str(&format!(
            "segment_{:05}.{}?PlaySessionId={}&runtimeTicks={}&actualSegmentLengthTicks={}{}\n",
            i,
            seg_ext,
            play_session_id,
            cumulative_ticks,
            length_ticks,
            extra_qs,
        ));

        cumulative_ticks += length_ticks;
    }

    buf.push_str("#EXT-X-ENDLIST\n");
    buf
}

/// Generate the HEVC codec string for HLS CODECS attribute.
/// Matches Jellyfin's `HlsCodecStringHelpers.GetH265String()`.
fn hevc_hls_codec_string(
    tag: &str,
    profile: Option<&str>,
    level: Option<f64>,
) -> String {
    let profile_part = match profile {
        Some(p)
            if p.eq_ignore_ascii_case("main 10")
                || p.eq_ignore_ascii_case("main10") =>
        {
            "2.4"
        }
        _ => "1.4",
    };
    let level_val = level.unwrap_or(150.0) as i32;
    format!("{}.{}.L{}.B0", tag, profile_part, level_val)
}

/// Generate a master HLS playlist that references the variant playlist.
/// The picture size the variant really has, for the master playlist's
/// RESOLUTION: the source's when the video is copied or no size limit
/// applies, else the source scaled down to fit the session's
/// `max_width`/`max_height` as the scale filters do (shape kept, never
/// enlarged, even numbers). A player that checks RESOLUTION against what it
/// can decode (Tizen's AVPlay) refuses a 1080p transcode of a 4K source
/// advertised as 3840x2160 before it fetches a segment.
fn output_resolution(session: &TranscodeSession) -> Option<(i64, i64)> {
    let (w, h) = (session.source_video_width?, session.source_video_height?);
    if session
        .video_codec
        .is_copy()
        || w <= 0
        || h <= 0
    {
        return Some((w, h));
    }
    let scale = [
        session
            .max_width
            .map(|m| f64::from(m) / w as f64),
        session
            .max_height
            .map(|m| f64::from(m) / h as f64),
    ]
    .into_iter()
    .flatten()
    .fold(1.0_f64, f64::min);
    if scale >= 1.0 {
        return Some((w, h));
    }
    let even = |v: i64| ((((v as f64) * scale) / 2.0).round() as i64 * 2).max(2);
    Some((even(w), even(h)))
}

/// Segment duration of HLS subtitle rendition playlists, in
/// seconds. Jellyfin hardcodes 30s for its subtitle renditions,
/// independent of the video segment length: players sync cues by
/// `X-TIMESTAMP-MAP`, not by segment boundaries, and 30s windows
/// keep rendition segment requests rare (one fetch per half
/// minute of playback, served by slicing cached cues).
pub(crate) const SUBTITLE_SEGMENT_LENGTH_SECS: i64 = 30;

/// One `#EXT-X-MEDIA:TYPE=SUBTITLES` line per rendition the session
/// carries, in rendition order. Empty when the session has none
/// (live, burn-in, no selected text track, or renditions disabled).
fn subtitle_rendition_media_lines(
    session: &TranscodeSession,
    advertise: bool,
) -> String {
    if !advertise {
        return String::new();
    }
    let mut out = String::new();
    // NAMEs must be unique within the group (HLS spec); two tracks
    // can share a display title after sanitisation.
    let mut seen_names: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for (ordinal, rendition) in session
        .subtitle_renditions
        .iter()
        .enumerate()
    {
        let default =
            session.subtitle_rendition_default == Some(rendition.stream_index);
        let language = rendition
            .language
            .as_deref()
            .map(sanitize_hls_attr_value)
            .filter(|value| !value.is_empty())
            .map(|value| format!(",LANGUAGE=\"{value}\""))
            .unwrap_or_default();
        let name = sanitize_hls_attr_value(&rendition.title);
        let mut name = if name.is_empty() {
            format!("Subtitle {}", ordinal + 1)
        } else {
            name
        };
        if !seen_names.insert(name.clone()) {
            let mut suffix = 2;
            while !seen_names.insert(format!("{name} ({suffix})")) {
                suffix += 1;
            }
            name = format!("{name} ({suffix})");
        }
        out.push_str(&format!(
            "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{name}\",DEFAULT={},FORCED={},AUTOSELECT=YES,URI=\"{}/subtitles/{}/subtitles.m3u8?SegmentLength={SUBTITLE_SEGMENT_LENGTH_SECS}&PlaySessionId={}\"{language}\n",
            if default { "YES" } else { "NO" },
            if rendition.is_forced { "YES" } else { "NO" },
            session.media_source_id,
            rendition.stream_index,
            session.id,
        ));
    }
    out
}

/// An HLS quoted-string value with its quote-breaking characters
/// removed. Track titles and languages come from probes and add-on
/// metadata, neither of which is trusted near a playlist the player
/// parses strictly.
fn sanitize_hls_attr_value(value: &str) -> String {
    value
        .chars()
        .map(|c| if c == '"' || c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// The `[start, end)` tick window of subtitle rendition segment
/// `index` for a title of `runtime_ticks`, or `None` past the end.
pub(crate) fn subtitle_segment_window(
    runtime_ticks: i64,
    index: i64,
    segment_ticks: i64,
) -> Option<(i64, i64)> {
    if runtime_ticks <= 0 || index < 0 || segment_ticks <= 0 {
        return None;
    }
    let start = index.checked_mul(segment_ticks)?;
    if start >= runtime_ticks {
        return None;
    }
    Some((start, (start + segment_ticks).min(runtime_ticks)))
}

/// The media playlist for one subtitle rendition: static VOD
/// segments of `SUBTITLE_SEGMENT_LENGTH_SECS` over the session's
/// runtime, mirroring Jellyfin's `GetSubtitlePlaylist`. Segment
/// *n* is served by slicing the track's cues over its window (see
/// `api::hls`), and the playlist names each window by its
/// `StartPositionTicks`, Jellyfin's shape.
pub fn generate_subtitle_playlist(
    session: &TranscodeSession,
    stream_index: i32,
    segment_ticks: i64,
) -> Option<String> {
    if !session
        .subtitle_renditions
        .iter()
        .any(|rendition| rendition.stream_index == stream_index)
    {
        return None;
    }
    if session.runtime_ticks <= 0 || segment_ticks <= 0 {
        return None;
    }
    let total = session
        .runtime_ticks
        .div_euclid(segment_ticks)
        + i64::from(
            session
                .runtime_ticks
                .rem_euclid(segment_ticks)
                != 0,
        );
    let target_duration = (segment_ticks + 9_999_999) / 10_000_000;
    let mut buf = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target_duration}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    for index in 0..total {
        let (start, end) =
            subtitle_segment_window(session.runtime_ticks, index, segment_ticks)?;
        let duration_secs = (end - start) as f64 / 10_000_000.0;
        buf.push_str(&format!(
            "#EXTINF:{duration_secs:.6},\nstream.vtt?CopyTimestamps=true&AddVttTimeMap=true&StartPositionTicks={start}&EndPositionTicks={end}&PlaySessionId={}\n",
            session.id
        ));
    }
    buf.push_str("#EXT-X-ENDLIST\n");
    Some(buf)
}

pub fn generate_master_playlist(session: &TranscodeSession) -> String {
    generate_master_playlist_with(session, true)
}

/// [`generate_master_playlist`], with the rendition advertisement decided by
/// the current request: a session keeps its renditions for in-flight
/// playlists, but a master refetched without an Hls trigger must not list
/// them.
pub fn generate_master_playlist_with(
    session: &TranscodeSession,
    advertise_subtitles: bool,
) -> String {
    use remux_sdks::remux::VideoRangeType;

    let play_session_id = &session.id;

    let video_codec_str: String = match &session.video_codec {
        CodecTarget::Copy => {
            if session
                .source_video_codec
                .as_deref()
                .and_then(|s| {
                    s.parse::<VideoCodec>()
                        .ok()
                })
                .as_ref()
                .map(VideoCodec::is_hevc)
                .unwrap_or(false)
            {
                // Must name the fourcc build_hls_args actually wrote, or
                // clients that validate CODECS against the segments (Safari
                // via MSE) reject the stream.
                hevc_hls_codec_string(
                    hevc_copy_tag(
                        session
                            .hevc_copy_tag
                            .as_deref(),
                    ),
                    session
                        .source_video_profile
                        .as_deref(),
                    session.source_video_level,
                )
            } else {
                "avc1.640028".to_string()
            }
        }
        CodecTarget::Transcode(codec) => match codec.as_str() {
            // Encoding produces MPEG-TS segments, which carry no sample entry
            // at all; hvc1 is the conventional RFC 6381 identifier there.
            "hevc" | "libx265" => hevc_hls_codec_string(
                "hvc1",
                session
                    .source_video_profile
                    .as_deref(),
                session.source_video_level,
            ),
            _ => "avc1.640028".to_string(),
        },
    };
    let audio_codec_str = if session
        .audio_codec
        .is_copy()
        && session
            .segment_container()
            .can_copy_audio(
                session
                    .source_audio_codec
                    .as_deref(),
            ) {
        // Use the actual source codec when copying so the CODECS attribute
        // matches the bitstream. Browsers that see "mp4a.40.2" but receive
        // eac3 will fail to initialize the audio decoder. Otherwise
        // build_hls_args encodes AAC.
        match session
            .source_audio_codec
            .as_deref()
            .and_then(|s| {
                s.parse::<AudioCodec>()
                    .ok()
            }) {
            Some(AudioCodec::Eac3) => "ec-3",
            Some(AudioCodec::Ac3) => "ac-3",
            Some(AudioCodec::Dts) => "dtsh",
            Some(AudioCodec::Flac) => "fLaC",
            _ => "mp4a.40.2",
        }
    } else {
        "mp4a.40.2"
    };
    // A probed source without a video stream (a music track): the playlist
    // must not advertise a video codec, resolution or frame rate.
    let audio_only = session
        .source_video_codec
        .is_none()
        && session
            .source_video_width
            .is_none()
        && session
            .source_audio_codec
            .is_some();
    if audio_only {
        return format!(
            "#EXTM3U\n\
             #EXT-X-VERSION:6\n\
             #EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-STREAM-INF:BANDWIDTH=320000,AVERAGE-BANDWIDTH=320000,CODECS=\"{audio_codec_str}\"\n\
             main.m3u8?PlaySessionId={play_session_id}\n"
        );
    }
    let codecs = format!("{},{}", video_codec_str, audio_codec_str);

    // VIDEO-RANGE: only meaningful for copy-mode (passthrough) video. Transcoded output is SDR.
    let video_range_attr = if session
        .video_codec
        .is_copy()
    {
        match session.source_video_range_type {
            Some(VideoRangeType::Hdr10)
            | Some(VideoRangeType::Hdr10Plus)
            | Some(VideoRangeType::DoviWithHdr10)
            | Some(VideoRangeType::DoviWithEl)
            | Some(VideoRangeType::DoviWithHdr10Plus)
            | Some(VideoRangeType::DoviWithElHdr10Plus)
            | Some(VideoRangeType::Dovi) => ",VIDEO-RANGE=PQ",
            Some(VideoRangeType::Hlg) | Some(VideoRangeType::DoviWithHlg) => {
                ",VIDEO-RANGE=HLG"
            }
            _ => ",VIDEO-RANGE=SDR",
        }
    } else {
        ",VIDEO-RANGE=SDR"
    };

    let resolution_attr = match output_resolution(session) {
        Some((w, h)) => format!(",RESOLUTION={}x{}", w, h),
        None => String::new(),
    };

    let frame_rate_attr = match session.source_frame_rate {
        Some(fps) if fps > 0.0 => format!(",FRAME-RATE={:.3}", fps),
        _ => String::new(),
    };

    debug!(
        source_video_codec = ?session.source_video_codec,
        source_video_profile = ?session.source_video_profile,
        source_video_level = ?session.source_video_level,
        source_video_range_type = ?session.source_video_range_type,
        source_video_width = session.source_video_width,
        source_video_height = session.source_video_height,
        source_frame_rate = session.source_frame_rate,
        video_codec = %session.video_codec,
        codecs = codecs.as_str(),
        "generating master HLS playlist"
    );

    let subtitle_media = subtitle_rendition_media_lines(session, advertise_subtitles);
    let subtitles_attr = if subtitle_media.is_empty() {
        ""
    } else {
        ",SUBTITLES=\"subs\""
    };
    format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:6\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         {subtitle_media}\
         #EXT-X-STREAM-INF:BANDWIDTH=2000000,AVERAGE-BANDWIDTH=2000000,CODECS=\"{codecs}\"{video_range}{resolution}{frame_rate}{subtitles_attr}\n\
         main.m3u8?PlaySessionId={play_session_id}\n",
        codecs = codecs,
        video_range = video_range_attr,
        resolution = resolution_attr,
        frame_rate = frame_rate_attr,
        subtitles_attr = subtitles_attr,
        subtitle_media = subtitle_media,
        play_session_id = play_session_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::hw_accel;
    use remux_sdks::remux::TranscodeReasons;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn args_contains(args: &[String], flag: &str) -> bool {
        args.iter()
            .any(|a| a == flag)
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    }

    fn mapped_streams(args: &[String]) -> Vec<&str> {
        args.windows(2)
            .filter(|w| w[0] == "-map")
            .map(|w| w[1].as_str())
            .collect()
    }

    /// The #938 file: video, DTS-HD MA, then PGS tracks.
    fn bluray_remux_probe() -> MediaSourceInfo {
        let stream = |index, type_, codec: &str| MediaStream {
            index,
            type_,
            codec: Some(codec.into()),
            ..Default::default()
        };
        let mut media_streams = vec![
            stream(0, MediaStreamType::Video, "h264"),
            stream(1, MediaStreamType::Audio, "dts"),
        ];
        media_streams
            .extend((2..=25).map(|i| stream(i, MediaStreamType::Subtitle, "pgssub")));
        media_streams.push(MediaStream {
            is_external: true,
            ..stream(26, MediaStreamType::Subtitle, "webvtt")
        });
        MediaSourceInfo {
            media_streams,
            ..Default::default()
        }
    }

    #[test]
    fn an_input_track_is_its_place_among_the_embedded_streams_of_its_type() {
        let probe = bluray_remux_probe();
        let at = |index: usize| &probe.media_streams[index];

        assert_eq!(
            InputTrack::of(&probe, at(1)).map(|t| t.to_string()),
            Some("0:a:0".into())
        );
        assert_eq!(
            InputTrack::subtitle(&probe, Some(21)).map(|t| t.to_string()),
            Some("0:s:19".into())
        );
        // Not an embedded subtitle: nothing to burn in.
        assert_eq!(InputTrack::subtitle(&probe, Some(26)), None);
        assert_eq!(InputTrack::subtitle(&probe, Some(1)), None);
        assert_eq!(InputTrack::subtitle(&probe, Some(-1)), None);
        assert_eq!(InputTrack::of(&probe, at(0)), None);
    }

    /// #938: a client asking for audio 2 (numbered before the probe) got
    /// `-map 0:2`, the first PGS track. The request resolves against the
    /// probe, falls back to its audio, and is mapped by place.
    #[test]
    fn an_audio_index_that_is_not_audio_maps_the_probed_audio() {
        let probe = bluray_remux_probe();
        let audio = crate::playback::decision::selected_audio_stream(&probe, Some(2))
            .expect("falls back to the probed audio");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: CodecTarget::Copy,
            audio_track: InputTrack::of(&probe, audio),
            ..default_hls(PathBuf::from("/tmp/out"))
        });

        assert_eq!(mapped_streams(&args), ["0:v:0?", "0:a:0"]);
    }

    /// Music has no video stream: mapping the probed audio must not make
    /// the video map mandatory, or ffmpeg fails on every audio-only input.
    #[test]
    fn mapping_audio_leaves_video_optional_for_audio_only_inputs() {
        let audio = Some(InputTrack::nth_audio(0));
        let hls = build_hls_args(&TranscodeParams {
            audio_track: audio,
            ..default_hls(PathBuf::from("/tmp/out"))
        });
        let progressive = build_progressive_args(&ProgressiveTranscodeParams {
            audio_track: audio,
            ..default_progressive()
        });

        assert_eq!(mapped_streams(&hls), ["0:v:0?", "0:a:0"]);
        assert_eq!(mapped_streams(&progressive), ["0:v:0?", "0:a:0"]);
    }

    /// Without a probed audio track ffmpeg picks the streams; it must not
    /// pick a subtitle the HLS output can't carry.
    #[test]
    fn unmapped_input_drops_subtitles() {
        let args = build_hls_args(&default_hls(PathBuf::from("/tmp/out")));

        assert!(mapped_streams(&args).is_empty());
        assert!(
            args.iter()
                .any(|a| a == "-sn")
        );
    }

    fn no_devices(_: &str) -> bool {
        false
    }
    fn all_devices(_: &str) -> bool {
        true
    }

    #[test]
    fn a_recorded_stream_keeps_a_little_behind_the_playback_position() {
        // 6 s segments: 130 s played, 30 s kept, so segments below 16 go.
        assert_eq!(super::cleanup_cutoff(false, 130, 6), Some(16));
        assert_eq!(super::cleanup_cutoff(false, 30, 6), None);
        assert_eq!(super::cleanup_cutoff(false, 0, 6), None);
    }

    #[test]
    fn a_live_stream_is_not_cleaned_up_by_position() {
        // Its sliding playlist deletes segments; a client with no progress
        // reports must not matter either way.
        assert_eq!(super::cleanup_cutoff(true, 0, 6), None);
        assert_eq!(super::cleanup_cutoff(true, 3600, 6), None);
    }

    #[test]
    fn live_hls_is_a_thirty_minute_sliding_window_and_vod_an_event_playlist() {
        let args_for = |is_live| {
            super::build_hls_args(&super::TranscodeParams {
                is_live,
                segment_length: 6,
                ..Default::default()
            })
        };
        let live = args_for(true);
        assert_eq!(arg_after(&live, "-hls_list_size"), Some("300"));
        assert_eq!(arg_after(&live, "-hls_flags"), Some("delete_segments"));
        assert_eq!(arg_after(&live, "-hls_playlist_type"), None);

        let vod = args_for(false);
        assert_eq!(arg_after(&vod, "-hls_list_size"), Some("0"));
        assert_eq!(arg_after(&vod, "-hls_playlist_type"), Some("event"));
        assert_eq!(arg_after(&vod, "-hls_flags"), None);
    }

    #[test]
    fn live_hls_probes_long_enough_to_reach_the_next_keyframe() {
        // Joined mid-GOP, an HEVC channel's picture size only arrives with
        // the next keyframe; a short probe ends before it and the fMP4
        // header cannot be written.
        let args_for = |is_live| {
            super::build_hls_args(&super::TranscodeParams {
                is_live,
                segment_length: 6,
                ..Default::default()
            })
        };
        let live = args_for(true);
        assert_eq!(arg_after(&live, "-analyzeduration"), Some("10000000"));
        assert_eq!(arg_after(&live, "-probesize"), Some("20000000"));

        let vod = args_for(false);
        assert_eq!(arg_after(&vod, "-analyzeduration"), Some("1000000"));
        assert_eq!(arg_after(&vod, "-probesize"), Some("1000000"));
    }

    #[test]
    fn ffmpeg_lines_report_opened_segments_and_keep_errors() {
        assert_eq!(
            ffmpeg_line(
                "[hls @ 0x5b40db8e3640] [info] Opening '/tmp/t/segment_00041.ts' for writing"
            ),
            FfmpegLine::SegmentOpened(41)
        );
        assert_eq!(
            ffmpeg_line(
                "[hls @ 0x1] [info] Opening 'C:\\remux\\t\\segment_00007.m4s' for writing"
            ),
            FfmpegLine::SegmentOpened(7)
        );
        // The playlist and the init segment are not segments.
        assert_eq!(
            ffmpeg_line(
                "[hls @ 0x1] [info] Opening '/tmp/t/main.m3u8.tmp' for writing"
            ),
            FfmpegLine::Other
        );
        assert_eq!(
            ffmpeg_line("[hls @ 0x1] [info] Opening '/tmp/t/init.mp4' for writing"),
            FfmpegLine::Other
        );
        // Error lines read as `-v error` printed them; the rest is dropped.
        assert_eq!(
            ffmpeg_line("[in#0 @ 0x1] [error] Error opening input: Connection refused"),
            FfmpegLine::Error(
                "[in#0 @ 0x1] Error opening input: Connection refused".into()
            )
        );
        assert_eq!(
            ffmpeg_line("[fatal] Conversion failed!"),
            FfmpegLine::Error("Conversion failed!".into())
        );
        assert_eq!(
            ffmpeg_line("[libx264 @ 0x1] [info] profile High"),
            FfmpegLine::Other
        );
        assert_eq!(
            ffmpeg_line("[mpegts @ 0x1] [warning] pts < dts"),
            FfmpegLine::Other
        );
    }

    #[test]
    fn hls_asks_ffmpeg_for_level_tagged_info() {
        let args = build_hls_args(&default_hls(PathBuf::from("/tmp/test_log_level")));
        assert_eq!(arg_after(&args, "-v"), Some("level+info"));
        assert!(args_contains(&args, "-nostats"));
        assert!(args_contains(&args, "-hide_banner"));
    }

    #[test]
    fn segment_index_parses_ts_and_m4s_and_rejects_non_segment_files() {
        assert_eq!(segment_index("segment_00042.ts"), Some(42));
        assert_eq!(segment_index("segment_00042.m4s"), Some(42));
        assert_eq!(segment_index("segment_00000.m4s"), Some(0));
        assert_eq!(segment_index("init.mp4"), None);
        assert_eq!(segment_index("playlist.m3u8"), None);
    }

    #[test]
    fn highest_segment_index_finds_the_max_across_m4s_segments() {
        // Regression test for #560: HEVC-copy sessions write .m4s segments,
        // and the buffer monitor must see them the same as .ts ones.
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "segment_00000.m4s",
            "segment_00003.m4s",
            "segment_00001.m4s",
        ] {
            std::fs::write(
                dir.path()
                    .join(name),
                b"",
            )
            .unwrap();
        }
        assert_eq!(
            highest_segment_index(
                &dir.path()
                    .to_path_buf()
            ),
            Some(3)
        );
    }

    #[test]
    fn highest_segment_index_finds_the_max_across_ts_segments() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["segment_00000.ts", "segment_00007.ts", "segment_00002.ts"] {
            std::fs::write(
                dir.path()
                    .join(name),
                b"",
            )
            .unwrap();
        }
        assert_eq!(
            highest_segment_index(
                &dir.path()
                    .to_path_buf()
            ),
            Some(7)
        );
    }

    #[test]
    fn highest_segment_index_is_none_for_an_empty_or_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            highest_segment_index(
                &dir.path()
                    .to_path_buf()
            ),
            None
        );
        assert_eq!(
            highest_segment_index(&PathBuf::from("/nonexistent/remux-test-dir")),
            None
        );
    }

    #[test]
    fn segment_start_index_matches_the_seek_offset() {
        // 1255s seek, 6s segments: floor(1255/6) = 209 — same formula
        // build_hls_args uses for -start_number.
        assert_eq!(segment_start_index(Some(1255 * 10_000_000), 6), 209);
        assert_eq!(segment_start_index(None, 6), 0);
        assert_eq!(segment_start_index(Some(0), 6), 0);
    }

    #[test]
    fn buffered_secs_from_segments_is_relative_to_the_seek_start_index() {
        // Regression test: a seek to 1255s starts ffmpeg at segment index
        // ~209 (segment names are absolute, offset by the seek position —
        // see segment_start_index), not 0. Only one segment has actually
        // been produced since the seek, so this must read as one
        // segment_length of buffered output, not 210 segments' worth.
        assert_eq!(buffered_secs_from_segments(Some(209), 209, 6), 6);
        assert_eq!(buffered_secs_from_segments(Some(212), 209, 6), 24);
        // No seek: start_index is 0, matches the old file-count behavior.
        assert_eq!(buffered_secs_from_segments(Some(3), 0, 6), 24);
        assert_eq!(buffered_secs_from_segments(None, 0, 6), 0);
        // Defensive: an index somehow below start_index never underflows.
        assert_eq!(buffered_secs_from_segments(Some(100), 209, 6), 6);
    }

    #[test]
    fn delete_old_segments_prunes_m4s_segments_below_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "segment_00000.m4s",
            "segment_00001.m4s",
            "segment_00002.m4s",
        ] {
            std::fs::write(
                dir.path()
                    .join(name),
                b"",
            )
            .unwrap();
        }
        delete_old_segments(
            &dir.path()
                .to_path_buf(),
            2,
        );
        let remaining: std::collections::HashSet<String> =
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .map(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
        assert_eq!(
            remaining,
            ["segment_00002.m4s".to_string()]
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn hw_none_when_no_hwaccels_listed() {
        assert_eq!(
            select_hw_accel("", all_devices, || None),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_none_when_devices_absent() {
        let hwaccels =
            "Hardware acceleration methods:\ncuda\nvaapi\nqsv\nv4l2m2m\nrkmpp\n";
        assert_eq!(
            select_hw_accel(hwaccels, no_devices, || None),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_nvenc_requires_cuda_and_device() {
        let hwaccels = "Hardware acceleration methods:\ncuda\n";
        // Device present
        assert_eq!(
            select_hw_accel(hwaccels, |p| p == "/dev/nvidia0", || None),
            HardwareAccelerationType::Nvenc
        );
        // Device absent
        assert_eq!(
            select_hw_accel(hwaccels, no_devices, || None),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_vaapi_requires_vaapi_and_device() {
        let hwaccels = "Hardware acceleration methods:\nvaapi\n";
        assert_eq!(
            select_hw_accel(hwaccels, |p| p == "/dev/dri/renderD128", || None),
            HardwareAccelerationType::Vaapi
        );
        assert_eq!(
            select_hw_accel(hwaccels, no_devices, || None),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_qsv_beats_vaapi_when_both_available() {
        let hwaccels = "Hardware acceleration methods:\nvaapi\nqsv\n";
        assert_eq!(
            select_hw_accel(
                hwaccels,
                |p| p == "/dev/dri/renderD128",
                || { Some("0x8086".to_string()) }
            ),
            HardwareAccelerationType::Qsv
        );
    }

    #[test]
    fn hw_qsv_requires_dri_device() {
        let hwaccels = "Hardware acceleration methods:\nqsv\n";
        assert_eq!(
            select_hw_accel(
                hwaccels,
                |p| p == "/dev/dri/renderD128",
                || { Some("0x8086".to_string()) }
            ),
            HardwareAccelerationType::Qsv
        );
        assert_eq!(
            select_hw_accel(hwaccels, no_devices, || Some("0x8086".to_string())),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_rkmpp_requires_mpp_service_device() {
        let hwaccels = "Hardware acceleration methods:\nrkmpp\n";
        assert_eq!(
            select_hw_accel(hwaccels, |p| p == "/dev/mpp_service", || None),
            HardwareAccelerationType::Rkmpp
        );
        // This was the Asahi Linux bug: rkmpp listed but device absent → None
        assert_eq!(
            select_hw_accel(hwaccels, no_devices, || None),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_v4l2m2m_requires_video0_device() {
        let hwaccels = "Hardware acceleration methods:\nv4l2m2m\n";
        assert_eq!(
            select_hw_accel(hwaccels, |p| p == "/dev/video0", || None),
            HardwareAccelerationType::V4l2m2m
        );
        assert_eq!(
            select_hw_accel(hwaccels, no_devices, || None),
            HardwareAccelerationType::None
        );
    }

    #[test]
    fn hw_videotoolbox_only_on_macos() {
        let hwaccels = "Hardware acceleration methods:\nvideotoolbox\n";
        let expected = if cfg!(target_os = "macos") {
            HardwareAccelerationType::VideoToolbox
        } else {
            HardwareAccelerationType::None
        };
        assert_eq!(select_hw_accel(hwaccels, all_devices, || None), expected);
    }

    #[test]
    fn hw_priority_nvenc_over_vaapi() {
        // When both are available nvenc wins
        let hwaccels = "Hardware acceleration methods:\ncuda\nvaapi\n";
        assert_eq!(
            select_hw_accel(hwaccels, all_devices, || None),
            HardwareAccelerationType::Nvenc
        );
    }

    #[test]
    fn hw_falls_through_to_rkmpp_when_others_absent() {
        let hwaccels =
            "Hardware acceleration methods:\ncuda\nvaapi\nqsv\nv4l2m2m\nrkmpp\n";
        // Only /dev/mpp_service present
        assert_eq!(
            select_hw_accel(hwaccels, |p| p == "/dev/mpp_service", || None),
            HardwareAccelerationType::Rkmpp
        );
    }

    fn default_hls(output_dir: PathBuf) -> TranscodeParams {
        TranscodeParams {
            input_url: "http://localhost/test.mkv".into(),
            output_dir,
            ..Default::default()
        }
    }

    fn default_progressive() -> ProgressiveTranscodeParams {
        ProgressiveTranscodeParams {
            input_url: "http://localhost/test.mkv".into(),
            input_is_hls: false,
            container: "mp4".into(),
            video_codec: "copy".into(),
            audio_codec: "aac".into(),
            start_time_ticks: None,
            max_width: None,
            max_height: None,
            video_bitrate: None,
            audio_bitrate: None,
            audio_channels: None,
            audio_track: None,
            subtitle_track: None,
            burn_subtitle: false,
            subtitle_width: None,
            subtitle_height: None,
            encoding_preset: None,
            source_video_codec: None,
            source_audio_codec: None,
            source_frame_rate: None,
            hevc_copy_tag: None,
            accelerator: Box::new(NoAccel),
            source_video_range_type: None,
            enable_tonemapping: false,
            enable_vpp_tonemapping: false,
            tonemapping_algorithm: "hable".into(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 0.0,
            allow_hevc_encoding: false,
            allow_av1_encoding: false,
            h264_crf: 23,
            normalize_audio_loudness: false,
        }
    }

    #[test]
    fn requested_bitrate_is_used_when_source_bitrate_is_missing() {
        let bitrate = Some(effective_video_bitrate(None, Some(4_000_000), None));
        assert_eq!(bitrate, Some(4_000_000));

        let hls_args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            video_bitrate: bitrate,
            ..default_hls(PathBuf::from("/tmp/test_hls_missing_source_bitrate"))
        });
        assert_eq!(arg_after(&hls_args, "-b:v"), Some("4000000"));

        let progressive_args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            video_bitrate: bitrate,
            ..default_progressive()
        });
        assert_eq!(arg_after(&progressive_args, "-b:v"), Some("4000000"));
    }

    #[test]
    fn source_bitrate_and_streaming_cap_are_preserved() {
        assert_eq!(
            effective_video_bitrate(Some(8_000_000), Some(4_000_000), Some(3_000_000)),
            3_000_000
        );
        assert_eq!(
            effective_video_bitrate(Some(2_000_000), Some(4_000_000), Some(3_000_000)),
            2_000_000
        );
        assert_eq!(
            effective_video_bitrate(Some(2_000_000), None, None),
            2_000_000
        );
        // A known source above the default keeps its own rate.
        assert_eq!(
            effective_video_bitrate(Some(20_000_000), None, Some(150_000_000)),
            20_000_000
        );
    }

    #[test]
    fn unknown_source_bitrate_assumes_the_default() {
        // A high LAN cap must not become the encode target.
        assert_eq!(
            effective_video_bitrate(None, None, Some(150_000_000)),
            UNKNOWN_SOURCE_VIDEO_BITRATE
        );
        assert_eq!(
            effective_video_bitrate(None, None, None),
            UNKNOWN_SOURCE_VIDEO_BITRATE
        );
        // A lower client cap still wins.
        assert_eq!(
            effective_video_bitrate(None, Some(10_000_000), Some(1_500_000)),
            1_500_000
        );
    }

    #[test]
    fn non_positive_bitrates_are_ignored() {
        assert_eq!(
            effective_video_bitrate(Some(0), Some(-1), Some(0)),
            UNKNOWN_SOURCE_VIDEO_BITRATE
        );
        assert_eq!(
            effective_video_bitrate(Some(2_000_000), Some(-1), None),
            2_000_000
        );
    }

    #[test]
    fn hls_basic_copy() {
        let dir = PathBuf::from("/tmp/test_session");
        let args = build_hls_args(&default_hls(dir.clone()));

        assert_eq!(arg_after(&args, "-c:v"), Some("copy"));
        assert_eq!(arg_after(&args, "-c:a"), Some("aac"));
        assert_eq!(arg_after(&args, "-f"), Some("hls"));
        assert!(
            !args_contains(&args, "-allowed_extensions"),
            "ordinary file inputs must retain ffmpeg's default extension policy"
        );
        // Default TS segments — no fmp4 flag
        assert!(!args_contains(&args, "-hls_segment_type"));
        // Playlist and segment paths
        assert!(
            args.iter()
                .any(|a| a.ends_with("main.m3u8"))
        );
        assert!(
            args.iter()
                .any(|a| a.contains("segment_") && a.ends_with(".ts"))
        );
    }

    #[test]
    fn hls_proxy_input_allows_extensionless_segments() {
        let args = build_hls_args(&TranscodeParams {
            input_url:
                "https://relay.example/hls?url=https%3A%2F%2Forigin.example%2Fplaylist"
                    .into(),
            ..default_hls(PathBuf::from("/tmp/test_extensionless_hls"))
        });

        assert_eq!(arg_after(&args, "-allowed_extensions"), Some("ALL"));
        assert_eq!(arg_after(&args, "-allowed_segment_extensions"), Some("ALL"));
        assert_eq!(arg_after(&args, "-extension_picky"), Some("0"));
    }

    fn encode_args(video_codec: &str, frame_rate: Option<f32>) -> Vec<String> {
        hls_keyframe_args(video_codec, 6, frame_rate)
    }

    #[test]
    fn software_encodes_cut_a_keyframe_at_every_segment() {
        let args = encode_args("libx264", Some(23.976));
        assert_eq!(
            arg_after(&args, "-force_key_frames:0"),
            Some("expr:gte(t,n_forced*6)")
        );
        assert_eq!(arg_after(&args, "-sc_threshold:v:0"), Some("0"));
        assert_eq!(arg_after(&args, "-g:v:0"), None);
    }

    #[test]
    fn encoders_that_ignore_forced_keyframes_get_a_segment_long_gop() {
        for codec in ["h264_qsv", "h264_nvenc", "h264_amf", "hevc_rkmpp"] {
            let args = encode_args(codec, Some(23.976));
            assert_eq!(arg_after(&args, "-g:v:0"), Some("144"), "{codec}");
            assert_eq!(arg_after(&args, "-keyint_min:v:0"), Some("144"), "{codec}");
            assert_eq!(arg_after(&args, "-force_key_frames:0"), None, "{codec}");
        }
        // Without a frame rate there is no GOP to compute.
        assert!(encode_args("h264_qsv", None).is_empty());
    }

    #[test]
    fn vaapi_forces_keyframes_without_a_gop_and_others_get_both() {
        let vaapi = encode_args("h264_vaapi", Some(25.0));
        assert!(arg_after(&vaapi, "-force_key_frames:0").is_some());
        assert_eq!(arg_after(&vaapi, "-g:v:0"), None);
        let other = encode_args("h264_videotoolbox", Some(25.0));
        assert!(arg_after(&other, "-force_key_frames:0").is_some());
        assert_eq!(arg_after(&other, "-g:v:0"), Some("150"));
    }

    #[test]
    fn hls_encode_gets_keyframe_args_and_copy_does_not() {
        let encode = build_hls_args(&TranscodeParams {
            video_codec: "h264".into(),
            source_frame_rate: Some(24.0),
            ..default_hls(PathBuf::from("/tmp/test_keyframes"))
        });
        assert_eq!(
            arg_after(&encode, "-force_key_frames:0"),
            Some("expr:gte(t,n_forced*6)")
        );
        let copy = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            source_frame_rate: Some(24.0),
            ..default_hls(PathBuf::from("/tmp/test_keyframes"))
        });
        assert_eq!(arg_after(&copy, "-force_key_frames:0"), None);
    }

    #[test]
    fn hls_hevc_copy_for_a_ts_client_uses_mpegts_segments() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            source_video_codec: Some("hevc".into()),
            segment_container: Some(SegmentContainer::Ts),
            ..default_hls(PathBuf::from("/tmp/test_hevc_ts"))
        });

        assert_eq!(arg_after(&args, "-hls_segment_type"), None);
        assert_eq!(arg_after(&args, "-hls_fmp4_init_filename"), None);
        assert_eq!(arg_after(&args, "-tag:v"), None);
        assert!(
            args.iter()
                .any(|a| a.ends_with("%d.ts") || a.contains(".ts")),
            "{args:?}"
        );

        let mut session = hevc_session("copy", None);
        session.segment_container = Some(SegmentContainer::Ts);
        assert!(!session.use_fmp4());
    }

    #[test]
    fn hls_transcode_for_an_fmp4_client_writes_fmp4_segments() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "h264".into(),
            source_video_codec: Some("hevc".into()),
            segment_container: Some(SegmentContainer::Fmp4),
            ..default_hls(PathBuf::from("/tmp/test_h264_fmp4"))
        });
        assert_eq!(arg_after(&args, "-hls_segment_type"), Some("fmp4"));
        assert_eq!(
            arg_after(&args, "-hls_fmp4_init_filename"),
            Some("init.mp4")
        );
        // The HEVC sample-entry tag is for an HEVC copy only.
        assert_eq!(arg_after(&args, "-tag:v"), None);
        assert!(
            args.iter()
                .any(|a| a.contains("segment_") && a.ends_with(".m4s"))
        );
    }

    #[test]
    fn hls_hevc_copy_uses_fmp4() {
        let dir = PathBuf::from("/tmp/test_hevc");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            source_video_codec: Some("hevc".into()),
            ..default_hls(dir)
        });

        assert_eq!(arg_after(&args, "-hls_segment_type"), Some("fmp4"));
        assert_eq!(
            arg_after(&args, "-hls_fmp4_init_filename"),
            Some("init.mp4")
        );
        assert_eq!(arg_after(&args, "-tag:v"), Some("hvc1"));
        assert_eq!(arg_after(&args, "-avoid_negative_ts"), Some("disabled"));
        assert!(args_contains(&args, "-start_at_zero"));
        assert_eq!(
            arg_after(&args, "-hls_segment_options"),
            Some("movflags=+frag_discont")
        );
        // No DoVi range type → dovi_rpu must NOT be injected (would crash on non-HEVC/AV1)
        assert!(
            !args
                .windows(2)
                .any(|w| w[0] == "-bsf:v" && w[1].contains("dovi_rpu"))
        );
        // Segments use .m4s extension
        assert!(
            args.iter()
                .any(|a| a.contains("segment_") && a.ends_with(".m4s"))
        );
    }

    #[test]
    fn hls_hevc_dovi_copy_strips_rpu() {
        let dir = PathBuf::from("/tmp/test_hevc_dovi");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            source_video_codec: Some("hevc".into()),
            source_video_range_type: Some(VideoRangeType::DoviWithHdr10),
            ..default_hls(dir)
        });
        assert_eq!(arg_after(&args, "-tag:v"), Some("hvc1"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-bsf:v" && w[1].contains("dovi_rpu")),
            "dovi_rpu bsf must be present for DoVi HEVC copy"
        );
    }

    #[test]
    fn hls_aac_copy_adds_adtstoasc() {
        let dir = PathBuf::from("/tmp/test_aac_copy");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "copy".into(),
            source_audio_codec: Some("aac".into()),
            ..default_hls(dir)
        });
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-bsf:a" && w[1] == "aac_adtstoasc"),
            "aac_adtstoasc bsf must be present when copying AAC audio"
        );
    }

    #[test]
    fn hls_aac_transcode_no_adtstoasc() {
        let dir = PathBuf::from("/tmp/test_aac_transcode");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "aac".into(),
            source_audio_codec: Some("aac".into()),
            ..default_hls(dir)
        });
        assert!(
            !args
                .windows(2)
                .any(|w| w[0] == "-bsf:a"),
            "aac_adtstoasc must NOT be added when re-encoding audio"
        );
    }

    #[test]
    fn hls_non_aac_copy_no_adtstoasc() {
        let dir = PathBuf::from("/tmp/test_ac3_copy");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "copy".into(),
            source_audio_codec: Some("ac3".into()),
            ..default_hls(dir)
        });
        assert!(
            !args
                .windows(2)
                .any(|w| w[0] == "-bsf:a"),
            "aac_adtstoasc must NOT be added for non-AAC audio"
        );
    }

    #[test]
    fn hls_hevc_copy_hvc1_tag_alias() {
        // "hvc1" codec string should also trigger fMP4 path
        let dir = PathBuf::from("/tmp/test_hvc1");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            source_video_codec: Some("hvc1".into()),
            ..default_hls(dir)
        });
        assert_eq!(arg_after(&args, "-hls_segment_type"), Some("fmp4"));
        assert_eq!(arg_after(&args, "-tag:v"), Some("hvc1"));
    }

    #[test]
    fn hls_libx264_transcode_flags() {
        let dir = PathBuf::from("/tmp/test_x264");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            ..default_hls(dir)
        });

        assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
        assert_eq!(arg_after(&args, "-crf"), Some("23"));
        assert_eq!(arg_after(&args, "-preset"), Some("ultrafast"));
        assert_eq!(arg_after(&args, "-profile:v"), Some("high"));
        assert_eq!(arg_after(&args, "-tune"), Some("zerolatency"));
        assert_eq!(arg_after(&args, "-pix_fmt"), Some("yuv420p"));
    }

    #[test]
    fn hls_libx264_custom_preset_and_bitrate() {
        let dir = PathBuf::from("/tmp/test_x264_br");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            encoding_preset: Some(EncodingPreset::Veryfast),
            video_bitrate: Some(4_000_000),
            ..default_hls(dir)
        });

        assert_eq!(arg_after(&args, "-preset"), Some("veryfast"));
        assert_eq!(arg_after(&args, "-maxrate"), Some("4000000"));
        assert_eq!(arg_after(&args, "-bufsize"), Some("8000000"));
    }

    #[test]
    fn hls_seek_offset_placed_before_input() {
        let dir = PathBuf::from("/tmp/test_seek");
        let ticks: i64 = 30i64
            .to_ticks(TickUnit::Seconds)
            .unwrap();
        let args = build_hls_args(&TranscodeParams {
            start_time_ticks: Some(ticks),
            ..default_hls(dir)
        });

        let ss_pos = args
            .iter()
            .position(|a| a == "-ss")
            .expect("-ss missing");
        let i_pos = args
            .iter()
            .position(|a| a == "-i")
            .expect("-i missing");
        assert!(ss_pos < i_pos, "-ss must come before -i");
        assert_eq!(args[ss_pos + 1], "30.000000");

        // start_number = floor(30 / 6) = 5
        assert_eq!(arg_after(&args, "-start_number"), Some("5"));
    }

    #[test]
    fn hls_start_at_zero_does_not_seek() {
        let dir = PathBuf::from("/tmp/test_seek_zero");
        let args = build_hls_args(&TranscodeParams {
            start_time_ticks: Some(0),
            ..default_hls(dir)
        });
        assert!(!args_contains(&args, "-ss"));
        assert_eq!(arg_after(&args, "-start_number"), Some("0"));
    }

    #[test]
    fn progressive_start_at_zero_does_not_seek() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            start_time_ticks: Some(0),
            ..default_progressive()
        });
        assert!(!args_contains(&args, "-ss"));
    }

    #[test]
    fn hls_no_seek_start_number_zero() {
        let dir = PathBuf::from("/tmp/test_noseek");
        let args = build_hls_args(&default_hls(dir));
        assert_eq!(arg_after(&args, "-start_number"), Some("0"));
        assert!(!args_contains(&args, "-ss"));
    }

    fn hevc_session(video_codec: &str, tag: Option<&str>) -> TranscodeSession {
        TranscodeSession {
            id: "play-session".into(),
            user_id: Uuid::nil(),
            item_id: Uuid::nil(),
            media_source_id: Uuid::nil(),
            output_dir: PathBuf::from("/tmp/test_master"),
            input_url: "http://example.invalid/video".into(),
            state: TranscodeState::Running,
            state_tx: Arc::new(tokio::sync::watch::channel(TranscodeState::Running).0),
            segment_tx: Arc::new(tokio::sync::watch::channel(None).0),
            created_at: std::time::Instant::now(),
            video_codec: video_codec.into(),
            audio_codec: "aac".into(),
            audio_stream_index: None,
            audio_channels: None,
            source_audio_index: None,
            audio_track: None,
            subtitle_track: None,
            segment_container: None,
            input_is_hls: false,
            subtitle_stream_index: None,
            burn_subtitle: false,
            subtitle_renditions: Vec::new(),
            subtitle_rendition_default: None,
            subtitle_probe: None,
            subtitle_renditions_attempted: false,
            subtitle_offset_cache: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            subtitle_probe_lock: Arc::new(tokio::sync::Mutex::new(())),
            subtitle_playlist_cache: Arc::new(std::sync::Mutex::new(None)),
            segment_length: 6,
            transcode_reasons: TranscodeReasons::default(),
            kill_tx: None,
            wait_done: Arc::new(tokio::sync::Notify::new()),
            stopped: false,
            last_segment_index: Arc::new(AtomicU32::new(0)),
            start_time_secs: 0,
            playback_offset_secs: Arc::new(AtomicU32::new(0)),
            runtime_ticks: 120i64
                .to_ticks(TickUnit::Seconds)
                .unwrap(),
            is_live: false,
            source_video_codec: Some("hevc".into()),
            source_audio_codec: Some("aac".into()),
            hevc_copy_tag: tag.map(str::to_string),
            source_video_profile: Some("Main 10".into()),
            source_video_bit_depth: None,
            source_video_level: Some(120.0),
            source_video_range_type: None,
            source_video_width: None,
            source_video_height: None,
            source_frame_rate: None,
            video_bitrate: None,
            max_width: None,
            max_height: None,
            hardware_acceleration_type: None,
        }
    }

    #[test]
    fn hls_hevc_copy_uses_the_tag_the_client_asked_for() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            source_video_codec: Some("hevc".into()),
            hevc_copy_tag: Some("hev1".into()),
            ..default_hls(PathBuf::from("/tmp/test_hev1"))
        });
        assert_eq!(arg_after(&args, "-tag:v"), Some("hev1"));
    }

    #[test]
    fn hls_hevc_copy_defaults_to_hvc1_when_client_said_nothing() {
        // Unknown -> today's behaviour, so nothing that plays now regresses.
        for tag in [None, Some("hvc1")] {
            let args = build_hls_args(&TranscodeParams {
                video_codec: "copy".into(),
                source_video_codec: Some("hevc".into()),
                hevc_copy_tag: tag.map(str::to_string),
                ..default_hls(PathBuf::from("/tmp/test_hvc1_default"))
            });
            assert_eq!(arg_after(&args, "-tag:v"), Some("hvc1"), "tag={tag:?}");
        }
    }

    #[test]
    fn progressive_hevc_copy_uses_the_tag_the_client_asked_for() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            source_video_codec: Some("hevc".into()),
            hevc_copy_tag: Some("hev1".into()),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-tag:v"), Some("hev1"));
    }

    #[test]
    fn master_playlist_codecs_matches_the_sample_entry_written_on_copy() {
        // CODECS has to name the fourcc build_hls_args wrote, or Safari
        // validates the manifest against the segments and refuses.
        let playlist = generate_master_playlist(&hevc_session("copy", Some("hev1")));
        assert!(
            playlist.contains("hev1.2.4.L120.B0"),
            "expected hev1 CODECS: {playlist}"
        );
        assert!(!playlist.contains("hvc1."), "playlist: {playlist}");
    }

    #[test]
    fn master_playlist_codecs_stays_hvc1_when_client_said_nothing() {
        for tag in [None, Some("hvc1")] {
            let playlist = generate_master_playlist(&hevc_session("copy", tag));
            assert!(
                playlist.contains("hvc1.2.4.L120.B0"),
                "expected hvc1 CODECS for {tag:?}: {playlist}"
            );
        }
    }

    #[test]
    fn hls_audio_copy_follows_the_segment_container() {
        // (source video, source audio, expected -c:a, expected fMP4)
        let cases = [
            ("hevc", "flac", "copy", true),
            ("HEVC", "flac", "copy", true),
            ("H.265", "flac", "copy", true),
            ("hevc", "truehd", "aac", true),
            ("hevc", "pcm_s16le", "aac", true),
            ("h264", "flac", "aac", false),
            ("h264", "truehd", "aac", false),
            ("h264", "ac3", "copy", false),
        ];
        for (video, audio, expected_audio, fmp4) in cases {
            let args = build_hls_args(&TranscodeParams {
                video_codec: "copy".into(),
                audio_codec: "copy".into(),
                source_video_codec: Some(video.into()),
                source_audio_codec: Some(audio.into()),
                ..default_hls(PathBuf::from("/tmp/test_audio_copy"))
            });
            assert_eq!(
                arg_after(&args, "-c:a"),
                Some(expected_audio),
                "{video} + {audio}"
            );
            assert_eq!(
                arg_after(&args, "-hls_segment_type") == Some("fmp4"),
                fmp4,
                "{video} + {audio}"
            );

            let mut session = hevc_session("copy", None);
            session.source_video_codec = Some(video.into());
            session.audio_codec = "copy".into();
            session.source_audio_codec = Some(audio.into());
            assert_eq!(session.use_fmp4(), fmp4, "{video} + {audio}");
        }
    }

    #[test]
    fn progressive_format_promotes_copied_mp4_to_matroska() {
        assert_eq!(
            ProgressiveFormat::for_request("mp4", true),
            ProgressiveFormat::Matroska
        );
        assert_eq!(
            ProgressiveFormat::for_request("mp4", false),
            ProgressiveFormat::Mp4
        );
        assert_eq!(
            ProgressiveFormat::for_request("ts", true),
            ProgressiveFormat::Mpegts
        );
    }

    #[test]
    fn progressive_audio_copy_follows_the_container() {
        use ProgressiveFormat::*;
        // (container, source audio, can copy)
        let cases = [
            (Matroska, "flac", true),
            (Matroska, "truehd", true),
            (Mp4, "flac", true),
            (Mp4, "truehd", false),
            (Mpegts, "flac", false),
            (Mpegts, "ac3", true),
            (Webm, "opus", true),
            (Webm, "aac", false),
            (Webm, "flac", false),
        ];
        for (format, audio, expected) in cases {
            assert_eq!(
                format.can_copy_audio(Some(audio)),
                expected,
                "{format:?} + {audio}"
            );
        }
        assert_eq!(Webm.fallback_audio_codec(), "opus");
        assert_eq!(Mpegts.fallback_audio_codec(), "aac");
    }

    #[test]
    fn master_playlist_advertises_subtitle_renditions() {
        use crate::playback::session::{SubtitleRendition, SubtitleRenditionSource};

        let mut session = hevc_session("copy", None);
        let playlist = generate_master_playlist(&session);
        assert!(!playlist.contains("EXT-X-MEDIA"), "playlist: {playlist}");
        assert!(!playlist.contains("SUBTITLES="), "playlist: {playlist}");

        session.subtitle_renditions = vec![
            Arc::new(SubtitleRendition {
                stream_index: 2,
                language: Some("eng".into()),
                title: "English \"SDH\"".into(),
                is_forced: false,
                source: SubtitleRenditionSource::Embedded { stream_index: 2 },
                cues: tokio::sync::OnceCell::new(),
                cues_failed_at: tokio::sync::Mutex::new(None),
                cues_load_lock: tokio::sync::Mutex::new(()),
            }),
            Arc::new(SubtitleRendition {
                stream_index: 3,
                language: Some("spa".into()),
                title: "Español".into(),
                is_forced: true,
                source: SubtitleRenditionSource::Embedded { stream_index: 3 },
                cues: tokio::sync::OnceCell::new(),
                cues_failed_at: tokio::sync::Mutex::new(None),
                cues_load_lock: tokio::sync::Mutex::new(()),
            }),
        ];
        session.subtitle_rendition_default = Some(2);
        let playlist = generate_master_playlist(&session);
        let source = session.media_source_id;
        assert!(
            playlist.contains(&format!(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English  SDH\",DEFAULT=YES,FORCED=NO,AUTOSELECT=YES,URI=\"{source}/subtitles/2/subtitles.m3u8?SegmentLength=30&PlaySessionId=play-session\",LANGUAGE=\"eng\""
            )),
            "playlist: {playlist}"
        );
        assert!(
            playlist.contains(&format!("DEFAULT=NO,FORCED=YES,AUTOSELECT=YES,URI=\"{source}/subtitles/3/subtitles.m3u8?SegmentLength=30&PlaySessionId=play-session\",LANGUAGE=\"spa\"")),
            "playlist: {playlist}"
        );
        assert!(
            playlist
                .contains(",SUBTITLES=\"subs\"\nmain.m3u8?PlaySessionId=play-session"),
            "playlist: {playlist}"
        );
    }

    #[test]
    fn subtitle_playlist_covers_the_runtime_in_thirty_second_segments() {
        let mut session = hevc_session("copy", None);
        session.runtime_ticks = 125i64
            .to_ticks(TickUnit::Seconds)
            .unwrap();
        session.subtitle_renditions =
            vec![Arc::new(crate::playback::session::SubtitleRendition {
                stream_index: 2,
                language: Some("eng".into()),
                title: "English".into(),
                is_forced: false,
                source: crate::playback::session::SubtitleRenditionSource::Embedded {
                    stream_index: 2,
                },
                cues: tokio::sync::OnceCell::new(),
                cues_failed_at: tokio::sync::Mutex::new(None),
                cues_load_lock: tokio::sync::Mutex::new(()),
            })];
        let playlist = generate_subtitle_playlist(&session, 2, 300_000_000).unwrap();
        assert!(playlist.starts_with("#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert_eq!(
            playlist
                .matches("#EXTINF:")
                .count(),
            5
        );
        assert!(playlist.contains(
            "#EXTINF:5.000000,\nstream.vtt?CopyTimestamps=true&AddVttTimeMap=true&StartPositionTicks=1200000000&EndPositionTicks=1250000000&PlaySessionId=play-session"
        ));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
        assert_eq!(generate_subtitle_playlist(&session, 3, 300_000_000), None);

        assert_eq!(
            subtitle_segment_window(125 * 10_000_000, 0, 300_000_000),
            Some((0, 300_000_000))
        );
        assert_eq!(
            subtitle_segment_window(125 * 10_000_000, 4, 300_000_000),
            Some((1_200_000_000, 1_250_000_000))
        );
        assert_eq!(
            subtitle_segment_window(125 * 10_000_000, 5, 300_000_000),
            None
        );
        assert_eq!(subtitle_segment_window(0, 0, 300_000_000), None);
    }

    #[test]
    fn master_playlist_names_copied_flac_and_transcoded_truehd() {
        let mut session = hevc_session("copy", None);
        session.audio_codec = "copy".into();
        session.source_audio_codec = Some("flac".into());
        let playlist = generate_master_playlist(&session);
        assert!(playlist.contains(",fLaC\""), "playlist: {playlist}");

        session.source_audio_codec = Some("truehd".into());
        let playlist = generate_master_playlist(&session);
        assert!(playlist.contains(",mp4a.40.2\""), "playlist: {playlist}");
    }

    #[test]
    fn master_playlist_advertises_the_transcode_size_not_the_source() {
        let mut session = hevc_session("h264", None);
        session.source_video_width = Some(3840);
        session.source_video_height = Some(2160);
        session.max_width = Some(1920);
        session.max_height = Some(1080);
        let playlist = generate_master_playlist(&session);
        assert!(
            playlist.contains(",RESOLUTION=1920x1080"),
            "playlist: {playlist}"
        );

        // A wider film fits the width; a copy keeps the source's size; no
        // limit keeps it too.
        session.source_video_height = Some(1600);
        let playlist = generate_master_playlist(&session);
        assert!(
            playlist.contains(",RESOLUTION=1920x800"),
            "playlist: {playlist}"
        );
        session.video_codec = "copy".into();
        let playlist = generate_master_playlist(&session);
        assert!(
            playlist.contains(",RESOLUTION=3840x1600"),
            "playlist: {playlist}"
        );
        session.video_codec = "h264".into();
        session.max_width = None;
        session.max_height = None;
        let playlist = generate_master_playlist(&session);
        assert!(
            playlist.contains(",RESOLUTION=3840x1600"),
            "playlist: {playlist}"
        );
    }

    #[test]
    fn master_playlist_for_a_track_advertises_audio_only() {
        let mut session = hevc_session("copy", None);
        session.source_video_codec = None;
        session.source_video_width = None;
        session.source_video_height = None;
        session.source_frame_rate = None;
        session.audio_codec = "aac".into();
        session.source_audio_codec = Some("opus".into());
        let playlist = generate_master_playlist(&session);
        assert!(
            playlist.contains("CODECS=\"mp4a.40.2\""),
            "playlist: {playlist}"
        );
        for video_attr in ["avc1", "hvc1", "RESOLUTION", "FRAME-RATE", "VIDEO-RANGE"] {
            assert!(!playlist.contains(video_attr), "playlist: {playlist}");
        }
    }

    #[test]
    fn master_playlist_codecs_stays_hvc1_when_encoding_hevc() {
        // The encode path emits MPEG-TS, which has no sample entry at all, so
        // the source-side tag must not leak into CODECS.
        let playlist = generate_master_playlist(&hevc_session("hevc", Some("hev1")));
        assert!(
            playlist.contains("hvc1.2.4.L120.B0"),
            "expected hvc1 CODECS: {playlist}"
        );
        assert!(!playlist.contains("hev1."), "playlist: {playlist}");
    }

    #[test]
    fn a_resumed_vod_playlist_is_still_the_full_one_from_zero() {
        let session = TranscodeSession {
            id: "play-session".into(),
            user_id: Uuid::nil(),
            item_id: Uuid::nil(),
            media_source_id: Uuid::nil(),
            output_dir: PathBuf::from("/tmp/test_playlist"),
            input_url: "http://example.invalid/video".into(),
            state: TranscodeState::Running,
            state_tx: Arc::new(tokio::sync::watch::channel(TranscodeState::Running).0),
            segment_tx: Arc::new(tokio::sync::watch::channel(None).0),
            created_at: std::time::Instant::now(),
            video_codec: "copy".into(),
            audio_codec: "aac".into(),
            audio_stream_index: None,
            audio_channels: None,
            source_audio_index: None,
            audio_track: None,
            subtitle_track: None,
            segment_container: None,
            input_is_hls: false,
            subtitle_stream_index: None,
            burn_subtitle: false,
            subtitle_renditions: Vec::new(),
            subtitle_rendition_default: None,
            subtitle_probe: None,
            subtitle_renditions_attempted: false,
            subtitle_offset_cache: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
            subtitle_probe_lock: Arc::new(tokio::sync::Mutex::new(())),
            subtitle_playlist_cache: Arc::new(std::sync::Mutex::new(None)),
            segment_length: 6,
            transcode_reasons: TranscodeReasons::default(),
            kill_tx: None,
            wait_done: Arc::new(tokio::sync::Notify::new()),
            stopped: false,
            last_segment_index: Arc::new(AtomicU32::new(0)),
            start_time_secs: 30,
            playback_offset_secs: Arc::new(AtomicU32::new(0)),
            runtime_ticks: 120i64
                .to_ticks(TickUnit::Seconds)
                .unwrap(),
            is_live: false,
            source_video_codec: Some("h264".into()),
            source_audio_codec: Some("aac".into()),
            hevc_copy_tag: None,
            source_video_profile: None,
            source_video_bit_depth: None,
            source_video_level: None,
            source_video_range_type: None,
            source_video_width: None,
            source_video_height: None,
            source_frame_rate: None,
            video_bitrate: None,
            max_width: None,
            max_height: None,
            hardware_acceleration_type: None,
        };

        let playlist = generate_variant_playlist(&session, "");

        assert!(!playlist.contains("#EXT-X-START"));
        assert!(playlist.contains("segment_00000.ts?PlaySessionId=play-session&runtimeTicks=0&actualSegmentLengthTicks=60000000"));
        assert!(playlist.contains("segment_00005.ts?PlaySessionId=play-session&runtimeTicks=300000000&actualSegmentLengthTicks=60000000"));
    }

    #[test]
    fn hls_scale_filter_both_dimensions() {
        let dir = PathBuf::from("/tmp/test_scale");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            max_width: Some(1920),
            max_height: Some(1080),
            ..default_hls(dir)
        });

        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("min(1920,iw)"), "vf: {vf}");
        assert!(vf.contains("min(1080,ih)"), "vf: {vf}");
        assert!(
            vf.contains("force_original_aspect_ratio=decrease"),
            "vf: {vf}"
        );
    }

    #[test]
    fn hls_scale_filter_width_only() {
        let dir = PathBuf::from("/tmp/test_scale_w");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            max_width: Some(1280),
            ..default_hls(dir)
        });
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("min(1280,iw)"), "vf: {vf}");
        assert!(vf.contains(":-2"), "vf: {vf}");
    }

    #[test]
    fn hls_video_filter_keeps_selected_audio_track() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            max_width: Some(1280),
            audio_track: Some(InputTrack::nth_audio(1)),
            ..default_hls(PathBuf::from("/tmp/test_vf_audio"))
        });

        assert!(args_contains(&args, "-vf"));
        assert_eq!(mapped_streams(&args), ["0:v:0?", "0:a:1"]);
    }

    #[test]
    fn hls_audio_bitrate_and_channels() {
        let dir = PathBuf::from("/tmp/test_audio");
        let args = build_hls_args(&TranscodeParams {
            audio_bitrate: Some(192_000),
            audio_channels: Some(2),
            ..default_hls(dir)
        });

        assert_eq!(arg_after(&args, "-b:a"), Some("192000"));
        assert_eq!(arg_after(&args, "-ac"), Some("2"));
    }

    #[test]
    fn hls_audio_bitrate_follows_channels_when_not_requested() {
        let bitrate = |channels| {
            let args = build_hls_args(&TranscodeParams {
                audio_channels: channels,
                ..default_hls(PathBuf::from("/tmp/test_audio_default"))
            });
            arg_after(&args, "-b:a").map(str::to_string)
        };

        assert_eq!(bitrate(Some(6)).as_deref(), Some("640000"));
        assert_eq!(bitrate(Some(8)).as_deref(), Some("640000"));
        assert_eq!(bitrate(Some(2)).as_deref(), Some("256000"));
        assert_eq!(bitrate(Some(1)).as_deref(), Some("128000"));
        assert_eq!(bitrate(None).as_deref(), Some("128000"));
    }

    #[test]
    fn hls_audio_copy_no_bitrate_flags() {
        let dir = PathBuf::from("/tmp/test_acopy");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "copy".into(),
            ..default_hls(dir)
        });
        assert_eq!(arg_after(&args, "-c:a"), Some("copy"));
        assert!(
            !args_contains(&args, "-b:a"),
            "must not set -b:a when copying audio"
        );
        assert!(
            !args_contains(&args, "-ac"),
            "must not set -ac when copying audio"
        );
    }

    #[test]
    fn hls_subtitle_burn_uses_selected_encoder_and_filter_complex() {
        let dir = PathBuf::from("/tmp/test_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
        // filter_complex with overlay
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(fc.contains("overlay"), "filter_complex: {fc}");
        assert!(
            fc.contains("[0:s:2]"),
            "filter_complex should reference sub stream: {fc}"
        );
        // map [v] output label
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-map" && w[1] == "[v]")
        );
    }

    #[test]
    fn hls_subtitle_burn_cannot_override_video_copy() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(PathBuf::from("/tmp/test_sub_copy"))
        });

        assert_eq!(arg_after(&args, "-c:v"), Some("copy"));
        assert!(!args_contains(&args, "-filter_complex"));
    }

    #[test]
    fn hls_subtitle_burn_with_scale_in_filter_complex() {
        let dir = PathBuf::from("/tmp/test_sub_scale");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(3)),
            max_width: Some(1280),
            max_height: Some(720),
            ..default_hls(dir)
        });

        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(
            fc.contains("scale=1280:720:fast_bilinear"),
            "sub scale: {fc}"
        );
        assert!(fc.contains("min(1280,iw)"), "video scale: {fc}");
        assert!(fc.contains("overlay"), "overlay: {fc}");
    }

    /// Exactly one 8-bit output constraint, after the input and before the muxer.
    fn assert_h264_nvenc_yuv420p(args: &[String]) {
        assert_eq!(arg_after(args, "-c:v"), Some("h264_nvenc"));
        assert_eq!(
            args.iter()
                .filter(|a| *a == "-pix_fmt")
                .count(),
            1,
            "expected exactly one -pix_fmt: {args:?}"
        );
        assert_eq!(arg_after(args, "-pix_fmt"), Some("yuv420p"));
        let i_pos = args
            .iter()
            .position(|a| a == "-i")
            .expect("-i missing");
        let pix_pos = args
            .iter()
            .position(|a| a == "-pix_fmt")
            .expect("-pix_fmt missing");
        let out_pos = args
            .iter()
            .position(|a| a == "-f")
            .expect("-f missing");
        assert!(
            i_pos + 1 < pix_pos && pix_pos < out_pos,
            "-pix_fmt must follow the input and precede the output: {args:?}"
        );
    }

    #[test]
    fn hls_nvenc_hardware_accel() {
        let dir = PathBuf::from("/tmp/test_nvenc");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            enable_tonemapping: false,
            ..default_hls(dir)
        });

        // Input flag before -i
        let hwaccel_pos = args
            .iter()
            .position(|a| a == "-hwaccel")
            .expect("-hwaccel missing");
        let i_pos = args
            .iter()
            .position(|a| a == "-i")
            .expect("-i missing");
        assert!(hwaccel_pos < i_pos);
        assert_eq!(args[hwaccel_pos + 1], "cuda");
        // Unknown range, no scale: the encoder option is the only format constraint.
        assert_h264_nvenc_yuv420p(&args);
        assert!(!args_contains(&args, "-vf"));
        assert!(!args_contains(&args, "-filter_complex"));
    }

    #[test]
    fn hls_nvenc_hdr10_without_tonemap_pins_yuv420p() {
        for bitrate in [None, Some(5_000_000)] {
            let args = build_hls_args(&TranscodeParams {
                video_codec: "libx264".into(),
                accelerator: Box::new(hw_accel::Nvenc),
                source_video_range_type: Some(VideoRangeType::Hdr10),
                enable_tonemapping: false,
                video_bitrate: bitrate,
                ..default_hls(PathBuf::from("/tmp/test_nvenc_hdr_clamp"))
            });
            assert_h264_nvenc_yuv420p(&args);
            assert_eq!(
                arg_after(&args, "-vf"),
                Some(
                    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"
                )
            );
            let expected = bitrate.map(|rate| rate.to_string());
            assert_eq!(arg_after(&args, "-b:v"), expected.as_deref());
        }
    }

    #[test]
    fn hls_nvenc_sw_tonemap_and_subtitle_burn_pin_yuv420p() {
        let tonemap = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            ..default_hls(PathBuf::from("/tmp/test_nvenc_tonemap"))
        });
        assert_h264_nvenc_yuv420p(&tonemap);
        assert_eq!(
            arg_after(&tonemap, "-vf"),
            Some(
                "tonemapx=tonemap=hable:desat=0.0:peak=0.0:t=bt709:m=bt709:p=bt709:format=nv12"
            )
        );

        let burned = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(PathBuf::from("/tmp/test_nvenc_tonemap_sub"))
        });
        assert_h264_nvenc_yuv420p(&burned);
        let fc =
            arg_after(&burned, "-filter_complex").expect("-filter_complex missing");
        assert!(
            fc.contains(
                "tonemapx=tonemap=hable:desat=0.0:peak=0.0:t=bt709:m=bt709:p=bt709:format=yuv420p"
            ),
            "{fc}"
        );
        assert!(fc.contains("]overlay="), "{fc}");
    }

    #[test]
    fn hls_nvenc_stream_copy_omits_pix_fmt() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "copy".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            video_bitrate: Some(4_000_000),
            ..default_hls(PathBuf::from("/tmp/test_nvenc_copy"))
        });
        assert_eq!(arg_after(&args, "-c:v"), Some("copy"));
        assert!(!args_contains(&args, "-pix_fmt"));
    }

    #[test]
    fn videotoolbox_decode_decision_uses_av1_hardware_capability() {
        let vt_no_av1 = hw_accel::VideoToolbox {
            av1_hw_decode: false,
        };
        let vt_av1 = hw_accel::VideoToolbox {
            av1_hw_decode: true,
        };

        // AV1 without hw decode → sw decode
        assert!(vt_no_av1.requires_software_decode(Some("av1"), false));
        // AV1 with hw decode → hw decode ok
        assert!(!vt_av1.requires_software_decode(Some("av1"), false));
        // HDR always forces sw decode regardless of av1 hw cap
        assert!(vt_av1.requires_software_decode(Some("h264"), true));
        // Non-HDR h264 with no av1 cap → hw decode ok
        assert!(!vt_no_av1.requires_software_decode(Some("h264"), false));
    }

    #[test]
    fn hls_videotoolbox_software_decode_keeps_hardware_encode() {
        let dir = PathBuf::from("/tmp/test_videotoolbox_hdr");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "h264".into(),
            source_video_codec: Some("hevc".into()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            accelerator: Box::new(hw_accel::VideoToolbox {
                av1_hw_decode: false,
            }),
            ..default_hls(dir)
        });

        assert!(
            !args
                .iter()
                .any(|arg| arg == "-hwaccel"),
            "HDR input must stay in system memory for CPU tone mapping: {args:?}"
        );
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_videotoolbox"));
    }

    #[test]
    fn hls_vaapi_hardware_accel() {
        let dir = PathBuf::from("/tmp/test_vaapi");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Vaapi {
                device: "/dev/dri/renderD128".into(),
                driver: "iHD".into(),
                opencl: false,
                sw_decode: false,
            }),
            ..default_hls(dir)
        });

        // init_hw_device with driver= instead of legacy -vaapi_device
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-init_hw_device"
                    && w[1].contains("vaapi=va:")
                    && w[1].contains("/dev/dri/renderD128")
                    && w[1].contains("driver=iHD")),
            "expected init_hw_device vaapi with iHD driver, got: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-filter_hw_device" && w[1] == "va"),
            "expected -filter_hw_device va"
        );
        // legacy -vaapi_device must NOT appear
        assert!(
            !args
                .windows(2)
                .any(|w| w[0] == "-vaapi_device")
        );
        // Encoder remapped
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_vaapi"));
    }

    #[test]
    fn hls_vaapi_vpp_tonemap_with_subtitle_falls_back_to_sw_tonemap() {
        // VAAPI has no GPU-resident overlay filter (unlike QSV's overlay_qsv):
        // the CPU `overlay` filter that composites the subtitle outputs plain
        // yuv420p frames, which tonemap_vaapi can't consume (issue #378).
        // Burning a subtitle in on VAAPI must still fall back to software
        // tone mapping instead of silently clamping HDR to SDR metadata with
        // no actual tone map.
        let dir = PathBuf::from("/tmp/test_vaapi_vpp_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Vaapi {
                device: "/dev/dri/renderD128".into(),
                driver: "iHD".into(),
                opencl: false,
                sw_decode: false,
            }),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(
            fc.contains("tonemapx"),
            "must fall back to SW tonemapx when VPP+subtitle on VAAPI: {fc}"
        );
        assert!(
            !fc.contains("tonemap_vaapi"),
            "tonemap_vaapi is incompatible with the CPU overlay's yuv420p output: {fc}"
        );
        assert!(
            fc.contains("overlay"),
            "must still burn the subtitle in: {fc}"
        );
    }

    /// `HdrTreatment::for_source` only routes *tone-mapping* treatments away
    /// from GPU residency for a CPU-overlay burn-in (`SwTonemap`) — an SDR
    /// source burning a subtitle in gets plain `Sdr` treatment, which has
    /// nothing to do with tone mapping. Regression test: `Vaapi::input_args`
    /// requesting real hardware decode must not leak into this path, since
    /// the CPU `overlay` filter that composites the subtitle reads `0:v:0`
    /// directly with no `hwdownload` and cannot consume VAAPI-resident frames.
    #[test]
    fn hls_vaapi_sdr_subtitle_burn_stays_on_cpu() {
        let dir = PathBuf::from("/tmp/test_vaapi_sdr_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi()),
            source_video_range_type: Some(VideoRangeType::Sdr),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_vaapi_sw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(
            fc.contains("]overlay="),
            "CPU overlay compositing the subtitle: {fc}"
        );
    }

    /// Same bug, HDR variant: no tone-mapping toggle enabled means `Clamp`
    /// treatment, which — like `Sdr` — is not `SwTonemap` and so was still
    /// requesting VAAPI-resident hardware decode feeding the CPU overlay.
    #[test]
    fn hls_vaapi_hdr_clamp_subtitle_burn_stays_on_cpu() {
        let dir = PathBuf::from("/tmp/test_vaapi_clamp_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_vaapi_sw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(
            fc.contains("]overlay="),
            "CPU overlay compositing the subtitle: {fc}"
        );
    }

    #[test]
    fn hls_codec_list_defaults_to_h264() {
        let dir = PathBuf::from("/tmp/test_codec_list");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "av1,hevc,vp9,h264".into(),
            ..default_hls(dir)
        });
        assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
    }

    #[test]
    fn hls_vaapi_no_driver_omits_driver_option() {
        let dir = PathBuf::from("/tmp/test_vaapi_amd");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Vaapi {
                device: "/dev/dri/renderD128".into(),
                driver: String::new(), // AMD / unknown: no driver=
                opencl: false,
                sw_decode: false,
            }),
            ..default_hls(dir)
        });

        let init_dev = args
            .windows(2)
            .find(|w| w[0] == "-init_hw_device")
            .expect("init_hw_device missing");
        assert!(
            !init_dev[1].contains("driver="),
            "unexpected driver= in {}",
            init_dev[1]
        );
        assert!(init_dev[1].contains("vaapi=va:"));
    }

    #[test]
    fn hls_qsv_hardware_accel() {
        let dir = PathBuf::from("/tmp/test_qsv");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(hw_accel::Qsv {
                vaapi_device: "/dev/dri/renderD128".into(),
                vaapi_driver: "iHD".into(),
                opencl: false,
                sw_decode: false,
            }),
            ..default_hls(dir)
        });

        // VAAPI device init with iHD driver
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-init_hw_device"
                    && w[1].starts_with("vaapi=va:")
                    && w[1].contains("driver=iHD")),
            "expected VAAPI init with iHD: {args:?}"
        );
        // QSV device derived from VAAPI
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-init_hw_device" && w[1] == "qsv=qs@va"),
            "expected qsv=qs@va init"
        );
        // filter_hw_device points at QSV
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-filter_hw_device" && w[1] == "qs"),
            "expected -filter_hw_device qs"
        );
        // VAAPI hwaccel (not qsv) for decode
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-hwaccel" && w[1] == "vaapi"),
            "expected -hwaccel vaapi"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-hwaccel_output_format" && w[1] == "vaapi"),
            "expected -hwaccel_output_format vaapi"
        );
        // Encoder remapped to QSV
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_qsv"));
        // scale_vaapi in -vf
        let vf = arg_after(&args, "-vf").expect("-vf missing for QSV");
        assert!(
            vf.contains("scale_vaapi"),
            "expected scale_vaapi in vf: {vf}"
        );
        assert!(
            vf.contains("hwmap=derive_device=qsv"),
            "expected hwmap in vf: {vf}"
        );
        assert!(vf.contains("format=qsv"), "expected format=qsv in vf: {vf}");
        assert!(!args_contains(&args, "-pix_fmt"));
    }

    fn qsv() -> hw_accel::Qsv {
        hw_accel::Qsv {
            vaapi_device: "/dev/dri/renderD128".into(),
            vaapi_driver: "iHD".into(),
            opencl: false,
            sw_decode: false,
        }
    }

    fn vaapi() -> hw_accel::Vaapi {
        hw_accel::Vaapi {
            device: "/dev/dri/renderD128".into(),
            driver: "iHD".into(),
            opencl: false,
            sw_decode: false,
        }
    }

    fn sw_decoding<A: Accelerator>(mut accel: A) -> Box<A> {
        assert!(accel.decode_in_software());
        Box::new(accel)
    }

    // #854: a source the GPU can't decode (10-bit H.264) is decoded and
    // scaled on the CPU, then handed to the QSV encoder as NV12. `scale_vaapi`
    // first in the chain can't take CPU frames, so it must not appear.
    #[test]
    fn hls_qsv_software_decode_scales_on_cpu_and_encodes_on_gpu() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            source_video_codec: Some("h264".into()),
            accelerator: sw_decoding(qsv()),
            max_width: Some(1280),
            ..default_hls(PathBuf::from("/tmp/test_qsv_sw_decode"))
        });
        assert_qsv_sw_decode(&args);
        assert!(has_pair(&args, "-filter_hw_device", "qs"), "{args:?}");
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.starts_with("scale='min(1280,iw)'"), "vf: {vf}");
        assert!(vf.ends_with(",format=nv12"), "vf: {vf}");
        assert!(!vf.contains("_vaapi") && !vf.contains("hwmap"), "vf: {vf}");
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_qsv"));
    }

    #[test]
    fn hls_vaapi_software_decode_uploads_cpu_frames_for_the_encoder() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            source_video_codec: Some("h264".into()),
            accelerator: sw_decoding(vaapi()),
            ..default_hls(PathBuf::from("/tmp/test_vaapi_sw_decode"))
        });
        assert!(!has_pair(&args, "-hwaccel", "vaapi"), "{args:?}");
        assert_eq!(arg_after(&args, "-vf"), Some("format=nv12,hwupload"));
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_vaapi"));
    }

    // HEVC Main 10 HDR on a GPU that can't decode it: the VPP tone map needs
    // GPU frames, so tone mapping moves to tonemapx on the CPU.
    #[test]
    fn hls_qsv_software_decode_tone_maps_on_cpu() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            source_video_codec: Some("hevc".into()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            accelerator: sw_decoding(qsv()),
            ..default_hls(PathBuf::from("/tmp/test_qsv_sw_decode_hdr"))
        });
        assert_qsv_sw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("tonemapx"), "vf: {vf}");
        assert!(!vf.contains("_vaapi"), "vf: {vf}");
    }

    #[test]
    fn hls_qsv_software_decode_burns_subtitles_on_cpu() {
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            source_video_codec: Some("h264".into()),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            accelerator: sw_decoding(qsv()),
            ..default_hls(PathBuf::from("/tmp/test_qsv_sw_decode_sub"))
        });
        assert_qsv_sw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(
            !fc.contains("overlay_qsv") && !fc.contains("_vaapi"),
            "{fc}"
        );
        assert!(fc.contains("overlay"), "{fc}");
    }

    #[test]
    fn progressive_qsv_software_decode_scales_on_cpu() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            source_video_codec: Some("h264".into()),
            accelerator: sw_decoding(qsv()),
            max_width: Some(1280),
            ..default_progressive()
        });
        assert_qsv_sw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(!vf.contains("_vaapi"), "vf: {vf}");
        assert!(vf.ends_with("format=nv12"), "vf: {vf}");
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_qsv"));
    }

    #[test]
    fn hls_qsv_vpp_tonemap_without_subtitle_uses_tonemap_vaapi() {
        // Baseline: VPP tonemap without subtitle burn uses tonemap_vaapi in -vf
        // (not SW tonemap), and decode stays hardware end to end.
        let dir = PathBuf::from("/tmp/test_qsv_vpp_nosub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            ..default_hls(dir)
        });

        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(
            vf.contains("tonemap_vaapi"),
            "expected tonemap_vaapi in vf: {vf}"
        );
        assert_p010_into_tonemap(vf);
        assert!(
            !vf.contains("tonemapx"),
            "should not use SW tonemapx when VPP available: {vf}"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-hwaccel_output_format" && w[1] == "vaapi"),
            "decode should stay hardware when VPP tonemap runs uninterrupted"
        );
    }

    fn has_pair(args: &[String], k: &str, v: &str) -> bool {
        args.windows(2)
            .any(|w| w[0] == k && w[1] == v)
    }

    /// `tonemap_vaapi` must be fed the 10-bit surface; an NV12 scale in front
    /// of it produces a solid cyan picture.
    fn assert_p010_into_tonemap(chain: &str) {
        let tm = chain
            .find("tonemap_vaapi")
            .expect("tonemap_vaapi missing");
        let scale = chain[..tm]
            .rfind("scale_vaapi=")
            .expect("scale_vaapi must precede tonemap_vaapi");
        let scale_args = &chain[scale..tm];
        assert!(
            scale_args.contains("format=p010"),
            "scale_vaapi before tonemap_vaapi must output p010: {chain}"
        );
        assert!(
            !scale_args.contains("format=nv12"),
            "8-bit NV12 must not reach tonemap_vaapi: {chain}"
        );
        assert!(
            chain[tm..].contains("tonemap_vaapi=format=nv12"),
            "tone map must still emit NV12 for the encoder: {chain}"
        );
    }

    fn assert_qsv_hw_decode(args: &[String]) {
        assert!(
            has_pair(args, "-hwaccel", "vaapi")
                && has_pair(args, "-hwaccel_output_format", "vaapi"),
            "QSV must hardware-decode when the graph stays on the GPU: {args:?}"
        );
    }

    fn assert_qsv_sw_decode(args: &[String]) {
        assert!(
            !has_pair(args, "-hwaccel_output_format", "vaapi"),
            "QSV must software-decode when the graph runs CPU filters: {args:?}"
        );
        assert!(
            has_pair(args, "-init_hw_device", "qsv=qs@va"),
            "QSV encoder still needs the device chain: {args:?}"
        );
    }

    /// Asserts the GPU-resident overlay graph: subtitle uploaded to QSV,
    /// main branch on VAAPI/QSV surfaces, `overlay_qsv` composite, and no
    /// CPU `overlay`/`format=yuv420p` anywhere.
    fn assert_qsv_gpu_overlay(fc: &str) {
        assert!(
            fc.contains("hwupload=derive_device=qsv"),
            "subtitle must be uploaded to QSV: {fc}"
        );
        assert!(
            fc.contains("scale_vaapi"),
            "main branch must scale on GPU: {fc}"
        );
        assert!(
            fc.contains("derive_device=qsv") && fc.contains(",format=qsv"),
            "main branch must map into QSV memory: {fc}"
        );
        assert!(
            fc.contains("overlay_qsv="),
            "must composite with overlay_qsv: {fc}"
        );
        assert!(
            !fc.contains("]overlay="),
            "CPU overlay must not appear in the GPU graph: {fc}"
        );
        assert!(
            !fc.contains("format=yuv420p") && !fc.contains("tonemapx"),
            "no CPU colour filters in the GPU graph: {fc}"
        );
        let main_end = fc
            .find("[vmain]")
            .expect("main branch label");
        let overlay_at = fc
            .find("overlay_qsv=")
            .unwrap();
        assert!(
            main_end < overlay_at,
            "main-branch colour handling must precede the overlay: {fc}"
        );
    }

    #[test]
    fn hls_qsv_vpp_tonemap_with_subtitle_stays_on_gpu() {
        // Issue #378 originally forced software decode + tonemapx here because
        // tonemap_vaapi cannot consume CPU overlay output. With overlay_qsv the
        // overlay follows the tone map on the GPU, so the whole graph stays
        // hardware-resident.
        let dir = PathBuf::from("/tmp/test_qsv_vpp_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 0.0,
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_qsv_hw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert_qsv_gpu_overlay(fc);
        assert!(fc.contains("tonemap_vaapi"), "expected VPP tone map: {fc}");
        assert_p010_into_tonemap(fc);
        assert!(
            fc.find("tonemap_vaapi")
                .unwrap()
                < fc.find("overlay_qsv")
                    .unwrap(),
            "tone map must run before the overlay: {fc}"
        );
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_qsv"));
    }

    #[test]
    fn hls_qsv_hdr_clamp_with_subtitle_stays_on_gpu() {
        // Both tone-mapping toggles off (the default): HDR is clamped to SDR
        // via a BT.709 relabel on the GPU, and the overlay is overlay_qsv.
        let dir = PathBuf::from("/tmp/test_qsv_clamp_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(5)),
            ..default_hls(dir)
        });

        assert_qsv_hw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert_qsv_gpu_overlay(fc);
        assert!(
            fc.contains("scale_vaapi=format=nv12"),
            "10-bit source must be converted to nv12 on the GPU: {fc}"
        );
        assert!(
            fc.contains(
                "format=qsv,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"
            ),
            "BT.709 relabel must follow the hwmap: {fc}"
        );
        assert!(!fc.contains("tonemap_vaapi"), "no tone map requested: {fc}");
    }

    #[test]
    fn hls_qsv_hdr_clamp_without_subtitle_uses_hw_decode() {
        // The decode gate is shared with the subtitle path: an HDR source with
        // no tone mapping and no burn-in must also stay on the GPU.
        let dir = PathBuf::from("/tmp/test_qsv_clamp_nosub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            max_width: Some(1920),
            max_height: Some(1080),
            ..default_hls(dir)
        });

        assert_qsv_hw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.starts_with("scale_vaapi="), "GPU scale first: {vf}");
        assert!(
            vf.ends_with(
                "hwmap=derive_device=qsv,format=qsv,\
                 setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"
            ),
            "hwmap then BT.709 relabel: {vf}"
        );
        assert_eq!(
            vf.matches("setparams")
                .count(),
            1,
            "setparams must not be prepended a second time: {vf}"
        );
        assert!(
            !vf.contains("format=nv12,") || vf.contains("scale_vaapi"),
            "{vf}"
        );
        assert!(!vf.contains("tonemapx"), "{vf}");
    }

    #[test]
    fn hls_qsv_sw_tonemap_with_subtitle_keeps_cpu_graph() {
        // Explicit software tonemapx is the one remaining CPU path on QSV:
        // software decode, CPU overlay, format=nv12 into the QSV encoder.
        let dir = PathBuf::from("/tmp/test_qsv_sw_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_qsv_sw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(fc.contains("tonemapx"), "explicit SW tone map: {fc}");
        assert!(fc.contains("]overlay="), "CPU overlay: {fc}");
        assert!(fc.contains("format=nv12"), "nv12 into QSV encoder: {fc}");
        assert!(
            !fc.contains("overlay_qsv") && !fc.contains("hwmap"),
            "no GPU filters on CPU frames: {fc}"
        );
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_qsv"));
    }

    #[test]
    fn progressive_qsv_vpp_tonemap_with_subtitle_stays_on_gpu() {
        // Same as the HLS case via the progressive (stdout) path, which has its
        // own copy of the graph construction.
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_progressive()
        });

        assert_qsv_hw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert_qsv_gpu_overlay(fc);
        assert!(fc.contains("tonemap_vaapi"), "expected VPP tone map: {fc}");
        assert_p010_into_tonemap(fc);
    }

    #[test]
    fn hls_qsv_vpp_tonemap_with_resolution_cap_scales_to_p010() {
        let dir = PathBuf::from("/tmp/test_qsv_vpp_cap");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::DoviWithHdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            max_width: Some(1920),
            max_height: Some(1080),
            ..default_hls(dir)
        });

        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("min(1920,iw)"), "cap must be applied: {vf}");
        assert_p010_into_tonemap(vf);
    }

    #[test]
    fn progressive_qsv_vpp_tonemap_without_subtitle_scales_to_p010() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            ..default_progressive()
        });

        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert_p010_into_tonemap(vf);
        assert!(!args_contains(&args, "-pix_fmt"));
    }

    fn qsv_opencl() -> hw_accel::Qsv {
        hw_accel::Qsv {
            opencl: true,
            sw_decode: false,
            ..qsv()
        }
    }

    /// OpenCL tone map on GPU-resident frames: P010 scale, map into OpenCL,
    /// tone map, map back through VAAPI into QSV.
    fn assert_ocl_chain(chain: &str) {
        let map_in = chain
            .find("hwmap=derive_device=opencl:mode=read")
            .expect("must map into OpenCL");
        let scale = chain[..map_in]
            .rfind("scale_vaapi=")
            .expect("scale_vaapi must precede the OpenCL map");
        assert!(
            chain[scale..map_in].contains("format=p010"),
            "OpenCL tone map needs the 10-bit surface: {chain}"
        );
        let tm = chain
            .find("tonemap_opencl=")
            .expect("tonemap_opencl missing");
        assert!(map_in < tm, "{chain}");
        assert!(
            chain[tm..].contains(
                "hwmap=derive_device=qsv:mode=write:reverse=1:extra_hw_frames=16,format=qsv"
            ),
            "must return to QSV memory for the encoder: {chain}"
        );
        assert!(
            !chain.contains("tonemapx") && !chain.contains("tonemap_vaapi"),
            "{chain}"
        );
    }

    #[test]
    fn hls_qsv_tonemapping_uses_opencl_on_gpu() {
        let dir = PathBuf::from("/tmp/test_qsv_ocl");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv_opencl()),
            source_video_range_type: Some(VideoRangeType::DoviWithHdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            tonemapping_peak: 100.0,
            ..default_hls(dir)
        });

        assert_qsv_hw_decode(&args);
        assert!(
            has_pair(&args, "-init_hw_device", "opencl=ocl@va"),
            "{args:?}"
        );
        assert!(has_pair(&args, "-filter_hw_device", "ocl"), "{args:?}");
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert_ocl_chain(vf);
        assert!(vf.contains("tonemap=bt2390:peak=100"), "{vf}");
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_qsv"));
    }

    #[test]
    fn hls_qsv_opencl_tonemap_with_subtitle_stays_on_gpu() {
        let dir = PathBuf::from("/tmp/test_qsv_ocl_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv_opencl()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_qsv_hw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert_qsv_gpu_overlay(fc);
        assert_ocl_chain(fc);
        assert!(
            fc.find("tonemap_opencl")
                .unwrap()
                < fc.find("overlay_qsv")
                    .unwrap(),
            "tone map must run before the overlay: {fc}"
        );
    }

    #[test]
    fn progressive_qsv_tonemapping_uses_opencl_on_gpu() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv_opencl()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            ..default_progressive()
        });

        assert_qsv_hw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert_ocl_chain(vf);
    }

    #[test]
    fn hls_qsv_tonemapping_without_opencl_falls_back_to_tonemapx() {
        let dir = PathBuf::from("/tmp/test_qsv_no_ocl");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            ..default_hls(dir)
        });

        assert_qsv_sw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("tonemapx"), "{vf}");
        assert!(!vf.contains("tonemap_opencl"), "{vf}");
    }

    fn assert_vaapi_hw_decode(args: &[String]) {
        assert!(
            has_pair(args, "-hwaccel", "vaapi")
                && has_pair(args, "-hwaccel_output_format", "vaapi"),
            "VAAPI must hardware-decode when the graph stays on the GPU: {args:?}"
        );
    }

    fn assert_vaapi_sw_decode(args: &[String]) {
        assert!(
            !has_pair(args, "-hwaccel_output_format", "vaapi"),
            "VAAPI must software-decode when the graph runs CPU filters: {args:?}"
        );
        assert!(
            has_pair(args, "-filter_hw_device", "va"),
            "VAAPI encoder still needs the device chain: {args:?}"
        );
    }

    fn vaapi_opencl() -> hw_accel::Vaapi {
        hw_accel::Vaapi {
            opencl: true,
            sw_decode: false,
            ..vaapi()
        }
    }

    /// Like `assert_ocl_chain`, but for plain VAAPI: the reverse map lands
    /// directly back in VAAPI memory (no QSV re-hop — the encoder is already
    /// native VAAPI).
    fn assert_vaapi_ocl_chain(chain: &str) {
        let map_in = chain
            .find("hwmap=derive_device=opencl:mode=read")
            .expect("must map into OpenCL");
        let scale = chain[..map_in]
            .rfind("scale_vaapi=")
            .expect("scale_vaapi must precede the OpenCL map");
        assert!(
            chain[scale..map_in].contains("format=p010"),
            "OpenCL tone map needs the 10-bit surface: {chain}"
        );
        let tm = chain
            .find("tonemap_opencl=")
            .expect("tonemap_opencl missing");
        assert!(map_in < tm, "{chain}");
        assert!(
            chain[tm..].contains(
                "hwmap=derive_device=vaapi:mode=write:reverse=1,format=vaapi"
            ),
            "must return to VAAPI memory for the encoder: {chain}"
        );
        assert!(
            !chain.contains("tonemapx") && !chain.contains("tonemap_vaapi"),
            "{chain}"
        );
    }

    #[test]
    fn hls_vaapi_vpp_tonemap_without_subtitle_scales_to_p010() {
        let dir = PathBuf::from("/tmp/test_vaapi_vpp_nosub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            ..default_hls(dir)
        });

        assert_vaapi_hw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("tonemap_vaapi"), "expected VPP tone map: {vf}");
        assert_p010_into_tonemap(vf);
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_vaapi"));
    }

    #[test]
    fn hls_vaapi_tonemapping_uses_opencl_on_gpu() {
        let dir = PathBuf::from("/tmp/test_vaapi_ocl");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi_opencl()),
            source_video_range_type: Some(VideoRangeType::DoviWithHdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            tonemapping_peak: 100.0,
            ..default_hls(dir)
        });

        assert_vaapi_hw_decode(&args);
        assert!(
            has_pair(&args, "-init_hw_device", "opencl=ocl@va"),
            "{args:?}"
        );
        assert!(has_pair(&args, "-filter_hw_device", "ocl"), "{args:?}");
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert_vaapi_ocl_chain(vf);
        assert!(vf.contains("tonemap=bt2390:peak=100"), "{vf}");
        assert_eq!(arg_after(&args, "-c:v"), Some("h264_vaapi"));
    }

    #[test]
    fn hls_vaapi_opencl_tonemap_with_subtitle_falls_back_to_sw_tonemap() {
        // VAAPI has no GPU-resident overlay, so unlike QSV a burn-in still
        // blocks OpenCL tone mapping (see `vaapi_tone_mapping_runs_on_opencl_when_available`
        // in hw_accel.rs) and falls back to software tone mapping + CPU overlay.
        let dir = PathBuf::from("/tmp/test_vaapi_ocl_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi_opencl()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(fc.contains("tonemapx"), "{fc}");
        assert!(!fc.contains("tonemap_opencl"), "{fc}");
        assert!(fc.contains("]overlay="), "CPU overlay: {fc}");
    }

    #[test]
    fn progressive_vaapi_tonemapping_uses_opencl_on_gpu() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi_opencl()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            ..default_progressive()
        });

        assert_vaapi_hw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert_vaapi_ocl_chain(vf);
        assert!(!args_contains(&args, "-pix_fmt"));
    }

    #[test]
    fn hls_vaapi_tonemapping_without_opencl_falls_back_to_tonemapx() {
        let dir = PathBuf::from("/tmp/test_vaapi_no_ocl");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "bt2390".into(),
            ..default_hls(dir)
        });

        assert_vaapi_sw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(vf.contains("tonemapx"), "{vf}");
        assert!(!vf.contains("tonemap_opencl"), "{vf}");
    }

    #[test]
    fn hls_vaapi_sdr_uses_hw_decode_with_no_extra_hop() {
        // Plain SDR VAAPI transcode: real GPU decode + scale, no VPP/OpenCL/
        // clamp suffix needed since a native h264_vaapi encoder consumes
        // VAAPI-format frames directly (unlike QSV, which always needs a
        // final hwmap into QSV memory).
        let dir = PathBuf::from("/tmp/test_vaapi_sdr");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(vaapi()),
            ..default_hls(dir)
        });

        assert_vaapi_hw_decode(&args);
        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert_eq!(vf, "scale_vaapi=format=nv12:extra_hw_frames=24");
        assert!(!args_contains(&args, "-pix_fmt"));
    }

    #[test]
    fn hls_qsv_hdr_clamp_keeps_nv12_scale() {
        // No tone map: the relabel path truncates to 8-bit on purpose.
        let dir = PathBuf::from("/tmp/test_qsv_clamp_nv12");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            ..default_hls(dir)
        });

        let vf = arg_after(&args, "-vf").expect("-vf missing");
        assert!(
            vf.contains("scale_vaapi=format=nv12"),
            "clamp stays NV12: {vf}"
        );
        assert!(!vf.contains("tonemap_vaapi"), "clamp has no tone map: {vf}");
    }

    #[test]
    fn progressive_qsv_hdr_clamp_with_subtitle_stays_on_gpu() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_progressive()
        });

        assert_qsv_hw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert_qsv_gpu_overlay(fc);
        assert!(fc.contains("setparams=color_primaries=bt709"), "{fc}");
    }

    #[test]
    fn progressive_qsv_sw_tonemap_with_subtitle_keeps_cpu_graph() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_progressive()
        });

        assert_qsv_sw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(fc.contains("tonemapx") && fc.contains("]overlay="), "{fc}");
        assert!(!fc.contains("overlay_qsv"), "{fc}");
    }

    #[test]
    fn hls_qsv_sdr_subtitle_overlay_unchanged() {
        // SDR + burn-in on QSV: the pre-existing overlay_qsv graph, no colour
        // handling at all.
        let dir = PathBuf::from("/tmp/test_qsv_sdr_sub");
        let args = build_hls_args(&TranscodeParams {
            video_codec: "libx264".into(),
            accelerator: Box::new(qsv()),
            source_video_range_type: Some(VideoRangeType::Sdr),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_hls(dir)
        });

        assert_qsv_hw_decode(&args);
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert_qsv_gpu_overlay(fc);
        assert!(
            !fc.contains("setparams") && !fc.contains("tonemap"),
            "SDR needs no colour handling: {fc}"
        );
    }

    #[test]
    fn progressive_basic_copy() {
        let args = build_progressive_args(&default_progressive());

        assert_eq!(arg_after(&args, "-c:v"), Some("copy"));
        assert_eq!(arg_after(&args, "-c:a"), Some("aac"));
        // Copy into mp4 is promoted to matroska to avoid bsf issues
        assert_eq!(arg_after(&args, "-f"), Some("matroska"));
        assert!(args.last() == Some(&"pipe:1".to_string()));
    }

    #[test]
    fn progressive_mp4_transcode_uses_mp4_format() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-f"), Some("mp4"));
        assert!(args_contains(&args, "-movflags"));
    }

    #[test]
    fn progressive_mp4_includes_progress_flag() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-progress"), Some("pipe:2"));
    }

    #[test]
    fn progressive_progress_parses_ffmpeg_out_time_and_fps() {
        let runtime_ticks = 600_i64 * 10_000_000;
        let start_time_ticks = 60_i64 * 10_000_000;
        let progress = ProgressiveProgress::new(
            runtime_ticks,
            start_time_ticks,
            "mp4",
            Some(4_192_000),
            Some(1920),
            Some(1080),
            Some(2),
            None,
        );

        assert_eq!(progress.completion_percentage(), None);
        assert_eq!(progress.framerate(), None);

        // N/A and negative values are ignored.
        progress.update_from_progress_line("out_time_us=N/A");
        progress.update_from_progress_line("out_time_us=-500");
        progress.update_from_progress_line("fps=0.00");
        assert_eq!(progress.completion_percentage(), None);
        assert_eq!(progress.framerate(), None);

        // 240s transcoded from 60s offset => 300s / 600s = 50%.
        progress.update_from_progress_line("out_time_us=240000000");
        progress.update_from_progress_line("fps=48.50");
        assert_eq!(progress.completion_percentage(), Some(50.0));
        assert_eq!(progress.framerate(), Some(48.5));

        // Values past runtime clamp to 100.0.
        progress.update_from_progress_line("out_time_us=900000000");
        assert_eq!(progress.completion_percentage(), Some(100.0));

        // progress=end alone must NOT force 100% (FFmpeg emits it on EPIPE/error);
        // only mark_completed() (invoked on exit 0) marks completion.
        let ended = ProgressiveProgress::new(
            runtime_ticks,
            0,
            "mp4",
            None,
            None,
            None,
            None,
            None,
        );
        ended.update_from_progress_line("out_time_us=120000000");
        ended.update_from_progress_line("progress=end");
        assert_eq!(ended.completion_percentage(), Some(20.0));
        ended.mark_completed();
        assert_eq!(ended.completion_percentage(), Some(100.0));

        // out_time_ms fallback updates across multiple blocks until out_time_us is seen.
        let ms_fallback = ProgressiveProgress::new(
            runtime_ticks,
            0,
            "mp4",
            None,
            None,
            None,
            None,
            None,
        );
        ms_fallback.update_from_progress_line("out_time_ms=60000000");
        assert_eq!(ms_fallback.completion_percentage(), Some(10.0));
        ms_fallback.update_from_progress_line("out_time_ms=180000000");
        assert_eq!(ms_fallback.completion_percentage(), Some(30.0));
        // Once out_time_us is observed, stale out_time_ms lines no longer overwrite it.
        ms_fallback.update_from_progress_line("out_time_us=300000000");
        ms_fallback.update_from_progress_line("out_time_ms=180000000");
        assert_eq!(ms_fallback.completion_percentage(), Some(50.0));
    }

    #[test]
    fn progressive_ts_container() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            container: "ts".into(),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-f"), Some("mpegts"));
    }

    #[test]
    fn progressive_mp4_transcode_uses_time_based_keyframes_and_flushes_packets() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            source_frame_rate: Some(60.0),
            ..default_progressive()
        });
        assert_eq!(
            arg_after(&args, "-force_key_frames:0"),
            Some("expr:gte(t,n_forced*2)")
        );
        assert_eq!(arg_after(&args, "-sc_threshold:v:0"), Some("0"));
        assert_eq!(arg_after(&args, "-g"), None);
        assert_eq!(arg_after(&args, "-g:v:0"), None);
        assert_eq!(
            arg_after(&args, "-movflags"),
            Some("frag_keyframe+empty_moov+default_base_moof")
        );
        assert_eq!(arg_after(&args, "-flush_packets"), Some("1"));

        // Encoders that ignore forced keyframes size their GOP from source_frame_rate.
        let qsv_24 = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            accelerator: Box::new(qsv()),
            source_frame_rate: Some(23.976),
            ..default_progressive()
        });
        assert_eq!(arg_after(&qsv_24, "-g:v:0"), Some("48"));
        assert_eq!(arg_after(&qsv_24, "-keyint_min:v:0"), Some("48"));
        assert_eq!(arg_after(&qsv_24, "-force_key_frames:0"), None);
        assert_eq!(arg_after(&qsv_24, "-flush_packets"), Some("1"));

        let qsv_60 = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            accelerator: Box::new(qsv()),
            source_frame_rate: Some(60.0),
            ..default_progressive()
        });
        assert_eq!(arg_after(&qsv_60, "-g:v:0"), Some("120"));
        assert_eq!(arg_after(&qsv_60, "-keyint_min:v:0"), Some("120"));
        assert_eq!(arg_after(&qsv_60, "-force_key_frames:0"), None);
        assert_eq!(arg_after(&qsv_60, "-flush_packets"), Some("1"));

        let qsv_no_fps = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            accelerator: Box::new(qsv()),
            source_frame_rate: None,
            ..default_progressive()
        });
        assert_eq!(arg_after(&qsv_no_fps, "-g:v:0"), None);
        assert_eq!(arg_after(&qsv_no_fps, "-keyint_min:v:0"), None);
        assert_eq!(arg_after(&qsv_no_fps, "-force_key_frames:0"), None);
        assert_eq!(
            arg_after(&qsv_no_fps, "-movflags"),
            Some("frag_keyframe+empty_moov+default_base_moof")
        );
        assert_eq!(arg_after(&qsv_no_fps, "-flush_packets"), Some("1"));

        // Stream-copy MP4 promotes to Matroska and must not emit keyframe or fMP4 flags.
        let copy_args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "copy".into(),
            container: "mp4".into(),
            source_frame_rate: Some(60.0),
            ..default_progressive()
        });
        assert_eq!(arg_after(&copy_args, "-f"), Some("matroska"));
        assert_eq!(arg_after(&copy_args, "-force_key_frames:0"), None);
        assert_eq!(arg_after(&copy_args, "-sc_threshold:v:0"), None);
        assert_eq!(arg_after(&copy_args, "-g"), None);
        assert_eq!(arg_after(&copy_args, "-g:v:0"), None);
        assert_eq!(arg_after(&copy_args, "-keyint_min:v:0"), None);
        assert_eq!(arg_after(&copy_args, "-movflags"), None);
        assert_eq!(arg_after(&copy_args, "-flush_packets"), None);

        // Non-MP4 progressive transcodes must not emit MP4 keyframe or fMP4 flags.
        let mkv_args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mkv".into(),
            source_frame_rate: Some(60.0),
            ..default_progressive()
        });
        assert_eq!(arg_after(&mkv_args, "-force_key_frames:0"), None);
        assert_eq!(arg_after(&mkv_args, "-sc_threshold:v:0"), None);
        assert_eq!(arg_after(&mkv_args, "-g"), None);
        assert_eq!(arg_after(&mkv_args, "-g:v:0"), None);
        assert_eq!(arg_after(&mkv_args, "-keyint_min:v:0"), None);
        assert_eq!(arg_after(&mkv_args, "-movflags"), None);
        assert_eq!(arg_after(&mkv_args, "-flush_packets"), None);
    }

    #[test]
    fn progressive_seek_before_input() {
        let ticks: i64 = 60i64
            .to_ticks(TickUnit::Seconds)
            .unwrap();
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            start_time_ticks: Some(ticks),
            ..default_progressive()
        });
        let ss_pos = args
            .iter()
            .position(|a| a == "-ss")
            .expect("-ss missing");
        let i_pos = args
            .iter()
            .position(|a| a == "-i")
            .expect("-i missing");
        assert!(ss_pos < i_pos);
        assert_eq!(args[ss_pos + 1], "60.000000");
    }

    #[test]
    fn progressive_hevc_copy_adds_hvc1_tag() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            source_video_codec: Some("hevc".into()),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-tag:v"), Some("hvc1"));
    }

    #[test]
    fn progressive_nvenc_remaps_encoder() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            source_video_range_type: Some(VideoRangeType::Sdr),
            enable_tonemapping: false,
            ..default_progressive()
        });
        assert_h264_nvenc_yuv420p(&args);
        assert!(!args_contains(&args, "-vf"));
        assert!(!args_contains(&args, "-filter_complex"));
    }

    #[test]
    fn progressive_nvenc_hdr10_without_tonemap_pins_yuv420p() {
        for bitrate in [None, Some(5_000_000)] {
            let args = build_progressive_args(&ProgressiveTranscodeParams {
                video_codec: "libx264".into(),
                container: "mp4".into(),
                accelerator: Box::new(hw_accel::Nvenc),
                source_video_range_type: Some(VideoRangeType::Hdr10),
                enable_tonemapping: false,
                video_bitrate: bitrate,
                ..default_progressive()
            });
            assert_h264_nvenc_yuv420p(&args);
            assert_eq!(
                arg_after(&args, "-vf"),
                Some(
                    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"
                )
            );
            let expected = bitrate.map(|rate| rate.to_string());
            assert_eq!(arg_after(&args, "-b:v"), expected.as_deref());
        }
    }

    #[test]
    fn progressive_nvenc_sw_tonemap_and_subtitle_burn_pin_yuv420p() {
        let tonemap = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            ..default_progressive()
        });
        assert_h264_nvenc_yuv420p(&tonemap);
        assert_eq!(
            arg_after(&tonemap, "-vf"),
            Some(
                "tonemapx=tonemap=hable:desat=0.0:peak=0.0:t=bt709:m=bt709:p=bt709:format=nv12"
            )
        );

        let burned = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            container: "mp4".into(),
            accelerator: Box::new(hw_accel::Nvenc),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_tonemapping: true,
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_progressive()
        });
        assert_h264_nvenc_yuv420p(&burned);
        let fc =
            arg_after(&burned, "-filter_complex").expect("-filter_complex missing");
        assert!(
            fc.contains(
                "tonemapx=tonemap=hable:desat=0.0:peak=0.0:t=bt709:m=bt709:p=bt709:format=yuv420p"
            ),
            "{fc}"
        );
        assert!(fc.contains("]overlay="), "{fc}");
    }

    #[test]
    fn progressive_nvenc_stream_copy_omits_pix_fmt() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            accelerator: Box::new(hw_accel::Nvenc),
            video_bitrate: Some(4_000_000),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-c:v"), Some("copy"));
        assert!(!args_contains(&args, "-pix_fmt"));
    }

    #[test]
    fn progressive_subtitle_burn_filter_complex() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(1)),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
        let fc = arg_after(&args, "-filter_complex").expect("-filter_complex missing");
        assert!(fc.contains("overlay"), "fc: {fc}");
    }

    #[test]
    fn progressive_subtitle_burn_cannot_override_video_copy() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "copy".into(),
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(1)),
            ..default_progressive()
        });

        assert_eq!(arg_after(&args, "-c:v"), Some("copy"));
        assert!(!args_contains(&args, "-filter_complex"));
    }

    #[test]
    fn progressive_video_filter_keeps_selected_audio_track() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            max_width: Some(1280),
            audio_track: Some(InputTrack::nth_audio(1)),
            ..default_progressive()
        });

        assert!(args_contains(&args, "-vf"));
        assert_eq!(mapped_streams(&args), ["0:v:0?", "0:a:1"]);
    }

    #[test]
    fn progressive_text_subtitle_is_not_mapped_into_output() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            video_codec: "libx264".into(),
            max_width: Some(1280),
            audio_track: Some(InputTrack::nth_audio(1)),
            subtitle_track: Some(InputTrack::nth_subtitle(2)),
            ..default_progressive()
        });

        assert_eq!(mapped_streams(&args), ["0:v:0?", "0:a:1"]);
    }

    #[test]
    fn progressive_audio_channels_and_bitrate() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            audio_codec: "aac".into(),
            audio_bitrate: Some(256_000),
            audio_channels: Some(6),
            ..default_progressive()
        });
        assert_eq!(arg_after(&args, "-b:a"), Some("256000"));
        assert_eq!(arg_after(&args, "-ac"), Some("6"));
    }

    #[test]
    fn progressive_reconnect_flags_present() {
        let args = build_progressive_args(&default_progressive());
        assert!(args_contains(&args, "-reconnect"));
        assert!(args_contains(&args, "-reconnect_streamed"));
        assert!(args_contains(&args, "-reconnect_delay_max"));
        assert!(!args_contains(&args, "-reconnect_at_eof"));
    }

    #[test]
    fn ffmpeg_http_input_args_depend_on_protocol_and_container() {
        for url in [
            "http://127.0.0.1:8080/torrents/1/stream/0",
            "https://cdn.example.com/video.mkv",
        ] {
            assert!(
                !ffmpeg_http_input_args(url).is_empty(),
                "expected reconnect args for {url}"
            );
            assert!(
                !ffmpeg_http_input_args(url).contains(&"-http_persistent"),
                "-http_persistent is an HLS-demuxer-only option, rejected for {url}"
            );
        }
        for url in [
            "/media/tv/show/episode.mkv",
            r"C:\media\tv\show\episode.mkv",
            r"\\server\media\show\episode.mkv",
            "file:///media/tv/show/episode.mkv",
            "rtsp://camera.example.com/live",
        ] {
            assert!(
                ffmpeg_http_input_args(url).is_empty(),
                "expected no reconnect args for {url}"
            );
        }

        let hls = ffmpeg_http_input_args(
            "https://relay.example/api/manifest?url=https%3A%2F%2Forigin.example%2Flive.m3u8",
        );
        assert_eq!(hls, ["-http_persistent", "0"]);

        // A generic relay endpoint is not necessarily HLS. DASH inputs still
        // need the normal reconnect options.
        let dash = ffmpeg_http_input_args(
            "https://relay.example/hls?url=https%3A%2F%2Forigin.example%2Flive.mpd",
        );
        assert!(dash.contains(&"-reconnect"));
    }

    /// Dispatcharr's channel URL redirects to its playlist, so only the probe
    /// says the input is HLS.
    #[test]
    fn an_input_probed_as_hls_gets_the_hls_input_options_whatever_its_url() {
        let input_url =
            "http://100.66.144.82:9191/proxy/ts/stream/abc?output_format=hls";
        let hls = build_hls_args(&TranscodeParams {
            input_url: input_url.into(),
            input_is_hls: true,
            ..default_hls(PathBuf::from("/tmp/test_session"))
        });
        assert_eq!(arg_after(&hls, "-http_persistent"), Some("0"));
        assert_eq!(arg_after(&hls, "-allowed_extensions"), Some("ALL"));
        assert!(!args_contains(&hls, "-reconnect_streamed"));

        let progressive = build_progressive_args(&ProgressiveTranscodeParams {
            input_url: input_url.into(),
            input_is_hls: true,
            ..default_progressive()
        });
        assert_eq!(arg_after(&progressive, "-http_persistent"), Some("0"));
        assert!(!args_contains(&progressive, "-reconnect_streamed"));

        let unprobed = build_hls_args(&TranscodeParams {
            input_url: input_url.into(),
            ..default_hls(PathBuf::from("/tmp/test_session"))
        });
        assert!(args_contains(&unprobed, "-reconnect_streamed"));
    }

    #[test]
    fn progressive_local_input_omits_reconnect_flags() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            input_url: "/media/tv/show/episode.mkv".into(),
            ..default_progressive()
        });
        assert!(!args_contains(&args, "-reconnect"));
        assert!(!args_contains(&args, "-reconnect_at_eof"));
        assert!(!args_contains(&args, "-reconnect_streamed"));
        assert!(!args_contains(&args, "-reconnect_delay_max"));
    }

    #[test]
    fn hls_http_input_gets_reconnect_flags() {
        let args = build_hls_args(&default_hls(PathBuf::from("/tmp/test_session")));
        assert!(args_contains(&args, "-reconnect"));
        assert!(args_contains(&args, "-reconnect_streamed"));
        assert!(args_contains(&args, "-reconnect_delay_max"));
        assert!(!args_contains(&args, "-reconnect_at_eof"));
    }

    #[test]
    fn hls_local_input_omits_reconnect_flags() {
        let args = build_hls_args(&TranscodeParams {
            input_url: "/media/tv/show/episode.mkv".into(),
            ..default_hls(PathBuf::from("/tmp/test_session"))
        });
        assert!(!args_contains(&args, "-reconnect"));
        assert!(!args_contains(&args, "-reconnect_at_eof"));
        assert!(!args_contains(&args, "-reconnect_streamed"));
        assert!(!args_contains(&args, "-reconnect_delay_max"));
    }

    #[test]
    fn hls_loudnorm_added_when_transcoding_audio() {
        let dir = PathBuf::from("/tmp/test_session");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "aac".into(),
            normalize_audio_loudness: true,
            ..default_hls(dir)
        });
        assert!(args_contains(&args, "loudnorm=I=-14:TP=-1:LRA=11"));
    }

    #[test]
    fn hls_loudnorm_absent_when_disabled() {
        let dir = PathBuf::from("/tmp/test_session");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "aac".into(),
            normalize_audio_loudness: false,
            ..default_hls(dir)
        });
        assert!(!args_contains(&args, "loudnorm=I=-14:TP=-1:LRA=11"));
    }

    #[test]
    fn hls_loudnorm_absent_when_audio_copy() {
        let dir = PathBuf::from("/tmp/test_session");
        let args = build_hls_args(&TranscodeParams {
            audio_codec: "copy".into(),
            normalize_audio_loudness: true,
            ..default_hls(dir)
        });
        assert!(!args_contains(&args, "loudnorm=I=-14:TP=-1:LRA=11"));
    }

    #[test]
    fn progressive_loudnorm_added_when_transcoding_audio() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            audio_codec: "aac".into(),
            normalize_audio_loudness: true,
            ..default_progressive()
        });
        assert!(args_contains(&args, "loudnorm=I=-14:TP=-1:LRA=11"));
    }

    #[test]
    fn progressive_loudnorm_absent_when_disabled() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            audio_codec: "aac".into(),
            normalize_audio_loudness: false,
            ..default_progressive()
        });
        assert!(!args_contains(&args, "loudnorm=I=-14:TP=-1:LRA=11"));
    }

    #[test]
    fn progressive_loudnorm_absent_when_audio_copy() {
        let args = build_progressive_args(&ProgressiveTranscodeParams {
            audio_codec: "copy".into(),
            normalize_audio_loudness: true,
            ..default_progressive()
        });
        assert!(!args_contains(&args, "loudnorm=I=-14:TP=-1:LRA=11"));
    }

    /// Manual debug tool — prints the real ffmpeg command line(s) for the
    /// issue #520 repro (4K HEVC Main10 HDR10 + PGS subtitle burn on QSV) so
    /// they can be copy-pasted and run by hand against real Arc/QSV hardware,
    /// without needing a live server request or a device profile to hit this
    /// code path. Override via env vars; defaults match the issue report.
    ///
    /// cargo test -p remux-server --lib print_qsv_hdr_subtitle_ffmpeg_cmd -- --ignored --nocapture
    #[test]
    #[ignore = "manual debug tool — prints an ffmpeg command line to run by hand"]
    fn print_qsv_hdr_subtitle_ffmpeg_cmd() {
        let input = std::env::var("FFMPEG_TEST_INPUT")
            .unwrap_or_else(|_| "/path/to/source.mkv".to_string());
        let output_dir = std::env::var("FFMPEG_TEST_OUTPUT_DIR")
            .unwrap_or_else(|_| "/tmp/qsv_hdr_sub_test".to_string());
        let sub_index: usize = std::env::var("FFMPEG_TEST_SUB_INDEX")
            .ok()
            .and_then(|s| {
                s.parse()
                    .ok()
            })
            .unwrap_or(3);
        let vaapi_device = std::env::var("FFMPEG_TEST_VAAPI_DEVICE")
            .unwrap_or_else(|_| "/dev/dri/renderD128".to_string());
        let vaapi_driver = std::env::var("FFMPEG_TEST_VAAPI_DRIVER")
            .unwrap_or_else(|_| "iHD".to_string());

        let qsv_accel = || {
            Box::new(hw_accel::Qsv {
                vaapi_device: vaapi_device.clone(),
                vaapi_driver: vaapi_driver.clone(),
                opencl: false,
                sw_decode: false,
            }) as Box<dyn Accelerator>
        };

        let hls_args = build_hls_args(&TranscodeParams {
            input_url: input.clone(),
            output_dir: PathBuf::from(&output_dir),
            video_codec: "libx264".into(),
            audio_codec: "aac".into(),
            accelerator: qsv_accel(),
            source_video_codec: Some("hevc".into()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 100.0,
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(sub_index)),
            ..default_hls(PathBuf::from(&output_dir))
        });

        let progressive_args = build_progressive_args(&ProgressiveTranscodeParams {
            input_url: input,
            container: "mp4".into(),
            video_codec: "libx264".into(),
            audio_codec: "aac".into(),
            accelerator: qsv_accel(),
            source_video_codec: Some("hevc".into()),
            source_video_range_type: Some(VideoRangeType::Hdr10),
            enable_vpp_tonemapping: true,
            tonemapping_algorithm: "hable".into(),
            tonemapping_desat: 0.0,
            tonemapping_peak: 100.0,
            burn_subtitle: true,
            subtitle_track: Some(InputTrack::nth_subtitle(sub_index)),
            ..default_progressive()
        });

        println!("\n=== HLS (writes segments under {output_dir}) ===");
        println!("mkdir -p {output_dir} && ffmpeg {}", hls_args.join(" "));

        println!("\n=== Progressive (pipes to stdout, redirect to a file) ===");
        println!(
            "ffmpeg {} > /tmp/qsv_hdr_sub_test.mp4",
            progressive_args.join(" ")
        );

        println!(
            "\nOverride with FFMPEG_TEST_INPUT / FFMPEG_TEST_OUTPUT_DIR / \
             FFMPEG_TEST_SUB_INDEX / FFMPEG_TEST_VAAPI_DEVICE / FFMPEG_TEST_VAAPI_DRIVER"
        );
    }
}
