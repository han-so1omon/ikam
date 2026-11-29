//! Minimization with Newton-CG over op graphs: the gradient and the
//! Hessian-vector product are graphs derived from the energy's graph
//! (`grad`, `hvp`), so a nonlinear static problem (a rod's equilibrium, a
//! section's strain state) is an energy written once as a graph.
//!
//! Each iteration solves `H p = -g` by conjugate gradients, stopping at
//! negative curvature (truncated Newton, Nocedal and Wright ch. 7), then
//! backtracks along `p` until the energy falls enough (Armijo).

use std::collections::BTreeMap;

use crate::eval::{Arith, Env, dot_host, eval, eval_with};
use crate::grad::{grad, hvp};
use crate::incr::{IncrStats, Incremental, PassStats, Passes, optimize};
use crate::ir::{Graph, V};
use crate::plan::Plan;
use crate::{Error, Tensor};

#[derive(Clone, Debug)]
pub struct Options {
    pub tol: f64,
    pub max_iter: usize,
    pub max_cg: usize,
    /// Return the iterate after `max_iter` steps instead of an error: a
    /// step budget, as in a control tick that warm-starts from the last.
    pub budget: bool,
    /// E457: keep each graph's values between evaluations and re-run only
    /// the nodes that depend on an input that changed
    /// (`incr::Incremental`), so a CG step runs the Hessian-vector graph's
    /// part that reads `v` and not its forward and first backward passes.
    /// The same steps and bits. Off by default, where `fused` (which implies
    /// it) is on.
    pub incremental: bool,
    /// E457, on by default (implies `incremental`): one graph for the
    /// energy, the gradient and the Hessian-vector product
    /// (`Minimizer::fused`), evaluated incrementally for the outputs asked,
    /// so the gradient at an accepted trial point reuses the trial's
    /// forward pass and every CG step its backward pass. The same steps and
    /// bits. `Options { fused: false, ..Options::default() }` evaluates
    /// every graph whole, as before E457 (the comparison baseline).
    pub fused: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { tol: 1e-10, max_iter: 100, max_cg: 1000, budget: false, incremental: false, fused: true }
    }
}

/// The graphs a solve evaluates, plain or incremental (E457).
enum Evals<'m> {
    Plain(&'m Minimizer),
    Staged(Box<[Incremental; 3]>),
    Fused(Incremental),
}

