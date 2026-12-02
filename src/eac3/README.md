# E-AC-3 JOC (Dolby Digital Plus Atmos)

Written from ETSI TS 102 366 V1.4.1 (Annex E, Annex H) and TS 103 420 V1.2.1,
with the tables of the latter's electronic attachment (`ts_103420v010201p0.zip`).
No other Atmos/JOC decoder's source was read. The 5.1/7.1 core comes from
libavcodec (feature `eac3-ffmpeg`), with dynamic range compression off.

## Pipeline

| file | what |
|---|---|
| `spdif.rs` | IEC 61937 type 21 bursts (2 ch at 4x rate, or 8 ch) to syncframes |
| `frame.rs` | bsi up to `addbsi` (`flag_ec3_extension_type_a`); independent + dependent substreams grouped into program frames (an AC-3 syncframe is independent substream 0 of the E-AC-3 dependents after it, TS 102 366 E.1.3.1.2) |
| `emdf.rs` | EMDF containers found by sync word at any bit (they sit in skip fields), validated by parsing to their stated length; the payloads of every container of a frame |
| `oamd.rs` | payload 11 parsed by `truehd::structs::oamd` (same syntax); the renderer reads each update block in place, timed `sample_offset + 32 * block_offset_factor` |
| `joc.rs` | payload 14: header, info, Huffman/delta decoding, dequantization, interpolation, the upmix |
| `qmf.rs` | the 64-band complex QMF bank, FFT-based, checked against the pseudocode |
| `decoder.rs` | core, analysis, JOC, synthesis; the LFE (bypassed by JOC) and OAMD delayed by the bank's 577 samples |
| `validate.rs`, `cli.rs` | the downmix check; `eac3-tool info / decode / validate / bench` |

Output per program frame (`Unit`): one PCM channel per OAMD element in element
order (the LFE bed from the core, then the JOC objects), and the OAMD updates
timed from the unit's first sample: what a renderer schedules and plays.

## Where the specification is wrong, silent or ambiguous

1. **QMF synthesis, pseudocode 14.** Its exponent `(2sb+1)(2j-2n-1)pi/4n`
   contradicts the clause's own equation for N, `exp(i pi (k+1/2)(j-2n+1/2)/n)/n`,
   and does not reconstruct (3 dB SNR). The equation does (78 dB, delay 577,
   gain 1.000): it is used.
2. **90 degree phase shift (`joc_dmx_config_idx` 3 and 4).** The spec signals
   it but never says what the decoder does with it. Every stream tested uses
   configuration 3. Measured in the QMF domain, the core's surrounds are in
   exact quadrature with the fronts (Re 0.000, Im -0.14 to -0.34 for L-Ls and
   R-Rs; L-R, L-C and Ls-Rs are real), so the decoder multiplies the Ls/Rs QMF
   samples by -i before JOC. A single object moving around the room (a test
   stream with one object) decides the sign. Where it splits between L and Ls, -i gives
   it +1.2 dB over the core, no rotation +0.3/+0.5 dB (a quadrature sum) and
   +i -1.3/-0.7 dB (cancellation). In the downmix check -i also wins on every
   channel, 16-17 dB against 4-11 dB. Configuration 4 is assumed to shift
   Ls/Rs only, not Tfl/Tfr: untested, there is no stream of it here.
3. **Steep interpolation, pseudocode 6** indexes `joc_mix_mtx_dq[..][sb]`
   where the smooth branch uses `sb_to_pb(sb)`; read as `sb_to_pb(sb)`.
4. **Sparse coding, pseudocode 2.** The channel index of band pb is written as
   `idx[pb-1] + idx[pb]` (raw values), and unselected channels get the offset
   50/100, which dequantizes to 0.4 (coarse) or 0.2 (fine), not 0. A sparse
   row codes one channel per band, so the code reads the others as left out:
   they get `nquant / 2`, which dequantizes to 0 (`joc::Sparse::Zero`; the
   printed reading stays available as `Sparse::Literal`). The index is
   accumulated (`mod[pb-1] + idx[pb]`). **Unverified**: none of the streams
   uses sparse coding (all are dense, 12 bands, 1 data point).
5. **Objects without side information** (`b_joc_obj_present` = 0): not
   specified. They are silent for that frame.
6. **A frame without a JOC payload** in an object stream holds the last matrix.
   A `joc_seq_count` that does not follow on (a splice) clears the previous
   matrix: the spec names splice detection but not the action.
7. **`joc_clipgain`** is defined (1 to 8.75) but no decoding step uses it; it
   is parsed and ignored (always 1.0, rarely 1.03-1.06, in the streams).
8. **Timing.** JOC parameters of frame k apply to the QMF slots analysed from
   frame k's PCM (the spec's order of steps). OAMD start = EMDF `smploffst`
   + `sample_offset` + 32 x `block_offset_factor` + 577.
9. **The downmix rule** objects-to-core is not in TS 103 420, so the
   validation pans with a stand-in (see `validate.rs`).

## Validation (no reference decoder)

