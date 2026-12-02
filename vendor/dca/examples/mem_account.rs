// SPDX-License-Identifier: LGPL-2.1-or-later
// Added 2026-11 by the bitstream-decoders contributors: see VENDORED.md.
//
// What the DTS-HD decoder holds on the heap, by the allocator's own count:
// the bytes live after the decoder is made, after frame 0 (which sizes
// everything), after the last of N frames of a raw [core][exss][core][exss]...
// stream (the file `ffmpeg -i film.mkv -map 0:a:0 -c copy -f dts out.dts`
// writes), the most the heap held on the way, and the allocations a frame
// makes once the decoder is warm (zero in steady state is the goal). The
// output frame's own buffers (`HdFrame`) are counted apart from the
// decoder's: the decoder's share is what is live minus the frame's.
//
// Usage:
//   cargo run --release --example mem_account -- <in.dts> [frames]
//
// The `BufferPool` and the XLL channel sets are private, so they are
// measured as part of the decoder.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Read;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use dca::hd::HdError;
use dca::parser::parse_header;
use dca::{HdDecoder, HdFrame, exss_substream_size};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    CALLS.fetch_add(1, Relaxed);
    let now = LIVE.fetch_add(by, Relaxed) + by;
    PEAK.fetch_max(now, Relaxed);
}

// SAFETY: every method forwards to the system allocator unchanged and only
// keeps counts beside it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            CALLS.fetch_add(1, Relaxed);
            if new >= l.size() {
                let now = LIVE.fetch_add(new - l.size(), Relaxed) + new - l.size();
                PEAK.fetch_max(now, Relaxed);
            } else {
                LIVE.fetch_sub(l.size() - new, Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

fn kib(b: usize) -> f64 {
    b as f64 / 1024.0
}

/// The heap a frame's public buffers hold, by capacity.
fn frame_bytes(f: &HdFrame) -> usize {
    let mut n = f.samples.capacity() * size_of::<Option<Vec<f32>>>();
    n += f.samples.iter().flatten().map(|c| c.capacity() * 4).sum::<usize>();
    n += f.x_payload.capacity();
    n += f.x_samples.capacity() * size_of::<Vec<f32>>();
    n += f.x_samples.iter().map(|c| c.capacity() * 4).sum::<usize>();
    n += f.exss_descriptor_tail.capacity();
    n
}

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: mem_account <in.dts> [frames]");
    let frames: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(200);
    let mut bytes = Vec::new();
    std::fs::File::open(&path).expect("open").read_to_end(&mut bytes).expect("read");

    dca::warm_up();
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    let mut dec = HdDecoder::new();
    let mut frame = HdFrame::default();
    println!("decoder made: {:.1} KiB live", kib(LIVE.load(Relaxed) - base));

    let (mut off, mut n) = (0usize, 0usize);
    let mut first_live = 0usize;
    let mut worst_calls = 0usize;
    let mut steady_calls = 0usize;
    let mut steady_frames = 0usize;
    let mut worst_frame = 0usize;
    while off + 18 < bytes.len() && n < frames {
        let Ok(core) = parse_header(&bytes[off..]) else { break };
        let exss_off = off + core.frame_size;
        if exss_off + 4 > bytes.len() {
            break;
        }
        let Some(exss_len) = exss_substream_size(&bytes[exss_off..]) else { break };
        let end = exss_off + exss_len;
        if end > bytes.len() {
            break;
        }
        let calls = CALLS.load(Relaxed);
        match dec.decode_into(&bytes[off..exss_off], &bytes[exss_off..end], &mut frame) {
            Ok(()) => {}
            Err(HdError::Pending) => dec.fallback_to_core(&mut frame),
            Err(_) => {}
        }
        let made = CALLS.load(Relaxed) - calls;
        if n == 0 {
            first_live = LIVE.load(Relaxed) - base;
            println!("after frame 0: {:.1} KiB live ({} allocation calls in the frame)", kib(first_live), made);
        } else if n >= 8 {
            steady_calls += made;
            steady_frames += 1;
            worst_calls = worst_calls.max(made);
        }
        worst_frame = worst_frame.max(frame_bytes(&frame));
        n += 1;
        off = end;
    }
    let live = LIVE.load(Relaxed) - base;
    let fb = frame_bytes(&frame);
    println!(
        "after {n} frames: {:.1} KiB live in all, of which the output frame {:.1} KiB (largest {:.1} KiB), the decoder {:.1} KiB",
        kib(live),
        kib(fb),
        kib(worst_frame),
        kib(live.saturating_sub(fb))
    );
    println!("peak heap over the run: {:.1} KiB above the starting point", kib(PEAK.load(Relaxed) - base));
    println!("growth after frame 0: {:+.1} KiB", kib(live) - kib(first_live));
    if steady_frames > 0 {
        println!(
            "steady state (frames 8..): {:.2} allocation calls a frame on average, at most {}",
            steady_calls as f64 / steady_frames as f64,
            worst_calls
        );
    }
    drop(dec);
    println!("decoder dropped: {:.1} KiB still live (the frame's {:.1} KiB included)", kib(LIVE.load(Relaxed) - base), kib(fb));
}
