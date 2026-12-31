// SPDX-License-Identifier: LGPL-3.0-or-later
//! The C ABI of `libbitstream_decoders.so` (`include/bitstream_decoders.h`).
//!
//! Rules every export keeps:
//! - only C types cross: no Rust `Vec`, `String`, trait object or panic;
//! - a panic inside is caught at the export and reported (`BD_PANIC`, or a null handle, or a
//!   `Failed` step), never unwound into the caller;
//! - a handle is used by one thread at a time; it may be closed on another;
//! - what a `next_unit` returns is borrowed from the handle until it is recycled (zero copy),
//!   and stays valid while other units are taken;
//! - nothing allocates on the push path once a stream's layout holds (the decoders' own
//!   guarantee), and every allocation goes through the caller's functions given to `bd_init`.
//!
//! A decoder core may be the caller's own (`BdEac3Core`, `BdDtsCore`: a table of functions),
//! which the library's framing, timing and error handling then drive exactly as they drive
//! the built-in ones; a test can stand a deterministic core in this way.

// Safety, for every `unsafe extern "C"` function here: pointers are null or valid for what
// the header says (a handle from its `*_open`, not yet closed, used by one thread at a
// time; `p` valid for `n` bytes; a unit from its own handle, not yet recycled).
#![allow(clippy::missing_safety_doc)]

use crate::meta::{self, Meta};
use crate::{dts, eac3, label, thd};
use std::ffi::c_void;

/// Bumped on any change to a type or function here.
pub const ABI_VERSION: u32 = 2;

pub const BD_OK: i32 = 0;
pub const BD_PANIC: i32 = -1;
pub const BD_INVALID: i32 = -2;

/// The export's work, a panic caught (and said quietly: counted, `bd_panics`).
fn guard<R>(fallback: R, f: impl FnOnce() -> R) -> R {
    crate::panics::quietly(f).unwrap_or(fallback)
}

// ---------------------------------------------------------------------------------------------
// The library

#[repr(C)]
pub struct BdHost {
    /// `ABI_VERSION` as the caller was built against.
    pub abi: u32,
    /// The caller's allocator (all three, or none: the system's).
    pub alloc: Option<crate::host_alloc::Alloc>,
    pub dealloc: Option<crate::host_alloc::Dealloc>,
    pub realloc: Option<crate::host_alloc::Realloc>,
    /// Where log lines go (UTF-8, not terminated; it must never block); none: stderr.
    pub log: Option<crate::log::Sink>,
}

#[unsafe(no_mangle)]
pub extern "C" fn bd_abi_version() -> u32 {
    ABI_VERSION
}

/// Call once, before anything else. `BD_INVALID`: another ABI version, or allocator functions
/// given after the library had allocated (the system's then stay).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_init(host: *const BdHost) -> i32 {
    let Some(host) = (unsafe { host.as_ref() }) else { return BD_INVALID };
    if host.abi != ABI_VERSION {
        return BD_INVALID;
    }
    if let (Some(a), Some(d), Some(r)) = (host.alloc, host.dealloc, host.realloc)
        && !crate::host_alloc::set(a, d, r)
    {
        return BD_INVALID;
    }
    crate::log::set_sink(host.log);
    guard(BD_PANIC, || {
        crate::panics::install();
        // dca's shared tables, built now rather than on a decode thread's first frame
        drop(dts::DcaCore::new());
        BD_OK
    })
}

/// Panics caught inside the library since it was loaded.
#[unsafe(no_mangle)]
pub extern "C" fn bd_panics() -> u64 {
    crate::panics::caught()
}

/// The spelling of label `code` (`label::LABELS`), its length in `len`; never null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_label_name(code: u16, len: *mut usize) -> *const u8 {
    let n = label::name(code);
    if let Some(l) = unsafe { len.as_mut() } {
        *l = n.len();
    }
    n.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn bd_label_count() -> u16 {
    label::LABELS.len() as u16
}

/// TrueHD's samples in 75 ms at `fs` (its decoder buffer model).
#[unsafe(no_mangle)]
pub extern "C" fn bd_truehd_samples_per_75ms(fs: u32) -> u32 {
    guard(0, || thd::samples_per_75ms(fs))
}

/// Samples DTS's extension stage (Auro-3D unfolding) delays every stream with an extension
/// substream by.
#[unsafe(no_mangle)]
pub extern "C" fn bd_dts_block_delay() -> u32 {
    dts::auro::DELAY as u32
}

/// Samples E-AC-3's object path (the QMF banks of JOC) delays the sound by.
#[unsafe(no_mangle)]
pub extern "C" fn bd_eac3_qmf_delay() -> u32 {
    eac3::qmf::DELAY as u32
}

// ---------------------------------------------------------------------------------------------
// Metadata

/// A unit's object metadata (`meta`): payloads, their blocks, the blocks' elements.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BdMeta {
    pub payloads: *const meta::Payload,
    pub n_payloads: usize,
    pub beds: *const u8,
    pub n_beds: usize,
    pub blocks: *const meta::Block,
    pub n_blocks: usize,
    pub elements: *const meta::Element,
    pub n_elements: usize,
}

impl BdMeta {
    fn of(m: &Meta) -> Self {
        Self {
            payloads: m.payloads.as_ptr(),
            n_payloads: m.payloads.len(),
            beds: m.beds.as_ptr(),
            n_beds: m.beds.len(),
            blocks: m.blocks.as_ptr(),
            n_blocks: m.blocks.len(),
            elements: m.elements.as_ptr(),
            n_elements: m.elements.len(),
        }
    }
}

