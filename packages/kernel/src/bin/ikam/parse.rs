//! `ikam parse` (E971): a pure parse step that turns the bytes a fetch kept
//! into rows, as a parse spec says, so a collector's reading of a source is
//! data in a spec rather than code in a program. The same bytes and the
//! same spec always give the same rows, and each row names the content id
//! of the bytes it came from, so a row's source is on record and any parse
//! can be replayed.
//!
//! ```text
//! ikam parse --spec FILE RAW_FILE
//! ```
//!
//! The spec sets `parse.format` (`csv`, `json` or `rss`), `parse.table`,
//! `parse.columns` (`NAME=FIELD` each: a CSV header, a dotted path inside a
//! JSON row, or an RSS/Atom child element, with `ELEMENT@ATTR` for an
//! attribute), `parse.key` (the columns that name a row; empty for its
//! place), `parse.rows` (for JSON, the dotted path to the list of rows; for
//! RSS, the element of each item, `item` by default and `entry` for Atom)
//! and `parse.delimiter` (for CSV); `FIELD|rfc2822` and `FIELD|number`
//! read a date or a figure, and `--set NAME=VALUE` adds a value that is the
//! same in every row (a feed's name, the time it was fetched). It writes one
//! JSON line per row:
//! `{"table":..,"key":..,"source":..,"row":{..}}`. Nothing is fetched and
//! nothing is written to a store: fetching stays with the program that
//! keeps the bytes (ikam reads plain `http` only), and the rows go to a
//! database through `ikam db serve` like any other writer's.

use std::collections::BTreeMap;

use ikam_kernel::Id;
use ikam_kernel::spec::{self, Key, Spec, Ty, Value};

use crate::json::{Json, quote};
use crate::take_flag;

/// The keys a parse spec may set.
pub const PARSE_KEYS: &[Key] = &[
    Key {
        name: "parse.format",
        ty: Ty::Str,
        default: "\"\"",
        doc: "how the bytes are read: csv, json or rss (RSS 2.0 items or Atom entries)",
        since: "E971",
    },
    Key {
        name: "parse.table",
        ty: Ty::Str,
        default: "\"\"",
        doc: "the table the rows are for",
        since: "E971",
    },
    Key {
        name: "parse.columns",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "NAME=FIELD per column: a CSV header, a dotted path inside a JSON row, or an RSS child element (ELEMENT@ATTR for an attribute); FIELD|rfc2822 turns an e-mail style date into UTC ISO 8601, FIELD|number a figure (commas dropped) into a number, either null when it does not read",
        since: "E971",
    },
    Key {
        name: "parse.key",
        ty: Ty::List(&Ty::Str),
        default: "[]",
        doc: "the columns whose values, joined with /, name a row; empty for the row's place",
        since: "E971",
    },
    Key {
        name: "parse.rows",
        ty: Ty::Str,
        default: "\"\"",
        doc: "for json, the dotted path to the list of rows (empty: the top is the list); for rss, the element of each item (empty: item, or entry when there is no item)",
        since: "E971",
    },
    Key {
        name: "parse.delimiter",
        ty: Ty::Str,
        default: "\",\"",
        doc: "for csv, the one character between fields",
        since: "E971",
    },
];

/// A parse spec, read.
#[derive(Clone, Debug, PartialEq)]
pub struct ParseSpec {
    pub format: Format,
    pub table: String,
    pub columns: Vec<(String, String)>,
    /// What a column's value goes through (`FIELD|rfc2822`, `FIELD|number`).
    pub transforms: BTreeMap<String, Transform>,
    /// Values given at run time (`--set NAME=VALUE`), the same in every row.
    pub sets: Vec<(String, String)>,
    pub key: Vec<String>,
    pub rows: String,
    pub delimiter: u8,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Transform {
    Rfc2822,
    Number,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Csv,
    Json,
    Rss,
}

/// One parsed row: its key and its values in column order.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: String,
    pub values: Vec<(String, Json)>,
}

fn word(e: &BTreeMap<String, Value>, k: &str) -> String {
    match e.get(k) {
        Some(Value::Str(s) | Value::Word(s)) => s.clone(),
        _ => String::new(),
    }
}

