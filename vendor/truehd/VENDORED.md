# truehd, vendored

Source: the `truehd` crate, version 0.9.0 (upstream
https://github.com/truehdd/truehdd, directory `truehd/`, commit `5ac9d75`,
with post-0.9.0 commits including `set_tolerant_residuals` and the `simd`
feature).
Licence: Apache-2.0 (see LICENSE and NOTICE).

This is a working copy of ours, built in place of the crates.io package
through `[patch.crates-io]` in the root `Cargo.toml`. Every file not listed
below is the upstream file at `5ac9d75`, unchanged.

Since 0.8.0 the object audio metadata parser is a crate of its own, `oamd`,
which `src/structs/oamd.rs` re-exports. It is vendored next to this one, in
`vendor/oamd`, with its own VENDORED.md.

## Changes from upstream

Modified 2026-10 to 2026-12 by the bitstream-decoders contributors, first
against truehd 0.7.2 and carried onto 0.8.0, 0.8.1 and 0.9.0 (`5ac9d75`).
Each changed source file says so in a comment at its top.

- `src/process/decode.rs`: `Decoder::decode_presentations_into` decodes into
  results the caller keeps (reusing upstream's `fill_decoded_result`);
  decoder and substream resets keep their buffers (`clear()`); checks below
  the fail level and lossless-check mismatches counted (`nonfatal_checks`,
  `lossless_check_failures`) for a caller without a logger.
- `src/process/extract.rs`: `Extractor::next_into` gives an access unit in a
  `Unit` whose room the caller keeps, instead of a new `Arc`; `reset` starts
  over without allocating; the buffer gives back the room a whole-file push
  grew.
- `src/process/parse.rs`: `Parser::parse_unit` reads a `Unit`;
  `Parser::recycle` keeps an access unit's block rows (`spare_rows`,
  `spare_bypassed`) and block lists (`spare_blocks`) for the next units; the
  branch list moved, not cloned, on a reset and emptied with its room kept
  (`clear_branches`); checks below the fail level and extra-data parity
  failures counted.
- `src/process/mod.rs`: tests of the counts, of decoding into kept results
  and of the timing unwrap (its cost, and upstream's one-step unwrap against
  the step-per-wrap loop it replaced).
- `src/structs/restart_header.rs`: a lossless-check mismatch counted.
- `src/structs/block.rs`: a fresh block's rows taken from the parser's
  `spare_rows` / `spare_bypassed` when not already allocated via `parse_into`.
- `src/structs/substream.rs`: a fresh segment's block list taken from the
  parser's `spare_blocks` when not already allocated via `parse_into`.
- `src/structs/evolution.rs`: `evo_version` and `key_id` past 32 bits are an
  error; an EMDF payload id of 31 is extended by `variable_bits(5)`; a payload
  size larger than what is left is an error; a payload that does not read
  fails its frame rather than ending the payload list there.
- `src/structs/extra_data.rs`: `ExtraData::parity_ok` says whether the
  Evolution block's parity matched; parity failures counted.
- `src/utils/bitstream_io.rs`: `variable_bits` past 32 bits is an error, with
  unit tests for `variable_bits`, `align_16bit`, and CRC/parity checks over
  long spans (upstream 0.9.0 adopted `SliceBitReader`, `BitWindow`, and table
  Huffman decoding).
- `src/utils/diagnostic.rs`, `src/utils/errors.rs`: a count of the checks
  that fire below the fail level; `bit_position` for the slice reader.
- `src/utils/dither.rs`: `dither_31eb_into` public wrapper around upstream's
  `fill_dither_31eb`.
- `src/lib.rs`: one word of the crate documentation (the 2-channel
  presentation's kinds).
- `README.md`: the licence links point to `LICENSE` and `NOTICE` in this
  folder.

Added: `VENDORED.md`, this file.

### Changes upstream now makes, dropped at 0.8.0

Ours against 0.7.2, which 0.8.0 (or 0.7.3) covers in its own way:

- a major sync declaring more than four substreams (upstream: 0 or more than
  4, `SyncError::InvalidSubstreamCount`, and the extractor's
  `ExtractError::InvalidSubstreamCount`);
- 0x31EA noise channels that would pass the sixteenth channel
  (`RestartHeaderError::MatrixChannelsLeaveNoNoise`), and the noise channels
  shifted in i32, not i8 (`noise_31ea`);
- a layout change at a major sync relabels the output (the decoder starts
  over when `substream_info` changes and reads the labels at every major
  sync);
- object metadata that does not read costs the metadata, not the unit, and is
  not read when the object presentation is not decoded
  (`DecodeError::UnreadableObjectAudioMetadata`);
- an Evolution frame that does not read costs the frame, not the unit
  (`ExtraDataError::EvoFrameOverrun`);
- a skipped substream ending before it starts is an error (0.7.3,
  `SubstreamError::SubstreamSizeUnderflow`);
- `extra_channel_meaning` fields past its length (upstream skips the block by
  its declared length either way);
- block rows instead of two 160-row buffers per block (#42);
- the extractor fixes of upstream main 77ddc52 (in 0.7.3 and 0.8.0) and the
  Huffman trees without their writer (0.7.3, #47);
- the object metadata fixes now in `oamd` (see vendor/oamd/VENDORED.md).

### Changes upstream now makes, dropped at 0.8.1

- the input timing unwrapped in one step, not one per 16-bit wrap (ours in
  `src/structs/access_unit.rs`, `src/structs/restart_header.rs` and
  `src/utils/timing.rs`, `unwrap_after`): 0.8.1 does it in
  `ParserState::unwrap_input_timing`, upstream 69b734c, which gives the same
  value (the first tick at or after the previous arrival that agrees with the
  16-bit one); the test in `src/process/mod.rs` checks it against the
  step-per-wrap loop.

### Changes upstream now makes, dropped at 0.9.0 (`5ac9d75`)

- direct `Arc::from` frame extraction without `utils::buffer_pool`
  (`src/process/extract.rs`);
- `SliceBitReader` with table Huffman decoding (`src/utils/bitstream_io.rs`);
- `fill_dither_31eb` in-place dither table fill (`src/utils/dither.rs`);
- borrowing block data and filter/matrix state directly in `decode.rs`
  (`DecoderSubstreamState` no longer copies `block_data`/`bypassed_lsb`),
  alongside `DecodedAccessUnit::gap_before`, `set_tolerant_residuals`,
  `parse_into`, `decode_presentation_into`, and the `simd` feature.

## Taking a later upstream version

With `O` the unpacked 0.8.1 crate and `N` the unpacked new one (for example
`curl -L https://crates.io/api/v1/crates/truehd/<version>/download | tar xz`):

- a file not in the list above: copy it from `N`;
- a file in the list: `git merge-file vendor/truehd/<file> $O/<file> $N/<file>`,
  a three-way merge of our copy, the 0.8.1 file and the new one; conflict
  markers show where upstream touched what we changed.

A clean merge can still keep a check twice when upstream added its own
version of one of ours: compare each merged file with `N`. Then update the
version above and this list, and the `oamd` crate the same way.
