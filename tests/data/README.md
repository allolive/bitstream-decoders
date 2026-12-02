# Test data

Where each file the tests read comes from, and its licence.

| File | Origin | Licence |
|---|---|---|
| `truehd/fba_176k.mlp`, `truehd/fba_2ch.mlp`, `truehd/fba_atmos_obj.mlp` | the truehdd repository's `truehd/tests/assets` (https://github.com/truehdd/truehdd), unchanged | Apache-2.0, `truehd/LICENSE` beside them |
| `truehd/ffmpeg_96k.thd`, `truehd/ffmpeg_192k.thd` | 0.3 s of a 440 Hz tone and white noise, stereo at 96 and 192 kHz, encoded by FFmpeg's TrueHD encoder | LGPL-3.0-or-later, as this library |
| `tones-5.1.ac3`, `tones-5.1.ec3` | sine tones, one per channel of 5.1 (L 300 Hz, R 500, C 700, LFE 50, Ls 1100, Rs 1300), 0.32 s at 48 kHz, encoded by FFmpeg's AC-3 and E-AC-3 encoders | LGPL-3.0-or-later, as this library |
| `../../vendor/dca/tests/fixtures/*.dts` | harletty-bridge's `harletty/tests/fixtures/` at commit 69a31ac (the same at f3972a7), unchanged (https://github.com/harletty/harletty-bridge) | Apache-2.0 (`LICENSES/Apache-2.0.txt`) |
