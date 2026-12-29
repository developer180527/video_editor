//! Video and audio decoders.
//!
//! Video decodes with VideoToolbox where the platform has it (falling back to
//! software), and is handed out as one of two formats so the compositor needs
//! only two YUV paths: NV12 for 8-bit sources, P010 for deeper ones. Audio is
//! resampled to interleaved `f32` at the rate and channel count asked for.

use std::ffi::{c_int, CStr};
use std::ptr;

use ve_ports::*;
use ve_time::{Rate, Time, TICKS_PER_SECOND};

use crate::{built_hw_types, err, shared_device, sys, to_time, Input};

/// `AV_NOPTS_VALUE` (a cast macro bindgen cannot evaluate).
const NOPTS: i64 = i64::MIN;
/// `AVERROR(EAGAIN)`.
const EAGAIN: c_int = -(sys::EAGAIN as c_int);
/// `AVERROR_EOF`: FFERRTAG('E','O','F',' ').
const EOF: c_int = -((b'E' as c_int) | (b'O' as c_int) << 8 | (b'F' as c_int) << 16 | (b' ' as c_int) << 24);

fn to_ts(t: Time, tb: sys::AVRational) -> i64 {
    (t.ticks() as i128 * tb.den as i128 / (tb.num as i128 * TICKS_PER_SECOND as i128)) as i64
}

