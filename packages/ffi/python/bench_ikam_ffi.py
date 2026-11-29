"""E467: what a Python read through the C ABI costs, against a plain
file read. Run: IKAM_FFI_LIB=path/to/libikam_ffi.so python3 bench_ikam_ffi.py
"""

import os
import tempfile
import time

import numpy as np

import ikam_ffi as ik
from test_ikam_ffi import safetensors


def per_call(n, f):
    t = time.perf_counter()
    for _ in range(n):
        f()
    return (time.perf_counter() - t) * 1e6 / n


def main():
    with tempfile.TemporaryDirectory() as d:
        repo = ik.Repo(os.path.join(d, "store"), tensor_cuts=True)
        rng = np.random.default_rng(467)
        emb = rng.standard_normal((32_000, 256), dtype=np.float32)
        with repo.transaction("main") as tx:
            small = tx.put("small", bytes(64))
            w = tx.put("w.safetensors", safetensors({"emb": emb}))
        plain = os.path.join(d, "small")
        with open(plain, "wb") as f:
            f.write(bytes(64))
        fd = os.open(plain, os.O_RDONLY)
        print("read 64 B: plain os.pread %.2f us, ikam via ctypes %.2f us"
              % (per_call(20_000, lambda: os.pread(fd, 64, 0)), per_call(20_000, lambda: repo.read(small, 0, 64))))
        os.close(fd)
        t = time.perf_counter()
        rows = np.from_dlpack(repo.tensor(w, "emb", rows=(0, 64)))
        took = (time.perf_counter() - t) * 1e3
        assert np.array_equal(rows, emb[:64])
        t = time.perf_counter()
        whole = repo.read(w)
        print("64 rows of a 32000x256 table: %.1f ms; whole file (%d B) %.1f ms"
              % (took, len(whole), (time.perf_counter() - t) * 1e3))
        repo.close()


if __name__ == "__main__":
    main()
