//! E810: hypotheses built from series in a graph, refined by a loop and
//! judged honestly (see docs/plans/2026-12-06-hypotheses.md).
//!
//! `cargo run --release --example e810_hypotheses -- examples/e810/etth1-daily.yaml`
//!
//! The spec says where the series come from and how the loop and its
//! judge run; every setting is a key (`hypotheses.*`, `split.*`, `judge.*`,
//! `planted.*`), and `local:` paths resolve next to the spec. A source
//! given as a pinned `url:` is downloaded (with curl) and checked against
//! its pin. Series land in the store as one graph, a node per series whose
//! content is its values, and the loop reads them from there. With
//! `planted.seeds` above 0 the series are generated instead (known
//! answers, for calibrating the judge). Prints one JSON line per target
//! and a summary line per kind of target.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use ikam_compute::Tensor;
use ikam_compute::hypo::{self, Config, Data, Feature, Form, Found, Fx, Keep, Propose, Rng};
use ikam_kernel::spec::{self, Fetch, Key, Loader, Origin, Source, Ty, Value};
use ikam_kernel::{Arg, Error, Id, Kind, MemStore, Node, Object, Repo, Store, Target, TreeEntry};

const fn key(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    Key { name, ty, default, doc, since: "E810" }
}

const FORMS: &[&str] = &["expr", "system", "net"];
const FXS: &[&str] = &["id", "tanh", "square", "cube"];

const KEYS: &[Key] = &[
    key("hypotheses.targets", Ty::List(&Ty::Str), "[]", "series to explain; [] is every planted target"),
    key("hypotheses.forms", Ty::List(&Ty::Word(FORMS)), "[expr, system, net]", "forms the loop starts"),
    key("hypotheses.net.hidden", Ty::Int, "4", "a net's starting hidden units"),
    key("hypotheses.net.iters", Ty::Int, "30", "Newton-CG steps for a net"),
    key("hypotheses.lags", Ty::Int, "6", "lags tried for other series"),
    key("hypotheses.own", Ty::Int, "2", "the target's own lags (baseline and every hypothesis)"),
    key("hypotheses.own_powers", Ty::Int, "3", "a system's powers of the target's last value"),
    key("hypotheses.screen", Ty::Int, "8", "lagged series kept by the screen"),
    key("hypotheses.explore", Ty::Float, "0.2", "chance an added column is unscreened"),
    key("hypotheses.transforms", Ty::List(&Ty::Word(FXS)), "[id, tanh, square]", "transforms an edit may use"),
    key("hypotheses.products", Ty::Bool, "true", "edits may multiply two columns"),
    key("hypotheses.max_terms", Ty::Int, "4", "columns beyond the target's own"),
    key("hypotheses.rounds", Ty::Int, "8", "refinement rounds"),
    key("hypotheses.per_round", Ty::Int, "6", "edits tried per round"),
    key("hypotheses.keep", Ty::Word(&["best", "ladder"]), "ladder", "how a champion is replaced"),
    key("hypotheses.propose", Ty::Word(&["fixed", "adapt"]), "fixed", "edit kinds uniform, or learned from verdicts"),
    key("hypotheses.l2", Ty::Float, "0.0001", "ridge penalty"),
    key("hypotheses.seed", Ty::Int, "1", "the loop's seed"),
    key("hypotheses.repeats", Ty::Int, "1", "searches per target, with seeds seed, seed+1, ..."),
    key("split.train", Ty::Float, "0.6", "share of rows to fit on"),
    key("split.val", Ty::Float, "0.2", "share of rows the loop judges on; the rest is the sealed test"),
    key("judge.surrogates", Ty::Int, "19", "whole searches rerun on shifted drivers, for the search-corrected p"),
    key("judge.alpha", Ty::Float, "0.05", "level for a discovery"),
    key(
        "judge.wrap",
        Ty::Word(&["anywhere", "test"]),
        "test",
        "where a shifted series wraps: anywhere in 10-90% of rows, or in the sealed rows, which surrogate searches never read",
    ),
    key("planted.seeds", Ty::Int, "0", "planted datasets to generate (0: load the sources)"),
    key("planted.n", Ty::Int, "1500", "rows per planted dataset"),
    key("planted.phi", Ty::Float, "0.9", "autocorrelation of planted drivers and nulls"),
    key("planted.effect", Ty::Float, "1.0", "scale of every planted effect"),
];