fn name(p: *const std::ffi::c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// The codec context and the packet/frame scratch every decoder needs.
struct Codec {
    ctx: *mut sys::AVCodecContext,
    pkt: *mut sys::AVPacket,
    frame: *mut sys::AVFrame,
    eof_sent: bool,
}

impl Codec {
    fn open(input: &Input, stream: usize, hw: bool) -> Result<(Codec, bool), MediaError> {
        unsafe {
            let st = input.streams()[stream];
            let par = (*st).codecpar;
            let codec = sys::avcodec_find_decoder((*par).codec_id);
            if codec.is_null() {
                return Err(MediaError::Unsupported(format!("no decoder for {}", crate::codec_name((*par).codec_id))));
            }
            let ctx = sys::avcodec_alloc_context3(codec);
            sys::avcodec_parameters_to_context(ctx, par);
            (*ctx).pkt_timebase = (*st).time_base;
            (*ctx).thread_count = 0; // automatic
            let mut using_hw = false;
            if hw && (*par).codec_type == sys::AVMediaType::AVMEDIA_TYPE_VIDEO {
                if let Some((dev, fmt)) = hw_device_for(codec) {
                    (*ctx).hw_device_ctx = dev;
                    // `pick_hw_format` reads which format this device decodes to.
                    (*ctx).opaque = fmt as i32 as isize as *mut std::ffi::c_void;
                    (*ctx).get_format = Some(pick_hw_format);
                    using_hw = true;
                    // One thread: the hardware decodes and FFmpeg serialises
                    // it, so frame threads only add a context each, with its
                    // own tables (~10 MB per thread for UHD HEVC: 13 threads
                    // held 550 MB of a paused UHD project; no faster). Should
                    // the hardware refuse the stream after all, `emit` moves
                    // to the threaded software decoder.
                    (*ctx).thread_count = 1;
                }
            }
            let r = sys::avcodec_open2(ctx, codec, ptr::null_mut());
            if r < 0 {
                let mut c = ctx;
                sys::avcodec_free_context(&mut c);
                return Err(MediaError::Unsupported(err(r)));
            }
            Ok((Codec { ctx, pkt: sys::av_packet_alloc(), frame: sys::av_frame_alloc(), eof_sent: false }, using_hw))
        }
    }

    /// A decode error: "not implemented" means this codec cannot be decoded
    /// here at all (FFmpeg's AV1 decoder needs a hardware decoder, say), which
    /// is not a damaged file.
    fn failure(&self, r: c_int) -> MediaError {
        if r == -(libc_enosys()) {
            let name = unsafe { crate::codec_name((*self.ctx).codec_id) };
            return MediaError::Unsupported(format!("this machine cannot decode {name} ({})", err(r)));
        }
        MediaError::Corrupt(err(r))
    }

    /// The next decoded frame of `stream` into `self.frame`; false at the end.
    fn next(&mut self, input: &Input, stream: usize) -> Result<bool, MediaError> {
        unsafe {
            loop {
                let r = sys::avcodec_receive_frame(self.ctx, self.frame);
                if r == 0 {
                    return Ok(true);
                }
                if r == EOF {
                    return Ok(false);
                }
                if r != EAGAIN {
                    return Err(self.failure(r));
                }
                if self.eof_sent {
                    return Ok(false);
                }
                let r = sys::av_read_frame(input.0, self.pkt);
                if r < 0 {
                    sys::avcodec_send_packet(self.ctx, ptr::null());
                    self.eof_sent = true;
                    continue;
                }
                if (*self.pkt).stream_index as usize == stream {
                    let r = sys::avcodec_send_packet(self.ctx, self.pkt);
                    if r < 0 && r != EAGAIN {
                        sys::av_packet_unref(self.pkt);
                        return Err(self.failure(r));
                    }
                }
                sys::av_packet_unref(self.pkt);
            }
        }
    }

    fn seek(&mut self, input: &Input, stream: usize, t: Time) -> Result<(), MediaError> {
        unsafe {
            let tb = (*input.streams()[stream]).time_base;
            let r = sys::av_seek_frame(input.0, stream as c_int, to_ts(t, tb), sys::AVSEEK_FLAG_BACKWARD as c_int);
            if r < 0 {
                return Err(MediaError::Other(format!("seek: {}", err(r))));
            }
            sys::avcodec_flush_buffers(self.ctx);
            self.eof_sent = false;
            Ok(())
        }
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe {
            sys::av_frame_free(&mut self.frame);
            sys::av_packet_free(&mut self.pkt);
            sys::avcodec_free_context(&mut self.ctx);
        }
    }
}

/// Hardware decoders, best first. Each is tried only if this FFmpeg build
/// includes it, the codec can use it, and the machine's driver opens it — so
/// one list serves every platform: VideoToolbox on Apple; D3D12/D3D11 (any
/// GPU) or NVDEC (CUDA) on Windows; VA-API (Intel/AMD), NVDEC or Vulkan Video
/// on Linux; DXVA2 on old Windows. Decoded frames are copied to system memory
/// (`av_hwframe_transfer_data`), which works the same with a discrete GPU's
/// own memory or with unified memory.
const HW_PREFERENCE: [sys::AVHWDeviceType; 7] = {
    use sys::AVHWDeviceType::*;
    [
        AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        AV_HWDEVICE_TYPE_D3D12VA,
        AV_HWDEVICE_TYPE_D3D11VA,
        AV_HWDEVICE_TYPE_CUDA,
        AV_HWDEVICE_TYPE_VAAPI,
        AV_HWDEVICE_TYPE_VULKAN,
        AV_HWDEVICE_TYPE_DXVA2,
    ]
};

/// The best hardware device that can decode with `codec`, and the pixel
/// format it decodes to.
unsafe fn hw_device_for(codec: *const sys::AVCodec) -> Option<(*mut sys::AVBufferRef, sys::AVPixelFormat)> {
    let built = built_hw_types();
    for t in HW_PREFERENCE.into_iter().filter(|t| built.contains(t)) {
        let mut i = 0;
        let fmt = loop {
            let cfg = unsafe { sys::avcodec_get_hw_config(codec, i) };
            if cfg.is_null() {
                break None;
            }
            let cfg = unsafe { &*cfg };
            if cfg.device_type == t && cfg.methods & sys::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as c_int != 0 {
                break Some(cfg.pix_fmt);
            }
            i += 1;
        };
        if let (Some(fmt), Some(dev)) = (fmt, fmt.and_then(|_| shared_device(t))) {
            return Some((dev, fmt));
        }
    }
    None
}

/// The hardware format chosen in `hw_device_for` if offered; otherwise
/// (a profile the hardware cannot do) the first software format.
unsafe extern "C" fn pick_hw_format(ctx: *mut sys::AVCodecContext, fmts: *const sys::AVPixelFormat) -> sys::AVPixelFormat {
    let wanted = unsafe { (*ctx).opaque as isize as i32 };
    let mut p = fmts;
    let mut software = None;
    unsafe {
        while *p != sys::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == wanted {
                return *p;
            }
            let d = sys::av_pix_fmt_desc_get(*p);
            if software.is_none() && !d.is_null() && (*d).flags & sys::AV_PIX_FMT_FLAG_HWACCEL as u64 == 0 {
                software = Some(*p);
            }
            p = p.add(1);
        }
        software.unwrap_or(*fmts)
    }
}

/// A frame in hardware memory (any device).
unsafe fn is_hw_format(format: c_int) -> bool {
    let d = unsafe { sys::av_pix_fmt_desc_get(std::mem::transmute::<c_int, sys::AVPixelFormat>(format)) };
    !d.is_null() && unsafe { (*d).flags } & sys::AV_PIX_FMT_FLAG_HWACCEL as u64 != 0
}

fn first_stream(input: &Input, kind: sys::AVMediaType) -> Option<usize> {
    nth_stream(input, kind, 0)
}

/// The container index of the `nth` stream of `kind`.
fn nth_stream(input: &Input, kind: sys::AVMediaType, nth: usize) -> Option<usize> {
    input.streams().iter().enumerate().filter(|(_, &s)| unsafe { (*(*s).codecpar).codec_type == kind }).nth(nth).map(|(i, _)| i)
}

/// A decoded frame's two planes, shared with FFmpeg: holds a reference to
/// the frame's buffers and frees it when the engine is done with it.
struct AvPlanes {
    frame: *mut sys::AVFrame,
    rows: [usize; 2],
}

// The frame is not touched after it is handed out (read-only), and FFmpeg's
// buffer references are atomically counted.
unsafe impl Send for AvPlanes {}
unsafe impl Sync for AvPlanes {}