fn codes(names: &[&'static str], out: &mut Vec<u16>) {
    out.clear();
    out.extend(names.iter().map(|n| label::code(n)));
}

fn planes(pcm: &[Vec<f32>], n: usize, out: &mut Vec<*const f32>) {
    out.clear();
    out.extend(pcm.iter().take(n).map(|p| p.as_ptr()));
}

/// Units handed out and the room for more: a unit's slot (and the address the caller holds)
/// stays put until it is recycled.
struct Slots<S> {
    out: Vec<Box<S>>,
    free: Vec<Box<S>>,
}

impl<S: Default> Slots<S> {
    fn new() -> Self {
        Self { out: Vec::with_capacity(8), free: Vec::with_capacity(8) }
    }
    fn take(&mut self) -> Box<S> {
        self.free.pop().unwrap_or_default()
    }
    fn lend(&mut self, s: Box<S>) -> *const S {
        let p: *const S = &*s;
        self.out.push(s);
        p
    }
    fn back(&mut self, p: *const S) -> Option<Box<S>> {
        let i = self.out.iter().position(|s| std::ptr::eq(&**s, p))?;
        Some(self.out.swap_remove(i))
    }
}

// ---------------------------------------------------------------------------------------------
// AC-3 and E-AC-3

/// A program frame given to a caller's core.
#[repr(C)]
pub struct BdEac3Frame {
    pub bytes: *const u8,
    pub len: usize,
    /// Samples it decodes to.
    pub samples: usize,
}

/// What a caller's core gives for a frame: `channels` planes of `samples` floats, valid until
/// its `decode` returns (they are copied).
#[repr(C)]
pub struct BdCoreOut {
    pub channels: usize,
    pub labels: *const u16,
    pub samples: usize,
    pub pcm: *const *const f32,
}

/// A caller's E-AC-3 core. `decode`: 1 decoded (`out` filled), 0 not decodable, -1 it
/// panicked (the library unwinds as a panic of its own).
#[repr(C)]
pub struct BdEac3Core {
    pub ctx: *mut c_void,
    pub decode: unsafe extern "C" fn(ctx: *mut c_void, frame: *const BdEac3Frame, out: *mut BdCoreOut) -> i32,
    pub reset: unsafe extern "C" fn(ctx: *mut c_void),
    /// Called when the stream is closed (may be null).
    pub drop: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

struct HostEac3(BdEac3Core);

// the core's context is used only from the thread that owns the stream
unsafe impl Send for HostEac3 {}

impl Drop for HostEac3 {
    fn drop(&mut self) {
        if let Some(d) = self.0.drop {
            unsafe { d(self.0.ctx) }
        }
    }
}

impl eac3::Core for HostEac3 {
    fn decode(&mut self, f: &eac3::frame::ProgramFrame) -> Option<eac3::CorePcm> {
        let mut out = eac3::CorePcm::default();
        self.decode_into(f, &mut out).then_some(out)
    }

    fn decode_into(&mut self, f: &eac3::frame::ProgramFrame, out: &mut eac3::CorePcm) -> bool {
        let frame = BdEac3Frame { bytes: f.bytes.as_ptr(), len: f.bytes.len(), samples: f.samples() };
        let mut o = BdCoreOut { channels: 0, labels: std::ptr::null(), samples: 0, pcm: std::ptr::null() };
        match unsafe { (self.0.decode)(self.0.ctx, &frame, &mut o) } {
            1 => {}
            -1 => std::panic::resume_unwind(Box::new(())),
            _ => return false,
        }
        out.channels.clear();
        out.pcm.resize_with(o.channels, Vec::new);
        for c in 0..o.channels {
            let (l, p) = unsafe { (*o.labels.add(c), *o.pcm.add(c)) };
            out.channels.push(label::name(l));
            out.pcm[c].clear();
            out.pcm[c].extend_from_slice(unsafe { std::slice::from_raw_parts(p, o.samples) });
        }
        true
    }

    fn reset(&mut self) {
        unsafe { (self.0.reset)(self.0.ctx) }
    }
}

#[allow(clippy::large_enum_variant)]
enum AnyEac3 {
    Host(eac3::Source<HostEac3>),
    #[cfg(feature = "eac3-ffmpeg")]
    Ffmpeg(eac3::Source<eac3::ffmpeg::Ffmpeg>),
}

macro_rules! each_eac3 {
    ($s:expr, $v:ident => $e:expr) => {
        match $s {
            AnyEac3::Host($v) => $e,
            #[cfg(feature = "eac3-ffmpeg")]
            AnyEac3::Ffmpeg($v) => $e,
        }
    };
}

/// One AC-3 or E-AC-3 unit (`eac3::Unit`).
#[repr(C)]
pub struct BdEac3Unit {
    pub samples: usize,
    pub rate: u32,
    /// Elements: `pcm[e]` is `samples` floats, `labels[e]` its label code.
    pub elements: usize,
    pub pcm: *const *const f32,
    pub labels: *const u16,
    pub meta: BdMeta,
    pub objects: u8,
    pub dialnorm: u8,
    pub lost: u8,
    pub splice: u8,
    pub tail: usize,
    /// The element the core's LFE is in, -1 none.
    pub core_lfe: isize,
}

#[derive(Default)]
struct Eac3Slot {
    c: Option<BdEac3Unit>,
    unit: eac3::Unit,
    ptrs: Vec<*const f32>,
    labels: Vec<u16>,
    meta: Meta,
}

pub struct BdEac3 {
    src: AnyEac3,
    slots: Slots<Eac3Slot>,
}

/// The decoder's counts (`eac3::decoder::Decoder`'s and the unwrapper's).
#[repr(C)]
#[derive(Default)]
pub struct BdEac3Counts {
    pub frames: u64,
    pub core_errors: u64,
    pub joc_frames: u64,
    pub oamd_errors: u64,
    pub lost: u64,
    pub splices: u64,
    pub bursts: u64,
    pub eac3_bursts: u64,
    pub other_bursts: u64,
}

/// A stream: `core` null for the built-in core (libavcodec; null back when this build has
/// none or it cannot be opened), else the caller's.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_open(core: *const BdEac3Core) -> *mut BdEac3 {
    guard(std::ptr::null_mut(), || {
        let src = match unsafe { core.as_ref() } {
            Some(c) => AnyEac3::Host(eac3::Source::new(HostEac3(BdEac3Core { ctx: c.ctx, decode: c.decode, reset: c.reset, drop: c.drop }))),
            #[cfg(feature = "eac3-ffmpeg")]
            None => match eac3::ffmpeg::Ffmpeg::new() {
                Some(f) => AnyEac3::Ffmpeg(eac3::Source::new(f)),
                None => return std::ptr::null_mut(),
            },
            #[cfg(not(feature = "eac3-ffmpeg"))]
            None => return std::ptr::null_mut(),
        };
        Box::into_raw(Box::new(BdEac3 { src, slots: Slots::new() }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_close(h: *mut BdEac3) {
    if !h.is_null() {
        guard((), || drop(unsafe { Box::from_raw(h) }));
    }
}

unsafe fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if p.is_null() || n == 0 { &[] } else { unsafe { std::slice::from_raw_parts(p, n) } }
}

/// Captured interleaved S16_LE samples (2 or 8 channels) of the IEC 61937 carrier.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_push_s16le(h: *mut BdEac3, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        each_eac3!(&mut h.src, s => s.push_s16le(b));
        BD_OK
    })
}

/// Raw syncframes (an elementary stream); `bd_eac3_finish` at its end.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_push_syncframes(h: *mut BdEac3, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        each_eac3!(&mut h.src, s => s.push_syncframes(b));
        BD_OK
    })
}

/// What a control call does: 0 finish an elementary stream, 1 reset (a gap in the capture),
/// 2 drop the burst being gathered (a stop), 3 forget the sound held (back from a seek).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_control(h: *mut BdEac3, what: u32) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        each_eac3!(&mut h.src, s => match what {
            0 => s.finish(),
            1 => s.reset(),
            2 => s.unwrap.reset(),
            3 => s.decoder.forget_sound(),
            _ => return BD_INVALID,
        });
        BD_OK
    })
}

