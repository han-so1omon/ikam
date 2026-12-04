//! A mixed graph as one computation (E623).
//!
//! E620 reads a graph as parts, each of a kind; E621 gives every edge a
//! relation, and the studio spec says what a relation means for computing
//! (`studio.semantics.bind` and `watch`). This lowers a graph, whatever
//! mix of types it holds, to one computation graph and runs it:
//!
//! - each part is a step: a chain part (`write: render`) is drawn; a net
//!   part (`check: net` or `net_graph`) fires its pure transitions from
//!   its initial marking, the first enabled by name each time, until none
//!   is enabled, threading the marking through every firing; nodes in no
//!   part (or in a part of another kind) are values, a step per folder;
//! - a `bind` link from a node of one step to a node of another makes the
//!   second an input of the first: the steps run in that order, and the
//!   value flows along the link (a chain that reads a net's place reads
//!   the place's tokens as a `token,count` table, not its stored text);
//! - a `watch` link orders nothing: when what it points at comes out
//!   different from the last run, its source is marked stale.
//!
//! In the monadic sense, every step is a function from the values it
//! binds to its own values and a list of effects, and the steps are
//! composed along the bind links. Effects are data, in the order the
//! steps ran: `fired` (a transition and how often), `waits` (an enabled
//! transition the flow does not fire: a command's, an agent's or the
//! owner's), `drew` (a chain's work), `stale`, `failed`, and `skipped` (a
//! step after one that failed: a failure stops only what binds to it).
//! A step's inputs are hashed into its key; a step whose key is the one it
//! ran with last is kept (its values stand, its effects are not repeated),
//! and a chain whose key changed is drawn again from its last drawing, so
//! only what changed in it runs.
//!
//! Off by default (`studio.flow.on`): `GET flow?path=G` answers with the
//! plan, and runs it only when the project's spec turns it on.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use ikam_kernel::artifacts::{self, Drawn};
use ikam_kernel::net::{self, Marking, Net};
use ikam_kernel::spec::Value;
use ikam_kernel::{Arg, Id, Node, Target};

use crate::graphed::{self, Answer, Index};
use crate::http::Request;
use crate::json::Json;
use crate::live::Live;
use crate::studio::{obj, s};
use crate::studiospec::{GraphKind, Part, Registry, flag, num};

/// Where the flow is configured in a studio spec.
pub const LEAD: &str = "studio.flow.";

/// At most this many effects in an answer.
const SHOWN: usize = 500;

/// At most this many values shown in an answer.
const CAME: usize = 60;

/// `studio.flow.*`.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    /// Run the flow when asked for it (else only lower it).
    pub on: bool,
    /// A net part that fires this many times without settling fails.
    pub fires: usize,
    /// Keep each graph's last run, so the next runs only what changed.
    pub memo: bool,
}

impl Default for Spec {
    fn default() -> Spec {
        Spec {
            on: false,
            fires: 10_000,
            memo: true,
        }
    }
}

pub fn load(all: &BTreeMap<String, Value>) -> Result<Spec, String> {
    let mut out = Spec::default();
    for (k, v) in all
        .range(LEAD.to_string()..)
        .take_while(|(k, _)| k.starts_with(LEAD))
    {
        match &k[LEAD.len()..] {
            "on" => out.on = flag(k, v)?,
            "memo" => out.memo = flag(k, v)?,
            "fires" => {
                let n = num(k, v)?;
                if n < 1.0 || n.fract() != 0.0 {
                    return Err(format!("{k}: a count of at least 1"));
                }
                out.fires = n as usize;
            }
            f => return Err(format!("{LEAD}{f}: not one of on, fires, memo")),
        }
    }
    Ok(out)
}

/// What a step does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Does {
    Draw,
    Fire,
    Value,
}

impl Does {
    fn of(kind: &GraphKind) -> Does {
        if kind.write == "render" {
            Does::Draw
        } else if matches!(kind.check.as_str(), "net" | "net_graph") {
            Does::Fire
        } else {
            Does::Value
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Does::Draw => "draw",
            Does::Fire => "fire",
            Does::Value => "value",
        }
    }
}

/// One step of the computation: a part, or a folder of nodes in none.
#[derive(Clone, Debug)]
pub struct Step {
    /// The part's folder ("" for the whole graph or its top level).
    pub name: String,
    pub does: Does,
    /// The part's kind, for a part.
    pub kind: Option<usize>,
    /// Its nodes' labels, in order.
    pub nodes: Vec<String>,
    /// The steps whose values it binds.
    pub binds: BTreeSet<usize>,
    /// The nodes of other steps it binds, in order.
    pub inputs: BTreeSet<String>,
}

/// A graph lowered: its steps in the order they run.
#[derive(Clone, Debug)]
pub struct Plan {
    pub steps: Vec<Step>,
    pub order: Vec<usize>,
    /// Steps on a cycle of binds, which cannot run.
    pub cycle: Vec<usize>,
    /// Each watch: the node that rests on another, that node, and the
    /// relation.
    pub watches: Vec<(String, String, String)>,
}

fn folder(label: &str) -> String {
    label
        .find('/')
        .map_or(String::new(), |i| label[..=i].to_string())
}