const LOADERS: &[Loader] = &[Loader {
    name: "series-csv",
    doc: "a CSV with a header: one series per numeric column",
    keys: &[
        key("skip", Ty::List(&Ty::Str), "[]", "columns not read"),
        key("every", Ty::Int, "1", "mean of every N rows (1: as is)"),
    ],
}];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let spec_path = Path::new(&args[1]);
    let dir = spec_path.parent().unwrap_or(Path::new("."));
    let text = std::fs::read_to_string(spec_path)?;
    let mut repo = Repo::new(MemStore::default());
    let lock = spec::lock_with(&mut repo, &text, Origin::Disk(dir.into()), KEYS, LOADERS, &mut Fetch(curl))?;
    eprintln!("lock {}", lock.id);
    for (name, src) in &lock.sources {
        eprintln!("source {name}: id:{}", src.input.1);
    }
    let p = spec::Spec::parse(&lock.text)?.entries;
    let cfg = config(&p);
    let seeds = int(&p, "planted.seeds");
    let mut sums: BTreeMap<String, [usize; 7]> = BTreeMap::new();
    let datasets: Vec<(String, Data, Vec<String>)> = if seeds > 0 {
        (0..seeds).map(|s| planted(&p, s as u64)).collect()
    } else {
        let c = lock.load(&mut repo, "data", "E810 series", |repo, _, src| load_csv(repo, src))?;
        let Object::Commit(c) = repo.get(&c)? else { return Err(Error::WrongKind(c).into()) };
        let mut out = Vec::new();
        for e in tree(&repo, c.tree)? {
            out.push((e.name.clone(), read_series(&repo, e.id)?, list(&p, "hypotheses.targets")));
        }
        out
    };
    for (name, data, targets) in datasets {
        let ids = store_series(&mut repo, &data)?;
        for (target, rep) in targets.iter().flat_map(|t| (0..int(&p, "hypotheses.repeats")).map(move |r| (t, r))) {
            let cfg = Config { seed: cfg.seed + rep as u64, ..cfg.clone() };
            let line = run(&mut repo, &name, &data, &ids, target, &cfg, &p)?;
            let kind = target.trim_end_matches(char::is_numeric).to_string();
            let s = sums.entry(kind).or_default();
            s[0] += 1;
            for (i, k) in ["naive", "corrected", "test", "both", "driver", "recovered"].iter().enumerate() {
                s[i + 1] += line.contains(&format!("\"{k}\":true")) as usize;
            }
            println!("{line}");
        }
    }
    for (kind, s) in sums {
        println!(
            "{{\"summary\":\"{kind}\",\"searches\":{},\"naive\":{},\"corrected\":{},\"test\":{},\"both\":{},\"driver\":{},\"recovered\":{}}}",
            s[0], s[1], s[2], s[3], s[4], s[5], s[6]
        );
    }
    Ok(())
}

/// Download a url with curl; the lock checks the bytes against its pin.
fn curl(url: &str) -> Result<Vec<u8>, Error> {
    let out = std::process::Command::new("curl").args(["-sSfL", "--max-time", "120", url]).output()?;
    if !out.status.success() {
        return Err(Error::Spec(String::from_utf8_lossy(&out.stderr).into_owned()));
    }
    Ok(out.stdout)
}

fn int(p: &BTreeMap<String, Value>, k: &str) -> usize {
    match &p[k] {
        Value::Num(n) => *n as usize,
        v => panic!("{k}: {v}"),
    }
}

fn num(p: &BTreeMap<String, Value>, k: &str) -> f64 {
    match &p[k] {
        Value::Num(n) => *n,
        v => panic!("{k}: {v}"),
    }
}