/// The next unit, borrowed until `bd_eac3_recycle`; null: none ready (or a panic).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_next_unit(h: *mut BdEac3) -> *const BdEac3Unit {
    let Some(h) = (unsafe { h.as_mut() }) else { return std::ptr::null() };
    guard(std::ptr::null(), || {
        let Some(u) = each_eac3!(&mut h.src, s => s.next_unit()) else { return std::ptr::null() };
        let mut s = h.slots.take();
        let n = u.labels.len();
        planes(&u.pcm, n, &mut s.ptrs);
        codes(&u.labels, &mut s.labels);
        s.meta.clear();
        for o in &u.oamd {
            s.meta.push(o);
        }
        s.c = Some(BdEac3Unit {
            samples: u.samples,
            rate: u.rate,
            elements: n,
            pcm: s.ptrs.as_ptr(),
            labels: s.labels.as_ptr(),
            meta: BdMeta::of(&s.meta),
            objects: u.objects as u8,
            dialnorm: u.dialnorm,
            lost: u.lost as u8,
            splice: u.splice as u8,
            tail: u.tail,
            core_lfe: u.core_lfe.map_or(-1, |e| e as isize),
        });
        s.unit = u;
        let p = h.slots.lend(s);
        unsafe { (*p).c.as_ref().unwrap() as *const BdEac3Unit }
    })
}

/// Hands a unit back once it has played.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_recycle(h: *mut BdEac3, u: *const BdEac3Unit) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        let Some(i) = h.slots.out.iter().position(|s| s.c.as_ref().is_some_and(|c| std::ptr::eq(c, u))) else { return BD_INVALID };
        let p: *const Eac3Slot = &*h.slots.out[i];
        let mut s = h.slots.back(p).unwrap();
        s.c = None;
        let unit = std::mem::take(&mut s.unit);
        each_eac3!(&mut h.src, src => src.recycle(unit));
        h.slots.free.push(s);
        BD_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_counts(h: *const BdEac3, out: *mut BdEac3Counts) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_ref() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        each_eac3!(&h.src, s => {
            let d = &s.decoder;
            *out = BdEac3Counts {
                frames: d.frames,
                core_errors: d.core_errors,
                joc_frames: d.joc_frames,
                oamd_errors: d.oamd_errors,
                lost: d.lost,
                splices: d.splices(),
                bursts: s.unwrap.bursts,
                eac3_bursts: s.unwrap.eac3_bursts,
                other_bursts: s.unwrap.other,
            };
        });
        BD_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_eac3_drc_db(h: *const BdEac3, mode: u8) -> f32 {
    let Some(h) = (unsafe { h.as_ref() }) else { return 0.0 };
    guard(0.0, || {
        each_eac3!(&h.src, s => {
            s.decoder.drc_db(mode)
        })
    })
}

// ---------------------------------------------------------------------------------------------
// DTS

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BdPolar {
    pub azimuth: f64,
    pub elevation: f64,
    /// 0: the element plays nowhere (its sound is zeros).
    pub valid: u8,
}

/// A DTS access unit given to a caller's core: the core frame, and the extension substream
/// when there is one (null otherwise).
#[repr(C)]
pub struct BdDtsAu {
    pub core: *const u8,
    pub core_len: usize,
    pub exss: *const u8,
    pub exss_len: usize,
}

/// What a caller's DTS core gives: `named` labelled planes, then `n_objects` object planes
/// at `objects`' directions; all valid until `decode` returns.
#[repr(C)]
pub struct BdDtsCoreOut {
    pub samples: usize,
    pub rate: u32,
    pub class: u8,
    pub fallback: u8,
    pub meta_error: u8,
    pub dialnorm_db: f32,
    pub delay_frames: f64,
    pub named: usize,
    pub labels: *const u16,
    pub n_objects: usize,
    pub objects: *const BdPolar,
    pub pcm: *const *const f32,
}

/// A caller's DTS core. `decode`: 0 decoded, 1..=7 a `dts::Fail` (Header, Core, Exss, Xll,
/// Pending, Unsupported, Panic, in that order), -1 it panicked.
#[repr(C)]
pub struct BdDtsCore {
    pub ctx: *mut c_void,
    pub decode: unsafe extern "C" fn(ctx: *mut c_void, au: *const BdDtsAu, out: *mut BdDtsCoreOut) -> i32,
    pub reset: unsafe extern "C" fn(ctx: *mut c_void),
    /// Back from a seek (may be null: `reset`).
    pub forget: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    pub drop: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

struct HostDts(BdDtsCore);

unsafe impl Send for HostDts {}

impl Drop for HostDts {
    fn drop(&mut self) {
        if let Some(d) = self.0.drop {
            unsafe { d(self.0.ctx) }
        }
    }
}

fn class_of(c: u8) -> dts::Class {
    use dts::Class::*;
    [Core, Hd, Ma, X, XImax, Auro].get(c as usize).copied().unwrap_or(Core)
}

fn class_code(c: dts::Class) -> u8 {
    use dts::Class::*;
    match c {
        Core => 0,
        Hd => 1,
        Ma => 2,
        X => 3,
        XImax => 4,
        Auro => 5,
    }
}

impl dts::Dts for HostDts {
    fn decode_into(&mut self, au: &dts::frame::Au<'_>, out: &mut dts::Decoded) -> Result<(), dts::Fail> {
        use dts::Fail::*;
        let a = BdDtsAu {
            core: au.core.as_ptr(),
            core_len: au.core.len(),
            exss: au.exss.map_or(std::ptr::null(), |e| e.as_ptr()),
            exss_len: au.exss.map_or(0, |e| e.len()),
        };
        let mut o = BdDtsCoreOut {
            samples: 0,
            rate: 0,
            class: 0,
            fallback: 0,
            meta_error: 0,
            dialnorm_db: 0.0,
            delay_frames: 0.0,
            named: 0,
            labels: std::ptr::null(),
            n_objects: 0,
            objects: std::ptr::null(),
            pcm: std::ptr::null(),
        };
        match unsafe { (self.0.decode)(self.0.ctx, &a, &mut o) } {
            0 => {}
            -1 => std::panic::resume_unwind(Box::new(())),
            k => return Err([Header, Core, Exss, Xll, Pending, Unsupported, Panic].get(k as usize - 1).copied().unwrap_or(Core)),
        }
        let ch = o.named + o.n_objects;
        out.pcm.resize_with(ch.max(out.pcm.len()), Vec::new);
        for c in 0..ch {
            out.pcm[c].clear();
            out.pcm[c].extend_from_slice(unsafe { std::slice::from_raw_parts(*o.pcm.add(c), o.samples) });
        }
        for c in 0..o.named {
            out.labels.push(label::name(unsafe { *o.labels.add(c) }));
        }
        for k in 0..o.n_objects {
            let p = unsafe { *o.objects.add(k) };
            out.objects.push((p.valid != 0).then(|| crate::Polar::new(p.azimuth, p.elevation)));
        }
        (out.samples, out.rate, out.class, out.fallback, out.meta_error, out.dialnorm_db, out.delay_frames) =
            (o.samples, o.rate, class_of(o.class), o.fallback != 0, o.meta_error != 0, o.dialnorm_db, o.delay_frames);
        Ok(())
    }

    fn reset(&mut self) {
        unsafe { (self.0.reset)(self.0.ctx) }
    }

