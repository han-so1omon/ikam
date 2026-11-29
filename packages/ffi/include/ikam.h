/* ikam.h: the C ABI over the ikam kernel (E467). Built from packages/ffi.
 *
 * Contract
 * - Every call that can fail returns an int: IKAM_OK (0) or a negative
 *   code. ikam_last_error() then gives this thread's message, valid until
 *   this thread's next failing call.
 * - Ids are the 32 raw bytes of a BLAKE3 content id (hex in listings).
 * - Reads name a version: a commit id from ikam_resolve or a commit.
 *   A version never changes, so a read at it always gives the same bytes.
 * - Buffers (ikam_buf) and tensors handed out are owned by the caller and
 *   freed only through this library: ikam_buf_free, or the DLPack
 *   tensor's own deleter.
 * - A repo handle may be shared between threads (calls take a lock); a
 *   transaction belongs to one thread and ends with commit or abort,
 *   before the repo is closed.
 * - Nothing panics across this boundary.
 */
#ifndef IKAM_H
#define IKAM_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define IKAM_ABI_VERSION 1u

#define IKAM_OK 0
#define IKAM_ERR (-1)
#define IKAM_NOT_FOUND (-2)
#define IKAM_CONFLICT (-3)
#define IKAM_BAD_ARG (-4)

/* ikam_open flag: cut safetensors files at their tensors on write (E411),
 * so a tensor, or rows of one, reads without rebuilding the whole file. */
#define IKAM_OPEN_TENSOR_CUTS 1u

/* Passed as a length or upper row: to the end. */
#define IKAM_TO_END UINT64_MAX

typedef struct ikam_repo ikam_repo;
typedef struct ikam_tx ikam_tx;

typedef struct {
  uint8_t bytes[32];
} ikam_id;

typedef struct {
  uint8_t *ptr;
  size_t len;
  size_t cap; /* the library's; do not change */
} ikam_buf;

/* DLPack (v0.8 layout), so numpy, PyTorch, JAX and others take a tensor
 * without a copy. Device is CPU; strides NULL means compact row-major. */
typedef struct {
  int32_t device_type;
  int32_t device_id;
} DLDevice;

typedef struct {
  uint8_t code; /* 0 int, 1 uint, 2 float, 4 bfloat, 6 bool */
  uint8_t bits;
  uint16_t lanes;
} DLDataType;

typedef struct {
  void *data;
  DLDevice device;
  int32_t ndim;
  DLDataType dtype;
  int64_t *shape;
  int64_t *strides;
  uint64_t byte_offset;
} DLTensor;

typedef struct DLManagedTensor {
  DLTensor dl_tensor;
  void *manager_ctx;
  void (*deleter)(struct DLManagedTensor *self);
} DLManagedTensor;

uint32_t ikam_abi_version(void);
const char *ikam_last_error(void);

/* Open (creating if missing) the store in directory `dir`. NULL on error. */
ikam_repo *ikam_open(const char *dir, uint32_t flags);
void ikam_close(ikam_repo *repo);
void ikam_buf_free(ikam_buf *buf);

/* --- files at a version ------------------------------------------------ */

/* A ref name or a full hex id to the id it names. */
int ikam_resolve(const ikam_repo *repo, const char *rev, ikam_id *out);

/* What `path` ("" or "/" is the root) names at `version`: its id, and
 * its kind 'F' (file content), 'T' (tree) or 'G' (graph). Either out may
 * be NULL. */
int ikam_lookup(const ikam_repo *repo, const ikam_id *version, const char *path,
                ikam_id *out, uint8_t *kind);

/* The directory `path` at `version`, one entry a line:
 * name TAB kind TAB hex-id LF. */
int ikam_list(const ikam_repo *repo, const ikam_id *version, const char *path,
              ikam_buf *out);

/* Bytes start..start+len of content `content` (pread). The range must lie
 * inside the content; len IKAM_TO_END reads to the end, which rebuilds the
 * whole content. A range read rebuilds only the stored pieces it overlaps. */
int ikam_read(const ikam_repo *repo, const ikam_id *content, uint64_t start,
              uint64_t len, ikam_buf *out);

/* --- writes: one transaction on one ref -------------------------------- */

/* Begin on `refname` at its current head (or none, for a new ref). */
ikam_tx *ikam_tx_begin(const ikam_repo *repo, const char *refname);

/* Store `len` bytes and put them at `path`; `content` (may be NULL) gets
 * their content id. The bytes are stored now; the path changes at commit. */
int ikam_tx_put(ikam_tx *tx, const char *path, const uint8_t *data, size_t len,
                ikam_id *content);
int ikam_tx_remove(ikam_tx *tx, const char *path);

/* Commit the edits over the head the transaction began at, and free it.
 * IKAM_CONFLICT if the ref moved since: begin again from the new head. */
int ikam_tx_commit(ikam_tx *tx, const char *message, ikam_id *out);
void ikam_tx_abort(ikam_tx *tx);

/* --- arrays ------------------------------------------------------------ */

/* Rows row_lo..row_hi (first dimension; row_hi IKAM_TO_END for all) of
 * tensor `name` in the safetensors file `content`, as a DLPack tensor.
 * Reads the header and those rows only. Free with out->deleter(out). */
int ikam_tensor(const ikam_repo *repo, const ikam_id *content, const char *name,
                uint64_t row_lo, uint64_t row_hi, DLManagedTensor **out);

/* Counters for tests: tensors not yet deleted, and tensors whose bytes had
 * to be copied to align them. */
int64_t ikam_live_tensors(void);
int64_t ikam_tensor_copies(void);

#ifdef __cplusplus
}
#endif

#endif /* IKAM_H */