fn word(p: &BTreeMap<String, Value>, k: &str) -> String {
    match &p[k] {
        Value::Word(w) | Value::Str(w) => w.clone(),
        v => panic!("{k}: {v}"),
    }
}

fn list(p: &BTreeMap<String, Value>, k: &str) -> Vec<String> {
    match p.get(k) {
        Some(Value::List(vs)) => vs.iter().map(|v| v.to_string().trim_matches('"').to_string()).collect(),
        _ => vec![],
    }
}

fn config(p: &BTreeMap<String, Value>) -> Config {
    let hidden = int(p, "hypotheses.net.hidden");
    Config {
        forms: list(p, "hypotheses.forms")
            .iter()
            .map(|f| match f.as_str() {
                "expr" => Form::Expr,
                "system" => Form::System,
                _ => Form::Net { hidden },
            })
            .collect(),
        lags: int(p, "hypotheses.lags"),
        own: int(p, "hypotheses.own"),
        own_powers: int(p, "hypotheses.own_powers"),
        screen: int(p, "hypotheses.screen"),
        explore: num(p, "hypotheses.explore"),
        transforms: list(p, "hypotheses.transforms").iter().filter_map(|f| Fx::parse(f)).collect(),
        products: matches!(p["hypotheses.products"], Value::Bool(true)),
        max_terms: int(p, "hypotheses.max_terms"),
        rounds: int(p, "hypotheses.rounds"),
        per_round: int(p, "hypotheses.per_round"),
        keep: if word(p, "hypotheses.keep") == "best" { Keep::Best } else { Keep::Ladder },
        propose: if word(p, "hypotheses.propose") == "adapt" { Propose::Adapt } else { Propose::Fixed },
        l2: num(p, "hypotheses.l2"),
        net_iters: int(p, "hypotheses.net.iters"),
        seed: int(p, "hypotheses.seed") as u64,
    }
}

/// The `series-csv` loader: each numeric column as content, one graph
/// node per column labelled by its name.
fn load_csv<S: Store>(repo: &mut Repo<S>, src: &Source) -> Result<(Kind, Id), Error> {
    let text = String::from_utf8(repo.read_content(&src.input.1)?).map_err(|_| Error::Spec("not text".into()))?;
    let skip: Vec<String> = match src.params.get("skip") {
        Some(Value::List(v)) => v.iter().map(|x| x.to_string().trim_matches('"').to_string()).collect(),
        _ => vec![],
    };
    let every = match src.params.get("every") {
        Some(Value::Num(n)) => (*n as usize).max(1),
        _ => 1,
    };
    let mut lines = text.lines();
    let head: Vec<&str> = lines.next().unwrap_or("").split(',').collect();
    let mut cols: Vec<Vec<f64>> = vec![Vec::new(); head.len()];
    for l in lines.filter(|l| !l.trim().is_empty()) {
        for (i, v) in l.split(',').enumerate().take(head.len()) {
            cols[i].push(v.trim().parse().unwrap_or(f64::NAN));
        }
    }
    let mut nodes = Vec::new();
    for (name, col) in head.iter().zip(cols) {
        if skip.iter().any(|s| s == name) || col.iter().any(|v| v.is_nan()) {
            continue;
        }
        let vals: Vec<f64> = col.chunks_exact(every).map(|c| c.iter().sum::<f64>() / every as f64).collect();
        let id = repo.put_content(&Tensor::vector(vals).encode())?.id;
        nodes.push(Node { label: name.to_string(), target: Target::Content(Arg::Whole(id)), edges: vec![] });
    }
    Ok((Kind::Graph, repo.put_graph(nodes)?))
}

fn tree<S: Store>(repo: &Repo<S>, id: Id) -> Result<Vec<TreeEntry>, Error> {
    match repo.get(&id)? {
        Object::Tree(t) => Ok(t),
        _ => Err(Error::WrongKind(id)),
    }
}

