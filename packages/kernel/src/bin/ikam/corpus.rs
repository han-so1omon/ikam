//! Corpus-level reads shared by the CLI and the local web view: paths in a
//! revision, search with matching lines, and what the store holds.

use std::collections::{BTreeMap, HashMap, HashSet};

use ikam_kernel::{Arg, Error, Id, Kind, Object, Repo, Store, func};

/// One file of a revision: its path and content id.
pub struct File {
    pub path: String,
    pub id: Id,
}

/// Resolve `REV`, `REV:PATH`, a full hex id or a unique hex prefix of a
/// stored object to an id.
pub fn lookup<S: Store>(repo: &Repo<S>, spec: &str) -> Result<Id, String> {
    if let Some((rev, path)) = spec.split_once(':') {
        let root = tree(repo, &lookup(repo, rev)?)?;
        return at_path(repo, root, path);
    }
    if let Ok(id) = repo.resolve(spec) {
        return Ok(id);
    }
    let hex = spec.to_ascii_lowercase();
    if hex.len() >= 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let ids = repo.store().ids().map_err(err)?;
        let hits: Vec<&Id> = ids
            .iter()
            .filter(|i| i.to_hex().starts_with(&hex))
            .collect();
        if let [one] = hits[..] {
            return Ok(*one);
        }
        if hits.len() > 1 {
            return Err(format!("{spec}: ambiguous ({} objects)", hits.len()));
        }
    }
    Err(format!("{spec}: no such revision, path or object"))
}

/// Tree id of a commit, or the id itself if it names a tree.
pub fn tree<S: Store>(repo: &Repo<S>, id: &Id) -> Result<Id, String> {
    ikam_kernel::snapshot::tree_of(repo, id).map_err(err)
}

fn at_path<S: Store>(repo: &Repo<S>, mut id: Id, path: &str) -> Result<Id, String> {
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let Object::Tree(entries) = repo.get(&id).map_err(err)? else {
            return Err(format!("{path}: {part} is not a directory"));
        };
        id = entries
            .iter()
            .find(|e| e.name == part)
            .map(|e| e.id)
            .ok_or_else(|| format!("{path}: no entry {part}"))?;
    }
    Ok(id)
}

/// Every file under tree `root`, depth first, with its path.
pub fn files<S: Store>(repo: &Repo<S>, root: &Id) -> Result<Vec<File>, Error> {
    let mut out = Vec::new();
    walk(repo, root, "", &mut out)?;
    Ok(out)
}

fn walk<S: Store>(repo: &Repo<S>, id: &Id, prefix: &str, out: &mut Vec<File>) -> Result<(), Error> {
    let Object::Tree(entries) = repo.get(id)? else {
        return Err(Error::WrongKind(*id));
    };
    for e in entries {
        let path = format!("{prefix}{}", e.name);
        match e.kind {
            Kind::Tree => walk(repo, &e.id, &format!("{path}/"), out)?,
            Kind::File => out.push(File { path, id: e.id }),
            Kind::Graph => {}
        }
    }
    Ok(())
}

/// A search hit: a file and up to `MAX_LINES` lines that contain the
/// pattern, from the file itself or from a part of it the kernel stores
/// separately (a zip member such as a docx's XML, a PDF's text layer).
pub struct Hit {
    pub path: String,
    pub id: Id,
    pub lines: Vec<(usize, String)>,
}

const MAX_LINES: usize = 5;

