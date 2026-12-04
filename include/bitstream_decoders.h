/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * bitstream-decoders: the C ABI of libbitstream_decoders.so (src/capi.rs).
 *
 * Rules every function keeps:
 * - a panic inside the library is caught and reported (BD_PANIC, a null handle, or
 *   BD_THD_FAILED), never unwound into the caller;
 * - a handle is used by one thread at a time; it may be closed on another;
 * - a unit returned by *_next_unit is borrowed from its handle until it is recycled, and
 *   stays valid while other units are taken;
 * - every allocation goes through the functions given to bd_init (when given).
 *
 * Call bd_init once, before anything else, and check bd_abi_version() == BD_ABI_VERSION.
 */
#ifndef BITSTREAM_DECODERS_H
#define BITSTREAM_DECODERS_H

#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif

#define BD_ABI_VERSION 2u

#define BD_OK 0
#define BD_PANIC (-1)
#define BD_INVALID (-2)

#define BD_THD_MORE 0
#define BD_THD_REJECTED 1
#define BD_THD_DECODED 2
#define BD_THD_FAILED 3

/* --- the library ------------------------------------------------------------------------- */

typedef struct bd_host {
    uint32_t abi; /* BD_ABI_VERSION */
    /* the caller's allocator: all three, or none (the system's) */
    void *(*alloc)(size_t size, size_t align);
    void (*dealloc)(void *ptr, size_t size, size_t align);
    void *(*realloc)(void *ptr, size_t size, size_t align, size_t new_size);
    /* log lines (UTF-8, not terminated); must never block. NULL: stderr */
    void (*log)(const uint8_t *line, size_t len);
} bd_host;

uint32_t bd_abi_version(void);
int32_t bd_init(const bd_host *host);
uint64_t bd_panics(void);
/* label spellings by code ("?", "L", "R", "C", "LFE", ...): never NULL */
const uint8_t *bd_label_name(uint16_t code, size_t *len);
uint16_t bd_label_count(void);
uint32_t bd_truehd_samples_per_75ms(uint32_t fs);
uint32_t bd_dts_block_delay(void);
uint32_t bd_eac3_qmf_delay(void);

/* --- object metadata --------------------------------------------------------------------- */

#define BD_WHAT_NONE 0   /* the payload says nothing of the element in this block */
#define BD_WHAT_OFF 1    /* not active, or at minus infinity */
#define BD_WHAT_BED 2    /* a bed element: bed - 1 indexes the bed labels */
#define BD_WHAT_ISF 3    /* an intermediate spatial format element: isf_count, isf_slot */
#define BD_WHAT_OBJECT 4 /* an object: object */

typedef struct bd_meta_object {
    double pos[3];  /* x 0 left..1 right, y 0 front..1 back, z 0..1 up; extended precision added */
    double size[3];
    double divergence;
    uint8_t snap;
    uint8_t zone;
    uint8_t elevation;
} bd_meta_object;

typedef struct bd_meta_element {
    uint8_t what;
    uint8_t bed; /* bed label index + 1 (L R C LFE Ls Rs Lb Rb Tfl Tfr Tml Tmr Trl Trr Lw Rw LFE2); 0 none */
    int8_t gain; /* dB; -128 minus infinity */
    uint16_t isf_count;
    uint16_t isf_slot;
    bd_meta_object object;
} bd_meta_element;

typedef struct bd_meta_block {
    uint64_t offset; /* frames from the first sample of the unit that carried the payload */
    uint64_t ramp;   /* frames */
} bd_meta_block;

typedef struct bd_meta_payload {
    uint64_t object_count;
    uint8_t has_objects;
    uint32_t first_block;
    uint32_t blocks;
    uint32_t elements; /* per block: block k's are first_element + k * elements .. */
    uint32_t first_element;
    uint32_t num_bed;
    uint32_t num_isf;
    uint32_t num_dynamic;
    uint32_t bed_instances;
    uint32_t first_bed;
    uint32_t n_beds;
    uint8_t bed_distribute;
    uint8_t alternate;
    uint8_t divergence_any;
    uint64_t evo_offset;
    uint64_t sample_offset;
} bd_meta_payload;

typedef struct bd_meta {
    const bd_meta_payload *payloads;
    size_t n_payloads;
    const uint8_t *beds;
    size_t n_beds;
    const bd_meta_block *blocks;
    size_t n_blocks;
    const bd_meta_element *elements;
    size_t n_elements;
} bd_meta;

