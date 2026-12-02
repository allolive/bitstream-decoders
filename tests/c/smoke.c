/* SPDX-License-Identifier: LGPL-3.0-or-later */
/*
 * The C ABI from C: a TrueHD stream's access units and a DTS core stream through
 * libbitstream_decoders.so, and the E-AC-3 fixture when the build has the E-AC-3 core.
 * Prints what each gave; exits non-zero on anything unexpected.
 *
 *   cc tests/c/smoke.c -Iinclude -L<dir> -lbitstream_decoders -Wl,-rpath,<dir> -o smoke
 *   ./smoke tests/data/truehd/fba_atmos_obj.mlp vendor/dca/tests/fixtures/dts_core_tone_10f.dts tests/data/tones-5.1.ec3
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "bitstream_decoders.h"

static unsigned char *slurp(const char *path, size_t *n) {
    FILE *f = fopen(path, "rb");
    if (!f) { perror(path); exit(2); }
    fseek(f, 0, SEEK_END);
    *n = (size_t)ftell(f);
    fseek(f, 0, SEEK_SET);
    unsigned char *b = malloc(*n);
    if (fread(b, 1, *n, f) != *n) { perror(path); exit(2); }
    fclose(f);
    return b;
}

static void say(const uint8_t *line, size_t len) { fprintf(stderr, "log: %.*s\n", (int)len, (const char *)line); }

int main(int argc, char **argv) {
    if (argc < 3) { fprintf(stderr, "usage: smoke TRUEHD DTS [EAC3]\n"); return 2; }
    if (bd_abi_version() != BD_ABI_VERSION) { fprintf(stderr, "ABI %u\n", bd_abi_version()); return 1; }
    bd_host host = { BD_ABI_VERSION, NULL, NULL, NULL, say };
    if (bd_init(&host) != BD_OK) return 1;

    size_t n;
    unsigned char *b = slurp(argv[1], &n);
    bd_thd *t = bd_thd_open();
    size_t units = 0, payloads = 0, samples = 0;
    bd_thd_push(t, b, n);
    for (;;) {
        int32_t s = bd_thd_next(t, 0);
        if (s == BD_THD_MORE) break;
        if (s != BD_THD_DECODED) continue;
        bd_thd_out o;
        if (bd_thd_output(t, &o) != BD_OK) return 1;
        units++;
        samples += o.samples;
        payloads += o.meta.n_payloads;
        /* the layout as the library wrote it: every payload's blocks and elements in range */
        for (size_t i = 0; i < o.meta.n_payloads; i++) {
            const bd_meta_payload *p = &o.meta.payloads[i];
            if (p->first_block + p->blocks > o.meta.n_blocks) return 1;
            if (p->first_element + (size_t)p->blocks * p->elements > o.meta.n_elements) return 1;
            if (p->first_bed + p->n_beds > o.meta.n_beds) return 1;
            for (size_t e = 0; e < (size_t)p->blocks * p->elements; e++)
                if (o.meta.elements[p->first_element + e].what > BD_WHAT_OBJECT) return 1;
        }
        if (o.channels > 16 || o.rate < 44100) return 1;
    }
    printf("truehd: %zu units, %zu samples, %zu metadata payloads\n", units, samples, payloads);
    bd_thd_close(t);
    free(b);
    if (units == 0) return 1;

    b = slurp(argv[2], &n);
    bd_dts *d = bd_dts_open(NULL, 2, 48000);
    /* elementary core frames: each starts 7F FE 80 01 */
    size_t at = 0, frames = 0;
    while (at + 4 <= n) {
        size_t next = at + 4;
        while (next + 4 <= n && memcmp(b + next, "\x7f\xfe\x80\x01", 4) != 0) next++;
        if (next + 4 > n) next = n;
        bd_dts_push_frame(d, b + at, next - at);
        const bd_dts_unit *u;
        while ((u = bd_dts_next_unit(d)) != NULL) {
            frames++;
            if (u->named == 0 || u->samples == 0) return 1;
            bd_dts_recycle(d, u);
        }
        at = next;
    }
    printf("dts: %zu frames\n", frames);
    bd_dts_close(d);
    free(b);
    if (frames == 0) return 1;

    if (argc > 3) {
        bd_eac3 *e = bd_eac3_open(NULL);
        if (!e) {
            printf("e-ac-3: no core in this build\n");
        } else {
            b = slurp(argv[3], &n);
            bd_eac3_push_syncframes(e, b, n);
            bd_eac3_control(e, 0);
            const bd_eac3_unit *u;
            size_t k = 0;
            while ((u = bd_eac3_next_unit(e)) != NULL) {
                size_t len;
                const uint8_t *l = bd_label_name(u->labels[0], &len);
                if (k++ == 0) printf("e-ac-3: %zu elements at %u Hz, the first %.*s\n", u->elements, u->rate, (int)len, (const char *)l);
                bd_eac3_recycle(e, u);
            }
            printf("e-ac-3: %zu units\n", k);
            bd_eac3_close(e);
            free(b);
            if (k == 0) return 1;
        }
    }
    printf("panics caught: %llu\n", (unsigned long long)bd_panics());
    return 0;
}
