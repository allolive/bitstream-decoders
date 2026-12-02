// SPDX-License-Identifier: LGPL-3.0-or-later
//! The shared library's allocator: the caller's, when it hands its allocation functions to
//! `bd_init` before the library has allocated anything (so its own accounting sees what the
//! decoders allocate); the system's otherwise. The choice is made once, at the first
//! allocation or at `bd_init`, whichever comes first, and never changes: no block is ever
//! freed by an allocator other than the one that made it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

pub type Alloc = unsafe extern "C" fn(size: usize, align: usize) -> *mut u8;
pub type Dealloc = unsafe extern "C" fn(ptr: *mut u8, size: usize, align: usize);
pub type Realloc = unsafe extern "C" fn(ptr: *mut u8, size: usize, align: usize, new_size: usize) -> *mut u8;

const UNSET: u8 = 0;
const SYSTEM: u8 = 1;
const HOST: u8 = 2;
/// Being set by `set` (another thread's first allocation waits it out).
const SETTING: u8 = 3;

static STATE: AtomicU8 = AtomicU8::new(UNSET);
static ALLOC: AtomicUsize = AtomicUsize::new(0);
static DEALLOC: AtomicUsize = AtomicUsize::new(0);
static REALLOC: AtomicUsize = AtomicUsize::new(0);

/// The caller's functions from now on; false when the library has allocated already (the
/// system's then stay).
pub fn set(alloc: Alloc, dealloc: Dealloc, realloc: Realloc) -> bool {
    if STATE.compare_exchange(UNSET, SETTING, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return STATE.load(Ordering::Acquire) == HOST;
    }
    ALLOC.store(alloc as usize, Ordering::Relaxed);
    DEALLOC.store(dealloc as usize, Ordering::Relaxed);
    REALLOC.store(realloc as usize, Ordering::Relaxed);
    STATE.store(HOST, Ordering::Release);
    true
}

fn host() -> bool {
    loop {
        match STATE.load(Ordering::Acquire) {
            HOST => return true,
            SYSTEM => return false,
            UNSET => {
                if STATE.compare_exchange(UNSET, SYSTEM, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    return false;
                }
            }
            _ => std::hint::spin_loop(),
        }
    }
}

struct Forward;

unsafe impl GlobalAlloc for Forward {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if host() {
            let f: Alloc = unsafe { std::mem::transmute(ALLOC.load(Ordering::Relaxed)) };
            unsafe { f(l.size(), l.align()) }
        } else {
            unsafe { System.alloc(l) }
        }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if host() {
            let f: Dealloc = unsafe { std::mem::transmute(DEALLOC.load(Ordering::Relaxed)) };
            unsafe { f(p, l.size(), l.align()) }
        } else {
            unsafe { System.dealloc(p, l) }
        }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if host() {
            let f: Realloc = unsafe { std::mem::transmute(REALLOC.load(Ordering::Relaxed)) };
            unsafe { f(p, l.size(), l.align(), n) }
        } else {
            unsafe { System.realloc(p, l, n) }
        }
    }
}

#[cfg(not(test))]
#[global_allocator]
static A: Forward = Forward;
