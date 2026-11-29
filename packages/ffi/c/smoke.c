/* E467 smoke test from C: write a file in a transaction, read it back at
 * the commit, list the directory, and see a second transaction from the
 * same head refused. Build (from packages/ffi, after cargo build --release):
 *   cc -Iinclude c/smoke.c -L$TARGET/release -likam_ffi -o smoke
 * and run with the library on the loader path and a scratch directory:
 *   ./smoke /path/to/scratch-store */
#include <stdio.h>
#include <string.h>

#include "ikam.h"

static int fail(const char *what) {
  fprintf(stderr, "%s: %s\n", what, ikam_last_error());
  return 1;
}

int main(int argc, char **argv) {
  if (argc != 2) return fprintf(stderr, "usage: smoke DIR\n"), 2;
  if (ikam_abi_version() != IKAM_ABI_VERSION) return fprintf(stderr, "abi\n"), 1;
  ikam_repo *r = ikam_open(argv[1], 0);
  if (!r) return fail("open");
  ikam_tx *a = ikam_tx_begin(r, "main"), *b = ikam_tx_begin(r, "main");
  const char *text = "hello from C";
  ikam_id content, commit, head, found;
  if (ikam_tx_put(a, "notes/hello.txt", (const uint8_t *)text, strlen(text), &content)) return fail("put");
  if (ikam_tx_commit(a, "from C", &commit)) return fail("commit");
  ikam_tx_put(b, "other.txt", (const uint8_t *)"x", 1, NULL);
  if (ikam_tx_commit(b, "late", &head) != IKAM_CONFLICT) return fprintf(stderr, "no conflict\n"), 1;
  if (ikam_resolve(r, "main", &head) || memcmp(head.bytes, commit.bytes, 32)) return fail("resolve");
  uint8_t kind = 0;
  if (ikam_lookup(r, &head, "notes/hello.txt", &found, &kind) || kind != 'F') return fail("lookup");
  ikam_buf buf = {0};
  if (ikam_read(r, &found, 6, 4, &buf) || buf.len != 4 || memcmp(buf.ptr, "from", 4)) return fail("read");
  ikam_buf_free(&buf);
  if (ikam_list(r, &head, "notes", &buf)) return fail("list");
  printf("%.*s", (int)buf.len, (const char *)buf.ptr);
  ikam_buf_free(&buf);
  ikam_close(r);
  printf("ok\n");
  return 0;
}
