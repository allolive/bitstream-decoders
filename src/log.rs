// SPDX-License-Identifier: LGPL-3.0-or-later
//! The decoders' few log lines (a stream defect said once, FFmpeg's own messages): to the
//! caller's sink when it gave one (`set_sink`), which must never block; to stderr otherwise.
//! A line is formatted on the stack (at most `LINE` bytes, the rest cut), nothing allocated.

use std::fmt::{self, Write};
use std::sync::atomic::{AtomicPtr, Ordering};

/// The longest line said, in bytes.
pub const LINE: usize = 512;

/// The caller's sink: a line (UTF-8, not terminated) and its length.
pub type Sink = extern "C" fn(*const u8, usize);

static SINK: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

/// Lines go to `sink` from now on (`None`: to stderr).
pub fn set_sink(sink: Option<Sink>) {
    SINK.store(sink.map_or(std::ptr::null_mut(), |f| f as *mut ()), Ordering::Release);
}

struct Buf {
    b: [u8; LINE],
    n: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = LINE - self.n;
        let mut take = s.len().min(room);
        // whole characters only
        while take < s.len() && !s.is_char_boundary(take) {
            take -= 1;
        }
        self.b[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

pub fn say(args: fmt::Arguments) {
    let mut buf = Buf { b: [0; LINE], n: 0 };
    let _ = buf.write_fmt(args);
    let p = SINK.load(Ordering::Acquire);
    if p.is_null() {
        eprintln!("{}", String::from_utf8_lossy(&buf.b[..buf.n]));
    } else {
        // SAFETY: only ever stored from a `Sink`
        let f: Sink = unsafe { std::mem::transmute::<*mut (), Sink>(p) };
        f(buf.b.as_ptr(), buf.n);
    }
}