impl AvPlanes {
    /// `None` (and `frame` freed) when the frame cannot be shared as is.
    unsafe fn new(frame: *mut sys::AVFrame, h: u32) -> Option<AvPlanes> {
        if frame.is_null() {
            return None;
        }
        let ok = unsafe { (0..2).all(|i| (*frame).linesize[i] > 0 && !(*frame).data[i].is_null() && !(*frame).buf[0].is_null()) };
        if !ok {
            let mut f = frame;
            unsafe { sys::av_frame_free(&mut f) };
            return None;
        }
        Some(AvPlanes { frame, rows: [h as usize, h.div_ceil(2) as usize] })
    }
}

impl SharedPlanes for AvPlanes {
    fn planes(&self) -> Vec<&[u8]> {
        (0..2).map(|i| unsafe { std::slice::from_raw_parts((*self.frame).data[i], (*self.frame).linesize[i] as usize * self.rows[i]) }).collect()
    }
    fn strides(&self) -> Vec<usize> {
        (0..2).map(|i| unsafe { (*self.frame).linesize[i] as usize }).collect()
    }
}

impl Drop for AvPlanes {
    fn drop(&mut self) {
        unsafe { sys::av_frame_free(&mut self.frame) };
    }
}

/// A VideoToolbox frame left in GPU memory: a reference to the decoder's
/// `CVPixelBuffer` (`data[3]`), released when the engine drops the frame.
struct AvNative {
    frame: *mut sys::AVFrame,
}

// Read-only once handed out; CoreVideo buffers and FFmpeg references are
// thread-safe.
unsafe impl Send for AvNative {}
unsafe impl Sync for AvNative {}

impl NativeFrame for AvNative {
    fn handle(&self) -> NativeHandle {
        NativeHandle::CvPixelBuffer(unsafe { (*self.frame).data[3] } as *mut std::ffi::c_void)
    }

    fn to_cpu(&self) -> Option<(Vec<Vec<u8>>, Vec<usize>)> {
        unsafe {
            let mut sw = sys::av_frame_alloc();
            let ok = sys::av_hwframe_transfer_data(sw, self.frame, 0) >= 0 && (0..2).all(|i| (*sw).linesize[i] > 0);
            let out = ok.then(|| {
                let h = (*sw).height as usize;
                let rows = [h, h.div_ceil(2)];
                (0..2)
                    .map(|i| {
                        let stride = (*sw).linesize[i] as usize;
                        (std::slice::from_raw_parts((*sw).data[i], stride * rows[i]).to_vec(), stride)
                    })
                    .unzip()
            });
            sys::av_frame_free(&mut sw);
            out
        }
    }
}

impl Drop for AvNative {
    fn drop(&mut self) {
        unsafe { sys::av_frame_free(&mut self.frame) };
    }
}

pub struct VideoDec {
    codec: Codec,
    input: Input,
    stream: usize,
    tb: sys::AVRational,
    /// The file's start: subtracted from every timestamp.
    origin: Time,
    frame_dur: Time,
    sw: *mut sys::AVFrame,
    sws: *mut sys::SwsContext,
    skip_until: Option<Time>,
    /// Return the frames before a seek's target too (see `keep_lead_in`).
    lead_in: bool,
    /// The last frame skipped on the way to a seek target, kept so a seek
    /// past the end still yields a picture (the last one).
    held: *mut sys::AVFrame,
    /// Where the last seek went in the file, and how far back the next
    /// retry goes, while a seek is being made good (see `retry`).
    sought: Time,
    backoff: Time,
    /// Hand hardware frames out as they are (in GPU memory) when the
    /// consumer can import them; see [`AvNative`].
    native: bool,
    pub hardware: bool,
    /// The hardware session has handed out a frame since it was opened: it
    /// can decode this stream, so an error later means the session was lost.
    proven: bool,
    /// The newest decoded frame, held back until the next one says how
    /// long it lasts (see `next_frame`).
    pending: Option<VideoFrame>,
    /// Where the next frame starts (after the last one handed out, or the
    /// last seek): where a fall-back to software resumes.
    resume_at: Time,
}

// The FFmpeg objects are owned exclusively by this decoder.
unsafe impl Send for VideoDec {}

impl VideoDec {
    pub fn open(media: &Resolved, hw: bool) -> Result<VideoDec, MediaError> {
        Self::open_with(media, hw, false)
    }

