# auro, vendored

Source: https://github.com/harletty/harletty-bridge, directory `auro/`
Baseline: commit f3972a7cd19fbfc7ed615a27a9f64ff94e6fffbd (2026-11-30, main),
crate version 0.9.0; first taken at 69a31ac010 (2026-11-13). Upstream did
not change `auro/` (nor the root LICENSE) between the two: the Auro-3D PCM
work of that period (#174, 0bc40c6 and 8e17cc4) is in the harletty
command-line tool, not in this crate.
Licence: Apache-2.0 (see LICENSE and NOTICE)

A working copy of ours, as `vendor/dca` is: the baseline's `auro/` directory
with the changes listed below. Every file not listed is the baseline's file,
unchanged.

The code is the harletty-bridge contributors' work. `LICENSE` is the
Apache-2.0 text of the baseline's root `LICENSE` (the `auro/` directory has
none of its own), and its appendix line "Copyright 2025 Rainbaby" comes from
there: it is upstream's root notice, not a statement about who wrote `auro/`.

There is no public specification of Auro-Codec. The block layout and the
configuration tables follow almirus/Orua-D3 (MIT, see NOTICE) and
MediaInfoLib PR #2531; the residual layer is harletty-bridge's analysis,
checked against a published original/encoded pair. The mechanism is the one
US 8,620,465 B2 describes (Auro Technologies). This library uses it only on a
bit-exact lossless carrier (`src/dts/auro.rs`).

## Changes from upstream

Modified 2026-11 by the bitstream-decoders contributors, against the baseline above.
`src/unfold.rs` says so in a comment at its top.

Changed:

- `src/unfold.rs`: `Unfolder::reset` forgets everything pushed and restores
  the default latency, keeping its storage; `Unfolder::take_decoded` says for
  each output sample whether a decoded block gave it; tests for both.

Added:

- `LICENSE`: the baseline's root Apache-2.0 text, as above.
- `NOTICE`: who wrote what, and the MIT notice of almirus/Orua-D3.
- `VENDORED.md`: this file.

## Taking later upstream changes

As for `vendor/dca` (see its VENDORED.md), with `--relative=auro`,
`-- auro` and `--directory=vendor/auro`.
