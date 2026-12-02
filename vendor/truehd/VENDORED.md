# truehd, vendored

Source: the `truehd` crate, version 0.7.2, as published on crates.io
(https://crates.io/crates/truehd/0.7.2; upstream
https://github.com/truehdd/truehdd, directory `truehd/`, commit
012e69a5aa466bd6e19756aaedb1def7f5d67907 as `.cargo_vcs_info.json` records).
Licence: Apache-2.0 (see LICENSE).

This is a working copy of ours, built in place of the crates.io package
through `[patch.crates-io]` in the root `Cargo.toml`. Every file not listed
below is the published 0.7.2 file, unchanged. Two of our changes take fixes
from upstream's main branch after 0.7.2 (commit 77ddc52), as marked.

## Changes from upstream

Modified 2026-10 to 2026-11 by the bitstream-decoders contributors, against truehd 0.7.2.
Each changed source file says so in a comment at its top.

- `src/process/decode.rs`: a block decodes from borrowed filters and matrix
  deltas into its own rows (only the rows written are returned); decoder and
  substream resets keep their buffers; fewer allocations per access unit;
  metadata that does not read costs the metadata, not the unit; a layout
  change at a major sync relabels the output; 0x31EA noise channels shifted
  in i32, not i8; warnings counted for a caller without a logger.
- `src/process/extract.rs`: upstream main's extractor fixes (77ddc52); an
  extracted unit goes into room the caller keeps instead of a new `Arc`; an
  extractor restarts without allocating and gives back room a whole-file push
  grew; fewer allocations per access unit.
- `src/process/mod.rs`: input timing unwrapped in one step; a major sync with
  more than four substreams and a skipped substream that ends before it
  starts are errors; unreadable object metadata costs only the metadata; a
  layout change relabels the output; fewer allocations; warnings counted.
- `src/process/parse.rs`: spare rows sized for the most blocks a unit can
  hold; units extracted into kept room; the branch list moved (not cloned) on
  reset and emptied with its room kept; timing unwrapped in one step;
  warnings counted.
- `src/structs/access_unit.rs`: timing unwrapped in one step; a skipped
  substream ending before it starts is an error; a layout change relabels the
  output.
- `src/structs/block.rs`: a block holds its own rows, not two whole 160-row
  buffers.
- `src/structs/channel.rs`: extra channel meaning fields past their length are
  an error.
- `src/structs/evolution.rs`: `variable_bits` past 32 bits is an error; an
  EMDF payload id of 31 is extended by `variable_bits(5)`; an EMDF payload
  that does not read fails its frame; fewer allocations.
- `src/structs/extra_data.rs`: an Evolution frame that does not read costs
  the frame, not the unit; warnings counted.
- `src/structs/oamd.rs`: reserved `sample_offset_code` is an error, not a
  panic; an element read past its size does not shift the next; object gain
  index 3 is the previous object's gain; reserved alternate object data and
  reserved divergence modes handled; the extended object element read after
  the object element; object blocks moved, not cloned; metadata read into the
  previous payloads' block lists.
- `src/structs/restart_header.rs`: 0x31EA noise channels must fit after the
  matrix channels; timing unwrapped in one step; warnings counted.
- `src/structs/substream.rs`: follows the block's own rows.
- `src/structs/sync.rs`: a major sync claiming more than four substreams is an
  error.
- `src/utils/bitstream_io.rs`: bits read straight from the slice and Huffman
  codes by table; the Huffman trees defined without their writer (upstream
  77ddc52); `variable_bits` past 32 bits is an error; a failed read leaves the
  position where the original reader did; fewer allocations.
- `src/utils/diagnostic.rs`: the new checks above, and a count of the checks
  that warn.
- `src/utils/dither.rs`: fewer allocations per access unit.
- `src/utils/errors.rs`: the error kinds for the new checks above.
- `src/utils/timing.rs`: input timing unwrapped in one step, not one per wrap.
- `README.md`: the licence link points to `LICENSE` in this folder (upstream's
  `../LICENSE` is the repository root's, not in the crate).

Added: `VENDORED.md`, this file.

## Taking a later upstream version

With `O` the unpacked 0.7.2 crate and `N` the unpacked new one (for example
`curl -L https://crates.io/api/v1/crates/truehd/<version>/download | tar xz`):

- a file not in the list above: copy it from `N`;
- a file in the list: `git merge-file vendor/truehd/<file> $O/<file> $N/<file>`,
  a three-way merge of our copy, the 0.7.2 file and the new one; conflict
  markers show where upstream touched what we changed.

Then update the version above and this list.
