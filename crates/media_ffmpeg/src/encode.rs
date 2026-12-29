//! Encoding: H.264 / HEVC on the GPU's media engine — whichever this
//! machine has (see [`video_encoders`]) — ProRes (Proxy to 4444) through
//! FFmpeg's own (LGPL) encoder, AAC audio, into MP4 or MOV.
//!
//! Video arrives as display-encoded RGBA — 16 bits per channel from export,
//! 8 from elsewhere — and leaves as YCbCr at the codec's depth (10-bit for
//! ProRes and, where the encoder can, HEVC): Rec.709, or Rec.2020 with HLG or
//! PQ for HDR (never at 8 bits), tagged as what it is. PQ files also say how
//! bright they get, measured from the frames as they pass.

use std::ffi::{c_int, CStr, CString};
use std::ptr;

use ve_ports::*;

use crate::{err, shared_device, sys};

const EAGAIN: c_int = -(sys::EAGAIN as c_int);
const EOF: c_int = -((b'E' as c_int) | (b'O' as c_int) << 8 | (b'F' as c_int) << 16 | (b' ' as c_int) << 24);

struct Stream {
    ctx: *mut sys::AVCodecContext,
    st: *mut sys::AVStream,
    /// For encoders that take frames in GPU memory (VA-API, Vulkan): the
    /// pool frames are uploaded into. Null otherwise.
    hw_frames: *mut sys::AVBufferRef,
    /// The format frames are converted to in memory (before any upload).
    sw_pix: sys::AVPixelFormat,
}

/// Pixel formats to offer encoder `name`, deepest first: ProRes is 10-bit
/// 4:2:2 (4:4:4 for ProRes 4444); HEVC is 10-bit (Main 10) where the encoder
/// can, else 8-bit; H.264 is 8-bit (10-bit H.264 is rarely supported by
/// hardware or players).
fn pixel_formats(name: &str, profile: Option<&str>, hdr: bool) -> &'static [sys::AVPixelFormat] {
    use sys::AVPixelFormat::*;
    // HDR in 8 bits would be nothing but bands.
    if hdr && name.starts_with("hevc") {
        &[AV_PIX_FMT_P010LE]
    } else if hdr && name != "prores_ks" {
        &[]
    } else if name == "prores_ks" && profile.is_some_and(|p| p.starts_with("4444")) {
        &[AV_PIX_FMT_YUV444P10LE]
    } else if name == "prores_ks" {
        &[AV_PIX_FMT_YUV422P10LE]
    } else if name == "mpeg4" {
        &[AV_PIX_FMT_YUV420P]
    } else if name.starts_with("hevc") {
        &[AV_PIX_FMT_P010LE, AV_PIX_FMT_NV12]
    } else {
        &[AV_PIX_FMT_NV12]
    }
}

/// An encoder to try: FFmpeg name, the device type it needs frames uploaded
/// to (if any), and private options.
type Candidate = (&'static str, Option<sys::AVHWDeviceType>, &'static [(&'static str, &'static str)]);

/// Encoders for `codec`, best first. The first that this FFmpeg build has
/// and that opens on this machine is used, so one list serves Apple
/// (VideoToolbox), NVIDIA (NVENC), AMD (AMF, or Media Foundation on
/// Windows), Intel (QSV, Media Foundation) and Linux (VA-API, Vulkan Video)
/// — integrated or discrete GPU alike — and Windows' software encoder last.
/// All LGPL-compatible.
fn video_encoders(codec: &str) -> &'static [Candidate] {
    use sys::AVHWDeviceType::{AV_HWDEVICE_TYPE_VAAPI as VAAPI, AV_HWDEVICE_TYPE_VULKAN as VULKAN};
    const MF_HW: &[(&str, &str)] = &[("hw_encoding", "1")];
    match codec {
        "hevc" => &[
            ("hevc_videotoolbox", None, &[]),
            ("hevc_nvenc", None, &[]),
            ("hevc_amf", None, &[]),
            ("hevc_qsv", None, &[]),
            ("hevc_mf", None, MF_HW),
            ("hevc_vaapi", Some(VAAPI), &[]),
            ("hevc_vulkan", Some(VULKAN), &[]),
            // Windows' own software encoder (with the HEVC extension).
            ("hevc_mf", None, &[]),
        ],
        "prores" => &[("prores_ks", None, &[("profile", "hq")])],
        // FFmpeg's own MPEG-4 Part 2: in every build, light to decode (proxies
        // where no H.264 encoder exists).
        "mpeg4" => &[("mpeg4", None, &[])],
        _ => &[
            ("h264_videotoolbox", None, &[]),
            ("h264_nvenc", None, &[]),
            ("h264_amf", None, &[]),
            ("h264_qsv", None, &[]),
            ("h264_mf", None, MF_HW),
            ("h264_vaapi", Some(VAAPI), &[]),
            ("h264_vulkan", Some(VULKAN), &[]),
            // Windows' own software encoder: machines with no GPU encoder.
            ("h264_mf", None, &[]),
        ],
    }
}