/* --- AC-3 and E-AC-3 --------------------------------------------------------------------- */

typedef struct bd_eac3 bd_eac3;

typedef struct bd_eac3_frame {
    const uint8_t *bytes;
    size_t len;
    size_t samples;
} bd_eac3_frame;

typedef struct bd_core_out {
    size_t channels;
    const uint16_t *labels;
    size_t samples;
    const float *const *pcm;
} bd_core_out;

/* a caller's core: decode returns 1 decoded, 0 not decodable, -1 it panicked */
typedef struct bd_eac3_core {
    void *ctx;
    int32_t (*decode)(void *ctx, const bd_eac3_frame *frame, bd_core_out *out);
    void (*reset)(void *ctx);
    void (*drop)(void *ctx); /* may be NULL */
} bd_eac3_core;

typedef struct bd_eac3_unit {
    size_t samples;
    uint32_t rate;
    size_t elements;
    const float *const *pcm;
    const uint16_t *labels;
    bd_meta meta;
    uint8_t objects;
    uint8_t dialnorm;
    uint8_t lost;
    uint8_t splice;
    size_t tail;
    ssize_t core_lfe; /* -1 none */
} bd_eac3_unit;

typedef struct bd_eac3_stats {
    uint64_t frames, core_errors, joc_frames, oamd_errors, lost, splices, bursts, eac3_bursts, other_bursts;
} bd_eac3_stats;

/* core NULL: the built-in core (FFmpeg's decoder; NULL back when the build has none) */
bd_eac3 *bd_eac3_open(const bd_eac3_core *core);
void bd_eac3_close(bd_eac3 *h);
int32_t bd_eac3_push_s16le(bd_eac3 *h, const uint8_t *p, size_t n);
int32_t bd_eac3_push_syncframes(bd_eac3 *h, const uint8_t *p, size_t n);
/* 0 finish an elementary stream, 1 reset, 2 drop the burst being gathered, 3 forget the sound held */
int32_t bd_eac3_control(bd_eac3 *h, uint32_t what);
const bd_eac3_unit *bd_eac3_next_unit(bd_eac3 *h);
int32_t bd_eac3_recycle(bd_eac3 *h, const bd_eac3_unit *u);
int32_t bd_eac3_counts(const bd_eac3 *h, bd_eac3_stats *out);

/* --- DTS --------------------------------------------------------------------------------- */

typedef struct bd_dts bd_dts;

typedef struct bd_polar {
    double azimuth;   /* degrees, negative to the left */
    double elevation; /* degrees */
    uint8_t valid;    /* 0: plays nowhere */
} bd_polar;

typedef struct bd_dts_au {
    const uint8_t *core;
    size_t core_len;
    const uint8_t *exss; /* NULL: none */
    size_t exss_len;
} bd_dts_au;

typedef struct bd_dts_core_out {
    size_t samples;
    uint32_t rate;
    uint8_t class_;
    uint8_t fallback;
    uint8_t meta_error;
    float dialnorm_db;
    double delay_frames;
    size_t named;
    const uint16_t *labels;
    size_t n_objects;
    const bd_polar *objects;
    const float *const *pcm;
} bd_dts_core_out;

/* decode: 0 decoded, 1..7 a failure (header, core, exss, xll, pending, unsupported, panic), -1 it panicked */
typedef struct bd_dts_core {
    void *ctx;
    int32_t (*decode)(void *ctx, const bd_dts_au *au, bd_dts_core_out *out);
    void (*reset)(void *ctx);
    void (*forget)(void *ctx); /* may be NULL: reset */
    void (*drop)(void *ctx);   /* may be NULL */
} bd_dts_core;

typedef struct bd_dts_unit {
    size_t samples;
    uint32_t rate;
    size_t named;
    const uint16_t *labels;
    size_t n_objects;
    const bd_polar *objects;
    const float *const *pcm; /* named + n_objects planes */
    uint8_t class_;          /* 0 core, 1 HD, 2 MA, 3 X, 4 X IMAX, 5 Auro-3D */
    uint8_t lost;
    uint8_t fallback;
    uint8_t meta_error;
    float dialnorm_db;
    double delay_frames;
} bd_dts_unit;