/// Lower the graph `ix`, read as `parts`, to steps.
pub fn lower(reg: &Registry, parts: &[Part], ix: &Index) -> Plan {
    let mut steps: Vec<Step> = Vec::new();
    let mut named: HashMap<String, usize> = HashMap::new();
    let mut step_of: HashMap<&str, usize> = HashMap::with_capacity(ix.len());
    for label in ix.labels() {
        let (name, does, kind) = match graphed::part_of(parts, label) {
            Some(p) => (p.prefix.clone(), Does::of(&reg.kinds[p.kind]), Some(p.kind)),
            None => (folder(label), Does::Value, None),
        };
        let i = *named.entry(name.clone()).or_insert_with(|| {
            steps.push(Step {
                name,
                does,
                kind,
                nodes: Vec::new(),
                binds: BTreeSet::new(),
                inputs: BTreeSet::new(),
            });
            steps.len() - 1
        });
        steps[i].nodes.push(label.to_string());
        step_of.insert(label, i);
    }
    let mut watches = Vec::new();
    for label in ix.labels() {
        let Some(n) = ix.get(label) else { continue };
        let me = step_of[label];
        let kind = graphed::read_as(reg, parts, label).0;
        for e in &n.edges {
            let Some(to) = ix.label_of(&e.to) else {
                continue;
            };
            let rel = kind.relation(&e.label);
            match reg.semantics.flow(&rel) {
                "bind" => {
                    let them = step_of[to];
                    if them != me {
                        steps[me].binds.insert(them);
                        steps[me].inputs.insert(to.to_string());
                    }
                }
                "watch" => watches.push((label.to_string(), to.to_string(), rel)),
                _ => {}
            }
        }
    }
    // Kahn's order: a step runs once every step it binds has; among the
    // steps ready, the first by label.
    let mut waiting: Vec<usize> = steps.iter().map(|s| s.binds.len()).collect();
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); steps.len()];
    for (i, s) in steps.iter().enumerate() {
        for &b in &s.binds {
            users[b].push(i);
        }
    }
    let mut ready: BTreeSet<usize> = (0..steps.len()).filter(|&i| waiting[i] == 0).collect();
    let mut order = Vec::with_capacity(steps.len());
    while let Some(i) = ready.pop_first() {
        order.push(i);
        for &u in &users[i] {
            waiting[u] -= 1;
            if waiting[u] == 0 {
                ready.insert(u);
            }
        }
    }
    let cycle = (0..steps.len()).filter(|&i| waiting[i] > 0).collect();
    Plan {
        steps,
        order,
        cycle,
        watches,
    }
}

/// What running a step did, as data.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Drew {
        step: String,
        ran: usize,
        reused: usize,
        moved: usize,
    },
    Fired {
        step: String,
        transition: String,
        times: u64,
    },
    Waits {
        step: String,
        transition: String,
        who: &'static str,
    },
    Stale {
        node: String,
        on: String,
        rel: String,
    },
    Failed {
        step: String,
        why: String,
    },
    Skipped {
        step: String,
        after: String,
    },
}

impl Effect {
    pub fn json(&self) -> Json {
        let n = |x: usize| Json::Num(x as f64);
        match self {
            Effect::Drew {
                step,
                ran,
                reused,
                moved,
            } => obj(vec![
                ("effect", s("drew")),
                ("step", s(step)),
                ("ran", n(*ran)),
                ("reused", n(*reused)),
                ("moved", n(*moved)),
            ]),
            Effect::Fired {
                step,
                transition,
                times,
            } => obj(vec![
                ("effect", s("fired")),
                ("step", s(step)),
                ("transition", s(transition)),
                ("times", Json::Num(*times as f64)),
            ]),
            Effect::Waits {
                step,
                transition,
                who,
            } => obj(vec![
                ("effect", s("waits")),
                ("step", s(step)),
                ("transition", s(transition)),
                ("who", s(who)),
            ]),
            Effect::Stale { node, on, rel } => obj(vec![
                ("effect", s("stale")),
                ("node", s(node)),
                ("on", s(on)),
                ("rel", s(rel)),
            ]),
            Effect::Failed { step, why } => obj(vec![
                ("effect", s("failed")),
                ("step", s(step)),
                ("why", s(why)),
            ]),
            Effect::Skipped { step, after } => obj(vec![
                ("effect", s("skipped")),
                ("step", s(step)),
                ("after", s(after)),
            ]),
        }
    }
}

/// A step as it last ran: the key of its inputs, its nodes' values, for
/// a chain its drawing, and the transitions it left waiting (still
/// waiting while it is kept, so said again each run).
#[derive(Clone, Debug)]
struct Done {
    key: Id,
    values: Vec<(String, Id)>,
    drawn: Option<Drawn>,
    waits: Vec<Effect>,
}

/// A step as it last ran, with what says whether it must run again: what
/// it did, how many nodes it had and the values it bound.
#[derive(Clone, Debug)]
struct Held {
    does: Does,
    nodes: usize,
    inputs: Id,
    done: Done,
}

/// A graph's last run: the graph and the spec it ran on, each step as it
/// ran, and every node's value.
#[derive(Clone, Debug, Default)]
pub struct Memo {
    root: Option<Id>,
    reg: Option<Registry>,
    done: HashMap<String, Held>,
    values: HashMap<String, Id>,
}

/// How one step went.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub name: String,
    pub does: Does,
    /// `ran`, `kept` (its key unchanged), `failed` or `skipped`.
    pub how: &'static str,
    pub ms: f64,
}

/// A run: every step's outcome in order, the effects, and its time.
#[derive(Clone, Debug)]
pub struct Ran {
    pub steps: Vec<Outcome>,
    pub effects: Vec<Effect>,
    pub ms: f64,
}

impl Ran {
    pub fn count(&self, how: &str) -> usize {
        self.steps.iter().filter(|o| o.how == how).count()
    }
}

