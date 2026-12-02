# bitstream-decoders

Decoders for the audio bitstreams a media player passes through over IEC 61937 (S/PDIF and
HDMI bitstream framing), as a Rust library and a C shared library
(`libbitstream_decoders.so`). Bits in; PCM, what each element is, the stream's metadata and
its timing out. Nothing here renders: placing elements on speakers or headphones is the
caller's.

## What it decodes

| Format | What comes out |
|---|---|
| IEC 61937 | burst headers, format sniffing (PCM or which bitstream), pause and stop marks (`iec`) |
| TrueHD (MLP) | access unit by access unit: the presentation asked for (the 16-channel object presentation when the stream has one, else 8, 6 or 2 channels), 24-bit PCM, channel labels, dialogue normalisation, and the Atmos object metadata (`thd`, `meta`) |
| AC-3, E-AC-3 | from IEC 61937 bursts or an elementary stream: the core channels by name, and with Joint Object Coding the objects (ETSI TS 102 366 Annex E/H, TS 103 420), the object metadata, dialnorm, lost frames as silence of their time (`eac3`) |
| DTS, DTS-HD HRA and MA, DTS:X | from IEC 61937 bursts (types 11-13 and 17) or an elementary stream: core and lossless audio, DTS:X heights and objects with their directions, dialnorm, the block delay (`dts`) |
| Auro-3D | the heights carried in a DTS-HD MA stream's low bits, unfolded (`dts::auro`) |

Object metadata (OAMD, from TrueHD and E-AC-3) comes out as plain values per update block:
when it applies (frames from the unit's first sample) and over how long, and per element
whether it is off, a bed label, an intermediate-spatial-format slot, or an object with its
position (the stream's own room coordinates), size, divergence, snap, zone and elevation
flag (`meta`). DTS:X objects come out as directions (azimuth, elevation).

Channel labels are stable codes (`label::LABELS`): L, R, C, LFE, Ls, Rs, Lb, Rb, the
heights, the wides, and "Obj" for an E-AC-3 object element.

## API

Rust: the modules above, with `eac3::Source`, `dts::Source` and `thd::Decoding` the
entry points. Their decoder cores are a trait (`eac3::Core`, `dts::Dts`), so a test can
stand a deterministic core in.

C: `include/bitstream_decoders.h`. The library is initialised once with `bd_init`, which
takes the caller's allocator (all allocations then go through it) and a log callback that
must not block. Then:

- `bd_eac3_*`, `bd_dts_*`: open a stream (the built-in core, or a core of the caller's as
  a table of functions), push captured S16LE carrier samples or elementary frames, take
  units with `*_next_unit`, and hand each back with `*_recycle`. A unit's PCM is borrowed
  from the library until then: nothing is copied.
- `bd_thd_*`: push TrueHD bytes, step unit by unit with `bd_thd_next`, read the unit with
  `bd_thd_output`.
- `bd_sniffer_*`, `bd_iec_*`: IEC 61937 sniffing and burst headers.
- `bd_mat_*`: TrueHD in MAT frames as Kodi passes it through: the access units unwrapped
  with their place on the MAT timeline, a model of where Kodi's packer places units, and a
  tracker that tells a player (a table of its functions) what to do to its timeline before
  each unit: silence for lost units, seamless branches, the FIFO delay, where a unit's sound
  starts.

A panic inside the library never unwinds into the caller: it comes back as `BD_PANIC` (or
a null handle, or a failed unit), and `bd_panics` counts them. A handle is used by one
thread at a time. `bd_abi_version()` must equal `BD_ABI_VERSION`.

ABI versions: 1, the first; 2 adds the `bd_mat_*` functions and types (nothing of
version 1 changed, but a program built against version 2 needs them, so an older library
fails its check rather than lacking them).

## Build

```sh
# FFmpeg's E-AC-3 decoder, LGPL-only, static (the release in ffmpeg/PIN)
curl -LO https://ffmpeg.org/releases/ffmpeg-9.0.3.tar.xz
sh ffmpeg/build.sh --source ffmpeg-9.0.3.tar.xz \
   --sha256 ca9648b3add91f598ae8fecdddc18d8e58adc210efff22fd14a3ed39664aa7da --prefix "$PWD/ffmpeg-out"

# the shared library
BD_FFMPEG_PREFIX="$PWD/ffmpeg-out" cargo rustc --release --lib --features capi --crate-type cdylib
# -> target/release/libbitstream_decoders.so; only bd_* symbols are exported

# the tests
BD_FFMPEG_PREFIX="$PWD/ffmpeg-out" cargo test --release --features capi,tools
```

Without the E-AC-3 core: `--no-default-features` (AC-3 and E-AC-3 streams then have no
decoder; everything else is the same). Cross builds pass the toolchain to
`ffmpeg/build.sh` (`--cross-prefix`, `--sysroot`, `--cpu`, `--extra-cflags`) and
`--target` to cargo. Set `BD_FFMPEG_SOURCE` instead of `BD_FFMPEG_PREFIX` to have
`build.rs` run `ffmpeg/build.sh` itself. `BD_EAC3_DIR` and `BD_DTS_DIR` point the corpus
tests at directories of `.ec3` and `.dts` streams of your own; the E-AC-3 ones run on the
committed JOC stream `tests/data/sample_eac3joc.ec3` first, with or without them.

## Licence

LGPL-3.0-or-later (`LICENSE`: the LGPL-3.0 text and the GPL-3.0 text it builds on). The
vendored crates keep their own licences (dca LGPL-2.1-or-later, truehd, oamd and auro
Apache-2.0, auro's layout tables MIT), and FFmpeg's decoder inside the shared library is
LGPL-2.1-or-later; `NOTICE` lists who wrote what. The Apache-2.0 parts are why the whole
is distributed under version 3 of the LGPL.

## Replacing the library

A program that uses `libbitstream_decoders.so` links it dynamically. You may build this
library from its source (modified or not) and put your build in its place: the program
loads it by name from the directory it was installed with (for example `../lib` beside
the program, through its run path), and checks only `bd_abi_version()`. Each release
carries the source of the library and of the FFmpeg release it links, and the commands
above build it.