/// The series a graph's nodes hold.
fn read_series<S: Store>(repo: &Repo<S>, graph: Id) -> Result<Data, Error> {
    let mut d = Data::new();
    for n in repo.graph_nodes(&graph)? {
        if let Target::Content(Arg::Whole(id)) = n.target {
            let t = Tensor::decode(&repo.read_content(&id)?).map_err(|_| Error::Spec("not a series".into()))?;
            d.insert(n.label, t.data);
        }
    }
    Ok(d)
}

fn store_series<S: Store>(repo: &mut Repo<S>, d: &Data) -> Result<BTreeMap<String, Id>, Error> {
    d.iter().map(|(k, v)| Ok((k.clone(), repo.put_content(&Tensor::vector(v.clone()).encode())?.id))).collect()
}

/// A planted dataset: drivers x1..x6 and nulls n1, n2 are AR(1) with
/// `phi`; a1 = 0.5 a1@1 + 0.25 x1@2, b1 = 0.5 b1@1 + 0.25 x2@1 * x3@1,
/// c1 = c1@1 + 0.2 (c1@1 - c1@1^3) + 0.15 x4@1 (a forced double well),
/// each effect times `planted.effect`, unit noise (0.2 for c1).
fn planted(p: &BTreeMap<String, Value>, seed: u64) -> (String, Data, Vec<String>) {
    let (n, phi, k) = (int(p, "planted.n"), num(p, "planted.phi"), num(p, "planted.effect"));
    let mut r = Rng(0xE810 ^ (seed << 20));
    let mut gauss = move || {
        let (u, v) = (r.unit().max(1e-300), r.unit());
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
    };
    let names = ["x1", "x2", "x3", "x4", "x5", "x6", "n1", "n2", "a1", "b1", "c1"];
    let mut d: BTreeMap<&str, Vec<f64>> = names.iter().map(|s| (*s, vec![0.0; n + 100])).collect();
    let s = (1.0 - phi * phi).sqrt();
    for t in 2..n + 100 {
        for v in &names[..8] {
            let prev = d[v][t - 1];
            d.get_mut(v).unwrap()[t] = phi * prev + s * gauss();
        }
        let a = 0.5 * d["a1"][t - 1] + k * 0.25 * d["x1"][t - 2] + gauss();
        let b = 0.5 * d["b1"][t - 1] + k * 0.25 * d["x2"][t - 1] * d["x3"][t - 1] + gauss();
        let c0 = d["c1"][t - 1];
        let c = c0 + 0.2 * (c0 - c0 * c0 * c0) + k * 0.15 * d["x4"][t - 1] + 0.2 * gauss();
        d.get_mut("a1").unwrap()[t] = a;
        d.get_mut("b1").unwrap()[t] = b;
        d.get_mut("c1").unwrap()[t] = c;
    }
    let data = d.into_iter().map(|(k, v)| (k.to_string(), v[100..].to_vec())).collect();
    let targets = ["a1", "b1", "c1", "n1", "n2"].map(String::from).to_vec();
    (format!("planted-{seed}"), data, targets)
}

/// The true drivers of each planted target (series, lag); b1's two are
/// one product.
fn truth(target: &str) -> &'static [(&'static str, usize)] {
    match target {
        "a1" => &[("x1", 2)],
        "b1" => &[("x2", 1), ("x3", 1)],
        "c1" => &[("x4", 1)],
        _ => &[],
    }
}

/// Whether a hypothesis uses every true driver: at any lag (`exact`
/// false), or at the true lag.
fn uses(h: &hypo::Hypothesis, truth: &[(&str, usize)], exact: bool) -> bool {
    let cols: Vec<(&str, usize)> = h
        .features
        .iter()
        .flat_map(|f| std::iter::once((f.series.as_str(), f.lag)).chain(f.by.iter().map(|b| (b.0.as_str(), b.1))))
        .collect();
    !truth.is_empty() && truth.iter().all(|(s, l)| cols.iter().any(|(cs, cl)| cs == s && (!exact || cl == l)))
}

