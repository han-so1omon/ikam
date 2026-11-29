"""E467: the Python binding over the C ABI. Run with IKAM_FFI_LIB set:
    IKAM_FFI_LIB=path/to/libikam_ffi.so python3 -m unittest test_ikam_ffi
"""

import gc
import json
import struct
import tempfile
import unittest

import numpy as np

import ikam_ffi as ik


def safetensors(arrays):
    header, data = {}, b""
    for name, a in arrays.items():
        a = np.ascontiguousarray(a, dtype=np.float32)
        header[name] = {"dtype": "F32", "shape": list(a.shape), "data_offsets": [len(data), len(data) + a.nbytes]}
        data += a.tobytes()
    h = json.dumps(header).encode()
    h += b" " * (-len(h) % 8)
    return struct.pack("<Q", len(h)) + h + data


class Binding(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.repo = ik.Repo(self.dir.name, tensor_cuts=True)

    def tearDown(self):
        self.repo.close()
        self.dir.cleanup()

    def test_versions_read_as_they_were(self):
        with self.repo.transaction("main") as tx:
            tx.put("a.txt", b"first")
        v1 = self.repo.resolve("main")
        tx = self.repo.transaction("main")
        tx.put("a.txt", b"second")
        v2 = tx.commit("two")
        self.assertEqual(self.repo.read(self.repo.lookup(v1, "a.txt")[1]), b"first")
        self.assertEqual(self.repo.read(self.repo.lookup(v2, "a.txt")[1], 1, 3), b"eco")
        self.assertEqual([r[0] for r in self.repo.list(v2)], ["a.txt"])
        with self.assertRaises(ik.NotFound):
            self.repo.lookup(v2, "nope")

    def test_a_late_transaction_conflicts(self):
        a, b = self.repo.transaction("main"), self.repo.transaction("main")
        a.put("x", b"1")
        a.commit("a")
        b.put("y", b"2")
        with self.assertRaises(ik.Conflict):
            b.commit("b")

    def test_tensor_rows_are_zero_copy_and_freed(self):
        rng = np.random.default_rng(467)
        emb = rng.standard_normal((300, 128), dtype=np.float32)
        with self.repo.transaction("main") as tx:
            w = tx.put("w.safetensors", safetensors({"emb": emb, "bias": emb[:, :1]}))
        before, copies = ik.lib().ikam_live_tensors(), ik.lib().ikam_tensor_copies()
        t = self.repo.tensor(w, "emb", rows=(10, 74))
        arr = np.from_dlpack(t)
        self.assertEqual(arr.ctypes.data, t.data_ptr)
        np.testing.assert_array_equal(arr, emb[10:74])
        self.assertEqual(ik.lib().ikam_live_tensors(), before + 1)
        del arr, t
        gc.collect()
        self.assertEqual(ik.lib().ikam_live_tensors(), before)
        self.repo.tensor(w, "bias")  # never taken: freed with its wrapper
        gc.collect()
        self.assertEqual(ik.lib().ikam_live_tensors(), before)
        self.assertEqual(ik.lib().ikam_tensor_copies(), copies)


if __name__ == "__main__":
    unittest.main()
