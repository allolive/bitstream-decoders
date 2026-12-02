// SPDX-License-Identifier: LGPL-3.0-or-later
//! Panics a decoder may raise on a corrupt stream, caught where they happen: what runs
//! `quietly` is counted, never printed (a corrupt stream can panic every frame, on a thread
//! that must not block on a lock to say so).

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static CAUGHT: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// `f`, a panic in it caught and counted (`caught`) rather than reported.
pub fn quietly<R>(f: impl FnOnce() -> R) -> std::thread::Result<R> {
    let was = QUIET.replace(true);
    let r = catch_unwind(AssertUnwindSafe(f));
    QUIET.set(was);
    r
}

/// Whether the calling thread is running something `quietly`.
pub fn is_quiet() -> bool {
    QUIET.with(Cell::get)
}

/// The panics caught quietly since the start.
pub fn caught() -> u64 {
    CAUGHT.load(Relaxed)
}

/// The library's panic hook (the C ABI installs it once): a panic under `quietly` is
/// counted; any other is said through `log` (never to a terminal the caller does not own).
pub fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            if is_quiet() {
                CAUGHT.fetch_add(1, Relaxed);
            } else {
                crate::log::say(format_args!("panic: {info}"));
            }
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_run_quietly_is_counted_and_returned() {
        install();
        let before = caught();
        let r = std::thread::spawn(|| (quietly(|| -> u8 { panic!("a corrupt payload") }).is_err(), is_quiet())).join().unwrap();
        assert_eq!(r, (true, false), "caught, and quiet no longer");
        assert!(caught() > before);
    }
}
