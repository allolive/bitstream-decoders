// SPDX-License-Identifier: LGPL-3.0-or-later
//! Where the E-AC-3 decode thread's time goes outside the QMF and the upmix:
//! framing, the EMDF scan, JOC and OAMD reading, per second of audio of a
//! real stream .
//!
//!     cargo run --release --example codecs_split FILE.ec3

use bitstream_decoders::eac3::frame::{self, Framer};
use bitstream_decoders::eac3::joc::{Joc, Sparse};
use bitstream_decoders::eac3::{emdf, oamd};
use std::hint::black_box;
use std::time::Instant;

fn main() {
    let path = std::env::args().nth(1).expect("FILE.ec3");
    let data = std::fs::read(path).unwrap();
    let mut fr = Framer::default();
    let mut frames: Vec<_> = frame::syncframes(&data).filter_map(|s| fr.push(s)).collect();
    frames.extend(fr.flush());
    let audio = frames.iter().map(|f| f.samples()).sum::<usize>() as f64 / 48000.0;
    let per_s = |t: Instant, reps: usize| t.elapsed().as_secs_f64() * 1000.0 / audio / reps as f64;
    const REPS: usize = 5;

    let t = Instant::now();
    for _ in 0..REPS {
        let mut fr = Framer::default();
        for s in frame::syncframes(&data) {
            if let Some(f) = fr.push(s) {
                fr.recycle(black_box(f));
            }
        }
    }
    println!("framing        {:7.3} ms/s", per_s(t, REPS));

    let mut p = emdf::Payloads::default();
    let t = Instant::now();
    let mut found = 0;
    for _ in 0..REPS {
        for f in &frames {
            found += emdf::find_into(black_box(f.carrier().1), &mut p) as usize;
        }
    }
    println!("emdf scan      {:7.3} ms/s ({} of {} frames)", per_s(t, REPS), found / REPS, frames.len());

    let payloads: Vec<_> = frames.iter().filter_map(|f| emdf::find(f.carrier().1)).collect();
    let mut j = Joc::with_room();
    let t = Instant::now();
    for _ in 0..REPS {
        for ps in &payloads {
            for q in ps.iter().filter(|q| q.id == emdf::JOC) {
                let _ = black_box(j.read(&q.bytes, Sparse::Zero));
            }
        }
    }
    println!("joc read       {:7.3} ms/s", per_s(t, REPS));

    let t = Instant::now();
    for _ in 0..REPS {
        for ps in &payloads {
            for q in ps.iter().filter(|q| q.id == emdf::OAMD) {
                black_box(oamd::parse(&q.bytes));
            }
        }
    }
    println!("oamd parse     {:7.3} ms/s", per_s(t, REPS));
}