/// Primaries, transfer and matrix, as FFmpeg names them.
type Tags = (sys::AVColorPrimaries, sys::AVColorTransferCharacteristic, sys::AVColorSpace);

fn tags(color: OutputColor) -> Tags {
    use sys::{AVColorPrimaries as P, AVColorSpace as S, AVColorTransferCharacteristic as T};
    match color {
        OutputColor::Rec709 => (P::AVCOL_PRI_BT709, T::AVCOL_TRC_BT709, S::AVCOL_SPC_BT709),
        OutputColor::Hlg => (P::AVCOL_PRI_BT2020, T::AVCOL_TRC_ARIB_STD_B67, S::AVCOL_SPC_BT2020_NCL),
        OutputColor::Pq => (P::AVCOL_PRI_BT2020, T::AVCOL_TRC_SMPTE2084, S::AVCOL_SPC_BT2020_NCL),
    }
}

/// How bright PQ frames are, in cd/m²: the brightest pixel of all, and the
/// brightest frame's average (HDR10's MaxCLL and MaxFALL).
#[derive(Default)]
struct Light {
    table: Vec<f32>,
    pixel: f32,
    frame: f32,
}

impl Light {
    /// Take a 16-bit RGBA frame into account.
    fn see(&mut self, px: &[u8], stride: usize, width: usize) {
        if self.table.is_empty() {
            let light = |v: f64| {
                let p = v.powf(1.0 / 78.84375);
                ((p - 0.8359375).max(0.0) / (18.8515625 - 18.6875 * p)).powf(1.0 / 0.1593017578125) * 10000.0
            };
            self.table = (0..=65535).map(|v| light(v as f64 / 65535.0) as f32).collect();
        }
        let table = &self.table;
        let rows = px.len().div_ceil(stride.max(1));
        let part = |px: &[u8]| {
            let (mut most, mut sum) = (0u16, 0f64);
            for row in px.chunks(stride) {
                let mut line = 0f32;
                for p in row[..row.len().min(width * 8)].as_chunks::<8>().0 {
                    let v = u16::from_le_bytes([p[0], p[1]]).max(u16::from_le_bytes([p[2], p[3]])).max(u16::from_le_bytes([p[4], p[5]]));
                    most = most.max(v);
                    line += table[v as usize];
                }
                sum += line as f64;
            }
            (most, sum)
        };
        // (A UHD frame is eight million pixels: shared out.)
        let share = rows.div_ceil(6).max(16) * stride;
        let parts: Vec<(u16, f64)> = std::thread::scope(|s| {
            let jobs: Vec<_> = px.chunks(share).map(|c| s.spawn(move || part(c))).collect();
            jobs.into_iter().map(|j| j.join().unwrap_or_default()).collect()
        });
        let most = parts.iter().map(|p| p.0).max().unwrap_or(0);
        let mean = parts.iter().map(|p| p.1).sum::<f64>() / (width * rows).max(1) as f64;
        self.pixel = self.pixel.max(table[most as usize]);
        self.frame = self.frame.max(mean as f32);
    }
}

/// How the video encoder was opened, to open it again just so.
struct Opened {
    settings: EncoderSettings,
    name: &'static str,
    device: Option<sys::AVHWDeviceType>,
    opts: &'static [(&'static str, &'static str)],
}

