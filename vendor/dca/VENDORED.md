# dca, vendored

Source: https://github.com/harletty/harletty-bridge, directory `dca/`
Baseline: commit f3972a7cd19fbfc7ed615a27a9f64ff94e6fffbd (2026-11-30, main),
crate version 0.9.0 (no release since); first taken at 69a31ac010 (2026-11-13)
Licence: LGPL-2.1-or-later (see LICENSE and NOTICE; most of it is a Rust
translation of FFmpeg's DCA decoder, from libavcodec of FFmpeg 8.0, as NOTICE
lists file by file)

This is a working copy of ours, not a pin with patches: we change it freely
(fixes from an audit, and performance work such as an aarch64 path). It is the
baseline's `dca/` directory without its `examples/` and `fuzz/` directories
(research tools, not needed to build), with the changes listed below. Every
file not listed is the baseline's file, unchanged.

## Changes from upstream

Modified 2026-11 by the bitstream-decoders contributors, against the baseline above.
Each changed or added source file, and `Cargo.toml`, says so in a comment at
its top.

Changed:

- `Cargo.toml`: the unused `rustfft` dependency and the `[[example]]` entry
  for an example not vendored removed.
- `src/bitstream.rs`: the reader gives its bytes from the start, for the XLL
  CRC16 checks.
- `NOTICE`: a paragraph on our modifications; upstream's examples and fuzz
  targets, not in this copy, no longer named.
- `src/dcadec/buffers.rs`: buffer pools bounded and shrunk after a layout
  change; one byte per transition mode; a test compile fix.
- `src/dcadec/core.rs`: a dual-mono frame puts its two channels on L and R;
  the dynamic-range byte is stepped over when DYNF is set; bounded buffers;
  the XCH unit tests read the tone fixture from `tests/fixtures`.
- `src/dcadec/exss.rs`: 12-bit XLL-X navigation offset mask (`0x01ff_e000`,
  up to 16,380 bytes) so blocks at ≥ 8,192 bytes (`0x19…`) are not dropped.
- `src/dcadec/mod.rs`: the two NEON modules declared (aarch64).
- `src/dcadec/synth.rs`: dispatch to the NEON QMF synthesis and LFE FIR; a
  frame failing after its core keeps the filter bank's size; a 128x
  decimated LFE interpolated on a core-only stream; a test compile fix.
- `src/dcadec/tables.rs`: the 128x LFE interpolation table.
- `src/dcadec/xll.rs`: CRC16 of the common header, channel-set headers and
  NAVI table verified (only the asset's own channel sets), from a
  compile-time table; frame size and peak-bit-rate buffer bounded as FFmpeg
  does (at most 16384 samples); size check and leftover after a resync use
  what follows the sync; channel sets differing from the first in rate, depth
  or band count refused; an alternate profile's protected prefix up to 256
  bytes; wrapping arithmetic made explicit; a refused frame's reason as a
  fixed string; a reset keeps the buffer pool; dispatch to the NEON
  prediction.
- `src/dcadec/xmeta.rs`: a type-3 element with two rows naming the same
  height rejected; FoldEstimator primes only from a measured gain and can be
  invalidated; a comment about energy corrected.
- `src/dcadec/xrender.rs`: the render hull's facets allocated once;
  FoldRenderer drops the gains of a waveform no longer rendered.
- `src/extract.rs`: the rest of the input buffer is moved down only when half
  of it is consumed or the room is needed, not every second frame.
- `src/hd.rs`: a failure after the core keeps the decoder in step with the
  core's audio kept; a failed lossless step leaves no output; a refused frame
  says why with a fixed string; bounded buffers; the decoder says whether the
  frame's asset declares DTS:X.
- `src/lib.rs`: `warm_up()` builds the shared tables outside the decode thread.
- `src/parser.rs`: the core header's DRC flag and dialog normalisation as
  `FrameInfo::drc_present` and `FrameInfo::dialnorm_db`; the ES flag is the
  low bit of the PCM resolution code.
- `src/pcm.rs`: a core frame shorter than its header says is refused.
- `src/spatial.rs`: the SPDX licence line (LGPL-2.1-or-later, as NOTICE says
  of it) added.
- `tests/core_rate_quantiser.rs`, `tests/fixture_decode.rs`: read the fixtures
  from `tests/fixtures` in this crate.

Added:

- `src/dcadec/synth_neon.rs`: NEON QMF synthesis (transforms, window) and LFE
  FIR for aarch64, ports of the translated scalar code.
- `src/dcadec/xll_neon.rs`: NEON adaptive prediction for the XLL channel
  groups (aarch64).
- `examples/bench_decode.rs`: a decode benchmark and bed dump.
- `examples/mem_account.rs`: the heap held after N frames.
- `tests/fixtures/dts_core_tone_10f.dts`,
  `tests/fixtures/dts_core_96k_mono_tone_10f.dts`: copied unchanged from the
  baseline's `harletty/tests/fixtures/` (Apache-2.0, as that repository's
  root LICENSE).
- `VENDORED.md`: this file.

## Upstream changes taken

From 69a31ac to f3972a7, upstream changed `dca/` in four commits (#177),
all taken:

- 559ada4 "dca: decode the XCH rear centre as the lossless residual base"
  (fixes upstream issue #166): a 6.1 lossless stream whose core is 5.1
  carries the rear centre as an XCH channel in the core frame, and its
  lossless channel set codes that channel as a residual over the core's.
  The core decoder did not decode XCH, so every frame of such a stream
  failed with "residual references missing core channel". The core decoder
  now finds the XCH sync (backward word search with ffmpeg's size and mode
  checks) and decodes the channel as the rear centre; `HdDecoder` decodes
  it after the core on the lossless route. Lossy and core-only routes, and
  a frame whose header names no XCH, are unchanged.
- 16c774c, 19b7c0d, a20f8a9: `tests/xch_lossless.rs`, a corpus test against
  ffmpeg (skipped without HARLETTY_DTS_XCH_CORPUS/REFERENCE), made to fail
  on partial or unmatched input, then formatted.

None of our changes above was covered by these, so all are kept. LICENSE and
NOTICE are unchanged upstream.

## Taking later upstream changes

Keep a mirror of upstream (`git clone --mirror`), so a deleted or rewritten
upstream cannot take the baseline away. Our history shares nothing with
upstream, so this is a three-way merge against the baseline, not a rebase.
With `M` the mirror and `P` a scratch patch file:

    git -C $M remote update
    git fetch $M <new commit>    # the baseline's and the new blobs, local objects only
    git -C $M diff f3972a7 <new commit> --relative=dca \
        -- dca ':!dca/examples' ':!dca/fuzz' > $P
    git apply --3way --directory=vendor/dca $P

The fetch is what lets `--3way` merge: it needs the baseline's blobs in this
repository. Conflict markers show where upstream touched a file of the list
above; resolve them, commit, move the baseline named above to the new commit,
and update the list.

Upstream fixes the baseline lacks, taken from its history after f3972a7, are
worth checking at each update.