/// Files of `root` whose bytes, or whose stored parts, contain `pattern`,
/// found through the store's search index when it has one.
pub fn grep<S: Store>(repo: &Repo<S>, root: &Id, pattern: &str) -> Result<Vec<Hit>, Error> {
    let all = files(repo, root)?;
    let whole: HashSet<Id> = all.iter().map(|f| f.id).collect();
    // What each file is searched as, in order: itself, then the parts a
    // container's `deflate-pack` derivation stores separately (a docx's
    // XML, a PDF's streams), which its own bytes hold only compressed.
    // Other derivations' inputs are not the file's (E718): a `concat` copies
    // spans of other contents, whose other lines are not the file's, and
    // what it copies is in the file's own bytes.
    let mut searched = Vec::with_capacity(all.len());
    for f in &all {
        let mut ids = vec![f.id];
        let ds = repo.derivations(&f.id)?;
        if let Some(d) = ds.iter().find(|d| d.func == func::deflate_pack()) {
            ids.extend(d.args.iter().map(Arg::id));
        }
        searched.push(ids);
    }
    let ids: Vec<Id> = searched
        .iter()
        .flatten()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let index = repo.search_index()?;
    let (found, _) = repo.search(pattern.as_bytes(), &ids, index.as_ref())?;
    // Each found content's matching lines. A part is searched as the text a
    // reader sees (a docx's XML without its markup); a file as it is.
    let mut text: HashMap<Id, Vec<(usize, String)>> = HashMap::new();
    for id in found {
        let bytes = repo.read_content(&id)?;
        let lines = match whole.contains(&id) {
            false if looks_like_xml(&bytes) => matching_lines(xml_text(&bytes).as_bytes(), pattern),
            false if is_pdf_text(&bytes) => matching_lines(pdf_text(&bytes).as_bytes(), pattern),
            _ => matching_lines(&bytes, pattern),
        };
        text.insert(id, lines);
    }
    // A file's lines in that order, so a search gives the same output on
    // every run (E718: they were gathered in hash order, then cut).
    let mut hits = Vec::new();
    for (f, ids) in all.iter().zip(&searched) {
        let mut lines = Vec::new();
        let mut hit = false;
        for id in ids {
            match text.get(id) {
                Some(t) if !t.is_empty() || whole.contains(id) => {
                    hit = true;
                    lines.extend(t.iter().cloned());
                }
                _ => {}
            }
        }
        if hit {
            lines.truncate(MAX_LINES);
            hits.push(Hit {
                path: f.path.clone(),
                id: f.id,
                lines,
            });
        }
    }
    Ok(hits)
}

/// A part holding XML: a member, or several members the kernel stores as
/// one content (their declarations anywhere in it).
pub fn looks_like_xml(bytes: &[u8]) -> bool {
    memchr::memmem::find(bytes, b"<?xml").is_some()
}

/// The character data of an XML document: tags dropped, a line break after
/// each closed paragraph (`</p>`, `</w:p>`, `</a:p>`), entities decoded.
pub fn xml_text(bytes: &[u8]) -> String {
    let src = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut rest = src.as_ref();
    // A part may begin inside a tag: drop that tag's tail.
    if let Some(gt) = rest.find('>')
        && rest.find('<').is_none_or(|lt| gt < lt)
    {
        rest = &rest[gt + 1..];
    }
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        // Only `<name`, `</`, `<?` and `<!` open a tag; other `<` bytes (in
        // binary around the members) are kept as they are.
        let opens = after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || "/?!_".contains(c));
        if !opens {
            out.push('<');
            rest = after;
            continue;
        }
        // A tag the part ends inside of is dropped with the rest.
        let Some(close) = after.find('>') else {
            return decode_entities(&out);
        };
        let tag = &after[..close];
        if tag == "/p" || tag.starts_with('/') && tag.ends_with(":p") {
            out.push('\n');
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    decode_entities(&out)
}

/// Entities decoded, lines trimmed; blank lines and lines holding binary
/// (bytes around the members, or a tag the part begins inside of after
/// them) dropped.
fn decode_entities(s: &str) -> String {
    let text: String = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains(['\0', '\u{fffd}']))
        .flat_map(|l| [l, "\n"])
        .collect();
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The text a reader sees in a binary file's stored parts (a docx's XML
/// members, a PDF's content streams), for a preview; `None` if it has none.
pub fn readable_text<S: Store>(
    repo: &Repo<S>,
    id: &Id,
    max: usize,
) -> Result<Option<String>, Error> {
    let mut out = String::new();
    let mut seen = std::collections::HashSet::new();
    for d in repo.derivations(id)?.iter().take(1) {
        for a in &d.args {
            if out.len() >= max || !seen.insert(a.id()) {
                continue;
            }
            let bytes = repo.read_content(&a.id())?;
            let text = if looks_like_xml(&bytes) {
                xml_text(&bytes)
            } else if is_pdf_text(&bytes) {
                pdf_text(&bytes)
            } else {
                continue;
            };
            let text = text.trim();
            if !text.is_empty() {
                out.push_str(text);
                out.push_str("\n\n");
            }
        }
    }
    let mut end = out.len().min(max);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    Ok((!out.trim().is_empty()).then_some(out))
}