fn list(e: &BTreeMap<String, Value>, k: &str) -> Result<Vec<String>, String> {
    match e.get(k) {
        Some(Value::List(l)) => l
            .iter()
            .map(|v| match v {
                Value::Str(s) | Value::Word(s) => Ok(s.clone()),
                v => Err(format!("{k}: {v} is not text")),
            })
            .collect(),
        Some(Value::Unset) | None => Ok(Vec::new()),
        Some(v) => Err(format!("{k}: {v} is not a list")),
    }
}

impl ParseSpec {
    #[cfg(test)]
    pub fn parse(text: &str) -> Result<ParseSpec, String> {
        Self::parse_with(text, &[])
    }

    /// The spec in `text`, with `sets` as columns of the same value in every row.
    pub fn parse_with(text: &str, sets: &[(String, String)]) -> Result<ParseSpec, String> {
        let mut e = Spec::parse(&spec::defaults(PARSE_KEYS))
            .map_err(|e| e.to_string())?
            .entries;
        for (k, v) in Spec::parse(text).map_err(|e| e.to_string())?.entries {
            if !matches!(v, Value::Unset) {
                e.insert(k, v);
            }
        }
        let format = match word(&e, "parse.format").as_str() {
            "csv" => Format::Csv,
            "json" => Format::Json,
            "rss" => Format::Rss,
            other => return Err(format!("parse.format: {other:?} is not csv, json or rss")),
        };
        let table = word(&e, "parse.table");
        if table.is_empty() {
            return Err("parse.table is missing".into());
        }
        let mut columns = Vec::new();
        let mut transforms = BTreeMap::new();
        for c in list(&e, "parse.columns")? {
            let (name, field) = c
                .split_once('=')
                .filter(|(n, f)| !n.is_empty() && !f.is_empty())
                .ok_or_else(|| format!("parse.columns: {c:?} is not NAME=FIELD"))?;
            if columns.iter().any(|(n, _): &(String, String)| n == name) {
                return Err(format!("parse.columns: {name} named twice"));
            }
            let field = match field.split_once('|') {
                Some((f, t)) => {
                    let t = match t {
                        "rfc2822" => Transform::Rfc2822,
                        "number" => Transform::Number,
                        t => {
                            return Err(format!(
                                "parse.columns: {name}: {t:?} is not rfc2822 or number"
                            ));
                        }
                    };
                    transforms.insert(name.to_string(), t);
                    f
                }
                None => field,
            };
            columns.push((name.to_string(), field.to_string()));
        }
        if columns.is_empty() {
            return Err("parse.columns is empty".into());
        }
        for (n, _) in sets {
            if n.is_empty() || columns.iter().any(|(c, _)| c == n) {
                return Err(format!("--set {n}: empty or already a column"));
            }
        }
        let key = list(&e, "parse.key")?;
        for k in &key {
            if !columns.iter().any(|(n, _)| n == k) && !sets.iter().any(|(n, _)| n == k) {
                return Err(format!("parse.key: {k} is not a column"));
            }
        }
        let delimiter = match word(&e, "parse.delimiter").as_bytes() {
            [b] if *b != b'"' && *b != b'\n' && *b != b'\r' => *b,
            _ => return Err("parse.delimiter is one character, not a quote or newline".into()),
        };
        Ok(ParseSpec {
            format,
            table,
            columns,
            transforms,
            sets: sets.to_vec(),
            key,
            rows: word(&e, "parse.rows"),
            delimiter,
        })
    }