/// Every series standardized by its own train rows' mean and spread.
fn standardize(d: &Data, train: std::ops::Range<usize>) -> Data {
    d.iter()
        .map(|(k, v)| {
            let n = train.len() as f64;
            let m = v[train.clone()].iter().sum::<f64>() / n;
            let sd = (v[train.clone()].iter().map(|x| (x - m).powi(2)).sum::<f64>() / n).sqrt().max(1e-12);
            (k.clone(), v.iter().map(|x| (x - m) / sd).collect())
        })
        .collect()
}

/// Every series but the target turned by a seeded offset in `offsets`,
/// so each keeps its own autocorrelation and loses any link to the
/// target; it jumps once, where it wraps.
fn shifted(d: &Data, target: &str, seed: u64, offsets: std::ops::Range<usize>) -> Data {
    let mut r = Rng(seed);
    d.iter()
        .map(|(k, v)| {
            if k == target {
                return (k.clone(), v.clone());
            }
            let n = v.len();
            let o = offsets.start + r.below(offsets.len());
            (k.clone(), (0..n).map(|t| v[(t + o) % n]).collect())
        })
        .collect()
}

fn run<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    raw: &Data,
    ids: &BTreeMap<String, Id>,
    target: &str,
    cfg: &Config,
    p: &BTreeMap<String, Value>,
) -> Result<String, Box<dyn std::error::Error>> {
    let n = raw[target].len();
    let start = cfg.lags.max(cfg.own) + 1;
    let tr_end = start + ((n - start) as f64 * num(p, "split.train")) as usize;
    let va_end = tr_end + ((n - start) as f64 * num(p, "split.val")) as usize;
    let (train, val, test) = (start..tr_end, tr_end..va_end, va_end..n);
    let d = standardize(raw, train.clone());
    let t0 = Instant::now();
    let found = hypo::search(&d, target, train.clone(), val.clone(), cfg)?;
    let search_s = t0.elapsed().as_secs_f64();
    let real = found.champion().val_skill;
    let m = int(p, "judge.surrogates");
    let mut nulls = Vec::with_capacity(m);
    // A series wraps at row n - offset: anywhere, or inside the test rows.
    let offsets = if word(p, "judge.wrap") == "test" { test.len() / 2..test.len() } else { n / 10..n * 9 / 10 };
    for k in 0..m {
        let s = shifted(&d, target, 0x5u64 ^ ((k as u64 + 1) << 32), offsets.clone());
        nulls.push(hypo::search(&s, target, train.clone(), val.clone(), cfg)?.champion().val_skill);
    }
    let p_corr = (1 + nulls.iter().filter(|v| **v >= real).count()) as f64 / (m + 1) as f64;
    let (test_skill, dm_p) = sealed(&d, &found, found.champion(), test.clone())?;
    let rounds = per_round(&d, &found, test.clone())?;
    let (stored, alone) = store(repo, name, target, cfg.seed, &found, ids)?;
    let alpha = num(p, "judge.alpha");
    let ch = found.champion();
    let driver = uses(&ch.hyp, truth(target), false);
    let recovered = uses(&ch.hyp, truth(target), true);
    let mut nulls_sorted = nulls.clone();
    nulls_sorted.sort_by(f64::total_cmp);
    Ok(format!(
        "{{\"data\":\"{name}\",\"target\":\"{target}\",\"seed\":{},\"rows\":[{},{},{}],\"champion\":\"{}\",\"form\":\"{}\",\
         \"val_skill\":{real:.5},\"test_skill\":{test_skill:.5},\"dm_p\":{dm_p:.4},\"p_corrected\":{p_corr:.4},\
         \"null_val_skill_median\":{:.5},\"null_val_skill_max\":{:.5},\"trials\":{},\"kept\":{},\
         \"naive\":{},\"corrected\":{},\"test\":{},\"both\":{},\"driver\":{driver},\"recovered\":{recovered},\
         \"rounds_val_test\":{rounds},\"stored_bytes\":{stored},\"alone_bytes\":{alone},\"search_s\":{search_s:.2}}}",
        cfg.seed,
        train.len(),
        val.len(),
        test.len(),
        ch.hyp.features.iter().map(Feature::to_string).collect::<Vec<_>>().join(" + "),
        ch.hyp.form.name(),
        nulls_sorted.get(m / 2).copied().unwrap_or(f64::NAN),
        nulls_sorted.last().copied().unwrap_or(f64::NAN),
        found.trials.len(),
        found.trials.iter().filter(|t| t.kept).count(),
        real > 0.0,
        p_corr <= alpha,
        dm_p <= alpha && test_skill > 0.0,
        p_corr <= alpha && dm_p <= alpha && test_skill > 0.0,
    ))
}

