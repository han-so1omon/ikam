//! E467: a C ABI over the kernel, so other languages bind to ikam's I/O
//! with file and array operations (contract and ownership rules in
//! `include/ikam.h`). Everything reads at a version:
//!
//! - files: resolve a revision to a commit, look a path up at a commit,
//!   list a directory, read a byte range of content (a range read rebuilds
//!   only the stored pieces it overlaps, `range.rs`);
//! - writes: a transaction on one ref (put and remove paths, then commit),
//!   refused with `IKAM_CONFLICT` when the ref moved since it began;
//! - arrays: a safetensors tensor, or rows of it, as a DLPack tensor whose
//!   data is the buffer the kernel produced (no copy unless it is not
//!   aligned to its element), freed by the tensor's deleter.
//!
//! At the boundary: no panic crosses it, an error is a code and a
//! thread-local message, every buffer this library hands out is freed by
//! this library, and ids are their 32 raw bytes. The core functions are
//! generic over the store so tests can count what a read fetches.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use ikam_kernel::{Edit, Error, FsStore, Id, Kind, Object, Repo, Store, TreeEntry};

pub const ABI_VERSION: u32 = 1;
pub const IKAM_OK: i32 = 0;
pub const IKAM_ERR: i32 = -1;
pub const IKAM_NOT_FOUND: i32 = -2;
pub const IKAM_CONFLICT: i32 = -3;
pub const IKAM_BAD_ARG: i32 = -4;
/// `ikam_open` flag: cut safetensors files at their tensors on write (E411).
pub const IKAM_OPEN_TENSOR_CUTS: u32 = 1;

/// Why a call failed, mapped to a return code.
#[derive(Debug)]
pub enum Fail {
    NotFound(String),
    Conflict(String),
    BadArg(String),
    Other(String),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        match e {
            Error::NotFound(_) => Fail::NotFound(e.to_string()),
            Error::RefConflict(_) => Fail::Conflict(e.to_string()),
            Error::InvalidName(_) => Fail::BadArg(e.to_string()),
            e => Fail::Other(e.to_string()),
        }
    }
}

fn bad(msg: impl Into<String>) -> Fail {
    Fail::BadArg(msg.into())
}

// ------------------------------------------------------------- the core

/// The tree a commit (or a tree id itself) names.
pub fn tree_of<S: Store>(repo: &Repo<S>, id: &Id) -> Result<Id, Fail> {
    match repo.get(id)? {
        Object::Commit(c) => Ok(c.tree),
        Object::Tree(_) => Ok(*id),
        _ => Err(bad(format!("{id} is not a commit or a tree"))),
    }
}

/// What `path` names at `version` (a commit or tree): `""` is the root.
pub fn lookup<S: Store>(repo: &Repo<S>, version: &Id, path: &str) -> Result<(Kind, Id), Fail> {
    let mut at = (Kind::Tree, tree_of(repo, version)?);
    for name in path.split('/').filter(|p| !p.is_empty()) {
        let Object::Tree(entries) = repo.get(&at.1)? else {
            return Err(Fail::NotFound(format!("{path}: not a directory")));
        };
        let e = entries.iter().find(|e| e.name == name);
        at = e
            .map(|e| (e.kind, e.id))
            .ok_or_else(|| Fail::NotFound(path.into()))?;
    }
    Ok(at)
}

/// The entries of the directory `path` at `version`.
pub fn list<S: Store>(repo: &Repo<S>, version: &Id, path: &str) -> Result<Vec<TreeEntry>, Fail> {
    match lookup(repo, version, path)? {
        (Kind::Tree, id) => match repo.get(&id)? {
            Object::Tree(entries) => Ok(entries),
            _ => Err(bad("not a tree")),
        },
        _ => Err(bad(format!("{path}: not a directory"))),
    }
}

