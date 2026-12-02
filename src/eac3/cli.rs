// SPDX-License-Identifier: LGPL-3.0-or-later
//! `eac3-tool`: the decoder on files, to look at a stream and check it
//! without the box. Input is a raw E-AC-3 stream (`ffmpeg -i X -map 0:a:0
//! -c copy -f eac3 X.ec3`) or, with `--iec`, a capture of Kodi's passthrough
//! (S16_LE, IEC 61937 bursts).
// without a core decoder only `main` remains, to say so
#![cfg_attr(not(feature = "eac3-ffmpeg"), allow(dead_code, unused_imports))]

use super::{Source, frame, qmf, validate};
use std::time::Instant;

/// Seconds this thread has run on a CPU (Linux), else wall time: a loaded
/// machine stretches wall time, not this.
fn cpu_seconds(wall: Instant) -> f64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|ns| ns * 1e-9)
        .unwrap_or_else(|| wall.elapsed().as_secs_f64())
}

const USAGE: &str = "usage: eac3-tool info FILE [SECONDS]
       eac3-tool decode FILE OUT.wav [--iec]
       eac3-tool validate FILE
       eac3-tool bench FILE";

pub fn main(args: &[String]) -> i32 {
    match run(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("eac3-tool: {e}");
            1
        }
    }
}

#[cfg(not(feature = "eac3-ffmpeg"))]
fn run(_: &[String]) -> Result<(), String> {
    Err("built without the eac3-ffmpeg feature: no core decoder".into())
}

#[cfg(feature = "eac3-ffmpeg")]
fn run(args: &[String]) -> Result<(), String> {
    use super::ffmpeg::Ffmpeg;
    let arg = |i: usize| args.get(i).ok_or_else(|| USAGE.to_string());
    let read = |p: &String| std::fs::read(p).map_err(|e| format!("{p}: {e}"));
    let core = || Ffmpeg::new().ok_or("libavcodec has no E-AC-3 decoder");
    match arg(0)?.as_str() {
        "info" => {
            let data = read(arg(1)?)?;
            let every: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5.0);
            info(&data, every, core()?)
        }
        "decode" => {
            let data = read(arg(1)?)?;
            let mut src = Source::new(core()?);
            if args.iter().any(|a| a == "--iec") {
                for piece in data.chunks(4096) {
                    src.push_s16le(piece);
                }
            } else {
                src.push_syncframes(&data);
                src.finish();
            }
            decode(&mut src, arg(2)?)
        }
        "validate" => validate(&read(arg(1)?)?, core()?, core()?),
        "bench" => bench(&read(arg(1)?)?, core()?, core()?),
        _ => Err(USAGE.into()),
    }
}

fn frames(data: &[u8]) -> Vec<frame::ProgramFrame> {
    let mut fr = frame::Framer::default();
    let mut v: Vec<_> = frame::split(data).into_iter().filter_map(|s| fr.push(s)).collect();
    v.extend(fr.flush());
    v
}

/// Object count, program and, every `every` seconds, each audible object's level and position.
fn info<C: super::Core>(data: &[u8], every: f64, core: C) -> Result<(), String> {
    let mut src = Source::new(core);
    src.push_syncframes(data);
    src.finish();
    let (mut t, mut next) = (0usize, 0.0);
    let mut first = true;
    while let Some(u) = src.next_unit() {
        let secs = t as f64 / 48000.0;
        t += u.samples;
        if first {
            first = false;
            let md = u.oamd.first();
            println!(
                "elements {} ({}), objects decoded: {}, OAMD object_count {:?}, beds {:?}",
                u.pcm.len(),
                u.labels.join(" "),
                u.objects,
                md.map(|m| m.object_count),
                md.map(|m| m.program_assignment.num_bed_objects),
            );
        }
        if secs < next {
            continue;
        }
        next += every;
        let pos = u.oamd.first().map(|m| m.get_damf_pos());
        let mut line = format!("{secs:8.2}s");
        for (e, p) in u.pcm.iter().enumerate() {
            let db = 10.0 * (p.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / p.len().max(1) as f64 + 1e-12).log10();
            if db > -70.0 {
                let xyz = pos.as_ref().and_then(|v| v.get(e)).and_then(|b| b.first());
                let xyz = xyz.map(|p| format!(" ({:+.2} {:+.2} {:+.2})", p[0], p[1], p[2])).unwrap_or_default();
                line += &format!("  {} {:.0} dB{xyz}", u.labels[e], db);
            }
        }
        println!("{line}");
    }
    let d = &src.decoder;
    println!(
        "frames {} joc {} held {} core errors {} oamd errors {} splices {} samples over full scale {}",
        d.frames, d.joc_frames, d.joc_held, d.core_errors, d.oamd_errors, d.splices(), d.over
    );
    Ok(())
}

