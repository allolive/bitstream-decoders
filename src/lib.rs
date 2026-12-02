// SPDX-License-Identifier: LGPL-3.0-or-later
//! Decoders for the bitstreams a media player passes through over IEC 61937 (S/PDIF and
//! HDMI bitstream framing), and for their elementary streams: TrueHD (MLP) with its Atmos
//! object metadata, AC-3 and E-AC-3 with Joint Object Coding, DTS, DTS-HD High Resolution and
//! Master Audio, DTS:X and Auro-3D. What comes out is what a renderer needs to play the stream
//! in time: PCM per element at the stream's rate, what each element is (a channel label, a
//! bed, an object and where it is, as the stream says it), the stream's metadata (dialogue
//! level, object metadata updates and their timing) and the decoders' timing facts. Nothing
//! here renders: placing elements on speakers or ears is the caller's.
//!
//! The Rust API is the modules below; the C ABI (`capi`, feature `capi`) is what
//! `libbitstream_decoders.so` exports, declared in `include/bitstream_decoders.h`.

pub mod dts;
pub mod eac3;
pub mod iec;
pub mod label;
pub mod log;
pub mod mat;
pub mod meta;
pub mod panics;
pub mod pcm;
pub mod thd;


#[cfg(feature = "capi")]
pub mod capi;
#[cfg(feature = "capi")]
#[cfg_attr(test, allow(dead_code))]
mod host_alloc;

/// A direction a stream gives an element, as it gives it: azimuth (degrees, negative to the
/// left) and elevation (degrees, up). Where that is in a room is the renderer's to say.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Polar {
    pub azimuth: f64,
    pub elevation: f64,
}

impl Polar {
    pub fn new(azimuth: f64, elevation: f64) -> Self {
        Self { azimuth, elevation }
    }
}

/// Allocations and frees on the calling thread, for the unit tests of code whose helpers are
/// the crate's own.
#[cfg(test)]
pub(crate) mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    struct Counting;
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    std::thread_local! {
        static ON: Cell<bool> = const { Cell::new(false) };
    }

    fn seen() {
        if ON.with(Cell::get) {
            COUNT.fetch_add(1, Relaxed);
        }
    }

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            seen();
            unsafe { System.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            seen();
            unsafe { System.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
            seen();
            unsafe { System.realloc(p, l, n) }
        }
    }

    #[global_allocator]
    static A: Counting = Counting;

    /// One counting at a time in the process: the count is one for every thread.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub fn count(f: impl FnOnce()) -> usize {
        let _only = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let before = COUNT.load(Relaxed);
        ON.with(|o| o.set(true));
        f();
        ON.with(|o| o.set(false));
        COUNT.load(Relaxed) - before
    }
}