    /// The rows in `raw`, in the order the source gives them.
    pub fn rows(&self, raw: &[u8]) -> Result<Vec<Row>, String> {
        let mut records: Vec<Vec<(String, Json)>> = match self.format {
            Format::Csv => self.csv_rows(raw)?,
            Format::Json => self.json_rows(raw)?,
            Format::Rss => self.rss_rows(raw)?,
        };
        for r in &mut records {
            for (name, v) in r.iter_mut() {
                if let Some(t) = self.transforms.get(name) {
                    *v = transform(*t, v);
                }
            }
            for (n, val) in &self.sets {
                r.push((n.clone(), Json::Str(val.clone())));
            }
        }
        Ok(records
            .into_iter()
            .enumerate()
            .map(|(i, values)| {
                let key = if self.key.is_empty() {
                    i.to_string()
                } else {
                    self.key
                        .iter()
                        .map(|k| {
                            values
                                .iter()
                                .find(|(n, _)| n == k)
                                .map(|(_, v)| text_of(v))
                                .unwrap_or_default()
                        })
                        .collect::<Vec<_>>()
                        .join("/")
                };
                Row { key, values }
            })
            .collect())
    }

    fn csv_rows(&self, raw: &[u8]) -> Result<Vec<Vec<(String, Json)>>, String> {
        let text = std::str::from_utf8(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw))
            .map_err(|_| "the CSV is not UTF-8")?;
        let mut records = csv_records(text, self.delimiter as char)?.into_iter();
        let header = records.next().ok_or("the CSV has no header row")?;
        let mut at = Vec::new();
        for (name, field) in &self.columns {
            let i = header
                .iter()
                .position(|h| h.trim() == field)
                .ok_or_else(|| format!("column {name}: the CSV has no header {field:?}"))?;
            at.push((name.clone(), i));
        }
        Ok(records
            .filter(|r| !(r.len() == 1 && r[0].is_empty()))
            .map(|r| {
                at.iter()
                    .map(|(n, i)| (n.clone(), Json::Str(r.get(*i).cloned().unwrap_or_default())))
                    .collect()
            })
            .collect())
    }

    fn json_rows(&self, raw: &[u8]) -> Result<Vec<Vec<(String, Json)>>, String> {
        let doc =
            crate::json::parse(std::str::from_utf8(raw).map_err(|_| "the JSON is not UTF-8")?)?;
        let list = if self.rows.is_empty() {
            Some(&doc)
        } else {
            path(&doc, &self.rows)
        };
        let Some(Json::Arr(items)) = list else {
            return Err(format!(
                "parse.rows: {:?} is not a list in the JSON",
                self.rows
            ));
        };
        Ok(items
            .iter()
            .map(|item| {
                self.columns
                    .iter()
                    .map(|(n, f)| (n.clone(), path(item, f).cloned().unwrap_or(Json::Null)))
                    .collect()
            })
            .collect())
    }

    fn rss_rows(&self, raw: &[u8]) -> Result<Vec<Vec<(String, Json)>>, String> {
        let text = String::from_utf8_lossy(raw);
        let item = if !self.rows.is_empty() {
            self.rows.as_str()
        } else if find_open(&text, "item", 0).is_some() {
            "item"
        } else {
            "entry"
        };
        let mut out = Vec::new();
        let mut from = 0;
        while let Some((start, body_at)) = find_open(&text, item, from) {
            let close = format!("</{item}>");
            let end = text[body_at..]
                .find(&close)
                .map(|e| body_at + e)
                .ok_or_else(|| format!("an <{item}> at byte {start} is not closed"))?;
            let body = &text[body_at..end];
            out.push(
                self.columns
                    .iter()
                    .map(|(n, f)| {
                        let v = match f.split_once('@') {
                            Some((el, attr)) => child_attr(body, el, attr),
                            None => child_text(body, f),
                        };
                        (n.clone(), v.map(Json::Str).unwrap_or(Json::Null))
                    })
                    .collect(),
            );
            from = end + close.len();
        }
        Ok(out)
    }
}

fn transform(t: Transform, v: &Json) -> Json {
    let Json::Str(s) = v else {
        return match (t, v) {
            (Transform::Number, Json::Num(_)) => v.clone(),
            _ => Json::Null,
        };
    };
    match t {
        Transform::Rfc2822 => rfc2822(s).map(Json::Str).unwrap_or(Json::Null),
        Transform::Number => {
            let t: String = s.trim().chars().filter(|c| *c != ',').collect();
            match t.parse::<f64>() {
                Ok(n) if n.is_finite() && !t.is_empty() => Json::Num(n),
                _ => Json::Null,
            }
        }
    }
}