/// A node's value as data: the content it names (or its bytes' id).
fn value_of(t: &Target) -> Id {
    match t {
        Target::Content(Arg::Whole(id) | Arg::Graph(id)) | Target::Object(id) => *id,
        Target::Inline(b) => Id::of_content(b),
        Target::Content(Arg::Range { id, start, len }) => {
            Id::of_content(format!("{} {start} {len}", id.to_hex()).as_bytes())
        }
        Target::None => Id::of_content(b""),
    }
}

/// Fire `net`'s pure transitions from `m`, the first enabled by name each
/// time, until none is: the marking it settles in and how often each
/// fired.
fn settle(
    net: &Net,
    mut m: Marking,
    max: usize,
) -> Result<(Marking, BTreeMap<String, u64>), String> {
    let mut pure: Vec<_> = net
        .transitions
        .iter()
        .filter(|t| t.kind == net::Kind::Pure && !net.binds_color(t))
        .collect();
    pure.sort_by(|a, b| a.name.cmp(&b.name));
    let mut fired = BTreeMap::new();
    for _ in 0..max {
        let Some(t) = pure.iter().find(|t| net.is_enabled(&m, t, None)) else {
            return Ok((m, fired));
        };
        m = net.fire(&m, t, None).expect("an enabled transition fires");
        *fired.entry(t.name.clone()).or_default() += 1;
    }
    if pure.iter().any(|t| net.is_enabled(&m, t, None)) {
        return Err(format!(
            "still firing after {max} firings (studio.flow.fires)"
        ));
    }
    Ok((m, fired))
}

/// The tokens at `place` in `m`, as a table.
fn tokens(m: &Marking, place: &str) -> Vec<u8> {
    let mut out = b"token,count\n".to_vec();
    for (t, c) in m.get(place).into_iter().flatten() {
        out.extend_from_slice(format!("{t},{c}\n").as_bytes());
    }
    out
}

/// A net part's nodes (labels relative to the part) read as a net, as
/// its kind checks one.
fn net_of(l: &mut Live, kind: &GraphKind, nodes: Vec<Node>) -> Result<Net, String> {
    match kind.check.as_str() {
        "net_graph" => l.repo.net_at_nodes(nodes),
        _ => l.repo.net_fragments_of(nodes),
    }
    .map_err(|e| format!("does not read as a net ({e})"))
}

/// What each of `rels` (labels in a net part of `kind`) comes to at the
/// marking `m`, after `fired`: a place its tokens as a table, a
/// transition how often it fired, anything else the whole marking.
fn net_values<'a>(
    l: &mut Live,
    kind: &GraphKind,
    m: &Marking,
    fired: &BTreeMap<String, u64>,
    rels: impl Iterator<Item = &'a str>,
) -> Result<Vec<Id>, String> {
    let (place, tr) = match kind.roles.as_slice() {
        [p, t, ..] => (p.as_str(), t.as_str()),
        _ => ("", ""),
    };
    let mut put = |b: &[u8]| {
        l.repo
            .put_content(b)
            .map(|p| p.id)
            .map_err(|e| e.to_string())
    };
    let mut whole = None;
    let mut out = Vec::new();
    for rel in rels {
        out.push(
            if let Some(p) = rel.strip_prefix(place).filter(|_| !place.is_empty()) {
                put(&tokens(m, p))?
            } else if let Some(t) = rel.strip_prefix(tr).filter(|_| !tr.is_empty()) {
                put(format!("fired {}\n", fired.get(t).copied().unwrap_or(0)).as_bytes())?
            } else {
                match whole {
                    Some(w) => w,
                    None => *whole.insert(put(&net::marking_bytes(m))?),
                }
            },
        );
    }
    Ok(out)
}

/// E623: what a net part comes to once its pure transitions settle, node
/// by node (labels relative to the part), as a run of the graph reads it:
/// so a chain that reads a net's place is checked on the place's tokens
/// when it is written, as it is drawn when the graph runs.
pub fn settled(
    l: &mut Live,
    kind: &GraphKind,
    nodes: Vec<Node>,
    fires: usize,
) -> Result<HashMap<String, Id>, String> {
    let rels: Vec<String> = nodes.iter().map(|n| n.label.clone()).collect();
    let net = net_of(l, kind, nodes)?;
    let (m, fired) = settle(&net, net.initial_marking(), fires)?;
    let vals = net_values(l, kind, &m, &fired, rels.iter().map(String::as_str))?;
    Ok(rels.into_iter().zip(vals).collect())
}

/// What running one step gave: how it went, and its effects.
type Stepped = (Done, bool, Vec<Effect>);