/// All elements to one float WAV, the element count fixed by the first unit.
fn decode<C: super::Core>(src: &mut Source<C>, out: &str) -> Result<(), String> {
    let mut w: Option<hound::WavWriter<_>> = None;
    let mut channels = 0;
    while let Some(u) = src.next_unit() {
        let w = match &mut w {
            Some(w) => w,
            None => {
                channels = u.pcm.len();
                eprintln!("elements: {}", u.labels.join(" "));
                let spec = hound::WavSpec {
                    channels: channels as u16,
                    sample_rate: 48000,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                };
                w.insert(hound::WavWriter::create(out, spec).map_err(|e| e.to_string())?)
            }
        };
        for s in 0..u.samples {
            for c in 0..channels {
                let v = u.pcm.get(c).map(|p| p[s]).unwrap_or(0.0);
                w.write_sample(v).map_err(|e| e.to_string())?;
            }
        }
    }
    w.ok_or("no audio decoded")?.finalize().map_err(|e| e.to_string())
}

/// The objects panned back to 5.0 against the core, and the same with the
/// objects' positions shuffled as a control.
fn validate<C: super::Core>(data: &[u8], core: C, mut core2: C) -> Result<(), String> {
    let fs = frames(data);
    let plan = qmf::Plan::new();
    let mut src = Source::new(core);
    let mut checks = [validate::Check::new(plan.clone()), validate::Check::new(plan)];
    checks[1].permute = 1;
    let mut frames_used = 0;
    for f in &fs {
        src.push_syncframes(&f.bytes);
        src.finish();
        let Some(c) = core2.decode(f) else { continue };
        let shifted = super::emdf::find(f.carrier().1)
            .and_then(|p| p.into_iter().find(|p| p.id == super::emdf::JOC))
            .and_then(|p| super::joc::Joc::parse(&p.bytes).ok())
            .is_some_and(|j| matches!(j.dmx_config, 3 | 4));
        while let Some(u) = src.next_unit() {
            for k in checks.iter_mut() {
                k.push(&u, &c, shifted);
            }
            frames_used += 1;
        }
    }
    println!("{frames_used} frames; core channel vs objects panned from their positions:");
    for (a, b) in checks[0].result().iter().zip(checks[1].result()) {
        let ceiling = a.ceiling_db.map_or("     -".into(), |v| format!("{v:6.2}"));
        println!("  {:3} SNR {:6.2} dB (gain {:.3}, ceiling {ceiling} dB)   control, positions shuffled: {:6.2} dB", a.name, a.snr_db, a.gain, b.snr_db);
    }
    Ok(())
}