pub struct FfEncoder {
    oc: *mut sys::AVFormatContext,
    /// Its `ctx` is null while suspended.
    video: Stream,
    opened: Option<Opened>,
    audio: Option<Stream>,
    sws: *mut sys::SwsContext,
    pkt: *mut sys::AVPacket,
    frames: i64,
    samples: i64,
    color: OutputColor,
    /// Kept for PQ, whose files say it.
    light: Light,
    /// Interleaved stereo waiting for a full AAC frame.
    pending: Vec<f32>,
    finished: bool,
}

unsafe impl Send for FfEncoder {}

fn check(r: c_int, what: &str) -> Result<c_int, MediaError> {
    if r < 0 {
        Err(MediaError::Other(format!("{what}: {}", err(r))))
    } else {
        Ok(r)
    }
}

impl FfEncoder {
    pub fn open(out: &Resolved, s: &EncoderSettings) -> Result<FfEncoder, MediaError> {
        let path = out.path.as_ref().ok_or_else(|| MediaError::Unsupported("export needs a file path".into()))?;
        let cpath = CString::new(path.to_string_lossy().as_bytes()).unwrap();
        let container = CString::new(s.container.as_str()).unwrap();
        unsafe {
            let mut oc = ptr::null_mut();
            check(sys::avformat_alloc_output_context2(&mut oc, ptr::null(), container.as_ptr(), cpath.as_ptr()), "output format")?;
            let mut enc = FfEncoder {
                oc,
                video: Stream { ctx: ptr::null_mut(), st: ptr::null_mut(), hw_frames: ptr::null_mut(), sw_pix: sys::AVPixelFormat::AV_PIX_FMT_NV12 },
                opened: None,
                audio: None,
                sws: {
                    // The RGB → YUV conversion of each frame, threaded too.
                    let sws = sys::sws_alloc_context();
                    sys::av_opt_set_int(sws as *mut std::ffi::c_void, c"threads".as_ptr(), 0, 0);
                    sws
                },
                pkt: sys::av_packet_alloc(),
                frames: 0,
                samples: 0,
                color: s.color,
                light: Light::default(),
                pending: Vec::new(),
                finished: false,
            };
            enc.video = enc.add_video(s)?;
            if !s.audio_codec.is_empty() {
                enc.audio = Some(enc.add_audio(s)?);
            }
            check(sys::avio_open(&mut (*oc).pb, cpath.as_ptr(), sys::AVIO_FLAG_WRITE as c_int), "open output")?;
            check(sys::avformat_write_header(oc, ptr::null_mut()), "write header")?;
            Ok(enc)
        }
    }

    unsafe fn add_video(&mut self, s: &EncoderSettings) -> Result<Stream, MediaError> {
        let mut tried = Vec::new();
        for &(name, device, opts) in video_encoders(&s.video_codec) {
            for &pix in pixel_formats(name, s.profile.as_deref(), s.color.is_hdr()) {
                match unsafe { self.try_video(s, name, device, opts, pix) } {
                    Ok(st) => {
                        self.opened = Some(Opened { settings: s.clone(), name, device, opts });
                        return Ok(st);
                    }
                    Err(e) => tried.push(format!("{name} ({pix:?}): {e}")),
                }
            }
        }
        Err(MediaError::Unsupported(format!("no {} encoder works here ({})", s.video_codec, tried.join("; "))))
    }

    /// Open encoder `name`, or say why not. Adds the stream only on success.
    unsafe fn try_video(
        &mut self,
        s: &EncoderSettings,
        name: &str,
        device: Option<sys::AVHWDeviceType>,
        opts: &[(&str, &str)],
        sw_pix: sys::AVPixelFormat,
    ) -> Result<Stream, String> {
        unsafe {
            let (mut ctx, mut hw_frames) = self.open_video(s, name, device, opts, sw_pix)?;
            let st = sys::avformat_new_stream(self.oc, ptr::null());
            let r = sys::avcodec_parameters_from_context((*st).codecpar, ctx);
            if r < 0 {
                sys::av_buffer_unref(&mut hw_frames);
                sys::avcodec_free_context(&mut ctx);
                return Err(format!("video parameters: {}", err(r)));
            }
            // HEVC goes by two names in these files, and Apple's players open
            // only the one that keeps the stream's parameters in the header —
            // as ours are.
            if s.video_codec == "hevc" {
                (*(*st).codecpar).codec_tag = u32::from_le_bytes(*b"hvc1");
            }
            (*st).time_base = (*ctx).time_base;
            (*st).avg_frame_rate = (*ctx).framerate;
            Ok(Stream { ctx, st, hw_frames, sw_pix })
        }
    }