/// A PDF content stream (a part the kernel stores inflated): text objects
/// with show-text operators.
pub fn is_pdf_text(bytes: &[u8]) -> bool {
    let has = |op: &[u8]| memchr::memmem::find(bytes, op).is_some();
    has(b"BT") && (has(b"Tj") || has(b"TJ"))
}

/// The literal strings a PDF content stream shows, a line per text line
/// (broken at `Td`, `TD`, `T*`, `Tm`, `ET`; a large `TJ` kerning gap reads
/// as a space). Strings in a font's own encoding (hex, CID) are skipped.
pub fn pdf_text(bytes: &[u8]) -> String {
    let (mut out, mut line) = (String::new(), Vec::new());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                let mut depth = 1;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'\\' if i + 1 < bytes.len() => {
                            i += 1;
                            line.push(match bytes[i] {
                                b'n' | b'r' => b' ',
                                b't' => b'\t',
                                c => c,
                            });
                        }
                        b'(' => {
                            depth += 1;
                            line.push(b'(');
                        }
                        b')' => {
                            depth -= 1;
                            if depth > 0 {
                                line.push(b')');
                            }
                        }
                        c => line.push(c),
                    }
                    i += 1;
                }
                continue;
            }
            b'-' | b'0'..=b'9' | b'.' => {
                let start = i;
                while i < bytes.len() && matches!(bytes[i], b'-' | b'0'..=b'9' | b'.') {
                    i += 1;
                }
                let gap = std::str::from_utf8(&bytes[start..i])
                    .ok()
                    .and_then(|n| n.parse::<f32>().ok());
                if gap.is_some_and(|g| g <= -200.0) && !line.is_empty() {
                    line.push(b' ');
                }
                continue;
            }
            b'T' | b'E' if i + 1 < bytes.len() => {
                let op = &bytes[i..i + 2];
                if [&b"Td"[..], b"TD", b"T*", b"Tm", b"ET"].contains(&op) && !line.is_empty() {
                    out.push_str(&String::from_utf8_lossy(&line));
                    out.push('\n');
                    line.clear();
                }
            }
            _ => {}
        }
        i += 1;
    }
    if !line.is_empty() {
        out.push_str(&String::from_utf8_lossy(&line));
        out.push('\n');
    }
    out
}

fn matching_lines(bytes: &[u8], pattern: &str) -> Vec<(usize, String)> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .enumerate()
        .filter(|(_, l)| l.contains(pattern))
        .take(MAX_LINES)
        .map(|(n, l)| (n + 1, snippet(l, pattern)))
        .collect()
}

/// About 160 characters of `line` around the first `pattern`.
fn snippet(line: &str, pattern: &str) -> String {
    let at = line.find(pattern).unwrap_or(0);
    let start = line[..at]
        .char_indices()
        .rev()
        .nth(70)
        .map_or(0, |(i, _)| i);
    line[start..].chars().take(160).collect()
}

/// What the store holds: objects and stored bytes by kind, and the input
/// bytes of the files `rev` names.
pub struct Stats {
    pub kinds: BTreeMap<String, (usize, usize)>,
    pub stored: usize,
    pub files: usize,
    pub input: usize,
}