fn run_step(
    l: &mut Live,
    reg: &Registry,
    ix: &Index,
    st: &Step,
    (values, bound): (&HashMap<String, Id>, &[u8]),
    spec: &Spec,
    last: Option<&Done>,
) -> Result<Stepped, String> {
    let kept = |key: Id| {
        last.filter(|d| d.key == key)
            .map(|d| (d.clone(), true, Vec::new()))
    };
    match st.does {
        Does::Value => {
            let mut b = b"value\n".to_vec();
            b.extend_from_slice(bound);
            let mut vals = Vec::with_capacity(st.nodes.len());
            for label in &st.nodes {
                let v = value_of(&ix.get(label).expect("a node of the plan").target);
                b.extend_from_slice(label.as_bytes());
                b.extend_from_slice(v.as_bytes());
                vals.push((label.clone(), v));
            }
            let key = Id::of_content(&b);
            Ok(kept(key).unwrap_or((
                Done {
                    key,
                    values: vals,
                    drawn: None,
                    waits: Vec::new(),
                },
                false,
                Vec::new(),
            )))
        }
        Does::Fire => {
            let kind = &reg.kinds[st.kind.expect("a part's step")];
            let nodes = graphed::part_graph(ix, &st.name, kind, false)?;
            let net = net_of(l, kind, nodes)?;
            let m0 = net.initial_marking();
            let mut b = b"fire\n".to_vec();
            b.extend_from_slice(net.version_id().as_bytes());
            b.extend_from_slice(&net::marking_bytes(&m0));
            b.extend_from_slice(&spec.fires.to_le_bytes());
            b.extend_from_slice(bound);
            let key = Id::of_content(&b);
            if let Some(k) = kept(key) {
                return Ok(k);
            }
            let (m, fired) = settle(&net, m0, spec.fires)?;
            let mut fx: Vec<Effect> = fired
                .iter()
                .map(|(t, n)| Effect::Fired {
                    step: st.name.clone(),
                    transition: t.clone(),
                    times: *n,
                })
                .collect();
            for t in &net.transitions {
                if t.kind != net::Kind::Pure && !net.binds_color(t) && net.is_enabled(&m, t, None) {
                    fx.push(Effect::Waits {
                        step: st.name.clone(),
                        transition: t.name.clone(),
                        who: match t.kind {
                            net::Kind::Cmd => "a command",
                            net::Kind::Agent => "an agent",
                            _ => "the owner",
                        },
                    });
                }
            }
            let rels = st.nodes.iter().map(|x| &x[st.name.len()..]);
            let vals = net_values(l, kind, &m, &fired, rels)?;
            let vals = st.nodes.iter().cloned().zip(vals).collect();
            let waits = fx
                .iter()
                .filter(|e| matches!(e, Effect::Waits { .. }))
                .cloned()
                .collect();
            Ok((
                Done {
                    key,
                    values: vals,
                    drawn: None,
                    waits,
                },
                false,
                fx,
            ))
        }
        Does::Draw => {
            if !l.render_tools {
                return Err("a chain is drawn with the render tools on (--render-tools)".into());
            }
            let kind = &reg.kinds[st.kind.expect("a part's step")];
            let mut nodes = graphed::part_graph(ix, &st.name, kind, true)?;
            // A value flows along a bind: an input from outside the part
            // reads what that node came to, not its stored fragment.
            let src = format!("{}^", artifacts::SRC);
            for n in &mut nodes {
                if let Some(v) = n
                    .label
                    .strip_prefix(src.as_str())
                    .and_then(|f| values.get(f))
                {
                    n.target = Target::Content(Arg::Whole(*v));
                }
            }
            let root = l.repo.put_graph(nodes).map_err(|e| e.to_string())?;
            let key = Id::of_content(&[b"draw\n".as_slice(), root.as_bytes().as_slice()].concat());
            if let Some(k) = kept(key) {
                return Ok(k);
            }
            let (drawn, w) = match last.and_then(|d| d.drawn.as_ref()) {
                Some(old) => artifacts::redraw(&mut l.repo, old, root),
                None => artifacts::draw(&mut l.repo, root),
            }
            .map_err(|e| e.to_string())?;
            let vals = st
                .nodes
                .iter()
                .filter_map(|label| Some((label.clone(), drawn.value(&label[st.name.len()..])?)))
                .collect();
            let fx = vec![Effect::Drew {
                step: st.name.clone(),
                ran: w.ran,
                reused: w.reused,
                moved: w.moved,
            }];
            Ok((
                Done {
                    key,
                    values: vals,
                    drawn: Some(drawn),
                    waits: Vec::new(),
                },
                false,
                fx,
            ))
        }
    }
}

/// The values `st` binds, as bytes: each input's label and value.
fn bound_of(st: &Step, values: &HashMap<String, Id>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for x in &st.inputs {
        let v = values.get(x).ok_or_else(|| format!("{x} has no value"))?;
        out.extend_from_slice(x.as_bytes());
        out.push(0);
        out.extend_from_slice(v.as_bytes());
    }
    Ok(out)
}