/// Bytes `start..start + len` of content `id` (the range must be inside
/// it); `None` reads to the end, which rebuilds the whole content.
pub fn read<S: Store>(
    repo: &Repo<S>,
    id: &Id,
    start: u64,
    len: Option<u64>,
) -> Result<Vec<u8>, Fail> {
    match len {
        Some(n) => Ok(repo.read_range(id, start, n)?.0),
        None => {
            let all = repo.read_content(id)?;
            let s = usize::try_from(start).map_err(|_| bad("start"))?;
            all.get(s..)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| bad("start past the end"))
        }
    }
}

/// Commit `edits` on `refname` over `base` (its head when the
/// transaction began): refused if the ref has moved since. The check and
/// the ref update are not one step across processes (see the plan).
pub fn commit_edits<S: Store>(
    repo: &mut Repo<S>,
    refname: &str,
    base: Option<Id>,
    edits: &[Edit],
    message: &str,
) -> Result<Id, Fail> {
    if repo.store().get_ref(refname)? != base {
        return Err(Fail::Conflict(format!(
            "{refname} moved since the transaction began"
        )));
    }
    let root = base.map(|b| tree_of(repo, &b)).transpose()?;
    let tree = repo.edit_tree(root, edits)?;
    Ok(repo.commit(refname, tree, message)?)
}

/// A tensor in a safetensors file: DLPack type code and bits, shape, and
/// its bytes' place in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TensorInfo {
    pub code: u8,
    pub bits: u8,
    pub shape: Vec<u64>,
    pub start: u64,
    pub end: u64,
}

fn dlpack_type(dtype: &str) -> Option<(u8, u8)> {
    Some(match dtype {
        "F64" => (2, 64),
        "F32" => (2, 32),
        "F16" => (2, 16),
        "BF16" => (4, 16),
        "I64" => (0, 64),
        "I32" => (0, 32),
        "I16" => (0, 16),
        "I8" => (0, 8),
        "U64" => (1, 64),
        "U32" => (1, 32),
        "U16" => (1, 16),
        "U8" => (1, 8),
        "BOOL" => (6, 8),
        _ => return None,
    })
}

/// Where tensor `name` is in the safetensors file `id`, read from its
/// header alone (two range reads).
pub fn tensor_info<S: Store>(repo: &Repo<S>, id: &Id, name: &str) -> Result<TensorInfo, Fail> {
    let head = read(repo, id, 0, Some(8))?;
    let n = u64::from_le_bytes(head.try_into().map_err(|_| bad("short file"))?);
    if n > 100 << 20 {
        return Err(bad("not a safetensors file (header too large)"));
    }
    let json: serde_json::Value = serde_json::from_slice(&read(repo, id, 8, Some(n))?)
        .map_err(|e| bad(format!("safetensors header: {e}")))?;
    let t = json
        .get(name)
        .ok_or_else(|| Fail::NotFound(format!("tensor {name}")))?;
    let dtype = t["dtype"]
        .as_str()
        .and_then(dlpack_type)
        .ok_or_else(|| bad("dtype"))?;
    let num = |v: &serde_json::Value| v.as_u64().ok_or_else(|| bad("header number"));
    let shape = t["shape"].as_array().ok_or_else(|| bad("shape"))?;
    let shape = shape.iter().map(num).collect::<Result<Vec<u64>, Fail>>()?;
    let off = t["data_offsets"]
        .as_array()
        .filter(|o| o.len() == 2)
        .ok_or_else(|| bad("data_offsets"))?;
    let (s, e) = (num(&off[0])?, num(&off[1])?);
    let elems: u64 = shape.iter().product();
    if e < s || elems * (dtype.1 as u64 / 8) != e - s {
        return Err(bad("data_offsets do not match shape and dtype"));
    }
    Ok(TensorInfo {
        code: dtype.0,
        bits: dtype.1,
        shape,
        start: 8 + n + s,
        end: 8 + n + e,
    })
}