    fn forget(&mut self) {
        match self.0.forget {
            Some(f) => unsafe { f(self.0.ctx) },
            None => self.reset(),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum AnyDts {
    Host(dts::Source<HostDts>),
    Dca(dts::Source<dts::DcaCore>),
}

macro_rules! each_dts {
    ($s:expr, $v:ident => $e:expr) => {
        match $s {
            AnyDts::Host($v) => $e,
            AnyDts::Dca($v) => $e,
        }
    };
}

/// One DTS unit (`dts::Decoded`): `named` labelled elements, then `n_objects` objects.
#[repr(C)]
pub struct BdDtsUnit {
    pub samples: usize,
    pub rate: u32,
    pub named: usize,
    pub labels: *const u16,
    pub n_objects: usize,
    pub objects: *const BdPolar,
    /// `named + n_objects` planes of `samples` floats.
    pub pcm: *const *const f32,
    /// `dts::Class`: 0 core, 1 HD, 2 MA, 3 X, 4 X IMAX, 5 Auro.
    pub class: u8,
    pub lost: u8,
    pub fallback: u8,
    pub meta_error: u8,
    pub dialnorm_db: f32,
    pub delay_frames: f64,
}

#[derive(Default)]
struct DtsSlot {
    c: Option<BdDtsUnit>,
    unit: dts::Decoded,
    ptrs: Vec<*const f32>,
    labels: Vec<u16>,
    objects: Vec<BdPolar>,
}

pub struct BdDts {
    src: AnyDts,
    slots: Slots<DtsSlot>,
}

#[repr(C)]
#[derive(Default)]
pub struct BdDtsCounts {
    pub frames: u64,
    pub silent: u64,
    pub errors: u64,
    pub fallbacks: u64,
    pub meta_errors: u64,
    pub panics: u64,
    pub bursts: u64,
    pub dts_bursts: u64,
    pub other_bursts: u64,
    pub flagged: u64,
    pub bad_prefix: u64,
    pub oversize: u64,
}

/// A stream on Kodi-style carrier `channels` at `rate`: `core` null for the built-in `dca`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_open(core: *const BdDtsCore, channels: u32, rate: u32) -> *mut BdDts {
    guard(std::ptr::null_mut(), || {
        let carrier = (channels, rate);
        let src = match unsafe { core.as_ref() } {
            Some(c) => AnyDts::Host(dts::Source::new(HostDts(BdDtsCore { ctx: c.ctx, decode: c.decode, reset: c.reset, forget: c.forget, drop: c.drop }), carrier)),
            None => AnyDts::Dca(dts::Source::new(dts::DcaCore::new(), carrier)),
        };
        Box::into_raw(Box::new(BdDts { src, slots: Slots::new() }))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_close(h: *mut BdDts) {
    if !h.is_null() {
        guard((), || drop(unsafe { Box::from_raw(h) }));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_push_s16le(h: *mut BdDts, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        each_dts!(&mut h.src, s => s.push_s16le(b));
        BD_OK
    })
}

/// A frame of an elementary stream.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_push_frame(h: *mut BdDts, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        each_dts!(&mut h.src, s => s.push_frame(b));
        BD_OK
    })
}

/// 1 reset (a gap), 2 drop the burst being gathered (a stop), 3 forget the sound held (back
/// from a seek), 4 resume a stream muted for a run of panics.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_control(h: *mut BdDts, what: u32) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        each_dts!(&mut h.src, s => match what {
            1 => s.reset(),
            2 => s.unwrap.reset(),
            3 => s.decoder.forget_sound(),
            4 => s.decoder.resume(),
            _ => return BD_INVALID,
        });
        BD_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_next_unit(h: *mut BdDts) -> *const BdDtsUnit {
    let Some(h) = (unsafe { h.as_mut() }) else { return std::ptr::null() };
    guard(std::ptr::null(), || {
        let Some(u) = each_dts!(&mut h.src, s => s.next_unit()) else { return std::ptr::null() };
        let mut s = h.slots.take();
        planes(&u.pcm, u.channels(), &mut s.ptrs);
        codes(&u.labels, &mut s.labels);
        s.objects.clear();
        s.objects.extend(u.objects.iter().map(|o| o.map_or(BdPolar::default(), |p| BdPolar { azimuth: p.azimuth, elevation: p.elevation, valid: 1 })));
        s.c = Some(BdDtsUnit {
            samples: u.samples,
            rate: u.rate,
            named: u.labels.len(),
            labels: s.labels.as_ptr(),
            n_objects: u.objects.len(),
            objects: s.objects.as_ptr(),
            pcm: s.ptrs.as_ptr(),
            class: class_code(u.class),
            lost: u.lost as u8,
            fallback: u.fallback as u8,
            meta_error: u.meta_error as u8,
            dialnorm_db: u.dialnorm_db,
            delay_frames: u.delay_frames,
        });
        s.unit = u;
        let p = h.slots.lend(s);
        unsafe { (*p).c.as_ref().unwrap() as *const BdDtsUnit }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_recycle(h: *mut BdDts, u: *const BdDtsUnit) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        let Some(i) = h.slots.out.iter().position(|s| s.c.as_ref().is_some_and(|c| std::ptr::eq(c, u))) else { return BD_INVALID };
        let p: *const DtsSlot = &*h.slots.out[i];
        let mut s = h.slots.back(p).unwrap();
        s.c = None;
        let unit = std::mem::take(&mut s.unit);
        each_dts!(&mut h.src, src => src.recycle(unit));
        h.slots.free.push(s);
        BD_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_dts_counts(h: *const BdDts, out: *mut BdDtsCounts) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_ref() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        each_dts!(&h.src, s => {
            let d = &s.decoder;
            *out = BdDtsCounts {
                frames: d.frames,
                silent: d.silent,
                errors: d.errors,
                fallbacks: d.fallbacks,
                meta_errors: d.meta_errors,
                panics: d.panics,
                bursts: s.unwrap.bursts,
                dts_bursts: s.unwrap.dts_bursts,
                other_bursts: s.unwrap.other,
                flagged: s.unwrap.flagged,
                bad_prefix: s.unwrap.bad_prefix,
                oversize: s.unwrap.oversize,
            };
        });
        BD_OK
    })
}

// ---------------------------------------------------------------------------------------------
// TrueHD

pub struct BdThd {
    d: thd::Decoding,
    labels: Vec<u16>,
}

/// The last unit decoded (`thd::Decoding::output`).
#[repr(C)]
pub struct BdThdOut {
    pub presentation: u32,
    pub rate: u32,
    pub channels: usize,
    pub samples: usize,
    /// `samples` rows of 16 samples (24-bit, in the low bits), the first `channels` of each
    /// the unit's.
    pub pcm: *const [i32; 16],
    pub labels: *const u16,
    pub is_duplicate: u8,
    pub substream_info_changed: u8,
    pub has_dialnorm: u8,
    pub dialnorm: u8,
    pub meta: BdMeta,
    pub oamd_errors: u64,
    pub substreams: usize,
    pub payloads: u64,
}

pub const BD_THD_MORE: i32 = 0;
pub const BD_THD_REJECTED: i32 = 1;
pub const BD_THD_DECODED: i32 = 2;
pub const BD_THD_FAILED: i32 = 3;

#[unsafe(no_mangle)]
pub extern "C" fn bd_thd_open() -> *mut BdThd {
    guard(std::ptr::null_mut(), || Box::into_raw(Box::new(BdThd { d: thd::Decoding::default(), labels: Vec::with_capacity(16) })))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_close(h: *mut BdThd) {
    if !h.is_null() {
        guard((), || drop(unsafe { Box::from_raw(h) }));
    }
}

/// Bytes of the stream: whole access units, or any part of them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_push(h: *mut BdThd, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        h.d.push_bytes(b);
        BD_OK
    })
}

