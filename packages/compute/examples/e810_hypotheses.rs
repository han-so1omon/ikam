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
//!
//! E828: `decision.*` names what the predictions are for (a level to
//! hold, or whether to act) and its costs; the loop, its judge and the
//! sealed check then score hypotheses by that decision's cost, with its
//! relative value against the best constant action. `hypotheses.claims`
//! adds stated hypotheses, a person's or an agent's, fitted and judged
//! beside the loop's on the same rows and stored with their author.
//!
//! E833: `decision.halflife` weights every fit toward the latest train
//! rows (a list: the validation rows pick one), and with κ set on train
//! each run also reports the sealed costs with κ set on the validation
//! rows (`val_cal`), since the search does not depend on it.
//!
//! E835: `models.fit` fits models before any search, each on the rows
//! of a named dataset before its sealed ones, and stores them in the
//! graph; a claim then uses one, read back from the store, as its form
//! (`stored.<model>.<frozen|head|tune>`), so a model kept in ikam is
//! fitted and judged as a hypothesis like any other. A claim on a model
//! fitted on the dataset being run is skipped (it would not be a
//! transfer). `hypotheses.net.layers` gives the loop's nets more than
//! one layer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use ikam_compute::Tensor;
use ikam_compute::hypo::{self, Choose, Config, Data, Decide, Decision, Feature, Finish, Fit, Form, Found, Fx, Hypothesis, Keep, Learned, Pairs, Propose, Rng, Scale};
use ikam_kernel::spec::{self, Fetch, Key, Loader, Origin, Source, Ty, Value};
use ikam_kernel::{Arg, Edge, Error, Id, Kind, MemStore, Node, Object, Repo, Store, Target, TreeEntry, node_key};

const fn key(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    Key { name, ty, default, doc, since: "E810" }
}

const fn key828(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    Key { name, ty, default, doc, since: "E828" }
}

const fn key833(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    Key { name, ty, default, doc, since: "E833" }
}

const fn key835(name: &'static str, ty: Ty, default: &'static str, doc: &'static str) -> Key {
    Key { name, ty, default, doc, since: "E835" }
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
    key("hypotheses.seasonal", Ty::List(&Ty::Int), "[]", "further own lags of the target, in the baseline and every hypothesis (a season)"),
    key("hypotheses.periods", Ty::List(&Ty::Int), "[]", "periods in rows of calendar columns (sine and cosine of each harmonic) in the baseline and every hypothesis, known ahead and never shifted"),
    key("hypotheses.harmonics", Ty::Int, "2", "harmonics per calendar period"),
    key("hypotheses.screen", Ty::Int, "8", "lagged series kept by the screen"),
    key("hypotheses.screen_past", Ty::Int, "0", "own earlier values each candidate is conditioned on before screening (0: none)"),
    key("hypotheses.pairs", Ty::Word(&["none", "all", "square"]), "none", "products of two lagged series screened: none, every pair, or pairs of columns whose square tracks the squared residual"),
    key("hypotheses.pair_keep", Ty::Int, "4", "products kept by the pair screen"),
    key("hypotheses.pair_pre", Ty::Int, "8", "columns kept by the squared screen before pairing"),
    key("hypotheses.choose", Ty::Word(&["best", "simplest"]), "best", "the final champion: lowest validation loss, or fewest parameters not clearly worse (nets and systems also tried as expressions)"),
    key("hypotheses.finish", Ty::Word(&["none", "refine"]), "none", "the final champion as left, or its lags and transforms set by train loss and columns dropped by train BIC"),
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
    key("split.skip", Ty::Int, "0", "rows before the first scored row, at least the reach of every lag (fixes the windows across settings)"),
    key("split.train", Ty::Float, "0.6", "share of rows to fit on"),
    key("split.val", Ty::Float, "0.2", "share of rows the loop judges on; the rest is the sealed test"),
    key("judge.surrogates", Ty::Int, "19", "whole searches rerun on shifted drivers, for the search-corrected p"),
    key("judge.alpha", Ty::Float, "0.05", "level for a discovery"),
    key(
        "judge.statistic",
        Ty::Word(&["val", "cv"]),
        "val",
        "what the search-corrected p compares between the real search and each surrogate search: the champion's validation skill, or its blocked cross-validated skill over the train and validation rows",
    ),
    key("judge.folds", Ty::Int, "5", "blocks of the cross-validated skill, reported whichever statistic is used (0: not computed)"),
    key(
        "judge.wrap",
        Ty::Word(&["anywhere", "test"]),
        "test",
        "where a shifted series wraps: anywhere in 10-90% of rows, or in the sealed rows, which surrogate searches never read",
    ),
    key(
        "judge.reference_lags",
        Ty::Int,
        "0",
        "two standard references to compare on the sealed rows, each a ridge with its penalty picked on the validation rows: every series at lags 1..N, and the target's own lags 1..N alone, both with the calendar columns (0: none)",
    ),
    key("planted.seeds", Ty::Int, "0", "planted datasets to generate (0: load the sources)"),
    key("planted.n", Ty::Int, "1500", "rows per planted dataset"),
    key("planted.phi", Ty::Float, "0.9", "autocorrelation of planted drivers and nulls"),
    key("planted.effect", Ty::Float, "1.0", "scale of every planted effect"),
    key("planted.season", Ty::Int, "0", "period of a cycle shared by target s1 and series n3, which has no other link to s1 (0: neither is planted)"),
    key828("planted.spread", Ty::Float, "0", "target h1 = 0.5 h1@1 + 0.3 x5@1 + exp(spread x6@1) noise: x6 moves h1's spread and not its mean (0: not planted)"),
    key828("decision.kind", Ty::Word(&["error", "quantile", "alarm"]), "error", "what predictions are for: themselves (squared error), a level with over and under costs, or whether to act before an outcome"),
    key828("decision.over", Ty::Float, "1", "a level's cost per unit above the outcome"),
    key828("decision.under", Ty::Float, "1", "a level's cost per unit short of the outcome"),
    key828("decision.act", Ty::Float, "1", "an alarm's cost of acting"),
    key828("decision.miss", Ty::Float, "5", "an alarm's cost of an event met without acting (above decision.act)"),
    key828("decision.level", Ty::Float, "0.9", "an alarm's event: its outcome above this quantile of the outcome's train rows"),
    key828("decision.event", Ty::Word(&["level", "rise"]), "level", "an alarm's outcome: the target, or its rise from its last value"),
    key828("decision.calibrate", Ty::Word(&["train", "val"]), "train", "rows the sealed report sets κ (a level's offset, an alarm's cutoff) and the constant reference on: the fit's, or the validation rows, the latest before the sealed ones (E830)"),
    key828("decision.fit", Ty::Word(&["error", "decision"]), "error", "parameters by least squares with the decision set on train, or by the decision's own smoothed loss"),
    key828("decision.loop", Ty::Word(&["error", "decision"]), "decision", "what the loop keeps, chooses and corrects by: squared error (the champion then used for the decision), or the decision's cost"),
    key828("decision.smooth", Ty::Float, "0.05", "width of the smoothing of a decision fit's kink, in train spreads"),
    key833("decision.halflife", Ty::List(&Ty::Float), "[0]", "half-life in rows weighting every fit, and κ set on the train rows, toward the latest train rows (0: every row alike; κ set again on the validation rows weights them alike); with more than one, the one whose baseline costs least on the validation rows"),
    key828("hypotheses.claims", Ty::List(&Ty::Str), "[]", "stated hypotheses, 'author: target: form: column + column', each fitted and judged beside the loop's champion for its target"),
    key835("hypotheses.net.layers", Ty::Int, "1", "tanh layers in a net the loop starts"),
    key835(
        "models.fit",
        Ty::List(&Ty::Str),
        "[]",
        "models fitted by least squares and stored in the graph before any search, 'name <- dataset: target: form: column + column' (a dataset of the spec, or planted-N), each then usable by a claim as stored.<name>.<frozen|head|tune>",
    ),
    key835("models.train", Ty::Float, "0", "share of a model's dataset's rows it is fitted on (0: split.train plus split.val, every row before the sealed ones)"),
    key835("models.iters", Ty::Int, "100", "Newton-CG steps for a model's fit, when it is a net"),
    key835(
        "claims.l2",
        Ty::List(&Ty::Float),
        "[]",
        "penalties tried for each claim, the one whose fit costs least on the validation rows kept (for a stored model it pulls toward the model as stored); [] is hypotheses.l2",
    ),
    key828("hypotheses.candidates", Ty::Word(&["all", "linked"]), "all", "series the loop may add: every other series, or those linked to the target in the data's graph"),
];