/// Rows `lo..hi` (first dimension) of tensor `name`, and their bytes:
/// one range read of just those rows.
pub fn tensor_rows<S: Store>(
    repo: &Repo<S>,
    id: &Id,
    name: &str,
    lo: u64,
    hi: Option<u64>,
) -> Result<(TensorInfo, Vec<u8>), Fail> {
    let mut t = tensor_info(repo, id, name)?;
    if !t.shape.is_empty() {
        let rows = t.shape[0];
        let hi = hi.unwrap_or(rows);
        if lo > hi || hi > rows {
            return Err(bad(format!("rows {lo}..{hi} of {rows}")));
        }
        let row = (t.end - t.start).checked_div(rows).unwrap_or(0);
        t.start += lo * row;
        t.end = t.start + (hi - lo) * row;
        t.shape[0] = hi - lo;
    }
    let bytes = read(repo, id, t.start, Some(t.end - t.start))?;
    Ok((t, bytes))
}

// ------------------------------------------------------------- the ABI

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IkamId {
    pub bytes: [u8; 32],
}

/// Bytes owned by this library: free with `ikam_buf_free`.
#[repr(C)]
pub struct IkamBuf {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

pub struct IkamRepo {
    repo: Mutex<Repo<FsStore>>,
}

pub struct IkamTx {
    repo: *const IkamRepo,
    refname: String,
    base: Option<Id>,
    edits: Vec<Edit>,
}

thread_local! {
    static LAST: RefCell<CString> = RefCell::new(CString::default());
}

fn set_last(msg: &str) {
    let c = CString::new(msg.replace('\0', " ")).unwrap_or_default();
    LAST.with(|l| *l.borrow_mut() = c);
}

/// Run `f`, catching panics; the return code, with the message kept.
fn entry(f: impl FnOnce() -> Result<(), Fail>) -> i32 {
    let (code, msg) = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => return IKAM_OK,
        Ok(Err(Fail::NotFound(m))) => (IKAM_NOT_FOUND, m),
        Ok(Err(Fail::Conflict(m))) => (IKAM_CONFLICT, m),
        Ok(Err(Fail::BadArg(m))) => (IKAM_BAD_ARG, m),
        Ok(Err(Fail::Other(m))) => (IKAM_ERR, m),
        Err(_) => (IKAM_ERR, "panic inside ikam".to_string()),
    };
    set_last(&msg);
    code
}

/// A C string argument as UTF-8.
unsafe fn text<'a>(p: *const c_char) -> Result<&'a str, Fail> {
    if p.is_null() {
        return Err(bad("null string"));
    }
    // SAFETY: the caller passes a NUL-terminated string (ikam.h).
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .map_err(|_| bad("string is not UTF-8"))
}

unsafe fn id_arg(p: *const IkamId) -> Result<Id, Fail> {
    // SAFETY: the caller passes a valid ikam_id or null.
    unsafe { p.as_ref() }
        .map(|i| Id::from_bytes(i.bytes))
        .ok_or_else(|| bad("null id"))
}

unsafe fn put_id(p: *mut IkamId, id: Id) {
    // SAFETY: the caller passes room for an ikam_id or null.
    if let Some(out) = unsafe { p.as_mut() } {
        out.bytes = *id.as_bytes();
    }
}

unsafe fn put_buf(out: *mut IkamBuf, bytes: Vec<u8>) -> Result<(), Fail> {
    // SAFETY: the caller passes room for an ikam_buf or null.
    let out = unsafe { out.as_mut() }.ok_or_else(|| bad("null buffer"))?;
    let mut v = std::mem::ManuallyDrop::new(bytes);
    *out = IkamBuf {
        ptr: v.as_mut_ptr(),
        len: v.len(),
        cap: v.capacity(),
    };
    Ok(())
}

