// SPDX-License-Identifier: LGPL-2.1-or-later
// Added 2026-11 by the bitstream-decoders contributors: see VENDORED.md.
//
// Time the DTS-HD decoder on a raw [core][exss][core][exss]... stream, the
// file `ffmpeg -i film.mkv -map 0:a:0 -c copy -f dts out.dts` writes, and
// optionally dump the decoded bed to compare with ffmpeg.
//
// Usage:
//   cargo run --release --example bench_decode -- <in.dts> [--passes N] [--dump out.f32]
//
// It prints, for the frames that decoded: the mean, 99th percentile and
// maximum decode time per frame, the share of one core a real-time stream
// needs (decode time / frame duration), and the counts of lossless, fallback
// and failed frames. `--dump` writes the first pass's 7.1 bed as interleaved
// f32le in ffmpeg's order (FL FR FC LFE BL BR SL SR), for
//   ffmpeg -i in.dts -f f32le -c:a pcm_f32le -ac 8 ref.f32
// (compare the integer 24-bit values, not the floats: ffmpeg's dca decoder
// returns planar float for this stream, this one the same samples / 2^23).

use std::io::{Read, Write};
use std::time::Instant;

use dca::hd::HdError;
use dca::parser::parse_header;
use dca::{HdDecoder, HdFrame, exss_substream_size};

// DCA speaker indices: C=0 L=1 R=2 Ls=3 Rs=4 LFE=5 Lsr=7 Rsr=8; the side pair
// Lss/Rss is already placed in the Ls/Rs slots by the decoder.
const FFMPEG_ORDER: [usize; 8] = [1, 2, 0, 5, 7, 8, 3, 4];

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: bench_decode <in.dts> [--passes N] [--dump out.f32]");
    let mut passes = 3usize;
    let mut dump: Option<String> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--passes" => passes = args.next().and_then(|s| s.parse().ok()).expect("--passes N"),
            "--dump" => dump = Some(args.next().expect("--dump file")),
            other => panic!("unknown argument {other}"),
        }
    }

    let mut bytes = Vec::new();
    std::fs::File::open(&path).expect("open").read_to_end(&mut bytes).expect("read");

    dca::warm_up();
    let mut out = dump.as_ref().map(|p| std::io::BufWriter::new(std::fs::File::create(p).expect("create dump")));

    for pass in 0..passes {
        let mut dec = HdDecoder::new();
        let mut frame = HdFrame::default();
        let mut times: Vec<f64> = Vec::new();
        let (mut lossless, mut fallback, mut failed, mut pending) = (0usize, 0usize, 0usize, 0usize);
        let mut samples_per_frame = 0usize;
        let mut rate = 48_000u32;
        let mut off = 0usize;
        while off + 18 < bytes.len() {
            let Ok(core) = parse_header(&bytes[off..]) else { break };
            let exss_off = off + core.frame_size;
            if exss_off + 4 > bytes.len() {
                break;
            }
            let Some(exss_len) = exss_substream_size(&bytes[exss_off..]) else {
                break;
            };
            let end = exss_off + exss_len;
            if end > bytes.len() {
                break;
            }
            let started = Instant::now();
            let result = dec.decode_into(&bytes[off..exss_off], &bytes[exss_off..end], &mut frame);
            let took = started.elapsed().as_secs_f64();
            match result {
                Ok(()) => {
                    times.push(took);
                    if frame.lossless {
                        lossless += 1;
                    }
                    rate = frame.sample_rate;
                    samples_per_frame = frame.samples.iter().flatten().map(|c| c.len()).max().unwrap_or(0);
                }
                Err(HdError::Pending) => {
                    pending += 1;
                    dec.fallback_to_core(&mut frame);
                    fallback += 1;
                }
                Err(_) => {
                    failed += 1;
                }
            }
            if pass == 0 {
                if let Some(w) = out.as_mut() {
                    for s in 0..samples_per_frame {
                        for &spkr in &FFMPEG_ORDER {
                            let v = frame
                                .samples
                                .get(spkr)
                                .and_then(|c| c.as_ref())
                                .and_then(|c| c.get(s))
                                .copied()
                                .unwrap_or(0.0);
                            w.write_all(&v.to_le_bytes()).expect("write dump");
                        }
                    }
                }
            }
            off = end;
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = times.len().max(1);
        let mean = times.iter().sum::<f64>() / n as f64;
        let p99 = times.get((n * 99 / 100).min(n - 1)).copied().unwrap_or(0.0);
        let max = times.last().copied().unwrap_or(0.0);
        let frame_s = samples_per_frame as f64 / rate as f64;
        println!(
            "pass {pass}: {} frames ({lossless} lossless, {fallback} fallback, {pending} pending, {failed} failed) | per frame: mean {:.1} us, p99 {:.1} us, max {:.1} us | one core needed for real time: {:.2}% (mean) {:.2}% (p99)",
            times.len(),
            mean * 1e6,
            p99 * 1e6,
            max * 1e6,
            100.0 * mean / frame_s.max(1e-9),
            100.0 * p99 / frame_s.max(1e-9),
        );
    }
}