/// CPU time per second of audio: the core alone, and core plus JOC.
fn bench<C: super::Core>(data: &[u8], core: C, mut core2: C) -> Result<(), String> {
    let fs = frames(data);
    let audio = fs.iter().map(|f| f.samples()).sum::<usize>() as f64 / 48000.0;
    let wall = Instant::now();
    let t = cpu_seconds(wall);
    for f in &fs {
        core2.decode(f);
    }
    let core_s = cpu_seconds(wall) - t;
    let mut src = Source::new(core);
    let t = cpu_seconds(wall);
    for f in &fs {
        src.push_syncframes(&f.bytes);
        src.finish();
        while src.next_unit().is_some() {}
    }
    let all = cpu_seconds(wall) - t;
    println!(
        "{audio:.1} s of audio: core {:.2} ms/s, core + JOC {:.2} ms/s (JOC alone {:.2} ms/s, {:.2}% of one core)",
        core_s / audio * 1e3,
        all / audio * 1e3,
        (all - core_s) / audio * 1e3,
        all / audio * 100.0
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eac3::emdf::{self, tests::Writer};
    use crate::eac3::joc::tests::sparse_at;
    use crate::eac3::{Core, CorePcm, Unit};

    const N: usize = 1536;

    /// A 5.1 core of noise, frame after frame; none from frame `fail` on.
    struct Noise {
        k: u32,
        fail: u32,
    }

    fn noise() -> Noise {
        Noise { k: 0, fail: u32::MAX }
    }

    impl Core for Noise {
        fn decode(&mut self, _: &frame::ProgramFrame) -> Option<CorePcm> {
            self.k += 1;
            if self.k > self.fail {
                return None;
            }
            let mut s = self.k;
            let pcm = (0..6)
                .map(|_| {
                    (0..N)
                        .map(|_| {
                            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                            (s >> 8) as f32 / (1 << 24) as f32 - 0.5
                        })
                        .collect()
                })
                .collect();
            Some(CorePcm { channels: vec!["L", "R", "C", "Ls", "Rs", "LFE"], pcm })
        }
        fn reset(&mut self) {}
    }

    /// Object metadata payloads of the TrueHD Atmos test stream (E-AC-3's EMDF
    /// carries the same OAMD), short enough for a test container.
    fn oamd_payloads() -> Vec<Vec<u8>> {
        use truehd::process::{extract::Extractor, parse::Parser};
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/truehd/fba_atmos_obj.mlp");
        let mut x = Extractor::default();
        x.push_bytes(&std::fs::read(path).unwrap());
        let mut p = Parser::default();
        x.filter_map(|f| p.parse(&f.ok()?).ok())
            .flat_map(|a| a.extra_data.into_iter().flat_map(|e| e.evo_frame).flat_map(|f| f.evo_payloads))
            .filter(|e| e.evo_payload_id == 11 && e.evo_payload_byte.len() < 120)
            .map(|e| e.evo_payload_byte.to_vec())
            .collect()
    }

    /// An E-AC-3 5.1 syncframe at 48 kHz, six blocks, 1024 bytes, carrying `payloads`.
    fn syncframe(payloads: &[(u32, &[u8], Option<u32>)]) -> Vec<u8> {
        let mut w = Writer::default();
        for (n, v) in [(16, 0x0b77), (2, 0), (3, 0), (11, 511), (2, 0), (2, 3), (3, 7), (1, 1), (5, 16), (5, 27), (4, 0), (32, 0)] {
            w.put(n, v);
        }
        emdf::tests::container_bits_at(&mut w, payloads);
        let mut f = w.bytes;
        f.resize(1024, 0);
        f
    }

    /// `n` JOC frames in sequence, each with its object metadata.
    fn joc_stream(n: u64) -> Vec<u8> {
        let md = oamd_payloads();
        (1..=n).flat_map(|k| syncframe(&[(emdf::JOC, &sparse_at(2, 10, k), None), (emdf::OAMD, &md[0], Some(0))])).collect()
    }

    fn units(data: &[u8]) -> Vec<Unit> {
        let mut src = Source::new(noise());
        src.push_syncframes(data);
        src.finish();
        std::iter::from_fn(|| src.next_unit()).collect()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("eac3-tool-cli-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn a_stream_is_split_into_its_program_frames() {
        let data = joc_stream(5);
        let fs = frames(&data);
        assert_eq!(fs.len(), 5);
        assert!(fs.iter().all(|f| f.bytes.len() == 1024 && f.samples() == N));
        assert!(frames(&[]).is_empty());
    }

    /// Every element to one float WAV, sample for sample what the units hold.
    #[test]
    fn decode_writes_every_element_of_every_unit() {
        let data = joc_stream(6);
        let want = units(&data);
        assert!(want.iter().any(|u| u.objects), "the stream decodes to objects");
        let channels = want[0].pcm.len();
        let out = tmp("decode.wav");
        let mut src = Source::new(noise());
        src.push_syncframes(&data);
        src.finish();
        decode(&mut src, out.to_str().unwrap()).unwrap();
        let mut r = hound::WavReader::open(&out).unwrap();
        let spec = r.spec();
        assert_eq!((spec.channels as usize, spec.sample_rate, spec.bits_per_sample), (channels, 48_000, 32));
        let got: Vec<f32> = r.samples::<f32>().map(Result::unwrap).collect();
        assert_eq!(got.len(), 6 * N * channels);
        let mut at = 0;
        for u in &want {
            for s in 0..u.samples {
                for c in 0..channels {
                    let v = u.pcm.get(c).map_or(0.0, |p| p[s]);
                    assert_eq!(got[at], v, "sample {s} of element {c}");
                    at += 1;
                }
            }
        }
        std::fs::remove_file(&out).ok();
    }

    #[test]
    fn decode_of_nothing_or_into_nowhere_fails() {
        let mut src = Source::new(noise());
        assert_eq!(decode(&mut src, tmp("none.wav").to_str().unwrap()), Err("no audio decoded".into()));
        src.push_syncframes(&joc_stream(1));
        src.finish();
        assert!(decode(&mut src, "/nonexistent/dir/out.wav").is_err());
    }

    /// `info`, `validate` and `bench` read a JOC stream and a plain one to the
    /// end, a core that stops decoding included.
    #[test]
    fn info_validate_and_bench_run_to_the_end_of_a_stream() {
        let data = joc_stream(8);
        assert_eq!(info(&data, 0.01, noise()), Ok(()));
        assert_eq!(info(&data, 5.0, noise()), Ok(()));
        assert_eq!(info(&[], 5.0, noise()), Ok(()));
        let plain: Vec<u8> = (0..4).flat_map(|_| syncframe(&[])).collect();
        assert!(units(&plain).iter().all(|u| !u.objects));
        assert_eq!(info(&plain, 0.01, noise()), Ok(()));
        assert_eq!(validate(&data, noise(), noise()), Ok(()));
        assert_eq!(validate(&data, noise(), Noise { k: 0, fail: 3 }), Ok(()));
        assert_eq!(bench(&data, noise(), noise()), Ok(()));
    }

    /// The kernel moves a thread's schedstat runtime on at its ticks (and switches), not
    /// each read: a loop shorter than a tick read the same twice ("0 0"). Worked until it
    /// moves, within a second.
    #[test]
    fn cpu_time_runs_forward() {
        let wall = Instant::now();
        let a = cpu_seconds(wall);
        let mut x = 0u64;
        let mut b = a;
        while b <= a && wall.elapsed().as_secs_f64() < 1.0 {
            for i in 0..200_000u64 {
                x = x.wrapping_add(i * i);
            }
            std::hint::black_box(x);
            b = cpu_seconds(wall);
        }
        assert!(a >= 0.0 && b > a, "{a} {b}");
    }

    #[cfg(not(feature = "eac3-ffmpeg"))]
    #[test]
    fn without_a_core_it_says_so() {
        assert_eq!(run(&["info".into(), "x".into()]), Err("built without the eac3-ffmpeg feature: no core decoder".into()));
        assert_eq!(main(&[]), 1);
        assert!(USAGE.starts_with("usage: eac3-tool info"));
    }
}