unsafe fn with_repo<T>(
    r: *const IkamRepo,
    f: impl FnOnce(&mut Repo<FsStore>) -> Result<T, Fail>,
) -> Result<T, Fail> {
    // SAFETY: `r` came from ikam_open and is not closed (ikam.h).
    let r = unsafe { r.as_ref() }.ok_or_else(|| bad("null repo"))?;
    let mut g = r.repo.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

#[unsafe(no_mangle)]
pub extern "C" fn ikam_abi_version() -> u32 {
    ABI_VERSION
}

/// The last error on this thread; valid until this thread's next failing call.
#[unsafe(no_mangle)]
pub extern "C" fn ikam_last_error() -> *const c_char {
    LAST.with(|l| l.borrow().as_ptr())
}

/// # Safety
/// `dir` is a NUL-terminated path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_open(dir: *const c_char, flags: u32) -> *mut IkamRepo {
    let mut out = std::ptr::null_mut();
    entry(|| {
        let store = FsStore::open(unsafe { text(dir) }?)?;
        let mut repo = Repo::new(store);
        repo.tensor_cuts = flags & IKAM_OPEN_TENSOR_CUTS != 0;
        out = Box::into_raw(Box::new(IkamRepo {
            repo: Mutex::new(repo),
        }));
        Ok(())
    });
    out
}

/// # Safety
/// `r` came from `ikam_open`; no transaction on it is open.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_close(r: *mut IkamRepo) {
    if !r.is_null() {
        // SAFETY: as documented.
        drop(unsafe { Box::from_raw(r) });
    }
}

/// # Safety
/// `b` is a buffer this library filled, or zeroed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_buf_free(b: *mut IkamBuf) {
    // SAFETY: as documented; the parts came from a Vec<u8>.
    if let Some(b) = unsafe { b.as_mut() }
        && !b.ptr.is_null()
    {
        drop(unsafe { Vec::from_raw_parts(b.ptr, b.len, b.cap) });
        *b = IkamBuf {
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        };
    }
}

/// # Safety
/// Pointers as in ikam.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_resolve(
    r: *const IkamRepo,
    rev: *const c_char,
    out: *mut IkamId,
) -> i32 {
    entry(|| {
        let rev = unsafe { text(rev) }?;
        let id = unsafe { with_repo(r, |repo| Ok(repo.resolve(rev)?)) }?;
        unsafe { put_id(out, id) };
        Ok(())
    })
}

fn kind_byte(k: Kind) -> u8 {
    match k {
        Kind::File => b'F',
        Kind::Tree => b'T',
        Kind::Graph => b'G',
    }
}

/// # Safety
/// Pointers as in ikam.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_lookup(
    r: *const IkamRepo,
    version: *const IkamId,
    path: *const c_char,
    out: *mut IkamId,
    kind: *mut u8,
) -> i32 {
    entry(|| {
        let (v, path) = (unsafe { id_arg(version) }?, unsafe { text(path) }?);
        let (k, id) = unsafe { with_repo(r, |repo| lookup(repo, &v, path)) }?;
        unsafe { put_id(out, id) };
        // SAFETY: the caller passes room for a byte or null.
        if let Some(kind) = unsafe { kind.as_mut() } {
            *kind = kind_byte(k);
        }
        Ok(())
    })
}

/// # Safety
/// Pointers as in ikam.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_list(
    r: *const IkamRepo,
    version: *const IkamId,
    path: *const c_char,
    out: *mut IkamBuf,
) -> i32 {
    entry(|| {
        let (v, path) = (unsafe { id_arg(version) }?, unsafe { text(path) }?);
        let entries = unsafe { with_repo(r, |repo| list(repo, &v, path)) }?;
        let mut s = String::new();
        for e in entries {
            s.push_str(&format!(
                "{}\t{}\t{}\n",
                e.name,
                kind_byte(e.kind) as char,
                e.id
            ));
        }
        unsafe { put_buf(out, s.into_bytes()) }
    })
}

