"""E467: Python over ikam's C ABI (include/ikam.h), with ctypes only.

    repo = Repo("/path/to/store", tensor_cuts=True)
    with repo.transaction("main") as tx:
        tx.put("w.safetensors", data)
    head = repo.resolve("main")
    _, w = repo.lookup(head, "w.safetensors")
    rows = numpy.from_dlpack(repo.tensor(w, "emb", rows=(0, 64)))

Set IKAM_FFI_LIB to the built library (target/release/libikam_ffi.so,
.dylib on macOS). Reads name a version (a commit id), so they never
change under the caller. A tensor's data is its own buffer, freed when
the array that took it is.
"""

import ctypes
import os

OK, ERR, NOT_FOUND, CONFLICT, BAD_ARG = 0, -1, -2, -3, -4
TO_END = 2**64 - 1


class IkamError(Exception):
    pass


class NotFound(IkamError, KeyError):
    pass


class Conflict(IkamError):
    pass


class _Id(ctypes.Structure):
    _fields_ = [("bytes", ctypes.c_uint8 * 32)]


class _Buf(ctypes.Structure):
    _fields_ = [("ptr", ctypes.POINTER(ctypes.c_uint8)), ("len", ctypes.c_size_t), ("cap", ctypes.c_size_t)]


class _DLTensor(ctypes.Structure):
    _fields_ = [
        ("data", ctypes.c_void_p),
        ("device_type", ctypes.c_int32),
        ("device_id", ctypes.c_int32),
        ("ndim", ctypes.c_int32),
        ("code", ctypes.c_uint8),
        ("bits", ctypes.c_uint8),
        ("lanes", ctypes.c_uint16),
        ("shape", ctypes.POINTER(ctypes.c_int64)),
        ("strides", ctypes.POINTER(ctypes.c_int64)),
        ("byte_offset", ctypes.c_uint64),
    ]


class _Managed(ctypes.Structure):
    pass


_DELETER = ctypes.CFUNCTYPE(None, ctypes.POINTER(_Managed))
_Managed._fields_ = [("dl_tensor", _DLTensor), ("manager_ctx", ctypes.c_void_p), ("deleter", _DELETER)]


def _load(path=None):
    lib = ctypes.CDLL(path or os.environ.get("IKAM_FFI_LIB", "libikam_ffi.so"))
    p, s, i, u64 = ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.c_uint64
    sigs = {
        "ikam_abi_version": (ctypes.c_uint32, []),
        "ikam_last_error": (s, []),
        "ikam_open": (p, [s, ctypes.c_uint32]),
        "ikam_close": (None, [p]),
        "ikam_buf_free": (None, [ctypes.POINTER(_Buf)]),
        "ikam_resolve": (i, [p, s, ctypes.POINTER(_Id)]),
        "ikam_lookup": (i, [p, ctypes.POINTER(_Id), s, ctypes.POINTER(_Id), ctypes.POINTER(ctypes.c_uint8)]),
        "ikam_list": (i, [p, ctypes.POINTER(_Id), s, ctypes.POINTER(_Buf)]),
        "ikam_read": (i, [p, ctypes.POINTER(_Id), u64, u64, ctypes.POINTER(_Buf)]),
        "ikam_tx_begin": (p, [p, s]),
        "ikam_tx_put": (i, [p, s, ctypes.c_char_p, ctypes.c_size_t, ctypes.POINTER(_Id)]),
        "ikam_tx_remove": (i, [p, s]),
        "ikam_tx_commit": (i, [p, s, ctypes.POINTER(_Id)]),
        "ikam_tx_abort": (None, [p]),
        "ikam_tensor": (i, [p, ctypes.POINTER(_Id), s, u64, u64, ctypes.POINTER(ctypes.POINTER(_Managed))]),
        "ikam_live_tensors": (ctypes.c_int64, []),
        "ikam_tensor_copies": (ctypes.c_int64, []),
    }
    for name, (res, args) in sigs.items():
        f = getattr(lib, name)
        f.restype, f.argtypes = res, args
    if lib.ikam_abi_version() != 1:
        raise IkamError("ikam ABI version %d, this wrapper speaks 1" % lib.ikam_abi_version())
    return lib


_lib = None


def lib():
    global _lib
    if _lib is None:
        _lib = _load()
    return _lib


def _check(code):
    if code == OK:
        return
    msg = (lib().ikam_last_error() or b"").decode()
    raise {NOT_FOUND: NotFound, CONFLICT: Conflict}.get(code, IkamError)(msg)


def _id(raw):
    out = _Id()
    out.bytes[:] = raw
    return out