    /// Open encoder `name`: its context, and its pool of GPU frames if any.
    unsafe fn open_video(
        &self,
        s: &EncoderSettings,
        name: &str,
        device: Option<sys::AVHWDeviceType>,
        opts: &[(&str, &str)],
        sw_pix: sys::AVPixelFormat,
    ) -> Result<(*mut sys::AVCodecContext, *mut sys::AVBufferRef), String> {
        let cname = CString::new(name).unwrap();
        let codec = unsafe { sys::avcodec_find_encoder_by_name(cname.as_ptr()) };
        if codec.is_null() {
            return Err("not in this build".into());
        }
        unsafe {
            let mut ctx = sys::avcodec_alloc_context3(codec);
            (*ctx).width = s.width as c_int;
            (*ctx).height = s.height as c_int;
            (*ctx).time_base = sys::AVRational { num: s.rate.den as c_int, den: s.rate.num as c_int };
            (*ctx).framerate = sys::AVRational { num: s.rate.num as c_int, den: s.rate.den as c_int };
            (*ctx).pix_fmt = sw_pix;
            // Every core the codec can use (ProRes and other software
            // encoders slice a frame up; hardware ones ignore it).
            (*ctx).thread_count = 0;
            ((*ctx).color_primaries, (*ctx).color_trc, (*ctx).colorspace) = tags(s.color);
            (*ctx).color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;
            let pixels = (s.width * s.height) as u64;
            (*ctx).bit_rate = s.video_bitrate.unwrap_or(if s.video_codec == "hevc" {
                pixels * 6 // ~12 Mb/s at 1080p
            } else {
                pixels * 10 // ~20 Mb/s at 1080p
            }) as i64;
            // The candidate's own options, then the profile asked for (which
            // replaces a default profile among them).
            let profile = s.profile.as_deref().map(|p| ("profile", p));
            for (k, v) in opts.iter().copied().chain(profile) {
                let (k, v) = (CString::new(k).unwrap(), CString::new(v).unwrap());
                sys::av_opt_set((*ctx).priv_data, k.as_ptr(), v.as_ptr(), 0);
            }
            if (*(*self.oc).oformat).flags & sys::AVFMT_GLOBALHEADER as c_int != 0 {
                (*ctx).flags |= sys::AV_CODEC_FLAG_GLOBAL_HEADER as c_int;
            }
            // Encoders that read frames from GPU memory get a pool to upload into.
            let mut hw_frames = ptr::null_mut();
            if let Some(t) = device {
                let Some(mut dev) = shared_device(t) else {
                    sys::avcodec_free_context(&mut ctx);
                    return Err("no such device here".into());
                };
                hw_frames = sys::av_hwframe_ctx_alloc(dev);
                sys::av_buffer_unref(&mut dev);
                let fc = (*hw_frames).data as *mut sys::AVHWFramesContext;
                (*fc).format = match t {
                    sys::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI => sys::AVPixelFormat::AV_PIX_FMT_VAAPI,
                    _ => sys::AVPixelFormat::AV_PIX_FMT_VULKAN,
                };
                (*fc).sw_format = sw_pix;
                (*fc).width = s.width as c_int;
                (*fc).height = s.height as c_int;
                (*fc).initial_pool_size = 8;
                let r = sys::av_hwframe_ctx_init(hw_frames);
                if r < 0 {
                    sys::av_buffer_unref(&mut hw_frames);
                    sys::avcodec_free_context(&mut ctx);
                    return Err(format!("frame pool: {}", err(r)));
                }
                (*ctx).pix_fmt = (*fc).format;
                (*ctx).hw_frames_ctx = sys::av_buffer_ref(hw_frames);
            }
            let r = sys::avcodec_open2(ctx, codec, ptr::null_mut());
            if r < 0 {
                sys::av_buffer_unref(&mut hw_frames);
                sys::avcodec_free_context(&mut ctx);
                return Err(err(r));
            }
            Ok((ctx, hw_frames))
        }
    }