typedef struct bd_dts_stats {
    uint64_t frames, silent, errors, fallbacks, meta_errors, panics, bursts, dts_bursts, other_bursts, flagged, bad_prefix, oversize;
} bd_dts_stats;

bd_dts *bd_dts_open(const bd_dts_core *core, uint32_t channels, uint32_t rate);
void bd_dts_close(bd_dts *h);
int32_t bd_dts_push_s16le(bd_dts *h, const uint8_t *p, size_t n);
int32_t bd_dts_push_frame(bd_dts *h, const uint8_t *p, size_t n);
/* 1 reset, 2 drop the burst being gathered, 3 forget the sound held, 4 resume after panics */
int32_t bd_dts_control(bd_dts *h, uint32_t what);
const bd_dts_unit *bd_dts_next_unit(bd_dts *h);
int32_t bd_dts_recycle(bd_dts *h, const bd_dts_unit *u);
int32_t bd_dts_counts(const bd_dts *h, bd_dts_stats *out);

/* --- TrueHD ------------------------------------------------------------------------------ */

typedef struct bd_thd bd_thd;

typedef struct bd_thd_out {
    uint32_t presentation;
    uint32_t rate;
    size_t channels;
    size_t samples;
    const int32_t (*pcm)[16]; /* samples rows of 16 24-bit samples */
    const uint16_t *labels;
    uint8_t is_duplicate;
    uint8_t substream_info_changed;
    uint8_t has_dialnorm;
    uint8_t dialnorm;
    bd_meta meta;
    uint64_t oamd_errors;
    size_t substreams;
    uint64_t payloads;
} bd_thd_out;

bd_thd *bd_thd_open(void);
void bd_thd_close(bd_thd *h);
int32_t bd_thd_push(bd_thd *h, const uint8_t *p, size_t n);
/* 1 restart, 2 ask for the objects and the 7.1 beside them, 3 the objects alone */
int32_t bd_thd_control(bd_thd *h, uint32_t what);
int32_t bd_thd_next(bd_thd *h, uint8_t waited);
int32_t bd_thd_output(bd_thd *h, bd_thd_out *out);
int32_t bd_thd_counts(const bd_thd *h, uint64_t *oamd_errors, size_t *substreams, uint64_t *payloads);

/* --- IEC 61937 --------------------------------------------------------------------------- */

typedef struct bd_sniffer bd_sniffer;

typedef struct bd_burst {
    size_t at;
    uint16_t pc;
    size_t bytes;
    size_t end;
} bd_burst;

typedef struct bd_sniffed {
    uint8_t kind; /* 0 none yet, 1 PCM, 2 TrueHD, 3 E-AC-3, 4 AC-3, 5 DTS, 6 other */
    uint8_t pausing;
    float burst_ms;
    uint64_t pos;
    uint64_t since_payload; /* UINT64_MAX: none */
    uint64_t bursts;
    uint64_t pauses;
} bd_sniffed;

int32_t bd_iec_next_burst(const uint16_t *words, size_t n, size_t from, bd_burst *out);
size_t bd_iec_payload_bytes(uint16_t pc, uint16_t pd);
uint8_t bd_iec_is_pause(uint16_t pc);
uint8_t bd_iec_flagged(uint16_t pc);
/* a sniffer in the caller's memory (nothing allocated; nothing to close): size and alignment */
size_t bd_sniffer_size(void);
size_t bd_sniffer_align(void);
int32_t bd_sniffer_init(bd_sniffer *mem, uint32_t channels, uint32_t rate);
bd_sniffer *bd_sniffer_open(uint32_t channels, uint32_t rate);
void bd_sniffer_close(bd_sniffer *h);
/* bytes taken before a mark; mark: 0 none, 1 pause, 2 data, 3 late, 4 overdue */
ssize_t bd_sniffer_push(bd_sniffer *h, const uint8_t *p, size_t n, uint8_t *mark);
int32_t bd_sniffer_state(const bd_sniffer *h, bd_sniffed *out);
size_t bd_sniffer_take_pause_frames(bd_sniffer *h);
int32_t bd_sniffer_completed_since(const bd_sniffer *h, uint64_t from, uint64_t *start, uint64_t *end);

/* --- TrueHD over MAT (IEC 61937 type 22, as Kodi passes it through) ---------------------- */

