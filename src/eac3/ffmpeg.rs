// SPDX-License-Identifier: LGPL-3.0-or-later
//! The E-AC-3 core decoded by libavcodec (LGPL), bound directly and linked statically (`ffmpeg/`: the pinned release, its
//! AC-3/E-AC-3 decoder alone, LGPL-2.1-or-later). Only stable API is used, and of its
//! structs only the leading fields of AVFrame and AVPacket, unchanged since
//! FFmpeg 4 (checked against the 8.0 and 9.0 headers), and AVFrame's `ch_layout` and `decode_error_flags` at their offsets in libavutil 61 (FFmpeg
//! 9's; any other version is refused, and the stream stays silent). Dynamic range compression is turned off: JOC must see the
//! core as encoded.

use super::frame::ProgramFrame;
use super::{Core, CorePcm};
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

const AV_CODEC_ID_EAC3: c_int = 86056;
const AV_SAMPLE_FMT_FLTP: c_int = 8;
/// AVFrame's `ch_layout`, past the leading fields: where libavutil 61 (FFmpeg 9's)
/// has it on a 64-bit target. Another major version is not read at all.
const FRAME_CH_LAYOUT: usize = 384;
/// AVFrame's `decode_error_flags` there: nonzero on a frame libavcodec
/// concealed (a header it could not use, a block it could not decode: every
/// block a copy of the last good one) instead of refusing it.
const FRAME_DECODE_ERROR_FLAGS: usize = 320;
const AVUTIL_MAJOR: c_uint = 61;
const EAGAIN: c_int = -11;

#[repr(C)]
struct Frame {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

#[repr(C)]
struct Packet {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
}

#[repr(C)]
struct ChannelLayout {
    order: c_int,
    nb_channels: c_int,
    mask: u64,
    opaque: *mut c_void,
}

unsafe extern "C" {
    fn avcodec_find_decoder(id: c_int) -> *const c_void;
    fn avcodec_alloc_context3(codec: *const c_void) -> *mut c_void;
    fn avcodec_open2(ctx: *mut c_void, codec: *const c_void, options: *mut *mut c_void) -> c_int;
    fn avcodec_free_context(ctx: *mut *mut c_void);
    fn avcodec_send_packet(ctx: *mut c_void, pkt: *const Packet) -> c_int;
    fn avcodec_receive_frame(ctx: *mut c_void, frame: *mut Frame) -> c_int;
    fn avcodec_flush_buffers(ctx: *mut c_void);
    fn av_packet_alloc() -> *mut Packet;
    fn av_packet_free(pkt: *mut *mut Packet);
    fn av_new_packet(pkt: *mut Packet, size: c_int) -> c_int;
    fn av_packet_unref(pkt: *mut Packet);
}

unsafe extern "C" {
    fn av_frame_alloc() -> *mut Frame;
    fn av_frame_free(frame: *mut *mut Frame);
    fn av_frame_unref(frame: *mut Frame);
    fn av_dict_set(dict: *mut *mut c_void, key: *const c_char, value: *const c_char, flags: c_int) -> c_int;
    fn av_dict_free(dict: *mut *mut c_void);
    fn av_channel_layout_channel_from_index(layout: *const ChannelLayout, idx: c_uint) -> c_int;
    fn avutil_version() -> c_uint;
    fn av_log_set_callback(cb: unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *mut c_void));
    fn av_log_get_level() -> c_int;
    fn av_log_format_line2(
        avcl: *mut c_void,
        level: c_int,
        fmt: *const c_char,
        vl: *mut c_void,
        line: *mut c_char,
        line_size: c_int,
        print_prefix: *mut c_int,
    ) -> c_int;
}

use super::av_channel_name as name;

/// Lines of libavcodec's log said a second at most; the rest counted, and said with the next.
const LOG_LINES_PER_S: u32 = 10;
/// The second being counted (ms from the first line), its lines, and the lines not said since the last.
static LOG_WINDOW_MS: AtomicU64 = AtomicU64::new(0);
static LOG_LINES: AtomicU32 = AtomicU32::new(0);
static LOG_UNSAID: AtomicU64 = AtomicU64::new(0);