pub fn stats<S: Store>(
    repo: &Repo<S>,
    rev: Option<&Id>,
    sizes: &mut Sizes,
) -> Result<Stats, Error> {
    let mut kinds: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut stored = 0;
    for id in repo.store().ids()? {
        let encoded = repo.store().read(&id)?;
        let k = kinds.entry(kind_name(encoded.first())).or_default();
        (k.0, k.1) = (k.0 + 1, k.1 + encoded.len());
        stored += encoded.len();
    }
    let (mut files_n, mut input) = (0, 0);
    if let Some(rev) = rev {
        let root = ikam_kernel::snapshot::tree_of(repo, rev)?;
        let mut seen = std::collections::HashSet::new();
        for f in files(repo, &root)? {
            files_n += 1;
            if seen.insert(f.id) {
                input += sizes.len(repo, &f.id)? as usize;
            }
        }
    }
    Ok(Stats {
        kinds,
        stored,
        files: files_n,
        input,
    })
}

/// Contents' lengths for ls and stats (E719): `Repo::content_size`, and
/// with `read.sizes: kept` the lengths kept in `<store>/cache/sizes`, the
/// file `ikam live` keeps (an `ID LENGTH` line each). Every length worked
/// out, and each file's as `ingest` or `commit` stores it (E720), is added
/// to it when this is dropped. A content's length never
/// changes, so a line cannot go stale; like a recorded length, it is not
/// checked against the bytes (fsck checks those).
#[derive(Default)]
pub struct Sizes {
    kept: HashMap<Id, u64>,
    file: Option<std::path::PathBuf>,
    new: String,
}

impl Sizes {
    pub fn kept(store_dir: &str) -> Sizes {
        let file = std::path::Path::new(store_dir).join("cache/sizes");
        let kept = std::fs::read_to_string(&file)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (id, n) = l.split_once(' ')?;
                Some((id.parse().ok()?, n.parse().ok()?))
            })
            .collect();
        Sizes {
            kept,
            file: Some(file),
            new: String::new(),
        }
    }

    pub fn len<S: Store>(&mut self, repo: &Repo<S>, id: &Id) -> Result<u64, Error> {
        if let Some(&n) = self.kept.get(id) {
            return Ok(n);
        }
        let n = repo.content_size(id)?;
        self.note(*id, n);
        Ok(n)
    }

    /// Keep `n` as the length of content `id`, learned from its bytes: by
    /// `ingest` and `commit` as they store each file (E720), so the first
    /// `ls` after them reads no file. Nothing with `read.sizes` other than
    /// `kept`.
    pub fn note(&mut self, id: Id, n: u64) {
        if self.file.is_some() && self.kept.insert(id, n).is_none() {
            self.new += &format!("{id} {n}\n");
        }
    }
}

impl Drop for Sizes {
    /// Keep the new lengths; a store that cannot take them (read-only) is
    /// read the same way next time.
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(file) = &self.file
            && !self.new.is_empty()
            && let Some(dir) = file.parent()
            && std::fs::create_dir_all(dir).is_ok()
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)
        {
            let _ = f.write_all(self.new.as_bytes());
        }
    }
}

/// Objects by kind, contents by how they are encoded (see `dict.rs`).
fn kind_name(tag: Option<&u8>) -> String {
    let name = match tag.map(u8::to_ascii_uppercase) {
        Some(b'T') => "tree",
        Some(b'C') => "commit",
        Some(b'D') => "derivation",
        Some(b'L') => "claim",
        Some(b'G') => "graph",
        Some(b'B' | b'W') => "content: raw",
        Some(b'Z') => "content: zstd",
        Some(b'V') => "content: zstd, byte planes",
        Some(b'Y') => "content: zstd+dict",
        Some(b'Q' | b'M') => "content: zstd+related",
        Some(b'F') => "content: float delta, byte planes",
        Some(b'X') => "content: xz",
        Some(b'R') => "content: brotli",
        Some(b'P') => "content: ppmd",
        Some(b'S') => "content: in a group",
        Some(b'K') => "group (blocks)",
        Some(t) => return format!("other ({})", t as char),
        None => "empty",
    };
    name.into()
}