    /// After [`Encoder::suspend`]: the same encoder again, writing on into
    /// the same stream.
    unsafe fn resume(&mut self) -> Result<(), MediaError> {
        let o = self.opened.as_ref().expect("opened before");
        unsafe {
            let (mut ctx, mut hw_frames) = self
                .open_video(&o.settings, o.name, o.device, o.opts, self.video.sw_pix)
                .map_err(|e| MediaError::Other(format!("{} did not start again: {e}", o.name)))?;
            // The file's header describes the first encoder's stream; this
            // one's must read the same or players could not decode it.
            let par = (*self.video.st).codecpar;
            let bytes = |p: *const u8, n: c_int| if p.is_null() { &[][..] } else { std::slice::from_raw_parts(p, n as usize) };
            if bytes((*par).extradata, (*par).extradata_size) != bytes((*ctx).extradata, (*ctx).extradata_size) {
                sys::av_buffer_unref(&mut hw_frames);
                sys::avcodec_free_context(&mut ctx);
                return Err(MediaError::Other(format!("{} came back with a different stream format", o.name)));
            }
            self.video.ctx = ctx;
            self.video.hw_frames = hw_frames;
        }
        Ok(())
    }

    /// HDR10's metadata, into the file's index (which is written last): how
    /// bright the picture gets, and the display it is meant for — P3, as
    /// masters are, of the class that shows all of it.
    unsafe fn say_light(&mut self) {
        let q = |v: f64, den: c_int| sys::AVRational { num: (v * den as f64).round() as c_int, den };
        unsafe {
            let par = (*self.video.st).codecpar;
            let add = |kind, data: *mut u8, size: usize| {
                if !data.is_null() && sys::av_packet_side_data_add(&mut (*par).coded_side_data, &mut (*par).nb_coded_side_data, kind, data as *mut _, size, 0).is_null() {
                    sys::av_free(data as *mut _);
                }
            };
            let mut size = 0;
            let light = sys::av_content_light_metadata_alloc(&mut size);
            if !light.is_null() {
                (*light).MaxCLL = self.light.pixel.round().clamp(1.0, 10000.0) as _;
                (*light).MaxFALL = self.light.frame.round().clamp(1.0, 10000.0) as _;
            }
            add(sys::AVPacketSideDataType::AV_PKT_DATA_CONTENT_LIGHT_LEVEL, light as *mut u8, size);
            let mut size = 0;
            let display = sys::av_mastering_display_metadata_alloc_size(&mut size);
            if !display.is_null() {
                (*display).display_primaries = [[0.680, 0.320], [0.265, 0.690], [0.150, 0.060]].map(|p: [f64; 2]| p.map(|v| q(v, 50000)));
                (*display).white_point = [0.3127, 0.3290].map(|v| q(v, 50000));
                let most = [1000.0, 4000.0].into_iter().find(|m| self.light.pixel as f64 <= m * 1.01).unwrap_or(10000.0);
                (*display).max_luminance = q(most, 10000);
                (*display).min_luminance = q(0.0001, 10000);
                ((*display).has_primaries, (*display).has_luminance) = (1, 1);
            }
            add(sys::AVPacketSideDataType::AV_PKT_DATA_MASTERING_DISPLAY_METADATA, display as *mut u8, size);
        }
    }

    unsafe fn add_audio(&mut self, s: &EncoderSettings) -> Result<Stream, MediaError> {
        let cname = CString::new("aac").unwrap();
        let codec = sys::avcodec_find_encoder_by_name(cname.as_ptr());
        if codec.is_null() {
            return Err(MediaError::Unsupported("AAC encoder missing".into()));
        }
        let st = sys::avformat_new_stream(self.oc, ptr::null());
        let ctx = sys::avcodec_alloc_context3(codec);
        (*ctx).sample_fmt = sys::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
        (*ctx).sample_rate = s.sample_rate as c_int;
        sys::av_channel_layout_default(&mut (*ctx).ch_layout, s.channels as c_int);
        (*ctx).bit_rate = 192_000 * s.channels as i64 / 2;
        (*ctx).time_base = sys::AVRational { num: 1, den: s.sample_rate as c_int };
        if (*(*self.oc).oformat).flags & sys::AVFMT_GLOBALHEADER as c_int != 0 {
            (*ctx).flags |= sys::AV_CODEC_FLAG_GLOBAL_HEADER as c_int;
        }
        check(sys::avcodec_open2(ctx, codec, ptr::null_mut()), "aac")?;
        check(sys::avcodec_parameters_from_context((*st).codecpar, ctx), "audio parameters")?;
        (*st).time_base = (*ctx).time_base;
        Ok(Stream { ctx, st, hw_frames: ptr::null_mut(), sw_pix: sys::AVPixelFormat::AV_PIX_FMT_NONE })
    }