/// The sealed check, which the loop never reads: test-window skill
/// against the baseline and the Diebold-Mariano p.
fn sealed(d: &Data, f: &Found, t: &hypo::Trial, test: std::ops::Range<usize>) -> Result<(f64, f64), Error2> {
    let (bh, bt) = &f.baseline;
    let (bx, _, bb) = bh.design(d, test.clone());
    let base = hypo::losses(d, &bh.target, test.clone(), &hypo::predict(bh, bt, &bx, &bb)?);
    let (x, _, b) = t.hyp.design(d, test.clone());
    let loss = hypo::losses(d, &t.hyp.target, test, &hypo::predict(&t.hyp, &t.theta, &x, &b)?);
    Ok((hypo::skill(&loss, &base), hypo::dm(&loss, &base).1))
}

type Error2 = ikam_compute::Error;

/// Each round's champion: [validation skill, test skill], for whether
/// refinement that the judge saw also holds where it did not look.
fn per_round(d: &Data, f: &Found, test: std::ops::Range<usize>) -> Result<String, Error2> {
    let mut out = Vec::new();
    for i in &f.champions {
        let t = &f.trials[*i];
        out.push(format!("[{:.5},{:.5}]", t.val_skill, sealed(d, f, t, test.clone())?.0));
    }
    Ok(format!("[{}]", out.join(",")))
}

/// Every trial as a hypothesis graph (parent edges to the trial it was
/// edited from) and the kept champions as versions on
/// `hypotheses/<data>/<target>/<seed>`, one lineage per search. Returns
/// the bytes the trials added to the store, and their bytes stored one
/// per store (no sharing).
fn store<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    target: &str,
    seed: u64,
    f: &Found,
    ids: &BTreeMap<String, Id>,
) -> Result<(usize, usize), Error2> {
    let before = bytes(repo);
    let mut stored: Vec<Id> = Vec::with_capacity(f.trials.len());
    let mut alone = 0;
    for t in &f.trials {
        let score = format!("val_skill: {}\nedit: {}\nround: {}\nkept: {}\n", t.val_skill, t.edit, t.round, t.kept);
        let parent = t.parent.map(|i| stored[i]);
        stored.push(hypo::put(repo, &t.hyp, &t.theta, &score, ids, parent)?);
        let mut solo = Repo::new(MemStore::default());
        hypo::put(&mut solo, &t.hyp, &t.theta, &score, &BTreeMap::new(), None)?;
        alone += bytes(&solo);
    }
    let rf = format!("hypotheses/{name}/{target}/{seed}");
    let mut last = None;
    for i in &f.champions {
        if last == Some(*i) {
            continue;
        }
        last = Some(*i);
        let tree = repo.put(&Object::tree(vec![TreeEntry { name: "hypothesis".into(), kind: Kind::Graph, id: stored[*i] }])?)?;
        repo.commit(&rf, tree, &f.trials[*i].hyp.describe())?;
    }
    Ok((bytes(repo) - before, alone))
}

fn bytes<S: Store>(r: &Repo<S>) -> usize {
    let s = r.store();
    s.ids().unwrap().iter().map(|i| s.stored_len(i).unwrap()).sum()
}