def _take(buf):
    try:
        return ctypes.string_at(buf.ptr, buf.len)
    finally:
        lib().ikam_buf_free(ctypes.byref(buf))


# A DLPack capsule frees the tensor if nobody consumed it; a consumer
# renames it "used_dltensor" and calls the tensor's own deleter later.
_api = ctypes.pythonapi
_api.PyCapsule_New.restype = ctypes.py_object
_api.PyCapsule_New.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_void_p]
_api.PyCapsule_IsValid.restype = ctypes.c_int
_api.PyCapsule_IsValid.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
_api.PyCapsule_GetPointer.restype = ctypes.c_void_p
_api.PyCapsule_GetPointer.argtypes = [ctypes.c_void_p, ctypes.c_char_p]


@ctypes.CFUNCTYPE(None, ctypes.c_void_p)
def _capsule_gone(capsule):
    if _api.PyCapsule_IsValid(capsule, b"dltensor"):
        m = ctypes.cast(_api.PyCapsule_GetPointer(capsule, b"dltensor"), ctypes.POINTER(_Managed))
        m.contents.deleter(m)


class Tensor:
    """One DLPack tensor from ikam, for numpy/torch/jax `from_dlpack`."""

    def __init__(self, managed):
        self._m = managed
        t = managed.contents.dl_tensor
        self.shape = tuple(t.shape[k] for k in range(t.ndim))
        self.dtype = (t.code, t.bits)
        self.data_ptr = t.data

    def __dlpack_device__(self):
        return (1, 0)

    def __dlpack__(self, stream=None, max_version=None, dl_device=None, copy=None):
        if copy:
            raise BufferError("ikam tensors are handed over, not copied")
        if self._m is None:
            raise BufferError("this tensor was already taken")
        m, self._m = self._m, None
        return _api.PyCapsule_New(ctypes.cast(m, ctypes.c_void_p), b"dltensor", _capsule_gone)

    def __del__(self):
        if getattr(self, "_m", None) is not None:
            self._m.contents.deleter(self._m)
            self._m = None


class Transaction:
    def __init__(self, repo, ref):
        self._repo = repo
        self._tx = lib().ikam_tx_begin(repo._r, ref.encode())
        if not self._tx:
            _check(ERR)

    def put(self, path, data):
        out = _Id()
        _check(lib().ikam_tx_put(self._tx, path.encode(), bytes(data), len(data), ctypes.byref(out)))
        return bytes(out.bytes)

    def remove(self, path):
        _check(lib().ikam_tx_remove(self._tx, path.encode()))

    def commit(self, message):
        out, tx, self._tx = _Id(), self._tx, None
        _check(lib().ikam_tx_commit(tx, message.encode(), ctypes.byref(out)))
        return bytes(out.bytes)

    def abort(self):
        if self._tx:
            lib().ikam_tx_abort(self._tx)
            self._tx = None

    def __enter__(self):
        return self

    def __exit__(self, kind, value, tb):
        if kind is None and self._tx:
            self.commit("commit")
        self.abort()


class Repo:
    def __init__(self, path, tensor_cuts=False):
        self._r = lib().ikam_open(os.fspath(path).encode(), 1 if tensor_cuts else 0)
        if not self._r:
            _check(ERR)

    def close(self):
        if self._r:
            lib().ikam_close(self._r)
            self._r = None

    def __del__(self):
        self.close()

    def resolve(self, rev):
        out = _Id()
        _check(lib().ikam_resolve(self._r, rev.encode(), ctypes.byref(out)))
        return bytes(out.bytes)

    def lookup(self, version, path):
        out, kind = _Id(), ctypes.c_uint8()
        _check(lib().ikam_lookup(self._r, _id(version), path.encode(), ctypes.byref(out), ctypes.byref(kind)))
        return chr(kind.value), bytes(out.bytes)

    def list(self, version, path=""):
        buf = _Buf()
        _check(lib().ikam_list(self._r, _id(version), path.encode(), ctypes.byref(buf)))
        rows = _take(buf).decode().splitlines()
        return [tuple(r.split("\t")) for r in rows]

    def read(self, content, start=0, length=None):
        buf = _Buf()
        n = TO_END if length is None else length
        _check(lib().ikam_read(self._r, _id(content), start, n, ctypes.byref(buf)))
        return _take(buf)

    def transaction(self, ref):
        return Transaction(self, ref)

    def tensor(self, content, name, rows=None):
        lo, hi = rows if rows else (0, TO_END)
        out = ctypes.POINTER(_Managed)()
        _check(lib().ikam_tensor(self._r, _id(content), name.encode(), lo, hi, ctypes.byref(out)))
        return Tensor(out)