    /// `native`: leave hardware-decoded frames in GPU memory when they can be
    /// imported as they are (4:2:0, 8 or 10 bit), instead of copying them out.
    pub fn open_with(media: &Resolved, hw: bool, native: bool) -> Result<VideoDec, MediaError> {
        let input = Input::open(media)?;
        let stream = first_stream(&input, sys::AVMediaType::AVMEDIA_TYPE_VIDEO).ok_or_else(|| MediaError::Unsupported("no video stream".into()))?;
        let (codec, hardware) = match Codec::open(&input, stream, hw) {
            Ok(c) => c,
            Err(_) if hw => Codec::open(&input, stream, false)?,
            Err(e) => return Err(e),
        };
        let st = input.streams()[stream];
        let (tb, r) = unsafe { ((*st).time_base, if (*st).avg_frame_rate.num > 0 { (*st).avg_frame_rate } else { (*st).r_frame_rate }) };
        let rate = if r.num > 0 && r.den > 0 { Rate::new(r.num as u32, r.den as u32) } else { Rate::FPS_24 };
        let origin = input.origin();
        Ok(VideoDec {
            codec,
            input,
            stream,
            tb,
            origin,
            frame_dur: rate.frame_duration(),
            sw: unsafe { sys::av_frame_alloc() },
            sws: ptr::null_mut(),
            skip_until: None,
            lead_in: false,
            held: unsafe { sys::av_frame_alloc() },
            sought: Time::ZERO,
            backoff: Time::ZERO,
            native,
            hardware,
            proven: false,
            resume_at: Time::ZERO,
            pending: None,
        })
    }

    /// The hardware decoder failed: go on at the same place with another.
    ///
    /// - One that had been decoding was **lost**: iPadOS takes every session
    ///   away when the app leaves the screen. A new hardware session takes
    ///   over (decoding 4K in software from then on cost ten times the CPU
    ///   and over a gigabyte).
    /// - One that never gave a frame **cannot decode this stream** (a size,
    ///   profile or level the driver refuses: FFmpeg says "not implemented"
    ///   only once frames are sent), or there is no hardware to be had now:
    ///   the software decoder. Its errors are real errors.
    fn recover(&mut self, why: MediaError) -> Result<(), MediaError> {
        let again = std::mem::take(&mut self.proven).then(|| Codec::open(&self.input, self.stream, true).ok().filter(|(_, hw)| *hw)).flatten();
        self.codec = match again {
            Some((codec, _)) => codec,
            None => {
                self.hardware = false;
                Codec::open(&self.input, self.stream, false).map_err(|_| why)?.0
            }
        };
        let at = self.resume_at;
        self.codec.seek(&self.input, self.stream, at + self.origin)?;
        self.skip_until = Some(at);
        self.sought = at;
        self.backoff = Time::from_seconds(1);
        unsafe { sys::av_frame_unref(self.held) };
        Ok(())
    }

    /// Hand out `f` (convert it), noting where the next frame starts. A
    /// hardware frame that cannot be read back triggers the software path.
    fn emit(&mut self, f: *mut sys::AVFrame, start: Time) -> Result<Option<Option<VideoFrame>>, MediaError> {
        if self.hardware && !unsafe { is_hw_format((*f).format) } {
            // `pick_hw_format` fell back to software (a profile the hardware
            // cannot do) inside the one-thread hardware context.
            unsafe { sys::av_frame_unref(f) };
            self.resume_at = start;
            self.proven = false;
            self.recover(MediaError::Unsupported("software decoder".into()))?;
            return Ok(None);
        }
        let out = self.convert(f);
        unsafe { sys::av_frame_unref(f) };
        match out {
            Ok(v) => {
                self.proven = self.hardware;
                self.resume_at = start + self.frame_dur;
                Ok(Some(Some(v)))
            }
            Err(e) if self.hardware => {
                self.resume_at = start;
                self.recover(e)?;
                Ok(None) // decode on
            }
            Err(e) => Err(e),
        }
    }