/// 1 restart (what the extractor holds goes, decoding resumes at the next major sync),
/// 2 ask for the objects and the 7.1 beside them from the next major sync, 3 the objects alone.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_control(h: *mut BdThd, what: u32) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        match what {
            1 => h.d.restart(),
            2 => h.d.ask(thd::Want::Looking),
            3 => h.d.ask(thd::Want::Objects),
            _ => return BD_INVALID,
        }
        BD_OK
    })
}

/// The next unit (`thd::Decoding::next`): `BD_THD_*`, a panic a failed unit. `presentation`
/// gets the presentation of a unit decoded.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_next(h: *mut BdThd, waited: u8) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_THD_FAILED, || match h.d.next(waited != 0) {
        thd::Step::More => BD_THD_MORE,
        thd::Step::Rejected => BD_THD_REJECTED,
        thd::Step::Decoded(_) => BD_THD_DECODED,
        thd::Step::Failed => BD_THD_FAILED,
    })
}

/// The last unit decoded, into `out`; `BD_INVALID` when there is none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_output(h: *mut BdThd, out: *mut BdThdOut) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_mut() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        let d = &h.d;
        let Some(o) = d.output() else { return BD_INVALID };
        h.labels.clear();
        h.labels.extend(o.channel_labels.iter().map(|l| label::code(label::truehd(l))));
        *out = BdThdOut {
            presentation: d.presentation as u32,
            rate: o.sampling_frequency,
            channels: o.channel_count,
            samples: o.sample_length.min(o.pcm_data.len()),
            pcm: o.pcm_data.as_ptr(),
            labels: h.labels.as_ptr(),
            is_duplicate: o.is_duplicate as u8,
            substream_info_changed: o.substream_info_changed as u8,
            has_dialnorm: d.dialnorm.is_some() as u8,
            dialnorm: d.dialnorm.unwrap_or(0),
            meta: BdMeta::of(&d.meta),
            oamd_errors: d.oamd_errors,
            substreams: d.substreams,
            payloads: d.payloads,
        };
        BD_OK
    })
}

/// The counts alone, with or without a unit decoded: metadata payloads rejected, the last
/// major sync's substreams, payloads read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_counts(h: *const BdThd, oamd_errors: *mut u64, substreams: *mut usize, payloads: *mut u64) -> i32 {
    let Some(h) = (unsafe { h.as_ref() }) else { return BD_INVALID };
    unsafe {
        if let Some(v) = oamd_errors.as_mut() {
            *v = h.d.oamd_errors;
        }
        if let Some(v) = substreams.as_mut() {
            *v = h.d.substreams;
        }
        if let Some(v) = payloads.as_mut() {
            *v = h.d.payloads;
        }
    }
    BD_OK
}

/// Latest TrueHD bitstream DRC gain in dB (`mode`: `0` = off, `1` = line, `2` = RF/heavy).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_thd_drc_db(h: *const BdThd, mode: u8) -> f32 {
    let Some(h) = (unsafe { h.as_ref() }) else { return 0.0 };
    h.d.drc_db(mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panic inside comes back as a status, never as an unwind into the caller.
    #[test]
    fn a_panic_inside_is_a_status() {
        crate::panics::install();
        unsafe extern "C" fn panics(_: *mut c_void, _: *const BdEac3Frame, _: *mut BdCoreOut) -> i32 {
            -1
        }
        unsafe extern "C" fn nothing(_: *mut c_void) {}
        let core = BdEac3Core { ctx: std::ptr::null_mut(), decode: panics, reset: nothing, drop: None };
        unsafe {
            let h = bd_eac3_open(&core);
            assert!(!h.is_null());
            let f = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/tones-5.1.ec3")).unwrap();
            assert_eq!(bd_eac3_push_syncframes(h, f.as_ptr(), f.len()), BD_PANIC);
            bd_eac3_close(h);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// IEC 61937

/// A burst header (`iec::Burst`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BdBurst {
    pub at: usize,
    pub pc: u16,
    pub bytes: usize,
    pub end: usize,
}

/// The next burst header in `words[..n]` from `from`: 1 and `out` filled, or 0 and `out.at`
/// where to keep the words from to find one when more arrive.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_iec_next_burst(words: *const u16, n: usize, from: usize, out: *mut BdBurst) -> i32 {
    let Some(out) = (unsafe { out.as_mut() }) else { return BD_INVALID };
    let w = if words.is_null() || n == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(words, n) } };
    guard(BD_PANIC, || match crate::iec::next_burst(w, from) {
        Ok(b) => {
            *out = BdBurst { at: b.at, pc: b.pc, bytes: b.bytes, end: b.end };
            1
        }
        Err(at) => {
            *out = BdBurst { at, ..Default::default() };
            0
        }
    })
}

/// Pc's payload length in bytes given Pd (`iec::payload_bytes`).
#[unsafe(no_mangle)]
pub extern "C" fn bd_iec_payload_bytes(pc: u16, pd: u16) -> usize {
    crate::iec::payload_bytes(pc, pd)
}

/// 1 when Pc is a pause or null burst.
#[unsafe(no_mangle)]
pub extern "C" fn bd_iec_is_pause(pc: u16) -> u8 {
    crate::iec::is_pause(pc) as u8
}

/// 1 when Pc has its error flag set.
#[unsafe(no_mangle)]
pub extern "C" fn bd_iec_flagged(pc: u16) -> u8 {
    crate::iec::flagged(pc) as u8
}

/// `iec::Kind` as a code: 0 none yet, 1 PCM, 2 TrueHD, 3 E-AC-3, 4 AC-3, 5 DTS, 6 other.
fn kind_code(k: Option<crate::iec::Kind>) -> u8 {
    use crate::iec::Kind::*;
    match k {
        None => 0,
        Some(Pcm) => 1,
        Some(TrueHd) => 2,
        Some(Eac3) => 3,
        Some(Ac3) => 4,
        Some(Dts) => 5,
        Some(Other) => 6,
    }
}

/// `iec::Mark` as a code: 0 none, 1 pause, 2 data, 3 late, 4 overdue.
fn mark_code(m: Option<crate::iec::Mark>) -> u8 {
    use crate::iec::Mark::*;
    match m {
        None => 0,
        Some(Pause) => 1,
        Some(Data) => 2,
        Some(Late) => 3,
        Some(Overdue) => 4,
    }
}

/// The room a sniffer takes, in bytes, and its alignment: a caller that keeps sniffers in
/// its own memory (`bd_sniffer_init`; nothing allocated) gives that much.
#[unsafe(no_mangle)]
pub extern "C" fn bd_sniffer_size() -> usize {
    std::mem::size_of::<crate::iec::Sniffer>()
}

