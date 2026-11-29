//! Search build specs for `db serve` (E501): how a BM25 view is built and
//! searched, given at run time as data instead of compiled in. A spec is a
//! JSON file named on the command line (`--search-spec NAME=FILE`), and a
//! query picks one with `spec=NAME`; without `spec=` a query is served as
//! before (the kernel's `Bm25Spec::default()`).
//!
//! ```json
//! {
//!   "about": "free text, kept with the spec",
//!   "bm25": {"k1": 1.2, "b": 0.75},
//!   "terms": {"split": ["letter-digit"], "keep_whole": false, "stem": "plain"},
//!   "query": {"drop": {"file": "words.txt"}, "max_df": 0.5},
//!   "rows": {"context": {"file": "context.tsv"}}
//! }
//! ```
//!
//! Every field is optional, and one left out keeps today's behaviour; an
//! unknown field is refused, so a misspelt one cannot be silently ignored.
//! `stem` is `plain`, `plural` or `porter`; `split` names rules the kernel
//! knows (`letter-digit`). `drop` is a word list (whitespace separated, `#`
//! to the end of a line a comment), analyzed as the spec analyzes queries;
//! `max_df` leaves out query terms more than that fraction of rows hold.
//! `context` is a table, one `KEY_PREFIX<TAB>TEXT` a line: a row indexes
//! the text of the entry with the longest prefix of its key with its own.
//!
//! Data (`drop`, `context`) is `{"file": PATH}` (relative to the spec's
//! folder), `{"content": ID}` (a content already in the store) or the text
//! itself as a string. On start the server stores each file's bytes as an
//! ikam content and the spec with `{"content": ID}` in place of each file,
//! keys in a fixed order, on the ref `specs/search/NAME`
//! (`Repo::bm25_spec_save`, which keeps the data through `gc`). The
//! spec's id is that text's content id. A view is built and kept per
//! *index* a spec gives: the fields that change how rows become terms
//! (`terms`, `rows.context` by its content id), hashed (`Loaded::view`,
//! `dbsearch::bm25_spec_ref`). A spec that only scores or cuts queries
//! (`bm25`, `query`) searches the plain view; changed terms or context data
//! give a new view, never a mix. A spec kept by an earlier run is served by
//! name without its file.

use std::path::Path;

use ikam_kernel::bm25::{Analyzer, Bm25Spec, Split};
use ikam_kernel::{Id, Repo, Store};

use crate::json::{self, Json};

/// Data a spec names: bytes read from a file or given inline, not yet
/// stored, or a content already in the store.
#[derive(Clone, Debug)]
enum Data {
    Bytes(Vec<u8>),
    Stored(Id),
}

/// A spec's fields as written.
#[derive(Clone, Debug, Default)]
pub struct Fields {
    about: Option<String>,
    k1: Option<f64>,
    b: Option<f64>,
    stem: Option<String>,
    split: Option<Vec<String>>,
    keep_whole: Option<bool>,
    drop: Option<Data>,
    max_df: Option<f64>,
    context: Option<Data>,
}

/// A spec ready to serve: its name, id and what it says.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub name: String,
    pub id: Id,
    pub spec: Bm25Spec,
    /// The index the spec's terms and context give, in hex; none when they
    /// are the plain view's.
    pub view: Option<String>,
}

/// The index `f` gives (its stored context `context`): none when rows
/// become terms as in the plain view.
fn view_of(f: &Fields, context: Option<Id>) -> Option<String> {
    let stem = f.stem.as_deref().filter(|s| *s != "plain");
    let split = f.split.as_ref().filter(|s| !s.is_empty());
    let whole = f.keep_whole == Some(true) && split.is_some();
    if stem.is_none() && split.is_none() && context.is_none() {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(b"ikam-bm25-index/1\0");
    h.update(stem.unwrap_or("plain").as_bytes());
    h.update(b"\0");
    for r in split.into_iter().flatten() {
        h.update(r.as_bytes());
        h.update(b"\0");
    }
    h.update(if whole { b"w\0" } else { b"-\0" });
    if let Some(c) = context {
        h.update(c.to_hex().as_bytes());
    }
    Some(h.finalize().to_hex().to_string())
}

/// A spec read from a file, its files read too, waiting to be stored.
pub struct Source {
    pub name: String,
    fields: Fields,
}

/// The ref a spec named `name` is kept on.
pub fn spec_ref(name: &str) -> String {
    format!("specs/search/{name}")
}

/// A spec's name is one ref segment: `[A-Za-z0-9._-]`, not starting `.`.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with(".lock")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "search spec name {name:?}: letters, digits, '.', '_' and '-' only"
        ))
    }
}