    /// Decoded frame `decoded` as NV12 or P010, copied out of FFmpeg.
    fn convert(&mut self, decoded: *mut sys::AVFrame) -> Result<VideoFrame, MediaError> {
        if self.native {
            if let Some(f) = unsafe { self.native_frame(decoded) } {
                return Ok(f);
            }
        }
        unsafe {
            let mut src = decoded;
            if (*src).format == sys::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int {
                sys::av_frame_unref(self.sw);
                let r = sys::av_hwframe_transfer_data(self.sw, src, 0);
                if r < 0 {
                    return Err(MediaError::Other(format!("hardware frame transfer: {}", err(r))));
                }
                // The transfer moves pixels only: bring the colour tags along.
                sys::av_frame_copy_props(self.sw, src);
                src = self.sw;
            }
            let fmt: sys::AVPixelFormat = std::mem::transmute((*src).format);
            let desc = sys::av_pix_fmt_desc_get(fmt);
            let deep = !desc.is_null() && (*desc).comp[0].depth > 8;
            let rgb = !desc.is_null() && (*desc).flags & sys::AV_PIX_FMT_FLAG_RGB as u64 != 0;
            let (want, out_fmt) = if deep {
                (sys::AVPixelFormat::AV_PIX_FMT_P010LE, PixelFormat::P010)
            } else {
                (sys::AVPixelFormat::AV_PIX_FMT_NV12, PixelFormat::Nv12)
            };
            let mut dst = ptr::null_mut();
            let ready = if fmt == want {
                src
            } else {
                if self.sws.is_null() {
                    self.sws = sys::sws_alloc_context();
                }
                dst = sys::av_frame_alloc();
                (*dst).width = (*src).width;
                (*dst).height = (*src).height;
                (*dst).format = want as c_int;
                // Say exactly what the YUV should be, so the tags handed on
                // describe the pixels: RGB becomes BT.709 limited range;
                // YUV keeps its matrix and range (a full-range source stays
                // full range). Primaries and transfer are never converted.
                (*dst).color_primaries = (*src).color_primaries;
                (*dst).color_trc = (*src).color_trc;
                if rgb {
                    (*dst).colorspace = sys::AVColorSpace::AVCOL_SPC_BT709;
                    (*dst).color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;
                } else {
                    (*dst).colorspace = (*src).colorspace;
                    (*dst).color_range = match (*src).color_range {
                        sys::AVColorRange::AVCOL_RANGE_UNSPECIFIED => sys::AVColorRange::AVCOL_RANGE_MPEG,
                        r => r,
                    };
                }
                let r = sys::sws_scale_frame(self.sws, dst, src);
                if r < 0 {
                    sys::av_frame_free(&mut dst);
                    return Err(MediaError::Other(format!("pixel conversion: {}", err(r))));
                }
                dst
            };
            let (w, h) = ((*ready).width as u32, (*ready).height as u32);
            let f = decoded;
            let pts = if (*f).best_effort_timestamp != NOPTS { (*f).best_effort_timestamp } else { (*f).pts };
            let dur = if (*f).duration > 0 { to_time((*f).duration, self.tb) } else { self.frame_dur };
            // The tags of the pixels handed out: the converted frame's when
            // there was a conversion.
            let tagged = ready;
            let color = ColorTags {
                primaries: name(sys::av_color_primaries_name((*tagged).color_primaries)),
                transfer: name(sys::av_color_transfer_name((*tagged).color_trc)),
                matrix: name(sys::av_color_space_name((*tagged).colorspace)),
                full_range: (*tagged).color_range == sys::AVColorRange::AVCOL_RANGE_JPEG,
            };
            // Hand the planes out without copying them: keep a reference to
            // FFmpeg's (reference-counted) buffers for as long as the frame
            // lives. A converted frame is ours already.
            let owned = if !dst.is_null() {
                std::mem::replace(&mut dst, ptr::null_mut())
            } else {
                let r = sys::av_frame_alloc();
                if sys::av_frame_ref(r, ready) < 0 {
                    let mut r = r;
                    sys::av_frame_free(&mut r);
                    ptr::null_mut()
                } else {
                    r
                }
            };
            let data = match AvPlanes::new(owned, h) {
                Some(p) => FrameData::Shared(Box::new(p)),
                // Not shareable (no reference counting, bottom-up rows): copy.
                None => {
                    let rows = [h as usize, h.div_ceil(2) as usize];
                    let mut planes = Vec::with_capacity(2);
                    let mut strides = Vec::with_capacity(2);
                    for (i, &n) in rows.iter().enumerate() {
                        let stride = (*ready).linesize[i].unsigned_abs() as usize;
                        planes.push(std::slice::from_raw_parts((*ready).data[i], stride * n).to_vec());
                        strides.push(stride);
                    }
                    FrameData::Cpu { planes, strides }
                }
            };
            if !dst.is_null() {
                sys::av_frame_free(&mut dst);
            }
            Ok(VideoFrame {
                pts: to_time(pts, self.tb) - self.origin,
                duration: dur,
                width: w,
                height: h,
                format: out_fmt,
                color,
                data,
            })
        }
    }
}

impl VideoDec {
    /// `decoded` left where the hardware put it, if it is a picture the
    /// compositor can import as is.
    unsafe fn native_frame(&self, decoded: *mut sys::AVFrame) -> Option<VideoFrame> {
        unsafe {
            let f = decoded;
            if (*f).format != sys::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as c_int || (*f).hw_frames_ctx.is_null() {
                return None;
            }
            let fc = (*(*f).hw_frames_ctx).data as *const sys::AVHWFramesContext;
            let format = match (*fc).sw_format {
                sys::AVPixelFormat::AV_PIX_FMT_NV12 => PixelFormat::Nv12,
                sys::AVPixelFormat::AV_PIX_FMT_P010LE => PixelFormat::P010,
                _ => return None, // 4:2:2 / 4:4:4: the copy path converts it
            };
            let held = sys::av_frame_alloc();
            if sys::av_frame_ref(held, f) < 0 {
                let mut h = held;
                sys::av_frame_free(&mut h);
                return None;
            }
            let pts = if (*f).best_effort_timestamp != NOPTS { (*f).best_effort_timestamp } else { (*f).pts };
            Some(VideoFrame {
                pts: to_time(pts, self.tb) - self.origin,
                duration: if (*f).duration > 0 { to_time((*f).duration, self.tb) } else { self.frame_dur },
                width: (*f).width as u32,
                height: (*f).height as u32,
                format,
                color: ColorTags {
                    primaries: name(sys::av_color_primaries_name((*f).color_primaries)),
                    transfer: name(sys::av_color_transfer_name((*f).color_trc)),
                    matrix: name(sys::av_color_space_name((*f).colorspace)),
                    full_range: (*f).color_range == sys::AVColorRange::AVCOL_RANGE_JPEG,
                },
                data: FrameData::Native(Box::new(AvNative { frame: held })),
            })
        }
    }