    /// Send a frame (or `null` to flush) and write whatever comes out.
    unsafe fn send(&mut self, audio: bool, frame: *const sys::AVFrame) -> Result<(), MediaError> {
        let s = if audio { self.audio.as_ref().unwrap() } else { &self.video };
        let (ctx, st) = (s.ctx, s.st);
        let r = sys::avcodec_send_frame(ctx, frame);
        if r < 0 && r != EOF {
            // An encoder that opened but refuses the very first picture
            // (a hardware encoder without this profile, say) cannot do this
            // export here at all: say so as such, naming it.
            if !audio && self.frames <= 1 {
                let name = CStr::from_ptr((*(*ctx).codec).name).to_string_lossy();
                return Err(MediaError::Unsupported(format!("no {name} encoder works here ({name} rejected the first frame: {})", err(r))));
            }
            return Err(MediaError::Other(format!("encode: {}", err(r))));
        }
        loop {
            let r = sys::avcodec_receive_packet(ctx, self.pkt);
            if r == EAGAIN || r == EOF {
                return Ok(());
            }
            check(r, "encode")?;
            // Some hardware encoders leave durations unset; a video frame
            // lasts one tick of the codec's frame-rate time base.
            if !audio && (*self.pkt).duration == 0 {
                (*self.pkt).duration = 1;
            }
            sys::av_packet_rescale_ts(self.pkt, (*ctx).time_base, (*st).time_base);
            (*self.pkt).stream_index = (*st).index;
            check(sys::av_interleaved_write_frame(self.oc, self.pkt), "write")?;
        }
    }

    unsafe fn send_audio_frame(&mut self, samples: &[f32], n: usize) -> Result<(), MediaError> {
        let ctx = self.audio.as_ref().unwrap().ctx;
        let mut f = sys::av_frame_alloc();
        (*f).nb_samples = n as c_int;
        (*f).format = sys::AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int;
        (*f).sample_rate = (*ctx).sample_rate;
        sys::av_channel_layout_copy(&mut (*f).ch_layout, &(*ctx).ch_layout);
        check(sys::av_frame_get_buffer(f, 0), "audio frame")?;
        let ch = (*ctx).ch_layout.nb_channels as usize;
        for c in 0..ch {
            let plane = std::slice::from_raw_parts_mut((*f).data[c] as *mut f32, n);
            for (i, s) in plane.iter_mut().enumerate() {
                *s = samples.get(i * ch + c).copied().unwrap_or(0.0);
            }
        }
        (*f).pts = self.samples;
        self.samples += n as i64;
        let r = self.send(true, f);
        sys::av_frame_free(&mut f);
        r
    }
}