/// # Safety
/// Pointers as in ikam.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_read(
    r: *const IkamRepo,
    content: *const IkamId,
    start: u64,
    len: u64,
    out: *mut IkamBuf,
) -> i32 {
    entry(|| {
        let id = unsafe { id_arg(content) }?;
        let len = (len != u64::MAX).then_some(len);
        let bytes = unsafe { with_repo(r, |repo| read(repo, &id, start, len)) }?;
        unsafe { put_buf(out, bytes) }
    })
}

/// # Safety
/// Pointers as in ikam.h; the transaction ends (commit or abort) before
/// `r` is closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_tx_begin(r: *const IkamRepo, refname: *const c_char) -> *mut IkamTx {
    let mut out = std::ptr::null_mut();
    entry(|| {
        let refname = unsafe { text(refname) }?.to_string();
        let base = unsafe { with_repo(r, |repo| Ok(repo.store().get_ref(&refname)?)) }?;
        out = Box::into_raw(Box::new(IkamTx {
            repo: r,
            refname,
            base,
            edits: Vec::new(),
        }));
        Ok(())
    });
    out
}

/// # Safety
/// Pointers as in ikam.h; `data` holds `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_tx_put(
    t: *mut IkamTx,
    path: *const c_char,
    data: *const u8,
    len: usize,
    content: *mut IkamId,
) -> i32 {
    entry(|| {
        // SAFETY: `t` came from ikam_tx_begin and has not ended.
        let t = unsafe { t.as_mut() }.ok_or_else(|| bad("null transaction"))?;
        let path = unsafe { text(path) }?.to_string();
        let bytes = match len {
            0 => &[][..],
            _ if data.is_null() => return Err(bad("null data")),
            // SAFETY: as documented.
            _ => unsafe { std::slice::from_raw_parts(data, len) },
        };
        let id = unsafe { with_repo(t.repo, |repo| Ok(repo.put_content(bytes)?.id)) }?;
        t.edits.push(Edit::Put { path, id });
        unsafe { put_id(content, id) };
        Ok(())
    })
}

/// # Safety
/// Pointers as in ikam.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_tx_remove(t: *mut IkamTx, path: *const c_char) -> i32 {
    entry(|| {
        // SAFETY: `t` came from ikam_tx_begin and has not ended.
        let t = unsafe { t.as_mut() }.ok_or_else(|| bad("null transaction"))?;
        t.edits.push(Edit::Remove {
            path: unsafe { text(path) }?.to_string(),
        });
        Ok(())
    })
}

/// Commit and free the transaction (whatever the result).
///
/// # Safety
/// `t` came from `ikam_tx_begin` and is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_tx_commit(
    t: *mut IkamTx,
    message: *const c_char,
    out: *mut IkamId,
) -> i32 {
    entry(|| {
        if t.is_null() {
            return Err(bad("null transaction"));
        }
        // SAFETY: as documented.
        let t = unsafe { Box::from_raw(t) };
        let msg = unsafe { text(message) }?;
        let id = unsafe {
            with_repo(t.repo, |repo| {
                commit_edits(repo, &t.refname, t.base, &t.edits, msg)
            })
        }?;
        unsafe { put_id(out, id) };
        Ok(())
    })
}

/// # Safety
/// `t` came from `ikam_tx_begin` and is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_tx_abort(t: *mut IkamTx) {
    if !t.is_null() {
        // SAFETY: as documented.
        drop(unsafe { Box::from_raw(t) });
    }
}

// ------------------------------------------------------------- DLPack

#[repr(C)]
pub struct DLDevice {
    pub device_type: i32,
    pub device_id: i32,
}

#[repr(C)]
pub struct DLDataType {
    pub code: u8,
    pub bits: u8,
    pub lanes: u16,
}

#[repr(C)]
pub struct DLTensor {
    pub data: *mut c_void,
    pub device: DLDevice,
    pub ndim: i32,
    pub dtype: DLDataType,
    pub shape: *mut i64,
    pub strides: *mut i64,
    pub byte_offset: u64,
}