`eac3-tool validate` pans the objects back to 5.0 from their own OAMD
positions, reapplies the surround shift, fits one gain per channel and compares
with the core. The control shuffles positions among objects.

| stream | L | R | C | Ls | Rs | control |
|---|---|---|---|---|---|---|
| E-AC-3 JOC test stream, 1 moving object | 16.5 | 17.7 | 33.2 | 17.1 | 17.1 | 0-1.2 dB |
| E-AC-3 JOC trailer, 15 objects | 17.4 | 14.0 | 15.5 | 4.4 | 4.2 | 0.6-1.8 dB |
| E-AC-3 JOC programme, 11 bed-like objects (7.1.4) | 23.9 | 23.8 | 21.2 | 8.9 | 8.8 | 0-3.9 dB |

SNR in dB. The low surround figures of the film mixes are the stand-in panner
(heights and wide objects fold differently in Dolby's 5.1), not the decoder:
with one source the panner is near exact and so is the match. As controls,
an object at the centre or front-left speaker carries exactly the core
channel's energy (+0.01 dB, -0.03 dB). Beds are placed at their speakers
(before, at the room's centre, where `get_damf_pos` leaves an element without
a position).

The committed tone stream (`tests/data/sample_eac3joc.ec3`, `joc_dmx_config_idx`
0, 12 dense bands) has one tone per element, so each object can be followed into
the core. L, R, C 19.5, 8.2, 27.6 dB, shuffled 0.0, 0.6, 0.0 dB. The six beds
and six of the ten objects decode to their own tone at one level (0.206 to
0.213; the L, R and C beds are 0.213 in the core), every other tone 38 to 83 dB
below, the object at 3500 Hz 29 dB. The objects at 3000 and 4000 Hz (JOC band 6
with 3500, all three in R and Rs) and at 4500 and 5000 Hz (band 7, the same x
and y, heights apart: one downmix) come out mixed (the other tone 3 to 6 dB
below, at 4500 Hz 4 dB above): a matrix per band from the same two channels
cannot part them. R's figure is the stand-in's: the core puts the right-wall
objects into R and Rs otherwise than the stand-in pans them. The check now
reports its ceiling per channel, what the stand-in reaches when the core is
exactly the objects' downmix (the core projected onto the decoded objects):
L, R, C 20.4, 8.3, 56.1 dB here (with the original unmixed tones R would
reach 10.9 dB; JOC cannot deliver them unmixed). The tests ask a sounding
front channel for its ceiling less 3 dB, or 12 dB where the ceiling is 15 dB
or more, and 6 dB (8 dB there) over the shuffled control. The first frame's
side information holds the objects silent (steep, `joc_offset_ts` 24 of 24
slots), the second for 5 slots: part of what keeps C below its ceiling.

A 7.1 stream with an AC-3 core (an AC-3 syncframe, bsid 6, then an E-AC-3
dependent substream with Ls, Rs and Lrs/Rrs carrying OAMD and JOC in every
frame, `joc_dmx_config_idx` 1, 15 bands, 11 objects; a film excerpt, not
redistributable, checked locally): before, its program frames played as AC-3
(no JOC); now 157 of 157 frames decode to objects. L, R, C 73.0, 72.1, 72.1 dB
(ceilings 83.0, 82.1, 80.7), shuffled 0.1, 0.0, 1.1 dB; its seven bed-like objects match the core channel at
their place by 68 to 79 dB (L, R, C, Lb, Rb) and 35 to 36 dB (Ls, Rs).

## Cost

Host (Core Ultra 5 238V), on-CPU time per second of audio: core 1.25 ms,
JOC with 15 objects 8.3 ms (under 1 % of a core). An A55 at 2 GHz is
estimated 6-10x slower on this float/FFT code: 50-85 ms/s, 5-9 % of one
core, plus about 10 ms/s for the core.

## Not done

- Sparse JOC coding and `joc_dmx_config_idx` 1, 2 and 4 are implemented but
  untested on real streams (none available).
- Above about 15 kHz (spectral extension and coupling) the core's L-Ls
  phase is 0, not the quadrature measured below: the -i rotation there may
  be wrong. Testing a rotation only below the coupling start needs the real
  streams and libavcodec, which the host build has not; open.
- Kodi's real capture framing (2 ch at 4x the rate, from `AESinkALSA` and
  `CAEBitstreamPacker`) is covered by synthetic tests; no capture from a
  player was taken yet.

## In a player

A caller routes IEC 61937 type 21 (E-AC-3) and type 1 (AC-3) bursts here, found by
`iec::Sniffer` (two bursts of one type). AC-3 (bsid up to 10, its length from
`frmsizecod`) is decoded by the same libavcodec context and comes out
undelayed; E-AC-3 always keeps the bank's 577 samples, objects or not, and so
does an AC-3 syncframe with E-AC-3 dependent substreams after it, which is an
E-AC-3 program frame (TS 102 366 E.1.3.1.2) whose last dependent carries the
JOC (TS 103 420 8.2).