    /// While a seek target has produced nothing at or before it, seek
    /// further back (1 s, 2 s, 4 s … down to the file's start) and decode
    /// forward again. Some demuxers (MPEG-TS) seek to any packet, not a key
    /// frame, so decoding from there yields nothing until the next one.
    fn retry(&mut self) -> Result<bool, MediaError> {
        let Some(target) = self.skip_until else { return Ok(false) };
        if unsafe { !(*self.held).buf[0].is_null() } || self.sought <= Time::ZERO {
            return Ok(false);
        }
        self.sought = (target - self.backoff).max(Time::ZERO);
        self.backoff = self.backoff + self.backoff;
        self.codec.seek(&self.input, self.stream, self.sought + self.origin)?;
        Ok(true)
    }
}

impl Drop for VideoDec {
    fn drop(&mut self) {
        unsafe {
            sys::av_frame_free(&mut self.sw);
            sys::av_frame_free(&mut self.held);
            if !self.sws.is_null() {
                sys::sws_free_context(&mut self.sws);
            }
        }
    }
}

impl VideoDecoder for VideoDec {
    fn seek(&mut self, t: Time) -> Result<(), MediaError> {
        self.codec.seek(&self.input, self.stream, t + self.origin)?;
        self.skip_until = Some(t);
        self.sought = t;
        self.resume_at = t;
        self.backoff = Time::from_seconds(1);
        self.pending = None;
        unsafe { sys::av_frame_unref(self.held) };
        Ok(())
    }

    fn keep_lead_in(&mut self, on: bool) {
        self.lead_in = on;
    }

    /// The key frames in the container's index. A key frame's index time is
    /// when it is decoded; with reordering (B-frames) it is shown up to the
    /// reorder delay later, and frames shown before it (the end of the
    /// previous group, or open-GOP leading pictures) are not decodable from
    /// it. So each point is moved past the delay: seeking there lands on the
    /// key frame, and the frames before the point belong to the span before.
    /// A point is kept only while the next key frame is after it.
    fn seek_points(&mut self) -> Option<Vec<Time>> {
        unsafe {
            let st = self.input.streams()[self.stream];
            let n = sys::avformat_index_get_entries_count(st);
            let par = (*st).codecpar;
            let desc = sys::avcodec_descriptor_get((*par).codec_id);
            let intra = !desc.is_null() && (*desc).props & sys::AV_CODEC_PROP_INTRA_ONLY as c_int != 0;
            let delay = (*par).video_delay.max((*self.codec.ctx).has_b_frames).max(0) as i64;
            let margin = if intra { Time::ZERO } else { Time::from_ticks(self.frame_dur.ticks() * (delay + 1)) };
            let keys: Vec<Time> = (0..n)
                .filter_map(|i| {
                    let e = sys::avformat_index_get_entry(st, i);
                    (!e.is_null() && (*e).flags() & sys::AVINDEX_KEYFRAME as c_int != 0).then(|| to_time((*e).timestamp, self.tb) - self.origin)
                })
                .collect();
            // Zero is the first key frame's point: a seek there starts the file.
            let mut points = vec![Time::ZERO];
            for (i, k) in keys.iter().enumerate().skip(1) {
                let p = *k + margin;
                if p > *points.last().unwrap() && keys.get(i + 1).is_none_or(|next| *next > p) {
                    points.push(p);
                }
            }
            if points.len() < 2 {
                return None;
            }
            // Try a couple: a seek to a point must land on the key frame
            // just before it, not further back. (MOV seeks by presentation
            // time and refuses key frames it cannot start from; H.264 key
            // frames that are not IDR pictures — open GOP, as x264's
            // open-gop and some cameras write — are not clean starts: the
            // P-frame after one was measured to differ. A file is encoded
            // one way throughout.)
            let h264 = (*par).codec_id == sys::AVCodecID::AV_CODEC_ID_H264;
            for i in [1, points.len() / 2] {
                if !self.clean_start(points[i], points[i - 1], h264) {
                    return None;
                }
            }
            Some(points)
        }
    }

    /// Frames last until the next one starts. A stream's frame lengths are
    /// a poor guide: variable-rate video (phones switch between 60, 30 and
    /// 24 fps as the light changes) has no one length, and stored lengths
    /// are rounded to the time base, leaving slivers between frames. So a
    /// frame is handed out only once the one after it is decoded; the last
    /// keeps its stored length.
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            let Some(next) = self.next_decoded()? else { return Ok(self.pending.take()) };
            let start = next.pts;
            match self.pending.replace(next) {
                Some(mut f) => {
                    if start > f.pts {
                        f.duration = start - f.pts;
                    }
                    return Ok(Some(f));
                }
                None => continue,
            }
        }
    }
}

