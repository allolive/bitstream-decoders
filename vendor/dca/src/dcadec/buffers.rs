// SPDX-License-Identifier: LGPL-2.1-or-later
// Modified 2026-11 by the bitstream-decoders contributors: see VENDORED.md.
//
// Sample buffers kept from one frame to the next, so that a stream whose
// layout does not change decodes without allocating per frame.

/// The most buffers a pool keeps. By reading, the busiest pool is the XLL
/// decoder's: three channel sets of up to eight channels (a stream's
/// hierarchical downmix sets) with an LSB buffer each is 48, plus the six
/// extension waveforms of an alternate profile, 54; the core's pool holds
/// at most the 12 speaker slots and the six extension channels. So the
/// bound is above any working set a real stream has, which keeps the
/// steady state free of allocation, and below what a stream of changing
/// layouts could pile up.
const MAX_KEPT: usize = 64;

/// The largest buffer, in samples, a pool takes back: twice the 16384 an
/// XLL frame is accepted to have (`xll.rs`, `nframesamples`), the factor
/// leaving room for the growth of a buffer that was resized once. A
/// bigger one is a buffer a damaged header asked for; it is freed instead
/// of being kept (at most 128 KiB each).
const MAX_SAMPLES: usize = 32768;

/// A returned buffer more than this many times longer than the one now
/// asked for was sized by a larger layout: it gives its room back (one
/// reallocation after the layout change, none while the layout holds).
const SHRINK_RATIO: usize = 4;

/// Channel buffers no longer in use. A decoder hands every buffer it drops
/// back here and draws the next frame's from here, so once the first frames
/// have sized them the pool turns over the same allocations.
#[derive(Default)]
pub(crate) struct BufferPool(Vec<Vec<i32>>);

impl BufferPool {
    /// A buffer of `len` zeros, on a returned allocation when there is one.
    pub(crate) fn zeroed(&mut self, len: usize) -> Vec<i32> {
        let mut buffer = self.0.pop().unwrap_or_default();
        buffer.clear();
        if buffer.capacity() > SHRINK_RATIO * len.max(1024) {
            buffer.shrink_to(len);
        }
        buffer.resize(len, 0);
        buffer
    }

    /// Keep `buffer`'s allocation for a later [`Self::zeroed`].
    pub(crate) fn give(&mut self, buffer: Vec<i32>) {
        let capacity = buffer.capacity();
        if capacity != 0 && capacity <= MAX_SAMPLES && self.0.len() < MAX_KEPT {
            self.0.push(buffer);
        }
    }

    /// [`Self::give`] every buffer of `buffers`, leaving it empty (its own
    /// capacity kept).
    pub(crate) fn give_all(&mut self, buffers: &mut Vec<Vec<i32>>) {
        for buffer in buffers.drain(..) {
            self.give(buffer);
        }
    }

    /// [`Self::give`] every buffer of a speaker-indexed set, leaving each
    /// slot `None`.
    pub(crate) fn give_slots(&mut self, slots: &mut [Option<Vec<i32>>]) {
        for slot in slots {
            if let Some(buffer) = slot.take() {
                self.give(buffer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BufferPool, MAX_KEPT, MAX_SAMPLES};

    #[test]
    fn returned_buffers_come_back_zeroed() {
        let mut pool = BufferPool::default();
        let mut buffer = pool.zeroed(4);
        buffer.copy_from_slice(&[1, 2, 3, 4]);
        let pointer = buffer.as_ptr();
        pool.give(buffer);
        let again = pool.zeroed(3);
        assert_eq!(again, [0, 0, 0]);
        assert_eq!(again.as_ptr(), pointer, "the allocation is reused");
        pool.give(Vec::new());
        assert!(pool.0.is_empty(), "an empty vector is not worth keeping");
    }

    #[test]
    fn the_pool_is_bounded_and_gives_back_room_a_layout_no_longer_needs() {
        let mut pool = BufferPool::default();
        // too many buffers: the extra ones are freed
        for _ in 0..MAX_KEPT + 10 {
            pool.give(vec![0; 8]);
        }
        assert_eq!(pool.0.len(), MAX_KEPT);
        // a buffer past the bound is freed
        let mut pool = BufferPool::default();
        pool.give(Vec::with_capacity(MAX_SAMPLES + 1));
        assert!(pool.0.is_empty());
        // a big buffer drawn for a much shorter layout shrinks, once
        let mut pool = BufferPool::default();
        pool.give(Vec::with_capacity(16384));
        let small = pool.zeroed(2048);
        assert!(small.capacity() < 16384);
        assert_eq!(small.len(), 2048);
        // the same layout again keeps its allocation
        let pointer = small.as_ptr();
        pool.give(small);
        let again = pool.zeroed(2048);
        assert_eq!(again.as_ptr(), pointer);
    }
}