typedef struct bd_mat bd_mat;
typedef struct bd_mat_tracker bd_mat_tracker;
typedef struct bd_mat_placement bd_mat_placement;

typedef struct bd_mat_unit {
    const uint8_t *bytes; /* borrowed until the next call on the handle */
    size_t len;
    uint64_t position;    /* its first byte on the MAT body timeline */
    uint8_t resynced;     /* units were lost before it */
} bd_mat_unit;

typedef struct bd_mat_stats {
    uint64_t frames, bad_frames, undecodable, losses;
} bd_mat_stats;

/* the player's side of a tracker, called in the order the player must act; NULL: not called
 * (mark: place 0). decode: when *has_first is 0, for a unit the decoder produced and the host
 * plays (as sound, or silence awaiting object metadata or for a channel count it cannot
 * play), the host sets *first_place and *has_first = 1 (the first sound, offset carrier words
 * before its burst); never for a duplicate, a failed unit or a decode ending in silence(1).
 * reset (after restart, on a capture gap): selection, renderer, history, resampler, metadata
 * wait, in that order */
typedef struct bd_mat_host {
    void *ctx;
    void (*silence)(void *ctx, uint64_t units);
    void (*quiet)(void *ctx, double frames);
    void (*restart)(void *ctx);
    void (*seek)(void *ctx);
    void (*cut_only)(void *ctx);
    void (*drop_carried)(void *ctx, double since);
    double (*mark)(void *ctx);
    void (*decode)(void *ctx, const uint8_t *unit, size_t len, double offset, uint8_t *has_first, double *first_place);
    void (*reset)(void *ctx);
} bd_mat_host;

bd_mat *bd_mat_open(void);
void bd_mat_close(bd_mat *h);
/* whole S16_LE words: an odd byte at the end is let go */
int32_t bd_mat_push(bd_mat *h, const uint8_t *p, size_t n);
/* 1 a unit in out, 0 none until more is pushed */
int32_t bd_mat_next_unit(bd_mat *h, bd_mat_unit *out);
int32_t bd_mat_reset(bd_mat *h);
int32_t bd_mat_counts(const bd_mat *h, bd_mat_stats *out);
/* 1: the major sync's output timing and samples per unit; 0 none */
int32_t bd_mat_output_timing(const uint8_t *u, size_t n, uint16_t *o, uint16_t *samples);
uint64_t bd_mat_delay_frames(uint16_t o, uint16_t n, uint16_t t, uint32_t fs);
uint64_t bd_mat_to_buffer(uint64_t p);
uint64_t bd_mat_footprint(uint64_t p, size_t len);
int32_t bd_mat_set_input_timing(uint8_t *u, size_t n, uint16_t t);
int32_t bd_mat_zero_fifo(uint8_t *const *units, const size_t *lens, size_t count);
/* Kodi's packer model in the caller's memory (nothing allocated; nothing to close) */
size_t bd_mat_placement_size(void);
size_t bd_mat_placement_align(void);
int32_t bd_mat_placement_init(bd_mat_placement *mem);
int32_t bd_mat_place(bd_mat_placement *h, const uint8_t *u, size_t n, uint64_t *pos);
/* host is copied; its ctx must outlive the tracker */
bd_mat_tracker *bd_mat_tracker_open(const bd_mat_host *host);
void bd_mat_tracker_close(bd_mat_tracker *h);
int32_t bd_mat_tracker_push(bd_mat_tracker *h, const uint8_t *p, size_t n);
/* 1 pause, 2 stop, 3 reset (a gap in the capture); 4 and 5 a cut in the carrier between
   whole bursts (4: the next frame follows on, 5: frames left out), returning 1 when a unit
   begun before the cut was not ended there */
int32_t bd_mat_tracker_event(bd_mat_tracker *h, uint32_t what);
int32_t bd_mat_tracker_take_reference(bd_mat_tracker *h, double *place);
int32_t bd_mat_tracker_take_first(bd_mat_tracker *h, double *place, double *offset);
/* 1: frames (48 kHz) known; rate always filled */
int32_t bd_mat_tracker_fifo(const bd_mat_tracker *h, uint64_t *frames, uint32_t *rate);
int32_t bd_mat_tracker_counts(const bd_mat_tracker *h, bd_mat_stats *out);

#ifdef __cplusplus
}
#endif

#endif