pub fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_parts_search_as_text() {
        let doc = br#"<?xml version="1.0"?><w:document><w:body><w:p><w:r><w:t>Q3 rev</w:t></w:r><w:r><w:t>enue &amp; costs</w:t></w:r></w:p><w:p><w:t>next</w:t></w:p></w:body></w:document>"#;
        assert!(looks_like_xml(doc));
        assert_eq!(xml_text(doc), "Q3 revenue & costs\nnext\n");
        assert!(matching_lines(xml_text(doc).as_bytes(), "document").is_empty());
        assert_eq!(xml_text(b"ttr=\"x\">Hi<b>there</b>"), "Hithere\n");
        assert_eq!(
            xml_text(b"<?xml?><p>a < b</p><w:settings xmlns:r=\"x"),
            "a < b\n"
        );
        assert_eq!(matching_lines(xml_text(doc).as_bytes(), "revenue")[0].0, 1);
        assert_eq!(xml_text(b"<p>a</p>\0\0xmlns:r=\"x\""), "a\n");
    }

    /// E718: a file stored as spans copied from another content lists only
    /// its own lines, at its own line numbers, the same on every search.
    #[test]
    fn grep_lists_a_files_own_lines() {
        use ikam_kernel::{MemStore, TreeEntry};
        let mut repo = Repo::new(MemStore::default());
        let other = b"alpha\nPetri one\nbeta\nPetri two\n";
        let other = repo.put_content(other).unwrap().id;
        let own = repo.put_content(b"Petri here\n").unwrap().id;
        let file = b"Petri here\nalpha\n";
        let args = vec![
            Arg::Whole(own),
            Arg::Range {
                id: other,
                start: 0,
                len: 6,
            },
        ];
        let id = repo
            .put_derivation(file, func::concat(), args)
            .unwrap()
            .unwrap()
            .id;
        let entry = TreeEntry {
            name: "f.md".into(),
            kind: Kind::File,
            id,
        };
        let root = repo.put(&Object::tree(vec![entry]).unwrap()).unwrap();
        let lines = |repo: &Repo<MemStore>| {
            let hits = grep(repo, &root, "Petri").unwrap();
            hits.into_iter()
                .map(|h| (h.path, h.lines))
                .collect::<Vec<_>>()
        };
        let first = lines(&repo);
        assert_eq!(
            first,
            vec![("f.md".to_string(), vec![(1, "Petri here".to_string())])]
        );
        assert!((0..20).all(|_| lines(&repo) == first));
    }

    #[test]
    fn pdf_streams_search_as_text() {
        let s = b"BT\n/F1 12 Tf\n(1.\\ Strip\\ the\\ cable) Tj\n0 -14 Td\n[(Hel) -20 (lo \\(world\\))] TJ\n0 -14 Td\nET\n";
        assert!(is_pdf_text(s));
        assert_eq!(pdf_text(s), "1. Strip the cable\nHello (world)\n");
        let one = b"BT /F32 20.6 Tf 89.2 690.6 Td [(1)-550(Y)92(our)-367(Chapter)]TJ 0 -36.9 Td [(Lorem)-331(ipsum)]TJ ET";
        assert_eq!(pdf_text(one), "1 Your Chapter\nLorem ipsum\n");
    }

    /// E719: a length worked out with `read.sizes: kept` is added to the
    /// store's `cache/sizes` and taken from there next time, without the
    /// content; without kept sizes nothing is written.
    #[test]
    fn kept_sizes_are_taken_from_the_store_file() {
        use ikam_kernel::MemStore;
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        let mut repo = Repo::new(MemStore::default());
        let id = repo.put_content(b"twelve bytes").unwrap().id;
        assert_eq!(Sizes::default().len(&repo, &id).unwrap(), 12);
        assert!(!dir.path().join("cache").exists());
        assert_eq!(Sizes::kept(d).len(&repo, &id).unwrap(), 12);
        let file = std::fs::read_to_string(dir.path().join("cache/sizes")).unwrap();
        assert_eq!(file, format!("{id} 12\n"));
        let empty = Repo::new(MemStore::default());
        assert!(Sizes::default().len(&empty, &id).is_err());
        assert_eq!(Sizes::kept(d).len(&empty, &id).unwrap(), 12);
    }
}
