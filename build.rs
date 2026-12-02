// SPDX-License-Identifier: LGPL-3.0-or-later
//! The E-AC-3 core (feature `eac3-ffmpeg`): FFmpeg's AC-3/E-AC-3 decoder, LGPL-only, linked
//! statically. It comes from an installed prefix (`BD_FFMPEG_PREFIX_<target>` or
//! `BD_FFMPEG_PREFIX`: `lib/libavcodec.a`, `lib/libavutil.a`), or is built here by
//! `ffmpeg/build.sh` from the pinned tarball (`BD_FFMPEG_SOURCE`, checked against
//! `ffmpeg/PIN`), with `BD_FFMPEG_CROSS_PREFIX`, `BD_FFMPEG_SYSROOT`, `BD_FFMPEG_CPU` and
//! `BD_FFMPEG_CFLAGS` for a cross build. In the shared library every FFmpeg symbol is
//! local: only the `bd_*` functions are exported.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn var(k: &str) -> Option<String> {
    println!("cargo:rerun-if-env-changed={k}");
    env::var(k).ok().filter(|v| !v.is_empty())
}

fn main() {
    println!("cargo:rerun-if-changed=ffmpeg/PIN");
    println!("cargo:rerun-if-changed=ffmpeg/build.sh");
    if env::var_os("CARGO_FEATURE_EAC3_FFMPEG").is_none() {
        return;
    }
    let target = env::var("TARGET").unwrap();
    let prefix = match var(&format!("BD_FFMPEG_PREFIX_{}", target.replace('-', "_"))).or_else(|| var("BD_FFMPEG_PREFIX")) {
        Some(p) => PathBuf::from(p),
        None => build(&target),
    };
    let lib = prefix.join("lib");
    for a in ["libavcodec.a", "libavutil.a"] {
        assert!(lib.join(a).exists(), "{} has no {a}", lib.display());
    }
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static=avcodec");
    println!("cargo:rustc-link-lib=static=avutil");
    println!("cargo:rustc-link-lib=m");
}

fn build(target: &str) -> PathBuf {
    let pin = std::fs::read_to_string("ffmpeg/PIN").unwrap();
    let sha = pin.lines().find_map(|l| l.strip_prefix("sha256=")).unwrap().to_string();
    let source = var("BD_FFMPEG_SOURCE").unwrap_or_else(|| {
        panic!("feature eac3-ffmpeg: set BD_FFMPEG_SOURCE to the FFmpeg tarball named in ffmpeg/PIN, or BD_FFMPEG_PREFIX to a build of it")
    });
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("ffmpeg");
    if out.join("lib/libavcodec.a").exists() && out.join("lib/libavutil.a").exists() {
        return out;
    }
    let arch = target.split('-').next().unwrap();
    let mut c = Command::new("sh");
    c.arg("ffmpeg/build.sh").args(["--source", &source, "--sha256", &sha, "--prefix"]).arg(&out).args(["--arch", arch]);
    for (k, opt) in [("BD_FFMPEG_CROSS_PREFIX", "--cross-prefix"), ("BD_FFMPEG_SYSROOT", "--sysroot"), ("BD_FFMPEG_CPU", "--cpu"), ("BD_FFMPEG_CFLAGS", "--extra-cflags")] {
        if let Some(v) = var(k) {
            c.args([opt, &v]);
        }
    }
    if let Ok(j) = env::var("NUM_JOBS") {
        c.args(["--jobs", &j]);
    }
    // the build script's own CC/AR, never cargo's for the host
    for k in ["CC", "AR", "NM", "RANLIB", "CFLAGS"] {
        c.env_remove(k);
    }
    let s = c.status().expect("ffmpeg/build.sh");
    assert!(s.success(), "ffmpeg/build.sh failed");
    out
}