/// Run `plan` over `ix` after `memo` (the last run, or none): the run and
/// the memo for the next. A step none of whose nodes changed since the
/// last run, binding the values it bound then, is kept without being
/// looked at again.
pub fn run(
    l: &mut Live,
    reg: &Registry,
    ix: &Index,
    plan: &Plan,
    spec: &Spec,
    mut memo: Memo,
) -> (Ran, Memo) {
    let t0 = Instant::now();
    let changed: Option<HashSet<String>> = match (memo.root, &memo.reg) {
        (Some(was), Some(r)) if spec.memo && r == reg => l
            .repo
            .graph_diff_counted(&was, &ix.root, true)
            .ok()
            .map(|(d, _)| d.into_iter().map(|(label, _, _)| label).collect()),
        _ => None,
    };
    let mut values: HashMap<String, Id> = HashMap::with_capacity(ix.len());
    let mut next = Memo::default();
    // For a step that failed or was skipped, the step that failed first.
    let mut stopped: Vec<Option<String>> = vec![None; plan.steps.len()];
    let mut effects = Vec::new();
    let mut steps = Vec::with_capacity(plan.steps.len());
    for &i in &plan.order {
        let st = &plan.steps[i];
        let t = Instant::now();
        let after = st.binds.iter().find_map(|b| stopped[*b].clone());
        let how = if let Some(after) = after {
            effects.push(Effect::Skipped {
                step: st.name.clone(),
                after: after.clone(),
            });
            stopped[i] = Some(after);
            "skipped"
        } else {
            let last = memo.done.remove(&st.name);
            let r = bound_of(st, &values).and_then(|bound| {
                let inputs = Id::of_content(&bound);
                let same = changed
                    .as_ref()
                    .is_some_and(|c| c.iter().all(|x| st.nodes.binary_search(x).is_err()));
                match last {
                    Some(h)
                        if same
                            && h.does == st.does
                            && h.nodes == st.nodes.len()
                            && h.inputs == inputs =>
                    {
                        Ok((h.done, true, Vec::new(), inputs))
                    }
                    _ => run_step(
                        l,
                        reg,
                        ix,
                        st,
                        (&values, &bound),
                        spec,
                        last.as_ref().map(|h| &h.done),
                    )
                    .map(|(d, k, fx)| (d, k, fx, inputs)),
                }
            });
            match r {
                Ok((done, kept, mut fx, inputs)) => {
                    values.extend(done.values.iter().cloned());
                    if kept {
                        effects.extend(done.waits.iter().cloned());
                    }
                    effects.append(&mut fx);
                    if spec.memo {
                        next.done.insert(
                            st.name.clone(),
                            Held {
                                does: st.does,
                                nodes: st.nodes.len(),
                                inputs,
                                done,
                            },
                        );
                    }
                    if kept { "kept" } else { "ran" }
                }
                Err(why) => {
                    effects.push(Effect::Failed {
                        step: st.name.clone(),
                        why,
                    });
                    stopped[i] = Some(st.name.clone());
                    "failed"
                }
            }
        };
        steps.push(Outcome {
            name: st.name.clone(),
            does: st.does,
            how,
            ms: t.elapsed().as_secs_f64() * 1000.0,
        });
    }
    for &i in &plan.cycle {
        let st = &plan.steps[i];
        effects.push(Effect::Failed {
            step: st.name.clone(),
            why: "it binds on a cycle of steps".into(),
        });
        steps.push(Outcome {
            name: st.name.clone(),
            does: st.does,
            how: "failed",
            ms: 0.0,
        });
    }
    for (node, on, rel) in &plan.watches {
        if let Some(was) = memo.values.get(on)
            && values.get(on) != Some(was)
        {
            effects.push(Effect::Stale {
                node: node.clone(),
                on: on.clone(),
                rel: rel.clone(),
            });
        }
    }
    if spec.memo {
        next.values = values;
        next.root = Some(ix.root);
        next.reg = Some(reg.clone());
    }
    (
        Ran {
            steps,
            effects,
            ms: t0.elapsed().as_secs_f64() * 1000.0,
        },
        next,
    )
}

/// What a chain's artifacts and a net's places came to in the run that
/// left `memo`, as text (at most `CAME` of them, each cut short): the
/// values that flowed, which a stored fragment does not show.
fn came_to(l: &mut Live, reg: &Registry, plan: &Plan, memo: &Memo) -> Vec<Json> {
    let mut out = Vec::new();
    for st in &plan.steps {
        let kind = st.kind.map(|k| &reg.kinds[k]);
        let shows = |rel: &str| match (st.does, kind) {
            (Does::Draw, _) => rel.starts_with(artifacts::OUT),
            (Does::Fire, Some(k)) => k.roles.first().is_some_and(|p| rel.starts_with(p.as_str())),
            _ => false,
        };
        for label in &st.nodes {
            if out.len() == CAME {
                return out;
            }
            let Some(v) = memo
                .values
                .get(label)
                .filter(|_| shows(&label[st.name.len()..]))
            else {
                continue;
            };
            let Ok(b) = l.read(v) else { continue };
            let text = String::from_utf8_lossy(&b[..b.len().min(200)]).into_owned();
            out.push(obj(vec![("node", s(label)), ("text", s(&text))]));
        }
    }
    out
}