const LOADERS: &[Loader] = &[Loader {
    name: "series-csv",
    doc: "a CSV with a header: one series per numeric column",
    keys: &[
        key("skip", Ty::List(&Ty::Str), "[]", "columns not read"),
        key("every", Ty::Int, "1", "mean of every N rows (1: as is)"),
        key828("links", Ty::List(&Ty::Str), "[]", "links between series, 'a b' each, stored as edges of the series graph"),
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
    let mut sums: BTreeMap<String, [usize; 10]> = BTreeMap::new();
    let datasets: Vec<(String, Data, Vec<String>, Links)> = if seeds > 0 {
        let want = list(&p, "hypotheses.targets");
        (0..seeds)
            .map(|s| {
                let (name, data, targets) = planted(&p, s as u64);
                (name, data, targets.into_iter().filter(|t| want.is_empty() || want.contains(t)).collect(), Links::new())
            })
            .collect()
    } else {
        let c = lock.load(&mut repo, "data", "E810 series", |repo, _, src| load_csv(repo, src))?;
        let Object::Commit(c) = repo.get(&c)? else { return Err(Error::WrongKind(c).into()) };
        let mut out = Vec::new();
        for e in tree(&repo, c.tree)? {
            out.push((e.name.clone(), read_series(&repo, e.id)?, list(&p, "hypotheses.targets"), read_links(&repo, e.id)?));
        }
        out
    };
    let lock_id = lock.id.to_string();
    let (models, model_data) = fit_models(&mut repo, &p, &cfg, &datasets)?;
    for (name, data, targets, links) in datasets {
        let ids = store_series(&mut repo, &data)?;
        for (target, rep) in targets.iter().flat_map(|t| (0..int(&p, "hypotheses.repeats")).map(move |r| (t, r))) {
            let cfg = Config { seed: cfg.seed + rep as u64, ..cfg.clone() };
            let line = run(&mut repo, &name, &data, &ids, &links, &lock_id, target, &cfg, &p, &models, &model_data)?;
            let kind = target.trim_end_matches(char::is_numeric).to_string();
            let s = sums.entry(kind).or_default();
            s[0] += 1;
            for (i, k) in ["naive", "corrected", "test", "both", "driver", "recovered", "exact", "oracle_test", "ceiling"].iter().enumerate() {
                s[i + 1] += line.contains(&format!("\"{k}\":true")) as usize;
            }
            println!("{line}");
        }
    }
    for (kind, s) in sums {
        println!(
            "{{\"summary\":\"{kind}\",\"searches\":{},\"naive\":{},\"corrected\":{},\"test\":{},\"both\":{},\"driver\":{},\"recovered\":{},\"exact\":{},\"oracle_test\":{},\"ceiling\":{}}}",
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7], s[8], s[9]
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
    let layers = int(p, "hypotheses.net.layers").max(1);
    Config {
        forms: list(p, "hypotheses.forms")
            .iter()
            .map(|f| match f.as_str() {
                "expr" => Form::Expr,
                "system" => Form::System,
                _ => Form::Net { hidden, layers },
            })
            .collect(),
        lags: int(p, "hypotheses.lags"),
        own: int(p, "hypotheses.own"),
        own_powers: int(p, "hypotheses.own_powers"),
        seasonal: list(p, "hypotheses.seasonal").iter().map(|v| v.parse::<f64>().expect("seasonal lag") as usize).collect(),
        known: calendar_names(p),
        screen: int(p, "hypotheses.screen"),
        screen_past: int(p, "hypotheses.screen_past"),
        pairs: match word(p, "hypotheses.pairs").as_str() {
            "all" => Pairs::All,
            "square" => Pairs::Square,
            _ => Pairs::None,
        },
        pair_keep: int(p, "hypotheses.pair_keep"),
        pair_pre: int(p, "hypotheses.pair_pre"),
        choose: if word(p, "hypotheses.choose") == "simplest" { Choose::Simplest } else { Choose::Best },
        finish: if word(p, "hypotheses.finish") == "refine" { Finish::Refine } else { Finish::None },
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
        decide: Decide::default(),
        only: None,
    }
}

fn periods(p: &BTreeMap<String, Value>) -> Vec<usize> {
    list(p, "hypotheses.periods").iter().map(|v| v.parse::<f64>().expect("period") as usize).collect()
}

/// Names of the calendar columns: `cal.<period>.<sin|cos><k>`.
fn calendar_names(p: &BTreeMap<String, Value>) -> Vec<String> {
    let h = int(p, "hypotheses.harmonics");
    periods(p)
        .iter()
        .flat_map(|per| (1..=h).flat_map(move |k| ["sin", "cos"].map(|f| format!("cal.{per}.{f}{k}"))))
        .collect()
}

/// The calendar columns by row index (row 0 is phase 0).
fn with_calendar(d: &Data, p: &BTreeMap<String, Value>) -> Data {
    let mut out = d.clone();
    let n = d.values().next().map_or(0, Vec::len);
    let h = int(p, "hypotheses.harmonics");
    for per in periods(p) {
        for k in 1..=h {
            let w = std::f64::consts::TAU * k as f64 / per as f64;
            out.insert(format!("cal.{per}.sin{k}"), (0..n).map(|t| (w * t as f64).sin()).collect());
            out.insert(format!("cal.{per}.cos{k}"), (0..n).map(|t| (w * t as f64).cos()).collect());
        }
    }
    out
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
    let links: Vec<(String, String)> = match src.params.get("links") {
        Some(Value::List(v)) => v
            .iter()
            .filter_map(|x| {
                let t = x.to_string();
                let (a, b) = t.trim_matches('"').split_once(' ')?;
                Some((a.to_string(), b.trim().to_string()))
            })
            .collect(),
        _ => vec![],
    };
    let mut nodes = Vec::new();
    for (name, col) in head.iter().zip(cols) {
        if skip.iter().any(|s| s == name) || col.iter().any(|v| v.is_nan()) {
            continue;
        }
        let vals: Vec<f64> = col.chunks_exact(every).map(|c| c.iter().sum::<f64>() / every as f64).collect();
        let id = repo.put_content(&Tensor::vector(vals).encode())?.id;
        let edges = links.iter().filter(|(a, _)| a == name).map(|(_, b)| Edge { to: node_key(b), label: "link".into() }).collect();
        nodes.push(Node { label: name.to_string(), target: Target::Content(Arg::Whole(id)), edges });
    }
    Ok((Kind::Graph, repo.put_graph(nodes)?))
}

/// Each series' neighbours in the series graph, edges read both ways.
type Links = BTreeMap<String, BTreeSet<String>>;

fn read_links<S: Store>(repo: &Repo<S>, graph: Id) -> Result<Links, Error> {
    let nodes = repo.graph_nodes(&graph)?;
    let by_key: BTreeMap<_, &str> = nodes.iter().map(|n| (node_key(&n.label), n.label.as_str())).collect();
    let mut out = Links::new();
    for n in &nodes {
        for e in &n.edges {
            if let Some(m) = by_key.get(&e.to) {
                out.entry(n.label.clone()).or_default().insert(m.to_string());
                out.entry(m.to_string()).or_default().insert(n.label.clone());
            }
        }
    }
    Ok(out)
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

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

/// A claim's judgement: its costs and skills on the validation and
/// sealed rows, and the sealed comparisons with the champion.
struct Judged {
    val_skill: f64,
    test_skill: f64,
    dm_p: f64,
    value: f64,
    champ_over: f64,
    over_champ: f64,
    val_cost: f64,
    test_cost: Vec<f64>,
}

/// Stored models by name, read back from the graph, and the dataset
/// each was fitted on.
type Models = BTreeMap<String, Arc<Learned>>;

/// The models `models.fit` names (E835), in order, so a later one may
/// use an earlier: each fitted by least squares on its dataset's first
/// `models.train` share of rows after the first usable row (every
/// series standardized by those rows, with the calendar columns) and
/// stored with put_with; then put in the series' own units (the
/// standardization made constants of its graph), stored as a model of
/// its own linked to the fit, committed as `models/<name>`, and read
/// back from its graph.
fn fit_models<S: Store>(
    repo: &mut Repo<S>,
    p: &BTreeMap<String, Value>,
    cfg: &Config,
    datasets: &[(String, Data, Vec<String>, Links)],
) -> Result<(Models, BTreeMap<String, String>), Box<dyn std::error::Error>> {
    let (mut models, mut from) = (Models::new(), BTreeMap::new());
    let share = match num(p, "models.train") {
        s if s > 0.0 => s,
        _ => num(p, "split.train") + num(p, "split.val"),
    };
    for line in list(p, "models.fit") {
        let (name, rest) = line.split_once("<-").ok_or_else(|| Error::Spec(format!("models.fit: {line}")))?;
        let (set, claim) = rest.split_once(':').ok_or_else(|| Error::Spec(format!("models.fit: {line}")))?;
        let (name, set) = (name.trim().to_string(), set.trim().to_string());
        let raw = match set.strip_prefix("planted-").and_then(|n| n.parse::<u64>().ok()) {
            Some(seed) => planted(p, seed).1,
            None => datasets.iter().find(|d| d.0 == set).map(|d| d.1.clone()).ok_or_else(|| Error::Spec(format!("models.fit: no dataset {set}")))?,
        };
        let text = format!("{name}:{claim}");
        let bad = || Error::Spec(format!("models.fit: {line}"));
        let (_, h) = Hypothesis::claim_with(&text, cfg.l2, &cfg.known, &models).ok_or_else(bad)?;
        let n = raw[&h.target].len();
        let start = (cfg.reach() + 1).max(int(p, "split.skip")).max(h.lag_max() + 1);
        let rows = start..start + ((n - start) as f64 * share) as usize;
        let units = scales(&with_calendar(&raw, p), rows.clone());
        let d = standardize(&with_calendar(&raw, p), rows.clone());
        // A model that uses an earlier one reads it in these rows' units.
        let here: Models = models.iter().map(|(k, m)| Ok((k.clone(), Arc::new(m.in_units(&Scale::new(), &units)?)))).collect::<Result<_, Error2>>()?;
        let (_, h) = Hypothesis::claim_with(&text, cfg.l2, &cfg.known, &here).ok_or_else(bad)?;
        let (x, y, _) = h.design(&d, rows.clone());
        let theta = hypo::fit(&h, &x, &y, cfg.seed, int(p, "models.iters"))?;
        let pred = hypo::predict(&h, &theta, &x, &vec![0.0; rows.len()])?;
        let mse = pred.iter().zip(&y.data).map(|(a, b)| (a - b).powi(2)).sum::<f64>() / rows.len() as f64;
        let ids = store_series(repo, &d)?;
        let fitted = hypo::put_with(repo, &h, &theta, &format!("train_mse: {mse}\nrows: {}..{}\n", rows.start, rows.end), &ids, None, None)?;
        let own = Learned::new(&name, &h, &theta, Some(fitted)).in_units(&units, &Scale::new())?.put(repo)?;
        let id = own.id.expect("a put model has an id");
        let tree = repo.put(&Object::tree(vec![TreeEntry { name: "model".into(), kind: Kind::Graph, id }])?)?;
        repo.commit(&format!("models/{name}"), tree, &h.describe())?;
        let m = Learned::get(repo, &id, &name)?;
        eprintln!("model {name} from {set}: {} params, rows {}..{}, train mse {mse:.5}", h.params(), rows.start, rows.end);
        models.insert(name.clone(), Arc::new(m));
        from.insert(name, set);
    }
    Ok((models, from))
}

/// A planted dataset: drivers x1..x6 and nulls n1, n2 are AR(1) with
/// `phi`; a1 = 0.5 a1@1 + 0.25 x1@2, b1 = 0.5 b1@1 + 0.25 x2@1 * x3@1,
/// c1 = c1@1 + 0.2 (c1@1 - c1@1^3) + 0.15 x4@1 (a forced double well),
/// each effect times `planted.effect`, unit noise (0.2 for c1). With
/// `planted.spread` above 0, h1 = 0.5 h1@1 + 0.3 x5@1 (times the effect)
/// + exp(spread x6@1) noise: x6 moves h1's spread, not its mean (E828).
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
    let mut data: Data = d.into_iter().map(|(k, v)| (k.to_string(), v[100..].to_vec())).collect();
    let mut targets = ["a1", "b1", "c1", "n1", "n2"].map(String::from).to_vec();
    let season = int(p, "planted.season");
    if season > 0 {
        // s1 and n3 share a cycle and nothing else: n3 predicts s1 only
        // through the cycle, so a discovery of n3 beyond s1's own
        // seasonal lag is false.
        let mut r = Rng(0xE821 ^ (seed << 20));
        let mut gauss = move || {
            let (u, v) = (r.unit().max(1e-300), r.unit());
            (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
        };
        let (mut s1, mut n3, mut noise) = (vec![0.0; n + 100], vec![0.0; n + 100], 0.0);
        for t in 1..n + 100 {
            let cyc = (std::f64::consts::TAU * t as f64 / season as f64).sin();
            noise = phi * noise + s * gauss();
            n3[t] = cyc + noise;
            s1[t] = 0.5 * s1[t - 1] + cyc + gauss();
        }
        data.insert("s1".into(), s1[100..].to_vec());
        data.insert("n3".into(), n3[100..].to_vec());
        targets.push("s1".into());
    }
    let spread = num(p, "planted.spread");
    if spread > 0.0 {
        // x6 moves h1's spread and not its mean (E828): a fit to the mean
        // has nothing to find in it, a decision about h1's upper
        // quantile or its exceedances does.
        let mut r = Rng(0xE828 ^ (seed << 20));
        let mut gauss = move || {
            let (u, v) = (r.unit().max(1e-300), r.unit());
            (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
        };
        let (x5, x6) = (&data["x5"], &data["x6"]);
        let mut h1 = vec![0.0; n];
        for t in 1..n {
            h1[t] = 0.5 * h1[t - 1] + k * 0.3 * x5[t - 1] + (spread * x6[t - 1]).exp() * gauss();
        }
        data.insert("h1".into(), h1);
        targets.push("h1".into());
    }
    (format!("planted-{seed}"), data, targets)
}

/// The true drivers of each planted target (series, lag); b1's two are
/// one product.
fn truth(target: &str) -> &'static [(&'static str, usize)] {
    match target {
        "a1" => &[("x1", 2)],
        "b1" => &[("x2", 1), ("x3", 1)],
        "c1" => &[("x4", 1)],
        "h1" => &[("x5", 1), ("x6", 1)],
        _ => &[],
    }
}

/// Whether a hypothesis uses every true driver at any lag, in any
/// column (E810's `driver`).
fn uses(h: &hypo::Hypothesis, truth: &[(&str, usize)], exact: bool) -> bool {
    let cols: Vec<(&str, usize)> = h
        .features
        .iter()
        .flat_map(|f| std::iter::once((f.series.as_str(), f.lag)).chain(f.by.iter().map(|b| (b.0.as_str(), b.1))))
        .collect();
    !truth.is_empty() && truth.iter().all(|(s, l)| cols.iter().any(|(cs, cl)| cs == s && (!exact || cl == l)))
}

/// A planted target's true columns beyond its own: each a set of
/// (series, lag) factors, so b1's is one product.
fn true_columns(target: &str) -> Vec<Vec<(&'static str, usize)>> {
    match target {
        "b1" => vec![vec![("x2", 1), ("x3", 1)]],
        t => truth(t).iter().map(|c| vec![*c]).collect(),
    }
}

fn factors(f: &Feature) -> Vec<(&str, usize)> {
    let mut v: Vec<(&str, usize)> =
        std::iter::once((f.series.as_str(), f.lag)).chain(f.by.iter().map(|b| (b.0.as_str(), b.1))).collect();
    v.sort();
    v
}

/// (recovered, exact): every true column is a column of `h` with the
/// same factors at the same lags (any transform), and, for exact, with
/// no transform and no other column beyond the target's own.
fn structure(h: &Hypothesis, target: &str) -> (bool, bool) {
    let want = true_columns(target);
    if want.is_empty() {
        return (false, false);
    }
    let others: Vec<&Feature> = h.features.iter().filter(|f| f.series != target || f.by.is_some()).collect();
    let found = |c: &Vec<(&str, usize)>| {
        let mut c = c.clone();
        c.sort();
        others.iter().find(|f| factors(f) == c).copied()
    };
    let recovered = want.iter().all(|c| found(c).is_some());
    let exact = recovered && others.len() == want.len() && want.iter().all(|c| found(c).is_some_and(|f| f.fx == Fx::Id));
    (recovered, exact)
}

/// The true model of a planted target, its own columns as the loop's
/// starts have them: the yardstick for how much a perfect search could
/// confirm on the sealed rows.
fn oracle(target: &str, cfg: &Config) -> Option<Hypothesis> {
    let form = if target == "c1" { Form::System } else { Form::Expr };
    let mut features: Vec<Feature> = if form == Form::System {
        [Fx::Id, Fx::Square, Fx::Cube][..cfg.own_powers.min(3)].iter().map(|fx| Feature::new(target, 1, *fx)).collect()
    } else {
        (1..=cfg.own).map(|l| Feature::new(target, l, Fx::Id)).collect()
    };
    features.extend(cfg.seasonal.iter().map(|l| Feature::new(target, *l, Fx::Id)));
    features.extend(cfg.known.iter().map(|k| Feature::new(k, 0, Fx::Id)));
    let cols = true_columns(target);
    if cols.is_empty() {
        return None;
    }
    for c in cols {
        let mut f = Feature::new(c[0].0, c[0].1, Fx::Id);
        f.by = c.get(1).map(|(s, l)| (s.to_string(), *l));
        features.push(f);
    }
    Some(Hypothesis { target: target.into(), form, features, l2: cfg.l2, learned: None })
}

/// Each series' mean and spread over `train`.
fn scales(d: &Data, train: std::ops::Range<usize>) -> Scale {
    d.iter()
        .map(|(k, v)| {
            let n = train.len() as f64;
            let m = v[train.clone()].iter().sum::<f64>() / n;
            let sd = (v[train.clone()].iter().map(|x| (x - m).powi(2)).sum::<f64>() / n).sqrt().max(1e-12);
            (k.clone(), (m, sd))
        })
        .collect()
}

/// Every series standardized by its own train rows' mean and spread.
fn standardize(d: &Data, train: std::ops::Range<usize>) -> Data {
    let s = scales(d, train);
    d.iter()
        .map(|(k, v)| {
            let (m, sd) = s[k];
            (k.clone(), v.iter().map(|x| (x - m) / sd).collect())
        })
        .collect()
}

/// Every series but the target turned by a seeded offset in `offsets`,
/// so each keeps its own autocorrelation and loses any link to the
/// target; it jumps once, where it wraps.
fn shifted(d: &Data, target: &str, known: &[String], seed: u64, offsets: std::ops::Range<usize>) -> Data {
    let mut r = Rng(seed);
    d.iter()
        .map(|(k, v)| {
            if k == target || known.contains(k) {
                return (k.clone(), v.clone());
            }
            let n = v.len();
            let o = offsets.start + r.below(offsets.len());
            (k.clone(), (0..n).map(|t| v[(t + o) % n]).collect())
        })
        .collect()
}

/// The decision the spec names, its alarm level the train-row quantile
/// `decision.level` of its outcome: the target, or its rise from its
/// last value (E828, E829).
fn decide(p: &BTreeMap<String, Value>, d: &Data, target: &str, train: std::ops::Range<usize>) -> Decide {
    let fit = if word(p, "decision.fit") == "decision" { Fit::Decision } else { Fit::Error };
    let mut dc = Decide { decision: Decision::Error, fit, smooth: num(p, "decision.smooth"), rise: word(p, "decision.event") == "rise", halflife: 0.0 };
    let outcome = dc.frame(d, target, train.clone(), &vec![0.0; train.len()]).0;
    dc.decision = match word(p, "decision.kind").as_str() {
        "quantile" => Decision::Quantile { over: num(p, "decision.over"), under: num(p, "decision.under") },
        "alarm" => Decision::Alarm {
            act: num(p, "decision.act"),
            miss: num(p, "decision.miss"),
            level: hypo::quantile(&outcome, num(p, "decision.level")),
        },
        _ => Decision::Error,
    };
    dc
}

#[allow(clippy::too_many_arguments)]
fn run<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    raw: &Data,
    ids: &BTreeMap<String, Id>,
    links: &BTreeMap<String, BTreeSet<String>>,
    lock: &str,
    target: &str,
    cfg: &Config,
    p: &BTreeMap<String, Value>,
    models: &Models,
    model_data: &BTreeMap<String, String>,
) -> Result<String, Box<dyn std::error::Error>> {
    let n = raw[target].len();
    let start = (cfg.reach() + 1).max(int(p, "split.skip")).max(int(p, "judge.reference_lags") + 1);
    let tr_end = start + ((n - start) as f64 * num(p, "split.train")) as usize;
    let va_end = tr_end + ((n - start) as f64 * num(p, "split.val")) as usize;
    let (train, val, test) = (start..tr_end, tr_end..va_end, va_end..n);
    let d = standardize(&with_calendar(raw, p), train.clone());
    // The stored models in this data's units (E835).
    let units = scales(&with_calendar(raw, p), train.clone());
    let models: Models = models.iter().map(|(k, m)| Ok((k.clone(), Arc::new(m.in_units(&Scale::new(), &units)?)))).collect::<Result<_, Error2>>()?;
    // The decision every hypothesis serves (E828), and whether the loop
    // itself judges by it or by squared error (the champion is then used
    // for the decision as found: least squares, κ set on train).
    let dc = decide(p, &d, target, train.clone());
    if let Decision::Alarm { act, miss, .. } = dc.decision {
        assert!(miss > act, "decision.miss must exceed decision.act");
    }
    // The half-life (E833): with more than one in the spec, the one whose
    // baseline, fitted for the decision with it, costs least on the
    // validation rows (the sealed rows are not read).
    let lives: Vec<f64> = list(p, "decision.halflife").iter().map(|s| s.parse().expect("decision.halflife")).collect();
    let mut by_life = Vec::new();
    if lives.len() > 1 {
        let bh = hypo::baseline(target, cfg);
        for h in &lives {
            let dh = Decide { halflife: *h, ..dc };
            let (th, k) = hypo::fit_decide(&bh, &d, train.clone(), &dh, 0, cfg.net_iters)?;
            let c = hypo::costs(&bh, &th, k, &d, val.clone(), &dh)?;
            by_life.push((*h, c.iter().sum::<f64>() / c.len() as f64));
        }
    }
    let life = match by_life.iter().min_by(|a, b| a.1.total_cmp(&b.1)) {
        Some(b) => b.0,
        None => lives.first().copied().unwrap_or(0.0),
    };
    let dc = Decide { halflife: life, ..dc };
    let by_loop = word(p, "decision.loop") == "decision";
    assert!(by_loop || dc.fit == Fit::Error, "decision.loop error needs decision.fit error");
    let only = (word(p, "hypotheses.candidates") == "linked")
        .then(|| links.get(target).map(|s| s.iter().cloned().collect()).unwrap_or_default());
    let cfg = &Config { decide: if by_loop { dc } else { Decide { halflife: dc.halflife, ..Decide::default() } }, only, ..cfg.clone() };
    // κ for the sealed report: the loop's (set on train), or set again
    // on the validation rows when the outcome's distribution drifts.
    let cal = if word(p, "decision.calibrate") == "val" { val.clone() } else { train.clone() };
    let recal = cal != train;
    // κ set again on the validation rows weights them alike: the
    // half-life is about the fit's rows, and these are the latest.
    let dc_val = Decide { halflife: 0.0, ..dc };
    let kap = |h: &Hypothesis, theta: &[f64], k: f64| -> Result<f64, Error2> {
        if by_loop && !recal { Ok(k) } else { hypo::kappa_for(h, theta, &d, cal.clone(), if recal { &dc_val } else { &dc }) }
    };
    let t0 = Instant::now();
    let found = hypo::search(&d, target, train.clone(), val.clone(), cfg)?;
    let search_s = t0.elapsed().as_secs_f64();
    let real = found.champion().val_skill;
    // The cross-validated statistic: the champion's structure and the
    // baseline's refitted on blocks of the train and validation rows,
    // the same on every surrogate search.
    let folds = int(p, "judge.folds");
    let cv = |f: &hypo::Found, d: &Data| -> Result<f64, Error2> {
        if folds == 0 {
            return Ok(f64::NAN);
        }
        hypo::cv_skill_decide(&f.champion().hyp, &f.baseline.0, d, train.start..val.end, folds, cfg.reach(), cfg.net_iters, &cfg.decide)
    };
    let real_cv = cv(&found, &d)?;
    let m = int(p, "judge.surrogates");
    let mut nulls = Vec::with_capacity(m);
    let mut null_cv = Vec::with_capacity(m);
    // A series wraps at row n - offset: anywhere, or inside the test rows.
    let offsets = if word(p, "judge.wrap") == "test" { test.len() / 2..test.len() } else { n / 10..n * 9 / 10 };
    for k in 0..m {
        let s = shifted(&d, target, &cfg.known, 0x5u64 ^ ((k as u64 + 1) << 32), offsets.clone());
        let fs = hypo::search(&s, target, train.clone(), val.clone(), cfg)?;
        nulls.push(fs.champion().val_skill);
        null_cv.push(cv(&fs, &s)?);
    }
    let p_val = (1 + nulls.iter().filter(|v| **v >= real).count()) as f64 / (m + 1) as f64;
    let p_cv = (1 + null_cv.iter().filter(|v| **v >= real_cv).count()) as f64 / (m + 1) as f64;
    let p_corr = if word(p, "judge.statistic") == "cv" { p_cv } else { p_val };
    // The sealed check, which the loop never reads: the decision's cost
    // on the test rows against the baseline's, and against the best
    // constant action and perfect foresight (relative value).
    let (bh, bt) = &found.baseline;
    let base_k = kap(bh, bt, found.baseline_kappa)?;
    let base_cost = hypo::costs(bh, bt, base_k, &d, test.clone(), &dc)?;
    let base_val = hypo::costs(bh, bt, base_k, &d, val.clone(), &dc)?;
    let clim = hypo::constant_costs(&d, target, cal.clone(), test.clone(), if recal { &dc_val } else { &dc });
    let perfect = hypo::perfect_costs(&d, target, test.clone(), &dc);
    let sealed = |h: &Hypothesis, theta: &[f64], k: f64| -> Result<(f64, f64, Vec<f64>), Error2> {
        let c = hypo::costs(h, theta, k, &d, test.clone(), &dc)?;
        Ok((hypo::skill(&c, &base_cost), hypo::dm(&c, &base_cost).1, c))
    };
    let ch = found.champion();
    let ch_k = kap(&ch.hyp, &ch.theta, ch.kappa)?;
    let (test_skill, dm_p, ch_cost) = sealed(&ch.hyp, &ch.theta, ch_k)?;
    let mut rounds = Vec::new();
    for i in &found.champions {
        let t = &found.trials[*i];
        rounds.push(format!("[{:.5},{:.5}]", t.val_skill, sealed(&t.hyp, &t.theta, kap(&t.hyp, &t.theta, t.kappa)?)?.0));
    }
    let rounds = format!("[{}]", rounds.join(","));
    let refs = reference(&d, &ch_cost, target, cfg, &dc, int(p, "judge.reference_lags"), train.clone(), val.clone(), test.clone(), recal.then(|| cal.clone()))?;
    // Stated claims (a person's or an agent's), fitted and judged as the
    // loop's champion is, on the same rows (E828).
    let mut claims = Vec::new();
    let mut l2s: Vec<f64> = list(p, "claims.l2").iter().map(|s| s.parse().expect("claims.l2")).collect();
    if l2s.is_empty() {
        l2s.push(cfg.l2);
    }
    for text in list(p, "hypotheses.claims") {
        let Some((by, h)) = Hypothesis::claim_with(&text, cfg.l2, &cfg.known, &models) else {
            eprintln!("claim not read: {text}");
            continue;
        };
        if h.target != target {
            continue;
        }
        if h.learned.as_ref().is_some_and(|m| model_data.get(&m.name).is_some_and(|s| s == name)) {
            continue;
        }
        let reads = |s: &str| d.contains_key(s);
        if !h.features.iter().all(|f| reads(&f.series) && f.by.as_ref().is_none_or(|b| reads(&b.0))) || h.lag_max() >= start {
            eprintln!("claim reads a series or lag the data do not have: {text}");
            continue;
        }
        // The penalty whose fit costs least on the validation rows (E835).
        let mut best: Option<(Hypothesis, Vec<f64>, f64, Vec<f64>)> = None;
        for l2 in &l2s {
            let h = Hypothesis { l2: *l2, ..h.clone() };
            let (theta, k) = hypo::fit_decide(&h, &d, train.clone(), &dc, cfg.seed, cfg.net_iters)?;
            let k = if recal { kap(&h, &theta, k)? } else { k };
            let vc = hypo::costs(&h, &theta, k, &d, val.clone(), &dc)?;
            if best.as_ref().is_none_or(|b| mean(&vc) < mean(&b.3)) {
                best = Some((h, theta, k, vc));
            }
        }
        let (h, theta, k, vc) = best.expect("at least one penalty");
        let (ts, tp, tc) = sealed(&h, &theta, k)?;
        let judged = Judged {
            val_skill: hypo::skill(&vc, &base_val),
            test_skill: ts,
            dm_p: tp,
            value: hypo::value(&tc, &clim, &perfect),
            champ_over: hypo::dm(&ch_cost, &tc).1,
            over_champ: hypo::dm(&tc, &ch_cost).1,
            val_cost: mean(&vc),
            test_cost: tc,
        };
        claims.push((by, h, theta, k, judged));
    }
    // Stored with what makes each judgeable from the graph alone when
    // there is a decision or a claim: the judged series (standardized,
    // with the calendar columns), the decision graph, rule, κ, outcome
    // and author.
    let judged = dc.decision != Decision::Error || !claims.is_empty();
    let view = if judged { store_series(repo, &d)? } else { ids.clone() };
    let author = format!("loop spec {lock}");
    let kappas: Vec<f64> = found.trials.iter().map(|t| kap(&t.hyp, &t.theta, t.kappa)).collect::<Result<_, _>>()?;
    let extra = judged.then_some((&dc, author.as_str(), kappas.as_slice()));
    let (stored_bytes, alone, stored) = store(repo, name, target, cfg.seed, &found, &view, extra)?;
    let rejudged = if judged {
        let ci = *found.champions.last().unwrap();
        hypo::rejudge(repo, &stored[ci], test.clone())? == ch_cost
    } else {
        false
    };
    let mut claim_json = Vec::new();
    for (i, (by, h, theta, k, j)) in claims.iter().enumerate() {
        let e = hypo::Extra { decide: &dc, kappa: *k, by };
        let id = hypo::put_with(repo, h, theta, &format!("val_skill: {}\n", j.val_skill), &view, None, Some(&e))?;
        let tree = repo.put(&Object::tree(vec![TreeEntry { name: "hypothesis".into(), kind: Kind::Graph, id }])?)?;
        repo.commit(&format!("claims/{name}/{target}/{}/{i}", cfg.seed), tree, &h.describe())?;
        // Judged again from its stored graph alone (a stored model read
        // back through its `learned` node).
        let again = hypo::rejudge(repo, &id, test.clone())? == j.test_cost;
        let model = h.learned.as_ref().map_or(String::new(), |m| format!(",\"model\":\"{}\"", m.name));
        claim_json.push(format!(
            "{{\"by\":\"{by}\",\"form\":\"{}\"{model},\"columns\":\"{}\",\"params\":{},\"l2\":{},\"val_cost\":{:.5},\"test_cost\":{:.5},\"val_skill\":{:.5},\"test_skill\":{:.5},\"dm_p\":{:.4},\"value\":{:.5},\"champ_over_claim_p\":{:.4},\"claim_over_champ_p\":{:.4},\"rejudged\":{again}}}",
            h.form.name(),
            h.features.iter().map(Feature::to_string).collect::<Vec<_>>().join(" + "),
            h.params(),
            h.l2,
            j.val_cost,
            mean(&j.test_cost),
            j.val_skill,
            j.test_skill,
            j.dm_p,
            j.value,
            j.champ_over,
            j.over_champ,
        ));
    }
    let alpha = num(p, "judge.alpha");
    let driver = uses(&ch.hyp, truth(target), false);
    let (recovered, exact) = structure(&ch.hyp, target);
    // How far the data single out the truth at all: the true model's lags,
    // transforms and columns set by the same train-loss refine; exact if
    // the truth survives it.
    let ceiling = match oracle(target, cfg) {
        Some(h) => structure(&hypo::refine(&h, &d, train.clone(), cfg)?, target).1,
        None => false,
    };
    let (oracle_skill, oracle_p, oracle_value) = match oracle(target, cfg) {
        Some(h) => {
            let (theta, k) = hypo::fit_decide(&h, &d, train.clone(), &dc, 0, cfg.net_iters)?;
            let k = if recal { kap(&h, &theta, k)? } else { k };
            let (s, pv, c) = sealed(&h, &theta, k)?;
            (s, pv, hypo::value(&c, &clim, &perfect))
        }
        None => (f64::NAN, f64::NAN, f64::NAN),
    };
    let found_true: Vec<&str> =
        truth(target).iter().filter(|(s, _)| uses(&ch.hyp, &[(s, 0)], false)).map(|(s, _)| *s).collect();
    let mut nulls_sorted = nulls.clone();
    nulls_sorted.sort_by(f64::total_cmp);
    // With κ set on train, the same champion and baseline with κ set on
    // the validation rows as well (E833: the search and the corrected p
    // do not depend on it, so one run reports both).
    let val_cal = if !recal && dc.decision != Decision::Error {
        let bk = hypo::kappa_for(bh, bt, &d, val.clone(), &dc_val)?;
        let bc = hypo::costs(bh, bt, bk, &d, test.clone(), &dc)?;
        let ck = hypo::kappa_for(&ch.hyp, &ch.theta, &d, val.clone(), &dc_val)?;
        let cc = hypo::costs(&ch.hyp, &ch.theta, ck, &d, test.clone(), &dc)?;
        let r = reference(&d, &cc, target, cfg, &dc, int(p, "judge.reference_lags"), train.clone(), val.clone(), test.clone(), Some(val.clone()))?;
        format!(
            ",\"val_cal\":{{\"kappa\":{ck:.5},\"base_kappa\":{bk:.5},\"test_cost\":{:.5},\"base_cost\":{:.5},\"test_skill\":{:.5},\"dm_p\":{:.4},\"own_ref_test_skill\":{:.5},\"ref_test_skill\":{:.5},\"champ_over_own_ref_p\":{:.4},\"own_ref_over_champ_p\":{:.4}}}",
            mean(&cc),
            mean(&bc),
            hypo::skill(&cc, &bc),
            hypo::dm(&cc, &bc).1,
            r.own.skill,
            r.all.skill,
            r.own.champ_over,
            r.own.over_champ,
        )
    } else {
        String::new()
    };
    let life_val = by_life.iter().map(|(h, c)| format!("{h}:{c:.5}")).collect::<Vec<_>>().join(" ");
    Ok(format!(
        "{{\"data\":\"{name}\",\"target\":\"{target}\",\"seed\":{},\"rows\":[{},{},{}],\"champion\":\"{}\",\"form\":\"{}\",\
         \"decision\":\"{}\",\"fit\":\"{}\",\"loop\":\"{}\",\"kappa\":{ch_k:.5},\"test_cost\":{:.5},\"base_cost\":{:.5},\"clim_cost\":{:.5},\"perfect_cost\":{:.5},\"value\":{:.5},\"value_base\":{:.5},\"oracle_value\":{:.5},\"true_found\":\"{}\",\"rejudged\":{rejudged},\
         \"val_skill\":{real:.5},\"test_skill\":{test_skill:.5},\"dm_p\":{dm_p:.4},\"p_corrected\":{p_corr:.4},\"p_val\":{p_val:.4},\"p_cv\":{p_cv:.4},\"cv_skill\":{real_cv:.5},\"null_cv_max\":{:.5},\
         \"null_val_skill_median\":{:.5},\"null_val_skill_max\":{:.5},\"trials\":{},\"kept\":{},\
         \"naive\":{},\"corrected\":{},\"test\":{},\"both\":{},\"driver\":{driver},\"recovered\":{recovered},\"exact\":{exact},\
         \"oracle_test_skill\":{:.5},\"oracle_dm_p\":{:.4},\"oracle_test\":{},\"ceiling\":{ceiling},\"pool\":\"{}\",\
         \"rounds_val_test\":{rounds},\"ref_test_skill\":{:.5},\"champ_skill_plain\":{:.5},\"ref_skill_plain\":{:.5},\"ref_cols\":{},\"champ_over_ref_p\":{:.4},\"ref_over_champ_p\":{:.4},\
         \"own_ref_test_skill\":{:.5},\"own_ref_skill_plain\":{:.5},\"own_ref_cols\":{},\"champ_over_own_ref_p\":{:.4},\"own_ref_over_champ_p\":{:.4},\"champ_cols\":{},\"champ_edit\":\"{}\",\"refined\":\"{}\",\"claims\":[{}],\"stored_bytes\":{stored_bytes},\"alone_bytes\":{alone},\"search_s\":{search_s:.2},\"halflife\":{life},\"halflife_val\":\"{life_val}\"{val_cal}}}",
        cfg.seed,
        train.len(),
        val.len(),
        test.len(),
        ch.hyp.features.iter().map(Feature::to_string).collect::<Vec<_>>().join(" + "),
        ch.hyp.form.name(),
        dc.decision.name(),
        if dc.fit == Fit::Decision { "decision" } else { "error" },
        if by_loop { "decision" } else { "error" },
        mean(&ch_cost),
        mean(&base_cost),
        mean(&clim),
        mean(&perfect),
        hypo::value(&ch_cost, &clim, &perfect),
        hypo::value(&ch_cost, &base_cost, &perfect),
        if oracle_value.is_nan() { 0.0 } else { oracle_value },
        found_true.join(" "),
        null_cv.iter().copied().fold(f64::NAN, f64::max),
        nulls_sorted.get(m / 2).copied().unwrap_or(f64::NAN),
        nulls_sorted.last().copied().unwrap_or(f64::NAN),
        found.trials.len(),
        found.trials.iter().filter(|t| t.kept).count(),
        real > 0.0,
        p_corr <= alpha,
        dm_p <= alpha && test_skill > 0.0,
        p_corr <= alpha && dm_p <= alpha && test_skill > 0.0,
        if oracle_skill.is_nan() { 0.0 } else { oracle_skill },
        if oracle_p.is_nan() { 1.0 } else { oracle_p },
        oracle_p <= alpha && oracle_skill > 0.0,
        found.pool.iter().map(Feature::to_string).collect::<Vec<_>>().join(" "),
        refs.all.skill,
        refs.champ_plain,
        refs.all.plain,
        refs.all.cols,
        refs.all.champ_over,
        refs.all.over_champ,
        refs.own.skill,
        refs.own.plain,
        refs.own.cols,
        refs.own.champ_over,
        refs.own.over_champ,
        ch.hyp.features.len(),
        ch.edit,
        found
            .trials
            .iter()
            .filter(|t| t.edit == "refine")
            .map(|t| format!("{} kept={}", t.hyp.features.iter().map(Feature::to_string).collect::<Vec<_>>().join(" + "), t.kept))
            .collect::<Vec<_>>()
            .join("; "),
        claim_json.join(","),
    ))
}

type Error2 = ikam_compute::Error;

/// Two references on the sealed rows, each a ridge regression fitted on
/// train with its penalty picked on validation from a fixed grid: every
/// series (the target included) at lags `1..=lags`, the standard
/// autoregression with exogenous inputs; and the target's own lags
/// `1..=lags` alone, the same history with no other series. Each is
/// fitted and judged for the decision as the champion is. Skills are
/// against the loop's baseline and against the plain own-lag yardstick
/// (`own` lags only, whatever the baseline holds, so settings compare);
/// p values are one-sided Diebold-Mariano. With `lags` 0 only the
/// champion's yardstick skill is set.
struct Refs {
    champ_plain: f64,
    all: Ref,
    own: Ref,
}

#[derive(Clone, Copy)]
struct Ref {
    skill: f64,
    plain: f64,
    cols: usize,
    champ_over: f64,
    over_champ: f64,
}

#[allow(clippy::too_many_arguments)]
fn reference(
    d: &Data,
    cl: &[f64],
    target: &str,
    cfg: &Config,
    dc: &Decide,
    lags: usize,
    train: std::ops::Range<usize>,
    val: std::ops::Range<usize>,
    test: std::ops::Range<usize>,
    cal: Option<std::ops::Range<usize>>,
) -> Result<Refs, Error2> {
    let fitted = |h: &Hypothesis, rows: std::ops::Range<usize>| -> Result<(Vec<f64>, Vec<f64>), Error2> {
        let (theta, k) = hypo::fit_decide(h, d, train.clone(), dc, 0, cfg.net_iters)?;
        let k = match &cal {
            Some(c) => hypo::kappa_for(h, &theta, d, c.clone(), &Decide { halflife: 0.0, ..*dc })?,
            None => k,
        };
        Ok((hypo::costs(h, &theta, k, d, rows, dc)?, hypo::costs(h, &theta, k, d, test.clone(), dc)?))
    };
    let plain = Hypothesis {
        target: target.into(),
        form: Form::Expr,
        features: (1..=cfg.own).map(|l| Feature::new(target, l, Fx::Id)).collect(),
        l2: cfg.l2,
        learned: None,
    };
    let plain_loss = fitted(&plain, test.clone())?.1;
    let champ_plain = hypo::skill(cl, &plain_loss);
    let nan = Ref { skill: f64::NAN, plain: f64::NAN, cols: 0, champ_over: f64::NAN, over_champ: f64::NAN };
    if lags == 0 {
        return Ok(Refs { champ_plain, all: nan, own: nan });
    }
    let base = {
        let b = hypo::baseline(target, cfg);
        fitted(&b, test.clone())?.1
    };
    let known = cfg.known.iter().map(|k| Feature::new(k, 0, Fx::Id));
    let ridge = |features: Vec<Feature>| -> Result<Ref, Error2> {
        let mut best: Option<(f64, Vec<f64>, usize)> = None;
        for l2 in [1e-4, 1e-3, 1e-2, 1e-1, 1.0] {
            let h = Hypothesis { target: target.into(), form: Form::Expr, features: features.clone(), l2, learned: None };
            let (v, t) = fitted(&h, val.clone())?;
            let loss: f64 = v.iter().sum();
            if best.as_ref().is_none_or(|b| loss < b.0) {
                best = Some((loss, t, h.features.len()));
            }
        }
        let (_, rl, cols) = best.unwrap();
        Ok(Ref {
            skill: hypo::skill(&rl, &base),
            plain: hypo::skill(&rl, &plain_loss),
            cols,
            champ_over: hypo::dm(cl, &rl).1,
            over_champ: hypo::dm(&rl, cl).1,
        })
    };
    let all = ridge(
        d.keys()
            .filter(|s| !cfg.known.contains(s))
            .flat_map(|s| (1..=lags).map(move |l| Feature::new(s, l, Fx::Id)))
            .chain(known.clone())
            .collect(),
    )?;
    let own = ridge((1..=lags).map(|l| Feature::new(target, l, Fx::Id)).chain(known).collect())?;
    Ok(Refs { champ_plain, all, own })
}

/// Every trial as a hypothesis graph (parent edges to the trial it was
/// edited from) and the kept champions as versions on
/// `hypotheses/<data>/<target>/<seed>`, one lineage per search. With
/// `extra` (the decision, the author, each trial's κ) each graph also
/// holds what judges it (E828). Returns the bytes the trials added to the
/// store, their bytes stored one per store (no sharing), and each
/// trial's graph.
#[allow(clippy::type_complexity)]
fn store<S: Store>(
    repo: &mut Repo<S>,
    name: &str,
    target: &str,
    seed: u64,
    f: &Found,
    ids: &BTreeMap<String, Id>,
    extra: Option<(&Decide, &str, &[f64])>,
) -> Result<(usize, usize, Vec<Id>), Error2> {
    let before = bytes(repo);
    let mut stored: Vec<Id> = Vec::with_capacity(f.trials.len());
    let mut alone = 0;
    for (i, t) in f.trials.iter().enumerate() {
        let score = format!("val_skill: {}\nedit: {}\nround: {}\nkept: {}\n", t.val_skill, t.edit, t.round, t.kept);
        let parent = t.parent.map(|i| stored[i]);
        let e = extra.map(|(decide, by, k)| hypo::Extra { decide, kappa: k[i], by });
        stored.push(hypo::put_with(repo, &t.hyp, &t.theta, &score, ids, parent, e.as_ref())?);
        let mut solo = Repo::new(MemStore::default());
        hypo::put_with(&mut solo, &t.hyp, &t.theta, &score, &BTreeMap::new(), None, e.as_ref())?;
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
    Ok((bytes(repo) - before, alone, stored))
}

fn bytes<S: Store>(r: &Repo<S>) -> usize {
    let s = r.store();
    s.ids().unwrap().iter().map(|i| s.stored_len(i).unwrap()).sum()
}