impl Encoder for FfEncoder {
    fn push_video(&mut self, frame: VideoFrame) -> Result<(), MediaError> {
        let Some(CpuPlanes { planes, strides }) = frame.data.cpu() else {
            return Err(MediaError::Unsupported("export frames must be in memory".into()));
        };
        let src_fmt = match frame.format {
            PixelFormat::Rgba8 => sys::AVPixelFormat::AV_PIX_FMT_RGBA,
            PixelFormat::Rgba16 => sys::AVPixelFormat::AV_PIX_FMT_RGBA64LE,
            _ => return Err(MediaError::Unsupported("export frames must be RGBA8 or RGBA16".into())),
        };
        if self.video.ctx.is_null() {
            unsafe { self.resume()? };
        }
        if self.color == OutputColor::Pq && frame.format == PixelFormat::Rgba16 {
            self.light.see(&planes[0], strides[0], frame.width as usize);
        }
        unsafe {
            let ctx = self.video.ctx;
            let mut src = sys::av_frame_alloc();
            (*src).width = frame.width as c_int;
            (*src).height = frame.height as c_int;
            (*src).format = src_fmt as c_int;
            (*src).data[0] = planes[0].as_ptr() as *mut u8;
            (*src).linesize[0] = strides[0] as c_int;
            (*src).colorspace = sys::AVColorSpace::AVCOL_SPC_RGB;
            (*src).color_range = sys::AVColorRange::AVCOL_RANGE_JPEG;
            // The same light on both sides: only the matrix is applied.
            let (primaries, transfer, matrix) = tags(self.color);
            ((*src).color_primaries, (*src).color_trc) = (primaries, transfer);
            let mut dst = sys::av_frame_alloc();
            (*dst).width = (*ctx).width;
            (*dst).height = (*ctx).height;
            (*dst).format = self.video.sw_pix as c_int;
            ((*dst).color_primaries, (*dst).color_trc, (*dst).colorspace) = (primaries, transfer, matrix);
            (*dst).color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;
            let r = sys::sws_scale_frame(self.sws, dst, src);
            sys::av_frame_free(&mut src);
            if r < 0 {
                sys::av_frame_free(&mut dst);
                return Err(MediaError::Other(format!("colour conversion: {}", err(r))));
            }
            (*dst).pts = self.frames;
            self.frames += 1;
            // An encoder that reads GPU memory gets the frame uploaded first.
            if !self.video.hw_frames.is_null() {
                let mut hw = sys::av_frame_alloc();
                let mut r = sys::av_hwframe_get_buffer(self.video.hw_frames, hw, 0);
                if r >= 0 {
                    r = sys::av_hwframe_transfer_data(hw, dst, 0);
                }
                if r >= 0 {
                    sys::av_frame_copy_props(hw, dst);
                }
                sys::av_frame_free(&mut dst);
                if r < 0 {
                    sys::av_frame_free(&mut hw);
                    return Err(MediaError::Other(format!("upload to the encoder: {}", err(r))));
                }
                dst = hw;
            }
            let r = self.send(false, dst);
            sys::av_frame_free(&mut dst);
            r
        }
    }

    fn push_audio(&mut self, block: AudioBlock) -> Result<(), MediaError> {
        let Some(a) = &self.audio else { return Ok(()) };
        let size = unsafe { (*a.ctx).frame_size.max(1024) } as usize;
        self.pending.extend_from_slice(&block.samples);
        let ch = block.channels.max(1) as usize;
        while self.pending.len() >= size * ch {
            let chunk: Vec<f32> = self.pending.drain(..size * ch).collect();
            unsafe { self.send_audio_frame(&chunk, size)? };
        }
        Ok(())
    }

    fn suspend(&mut self) -> Result<(), MediaError> {
        unsafe {
            let ctx = self.video.ctx;
            // Encoders on the CPU just wait.
            if ctx.is_null() || (*(*ctx).codec).capabilities & (sys::AV_CODEC_CAP_HARDWARE | sys::AV_CODEC_CAP_HYBRID) as c_int == 0 {
                return Ok(());
            }
            if self.frames > 0 {
                self.send(false, ptr::null())?;
            }
            sys::avcodec_free_context(&mut self.video.ctx);
            sys::av_buffer_unref(&mut self.video.hw_frames);
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), MediaError> {
        unsafe {
            if let Some(a) = &self.audio {
                let size = (*a.ctx).frame_size.max(1024) as usize;
                if !self.pending.is_empty() {
                    let rest = std::mem::take(&mut self.pending);
                    self.send_audio_frame(&rest, size)?; // padded with silence
                }
                self.send(true, ptr::null())?;
            }
            if !self.video.ctx.is_null() {
                self.send(false, ptr::null())?;
            }
            if self.color == OutputColor::Pq {
                self.say_light();
            }
            check(sys::av_write_trailer(self.oc), "write trailer")?;
            self.finished = true;
        }
        Ok(())
    }
}

impl Drop for FfEncoder {
    fn drop(&mut self) {
        unsafe {
            for s in [Some(&mut self.video), self.audio.as_mut()].into_iter().flatten() {
                sys::avcodec_free_context(&mut s.ctx);
                sys::av_buffer_unref(&mut s.hw_frames);
            }
            if !self.oc.is_null() {
                if !(*self.oc).pb.is_null() {
                    sys::avio_closep(&mut (*self.oc).pb);
                }
                sys::avformat_free_context(self.oc);
            }
            sys::sws_free_context(&mut self.sws);
            sys::av_packet_free(&mut self.pkt);
        }
    }
}