/// An RFC 2822 date (`Sun, 20 Dec 2026 10:00:00 GMT`, `+0100`, the US zone
/// names, seconds and the weekday optional) as UTC ISO 8601, or `None`.
pub fn rfc2822(s: &str) -> Option<String> {
    let s = s.trim();
    let s = match s.split_once(',') {
        Some((_, rest)) => rest.trim(),
        None => s,
    };
    let mut it = s.split_whitespace();
    let day: i64 = it.next()?.parse().ok()?;
    let month = match it.next()?.get(..3)?.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let mut year: i64 = it.next()?.parse().ok()?;
    if year < 50 {
        year += 2000;
    } else if year < 1000 {
        year += 1900;
    }
    let time = it.next()?;
    let mut hms = time.split(':');
    let h: i64 = hms.next()?.parse().ok()?;
    let m: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = match hms.next() {
        Some(x) => x.parse().ok()?,
        None => 0,
    };
    if !(1..=31).contains(&day) || h > 23 || m > 59 || sec > 60 {
        return None;
    }
    let zone = it.next().unwrap_or("GMT");
    let offset_min: i64 = match zone.to_ascii_uppercase().as_str() {
        "GMT" | "UT" | "UTC" | "Z" => 0,
        "EST" => -300,
        "EDT" => -240,
        "CST" => -360,
        "CDT" => -300,
        "MST" => -420,
        "MDT" => -360,
        "PST" => -480,
        "PDT" => -420,
        z if (z.starts_with('+') || z.starts_with('-')) && z.len() == 5 => {
            let n: i64 = z[1..].parse().ok()?;
            let o = (n / 100) * 60 + n % 100;
            if z.starts_with('-') { -o } else { o }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let t = days * 86_400 + h * 3600 + m * 60 + sec.min(59) - offset_min * 60;
    let (d, rem) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let (y, mo, da) = civil_from_days(d);
    Some(format!(
        "{y:04}-{mo:02}-{da:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    ))
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A value as key text: strings as they are, numbers and the rest encoded.
fn text_of(v: &Json) -> String {
    match v {
        Json::Str(s) => s.clone(),
        Json::Null => String::new(),
        v => v.encode(),
    }
}

/// The value at a dotted path (`a.b.0.c`: numbers index lists).
fn path<'a>(v: &'a Json, p: &str) -> Option<&'a Json> {
    let mut at = v;
    for part in p.split('.') {
        at = match at {
            Json::Obj(_) => at.get(part)?,
            Json::Arr(a) => a.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(at)
}

/// RFC 4180 records: quoted fields may hold the delimiter, newlines and
/// doubled quotes; CRLF and LF both end a record.
fn csv_records(text: &str, delim: char) -> Result<Vec<Vec<String>>, String> {
    let mut out = Vec::new();
    let mut rec = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let mut line = 1;
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                '\n' => {
                    line += 1;
                    field.push(c);
                }
                c => field.push(c),
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => quoted = true,
            c if c == delim => rec.push(std::mem::take(&mut field)),
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' => {
                line += 1;
                rec.push(std::mem::take(&mut field));
                out.push(std::mem::take(&mut rec));
            }
            c => field.push(c),
        }
    }
    if quoted {
        return Err(format!("the CSV has an unclosed quote (line {line})"));
    }
    if !field.is_empty() || !rec.is_empty() {
        rec.push(field);
        out.push(rec);
    }
    Ok(out)
}

/// Where `<name` opens as an element (followed by `>`, `/` or space) at or
/// after `from`: its start and where its body begins.
fn find_open(text: &str, name: &str, from: usize) -> Option<(usize, usize)> {
    let open = format!("<{name}");
    let mut at = from;
    while let Some(i) = text[at..].find(&open) {
        let start = at + i;
        let after = start + open.len();
        match text[after..].chars().next() {
            Some('>') => return Some((start, after + 1)),
            Some(c) if c.is_whitespace() || c == '/' => {
                // An empty element (`<x/>`) ends here too; its body is empty.
                let end = text[after..].find('>')? + after;
                return Some((start, end + 1));
            }
            _ => at = after,
        }
    }
    None
}

/// The text of the first `<name>` child in `body`, with CDATA unwrapped,
/// entities decoded and whitespace trimmed.
fn child_text(body: &str, name: &str) -> Option<String> {
    let (start, body_at) = find_open(body, name, 0)?;
    if body[start..body_at].ends_with("/>") {
        return Some(String::new());
    }
    let close = format!("</{name}>");
    let end = body[body_at..].find(&close)? + body_at;
    let inner = body[body_at..end].trim();
    Some(
        match inner
            .strip_prefix("<![CDATA[")
            .and_then(|s| s.strip_suffix("]]>"))
        {
            Some(raw) => raw.trim().to_string(),
            None => unescape(inner),
        },
    )
}

/// The value of `attr` on the first `<name>` child in `body`.
fn child_attr(body: &str, name: &str, attr: &str) -> Option<String> {
    let (start, body_at) = find_open(body, name, 0)?;
    let tag = &body[start..body_at];
    for q in ['"', '\''] {
        let pat = format!("{attr}={q}");
        let mut at = 0;
        while let Some(i) = tag[at..].find(&pat) {
            let s = at + i;
            let before = tag[..s].chars().last();
            if before.is_some_and(char::is_whitespace) {
                let v = s + pat.len();
                let e = tag[v..].find(q)? + v;
                return Some(unescape(&tag[v..e]));
            }
            at = s + pat.len();
        }
    }
    None
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest.find(';').filter(|j| *j <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let c = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The JSON lines for `rows` of `spec`, from bytes whose content id is `source`.
pub fn lines(spec: &ParseSpec, rows: &[Row], source: &Id) -> String {
    let src = quote(&source.to_hex());
    let table = quote(&spec.table);
    let mut out = String::new();
    for r in rows {
        let row = Json::Obj(r.values.clone()).encode();
        out += &format!(
            "{{\"table\":{table},\"key\":{},\"source\":{src},\"row\":{row}}}\n",
            quote(&r.key)
        );
    }
    out
}

const USAGE: &str = "usage: ikam parse --spec FILE [--set NAME=VALUE ...] RAW_FILE";

pub fn parse_cmd(args: &[String]) -> Result<(), String> {
    let mut args = args.to_vec();
    let spec_path = take_flag(&mut args, "--spec").ok_or(USAGE)?;
    let mut sets = Vec::new();
    while let Some(kv) = take_flag(&mut args, "--set") {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| format!("--set {kv}: not NAME=VALUE"))?;
        sets.push((k.to_string(), v.to_string()));
    }
    let [raw_path] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let text = std::fs::read_to_string(&spec_path).map_err(|e| format!("{spec_path}: {e}"))?;
    let spec = ParseSpec::parse_with(&text, &sets).map_err(|e| format!("{spec_path}: {e}"))?;
    let raw = std::fs::read(raw_path).map_err(|e| format!("{raw_path}: {e}"))?;
    let rows = spec.rows(&raw).map_err(|e| format!("{raw_path}: {e}"))?;
    print!("{}", lines(&spec, &rows, &Id::of_content(&raw)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(body: &str) -> ParseSpec {
        ParseSpec::parse(&format!("apiVersion: ikam/v1\nkind: Load\nspec:\n{body}")).unwrap()
    }

    fn texts(rows: &[Row]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|r| r.values.iter().map(|(_, v)| text_of(v)).collect())
            .collect()
    }

    #[test]
    fn rss_items_become_rows_with_cdata_entities_and_atom_links() {
        let s = spec(
            "  parse.format: rss\n  parse.table: feed_items\n  parse.columns: [\"external_id=guid\", \"title=title\", \"url=link\", \"published_at=pubDate\"]\n  parse.key: [external_id]\n",
        );
        let feed = br#"<?xml version="1.0"?><rss><channel><title>Example</title>
<item><title><![CDATA[Rain & wind]]></title><link>https://example.com/a</link>
<guid isPermaLink="false">a-1</guid><pubDate>Sun, 20 Dec 2026 10:00:00 GMT</pubDate></item>
<item><title>Caf&#233; opens &amp; more</title><link>https://example.com/b</link><guid>b-2</guid></item>
</channel></rss>"#;
        let rows = s.rows(feed).unwrap();
        assert_eq!(
            texts(&rows),
            [
                [
                    "a-1",
                    "Rain & wind",
                    "https://example.com/a",
                    "Sun, 20 Dec 2026 10:00:00 GMT"
                ],
                ["b-2", "Café opens & more", "https://example.com/b", ""],
            ]
        );
        assert_eq!(rows[0].key, "a-1");
        assert_eq!(rows[1].values[3].1, Json::Null, "a missing element is null");
        // Atom: entries, with the link in an attribute.
        let a = spec(
            "  parse.format: rss\n  parse.table: t\n  parse.columns: [\"id=id\", \"url=link@href\"]\n",
        );
        let atom = br#"<feed><entry><id>x</id><link rel="alternate" href="https://example.com/x?a=1&amp;b=2"/></entry></feed>"#;
        assert_eq!(
            texts(&a.rows(atom).unwrap()),
            [["x", "https://example.com/x?a=1&b=2"]]
        );
        // An item that never closes is an error, not a short read.
        assert!(s.rows(b"<rss><item><title>x</title></rss>").is_err());
    }

    #[test]
    fn csv_and_json_rows_follow_the_spec_and_name_their_source() {
        let c = spec(
            "  parse.format: csv\n  parse.table: observations\n  parse.columns: [\"series_id=Series\", \"period_start=Date\", \"value=Value\"]\n  parse.key: [series_id, period_start]\n",
        );
        let csv = b"\xef\xbb\xbfDate,Series,Value,Note\r\n2026-11-01,hpi,\"1,204.5\",\"said \"\"up\"\"\"\r\n2026-12-01,hpi,1210.0,\"two\nlines\"\r\n";
        let rows = c.rows(csv).unwrap();
        assert_eq!(
            texts(&rows),
            [
                ["hpi", "2026-11-01", "1,204.5"],
                ["hpi", "2026-12-01", "1210.0"]
            ]
        );
        assert_eq!(rows[1].key, "hpi/2026-12-01");
        let e = c.rows(b"Date,Value\n1,2\n").unwrap_err();
        assert!(e.contains("Series"), "{e}");
        let j = spec(
            "  parse.format: json\n  parse.table: observations\n  parse.rows: Results.series\n  parse.columns: [\"series_id=seriesID\", \"value=data.0.value\", \"year=data.0.year\"]\n",
        );
        let doc = br#"{"status":"OK","Results":{"series":[{"seriesID":"LAU1","data":[{"year":"2026","value":"4.1"}]},{"seriesID":"LAU2","data":[]}]}}"#;
        let rows = j.rows(doc).unwrap();
        assert_eq!(texts(&rows), [["LAU1", "4.1", "2026"], ["LAU2", "", ""]]);
        assert_eq!(rows[0].key, "0", "no key: the row's place");
        // Each line names the bytes it came from.
        let id = Id::of_content(doc);
        let out = lines(&j, &rows, &id);
        assert_eq!(out.lines().count(), 2);
        let first = crate::json::parse(out.lines().next().unwrap()).unwrap();
        assert_eq!(
            first.get("source").and_then(Json::as_str),
            Some(id.to_hex().as_str())
        );
        assert_eq!(
            first.get("table").and_then(Json::as_str),
            Some("observations")
        );
        // Same bytes, same spec: the same lines.
        assert_eq!(out, lines(&j, &j.rows(doc).unwrap(), &Id::of_content(doc)));
    }

    #[test]
    fn dates_figures_and_set_values() {
        assert_eq!(
            rfc2822("Sun, 20 Dec 2026 10:00:00 GMT").as_deref(),
            Some("2026-12-20T10:00:00Z")
        );
        assert_eq!(
            rfc2822("Mon, 21 Dec 2026 01:30:00 -0800").as_deref(),
            Some("2026-12-21T09:30:00Z")
        );
        assert_eq!(
            rfc2822("1 Jan 2027 00:10 PST").as_deref(),
            Some("2027-01-01T08:10:00Z")
        );
        assert_eq!(
            rfc2822("Thu, 01 Jan 1970 00:00:00 +0100").as_deref(),
            Some("1969-12-31T23:00:00Z")
        );
        assert_eq!(
            rfc2822("29 Feb 2024 12:00:00 Z").as_deref(),
            Some("2024-02-29T12:00:00Z")
        );
        assert_eq!(rfc2822("yesterday"), None);
        assert_eq!(rfc2822("20 Smarch 2026 10:00:00 GMT"), None);
        let s = ParseSpec::parse_with(
            "apiVersion: ikam/v1\nkind: Load\nspec:\n  parse.format: rss\n  parse.table: feed_items\n  parse.columns: [\"external_id=guid\", \"published_at=pubDate|rfc2822\"]\n  parse.key: [feed_id, external_id]\n",
            &[("feed_id".into(), "example-feed".into())],
        )
        .unwrap();
        let rows = s
            .rows(b"<rss><item><guid>g</guid><pubDate>Sun, 20 Dec 2026 10:00:00 GMT</pubDate></item><item><guid>h</guid><pubDate>soon</pubDate></item></rss>")
            .unwrap();
        assert_eq!(rows[0].key, "example-feed/g");
        assert_eq!(
            rows[0].values,
            [
                ("external_id".to_string(), Json::Str("g".into())),
                (
                    "published_at".to_string(),
                    Json::Str("2026-12-20T10:00:00Z".into())
                ),
                ("feed_id".to_string(), Json::Str("example-feed".into())),
            ]
        );
        assert_eq!(
            rows[1].values[1].1,
            Json::Null,
            "an unreadable date is null"
        );
        let n =
            spec("  parse.format: csv\n  parse.table: t\n  parse.columns: [\"v=Value|number\"]\n");
        let rows = n.rows(b"Value\n\"1,204.5\"\n-\n").unwrap();
        assert_eq!(rows[0].values[0].1, Json::Num(1204.5));
        assert_eq!(rows[1].values[0].1, Json::Null);
        // A transform it does not know is refused.
        let e = ParseSpec::parse_with(
            "apiVersion: ikam/v1\nkind: Load\nspec:\n  parse.format: csv\n  parse.table: t\n  parse.columns: [\"a=b|soon\"]\n",
            &[],
        )
        .unwrap_err();
        assert!(e.contains("rfc2822 or number"), "{e}");
    }

    #[test]
    fn a_spec_is_checked() {
        let base = "apiVersion: ikam/v1\nkind: Load\nspec:\n";
        for (body, why) in [
            (
                "  parse.table: t\n  parse.columns: [\"a=b\"]\n",
                "parse.format",
            ),
            (
                "  parse.format: xml\n  parse.table: t\n  parse.columns: [\"a=b\"]\n",
                "parse.format",
            ),
            (
                "  parse.format: csv\n  parse.columns: [\"a=b\"]\n",
                "parse.table",
            ),
            ("  parse.format: csv\n  parse.table: t\n", "parse.columns"),
            (
                "  parse.format: csv\n  parse.table: t\n  parse.columns: [\"ab\"]\n",
                "NAME=FIELD",
            ),
            (
                "  parse.format: csv\n  parse.table: t\n  parse.columns: [\"a=b\", \"a=c\"]\n",
                "twice",
            ),
            (
                "  parse.format: csv\n  parse.table: t\n  parse.columns: [\"a=b\"]\n  parse.key: [z]\n",
                "parse.key",
            ),
            (
                "  parse.format: csv\n  parse.table: t\n  parse.columns: [\"a=b\"]\n  parse.delimiter: \"ab\"\n",
                "parse.delimiter",
            ),
        ] {
            let e = ParseSpec::parse(&format!("{base}{body}")).unwrap_err();
            assert!(e.contains(why), "{body}: {e}");
        }
        let t = spec(
            "  parse.format: csv\n  parse.table: t\n  parse.columns: [\"a=x\"]\n  parse.delimiter: \"\\t\"\n",
        );
        assert_eq!(texts(&t.rows(b"x\ty\n1\t2\n").unwrap()), [["1"]]);
    }
}