#[unsafe(no_mangle)]
pub extern "C" fn bd_sniffer_align() -> usize {
    std::mem::align_of::<crate::iec::Sniffer>()
}

/// A new sniffer in `mem` (`bd_sniffer_size` bytes at `bd_sniffer_align`), used as a handle
/// by the other `bd_sniffer_*` functions; it holds nothing to free, and may be copied whole
/// or initialised again. Not to be given to `bd_sniffer_close`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_sniffer_init(mem: *mut crate::iec::Sniffer, channels: u32, rate: u32) -> i32 {
    if mem.is_null() || !(mem as usize).is_multiple_of(std::mem::align_of::<crate::iec::Sniffer>()) {
        return BD_INVALID;
    }
    guard(BD_PANIC, || {
        unsafe { mem.write(crate::iec::Sniffer::new(channels, rate)) };
        BD_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn bd_sniffer_open(channels: u32, rate: u32) -> *mut crate::iec::Sniffer {
    guard(std::ptr::null_mut(), || Box::into_raw(Box::new(crate::iec::Sniffer::new(channels, rate))))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_sniffer_close(h: *mut crate::iec::Sniffer) {
    if !h.is_null() {
        guard((), || drop(unsafe { Box::from_raw(h) }));
    }
}

/// Captured S16_LE bytes; returns how many were taken before a mark (`mark`: its code), all
/// of them when none (`iec::Sniffer::push_marked`). Negative: an error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_sniffer_push(h: *mut crate::iec::Sniffer, p: *const u8, n: usize, mark: *mut u8) -> isize {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID as isize };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC as isize, || {
        let (taken, m) = h.push_marked(b);
        if let Some(out) = unsafe { mark.as_mut() } {
            *out = mark_code(m);
        }
        taken as isize
    })
}

/// What the sniffer knows of the stream (`iec::Sniffer`'s getters).
#[repr(C)]
#[derive(Default)]
pub struct BdSniffed {
    /// `kind_code`.
    pub kind: u8,
    pub pausing: u8,
    /// The bursts' period, ms; 0 when not known yet.
    pub burst_ms: f32,
    /// Words taken so far.
    pub pos: u64,
    /// Words since the last data burst's payload, or `u64::MAX` for none.
    pub since_payload: u64,
    pub bursts: u64,
    pub pauses: u64,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_sniffer_state(h: *const crate::iec::Sniffer, out: *mut BdSniffed) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_ref() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        *out = BdSniffed {
            kind: kind_code(h.kind()),
            pausing: h.pausing() as u8,
            burst_ms: h.burst_ms().unwrap_or(0.0),
            pos: h.pos(),
            since_payload: h.since_payload().unwrap_or(u64::MAX),
            bursts: h.bursts,
            pauses: h.pauses,
        };
        BD_OK
    })
}

/// Frames of a pause (or of a late stream's time) not yet taken, taken now.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_sniffer_take_pause_frames(h: *mut crate::iec::Sniffer) -> usize {
    let Some(h) = (unsafe { h.as_mut() }) else { return 0 };
    guard(0, || h.take_pause_frames())
}

/// The data bursts completed since word `from`: 1 and their first sync and payload end in
/// `start`/`end`, or 0 (`iec::Sniffer::completed_since`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_sniffer_completed_since(h: *const crate::iec::Sniffer, from: u64, start: *mut u64, end: *mut u64) -> i32 {
    let Some(h) = (unsafe { h.as_ref() }) else { return BD_INVALID };
    guard(BD_PANIC, || match h.completed_since(from) {
        Some((s, e)) => {
            unsafe {
                if let Some(v) = start.as_mut() {
                    *v = s;
                }
                if let Some(v) = end.as_mut() {
                    *v = e;
                }
            }
            1
        }
        None => 0,
    })
}

// ---------------------------------------------------------------------------------------------
// TrueHD over MAT (`mat`)

/// A MAT unwrapper (`mat::Unwrapper`).
pub struct BdMat {
    u: crate::mat::Unwrapper,
}

/// A unit (`mat::Unit`): its bytes are borrowed from the handle until the next call on it.
#[repr(C)]
pub struct BdMatUnit {
    pub bytes: *const u8,
    pub len: usize,
    pub position: u64,
    pub resynced: u8,
}

/// `mat::Counts`.
#[repr(C)]
#[derive(Default)]
pub struct BdMatCounts {
    pub frames: u64,
    pub bad_frames: u64,
    pub undecodable: u64,
    pub losses: u64,
}

impl From<crate::mat::Counts> for BdMatCounts {
    fn from(c: crate::mat::Counts) -> Self {
        Self { frames: c.frames, bad_frames: c.bad_frames, undecodable: c.undecodable, losses: c.losses }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn bd_mat_open() -> *mut BdMat {
    guard(std::ptr::null_mut(), || Box::into_raw(Box::new(BdMat { u: crate::mat::Unwrapper::new() })))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_close(h: *mut BdMat) {
    if !h.is_null() {
        guard((), || drop(unsafe { Box::from_raw(h) }));
    }
}

/// Captured S16_LE bytes of the carrier: whole words (an odd byte at the end is let go).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_push(h: *mut BdMat, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        h.u.push(b);
        BD_OK
    })
}

/// The next unit: 1 and `out` filled, 0 none until more is pushed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_next_unit(h: *mut BdMat, out: *mut BdMatUnit) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_mut() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || match h.u.next_unit() {
        Some(u) => {
            *out = BdMatUnit { bytes: u.bytes.as_ptr(), len: u.bytes.len(), position: u.position, resynced: u.resynced as u8 };
            1
        }
        None => 0,
    })
}

/// A gap in the capture: the words and body held go (a loss); the timeline goes on.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_reset(h: *mut BdMat) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        h.u.reset();
        BD_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_counts(h: *const BdMat, out: *mut BdMatCounts) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_ref() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    *out = h.u.counts().into();
    BD_OK
}

/// A major sync unit's output timing and samples per unit: 1 and both filled, or 0 (none).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_output_timing(u: *const u8, n: usize, o: *mut u16, samples: *mut u16) -> i32 {
    let u = unsafe { bytes(u, n) };
    guard(BD_PANIC, || match crate::mat::timing::output_timing(u) {
        Some((ot, m)) => {
            unsafe {
                if let Some(v) = o.as_mut() {
                    *v = ot;
                }
                if let Some(v) = samples.as_mut() {
                    *v = m;
                }
            }
            1
        }
        None => 0,
    })
}

/// The FIFO delay of output timing `o`, `n` samples per unit and input timing `t` at rate
/// `fs`, bounded by TrueHD's 75 ms, in 48 kHz frames rounded up.
#[unsafe(no_mangle)]
pub extern "C" fn bd_mat_delay_frames(o: u16, n: u16, t: u16, fs: u32) -> u64 {
    crate::mat::timing::delay_frames(o, n, t, fs)
}

/// Where body position `p` lies in Kodi's frame buffers.
#[unsafe(no_mangle)]
pub extern "C" fn bd_mat_to_buffer(p: u64) -> u64 {
    guard(0, || crate::mat::timing::to_buffer(p))
}