impl VideoDec {
    /// Whether a seek to `point` lands on a key frame after `before` (the
    /// point before it) and, for H.264, an IDR picture. Reads one packet;
    /// the decoder seeks again before decoding.
    unsafe fn clean_start(&mut self, point: Time, before: Time, h264: bool) -> bool {
        unsafe {
            if self.codec.seek(&self.input, self.stream, point + self.origin).is_err() {
                return false;
            }
            let pkt = self.codec.pkt;
            while sys::av_read_frame(self.input.0, pkt) >= 0 {
                if (*pkt).stream_index as usize != self.stream {
                    sys::av_packet_unref(pkt);
                    continue;
                }
                let pts = if (*pkt).pts != NOPTS { (*pkt).pts } else { (*pkt).dts };
                let key = (*pkt).flags & sys::AV_PKT_FLAG_KEY as c_int != 0;
                let ok = key && to_time(pts, self.tb) - self.origin > before && (!h264 || self.h264_idr(pkt));
                sys::av_packet_unref(pkt);
                return ok;
            }
            false
        }
    }

    /// Whether H.264 packet `pkt` holds an IDR picture (NAL unit type 5).
    unsafe fn h264_idr(&self, pkt: *const sys::AVPacket) -> bool {
        unsafe {
            let data = std::slice::from_raw_parts((*pkt).data, (*pkt).size.max(0) as usize);
            let par = (*self.input.streams()[self.stream]).codecpar;
            let extra = std::slice::from_raw_parts((*par).extradata, (*par).extradata_size.max(0) as usize);
            // MP4/MOV store NAL units length-prefixed (the length's size is
            // in the avcC header); elementary streams use start codes.
            if extra.len() > 4 && extra[0] == 1 {
                let len_size = ((extra[4] & 3) + 1) as usize;
                let mut at = 0;
                while at + len_size < data.len() {
                    let len = data[at..at + len_size].iter().fold(0usize, |a, b| a << 8 | *b as usize);
                    at += len_size;
                    if data[at] & 0x1f == 5 {
                        return true;
                    }
                    at += len.max(1);
                }
                false
            } else {
                data.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1f == 5)
            }
        }
    }

    /// The next frame as decoded, with its stored length.
    fn next_decoded(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            let more = match self.codec.next(&self.input, self.stream) {
                Ok(m) => m,
                Err(e) if self.hardware => {
                    self.recover(e)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if !more {
                if self.retry()? {
                    continue;
                }
                // Sought past the end: the last frame there is.
                if self.skip_until.take().is_some() && unsafe { !(*self.held).buf[0].is_null() } {
                    let held = self.held;
                    let pts = unsafe { if (*held).best_effort_timestamp != NOPTS { (*held).best_effort_timestamp } else { (*held).pts } };
                    let start = to_time(pts, self.tb) - self.origin;
                    match self.emit(held, start)? {
                        Some(out) => return Ok(out),
                        None => continue,
                    }
                }
                return Ok(None);
            }
            let f = self.codec.frame;
            let pts = unsafe { if (*f).best_effort_timestamp != NOPTS { (*f).best_effort_timestamp } else { (*f).pts } };
            let start = to_time(pts, self.tb) - self.origin;
            if let Some(target) = self.skip_until {
                // The seek landed after the target (a container that does
                // not seek to key frames): go back further and decode on.
                if start > target && self.retry()? {
                    unsafe { sys::av_frame_unref(f) };
                    continue;
                }
                // Frames that end before the target are decoded but not
                // returned — unless the lead-in is wanted (scrubbing back).
                if start + self.frame_dur <= target && self.lead_in {
                    match self.emit(f, start)? {
                        Some(out) => return Ok(out),
                        None => continue,
                    }
                }
                if start + self.frame_dur <= target {
                    unsafe {
                        sys::av_frame_unref(self.held);
                        sys::av_frame_move_ref(self.held, f);
                    }
                    continue;
                }
                self.skip_until = None;
                unsafe { sys::av_frame_unref(self.held) };
            }
            match self.emit(f, start)? {
                Some(out) => return Ok(out),
                None => continue,
            }
        }
    }
}

pub struct AudioDec {
    codec: Codec,
    input: Input,
    stream: usize,
    tb: sys::AVRational,
    swr: *mut sys::SwrContext,
    rate: u32,
    channels: u16,
    skip_until: Option<Time>,
    /// The file's start: subtracted from every timestamp.
    origin: Time,
}

unsafe impl Send for AudioDec {}

/// Longest silence put before audio that starts after a seek target.
const MAX_LEAD_IN: Time = Time::from_seconds(10);

