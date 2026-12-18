/*
 * Tiny front end to Apple's reference LZFSE/LZVN library
 * (https://github.com/lzfse/lzfse, BSD-3-Clause), used only to produce
 * independent test vectors for FSBridge's decmpfs decoders, inside a
 * throw-away container (scripts/decmpfs-vectors.sh).
 *
 *   decmpfs-codec lzvn-encode  <in> <out>   raw LZVN stream (lzvn_encode_buffer)
 *   decmpfs-codec lzfse-encode <in> <out>   LZFSE stream (lzfse_encode_buffer)
 *   decmpfs-codec lzvn-decode  <in> <out> <size>
 *   decmpfs-codec lzfse-decode <in> <out> <size>
 *
 * Exit status 2: the encoder could not encode the input (it does not fit).
 * Decoders write what the reference decoder produced (at most <size> + 1
 * bytes); exit status 3: the LZVN stream had no end-of-stream opcode.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "lzfse.h"
#include "lzfse_internal.h"
#include "lzvn_decode_base.h"

static unsigned char *slurp(const char *p, size_t *n) {
  FILE *f = fopen(p, "rb");
  if (!f) { perror(p); exit(1); }
  fseek(f, 0, SEEK_END);
  long len = ftell(f);
  fseek(f, 0, SEEK_SET);
  unsigned char *b = malloc(len + 1);
  if (!b || fread(b, 1, len, f) != (size_t)len) { perror(p); exit(1); }
  fclose(f);
  *n = (size_t)len;
  return b;
}

static void spit(const char *p, const unsigned char *b, size_t n) {
  FILE *f = fopen(p, "wb");
  if (!f || fwrite(b, 1, n, f) != n || fclose(f)) { perror(p); exit(1); }
}

int main(int argc, char **argv) {
  if (argc < 4) { fprintf(stderr, "usage: see source\n"); return 1; }
  size_t n;
  unsigned char *in = slurp(argv[2], &n);
  const char *mode = argv[1];
  if (!strcmp(mode, "lzvn-encode") || !strcmp(mode, "lzfse-encode")) {
    size_t cap = 2 * n + 4096;
    unsigned char *out = malloc(cap);
    size_t m;
    if (!strcmp(mode, "lzvn-encode")) {
      void *work = malloc(lzvn_encode_scratch_size());
      m = lzvn_encode_buffer(out, cap, in, n, work);
    } else {
      void *work = malloc(lzfse_encode_scratch_size());
      m = lzfse_encode_buffer(out, cap, in, n, work);
    }
    if (m == 0 && n != 0) return 2;
    spit(argv[3], out, m);
    return 0;
  }
  if (argc < 5) { fprintf(stderr, "decode needs <size>\n"); return 1; }
  size_t want = strtoul(argv[4], NULL, 10);
  unsigned char *out = malloc(want + 1);
  size_t m;
  if (!strcmp(mode, "lzvn-decode")) {
    lzvn_decoder_state st;
    memset(&st, 0, sizeof st);
    st.src = in;
    st.src_end = in + n;
    st.dst = st.dst_begin = out;
    st.dst_end = out + want + 1;
    lzvn_decode(&st);
    m = (size_t)(st.dst - out);
    spit(argv[3], out, m);
    return st.end_of_stream ? 0 : 3;
  } else {
    void *work = malloc(lzfse_decode_scratch_size());
    m = lzfse_decode_buffer(out, want + 1, in, n, work);
  }
  spit(argv[3], out, m);
  return 0;
}