/// The buffer bytes a unit at body position `p` of `len` bytes took.
#[unsafe(no_mangle)]
pub extern "C" fn bd_mat_footprint(p: u64, len: usize) -> u64 {
    guard(0, || crate::mat::timing::footprint(p, len))
}

/// Unit `u` (`n` bytes) given input timing `t`, its check nibble kept right.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_set_input_timing(u: *mut u8, n: usize, t: u16) -> i32 {
    if u.is_null() {
        return BD_INVALID;
    }
    let u = unsafe { std::slice::from_raw_parts_mut(u, n) };
    guard(BD_PANIC, || {
        crate::mat::timing::set_input_timing(u, t);
        BD_OK
    })
}

/// `count` units (`units[k]`, `lens[k]` bytes) with their FIFO delay set to 0, in place.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_zero_fifo(units: *const *mut u8, lens: *const usize, count: usize) -> i32 {
    if count > 0 && (units.is_null() || lens.is_null()) {
        return BD_INVALID;
    }
    guard(BD_PANIC, || {
        let mut all: Vec<&mut [u8]> = Vec::with_capacity(count);
        for k in 0..count {
            let (p, n) = unsafe { (*units.add(k), *lens.add(k)) };
            if !p.is_null() {
                all.push(unsafe { std::slice::from_raw_parts_mut(p, n) });
            }
        }
        crate::mat::timing::zero_fifo(&mut all);
        BD_OK
    })
}

/// The room Kodi's packer model (`mat::Placement`) takes, and its alignment: it lives in the
/// caller's memory, holds nothing to free, and may be copied whole.
#[unsafe(no_mangle)]
pub extern "C" fn bd_mat_placement_size() -> usize {
    std::mem::size_of::<crate::mat::Placement>()
}

#[unsafe(no_mangle)]
pub extern "C" fn bd_mat_placement_align() -> usize {
    std::mem::align_of::<crate::mat::Placement>()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_placement_init(mem: *mut crate::mat::Placement) -> i32 {
    if mem.is_null() || !(mem as usize).is_multiple_of(std::mem::align_of::<crate::mat::Placement>()) {
        return BD_INVALID;
    }
    guard(BD_PANIC, || {
        unsafe { mem.write(crate::mat::Placement::new()) };
        BD_OK
    })
}

/// Places the next unit: 1 and its body position in `pos`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_place(h: *mut crate::mat::Placement, u: *const u8, n: usize, pos: *mut u64) -> i32 {
    let (Some(h), Some(pos)) = (unsafe { h.as_mut() }, unsafe { pos.as_mut() }) else { return BD_INVALID };
    let u = unsafe { bytes(u, n) };
    guard(BD_PANIC, || {
        *pos = h.place(u);
        1
    })
}

/// A player's side of the tracker (`mat::Host`): every function is called in the order the
/// player must act; places are the player's own, as reals. A null function is not called
/// (`mark`: place 0).
#[repr(C)]
pub struct BdMatHost {
    pub ctx: *mut c_void,
    pub silence: Option<unsafe extern "C" fn(ctx: *mut c_void, units: u64)>,
    pub quiet: Option<unsafe extern "C" fn(ctx: *mut c_void, frames: f64)>,
    pub restart: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    pub seek: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    pub cut_only: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    pub drop_carried: Option<unsafe extern "C" fn(ctx: *mut c_void, since: f64)>,
    pub mark: Option<unsafe extern "C" fn(ctx: *mut c_void) -> f64>,
    /// `has_first` 0: for a unit the decoder produced and the host plays (as sound, or as
    /// silence awaiting object metadata or for a channel count it cannot play), the host sets
    /// `*first_place` and `*has_first` to 1 (the first sound is then at that place, `offset`
    /// words before the burst); never for a duplicate, a failed unit or a decode that ends in
    /// `silence(1)`.
    pub decode: Option<unsafe extern "C" fn(ctx: *mut c_void, unit: *const u8, len: usize, offset: f64, has_first: *mut u8, first_place: *mut f64)>,
    pub reset: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

struct CHost<'a>(&'a BdMatHost);

impl crate::mat::Host for CHost<'_> {
    type Place = f64;
    fn silence(&mut self, units: u64) {
        if let Some(f) = self.0.silence {
            unsafe { f(self.0.ctx, units) }
        }
    }
    fn quiet(&mut self, frames: f64) {
        if let Some(f) = self.0.quiet {
            unsafe { f(self.0.ctx, frames) }
        }
    }
    fn restart(&mut self) {
        if let Some(f) = self.0.restart {
            unsafe { f(self.0.ctx) }
        }
    }
    fn seek(&mut self) {
        if let Some(f) = self.0.seek {
            unsafe { f(self.0.ctx) }
        }
    }
    fn cut_only(&mut self) {
        if let Some(f) = self.0.cut_only {
            unsafe { f(self.0.ctx) }
        }
    }
    fn drop_carried(&mut self, since: f64) {
        if let Some(f) = self.0.drop_carried {
            unsafe { f(self.0.ctx, since) }
        }
    }
    fn mark(&mut self) -> f64 {
        self.0.mark.map_or(0.0, |f| unsafe { f(self.0.ctx) })
    }
    fn decode(&mut self, unit: &[u8], offset: f64, first: &mut Option<(f64, f64)>) {
        let Some(f) = self.0.decode else { return };
        let mut has = first.is_some() as u8;
        let mut place = first.map_or(0.0, |x| x.0);
        unsafe { f(self.0.ctx, unit.as_ptr(), unit.len(), offset, &mut has, &mut place) };
        if first.is_none() && has != 0 {
            *first = Some((place, offset));
        }
    }
    fn reset(&mut self) {
        if let Some(f) = self.0.reset {
            unsafe { f(self.0.ctx) }
        }
    }
}

/// A MAT timeline tracker (`mat::Tracker`) and the player it drives.
pub struct BdMatTracker {
    t: crate::mat::Tracker<f64>,
    host: BdMatHost,
}

// the host's context is used only from the thread that owns the tracker
unsafe impl Send for BdMatTracker {}

/// A tracker driving `host` (copied; its context must outlive the tracker).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_open(host: *const BdMatHost) -> *mut BdMatTracker {
    let Some(host) = (unsafe { host.as_ref() }) else { return std::ptr::null_mut() };
    let host = BdMatHost { ..*host };
    guard(std::ptr::null_mut(), || Box::into_raw(Box::new(BdMatTracker { t: crate::mat::Tracker::new(), host })))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_close(h: *mut BdMatTracker) {
    if !h.is_null() {
        guard((), || drop(unsafe { Box::from_raw(h) }));
    }
}

/// Captured S16_LE bytes (whole words; an odd byte at the end is let go): every unit they
/// complete goes through the host's functions.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_push(h: *mut BdMatTracker, p: *const u8, n: usize) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    let b = unsafe { bytes(p, n) };
    guard(BD_PANIC, || {
        h.t.push(b, &mut CHost(&h.host));
        BD_OK
    })
}

