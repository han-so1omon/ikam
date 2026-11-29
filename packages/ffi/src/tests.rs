use std::ffi::CString;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;

use ikam_kernel::MemStore;

use super::*;

/// A store that counts the stored bytes reads fetch.
#[derive(Default)]
pub struct Counting {
    inner: MemStore,
    pub bytes: AtomicU64,
}

impl Store for Counting {
    fn write(&mut self, id: Id, encoded: &[u8]) -> Result<bool, Error> {
        self.inner.write(id, encoded)
    }
    fn replace(&mut self, id: Id, encoded: &[u8]) -> Result<(), Error> {
        self.inner.replace(id, encoded)
    }
    fn read(&self, id: &Id) -> Result<Vec<u8>, Error> {
        let out = self.inner.read(id)?;
        self.bytes.fetch_add(out.len() as u64, Relaxed);
        Ok(out)
    }
    fn read_head(&self, id: &Id, n: usize) -> Result<Vec<u8>, Error> {
        let out = self.inner.read_head(id, n)?;
        self.bytes.fetch_add(out.len() as u64, Relaxed);
        Ok(out)
    }
    fn has(&self, id: &Id) -> bool {
        self.inner.has(id)
    }
    fn ids(&self) -> Result<Vec<Id>, Error> {
        self.inner.ids()
    }
    fn ids_with_prefix(&self, prefix: &[u8]) -> Result<Vec<Id>, Error> {
        self.inner.ids_with_prefix(prefix)
    }
    fn delete(&mut self, id: &Id) -> Result<(), Error> {
        self.inner.delete(id)
    }
    fn get_ref(&self, name: &str) -> Result<Option<Id>, Error> {
        self.inner.get_ref(name)
    }
    fn set_ref(&mut self, name: &str, expected: Option<Id>, new: Id) -> Result<(), Error> {
        self.inner.set_ref(name, expected, new)
    }
    fn refs(&self) -> Result<Vec<(String, Id)>, Error> {
        self.inner.refs()
    }
}

/// A safetensors file of f32 tensors `(name, rows, cols)`, values from a
/// fixed pseudo-random sequence.
pub fn safetensors(tensors: &[(&str, usize, usize)]) -> Vec<u8> {
    let (mut header, mut data) = (serde_json::Map::new(), Vec::new());
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for &(name, rows, cols) in tensors {
        let start = data.len();
        for _ in 0..rows * cols {
            // xorshift: values like trained weights, which barely compress.
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = (x >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
            data.extend_from_slice(&v.to_le_bytes());
        }
        let t = serde_json::json!({"dtype": "F32", "shape": [rows, cols], "data_offsets": [start, data.len()]});
        header.insert(name.to_string(), t);
    }
    let mut h = serde_json::to_vec(&header).unwrap();
    while h.len() % 8 != 0 {
        h.push(b' ');
    }
    let mut out = (h.len() as u64).to_le_bytes().to_vec();
    out.extend(h);
    out.extend(data);
    out
}

fn put(repo: &mut Repo<impl Store>, refname: &str, files: &[(&str, &[u8])], msg: &str) -> Id {
    let base = repo.store().get_ref(refname).unwrap();
    let edits: Vec<Edit> = files
        .iter()
        .map(|(p, b)| Edit::Put {
            path: p.to_string(),
            id: repo.put_content(b).unwrap().id,
        })
        .collect();
    commit_edits(repo, refname, base, &edits, msg).unwrap()
}

#[test]
fn reads_at_a_version_stay_as_they_were() {
    let mut repo = Repo::new(MemStore::default());
    let v1 = put(
        &mut repo,
        "main",
        &[("docs/a.txt", b"first"), ("b.txt", b"bee")],
        "one",
    );
    let v2 = put(&mut repo, "main", &[("docs/a.txt", b"second")], "two");
    let (k, a1) = lookup(&repo, &v1, "docs/a.txt").unwrap();
    assert_eq!(
        (k, read(&repo, &a1, 0, None).unwrap()),
        (Kind::File, b"first".to_vec())
    );
    let (_, a2) = lookup(&repo, &v2, "/docs/a.txt").unwrap();
    assert_eq!(read(&repo, &a2, 1, Some(3)).unwrap(), b"eco");
    let names: Vec<String> = list(&repo, &v2, "")
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["b.txt", "docs"]);
    assert!(matches!(
        lookup(&repo, &v2, "docs/nope"),
        Err(Fail::NotFound(_))
    ));
    assert_eq!(repo.resolve("main").unwrap(), v2);
}

#[test]
fn a_transaction_over_a_moved_ref_is_refused() {
    let mut repo = Repo::new(MemStore::default());
    let v1 = put(&mut repo, "main", &[("a", b"1")], "one");
    let id = repo.put_content(b"2").unwrap().id;
    let edit = [Edit::Put {
        path: "a".into(),
        id,
    }];
    commit_edits(&mut repo, "main", Some(v1), &edit, "two").unwrap();
    let again = commit_edits(&mut repo, "main", Some(v1), &edit, "two again");
    assert!(matches!(again, Err(Fail::Conflict(_))));
}