fn log_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// libavcodec's log, in place of its default (a line to stderr under a lock of
/// its own, from the thread that decodes): formatted on the stack and said
/// through `rtlog`, which never waits; `LOG_LINES_PER_S` a second at most.
/// `vl` is the caller's va_list: a pointer on both x86-64 (an array) and
/// AArch64 (a 32-byte struct, passed by reference), handed on as it came.
unsafe extern "C" fn log_line(avcl: *mut c_void, level: c_int, fmt: *const c_char, vl: *mut c_void) {
    unsafe {
        if level > av_log_get_level() {
            return;
        }
        let now = log_ms();
        let start = LOG_WINDOW_MS.load(Relaxed);
        if now >= start + 1000 {
            LOG_WINDOW_MS.store(now, Relaxed);
            LOG_LINES.store(0, Relaxed);
        }
        if LOG_LINES.fetch_add(1, Relaxed) >= LOG_LINES_PER_S {
            LOG_UNSAID.fetch_add(1, Relaxed);
            return;
        }
        let mut buf = [0 as c_char; 512];
        let mut prefix: c_int = 1;
        if av_log_format_line2(avcl, level, fmt, vl, buf.as_mut_ptr(), buf.len() as c_int, &mut prefix) < 0 {
            return;
        }
        let line = std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy();
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        let unsaid = LOG_UNSAID.swap(0, Relaxed);
        if unsaid > 0 {
            crate::log::say(format_args!("libavcodec: {line} ({unsaid} lines before not logged)"));
        } else {
            crate::log::say(format_args!("libavcodec: {line}"));
        }
    }
}

pub struct Ffmpeg {
    ctx: *mut c_void,
    pkt: *mut Packet,
    frame: *mut Frame,
    /// The channel names of the frame being read.
    names: Vec<&'static str>,
}

// the context is only ever used from the thread that owns the decoder
unsafe impl Send for Ffmpeg {}

impl Ffmpeg {
    pub fn new() -> Option<Self> {
        unsafe {
            if avutil_version() >> 16 != AVUTIL_MAJOR || cfg!(not(target_pointer_width = "64")) {
                return None;
            }
            static LOG: std::sync::Once = std::sync::Once::new();
            LOG.call_once(|| av_log_set_callback(log_line));
            let codec = avcodec_find_decoder(AV_CODEC_ID_EAC3);
            if codec.is_null() {
                return None;
            }
            let mut ctx = avcodec_alloc_context3(codec);
            if ctx.is_null() {
                return None;
            }
            let mut dict: *mut c_void = ptr::null_mut();
            av_dict_set(&mut dict, c"drc_scale".as_ptr(), c"0".as_ptr(), 0);
            // a frame whose CRC fails is not decoded: a corrupt frame must not play
            // (without `explode` it is only flagged, and concealed: `decode_into`)
            av_dict_set(&mut dict, c"err_detect".as_ptr(), c"crccheck+careful+explode".as_ptr(), 0);
            let r = avcodec_open2(ctx, codec, &mut dict);
            av_dict_free(&mut dict);
            if r < 0 {
                avcodec_free_context(&mut ctx);
                return None;
            }
            Self::from_parts(ctx, av_packet_alloc(), av_frame_alloc())
        }
    }

    /// A core of an open context, a packet and a frame; None, and whichever
    /// of them was made freed, when one could not be (memory short).
    unsafe fn from_parts(mut ctx: *mut c_void, mut pkt: *mut Packet, mut frame: *mut Frame) -> Option<Self> {
        if ctx.is_null() || pkt.is_null() || frame.is_null() {
            // each frees nothing given null, and nulls what it frees
            unsafe {
                av_frame_free(&mut frame);
                av_packet_free(&mut pkt);
                avcodec_free_context(&mut ctx);
            }
            return None;
        }
        Some(Self { ctx, pkt, frame, names: Vec::with_capacity(16) })
    }