impl AudioDec {
    /// The `nth` audio stream of `media` (0 is the first audio stream).
    pub fn open(media: &Resolved, nth: usize, rate: u32, channels: u16) -> Result<AudioDec, MediaError> {
        let input = Input::open(media)?;
        let stream = nth_stream(&input, sys::AVMediaType::AVMEDIA_TYPE_AUDIO, nth)
            .ok_or_else(|| MediaError::Unsupported(if nth == 0 { "no audio stream".into() } else { format!("no audio stream {}", nth + 1) }))?;
        let (codec, _) = Codec::open(&input, stream, false)?;
        let tb = unsafe { (*input.streams()[stream]).time_base };
        let origin = input.origin();
        Ok(AudioDec { codec, input, stream, tb, swr: ptr::null_mut(), rate, channels, skip_until: None, origin })
    }

    fn resampler(&mut self) -> Result<(), MediaError> {
        if !self.swr.is_null() {
            return Ok(());
        }
        unsafe {
            let f = self.codec.frame;
            let mut out_layout: sys::AVChannelLayout = std::mem::zeroed();
            sys::av_channel_layout_default(&mut out_layout, self.channels as c_int);
            let in_fmt: sys::AVSampleFormat = std::mem::transmute((*f).format);
            // Channels without a declared layout get the usual one for their
            // count (8 → 7.1), so the downmix to `channels` is defined.
            let mut in_layout: sys::AVChannelLayout = std::mem::zeroed();
            if (*f).ch_layout.order == sys::AVChannelOrder::AV_CHANNEL_ORDER_UNSPEC {
                sys::av_channel_layout_default(&mut in_layout, (*f).ch_layout.nb_channels);
            } else {
                sys::av_channel_layout_copy(&mut in_layout, &(*f).ch_layout);
            }
            let r = sys::swr_alloc_set_opts2(
                &mut self.swr,
                &out_layout,
                sys::AVSampleFormat::AV_SAMPLE_FMT_FLT,
                self.rate as c_int,
                &in_layout,
                in_fmt,
                (*f).sample_rate,
                0,
                ptr::null_mut(),
            );
            sys::av_channel_layout_uninit(&mut in_layout);
            if r < 0 || sys::swr_init(self.swr) < 0 {
                return Err(MediaError::Unsupported(format!("audio resampling: {}", err(r))));
            }
        }
        Ok(())
    }
}

impl Drop for AudioDec {
    fn drop(&mut self) {
        unsafe { sys::swr_free(&mut self.swr) };
    }
}

impl AudioDecoder for AudioDec {
    fn seek(&mut self, t: Time) -> Result<(), MediaError> {
        self.codec.seek(&self.input, self.stream, t + self.origin)?;
        unsafe { sys::swr_free(&mut self.swr) }; // drop buffered samples
        self.skip_until = Some(t);
        Ok(())
    }

    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        loop {
            if !self.codec.next(&self.input, self.stream)? {
                return Ok(None);
            }
            self.resampler()?;
            let f = self.codec.frame;
            let ch = self.channels as usize;
            let (pts, n) = unsafe {
                let ts = if (*f).best_effort_timestamp != NOPTS { (*f).best_effort_timestamp } else { (*f).pts };
                (to_time(ts, self.tb) - self.origin, (*f).nb_samples)
            };
            let cap = unsafe { sys::swr_get_out_samples(self.swr, n) }.max(0) as usize;
            let mut samples = vec![0f32; cap * ch];
            let got = unsafe {
                let out = samples.as_mut_ptr() as *mut u8;
                sys::swr_convert(self.swr, &out, cap as c_int, (*f).extended_data as *const *const u8, n)
            };
            unsafe { sys::av_frame_unref(f) };
            if got < 0 {
                return Err(MediaError::Corrupt(err(got)));
            }
            samples.truncate(got as usize * ch);
            let mut pts = pts;
            if let Some(target) = self.skip_until {
                let block_len = Time::from_seconds_f64(got as f64 / self.rate as f64);
                if pts + block_len <= target {
                    continue;
                }
                if pts < target {
                    // Trim the part of this block before the target.
                    let skip = ((target - pts).as_seconds_f64() * self.rate as f64).round() as usize;
                    samples.drain(..skip.min(got as usize) * ch);
                } else {
                    // The sound starts after the target: silence until it does.
                    let lead = ((pts - target).min(MAX_LEAD_IN).as_seconds_f64() * self.rate as f64).round() as usize;
                    samples.splice(0..0, std::iter::repeat_n(0.0, lead * ch));
                }
                pts = target;
                self.skip_until = None;
            }
            if samples.is_empty() {
                continue;
            }
            return Ok(Some(AudioBlock { pts, sample_rate: self.rate, channels: self.channels, samples }));
        }
    }
}

/// `ENOSYS` as FFmpeg reports it (AVERROR(ENOSYS)): 78 on Apple, 38 on Linux,
/// 40 on Windows.
fn libc_enosys() -> c_int {
    if cfg!(target_vendor = "apple") {
        78
    } else if cfg!(windows) {
        40
    } else {
        38
    }
}