/// Stored bytes fetched to read rows `lo..hi` of each tensor, and the
/// whole file, for `file` stored with tensor cuts.
pub fn fetches(file: &[u8], names: &[&str], lo: u64, hi: u64) -> (Vec<u64>, u64) {
    let mut repo = Repo::new(Counting::default());
    repo.tensor_cuts = true;
    let v = put(&mut repo, "main", &[("w.safetensors", file)], "weights");
    let (_, id) = lookup(&repo, &v, "w.safetensors").unwrap();
    let mut out = Vec::new();
    for name in names {
        repo.store().bytes.store(0, Relaxed);
        let (t, rows) = tensor_rows(&repo, &id, name, lo, Some(hi)).unwrap();
        assert_eq!(rows[..], file[t.start as usize..t.end as usize]);
        out.push(repo.store().bytes.swap(0, Relaxed));
    }
    assert_eq!(read(&repo, &id, 0, None).unwrap(), file);
    (out, repo.store().bytes.load(Relaxed))
}

#[test]
fn rows_of_a_tensor_skip_the_tensors_after_it() {
    let file = safetensors(&[("a", 512, 256), ("b", 2048, 64), ("c", 64, 1024)]);
    let (rows, whole) = fetches(&file, &["a", "b", "c"], 10, 60);
    // E411 cuts are per tensor, and a range read learns a piece's length
    // by rebuilding it: rows of tensor k fetch tensors 0..=k (E467).
    assert!(
        rows[0] * 2 < whole,
        "rows of a fetched {}, whole {whole}",
        rows[0]
    );
    assert!(
        rows[0] < rows[1] && rows[1] < rows[2] && rows[2] <= whole + 4096,
        "{rows:?} {whole}"
    );
    let repo = Repo::new(MemStore::default());
    assert!(matches!(
        tensor_info(&repo, &Id::of_content(b""), "z"),
        Err(Fail::NotFound(_))
    ));
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

#[test]
fn the_abi_writes_reads_and_hands_out_tensors() {
    let dir = tempfile::tempdir().unwrap();
    let r = unsafe {
        ikam_open(
            c(dir.path().to_str().unwrap()).as_ptr(),
            IKAM_OPEN_TENSOR_CUTS,
        )
    };
    assert!(!r.is_null());
    let file = safetensors(&[("emb", 300, 128), ("bias", 128, 1)]);
    let (mut content, mut commit) = (IkamId { bytes: [0; 32] }, IkamId { bytes: [0; 32] });
    let tx = unsafe { ikam_tx_begin(r, c("main").as_ptr()) };
    let other = unsafe { ikam_tx_begin(r, c("main").as_ptr()) };
    let code = unsafe {
        ikam_tx_put(
            tx,
            c("m/w.safetensors").as_ptr(),
            file.as_ptr(),
            file.len(),
            &mut content,
        )
    };
    assert_eq!(code, IKAM_OK);
    assert_eq!(
        unsafe { ikam_tx_commit(tx, c("weights").as_ptr(), &mut commit) },
        IKAM_OK
    );
    let code = unsafe {
        ikam_tx_put(
            other,
            c("x").as_ptr(),
            b"x".as_ptr(),
            1,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(code, IKAM_OK);
    let mut lost = IkamId { bytes: [0; 32] };
    assert_eq!(
        unsafe { ikam_tx_commit(other, c("late").as_ptr(), &mut lost) },
        IKAM_CONFLICT
    );
    let msg = unsafe { CStr::from_ptr(ikam_last_error()) }
        .to_str()
        .unwrap();
    assert!(msg.contains("moved"), "{msg}");

    let (mut head, mut found, mut kind) =
        (IkamId { bytes: [0; 32] }, IkamId { bytes: [0; 32] }, 0u8);
    assert_eq!(
        unsafe { ikam_resolve(r, c("main").as_ptr(), &mut head) },
        IKAM_OK
    );
    assert_eq!(head.bytes, commit.bytes);
    let code = unsafe {
        ikam_lookup(
            r,
            &head,
            c("m/w.safetensors").as_ptr(),
            &mut found,
            &mut kind,
        )
    };
    assert_eq!((code, kind, found.bytes), (IKAM_OK, b'F', content.bytes));
    let mut buf = IkamBuf {
        ptr: std::ptr::null_mut(),
        len: 0,
        cap: 0,
    };
    assert_eq!(unsafe { ikam_read(r, &found, 0, 8, &mut buf) }, IKAM_OK);
    assert_eq!(
        unsafe { std::slice::from_raw_parts(buf.ptr, buf.len) },
        &file[..8]
    );
    unsafe { ikam_buf_free(&mut buf) };
    assert_eq!(
        unsafe { ikam_list(r, &head, c("m").as_ptr(), &mut buf) },
        IKAM_OK
    );
    let listing = unsafe { std::slice::from_raw_parts(buf.ptr, buf.len) };
    assert!(listing.starts_with(b"w.safetensors\tF\t"));
    unsafe { ikam_buf_free(&mut buf) };

    let before = ikam_live_tensors();
    let mut t: *mut DLManagedTensor = std::ptr::null_mut();
    assert_eq!(
        unsafe { ikam_tensor(r, &found, c("emb").as_ptr(), 10, 20, &mut t) },
        IKAM_OK
    );
    let dl = unsafe { &(*t).dl_tensor };
    let shape = unsafe { std::slice::from_raw_parts(dl.shape, dl.ndim as usize) };
    assert_eq!(
        (shape, dl.dtype.code, dl.dtype.bits),
        (&[10i64, 128][..], 2, 32)
    );
    let info = tensor_info(&Repo::new(MemStore::default()), &Id::of_content(b""), "x");
    assert!(info.is_err());
    let got = unsafe { std::slice::from_raw_parts(dl.data as *const u8, 10 * 128 * 4) };
    let start = 8 + u64::from_le_bytes(file[..8].try_into().unwrap()) as usize + 10 * 128 * 4;
    assert_eq!(got, &file[start..start + 10 * 128 * 4]);
    assert_eq!(ikam_live_tensors(), before + 1);
    unsafe { ((*t).deleter.unwrap())(t) };
    assert_eq!(ikam_live_tensors(), before);
    unsafe { ikam_close(r) };
}

#[test]
fn errors_come_back_as_codes_not_panics() {
    let r = unsafe { ikam_open(std::ptr::null(), 0) };
    assert!(r.is_null());
    let mut id = IkamId { bytes: [0; 32] };
    assert_eq!(
        unsafe { ikam_resolve(std::ptr::null(), c("main").as_ptr(), &mut id) },
        IKAM_BAD_ARG
    );
}

#[test]
fn the_header_declares_every_export() {
    let src = include_str!("lib.rs");
    let header = include_str!("../include/ikam.h");
    let mut n = 0;
    for line in src.lines().filter(|l| l.contains("extern \"C\" fn ikam_")) {
        let name = line.split("fn ").nth(1).unwrap().split('(').next().unwrap();
        assert!(
            header.contains(&format!("{name}(")),
            "{name} is not in ikam.h"
        );
        n += 1;
    }
    assert!(n >= 15, "found {n} exports");
}

fn per_call(n: u32, mut f: impl FnMut()) -> f64 {
    let t = std::time::Instant::now();
    for _ in 0..n {
        f();
    }
    t.elapsed().as_secs_f64() * 1e6 / n as f64
}

/// E467's measurements; prints them. Run:
/// `cargo test --release measure_e467 -- --ignored --nocapture`
#[test]
#[ignore]
fn measure_e467() {
    let dir = tempfile::tempdir().unwrap();
    let r = unsafe {
        ikam_open(
            c(dir.path().to_str().unwrap()).as_ptr(),
            IKAM_OPEN_TENSOR_CUTS,
        )
    };
    let small = [7u8; 64];
    let mut content = IkamId { bytes: [0; 32] };
    let tx = unsafe { ikam_tx_begin(r, c("main").as_ptr()) };
    unsafe { ikam_tx_put(tx, c("small").as_ptr(), small.as_ptr(), 64, &mut content) };
    unsafe { ikam_tx_commit(tx, c("m").as_ptr(), std::ptr::null_mut()) };
    let id = Id::from_bytes(content.bytes);
    let direct = per_call(20_000, || {
        unsafe { with_repo(r, |repo| read(repo, &id, 0, Some(64))) }.unwrap();
    });
    let abi = per_call(20_000, || {
        let mut b = IkamBuf {
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        };
        assert_eq!(unsafe { ikam_read(r, &content, 0, 64, &mut b) }, IKAM_OK);
        unsafe { ikam_buf_free(&mut b) };
    });
    println!("read 64 B on disk: kernel {direct:.2} us/call, C ABI {abi:.2} us/call");
    unsafe { ikam_close(r) };

    let shapes = [
        ("head", 4096, 256),
        ("emb", 32_000, 256),
        ("tail", 1024, 256),
    ];
    let file = safetensors(&shapes);
    let (rows, whole) = fetches(&file, &["head", "emb", "tail"], 0, 64);
    println!("file {} B; whole read fetches {whole} stored B", file.len());
    for ((name, n, w), got) in shapes.iter().zip(&rows) {
        println!(
            "rows 0..64 of {name} ({n}x{w}): {} B of data, {got} stored B fetched",
            64 * w * 4
        );
    }
}