#[repr(C)]
pub struct DLManagedTensor {
    pub dl_tensor: DLTensor,
    pub manager_ctx: *mut c_void,
    pub deleter: Option<unsafe extern "C" fn(*mut DLManagedTensor)>,
}

/// What a tensor's deleter frees.
enum Data {
    Bytes(#[allow(dead_code)] Vec<u8>),
    /// A copy, made only when the bytes were not aligned to the element.
    Words(#[allow(dead_code)] Vec<u64>),
}

struct Owned {
    _data: Data,
    shape: Vec<i64>,
}

static LIVE: AtomicI64 = AtomicI64::new(0);
static COPIES: AtomicI64 = AtomicI64::new(0);

unsafe extern "C" fn drop_managed(p: *mut DLManagedTensor) {
    if p.is_null() {
        return;
    }
    // SAFETY: `p` and its context came from `managed`'s Boxes.
    let m = unsafe { Box::from_raw(p) };
    drop(unsafe { Box::from_raw(m.manager_ctx as *mut Owned) });
    LIVE.fetch_sub(1, Ordering::SeqCst);
}

/// A DLPack tensor (CPU, compact row-major) over `bytes`.
pub fn managed(t: &TensorInfo, bytes: Vec<u8>) -> *mut DLManagedTensor {
    let elem = (t.bits as usize / 8).max(1);
    let (data, ptr) = if (bytes.as_ptr() as usize).is_multiple_of(elem) {
        let p = bytes.as_ptr() as *mut c_void;
        (Data::Bytes(bytes), p)
    } else {
        COPIES.fetch_add(1, Ordering::SeqCst);
        let mut w = vec![0u64; bytes.len().div_ceil(8)];
        // SAFETY: `w` holds at least `bytes.len()` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), w.as_mut_ptr() as *mut u8, bytes.len())
        };
        let p = w.as_mut_ptr() as *mut c_void;
        (Data::Words(w), p)
    };
    let mut owned = Box::new(Owned {
        _data: data,
        shape: t.shape.iter().map(|&d| d as i64).collect(),
    });
    let dl_tensor = DLTensor {
        data: ptr,
        device: DLDevice {
            device_type: 1,
            device_id: 0,
        },
        ndim: owned.shape.len() as i32,
        dtype: DLDataType {
            code: t.code,
            bits: t.bits,
            lanes: 1,
        },
        shape: owned.shape.as_mut_ptr(),
        strides: std::ptr::null_mut(),
        byte_offset: 0,
    };
    LIVE.fetch_add(1, Ordering::SeqCst);
    let ctx = Box::into_raw(owned) as *mut c_void;
    Box::into_raw(Box::new(DLManagedTensor {
        dl_tensor,
        manager_ctx: ctx,
        deleter: Some(drop_managed),
    }))
}

/// # Safety
/// Pointers as in ikam.h.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ikam_tensor(
    r: *const IkamRepo,
    content: *const IkamId,
    name: *const c_char,
    row_lo: u64,
    row_hi: u64,
    out: *mut *mut DLManagedTensor,
) -> i32 {
    entry(|| {
        let (id, name) = (unsafe { id_arg(content) }?, unsafe { text(name) }?);
        let hi = (row_hi != u64::MAX).then_some(row_hi);
        let (t, bytes) = unsafe { with_repo(r, |repo| tensor_rows(repo, &id, name, row_lo, hi)) }?;
        // SAFETY: the caller passes room for a pointer.
        let out = unsafe { out.as_mut() }.ok_or_else(|| bad("null out"))?;
        *out = managed(&t, bytes);
        Ok(())
    })
}

/// DLPack tensors handed out and not yet deleted.
#[unsafe(no_mangle)]
pub extern "C" fn ikam_live_tensors() -> i64 {
    LIVE.load(Ordering::SeqCst)
}

/// Tensors that had to be copied to align their data.
#[unsafe(no_mangle)]
pub extern "C" fn ikam_tensor_copies() -> i64 {
    COPIES.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests;