impl<'m> Evals<'m> {
    fn new(m: &'m Minimizer, opt: &Options) -> Evals<'m> {
        if opt.fused {
            Evals::Fused(Incremental::new(&m.fused))
        } else if opt.incremental {
            Evals::Staged(Box::new([
                Incremental::new(&m.energy),
                Incremental::new(&m.gradient),
                Incremental::new(&m.hessian_vec),
            ]))
        } else {
            Evals::Plain(m)
        }
    }

    fn gradient(&mut self, env: &Env, arith: Arith) -> Result<(f64, Tensor), Error> {
        let out = match self {
            Evals::Plain(m) => eval_with(&m.gradient, env, arith)?,
            Evals::Staged(s) => s[1].eval_with(env, arith)?,
            Evals::Fused(f) => f.outputs_with(env, arith, &[0, 1])?,
        };
        Ok((out[0].item(), out[1].clone()))
    }

    fn energy(&mut self, env: &Env, arith: Arith) -> Result<f64, Error> {
        Ok(match self {
            Evals::Plain(m) => eval_with(&m.energy, env, arith)?,
            Evals::Staged(s) => s[0].eval_with(env, arith)?,
            Evals::Fused(f) => f.outputs_with(env, arith, &[0])?,
        }[0]
        .item())
    }

    fn hessian_vec(&mut self, env: &Env, arith: Arith) -> Result<Vec<f64>, Error> {
        Ok(match self {
            Evals::Plain(m) => eval_with(&m.hessian_vec, env, arith)?,
            Evals::Staged(s) => s[2].eval_with(env, arith)?,
            Evals::Fused(f) => f.outputs_with(env, arith, &[2])?,
        }
        .remove(0)
        .data)
    }

    /// Nodes run and kept, when incremental.
    fn stats(&self) -> IncrStats {
        match self {
            Evals::Plain(_) => IncrStats::default(),
            Evals::Staged(st) => {
                let mut s = st[0].stats.clone();
                for t in [&st[1].stats, &st[2].stats] {
                    s.evals += t.evals;
                    s.ran += t.ran;
                    s.kept += t.kept;
                }
                s
            }
            Evals::Fused(f) => f.stats.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub iterations: usize,
    pub cg_steps: usize,
    pub evals: usize,
    pub energy: f64,
    pub grad_norm: f64,
    /// Nodes run and kept by incremental evaluation (E457; zero otherwise).
    pub nodes: IncrStats,
}

/// The energy's derived graphs, built once and reused for every solve.
pub struct Minimizer {
    pub energy: Graph,
    pub gradient: Graph,
    pub hessian_vec: Graph,
    pub var: String,
    /// E457: one graph whose outputs are the energy, the gradient and the
    /// Hessian-vector product (`hessian_vec`'s nodes, which begin with
    /// `gradient`'s), for `Options::fused` and `PlanMode::Fused`.
    pub fused: Graph,
}

/// The largest gradient component, or an error when the energy or any
/// component is not finite: `f64::max` skips a NaN, so a NaN gradient
/// would otherwise fold to 0 and read as converged.
fn grad_norm(f: f64, g: &[f64]) -> Result<f64, Error> {
    if !f.is_finite() || g.iter().any(|v| !v.is_finite()) {
        return Err(Error::NoConvergence("the energy or its gradient is not finite here".into()));
    }
    Ok(g.iter().fold(0.0f64, |m, v| m.max(v.abs())))
}

impl Minimizer {
    /// `energy` returns a scalar at node `of`; `var` is the input varied.
    /// The graphs are optimized (`optimized`; the default since E457):
    /// pinned solves take the same steps with the same bits as with
    /// `plain`'s. Folded constants are computed with the pinned kernels, so
    /// a comparison of `Arith::Host` against pinned arithmetic (E442)
    /// should use `plain`.
    pub fn new(energy: &Graph, of: V, var: &str, shapes: &BTreeMap<String, Vec<usize>>) -> Result<Minimizer, Error> {
        Ok(Minimizer::plain(energy, of, var, shapes)?.optimized()?.0)
    }

    /// The derived graphs as `grad` and `hvp` build them, without the
    /// passes (the minimizer before E457, and the comparison baseline).
    pub fn plain(energy: &Graph, of: V, var: &str, shapes: &BTreeMap<String, Vec<usize>>) -> Result<Minimizer, Error> {
        let mut e = energy.clone();
        e.outputs = vec![of];
        let gradient = grad(energy, shapes, of, &[var])?;
        let hessian_vec = hvp(energy, shapes, of, &[var])?;
        // `hvp` differentiates `grad`'s graph, so its nodes begin with the
        // gradient's: the energy and the gradient are nodes of it too.
        debug_assert!(
            gradient
                .nodes
                .iter()
                .zip(&hessian_vec.nodes)
                .all(|(a, b)| a.op.encode() == b.op.encode() && a.args == b.args)
        );
        let mut fused = hessian_vec.clone();
        fused.outputs = vec![gradient.outputs[0], gradient.outputs[1], hessian_vec.outputs[0]];
        Ok(Minimizer { gradient, hessian_vec, energy: e, var: var.to_string(), fused })
    }

    /// The same minimizer with every graph optimized (E457:
    /// `incr::optimize` with all passes; what `new` returns): dead adjoints
    /// removed, equal subexpressions merged, constant subgraphs folded with
    /// the pinned kernels. Pinned solves take the same steps with the same
    /// bits.
    pub fn optimized(&self) -> Result<(Minimizer, [PassStats; 4]), Error> {
        let (energy, s0) = optimize(&self.energy, Passes::ALL)?;
        let (gradient, s1) = optimize(&self.gradient, Passes::ALL)?;
        let (hessian_vec, s2) = optimize(&self.hessian_vec, Passes::ALL)?;
        let (fused, s3) = optimize(&self.fused, Passes::ALL)?;
        Ok((Minimizer { energy, gradient, hessian_vec, fused, var: self.var.clone() }, [s0, s1, s2, s3]))
    }

    pub fn minimize(&self, env: &Env, x0: Tensor, opt: &Options) -> Result<(Tensor, Report), Error> {
        self.minimize_with(env, x0, opt, Arith::Pinned)
    }

    /// `minimize` with another arithmetic for the graphs and for the
    /// solver's own dot products and updates (E442: with `Arith::Host`
    /// they are fused and the dot products summed in 8 lanes, as another
    /// build would compute them).
    pub fn minimize_with(&self, env: &Env, x0: Tensor, opt: &Options, arith: Arith) -> Result<(Tensor, Report), Error> {
        let dot = |a: &[f64], b: &[f64]| dot_with(a, b, arith);
        let axpy = |x: &[f64], a: f64, y: &[f64]| axpy_with(x, a, y, arith);
        let mut env = env.clone();
        let mut x = x0;
        let mut rep = Report::default();
        let mut ev = Evals::new(self, opt);
        for it in 0..=opt.max_iter {
            env.insert(self.var.clone(), x.clone());
            let (f, g) = ev.gradient(&env, arith)?;
            rep.evals += 1;
            let gn = grad_norm(f, &g.data)?;
            rep.iterations = it;
            rep.energy = f;
            rep.grad_norm = gn;
            if gn < opt.tol || (opt.budget && it == opt.max_iter) {
                rep.nodes = ev.stats();
                return Ok((x, rep));
            }
            if it == opt.max_iter {
                break;
            }
            let p = self.cg(&mut ev, &env, &g, opt, &mut rep, arith)?;
            let slope = dot(&g.data, &p);
            let mut step = 1.0;
            loop {
                let trial = Tensor { shape: x.shape.clone(), data: axpy(&x.data, step, &p) };
                env.insert(self.var.clone(), trial.clone());
                let ft = ev.energy(&env, arith)?;
                rep.evals += 1;
                // Near a minimum the predicted decrease is below the
                // energy's rounding, so allow that much slack; otherwise a
                // good Newton step is halved away and the solve stalls.
                let slack = 16.0 * f64::EPSILON * (f.abs() + ft.abs());
                if ft <= f + 1e-4 * step * slope + slack || step < 1e-12 {
                    x = trial;
                    break;
                }
                step *= 0.5;
            }
        }
        Err(Error::NoConvergence(format!("{} iterations, |g| {:.3e}", opt.max_iter, rep.grad_norm)))
    }

    /// Solve H p = -g by conjugate gradients from p = 0.
    fn cg(
        &self,
        ev: &mut Evals,
        env: &Env,
        g: &Tensor,
        opt: &Options,
        rep: &mut Report,
        arith: Arith,
    ) -> Result<Vec<f64>, Error> {
        let dot = |a: &[f64], b: &[f64]| dot_with(a, b, arith);
        let axpy = |x: &[f64], a: f64, y: &[f64]| axpy_with(x, a, y, arith);
        let n = g.data.len();
        let mut p = vec![0.0; n];
        let mut r: Vec<f64> = g.data.iter().map(|v| -v).collect();
        let mut d = r.clone();
        let mut rr = dot(&r, &r);
        let gn = rr.sqrt();
        let stop = gn.sqrt().min(0.5) * gn;
        let mut env = env.clone();
        for k in 0..opt.max_cg {
            env.insert(format!("v:{}", self.var), Tensor { shape: g.shape.clone(), data: d.clone() });
            let hd = ev.hessian_vec(&env, arith)?;
            rep.evals += 1;
            rep.cg_steps += 1;
            let curv = dot(&d, &hd);
            if curv <= 0.0 {
                // Negative curvature: the steepest descent direction on the
                // first step, else what was found so far.
                return Ok(if k == 0 { r } else { p });
            }
            let alpha = rr / curv;
            p = axpy(&p, alpha, &d);
            r = axpy(&r, -alpha, &hd);
            let rr2 = dot(&r, &r);
            if rr2.sqrt() < stop {
                break;
            }
            d = axpy(&r, rr2 / rr, &d);
            rr = rr2;
        }
        Ok(p)
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn axpy(x: &[f64], a: f64, y: &[f64]) -> Vec<f64> {
    x.iter().zip(y).map(|(x, y)| x + a * y).collect()
}

fn dot_with(a: &[f64], b: &[f64], arith: Arith) -> f64 {
    match arith {
        Arith::Pinned => dot(a, b),
        Arith::Host => dot_host(a, b),
    }
}

fn axpy_with(x: &[f64], a: f64, y: &[f64], arith: Arith) -> Vec<f64> {
    match arith {
        Arith::Pinned => axpy(x, a, y),
        Arith::Host => x.iter().zip(y).map(|(x, y)| a.mul_add(*y, *x)).collect(),
    }
}

/// The same Newton-CG over planned programs, for solves inside a loop that
/// keeps a period (a quasi-static model stepped every control tick): the
/// energy, gradient and Hessian-vector graphs are lowered once, every work
/// vector is allocated once, and a solve allocates nothing. It takes the
/// same steps as `Minimizer::minimize` with the same bits.
/// How a `PlannedMinimizer` runs its programs (E457; `Full` is E432's,
/// `Fused` the default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlanMode {
    /// Every node of a program on every run (the comparison baseline).
    Full,
    /// Three incremental programs (`Plan::incremental`): a CG step runs
    /// the Hessian-vector program's nodes that read `v`.
    Staged,
    /// One incremental program of `Minimizer::fused`, run for the outputs
    /// asked: the energy at a trial point, then the gradient there, share
    /// the forward pass, and CG steps share the backward pass.
    #[default]
    Fused,
}

pub struct PlannedMinimizer {
    /// Programs and, for the energy, the gradient and the Hessian-vector
    /// product, which program and the position of its first output there.
    plans: Vec<Plan>,
    at: [(usize, usize); 3],
    mode: PlanMode,
    var: String,
    vname: String,
    g: Vec<f64>,
    p: Vec<f64>,
    r: Vec<f64>,
    d: Vec<f64>,
    trial: Vec<f64>,
}

// The outputs each product needs, by program: staged programs hold one
// product each; the fused one holds the energy, the gradient and the
// Hessian-vector product at 0, 1 and 2.
const STAGED_OUTS: [&[usize]; 3] = [&[0], &[0, 1], &[0]];
const FUSED_OUTS: [&[usize]; 3] = [&[0], &[0, 1], &[2]];

impl Minimizer {
    /// `plan_with` in the default mode, `PlanMode::Fused`.
    pub fn plan(&self, shapes: &BTreeMap<String, Vec<usize>>) -> Result<PlannedMinimizer, Error> {
        self.plan_with(shapes, PlanMode::default())
    }

    /// `plan` with another way of running the programs (E457): the same
    /// steps and bits in every mode.
    pub fn plan_with(&self, shapes: &BTreeMap<String, Vec<usize>>, mode: PlanMode) -> Result<PlannedMinimizer, Error> {
        let n: usize = shapes.get(&self.var).ok_or_else(|| Error::MissingInput(self.var.clone()))?.iter().product();
        let vname = format!("v:{}", self.var);
        let mut s2 = shapes.clone();
        s2.insert(vname.clone(), shapes[&self.var].clone());
        let (plans, at) = match mode {
            PlanMode::Full => (
                vec![
                    Plan::new(&self.energy, shapes)?,
                    Plan::new(&self.gradient, shapes)?,
                    Plan::new(&self.hessian_vec, &s2)?,
                ],
                [(0, 0), (1, 0), (2, 0)],
            ),
            PlanMode::Staged => (
                vec![
                    Plan::new(&self.energy, shapes)?.incremental(),
                    Plan::new(&self.gradient, shapes)?.incremental(),
                    Plan::new(&self.hessian_vec, &s2)?.incremental(),
                ],
                [(0, 0), (1, 0), (2, 0)],
            ),
            PlanMode::Fused => (vec![Plan::new(&self.fused, &s2)?.incremental()], [(0, 0), (0, 0), (0, 2)]),
        };
        Ok(PlannedMinimizer {
            plans,
            at,
            mode,
            var: self.var.clone(),
            vname,
            g: vec![0.0; n],
            p: vec![0.0; n],
            r: vec![0.0; n],
            d: vec![0.0; n],
            trial: vec![0.0; n],
        })
    }
}

impl PlannedMinimizer {
    /// Set a parameter input (a load, a tension) in every program.
    pub fn set(&mut self, name: &str, values: &[f64]) -> Result<(), Error> {
        for p in &mut self.plans {
            p.set(name, values)?;
        }
        Ok(())
    }

    /// Nodes run by the incremental modes so far (0 in `Full`).
    pub fn nodes_run(&self) -> usize {
        self.plans.iter().map(|p| p.ran).sum()
    }

    /// Run program `w` (0 energy, 1 gradient, 2 Hessian-vector product).
    fn run(&mut self, w: usize) {
        let i = self.at[w].0;
        match self.mode {
            PlanMode::Full => self.plans[i].run(),
            PlanMode::Staged => self.plans[i].run_for(STAGED_OUTS[w]),
            PlanMode::Fused => self.plans[i].run_for(FUSED_OUTS[w]),
        }
    }

    fn out(&self, w: usize, k: usize) -> &[f64] {
        let (i, off) = self.at[w];
        self.plans[i].output(off + k)
    }

    fn set_in(&mut self, w: usize, name: &str, values: &[f64]) -> Result<(), Error> {
        let i = self.at[w].0;
        self.plans[i].set(name, values)
    }

    /// Minimize from `x` in place, at most `opt.max_iter` Newton steps
    /// (with `opt.budget`, a tick takes one or two from the last tick's
    /// solution and returns).
    pub fn minimize(&mut self, x: &mut [f64], opt: &Options) -> Result<Report, Error> {
        let mut rep = Report::default();
        for it in 0..=opt.max_iter {
            let var = std::mem::take(&mut self.var);
            let r = self.set_in(1, &var, x);
            self.var = var;
            r?;
            self.run(1);
            rep.evals += 1;
            let f = self.out(1, 0)[0];
            let (i, off) = self.at[1];
            self.g.copy_from_slice(self.plans[i].output(off + 1));
            let gn = grad_norm(f, &self.g)?;
            rep.iterations = it;
            rep.energy = f;
            rep.grad_norm = gn;
            if gn < opt.tol || (opt.budget && it == opt.max_iter) {
                return Ok(rep);
            }
            if it == opt.max_iter {
                break;
            }
            let var = std::mem::take(&mut self.var);
            let r = self.set_in(2, &var, x);
            self.var = var;
            r?;
            self.cg(opt, &mut rep)?;
            let slope = dot(&self.g, &self.p);
            let mut step = 1.0;
            loop {
                for ((t, xi), pi) in self.trial.iter_mut().zip(x.iter()).zip(&self.p) {
                    *t = xi + step * pi;
                }
                let (i, _) = self.at[0];
                self.plans[i].set(&self.var, &self.trial)?;
                self.run(0);
                rep.evals += 1;
                let ft = self.out(0, 0)[0];
                let slack = 16.0 * f64::EPSILON * (f.abs() + ft.abs());
                if ft <= f + 1e-4 * step * slope + slack || step < 1e-12 {
                    x.copy_from_slice(&self.trial);
                    break;
                }
                step *= 0.5;
            }
        }
        Err(Error::NoConvergence(format!("{} iterations, |g| {:.3e}", opt.max_iter, rep.grad_norm)))
    }

    fn cg(&mut self, opt: &Options, rep: &mut Report) -> Result<(), Error> {
        self.p.fill(0.0);
        for (r, g) in self.r.iter_mut().zip(&self.g) {
            *r = -g;
        }
        self.d.copy_from_slice(&self.r);
        let mut rr = dot(&self.r, &self.r);
        let gn = rr.sqrt();
        let stop = gn.sqrt().min(0.5) * gn;
        let (hi, hoff) = self.at[2];
        for k in 0..opt.max_cg {
            self.plans[hi].set(&self.vname, &self.d)?;
            self.run(2);
            rep.evals += 1;
            rep.cg_steps += 1;
            let hd = self.plans[hi].output(hoff);
            let curv = dot(&self.d, hd);
            if curv <= 0.0 {
                if k == 0 {
                    self.p.copy_from_slice(&self.r);
                }
                return Ok(());
            }
            let alpha = rr / curv;
            for ((p, r), (d, h)) in self.p.iter_mut().zip(self.r.iter_mut()).zip(self.d.iter().zip(hd)) {
                *p += alpha * d;
                *r -= alpha * h;
            }
            let rr2 = dot(&self.r, &self.r);
            if rr2.sqrt() < stop {
                break;
            }
            let beta = rr2 / rr;
            for (d, r) in self.d.iter_mut().zip(&self.r) {
                *d = r + beta * *d;
            }
            rr = rr2;
        }
        Ok(())
    }
}

impl Minimizer {
    /// Derivatives of an objective at an equilibrium with respect to
    /// parameters, by the adjoint of the equilibrium (implicit
    /// differentiation): at a minimum x*(p) of E(x, p), for J(x, p),
    /// dJ/dp = dJ/dp - lambda . d(dE/dx)/dp with H lambda = dJ/dx. One
    /// Hessian solve gives the derivative for every parameter, which is
    /// what inverse kinematics, design optimization and identification
    /// need. `shapes` covers the energy's and the objective's inputs.
    pub fn sensitivity(
        &self,
        shapes: &BTreeMap<String, Vec<usize>>,
        env: &Env,
        x: &Tensor,
        objective: (&Graph, V),
        params: &[&str],
        opt: &Options,
    ) -> Result<(f64, Vec<Tensor>), Error> {
        let (objective, of) = objective;
        let mut env = env.clone();
        env.insert(self.var.clone(), x.clone());
        let zeros = |name: &str| Tensor::zeros(&shapes[name]);
        // dJ/dx and the direct dJ/dp.
        let present = objective.input_names();
        let wrt: Vec<&str> = std::iter::once(self.var.as_str())
            .chain(params.iter().copied())
            .filter(|p| present.iter().any(|n| n == p))
            .collect();
        let jg = grad(objective, shapes, of, &wrt)?;
        let jo = eval(&jg, &env)?;
        let value = jo[0].item();
        let by_name: BTreeMap<&str, &Tensor> = wrt.iter().copied().zip(jo[1..].iter()).collect();
        let jx = by_name.get(self.var.as_str()).map(|t| (*t).clone()).unwrap_or_else(|| zeros(&self.var));
        // H lambda = dJ/dx.
        let lam = self.solve_h(&env, &jx, opt)?;
        // d(lambda . dE/dx)/dp.
        let mut mg = self.gradient.clone();
        let lname = format!("lam:{}", self.var);
        let l = mg.input(&lname);
        let gx = mg.outputs[1];
        let prod = mg.mul(gx, l);
        let s = mg.sum(prod);
        let mut s2 = shapes.clone();
        s2.insert(lname.clone(), shapes[&self.var].clone());
        let epresent = mg.input_names();
        let mp: Vec<&str> = params.iter().copied().filter(|p| epresent.iter().any(|n| n == p)).collect();
        let mut mixed: BTreeMap<&str, Tensor> = BTreeMap::new();
        if !mp.is_empty() {
            let mgg = grad(&mg, &s2, s, &mp)?;
            env.insert(lname, lam);
            let out = eval(&mgg, &env)?;
            for (p, t) in mp.iter().zip(out.into_iter().skip(1)) {
                mixed.insert(p, t);
            }
        }
        let mut res = Vec::new();
        for p in params {
            let mut d = by_name.get(p).map(|t| (*t).clone()).unwrap_or_else(|| zeros(p));
            if let Some(m) = mixed.get(p) {
                for (a, b) in d.data.iter_mut().zip(&m.data) {
                    *a -= b;
                }
            }
            res.push(d);
        }
        Ok((value, res))
    }

    /// Solve H y = b by conjugate gradients to a relative residual of 1e-12.
    fn solve_h(&self, env: &Env, b: &Tensor, opt: &Options) -> Result<Tensor, Error> {
        let n = b.data.len();
        let mut env = env.clone();
        let mut y = vec![0.0; n];
        let mut r = b.data.clone();
        let mut d = r.clone();
        let mut rr = dot(&r, &r);
        let stop = 1e-12 * rr.sqrt();
        for _ in 0..opt.max_cg.max(2 * n) {
            if rr.sqrt() <= stop {
                break;
            }
            env.insert(format!("v:{}", self.var), Tensor { shape: b.shape.clone(), data: d.clone() });
            let hd = eval(&self.hessian_vec, &env)?.remove(0).data;
            let curv = dot(&d, &hd);
            if curv <= 0.0 {
                return Err(Error::NoConvergence("the Hessian is not positive definite here".into()));
            }
            let alpha = rr / curv;
            y = axpy(&y, alpha, &d);
            r = axpy(&r, -alpha, &hd);
            let rr2 = dot(&r, &r);
            d = axpy(&r, rr2 / rr, &d);
            rr = rr2;
        }
        Ok(Tensor { shape: b.shape.clone(), data: y })
    }
}