/// `--search-spec NAME=FILE`: the file read and checked, and every file it
/// names read (relative to its folder).
pub fn read(arg: &str) -> Result<Source, String> {
    let (name, path) = arg
        .split_once('=')
        .ok_or("--search-spec NAME=FILE (a JSON search spec)")?;
    check_name(name)?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let j = json::parse(&text).map_err(|e| format!("{path}: {e}"))?;
    let dir = Path::new(path).parent().unwrap_or(Path::new("."));
    let fields = fields(&j, Some(dir)).map_err(|e| format!("{path}: {e}"))?;
    // Checked now, so a bad spec stops the server before it serves.
    build(&fields, |_| Ok(Vec::new()), true).map_err(|e| format!("{path}: {e}"))?;
    Ok(Source {
        name: name.to_string(),
        fields,
    })
}

fn keys(j: &Json, allowed: &[&str], at: &str) -> Result<(), String> {
    let Json::Obj(f) = j else {
        return Err(format!("{at} is an object"));
    };
    for (k, _) in f {
        if !allowed.contains(&k.as_str()) {
            return Err(format!(
                "unknown field {at}.{k} (known: {})",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

fn num(j: Option<&Json>, at: &str) -> Result<Option<f64>, String> {
    match j {
        None => Ok(None),
        Some(Json::Num(n)) if n.is_finite() => Ok(Some(*n)),
        Some(_) => Err(format!("{at} is a number")),
    }
}

fn data(j: Option<&Json>, dir: Option<&Path>, at: &str) -> Result<Option<Data>, String> {
    match j {
        None => Ok(None),
        Some(Json::Str(s)) => Ok(Some(Data::Bytes(s.as_bytes().to_vec()))),
        Some(o @ Json::Obj(_)) => {
            if let Some(hex) = o.get("content") {
                keys(o, &["content"], at)?;
                let id: Id = hex
                    .as_str()
                    .and_then(|h| h.parse().ok())
                    .ok_or(format!("{at}.content is a content id in hex"))?;
                return Ok(Some(Data::Stored(id)));
            }
            keys(o, &["file"], at)?;
            let file = o.get("file").and_then(Json::as_str).ok_or(format!(
                "{at} is {{\"file\": PATH}}, {{\"content\": ID}} or text"
            ))?;
            let Some(dir) = dir else {
                return Err(format!("{at}: a kept spec names contents, not files"));
            };
            let path = dir.join(file);
            let bytes =
                std::fs::read(&path).map_err(|e| format!("{at}: {}: {e}", path.display()))?;
            Ok(Some(Data::Bytes(bytes)))
        }
        Some(_) => Err(format!(
            "{at} is {{\"file\": PATH}}, {{\"content\": ID}} or text"
        )),
    }
}

/// The fields of a spec's JSON; files are read from `dir`, and refused
/// without one (a kept spec names contents only).
fn fields(j: &Json, dir: Option<&Path>) -> Result<Fields, String> {
    keys(j, &["about", "bm25", "terms", "query", "rows"], "spec")?;
    let mut f = Fields {
        about: match j.get("about") {
            None => None,
            Some(Json::Str(s)) => Some(s.clone()),
            Some(_) => return Err("about is text".into()),
        },
        ..Fields::default()
    };
    if let Some(b) = j.get("bm25") {
        keys(b, &["k1", "b"], "bm25")?;
        f.k1 = num(b.get("k1"), "bm25.k1")?;
        f.b = num(b.get("b"), "bm25.b")?;
    }
    if let Some(t) = j.get("terms") {
        keys(t, &["stem", "split", "keep_whole"], "terms")?;
        f.stem = match t.get("stem") {
            None => None,
            Some(Json::Str(s)) => Some(s.clone()),
            Some(_) => return Err("terms.stem is plain, plural or porter".into()),
        };
        f.split = match t.get("split") {
            None => None,
            Some(Json::Arr(a)) => Some(
                a.iter()
                    .map(|x| x.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("terms.split is a list of rule names")?,
            ),
            Some(_) => return Err("terms.split is a list of rule names".into()),
        };
        f.keep_whole = match t.get("keep_whole") {
            None => None,
            Some(Json::Bool(b)) => Some(*b),
            Some(_) => return Err("terms.keep_whole is true or false".into()),
        };
    }
    if let Some(q) = j.get("query") {
        keys(q, &["drop", "max_df"], "query")?;
        f.drop = data(q.get("drop"), dir, "query.drop")?;
        f.max_df = num(q.get("max_df"), "query.max_df")?;
    }
    if let Some(r) = j.get("rows") {
        keys(r, &["context"], "rows")?;
        f.context = data(r.get("context"), dir, "rows.context")?;
    }
    Ok(f)
}

/// The spec `f` describes, its data read by `read`; with `check_only`,
/// data is not read (only the fields are checked).
fn build(
    f: &Fields,
    read: impl Fn(&Data) -> Result<Vec<u8>, String>,
    check_only: bool,
) -> Result<Bm25Spec, String> {
    let mut s = Bm25Spec::default();
    if let Some(k1) = f.k1 {
        if k1 < 0.0 {
            return Err("bm25.k1 is 0 or more".into());
        }
        s.k1 = k1 as f32;
    }
    if let Some(b) = f.b {
        if !(0.0..=1.0).contains(&b) {
            return Err("bm25.b is 0 to 1".into());
        }
        s.b = b as f32;
    }
    if let Some(stem) = &f.stem {
        s.stem = Analyzer::named(stem).ok_or("terms.stem is plain, plural or porter")?;
    }
    for rule in f.split.iter().flatten() {
        s.split.push(Split::named(rule).ok_or(format!(
            "terms.split: no rule {rule:?} (known: letter-digit)"
        ))?);
    }
    s.keep_whole = f.keep_whole.unwrap_or(false);
    if let Some(m) = f.max_df {
        if !(m > 0.0 && m <= 1.0) {
            return Err("query.max_df is more than 0, at most 1".into());
        }
        s.max_df = Some(m as f32);
    }
    if check_only {
        return Ok(s);
    }
    if let Some(d) = &f.drop {
        let text = String::from_utf8(read(d)?).map_err(|_| "query.drop is UTF-8 text")?;
        s.drop_words(&text);
    }
    if let Some(d) = &f.context {
        let text = String::from_utf8(read(d)?).map_err(|_| "rows.context is UTF-8 text")?;
        for (i, line) in text.lines().enumerate() {
            if line.is_empty() {
                continue;
            }
            let (prefix, t) = line
                .split_once('\t')
                .ok_or(format!("rows.context line {}: KEY_PREFIX<TAB>TEXT", i + 1))?;
            let e = s.context.entry(prefix.to_string()).or_default();
            if !e.is_empty() {
                e.push(' ');
            }
            e.push_str(t);
        }
    }
    Ok(s)
}

/// The kept text of `f` with its data stored as `ids`: keys in a fixed
/// order, numbers as JSON writes them.
fn kept_text(f: &Fields, drop: Option<Id>, context: Option<Id>) -> String {
    let content = |id: Id| Json::Obj(vec![("content".into(), Json::Str(id.to_hex()))]);
    let mut top = Vec::new();
    if let Some(a) = &f.about {
        top.push(("about".into(), Json::Str(a.clone())));
    }
    let mut bm25 = Vec::new();
    if let Some(k1) = f.k1 {
        bm25.push(("k1".into(), Json::Num(k1)));
    }
    if let Some(b) = f.b {
        bm25.push(("b".into(), Json::Num(b)));
    }
    if !bm25.is_empty() {
        top.push(("bm25".into(), Json::Obj(bm25)));
    }
    let mut terms = Vec::new();
    if let Some(s) = &f.stem {
        terms.push(("stem".into(), Json::Str(s.clone())));
    }
    if let Some(s) = &f.split {
        terms.push((
            "split".into(),
            Json::Arr(s.iter().map(|x| Json::Str(x.clone())).collect()),
        ));
    }
    if let Some(k) = f.keep_whole {
        terms.push(("keep_whole".into(), Json::Bool(k)));
    }
    if !terms.is_empty() {
        top.push(("terms".into(), Json::Obj(terms)));
    }
    let mut query = Vec::new();
    if let Some(id) = drop {
        query.push(("drop".into(), content(id)));
    }
    if let Some(m) = f.max_df {
        query.push(("max_df".into(), Json::Num(m)));
    }
    if !query.is_empty() {
        top.push(("query".into(), Json::Obj(query)));
    }
    if let Some(id) = context {
        top.push((
            "rows".into(),
            Json::Obj(vec![("context".into(), content(id))]),
        ));
    }
    Json::Obj(top).encode()
}

fn stored<S: Store>(r: &Repo<S>, d: &Data) -> Result<Vec<u8>, String> {
    match d {
        Data::Bytes(b) => Ok(b.clone()),
        Data::Stored(id) => r
            .read_content(id)
            .map_err(|e| format!("spec data {}: {e}", id.to_hex())),
    }
}

/// Store `src`: each file's bytes as a content, then the spec naming them,
/// on its ref. The spec as it will be served.
pub fn put<S: Store>(w: &mut Repo<S>, src: &Source) -> Result<Loaded, String> {
    let mut put_data = |d: &Option<Data>| -> Result<Option<Id>, String> {
        match d {
            None => Ok(None),
            Some(Data::Stored(id)) => {
                w.read_content(id)
                    .map_err(|e| format!("spec data {}: {e}", id.to_hex()))?;
                Ok(Some(*id))
            }
            Some(Data::Bytes(b)) => Ok(Some(w.put_content(b).map_err(|e| e.to_string())?.id)),
        }
    };
    let drop = put_data(&src.fields.drop)?;
    let context = put_data(&src.fields.context)?;
    let spec = build(&src.fields, |d| stored(w, d), false)?;
    let text = kept_text(&src.fields, drop, context);
    let data: Vec<Id> = drop.into_iter().chain(context).collect();
    let id = w
        .bm25_spec_save(&spec_ref(&src.name), text.as_bytes(), &data)
        .map_err(|e| e.to_string())?;
    Ok(Loaded {
        name: src.name.clone(),
        id,
        spec,
        view: view_of(&src.fields, context),
    })
}

/// The spec kept on `name`'s ref; none without it.
pub fn load<S: Store>(r: &Repo<S>, name: &str) -> Result<Option<Loaded>, String> {
    check_name(name)?;
    let Some((id, bytes)) = r
        .bm25_spec_load(&spec_ref(name))
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).map_err(|_| "kept spec is not UTF-8")?;
    let j = json::parse(&text)?;
    let f = fields(&j, None)?;
    let spec = build(&f, |d| stored(r, d), false)?;
    let context = match &f.context {
        Some(Data::Stored(id)) => Some(*id),
        _ => None,
    };
    Ok(Some(Loaded {
        name: name.to_string(),
        id,
        spec,
        view: view_of(&f, context),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ikam_kernel::MemStore;

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ikam-searchspec-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_spec_file_and_its_data_are_stored_and_come_back() {
        let d = temp("roundtrip");
        std::fs::write(d.join("words.txt"), "# words\nthe What\n").unwrap();
        std::fs::write(d.join("ctx.tsv"), "p/a/\tbulletin 1941\n\np/b/\tFY1950\n").unwrap();
        let spec = r#"{"about":"test","bm25":{"k1":1.2,"b":0.75},
            "terms":{"split":["letter-digit"]},
            "query":{"drop":{"file":"words.txt"},"max_df":0.5},
            "rows":{"context":{"file":"ctx.tsv"}}}"#;
        std::fs::write(d.join("s.json"), spec).unwrap();
        let src = read(&format!("lucene={}", d.join("s.json").display())).unwrap();
        let mut repo = Repo::new(MemStore::default());
        let put = put(&mut repo, &src).unwrap();
        assert_eq!((put.spec.k1, put.spec.b), (1.2, 0.75));
        assert_eq!(put.spec.split, vec![Split::LetterDigit]);
        assert_eq!(put.spec.max_df, Some(0.5));
        assert!(put.spec.drop.contains("what") && put.spec.drop.contains("the"));
        assert_eq!(put.spec.context_of("p/b/3"), Some("FY1950"));
        let back = load(&repo, "lucene").unwrap().unwrap();
        assert_eq!((back.id, &back.spec), (put.id, &put.spec));
        assert!(put.view.is_some());
        assert_eq!(back.view, put.view);
        assert!(load(&repo, "other").unwrap().is_none());
        // The same spec and data give the same id; other data another.
        let again = put_again(&mut repo, &d, spec);
        assert_eq!(again, put.id);
        std::fs::write(d.join("ctx.tsv"), "p/a/\tbulletin 1942\n").unwrap();
        assert_ne!(put_again(&mut repo, &d, spec), put.id);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn put_again(repo: &mut Repo<MemStore>, d: &Path, spec: &str) -> Id {
        std::fs::write(d.join("s.json"), spec).unwrap();
        let src = read(&format!("lucene={}", d.join("s.json").display())).unwrap();
        put(repo, &src).unwrap().id
    }

    #[test]
    fn bad_specs_are_refused_before_serving() {
        let d = temp("bad");
        for (spec, want) in [
            (r#"{"bm25":{"k":1}}"#, "unknown field bm25.k"),
            (r#"{"bm25":{"b":2}}"#, "bm25.b is 0 to 1"),
            (r#"{"terms":{"split":["camel"]}}"#, "no rule"),
            (r#"{"terms":{"stem":"snowball"}}"#, "terms.stem"),
            (r#"{"query":{"max_df":0}}"#, "max_df"),
            (
                r#"{"query":{"drop":{"file":"missing.txt"}}}"#,
                "missing.txt",
            ),
            (r#"{"rows":{}, "extra":1}"#, "unknown field spec.extra"),
        ] {
            std::fs::write(d.join("s.json"), spec).unwrap();
            let e = read(&format!("x={}", d.join("s.json").display()))
                .err()
                .unwrap_or_else(|| panic!("{spec} was taken"));
            assert!(e.contains(want), "{spec}: {e}");
        }
        assert!(read("bad name=x").is_err());
        assert!(read("noequals").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn inline_text_and_a_bad_context_line() {
        let mut repo = Repo::new(MemStore::default());
        let j =
            json::parse(r#"{"query":{"drop":"the a"},"rows":{"context":"no tab here"}}"#).unwrap();
        let f = fields(&j, None).unwrap();
        let src = Source {
            name: "x".into(),
            fields: f,
        };
        let e = put(&mut repo, &src).err().unwrap();
        assert!(e.contains("rows.context line 1"), "{e}");
        let j = json::parse(r#"{"query":{"drop":"the a"}}"#).unwrap();
        let src = Source {
            name: "x".into(),
            fields: fields(&j, None).unwrap(),
        };
        let l = put(&mut repo, &src).unwrap();
        assert_eq!(l.spec.drop.len(), 2);
        // Only query terms change: the plain view serves it.
        assert!(l.view.is_none());
        assert_eq!(load(&repo, "x").unwrap().unwrap().spec, l.spec);
        // A kept spec names contents; a file is refused there.
        let j = json::parse(r#"{"query":{"drop":{"file":"w.txt"}}}"#).unwrap();
        assert!(fields(&j, None).is_err());
    }
}
