# oamd, vendored

Source: the `oamd` crate, version 0.1.3, as published on crates.io
(https://crates.io/crates/oamd/0.1.3; upstream https://github.com/truehdd/oamd,
commit 91cd1d47db430c189ac9fa8575147ca7a7ef5406 as `.cargo_vcs_info.json`
records). Licence: Apache-2.0 (see LICENSE and NOTICE).

truehd 0.8.0 reads object audio metadata with this crate and re-exports it as
`truehd::structs::oamd`. It is built in place of the crates.io package
through `[patch.crates-io]` in the root `Cargo.toml`. Every file not listed
below is the published 0.1.3 file, unchanged; the package's `.github/` and
`.gitignore` are left out.

## Changes from upstream

Modified 2026-12 by the bitstream-decoders contributors, carried from our
changes to truehd 0.7.2's `src/structs/oamd.rs` (see vendor/truehd/VENDORED.md).
`src/payload.rs` says so in a comment at its top.

- `src/payload.rs`:
  - `ObjectAudioMetadataPayload::read_reusing` reads the objects' block lists
    into lists given back by payloads read before (`give_back`, at most
    `SPARE_MOST`), and a read moves its elements into the payload instead of
    cloning them: no allocation per payload once the lists exist;
  - an element of a reserved alternate object data id (not 0; TS 103 420
    table 27) is skipped by its size, never taken for the default data;
  - an extended object element that comes before the object element is read
    after it (it describes that element's objects and blocks), bounded by its
    own size;
  - `ObjectBasicInfo::read` maps `obj_basic_info_bits` bit 1 (`& 2`) to
    `object_gain` and bit 0 (`& 1`) to `object_priority` (ETSI TS 103 420
    clause 5.5.4.5);
  - tests of the four.

Added: `VENDORED.md`, this file.

### Changes upstream now makes, dropped

Ours against truehd 0.7.2's copy, which oamd 0.1.1 to 0.1.3 cover: the
reserved `sample_offset_code` is an error, not a panic; an element cannot read
into the next (reads are bounded by its size, the object element by the
payload's end); `object_gain_idx` 3 is the previous object's gain as its block
ended up; `object_div_mode` 3 is reserved and diverges nothing.

## Taking a later upstream version

As for vendor/truehd: `git merge-file vendor/oamd/<file> $O/<file> $N/<file>`
for `src/payload.rs`, the other files copied from the new crate.