/// `GET flow?path=G`: E623: the graph lowered to steps, and with
/// `studio.flow.on` their run after the last one.
pub fn api(l: &mut Live, reg: &Registry, req: &Request) -> Answer {
    let (path, root) = graphed::graph_of(l, req)?;
    let ix = graphed::index(l, &path, root).map_err(|e| (404, e))?;
    let parts = ix.parts(reg);
    let plan = lower(reg, &parts, &ix);
    let names =
        |set: &BTreeSet<usize>| Json::Arr(set.iter().map(|&b| s(&plan.steps[b].name)).collect());
    let steps = plan
        .order
        .iter()
        .chain(&plan.cycle)
        .map(|&i| {
            let st = &plan.steps[i];
            obj(vec![
                ("name", s(&st.name)),
                ("does", s(st.does.word())),
                (
                    "kind",
                    st.kind.map_or(Json::Null, |k| s(&reg.kinds[k].name)),
                ),
                ("nodes", Json::Num(st.nodes.len() as f64)),
                ("binds", names(&st.binds)),
                ("inputs", Json::Num(st.inputs.len() as f64)),
            ])
        })
        .collect();
    let mut out = vec![
        ("path", s(&path)),
        ("version", s(&root.to_hex())),
        ("on", Json::Bool(reg.flow.on)),
        ("steps", Json::Arr(steps)),
        ("watches", Json::Num(plan.watches.len() as f64)),
    ];
    if reg.flow.on {
        let held = &mut l.studio_cache.flows;
        let memo = held
            .iter()
            .position(|(p, _)| *p == path)
            .map(|i| held.remove(i).1)
            .unwrap_or_default();
        let (ran, next) = run(l, reg, &ix, &plan, &reg.flow, memo);
        let came = came_to(l, reg, &plan, &next);
        if reg.flow.memo {
            let held = &mut l.studio_cache.flows;
            held.insert(0, (path.clone(), next));
            held.truncate(4);
        }
        let f = |x: f64| Json::Num((x * 100.0).round() / 100.0);
        let outcomes = ran
            .steps
            .iter()
            .map(|o| {
                obj(vec![
                    ("name", s(&o.name)),
                    ("does", s(o.does.word())),
                    ("how", s(o.how)),
                    ("ms", f(o.ms)),
                ])
            })
            .collect();
        let counts = ["ran", "kept", "failed", "skipped"]
            .iter()
            .map(|h| (*h, Json::Num(ran.count(h) as f64)))
            .collect();
        let shown = ran.effects.iter().take(SHOWN).map(Effect::json).collect();
        out.push((
            "run",
            obj(vec![
                ("ms", f(ran.ms)),
                ("counts", obj(counts)),
                ("came_to", Json::Arr(came)),
                ("steps", Json::Arr(outcomes)),
                ("effects", Json::Arr(shown)),
                (
                    "more",
                    Json::Num(ran.effects.len().saturating_sub(SHOWN) as f64),
                ),
            ]),
        ));
    }
    Ok(obj(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ikam_kernel::{Edge, Edit, Node, node_key};

    fn live(name: &str) -> Live {
        let dir = std::env::temp_dir().join(format!("ikam-flow-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut l = Live::open(dir.to_str().unwrap(), "main").unwrap();
        l.studio = true;
        l.render_tools = true;
        l
    }

    fn node(l: &mut Live, label: &str, text: &str, edges: &[(&str, &str)]) -> Node {
        Node {
            label: label.into(),
            target: Target::Content(Arg::Whole(l.repo.put_content(text.as_bytes()).unwrap().id)),
            edges: edges
                .iter()
                .map(|(e, to)| Edge {
                    to: node_key(to),
                    label: (*e).into(),
                })
                .collect(),
        }
    }

    /// The net's nodes under `prefix`.
    fn net_nodes(l: &mut Live, prefix: &str, text: &str) -> Vec<Node> {
        let net = Net::parse(text).unwrap();
        let g = l.repo.put_net_fragments(&net, net::Layout::Tree).unwrap();
        let mut out = Vec::new();
        for mut n in l.repo.graph_nodes(&g).unwrap() {
            n.label = format!("{prefix}{}", n.label);
            for e in &mut n.edges {
                let to = e.label.split_once(' ').unwrap().1;
                e.to = node_key(&format!("{prefix}{to}"));
            }
            out.push(n);
        }
        out
    }

    /// The graph of `nodes` at `m.graph`, indexed.
    fn at(l: &mut Live, nodes: Vec<Node>) -> std::sync::Arc<Index> {
        let g = l.repo.put_graph(nodes).unwrap();
        l.apply_edits(
            vec![Edit::PutGraph {
                path: "m.graph".into(),
                id: g,
            }],
            "a graph",
        )
        .unwrap();
        graphed::index(l, "m.graph", g).unwrap()
    }

    /// A net, a chain that reads both a CSV file and one of the net's
    /// places, claims that rest on what the chain and the data come to, a
    /// spec, and a note that reads the chain's output.
    fn mixed(l: &mut Live, sales: &str) -> Vec<Node> {
        let mut nodes = net_nodes(
            l,
            "orders/",
            "net n 1\nplace a 1\nplace b\nplace c\n\
             transition go pure: a -> b\ntransition ship human: b -> c\n",
        );
        nodes.extend([
            node(l, "data/sales.csv", sales, &[]),
            node(
                l,
                "report/op/total",
                "sum\ncol=Q3\n",
                &[("in/000", "data/sales.csv")],
            ),
            node(
                l,
                "report/out/total",
                "out/total.txt",
                &[("in/000", "report/op/total")],
            ),
            node(
                l,
                "report/op/ready",
                "sum\ncol=count\n",
                &[("in/000", "orders/p/b")],
            ),
            node(
                l,
                "report/out/ready",
                "out/ready.txt",
                &[("in/000", "report/op/ready")],
            ),
            node(
                l,
                "claims/c/q3",
                "Q3 grew.",
                &[("evidence", "data/sales.csv")],
            ),
            node(
                l,
                "claims/c/total",
                "The total is in.",
                &[("depends", "report/out/total")],
            ),
            node(l, "specs/report.yaml", "report:\n  col: Q3\n", &[]),
            node(
                l,
                "notes/summary.md",
                "See the total.",
                &[("reads", "report/out/total")],
            ),
        ]);
        nodes
    }

    fn text(l: &mut Live, id: Id) -> String {
        String::from_utf8(l.read(&id).unwrap().to_vec()).unwrap()
    }

    /// A project spec that sets `studio.flow` to `body`.
    fn project(body: &str) -> String {
        format!("apiVersion: ikam/v1\nkind: Build\nspec:\n  studio:\n    flow:\n      {body}\n")
    }

    fn reg() -> Registry {
        crate::studiospec::parse(None).unwrap()
    }

    #[test]
    fn a_mixed_graph_lowers_to_steps_that_bind_and_watch() {
        let mut l = live("lower");
        let reg = reg();
        let nodes = mixed(&mut l, "Site,Q3\nNorth,165\nHill,81\n");
        let ix = at(&mut l, nodes);
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        let order: Vec<String> = plan
            .order
            .iter()
            .map(|&i| {
                let st = &plan.steps[i];
                format!("{} {}", st.name, st.does.word())
            })
            .collect();
        assert_eq!(
            order,
            [
                "claims/ value",
                "data/ value",
                "orders/ fire",
                "report/ draw",
                "notes/ value",
                "specs/ value"
            ]
        );
        let report = plan.steps.iter().find(|s| s.name == "report/").unwrap();
        assert_eq!(
            report.inputs.iter().collect::<Vec<_>>(),
            ["data/sales.csv", "orders/p/b"]
        );
        assert!(plan.cycle.is_empty());
        let w: Vec<String> = plan
            .watches
            .iter()
            .map(|(a, b, r)| format!("{a} {r} {b}"))
            .collect();
        assert_eq!(
            w,
            [
                "claims/c/q3 evidence data/sales.csv",
                "claims/c/total depends report/out/total"
            ]
        );
    }

    #[test]
    fn values_flow_along_binds_and_only_what_changed_runs_again() {
        let mut l = live("run");
        let reg = reg();
        let spec = Spec {
            on: true,
            ..Spec::default()
        };
        let nodes = mixed(&mut l, "Site,Q3\nNorth,165\nHill,81\n");
        let ix = at(&mut l, nodes);
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        let (r1, m1) = run(&mut l, &reg, &ix, &plan, &spec, Memo::default());
        assert_eq!(r1.count("ran"), 6, "{:?}", r1.steps);
        // The net fired its pure transition once, and the owner's waits.
        assert!(r1.effects.contains(&Effect::Fired {
            step: "orders/".into(),
            transition: "go".into(),
            times: 1
        }));
        assert!(r1.effects.contains(&Effect::Waits {
            step: "orders/".into(),
            transition: "ship".into(),
            who: "the owner"
        }));
        // The chain read the CSV file and the place's tokens after firing.
        let v = |m: &Memo, l: &str| m.values[l];
        assert_eq!(text(&mut l, v(&m1, "report/out/total")), "246");
        assert_eq!(text(&mut l, v(&m1, "report/out/ready")), "1");
        assert_eq!(text(&mut l, v(&m1, "orders/p/a")), "token,count\n");

        // Nothing changed: every step is kept, and the only effect is the
        // transition still waiting on its owner.
        let (r2, m2) = run(&mut l, &reg, &ix, &plan, &spec, m1);
        assert_eq!(r2.count("kept"), 6, "{:?}", r2.steps);
        assert_eq!(
            r2.effects,
            [Effect::Waits {
                step: "orders/".into(),
                transition: "ship".into(),
                who: "the owner"
            }]
        );

        // The CSV file changes: the data and the chain run again (only its
        // total), the net is kept, and both claims are stale.
        let nodes = mixed(&mut l, "Site,Q3\nNorth,165\nHill,90\n");
        let ix = at(&mut l, nodes);
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        let (r3, m3) = run(&mut l, &reg, &ix, &plan, &spec, m2);
        let how: BTreeMap<&str, &str> = r3.steps.iter().map(|o| (o.name.as_str(), o.how)).collect();
        assert_eq!(how["data/"], "ran");
        assert_eq!(how["report/"], "ran");
        assert_eq!(how["orders/"], "kept");
        assert_eq!(how["claims/"], "kept");
        assert!(
            r3.effects
                .iter()
                .any(|e| matches!(e, Effect::Drew { ran: 1, .. })),
            "{:?}",
            r3.effects
        );
        let stale: Vec<&str> = r3
            .effects
            .iter()
            .filter_map(|e| match e {
                Effect::Stale { node, .. } => Some(node.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(stale, ["claims/c/q3", "claims/c/total"]);
        assert_eq!(text(&mut l, v(&m3, "report/out/total")), "255");

        // A file the chain cannot read: the chain fails, and the note that
        // reads it is skipped; the rest run.
        let nodes = mixed(&mut l, "Site,Q3\nNorth,many\n");
        let ix = at(&mut l, nodes);
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        let (r4, _) = run(&mut l, &reg, &ix, &plan, &spec, m3);
        let how: BTreeMap<&str, &str> = r4.steps.iter().map(|o| (o.name.as_str(), o.how)).collect();
        assert_eq!(how["report/"], "failed");
        assert_eq!(how["notes/"], "skipped");
        assert_eq!(how["specs/"], "kept");
        assert!(r4.effects.contains(&Effect::Skipped {
            step: "notes/".into(),
            after: "report/".into()
        }));
    }

    #[test]
    fn a_net_that_never_settles_fails_and_the_spec_reads() {
        let mut l = live("settle");
        let reg = reg();
        let nodes = net_nodes(
            &mut l,
            "loop/",
            "net n 1\nplace a 1\nplace b\ntransition go pure: a -> b\ntransition back pure: b -> a\n",
        );
        let ix = at(&mut l, nodes);
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        let spec = Spec {
            on: true,
            fires: 50,
            memo: true,
        };
        let (r, _) = run(&mut l, &reg, &ix, &plan, &spec, Memo::default());
        assert!(
            matches!(&r.effects[..], [Effect::Failed { why, .. }] if why.contains("after 50 firings")),
            "{:?}",
            r.effects
        );
        // Off by default; a project turns it on.
        assert!(!reg.flow.on);
        let on = crate::studiospec::parse(Some(&project("on: true\n      fires: 9"))).unwrap();
        assert!(on.flow.on && on.flow.fires == 9);
        assert!(crate::studiospec::parse(Some(&project("fast: true"))).is_err());
    }

    /// A made-up mixed graph of about 20,000 nodes: every decomposition's
    /// packing, and the flow against running every part again (as separate
    /// single-type runs would) after a one-file edit.
    /// `cargo test --release --bin ikam bench_mixed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_mixed() {
        let mut l = live("bench");
        let reg = reg();
        let spec = Spec {
            on: true,
            ..Spec::default()
        };
        let build = |l: &mut Live| {
            let mut nodes = Vec::new();
            for i in 0..100 {
                nodes.extend(net_nodes(
                    l,
                    &format!("orders{i:03}/"),
                    "net n 1\nplace a 3\nplace b\nplace c\n\
                     transition go pure: a -> b\ntransition ship human: b -> c\n",
                ));
            }
            for i in 0..2000 {
                let q = 100 + i % 50;
                nodes.push(node(
                    l,
                    &format!("data/d{i:04}.csv"),
                    &format!("Site,Q3\nNorth,{q}\nHill,{i}\n"),
                    &[],
                ));
            }
            for i in 0..100 {
                let r = format!("report{i:03}/");
                let d = format!("data/d{:04}.csv", i * 7);
                nodes.extend([
                    node(
                        l,
                        &format!("{r}op/total"),
                        "sum\ncol=Q3\n",
                        &[("in/000", d.as_str())],
                    ),
                    node(
                        l,
                        &format!("{r}out/total"),
                        &format!("out/{i}/total.txt"),
                        &[("in/000", format!("{r}op/total").as_str())],
                    ),
                    node(
                        l,
                        &format!("{r}op/ready"),
                        "sum\ncol=count\n",
                        &[("in/000", format!("orders{i:03}/p/b").as_str())],
                    ),
                    node(
                        l,
                        &format!("{r}out/ready"),
                        &format!("out/{i}/ready.txt"),
                        &[("in/000", format!("{r}op/ready").as_str())],
                    ),
                ]);
            }
            for i in 0..10_000 {
                let d = format!("data/d{:04}.csv", i % 2000);
                nodes.push(node(
                    l,
                    &format!("claims/c/{i:05}"),
                    &format!("Claim {i} about site {}.", i % 2000),
                    &[("evidence", d.as_str())],
                ));
            }
            for i in 0..5000 {
                nodes.push(node(
                    l,
                    &format!("notes/n{i:04}.md"),
                    &format!("# Note {i}\n\nOn report {}.\n", i % 100),
                    &[(
                        "describes",
                        format!("report{:03}/out/total", i % 100).as_str(),
                    )],
                ));
            }
            nodes
        };
        let nodes = build(&mut l);
        let ix = at(&mut l, nodes);
        println!("{} nodes", ix.len());
        // E622: every decomposition the defaults set, on this graph;
        // `parts` packs each part as a graph of its own (the single-type
        // baseline) and `store` measures the store as it is.
        let recs = graphed::records(&mut l, &reg, &ix.parts(&reg), &ix);
        let raw: usize = recs.iter().map(|r| r.node.len() + r.frag.len()).sum();
        println!("{raw} bytes raw");
        println!("decomposition    groups     packed   edit B/node   read B/part   ms");
        for d in &reg.decompose.decomps {
            let sc = crate::decompose::score(d, &recs);
            println!(
                "{:<15} {:>7} {:>10} {:>13.0} {:>13.0} {:>5.0}",
                sc.name, sc.groups, sc.packed, sc.edit, sc.read, sc.ms
            );
            if d.by != [crate::decompose::Rule::Store] {
                crate::decompose::round_trips(d, &recs).unwrap();
            }
        }
        let t = Instant::now();
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        println!(
            "lowered to {} steps, {} watches in {:.1} ms",
            plan.steps.len(),
            plan.watches.len(),
            t.elapsed().as_secs_f64() * 1000.0
        );
        let (cold, m) = run(&mut l, &reg, &ix, &plan, &spec, Memo::default());
        let old_root = ix.root;
        println!("first run: {:.1} ms, {} ran", cold.ms, cold.count("ran"));
        // The edit as the editor makes one: one node changed in place.
        let edited = node(
            &mut l,
            "data/d0007.csv",
            "Site,Q3\nNorth,101\nHill,7\n",
            &[],
        );
        let g = l
            .repo
            .graph_edit(
                &old_root,
                BTreeMap::from([(edited.label.clone(), Some(edited))]),
            )
            .unwrap();
        l.apply_edits(
            vec![Edit::PutGraph {
                path: "m.graph".into(),
                id: g,
            }],
            "an edit",
        )
        .unwrap();
        let ix = graphed::index(&mut l, "m.graph", g).unwrap();
        let plan = lower(&reg, &ix.parts(&reg), &ix);
        let (again, _) = run(&mut l, &reg, &ix, &plan, &spec, Memo::default());
        let (inc, _) = run(&mut l, &reg, &ix, &plan, &spec, m);
        let stale = |r: &Ran| {
            r.effects
                .iter()
                .filter(|e| matches!(e, Effect::Stale { .. }))
                .count()
        };
        println!(
            "one file edited, every part again: {:.1} ms, {} ran, {} stale marked",
            again.ms,
            again.count("ran"),
            stale(&again)
        );
        println!(
            "one file edited, the flow after its last run: {:.1} ms, {} ran, {} kept, {} stale marked",
            inc.ms,
            inc.count("ran"),
            inc.count("kept"),
            stale(&inc)
        );
        assert_eq!(inc.count("failed"), 0);
    }
}