/// 1 pause, 2 stop, 3 reset (a gap in the capture: the unwrapper reset, then the host's
/// `restart`, then its `reset`: selection, renderer, history, resampler, metadata wait);
/// 4 and 5 a cut in the carrier between whole bursts, every burst before it pushed
/// (`Tracker::cut`): 4 the next frame the one after the last (pause bursts put in), 5 frames
/// left out. For 4 and 5: 1 when a unit was begun before the cut and not ended, else 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_event(h: *mut BdMatTracker, what: u32) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    guard(BD_PANIC, || {
        match what {
            1 => h.t.pause(),
            2 => h.t.stop(),
            3 => h.t.reset(&mut CHost(&h.host)),
            4 | 5 => return h.t.cut(what == 4) as i32,
            _ => return BD_INVALID,
        }
        BD_OK
    })
}

/// The place the timeline was referenced at, taken: 1 and `place`, or 0 (none).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_take_reference(h: *mut BdMatTracker, place: *mut f64) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    match h.t.take_reference() {
        Some(p) => {
            if let Some(v) = unsafe { place.as_mut() } {
                *v = p;
            }
            1
        }
        None => 0,
    }
}

/// The first sound's place and offset (carrier words), taken: 1 and both, or 0 (none).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_take_first(h: *mut BdMatTracker, place: *mut f64, offset: *mut f64) -> i32 {
    let Some(h) = (unsafe { h.as_mut() }) else { return BD_INVALID };
    match h.t.take_first() {
        Some((p, o)) => {
            unsafe {
                if let Some(v) = place.as_mut() {
                    *v = p;
                }
                if let Some(v) = offset.as_mut() {
                    *v = o;
                }
            }
            1
        }
        None => 0,
    }
}

/// The FIFO delay the stream declares (48 kHz frames) and the rate it was read at: 1 and
/// both, or 0 (not known yet; `rate` still filled).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_fifo(h: *const BdMatTracker, frames: *mut u64, rate: *mut u32) -> i32 {
    let Some(h) = (unsafe { h.as_ref() }) else { return BD_INVALID };
    unsafe {
        if let Some(v) = rate.as_mut() {
            *v = h.t.fifo_rate();
        }
        match h.t.fifo_frames() {
            Some(f) => {
                if let Some(v) = frames.as_mut() {
                    *v = f;
                }
                1
            }
            None => 0,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bd_mat_tracker_counts(h: *const BdMatTracker, out: *mut BdMatCounts) -> i32 {
    let (Some(h), Some(out)) = (unsafe { h.as_ref() }, unsafe { out.as_mut() }) else { return BD_INVALID };
    *out = h.t.counts().into();
    BD_OK
}

#[cfg(test)]
mod mat_tests {
    use super::*;

    #[derive(Default)]
    struct Seen {
        decoded: usize,
        silence: u64,
        marks: usize,
    }

    unsafe extern "C" fn decode(ctx: *mut c_void, _: *const u8, _: usize, _: f64, has: *mut u8, place: *mut f64) {
        let s = unsafe { &mut *(ctx as *mut Seen) };
        s.decoded += 1;
        unsafe {
            if *has == 0 {
                *has = 1;
                *place = 1234.5;
            }
        }
    }
    unsafe extern "C" fn silence(ctx: *mut c_void, k: u64) {
        unsafe { (*(ctx as *mut Seen)).silence += k };
    }
    unsafe extern "C" fn mark(ctx: *mut c_void) -> f64 {
        let s = unsafe { &mut *(ctx as *mut Seen) };
        s.marks += 1;
        s.marks as f64
    }

    #[test]
    fn a_tracker_through_the_c_abi_decodes_every_unit() {
        let units = crate::mat::testing::units(&crate::mat::testing::fixture("fba_2ch.mlp"));
        let cap = crate::mat::testing::placed(&units, &crate::mat::packer::place_all(&units), true);
        let mut seen = Seen::default();
        let host = BdMatHost {
            ctx: &mut seen as *mut Seen as *mut c_void,
            silence: Some(silence),
            quiet: None,
            restart: None,
            seek: None,
            cut_only: None,
            drop_carried: None,
            mark: Some(mark),
            decode: Some(decode),
            reset: None,
        };
        unsafe {
            let h = bd_mat_tracker_open(&host);
            assert!(!h.is_null());
            for c in cap.chunks(30720) {
                assert_eq!(bd_mat_tracker_push(h, c.as_ptr(), c.len()), BD_OK);
            }
            let (mut place, mut offset) = (0.0, 1.0);
            assert_eq!(bd_mat_tracker_take_first(h, &mut place, &mut offset), 1);
            assert_eq!(place, 1234.5);
            assert_eq!(bd_mat_tracker_take_reference(h, &mut place), 1);
            assert_eq!(place, 1.0, "the reference is the first mark");
            let (mut frames, mut rate) = (0, 0);
            assert_eq!(bd_mat_tracker_fifo(h, &mut frames, &mut rate), 1);
            assert_eq!(rate, 48000);
            let mut c = BdMatCounts::default();
            assert_eq!(bd_mat_tracker_counts(h, &mut c), BD_OK);
            assert_eq!(c.frames, cap.len() as u64 / 61440);
            assert_eq!(bd_mat_tracker_event(h, 9), BD_INVALID);
            bd_mat_tracker_close(h);
        }
        assert_eq!(seen.decoded, units.len());
        assert_eq!(seen.silence, 0);
    }

    #[test]
    fn an_unwrapper_and_a_placement_through_the_c_abi() {
        let units = crate::mat::testing::units(&crate::mat::testing::fixture("fba_176k.mlp"));
        let mut mem = std::mem::MaybeUninit::<crate::mat::Placement>::uninit();
        assert_eq!(bd_mat_placement_size(), std::mem::size_of_val(&mem));
        let pos: Vec<u64> = unsafe {
            assert_eq!(bd_mat_placement_init(mem.as_mut_ptr()), BD_OK);
            units
                .iter()
                .map(|u| {
                    let mut p = 0;
                    assert_eq!(bd_mat_place(mem.as_mut_ptr(), u.as_ptr(), u.len(), &mut p), 1);
                    p
                })
                .collect()
        };
        assert_eq!(pos, crate::mat::packer::place_all(&units));
        let cap = crate::mat::testing::placed(&units, &pos, true);
        unsafe {
            let h = bd_mat_open();
            let mut n = 0;
            let mut u = BdMatUnit { bytes: std::ptr::null(), len: 0, position: 0, resynced: 0 };
            for c in cap.chunks(61440) {
                bd_mat_push(h, c.as_ptr(), c.len());
                while bd_mat_next_unit(h, &mut u) == 1 {
                    assert_eq!(std::slice::from_raw_parts(u.bytes, u.len), &units[n][..]);
                    assert_eq!(u.position, pos[n]);
                    n += 1;
                }
            }
            assert_eq!(n, units.len());
            let (mut o, mut m) = (0, 0);
            assert_eq!(bd_mat_output_timing(units[0].as_ptr(), units[0].len(), &mut o, &mut m), 1);
            assert_eq!((o, m), (20480, 160));
            bd_mat_close(h);
        }
    }
}