    /// The decoded frame's own channels, by our names, into `names`: its layout,
    /// not the context's, says how many planes `extended_data` has.
    fn channels(&self, names: &mut Vec<&'static str>) {
        names.clear();
        unsafe {
            let l = (self.frame as *const u8).add(FRAME_CH_LAYOUT) as *const ChannelLayout;
            let n = (*l).nb_channels;
            if !(1..=16).contains(&n) {
                return;
            }
            names.extend((0..n as c_uint).map(|i| name(av_channel_layout_channel_from_index(l, i))));
        }
    }
}

impl Core for Ffmpeg {
    fn decode(&mut self, f: &ProgramFrame) -> Option<CorePcm> {
        let mut out = CorePcm::default();
        self.decode_into(f, &mut out).then_some(out)
    }

    /// Into `out`'s buffers: nothing allocated once they have grown.
    fn decode_into(&mut self, f: &ProgramFrame, out: &mut CorePcm) -> bool {
        out.channels.clear();
        out.pcm.iter_mut().for_each(Vec::clear);
        let (mut got, mut concealed) = (false, false);
        unsafe {
            if av_new_packet(self.pkt, f.bytes.len() as c_int) < 0 {
                return false;
            }
            ptr::copy_nonoverlapping(f.bytes.as_ptr(), (*self.pkt).data, f.bytes.len());
            let sent = avcodec_send_packet(self.ctx, self.pkt);
            av_packet_unref(self.pkt);
            if sent < 0 && sent != EAGAIN {
                return false;
            }
            let mut names = std::mem::take(&mut self.names);
            loop {
                let r = avcodec_receive_frame(self.ctx, self.frame);
                if r < 0 {
                    break;
                }
                let fr = &*self.frame;
                // what libavcodec concealed is not the stream's: the frame is lost
                concealed |= *((self.frame as *const u8).add(FRAME_DECODE_ERROR_FLAGS) as *const c_int) != 0;
                self.channels(&mut names);
                if fr.format == AV_SAMPLE_FMT_FLTP && fr.nb_samples > 0 && fr.nb_samples <= 1536 && !names.is_empty() {
                    let n = fr.nb_samples as usize;
                    if !got {
                        out.channels.extend_from_slice(&names);
                        out.pcm.resize_with(names.len(), Vec::new);
                        got = true;
                    }
                    if out.channels == names {
                        for (c, a) in out.pcm.iter_mut().enumerate() {
                            // a decoder's floats are not trusted: anything not finite is silence
                            let plane = std::slice::from_raw_parts(*fr.extended_data.add(c) as *const f32, n);
                            a.extend(plane.iter().map(|v| if v.is_finite() { *v } else { 0.0 }));
                        }
                    }
                }
                av_frame_unref(self.frame);
            }
            self.names = names;
        }
        out.pcm.truncate(out.channels.len());
        got && !concealed
    }

    fn reset(&mut self) {
        unsafe { avcodec_flush_buffers(self.ctx) }
    }
}

impl Drop for Ffmpeg {
    fn drop(&mut self) {
        unsafe {
            av_frame_free(&mut self.frame);
            av_packet_free(&mut self.pkt);
            avcodec_free_context(&mut self.ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet or a frame libavcodec could not allocate: no core (it would
    /// decode into a null pointer), what was made freed.
    #[test]
    fn a_part_not_made_is_no_core() {
        if Ffmpeg::new().is_none() {
            return;
        }
        unsafe {
            let codec = avcodec_find_decoder(AV_CODEC_ID_EAC3);
            assert!(Ffmpeg::from_parts(avcodec_alloc_context3(codec), ptr::null_mut(), av_frame_alloc()).is_none());
            assert!(Ffmpeg::from_parts(avcodec_alloc_context3(codec), av_packet_alloc(), ptr::null_mut()).is_none());
            assert!(Ffmpeg::from_parts(ptr::null_mut(), av_packet_alloc(), av_frame_alloc()).is_none());
            assert!(Ffmpeg::from_parts(avcodec_alloc_context3(codec), av_packet_alloc(), av_frame_alloc()).is_some());
        }
    }
}
