//! Repack: re-plan the storage of all live content at once.
//!
//! Ingest decides one file at a time, so the result depends on arrival
//! order and cannot see that a template will pay off over many future
//! files. Repack re-ingests live content into a fresh in-memory store,
//! largest first, re-offering every recorded derivation as a candidate, then
//! drops stored bytes wherever a recorded derivation rebuilds them. It does
//! this twice, with and without template induction (one template per
//! cluster of similar contents, generalized over all of them, recursively
//! over the templates and fillers themselves for as long as the evaluator
//! estimates a saving), and keeps the smaller plan. The plan is verified completely and replaces the old
//! representation only if it is smaller. Ids never change, so trees, commits
//! and refs are untouched.
//!
//! `concat` and `fill` derivations are storage plans and are replaced by the
//! re-plan; the literals, templates and fillers they read are not kept for
//! their own sake. Every other derivation (functions, container packing,
//! proposals recorded through `put_derivation`) is a fact: it is
//! re-recorded, and its inputs are kept.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::dict::{
    ABBREVIATED, DICT_REF, DICT_REF_LEN, MEASURE_LEVEL, STORE_LEVEL, block_frames, block_frames_at, framer, is_plain, object_tag,
    tree_content, zstd_frame,
};
use crate::group::{GROUP_REF_LEN, member_span};
use crate::ingest::derivation_size;
use crate::matcher::{self, Index};
use crate::repo::Cx;
use crate::{Arg, Derivation, Error, Id, MemStore, Object, Repo, Store, func, template};

/// Seed neighbours considered for each star centre.
const STAR_CANDIDATES: usize = 64;

/// Contents and their chosen encodings.
type Encodings = Vec<(Id, Vec<u8>)>;

#[derive(Debug, PartialEq, Eq)]
pub struct Repacked {
    /// Bytes of content and derivation objects before and after.
    pub before: usize,
    pub after: usize,
    /// False when the re-plan was not smaller and nothing changed.
    pub applied: bool,
}

/// Dictionary candidates re-planned in full per repack: the best estimate
/// only (E087). Each re-plan re-ingests the whole store, most of a repack's
/// CPU; with four best estimates plus the best of each construction, five
/// dictionaries were re-planned.
const DICT_SHORTLIST: usize = 1;

impl<S: Store + Sync> Repo<S> {
    /// Re-plan storage of all live content (applied only if smaller and
    /// verified), then rebuild the function library graph, and store a search
    /// index if it pays for the described search workload. Trees whose
    /// stored content the new plan no longer shares go back to object form
    /// (as before a re-plan), so a second repack finds nothing left (E060).
    pub fn repack(&mut self) -> Result<Repacked, Error> {
        self.deflate_memo = Some(Default::default());
        let repacked = self.repack_with_memo();
        self.deflate_memo = None;
        repacked
    }

    fn repack_with_memo(&mut self) -> Result<Repacked, Error> {
        // A repack of a store the last repack left unchanged, with the same
        // settings, would redo the same work and keep the same plan: repack
        // is a fixed point (E060). Skip it (E067).
        let unchanged = self.store.get_ref(REPACKED_REF)? == Some(self.repack_fingerprint()?);
        if unchanged {
            let bytes = self.content_bytes()?;
            return Ok(Repacked {
                before: bytes,
                after: bytes,
                applied: false,
            });
        }
        let repacked = self.replan_store()?;
        self.function_library()?;
        self.unshare_trees()?;
        self.move_trees()?;
        self.gc()?;
        // A search index, if it pays for the described workload (E065).
        let (_, roots) = self.reachable()?;
        let roots: Vec<Id> = roots
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.plan_search_index(&roots)?;
        let (current, done) = (
            self.store.get_ref(REPACKED_REF)?,
            self.repack_fingerprint()?,
        );
        self.store.set_ref(REPACKED_REF, current, done)?;
        Ok(repacked)
    }

    /// What a repack depends on: every stored id, every ref but
    /// `REPACKED_REF`, and the planner's settings. Stored encodings change
    /// only inside repack, so ids and refs capture every change between two.
    fn repack_fingerprint(&self) -> Result<Id, Error> {
        let mut h = blake3::Hasher::new();
        let mut ids = self.store.ids()?;
        ids.sort();
        for id in &ids {
            h.update(id.as_bytes());
        }
        let mut refs = self.store.refs()?;
        refs.sort();
        for (name, id) in refs.iter().filter(|(n, _)| n != REPACKED_REF) {
            h.update(name.as_bytes()).update(&[0]).update(id.as_bytes());
        }
        h.update(&self.read_weight.to_le_bytes())
            .update(&self.search_rate.to_le_bytes());
        for q in &self.search_sample {
            h.update(&(q.len() as u64).to_le_bytes()).update(q);
        }
        for id in &self.proposed_order {
            h.update(id.as_bytes());
        }
        // Only when set, so stores repacked before it existed keep their mark.
        if self.slow_codec_max != usize::MAX {
            h.update(b"slow_codec_max")
                .update(&self.slow_codec_max.to_le_bytes());
        }
        if self.group_size != crate::group::GROUP_SIZE {
            h.update(b"group_size")
                .update(&(self.group_size as u64).to_le_bytes());
        }
        if self.screen_trials {
            h.update(b"screen_trials");
        }
        if !self.short_trees {
            h.update(b"whole_trees");
        }
        if self.float_planes {
            h.update(b"float_planes");
        }
        if self.tensor_cuts {
            h.update(b"tensor_cuts");
        }
        if self.float_deltas {
            h.update(b"float_deltas");
        }
        if let Some(planner) = &self.planner {
            h.update(b"planner").update(planner.text().as_bytes());
        }
        Ok(Id::from_bytes(*h.finalize().as_bytes()))
    }

    fn replan_store(&mut self) -> Result<Repacked, Error> {
        self.unshare_trees()?;
        self.gc()?;
        let (_, roots) = self.reachable()?;
        let roots: Vec<Id> = roots
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let (mut content, mut runs) = self.closure(roots.clone(), |d| !func::is_plan(&d.func))?;
        // A recorded step's inputs (E441) stay with its output.
        self.add_runs(&mut content, &mut runs, |d| !func::is_plan(&d.func))?;
        let mut files: Vec<(Id, Vec<u8>)> = content
            .iter()
            .map(|id| Ok((*id, self.read_content(id)?)))
            .collect::<Result<_, Error>>()?;
        files.sort_by_key(|(id, bytes)| (Reverse(bytes.len()), *id));

        // Train only on what will be stored: content stored as bytes (content
        // rebuilt by a fact, e.g. a zip from its members, never is) and the
        // objects that outlive the re-plan (trees, commits, facts), whose
        // repeated content ids a dictionary can hold.
        let mut stored = Vec::new();
        for (id, bytes) in &files {
            if self.derivations(id)?.iter().all(|d| func::is_plan(&d.func)) {
                stored.push(bytes.as_slice());
            }
        }
        let structure = self.lasting_objects()?;
        stored.extend(structure.iter().map(|(_, o)| o.as_slice()));
        // Exact structure (templates) and statistics (a dictionary) compete
        // and combine differently per corpus: try each combination, keep the
        // smallest verified plan.
        // Plans are independent: build them in parallel, then compare them in
        // a fixed order, so the choice never depends on scheduling.
        let dicts = train_dictionaries(&stored, DICT_SHORTLIST);
        // Without a dictionary, re-planned without induction only (E090):
        // the plan a graph's reads need, at a quarter of the re-plans.
        // Induced templates are plans like any other: futile when even a
        // one-byte content's read work costs more than storing it plain
        // (E092: a plain encoding is at most one byte longer).
        let induce: &[bool] = if self.read_weight >= 2.0 {
            &[false]
        } else {
            &[false, true]
        };
        let mut options: Vec<(Option<&[u8]>, bool)> = (dicts.iter().map(|d| Some(d.as_slice())))
            .flat_map(|d| induce.iter().map(move |&i| (d, i)))
            .collect();
        options.push((None, false));
        if dicts.is_empty() && induce.len() > 1 {
            options.push((None, true));
        }
        let plans: Vec<Result<Repo<MemStore>, Error>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (options.iter())
                .map(|&(d, induce)| {
                    let (this, files) = (&*self, &files);
                    scope.spawn(move || this.replan(files, induce, d))
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().expect("planner panicked"))
                .collect()
        });
        let mut fresh: Option<(f64, Repo<MemStore>)> = None;
        for plan in plans {
            let plan = plan?;
            let cost = plan.plan_cost(&roots)?;
            if fresh.as_ref().is_none_or(|(best, _)| cost < *best) {
                fresh = Some((cost, plan));
            }
        }
        let (_, mut fresh) = fresh.expect("at least one plan");
        fresh.recompress(&roots)?;
        let (before, after) = (self.content_bytes()?, fresh.content_bytes()?);
        // Accept by the whole store, as the score counts it: the objects
        // that outlive the re-plan (trees, commits, graph chunks) move to the
        // new dictionary too, so their sizes change with it (E060).
        let (mut kept_now, mut kept_fresh) = (0, 0);
        for (id, canonical) in self.lasting_objects()? {
            if canonical.first() != Some(&b'D') {
                kept_now += self.store.read(&id)?.len();
                kept_fresh += fresh.encode_object(&canonical).len();
            }
        }
        if fresh.plan_cost(&roots)? + kept_fresh as f64 >= self.plan_cost(&roots)? + kept_now as f64
        {
            return Ok(Repacked {
                before,
                after: before,
                applied: false,
            });
        }
        let keep: HashSet<Id> = fresh.store.ids()?.into_iter().collect();
        // New objects first (the new dictionary, groups, contexts), made
        // durable, and only then replacements, which may name them: a
        // replacement written before what it names leaves the store
        // unreadable if the repack stops there (E310).
        //
        // Readers allow no chains, so a new frame whose context this store
        // still holds as a frame or a member (E448's frames: a content
        // framed at ingest that the plan stores plain and frames another
        // content against) cannot be read until that context is replaced
        // (E465). It goes in stored as is, names nothing, and takes its
        // planned encoding with the replacements, once its contexts are.
        let chained = |e: &[u8]| matches!(e.first(), Some(b'S' | b'Q' | b'M' | b'F'));
        let (mut new, mut replace) = (Vec::new(), Vec::new());
        for id in fresh.store.ids()? {
            let encoded = fresh.store.read(&id)?;
            if !self.store.has(&id) {
                let waits = (crate::dict::contexts(&encoded).iter())
                    .filter_map(|c| <[u8; 32]>::try_from(*c).ok().map(Id::from_bytes))
                    .any(|c| self.store.read_head(&c, 1).is_ok_and(|h| chained(&h)));
                if waits {
                    new.push((id, [&b"B"[..], &fresh.read_content(&id)?].concat()));
                    replace.push(id);
                } else {
                    new.push((id, encoded));
                }
            } else if self.store.read(&id)? != encoded {
                replace.push(id);
            } else {
                self.note_needs(&encoded);
            }
        }
        // Among new objects, what one names goes before it.
        while !new.is_empty() {
            // A derivation names its inputs and output, so it goes last.
            let derivation = |e: &[u8]| matches!(e.first(), Some(b'D' | b'd'));
            let others = new.iter().any(|(_, e)| !derivation(e));
            let waits: Vec<bool> = {
                let waiting: HashSet<&[u8]> = (new.iter())
                    .flat_map(|(id, _)| {
                        [DICT_REF_LEN, GROUP_REF_LEN, 32].map(|n| &id.as_bytes()[..n])
                    })
                    .collect();
                (new.iter())
                    .map(|(id, encoded)| {
                        (others && derivation(encoded))
                            || (waits_on(encoded).iter())
                                .any(|p| waiting.contains(p) && !id.as_bytes().starts_with(p))
                    })
                    .collect()
            };
            let (ready, rest): (Vec<_>, Vec<_>) =
                (new.into_iter().zip(waits)).partition(|(_, w)| !w);
            let (ready, rest): (Vec<_>, Vec<_>) = (
                ready.into_iter().map(|(o, _)| o).collect(),
                rest.into_iter().map(|(o, _)| o).collect(),
            );
            // Only a prefix shared by chance can leave none ready.
            let (ready, rest) = match ready.is_empty() {
                true => (rest, Vec::new()),
                false => (ready, rest),
            };
            for (id, encoded) in ready {
                self.store.write(id, &encoded)?;
                self.note_needs(&encoded);
            }
            new = rest;
        }
        self.store.sync()?;
        // Then replacements and garbage, in rounds, each only once the store
        // reads right after it (E310): readers allow no chains, so an object
        // becomes a member or a frame only once no stored frame reads it as
        // a context, and a frame names only contexts stored as neither; an
        // object is deleted only once nothing stored names it, derivations
        // before the contents they name.
        let refs: HashSet<Id> = self.store.refs()?.into_iter().map(|(_, id)| id).collect();
        let mut garbage = Vec::new();
        for id in self.store.ids()? {
            if !keep.contains(&id) && !refs.contains(&id) && self.is_content_or_derivation(&id)? {
                garbage.push(id);
            }
        }
        let mut replace = (replace.into_iter())
            .map(|id| Ok((id, fresh.store.read(&id)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        while !replace.is_empty() || !garbage.is_empty() {
            let (mut named, mut contexts, mut frames) = (
                crate::dict::Needed::default(),
                HashSet::new(),
                HashSet::new(),
            );
            for id in self.store.ids()? {
                let head = self.store.read_head(&id, 65)?;
                if chained(&head) {
                    frames.insert(id);
                }
                for c in crate::dict::contexts(&head) {
                    contexts.extend(c.try_into().ok().map(Id::from_bytes));
                }
                named.add(&head);
            }
            let ready = |(id, encoded): &(Id, Vec<u8>)| {
                (crate::dict::contexts(encoded).iter())
                    .filter_map(|c| <[u8; 32]>::try_from(*c).ok())
                    .all(|c| !frames.contains(&Id::from_bytes(c)))
                    && !(chained(encoded) && contexts.contains(id))
            };
            let (mut now, mut later): (Vec<_>, Vec<_>) = replace.into_iter().partition(ready);
            let (mut gone, mut wait): (Vec<_>, Vec<_>) =
                (garbage.into_iter()).partition(|id| !named.names(id) && !contexts.contains(id));
            // Only a cycle can leave nothing ready: then the rest, in order.
            if now.is_empty() && gone.is_empty() {
                (now, gone) = (std::mem::take(&mut later), std::mem::take(&mut wait));
            }
            for (id, encoded) in now {
                // The fresh plan may encode existing content more compactly
                // (e.g. against the new dictionary); both decode identically.
                self.store.replace(id, &encoded)?;
                self.note_needs(&encoded);
            }
            self.delete_readers_first(gone)?;
            (replace, garbage) = (later, wait);
        }
        if let Some((dict, _)) = fresh.dictionary() {
            let current = self.store.get_ref(DICT_REF)?;
            self.store.set_ref(DICT_REF, current, *dict)?;
        }
        self.reset_projections();
        // Objects the re-plan did not rebuild move to the new dictionary.
        self.level = STORE_LEVEL;
        for (id, canonical) in self.lasting_objects()? {
            let encoded = self.encode_object(&canonical);
            if self.store.read(&id)? != encoded {
                self.store.replace(id, &encoded)?;
                self.note_needs(&encoded);
            }
        }
        self.level = MEASURE_LEVEL;
        self.gc()?; // drop claims about content the new plan no longer holds
        Ok(Repacked {
            before,
            after,
            applied: true,
        })
    }

    /// A verified fresh store holding exactly `files` and what they need.
    fn replan(
        &self,
        files: &[(Id, Vec<u8>)],
        induce: bool,
        dict: Option<&[u8]>,
    ) -> Result<Repo<MemStore>, Error> {
        let mut fresh = Repo::new(MemStore::default());
        fresh.read_weight = self.read_weight;
        fresh.short_records = self.short_records;
        fresh.short_trees = self.short_trees;
        fresh.short_chunk_records = self.short_chunk_records;
        fresh.markup_layers = self.markup_layers;
        fresh.slow_codec_max = self.slow_codec_max;
        fresh.float_planes = self.float_planes;
        fresh.tensor_cuts = self.tensor_cuts;
        fresh.float_deltas = self.float_deltas;
        fresh.group_size = self.group_size;
        fresh.screen_trials = self.screen_trials;
        fresh.trial_threads = self.trial_threads;
        fresh.trial_log = self.trial_log.clone();
        fresh.planner = self.planner.clone();
        fresh.plan_log = self.plan_log.clone();
        fresh.deflate_memo = self.deflate_memo.clone();
        fresh.proposed_order = self.proposed_order.clone();
        if let Some(dict) = dict {
            fresh.set_dictionary(dict.to_vec())?;
        }
        let mut hints: HashMap<Id, Vec<Derivation>> = HashMap::new();
        for (id, _) in files {
            // Only facts: storage plans from earlier ingests would make the
            // re-plan depend on ingest order.
            let facts = self
                .derivations(id)?
                .into_iter()
                .filter(|d| !func::is_plan(&d.func))
                .collect();
            hints.insert(*id, facts);
        }
        if induce {
            induce_into(&mut fresh, files, &mut hints)?;
        }
        // A fact's inputs go in before its output, so the fact can be
        // verified as a candidate when the output is planned (E056).
        for (id, bytes) in inputs_first(files, &hints) {
            fresh.put_content_with(bytes, 0, &hints[id])?;
        }
        // Re-record facts whose inputs survived the re-plan.
        for (id, _) in files {
            for d in self.derivations(id)? {
                if !func::is_plan(&d.func)
                    && d.args
                        .iter()
                        .all(|a| fresh.has_content(&a.id()).unwrap_or(false))
                {
                    fresh.record(d)?;
                }
            }
        }
        fresh.drop_derivable_bytes(files)?;
        fresh.prune(files)?;
        fresh.group_small()?;
        for (id, bytes) in files {
            if fresh.read_content(id)? != *bytes {
                return Err(Error::Corrupt(*id));
            }
        }
        if !fresh.fsck()?.is_empty() {
            return Err(Error::Exec("repack: re-plan failed verification".into()));
        }
        Ok(fresh)
    }

    /// Delete everything `files` do not need (unused templates, fillers,
    /// literals and container members left over from rejected candidates).
    fn prune(&mut self, files: &[(Id, Vec<u8>)]) -> Result<(), Error> {
        let (content, records) =
            self.closure(files.iter().map(|(id, _)| *id).collect(), |_| true)?;
        let dict = self.dictionary().map(|(id, _)| *id);
        for id in self.store.ids()? {
            if !content.contains(&id) && !records.contains(&id) && Some(id) != dict {
                self.store.delete(&id)?;
            }
        }
        self.reset_projections();
        Ok(())
    }

    /// Delete stored bytes of content that a recorded derivation rebuilds
    /// without them, largest first. The derivation is already recorded, so
    /// each deletion saves the full stored size. Each deletion is checked against
    /// the current state, so everything stays reconstructible.
    fn drop_derivable_bytes(&mut self, files: &[(Id, Vec<u8>)]) -> Result<(), Error> {
        for (id, bytes) in files {
            if !self.store.has(id) {
                continue;
            }
            let stored = self.store.read(id)?.len() as f64;
            for d in self.derivations(id)? {
                let mut cx = Cx::default();
                cx.stack_guard(*id); // the derivation may not read `id` itself
                let rebuilt = self.eval(&d.func, &d.args, &mut cx);
                // Evaluator: the stored bytes saved must outweigh the decode
                // work now needed to rebuild them.
                if rebuilt.as_ref().is_ok_and(|b| b == bytes)
                    && stored > self.read_weight * cx.work as f64
                {
                    self.store.delete(id)?;
                    break;
                }
            }
        }
        self.reset_projections();
        Ok(())
    }

    /// A tree stored as content pays for its pointer only if that content
    /// is derived or shared; otherwise the tree goes back to object form
    /// (gc then drops the content). With `object_contexts` (E448), content
    /// stored as a frame, or that a frame is framed against, is kept as
    /// content too: in object form each version would be stored whole.
    fn unshare_trees(&mut self) -> Result<(), Error> {
        let mut used: HashSet<Id> = HashSet::new();
        self.each_derivations(|_, ds| {
            used.extend(ds.iter().flat_map(|d| d.args.iter().map(Arg::id)));
            Ok(())
        })?;
        let framed = self.framed_contents()?;
        for id in self.store.ids()? {
            if let Some(content) = tree_content(&self.store.read(&id)?)
                && self.store.has(&content)
                && !used.contains(&content)
                && !framed.contains(&content)
            {
                let encoded = self.encode_object(&self.read_object(&id)?);
                self.store.replace(id, &encoded)?;
                self.note_needs(&encoded);
            }
        }
        Ok(())
    }

    /// Trees stored in the other form than `short_trees` asks (E722) are
    /// stored again in that form. A plan is kept only if it costs less, so
    /// without this a store would keep the form it has.
    fn move_trees(&mut self) -> Result<(), Error> {
        let is_short = |e: &[u8]| matches!(e, [b't', m, ..] if m & ABBREVIATED != 0);
        for id in self.store.ids()? {
            let head = self.store.read_head(&id, 2)?;
            // Trees only, and not those stored as a content pointer.
            if object_tag(&head) != Some(b'T') || head == [b't', 2] || is_short(&head) == self.short_trees {
                continue;
            }
            let encoded = self.encode_object(&self.read_object(&id)?);
            if is_short(&encoded) == self.short_trees {
                self.store.replace(id, &encoded)?;
                self.note_needs(&encoded);
            }
        }
        Ok(())
    }

    /// With `object_contexts` (E448): contents stored as a frame, and the
    /// contents those frames are framed against. Empty otherwise.
    fn framed_contents(&self) -> Result<HashSet<Id>, Error> {
        let mut out = HashSet::new();
        if !self.object_contexts {
            return Ok(out);
        }
        for id in self.store.ids()? {
            let head = self.store.read_head(&id, 65)?;
            if head.first() == Some(&b'Q') {
                out.insert(id);
                for c in crate::dict::contexts(&head) {
                    out.extend(<[u8; 32]>::try_from(c).ok().map(Id::from_bytes));
                }
            }
        }
        Ok(out)
    }

    /// Canonical encodings of stored trees, commits, claims and fact
    /// derivations: the objects a re-plan keeps as they are. Trees stored as
    /// content are not among them: the re-plan covers that content.
    fn lasting_objects(&self) -> Result<Vec<(Id, Vec<u8>)>, Error> {
        let mut out = Vec::new();
        // E456: chunks stored as frames, and their bases, stay as they are.
        let pinned = self.direct_pinned()?;
        for id in self.store.ids()? {
            let encoded = self.store.read(&id)?;
            if object_tag(&encoded).is_none()
                || tree_content(&encoded).is_some()
                || pinned.contains(&id)
            {
                continue;
            }
            let canonical = self.read_object(&id)?;
            match Object::decode(&canonical)? {
                Object::Derivation(d) if func::is_plan(&d.func) => {}
                _ => out.push((id, canonical)),
            }
        }
        out.sort();
        Ok(out)
    }

    fn is_content_or_derivation(&self, id: &Id) -> Result<bool, Error> {
        let encoded = self.store.read(id)?;
        Ok(is_plain(&encoded) || object_tag(&encoded) == Some(b'D'))
    }

    /// Re-encode every plain frame and compressible object at
    /// `STORE_LEVEL`, keeping a new encoding only if it costs less: stored
    /// bytes + `read_weight` x decode time, where a group is decoded up to
    /// each member's end per member read and any other content whole per
    /// read; a content is read once, plus once per derivation
    /// naming it. Plans are compared at the fast `MEASURE_LEVEL`; only the one
    /// kept pays for the slow level. Decoded content is checked against its
    /// id first.
    pub(crate) fn recompress(&mut self, roots: &[Id]) -> Result<(), Error> {
        self.recompress_only(roots, None, &HashSet::new())
    }

    /// `recompress`, of the ids in `only` when given (E268), with only
    /// those contents as candidate contexts; ids in `keep` may be contexts
    /// but keep their encoding.
    pub(crate) fn recompress_only(
        &mut self,
        roots: &[Id],
        only: Option<&HashSet<Id>>,
        keep: &HashSet<Id>,
    ) -> Result<(), Error> {
        self.level = STORE_LEVEL;
        let dict = self.dictionary().map(|(id, _)| *id);
        let model = self.read_model(roots)?;
        let bases = self.related_bases(dict, only)?;
        let mut ids = self.store.ids()?;
        if let Some(only) = only {
            ids.retain(|id| only.contains(id));
        }
        ids.retain(|id| !keep.contains(id));
        let mut cheapest = self.cheapest_encodings(&ids, dict, &model)?;
        // E456: chunks stored as frames, and their bases, stay as they are.
        let pinned = self.direct_pinned()?;
        let (mut used, mut related) = (HashSet::new(), HashSet::new());
        let lens = TrialLens::default();
        let log = self.trial_log.as_ref().map(|_| std::sync::Mutex::new(Vec::new()));
        let cx = TrialCx { model: &model, bases: &bases, dict, lens: &lens, log: log.as_ref() };
        if self.trial_threads > 1 {
            self.speculate_trials(&ids, &cheapest, &cx)?;
        }
        for id in ids {
            let stored = self.store.read(&id)?;
            let encoded = match stored.first() {
                Some(b'B' | b'W' | b'Z' | b'Y') => {
                    let bytes = self.decode_plain(&id, &stored)?;
                    if Id::of_content(&bytes) != id {
                        return Err(Error::Corrupt(id));
                    }
                    let reads = model.reads(&id, bytes.len());
                    let encoded = match Some(id) == dict {
                        // A dictionary is never encoded against a dictionary.
                        true => zstd_frame(&bytes, &[], STORE_LEVEL)
                            .map_or(stored.clone(), |z| [&b"Z"[..], &z].concat()),
                        false => match cheapest.remove(&id) {
                            Some(encoded) => encoded,
                            None => self.encode_cheapest(&bytes, reads),
                        },
                    };
                    let (encoded, cost, chosen) =
                        self.trials(&id, &bytes, encoded, reads, &related, &used, &cx, false);
                    if let Some(refs) = chosen {
                        used.extend(refs);
                        related.insert(id);
                    }
                    if cost < self.cost(&stored, reads) {
                        self.store.replace(id, &encoded)?;
                        self.note_needs(&encoded);
                    } else {
                        related.remove(&id);
                    }
                    continue;
                }
                Some(_)
                    if object_tag(&stored).is_some()
                        && tree_content(&stored).is_none()
                        && !pinned.contains(&id) =>
                {
                    self.encode_object(&self.read_object(&id)?)
                }
                _ => continue,
            };
            if encoded.len() < stored.len() {
                self.store.replace(id, &encoded)?;
                self.note_needs(&encoded);
            }
        }
        if let (Some(path), Some(log)) = (&self.trial_log, log) {
            write_trial_log(path, &log.into_inner().expect("trial log"))?;
        }
        self.level = MEASURE_LEVEL;
        self.reset_projections();
        Ok(())
    }

    /// The cheapest of `encoded` and the costly trial encodings of plain
    /// content `id`: blocks for a group, or a frame with one or two related
    /// contents as its context. Returns the encoding, its cost and the
    /// contexts it uses. A store-level trial whose length a pass ahead
    /// (`speculate_trials`) recorded is not built again unless it wins;
    /// zstd's frames are deterministic, so the choices are the same either
    /// way. With `speculate` (that pass), nothing is logged.
    #[allow(clippy::too_many_arguments)]
    fn trials(
        &self,
        id: &Id,
        bytes: &[u8],
        mut encoded: Vec<u8>,
        reads: usize,
        related: &HashSet<Id>,
        used: &HashSet<Id>,
        cx: &TrialCx,
        speculate: bool,
    ) -> (Vec<u8>, f64, Option<Vec<Id>>) {
        let (model, bases, dict) = (cx.model, cx.bases, cx.dict);
        let mut cost = self.cost(&encoded, reads);
        let cheapest = encoded.len();
        // E390: with `screen_trials`, a trial is built at the store level
        // only if its fast estimate, scaled by this content's own
        // fast-to-store ratio, could win.
        let ratio = match self.screen_trials {
            true => {
                let dict = self.dictionary().map_or(&[][..], |(_, d)| d.as_slice());
                zstd_frame(bytes, dict, MEASURE_LEVEL).map(|z| encoded.len() as f64 / z.len().max(1) as f64)
            }
            false => None,
        };
        let hopeless = |fast: Option<usize>, extra: f64, cost: f64| {
            matches!((ratio, fast), (Some(r), Some(f))
                if f as f64 * r + extra >= cost * (1.0 + SCREEN_MARGIN))
        };
        // A store-level trial's body length and build time: recorded by a
        // pass ahead, or built now (the body kept too). `None`: zstd failed.
        let trial = |key: TrialKey, build: &dyn Fn() -> Option<Vec<u8>>| {
            if let Some(&(len, nanos)) = cx.lens.lock().expect("trial lens").get(&key) {
                return len.map(|l| (l, None, nanos));
            }
            let t = std::time::Instant::now();
            let body = build();
            let nanos = t.elapsed().as_nanos() as u64;
            cx.lens.lock().expect("trial lens").insert(key, (body.as_ref().map(Vec::len), nanos));
            body.map(|b| (b.len(), Some(b), nanos))
        };
        let log = |kind: &'static str, context: usize, refs: usize, best: f64, fast: Option<usize>,
                   built: Option<(usize, f64, u64)>| {
            if let (false, Some(log)) = (speculate, cx.log) {
                log.lock().expect("trial log").push(TrialRow {
                    kind,
                    len: bytes.len(),
                    cheapest,
                    reads,
                    events: model.events(id),
                    context,
                    refs,
                    best,
                    fast,
                    built,
                });
            }
        };
        // A group may instead be stored as blocks, each its own frame with
        // the dictionary: a member read decodes only the blocks it overlaps.
        if model.is_group(id)
            && let Some((dict_id, dict_bytes)) = self.dictionary()
        {
            for block in BLOCKS.into_iter().filter(|&b| b < bytes.len()) {
                let floor = self.read_weight * model.block_reads(id, bytes.len(), block) as f64;
                if floor >= cost {
                    continue;
                }
                let prefix = 1 + DICT_REF_LEN;
                let kind = if block == BLOCKS[0] { "block-4k" } else { "block-16k" };
                let fast = ratio.and_then(|_| block_frames_at(bytes, dict_bytes, block, MEASURE_LEVEL))
                    .map(|b| b.len() + prefix);
                if hopeless(fast, floor, cost) {
                    log(kind, 0, 0, cost, fast, None);
                    continue;
                }
                let build = || block_frames(bytes, dict_bytes, block);
                let Some((len, body, nanos)) = trial((*id, TrialKind::Block(block)), &build) else {
                    continue;
                };
                let k_cost = (prefix + len) as f64 + floor;
                log(kind, 0, 0, cost, fast, Some((prefix + len, k_cost, nanos)));
                if k_cost < cost
                    && let Some(body) = body.or_else(build)
                {
                    encoded = [&b"K"[..], &dict_id.as_bytes()[..DICT_REF_LEN], &body].concat();
                    cost = k_cost;
                }
            }
        }
        // Or with related stored content as the frame's context (E057), or
        // two complementary contents (E084): read costs their decoding too.
        // A context's read cost alone can rule it out: then no frame is
        // built (most contents when reads are heavy).
        let floor = |context: usize| self.read_weight * (reads + model.events(id) * context) as f64;
        let mut chosen = None;
        if Some(*id) != dict
            && !used.contains(id)
            && let Some(first) = bases.most_related(id, bytes, related)
            && floor(first.1.len()) < cost
        {
            let second = bases.complement(id, bytes, related, first);
            let options = [Some(vec![first]), second.map(|s| vec![first, s])];
            for refs in options.into_iter().flatten() {
                if floor(refs.iter().map(|b| b.1.len()).sum()) >= cost {
                    continue;
                }
                let context: Vec<u8> = refs.iter().flat_map(|b| b.1.clone()).collect();
                let extra = self.read_weight * (reads + model.events(id) * context.len()) as f64;
                let prefix = 1 + 32 * refs.len();
                let fast = ratio.and_then(|_| zstd_frame(bytes, &context, MEASURE_LEVEL))
                    .map(|z| z.len() + prefix);
                if hopeless(fast, extra, cost) {
                    log("context", context.len(), refs.len(), cost, fast, None);
                    continue;
                }
                let build = || zstd_frame(bytes, &context, STORE_LEVEL);
                let key = (*id, TrialKind::Context(refs.iter().map(|b| b.0).collect()));
                let Some((len, body, nanos)) = trial(key, &build) else {
                    continue;
                };
                let q_cost = (prefix + len) as f64 + extra;
                log("context", context.len(), refs.len(), cost, fast, Some((prefix + len, q_cost, nanos)));
                if q_cost < cost
                    && let Some(z) = body.or_else(build)
                {
                    let mut q = vec![if refs.len() == 1 { b'Q' } else { b'M' }];
                    refs.iter().for_each(|b| q.extend_from_slice(b.0.as_bytes()));
                    q.extend_from_slice(&z);
                    (encoded, cost) = (q, q_cost);
                    chosen = Some(refs.iter().map(|b| b.0).collect::<Vec<_>>());
                }
            }
        }
        // E463: float content as the XOR with an earlier version of
        // itself, in byte planes of the width that compresses best.
        if self.float_deltas
            && !speculate
            && Some(*id) != dict
            && !used.contains(id)
            && crate::planes::predict(bytes)
            && let Some((base, base_bytes)) = bases.floats.nearest(id, bytes, related)
        {
            let extra = self.read_weight * (reads + model.events(id) * base_bytes.len()) as f64;
            let delta = crate::planes::xor(bytes, base_bytes);
            let planes = |w: u8| crate::planes::split_w(&delta, w as usize);
            let fast =
                |w: u8| zstd_frame(&planes(w), &[], MEASURE_LEVEL).map_or(usize::MAX, |z| z.len());
            let w = crate::planes::DELTA_WIDTHS
                .into_iter()
                .min_by_key(|&w| (fast(w), w))
                .unwrap_or(4);
            if let Some(z) = zstd_frame(&planes(w), &[], STORE_LEVEL) {
                let (len, n) = (34 + z.len(), base_bytes.len());
                let f_cost = len as f64 + extra;
                log("float-delta", n, 1, cost, None, Some((len, f_cost, 0)));
                if f_cost < cost {
                    let mut f = vec![b'F'];
                    f.extend_from_slice(base.as_bytes());
                    f.push(w);
                    f.extend_from_slice(&z);
                    (encoded, cost) = (f, f_cost);
                    chosen = Some(vec![*base]);
                }
            }
        }
        (encoded, cost, chosen)
    }

    /// The pass ahead of `recompress_only`'s with `trial_threads` (E390):
    /// every plain content's trials, on that many threads, largest first,
    /// each as if no content were yet encoded against another. It keeps only
    /// each trial's length (in `cx.lens`): the real pass that follows builds
    /// a frame again only to keep it, and builds what this pass guessed
    /// differently (a context taken by a content before it).
    fn speculate_trials(
        &self,
        ids: &[Id],
        cheapest: &HashMap<Id, Vec<u8>>,
        cx: &TrialCx,
    ) -> Result<(), Error> {
        let mut plain = Vec::new();
        for id in ids.iter().filter(|&&id| Some(id) != cx.dict) {
            if let Some(encoded) = cheapest.get(id) {
                plain.push((Reverse(encoded.len()), *id));
            }
        }
        plain.sort();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let none = HashSet::new();
        let parts: Vec<Result<(), Error>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..self.trial_threads.min(plain.len()))
                .map(|_| {
                    let (plain, next, none) = (&plain, &next, &none);
                    scope.spawn(move || {
                        while let Some((_, id)) =
                            plain.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                        {
                            let bytes = self.decode_plain(id, &self.store.read(id)?)?;
                            let reads = cx.model.reads(id, bytes.len());
                            self.trials(id, &bytes, cheapest[id].clone(), reads, none, none, cx, true);
                        }
                        Ok(())
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().expect("trial worker panicked"))
                .collect()
        });
        parts.into_iter().collect()
    }

    /// `encode_cheapest` of every plain content but the dictionary, computed
    /// on all cores (E107): it is pure, so the result does not depend on
    /// scheduling, and it was most of a repack of real PDFs. Contexts
    /// (below) stay sequential: each choice depends on the ones before.
    fn cheapest_encodings(
        &self,
        ids: &[Id],
        dict: Option<Id>,
        model: &ReadModel,
    ) -> Result<HashMap<Id, Vec<u8>>, Error> {
        let mut plain = Vec::new();
        for id in ids.iter().filter(|&&id| Some(id) != dict) {
            let stored = self.store.read(id)?;
            if matches!(stored.first(), Some(b'B' | b'W' | b'Z' | b'Y')) {
                plain.push((Reverse(stored.len()), *id));
            }
        }
        // Largest first, each worker taking the next: one large content
        // must not leave the other cores idle.
        plain.sort();
        let next = std::sync::atomic::AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let parts: Vec<Result<Encodings, Error>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads.min(plain.len()))
                .map(|_| {
                    let (plain, next) = (&plain, &next);
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        while let Some((_, id)) =
                            plain.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                        {
                            let bytes = self.decode_plain(id, &self.store.read(id)?)?;
                            let reads = model.reads(id, bytes.len());
                            out.push((*id, self.encode_cheapest(&bytes, reads)));
                        }
                        Ok(out)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().expect("encoder panicked"))
                .collect()
        });
        let mut out = HashMap::new();
        for part in parts {
            out.extend(part?);
        }
        Ok(out)
    }

    /// How often each stored content is decoded when every root is read
    /// once (the score's read model, see `ReadModel`): a root once for
    /// itself, and any content once per read of each content whose read
    /// evaluates a derivation naming it (E059). A read evaluates no
    /// derivation of content stored plainly, else its first.
    pub(crate) fn read_model(&self, roots: &[Id]) -> Result<ReadModel, Error> {
        let mut readers: HashMap<Id, Vec<Id>> = HashMap::new();
        self.each_derivations(|output, ds| {
            if self.store.read(output).is_ok_and(|e| is_plain(&e)) {
                return Ok(());
            }
            // A read caches what it decodes, so a source named by several
            // arguments of one derivation is decoded once for it (E048).
            let sources: BTreeSet<Id> = ds
                .iter()
                .take(1)
                .flat_map(|d| d.args.iter().map(Arg::id))
                .collect();
            sources
                .into_iter()
                .for_each(|id| readers.entry(id).or_default().push(*output));
            Ok(())
        })?;
        let roots: HashSet<Id> = roots.iter().copied().collect();
        let mut times = HashMap::new();
        for id in readers.keys().chain(&roots) {
            read_times(*id, &roots, &readers, &mut times, 0);
        }
        let mut model = ReadModel {
            times,
            groups: HashMap::new(),
        };
        for id in self.store.ids()? {
            if let Some((group, start, end)) = member_span(&self.store.read(&id)?) {
                let span = (start, end, model.times(&id));
                model.groups.entry(group.to_vec()).or_default().push(span);
            }
        }
        Ok(model)
    }

    /// Stored bytes + `read_weight` x the measured cost of reading every
    /// root once: bytes decoded (weighted by codec) plus function work. The
    /// benchmark's own objective, measured rather than modelled (E059), so
    /// plans are chosen by it.
    pub(crate) fn plan_cost(&self, roots: &[Id]) -> Result<f64, Error> {
        let before = crate::dict::decode_cost();
        let mut work = 0;
        for id in roots {
            let mut cx = Cx::default();
            self.rebuild(id, &mut cx)?;
            work += cx.work;
        }
        let read = crate::dict::decode_cost() - before + work;
        Ok(self.content_bytes()? as f64 + self.read_weight * read as f64)
    }

    /// Contents stored plainly (not the dictionary) of at least
    /// `RELATED_MIN` bytes: the candidate contexts of "Q" encodings.
    fn related_bases(&self, dict: Option<Id>, only: Option<&HashSet<Id>>) -> Result<Bases, Error> {
        let mut bases = Bases::default();
        for id in self.store.ids()? {
            if only.is_some_and(|o| !o.contains(&id)) {
                continue;
            }
            let stored = self.store.read(&id)?;
            // E463: float content stored as planes ("V") is a float
            // delta's base too, never a "Q" context.
            let float_base = self.float_deltas && stored[0] == b'V';
            if !(matches!(stored[0], b'B' | b'W' | b'Z' | b'Y') || float_base) || Some(id) == dict {
                continue;
            }
            let bytes = self.decode_plain(&id, &stored)?;
            if Id::of_content(&bytes) != id {
                continue;
            }
            if self.float_deltas && crate::planes::predict(&bytes) {
                bases.floats.add(id, &bytes);
            }
            if float_base {
                continue;
            }
            if bytes.len() >= RELATED_MIN {
                for h in shingles(&bytes) {
                    bases.index.entry(h).or_default().push(bases.items.len());
                }
                bases.items.push((id, bytes));
            }
        }
        Ok(bases)
    }

    pub(crate) fn content_bytes(&self) -> Result<usize, Error> {
        let mut total = 0;
        for id in self.store.ids()? {
            if self.is_content_or_derivation(&id)? {
                total += self.store.read(&id)?.len();
            }
        }
        Ok(total)
    }
}

/// `files` (largest first) reordered so that every input of a hint comes
/// before the content it rebuilds: depth-first over hint arguments.
fn inputs_first<'a>(
    files: &'a [(Id, Vec<u8>)],
    hints: &HashMap<Id, Vec<Derivation>>,
) -> Vec<&'a (Id, Vec<u8>)> {
    let at: HashMap<Id, usize> = files
        .iter()
        .enumerate()
        .map(|(i, (id, _))| (*id, i))
        .collect();
    let (mut out, mut seen) = (Vec::with_capacity(files.len()), HashSet::new());
    fn visit<'a>(
        i: usize,
        files: &'a [(Id, Vec<u8>)],
        hints: &HashMap<Id, Vec<Derivation>>,
        at: &HashMap<Id, usize>,
        seen: &mut HashSet<usize>,
        out: &mut Vec<&'a (Id, Vec<u8>)>,
    ) {
        if !seen.insert(i) {
            return;
        }
        for d in hints.get(&files[i].0).into_iter().flatten() {
            for a in &d.args {
                if let Some(&j) = at.get(&a.id()) {
                    visit(j, files, hints, at, seen, out);
                }
            }
        }
        out.push(&files[i]);
    }
    for i in 0..files.len() {
        visit(i, files, hints, &at, &mut seen, &mut out);
    }
    out
}

/// Reads of `id` when every root is read once (see `Repo::read_model`),
/// memoised; a cycle or a chain past `STACK_GUARD` counts no further.
fn read_times(
    id: Id,
    roots: &HashSet<Id>,
    readers: &HashMap<Id, Vec<Id>>,
    memo: &mut HashMap<Id, usize>,
    depth: usize,
) -> usize {
    if let Some(&n) = memo.get(&id) {
        return n;
    }
    memo.insert(id, 0); // a cycle (malformed store) adds nothing
    let mut n = roots.contains(&id) as usize;
    if depth < crate::repo::STACK_GUARD {
        for r in readers.get(&id).into_iter().flatten() {
            n += read_times(*r, roots, readers, memo, depth + 1);
        }
    }
    memo.insert(id, n);
    n
}

/// Induce one template per cluster of similar `items`, offering each member
/// a `fill` hint. A cluster is kept only if the evaluator estimates it
/// shrinks storage (template + fillers + records, encoded, against the
/// members' own encodings). The templates and fillers kept are content too,
/// so they are clustered and templated again, with no fixed number of
/// levels: every kept level strictly shrinks the encoded total, so the
/// recursion ends. Ingest's cost comparison then decides which hints are
/// used; unused templates and fillers are pruned later.
fn induce_into(
    fresh: &mut Repo<MemStore>,
    items: &[(Id, Vec<u8>)],
    hints: &mut HashMap<Id, Vec<Derivation>>,
) -> Result<(), Error> {
    let mut artifacts: Vec<(Id, Vec<u8>)> = Vec::new();
    for group in template_groups(items) {
        let members: Vec<&[u8]> = group.iter().map(|&i| items[i].1.as_slice()).collect();
        let Some(t) = template::induce(&members) else {
            continue;
        };
        let t_id = Id::of_content(&t);
        let fitted: Vec<(usize, Vec<u8>)> = group
            .iter()
            .filter_map(|&i| template::fit(&t, &items[i].1).map(|f| (i, f)))
            .collect();
        let fill = |output, f| Derivation {
            output,
            func: func::fill(),
            args: vec![Arg::Whole(t_id), Arg::Whole(f)],
        };
        let before: usize = fitted
            .iter()
            .map(|(i, _)| fresh.encode_plain(&items[*i].1).len())
            .sum();
        let after: usize = fresh.encode_plain(&t).len()
            + fitted
                .iter()
                .map(|(i, f)| {
                    fresh.encode_plain(f).len()
                        + derivation_size(&fill(items[*i].0, Id::of_content(f)))
                })
                .sum::<usize>();
        if fitted.len() < 2 || after >= before {
            continue;
        }
        for (i, f) in fitted {
            hints
                .entry(items[i].0)
                .or_default()
                .push(fill(items[i].0, Id::of_content(&f)));
            artifacts.push((Id::of_content(&f), f));
        }
        artifacts.push((t_id, t));
    }
    if artifacts.is_empty() {
        return Ok(());
    }
    artifacts.sort_by_key(|(id, bytes)| (Reverse(bytes.len()), *id));
    artifacts.dedup_by_key(|(id, _)| *id);
    induce_into(fresh, &artifacts, hints)?;
    for (id, bytes) in &artifacts {
        fresh.put_content_with(bytes, 0, hints.get(id).map_or(&[][..], Vec::as_slice))?;
    }
    Ok(())
}

/// Star clusters (indices into `files`) of contents worth a shared template.
/// Largest unassigned content first becomes a centre; its seed neighbours
/// join if aligning with the centre shares more bytes than a `fill` record
/// costs. Stars avoid transitive chaining of unrelated contents, and the
/// test is absolute (shared bytes), so contents dominated by unique payload
/// still join when their boilerplate is shared.
fn template_groups(files: &[(Id, Vec<u8>)]) -> Vec<Vec<usize>> {
    let mut index = Index::default();
    for (id, bytes) in files {
        index.add(*id, bytes);
    }
    let position: HashMap<Id, usize> = files
        .iter()
        .enumerate()
        .map(|(i, (id, _))| (*id, i))
        .collect();
    let record = derivation_size(&Derivation {
        output: Id::of(b""),
        func: func::fill(),
        args: vec![Arg::Whole(Id::of(b"")), Arg::Whole(Id::of(b""))],
    });
    let mut assigned = vec![false; files.len()];
    let mut groups = Vec::new();
    for centre in 0..files.len() {
        if assigned[centre] {
            continue;
        }
        assigned[centre] = true;
        let mut group = vec![centre];
        for (n, _) in matcher::neighbors(&files[centre].1, &index, STAR_CANDIDATES).0 {
            let Some(&j) = position.get(&n) else { continue };
            if !assigned[j] && template::shared(&files[centre].1, &files[j].1) > record {
                assigned[j] = true;
                group.push(j);
            }
        }
        if group.len() >= 2 {
            groups.push(group);
        }
    }
    groups
}

/// Candidate zstd dictionaries for `samples`, each estimated to save more
/// than its own size: the `k` best estimates. Candidates are trained
/// (COVER, zstd's trainer), raw evenly spaced pieces of the samples
/// (relative Lempel-Ziv) and raw pieces of the most repeated content, at a
/// few sizes: no construction or size wins on every corpus (COVER can
/// return a tiny dictionary when asked for a large one). The estimate
/// ignores dedup; until E087 the best of each construction was also
/// re-planned in full, so the re-plans decided.
fn train_dictionaries(samples: &[&[u8]], k: usize) -> Vec<Vec<u8>> {
    let samples: Vec<&[u8]> = samples.iter().copied().filter(|b| !b.is_empty()).collect();
    let total: usize = samples.iter().map(|b| b.len()).sum();
    // Each sample's size without a dictionary, once for every candidate
    // (E109: the large samples of source archives were compressed again per
    // candidate).
    let Some(sizes) = alone_sizes(&samples).filter(|_| samples.len() >= 8) else {
        return vec![];
    };
    let alone: usize = sizes.iter().sum();
    // (estimate, construction, dictionary)
    let mut ranked = Vec::new();
    for size in [total / 100, total / 30, total / 10].map(|s| s.clamp(4096, 112_640)) {
        let built = [
            zstd::dict::from_samples(&samples, size).ok(),
            Some(raw_dictionary(&samples, size)),
            Some(repeat_dictionary(&samples, size)),
        ];
        for (construction, dict) in built.into_iter().enumerate() {
            if let Some(dict) = dict
                && let Some(cost) = dictionary_cost(&samples, &sizes, &dict).filter(|&c| c < alone)
                && !ranked.iter().any(|(_, _, d)| *d == dict)
            {
                ranked.push((cost, construction, dict));
            }
        }
    }
    ranked.sort();
    ranked.into_iter().take(k).map(|r| r.2).collect()
}

/// Estimated stored size of `samples` given `dict`: the dictionary plus each
/// sample's smallest encoding (`alone`: its size without one), a dictionary
/// encoding paying for the id it names.
fn dictionary_cost(samples: &[&[u8]], alone: &[usize], dict: &[u8]) -> Option<usize> {
    let mut given = framer(dict)?;
    let mut cost = dict.len();
    for (b, &z) in samples.iter().zip(alone) {
        cost += given
            .compress(b)
            .map_or(z, |d| (d.len() + DICT_REF_LEN).min(z));
    }
    Some(cost)
}

/// Each sample's smallest encoding without a dictionary.
fn alone_sizes(samples: &[&[u8]]) -> Option<Vec<usize>> {
    let mut alone = framer(&[])?;
    let mut size = |b: &[u8]| alone.compress(b).map_or(b.len(), |z| z.len().min(b.len()));
    Some(samples.iter().map(|b| size(b)).collect())
}

/// A raw-content dictionary: `size` bytes of 1 KiB pieces taken at even
/// steps through the samples (Hoobin, Puglisi and Zobel, PVLDB 2011).
fn raw_dictionary(samples: &[&[u8]], size: usize) -> Vec<u8> {
    const PIECE: usize = 1024;
    let joined = samples.concat();
    let step = (joined.len() / (size / PIECE).max(1)).max(PIECE);
    joined
        .chunks(step)
        .filter_map(|c| c.get(..PIECE))
        .take(size / PIECE)
        .flatten()
        .copied()
        .collect()
}

/// Seed positions and keys of `s` (the matcher's content-defined anchors).
fn seeds(s: &[u8]) -> impl Iterator<Item = (usize, u64)> + '_ {
    matcher::anchors(s).map(move |p| (p, matcher::seed_key(&s[p..p + matcher::SEED])))
}

/// A raw-content dictionary of the content that repeats most across
/// samples: 1 KiB pieces around the seeds found in the most samples, no
/// seed covered twice, the most shared last (zstd reaches the end of a
/// dictionary with the shortest offsets). Built from the corpus's repeats,
/// not from one sampling of it (Kuruppu, Puglisi and Zobel, SPIRE 2011),
/// and independent of sample order.
fn repeat_dictionary(samples: &[&[u8]], size: usize) -> Vec<u8> {
    const PIECE: usize = 1024;
    let mut found_in: HashMap<u64, usize> = HashMap::new();
    for s in samples {
        let keys: HashSet<u64> = seeds(s).map(|(_, k)| k).collect();
        keys.into_iter()
            .for_each(|k| *found_in.entry(k).or_default() += 1);
    }
    let mut pieces: Vec<(usize, &[u8], u64)> = Vec::new();
    for s in samples {
        for (p, k) in seeds(s) {
            if found_in[&k] > 1 {
                let start = p
                    .saturating_sub(PIECE / 2)
                    .min(s.len().saturating_sub(PIECE));
                pieces.push((found_in[&k], &s[start..(start + PIECE).min(s.len())], k));
            }
        }
    }
    pieces.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let (mut covered, mut chosen, mut len) = (HashSet::new(), Vec::new(), 0);
    for (_, piece, k) in pieces {
        if len + piece.len() > size || covered.contains(&k) {
            continue;
        }
        covered.extend(seeds(piece).map(|(_, k)| k));
        covered.insert(k);
        len += piece.len();
        chosen.push(piece);
    }
    chosen
        .iter()
        .rev()
        .flat_map(|p| p.iter().copied())
        .collect()
}

/// How often stored content is decoded when every file is read once: a
/// content once for itself plus once per derivation naming it (a
/// template per filled document, a slice source per sliced document); a
/// group up to each member's end per read of that member.
pub(crate) struct ReadModel {
    times: HashMap<Id, usize>,
    /// Per group prefix: each member's range and how often it is read.
    groups: HashMap<Vec<u8>, Vec<(usize, usize, usize)>>,
}

/// Names the fingerprint of the store as the last repack left it (E067).
/// The ref holds the fingerprint itself, not a stored object.
pub(crate) const REPACKED_REF: &str = "meta/repacked";

/// Smallest content worth a related-content context (E057).
const RELATED_MIN: usize = 2048;

/// Candidate contexts for "Q" encodings, indexed by shingle.
#[derive(Default)]
struct Bases {
    items: Vec<(Id, Vec<u8>)>,
    index: HashMap<u64, Vec<usize>>,
    /// E463: float contents, the candidate bases of "F" encodings.
    floats: FloatBases,
}

/// Values a float content's sketch samples (E463).
const FLOAT_SAMPLES: usize = 512;

/// Float contents by length, each with a sketch: the high byte of
/// `FLOAT_SAMPLES` 4-byte values taken evenly (sign and the top of the
/// exponent for float32; for float64, every other sample). A new version
/// of a tensor or vector table after an update keeps most of them, as
/// updates rarely move a value by a factor of two; the shingles of "Q" do
/// not see it, since every value's low bytes change. Two unrelated
/// contents of one distribution agree at a few samples in ten.
#[derive(Default)]
struct FloatBases {
    items: Vec<(Id, Vec<u8>, Vec<u8>)>,
    by_len: HashMap<usize, Vec<usize>>,
}

fn float_sketch(bytes: &[u8]) -> Vec<u8> {
    let n = bytes.len() / 4;
    (0..FLOAT_SAMPLES.min(n))
        .map(|k| bytes[4 * (k * n / FLOAT_SAMPLES.min(n)) + 3])
        .collect()
}

impl FloatBases {
    fn add(&mut self, id: Id, bytes: &[u8]) {
        let at = self.items.len();
        self.by_len.entry(bytes.len()).or_default().push(at);
        self.items.push((id, bytes.to_vec(), float_sketch(bytes)));
    }

    /// The stored float content of `bytes`' length whose sketch agrees
    /// with `bytes`' at the most samples, at least a third (not `id`, nor
    /// one already encoded against another).
    fn nearest(&self, id: &Id, bytes: &[u8], related: &HashSet<Id>) -> Option<(&Id, &[u8])> {
        let sketch = float_sketch(bytes);
        self.by_len
            .get(&bytes.len())?
            .iter()
            .map(|&i| &self.items[i])
            .filter(|(c, _, _)| c != id && !related.contains(c))
            .map(|(c, b, s)| (s.iter().zip(&sketch).filter(|(x, y)| x == y).count(), c, b))
            .filter(|(n, _, _)| 3 * n >= sketch.len())
            .max_by_key(|(n, c, _)| (*n, std::cmp::Reverse(**c)))
            .map(|(_, c, b)| (c, b.as_slice()))
    }
}

impl Bases {
    /// The candidate sharing the most shingles with `bytes` (not `id`
    /// itself, nor any content already encoded against another).
    fn most_related(&self, id: &Id, bytes: &[u8], related: &HashSet<Id>) -> Option<&(Id, Vec<u8>)> {
        if bytes.len() < RELATED_MIN {
            return None;
        }
        let mut shared: HashMap<usize, usize> = HashMap::new();
        for h in shingles(bytes) {
            for &i in self.index.get(&h).into_iter().flatten() {
                *shared.entry(i).or_default() += 1;
            }
        }
        let (i, _) = shared
            .into_iter()
            .filter(|&(i, _)| self.items[i].0 != *id && !related.contains(&self.items[i].0))
            .max_by_key(|&(i, n)| (n, std::cmp::Reverse(i)))?;
        Some(&self.items[i])
    }

    /// The candidate sharing the most of `bytes`' shingles that `first`
    /// lacks (greedy cover, E084): with `first` shaped like `bytes`, often
    /// the same words in another format.
    fn complement(
        &self,
        id: &Id,
        bytes: &[u8],
        related: &HashSet<Id>,
        first: &(Id, Vec<u8>),
    ) -> Option<&(Id, Vec<u8>)> {
        let covered = shingles(&first.1);
        let mut shared: HashMap<usize, usize> = HashMap::new();
        for h in shingles(bytes).difference(&covered) {
            for &i in self.index.get(h).into_iter().flatten() {
                *shared.entry(i).or_default() += 1;
            }
        }
        let (i, _) = shared
            .into_iter()
            .filter(|&(i, _)| {
                let c = &self.items[i].0;
                c != id && *c != first.0 && !related.contains(c)
            })
            .max_by_key(|&(i, n)| (n, std::cmp::Reverse(i)))?;
        Some(&self.items[i])
    }
}

/// Content-defined 16-byte shingles (about 1 in 16 positions), FNV-1a.
fn shingles(bytes: &[u8]) -> HashSet<u64> {
    bytes
        .windows(16)
        .map(|w| {
            w.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
                (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
            })
        })
        .filter(|h| h % 16 == 0)
        .collect()
}

/// Which store-level trial of a content (`TrialLens`): blocks of a size, or
/// a frame against these contexts.
#[derive(Clone, PartialEq, Eq, Hash)]
enum TrialKind {
    Block(usize),
    Context(Vec<Id>),
}

type TrialKey = (Id, TrialKind);

/// Store-level trial lengths (`None`: zstd failed) and build times, recorded
/// by `speculate_trials` and reused by `recompress_only`'s pass (E390).
type TrialLens = std::sync::Mutex<HashMap<TrialKey, (Option<usize>, u64)>>;

/// What `Repo::trials` reads besides the content itself.
struct TrialCx<'a> {
    model: &'a ReadModel,
    bases: &'a Bases,
    dict: Option<Id>,
    lens: &'a TrialLens,
    log: Option<&'a std::sync::Mutex<Vec<TrialRow>>>,
}

/// One trial of `recompress_only`, for `Repo::trial_log` (E390): the
/// content's length, its cheapest plain encoding's, how many bytes reading
/// every file once decodes from it and in how many reads, the context's
/// length and contents, the best cost before the trial, its fast estimate
/// when screened, and, when built, its length, cost and build time.
struct TrialRow {
    kind: &'static str,
    len: usize,
    cheapest: usize,
    reads: usize,
    events: usize,
    context: usize,
    refs: usize,
    best: f64,
    fast: Option<usize>,
    built: Option<(usize, f64, u64)>,
}

/// Append `rows` to the tab-separated trial log at `path`, with a header
/// line when the file is new.
fn write_trial_log(path: &std::path::Path, rows: &[TrialRow]) -> Result<(), Error> {
    use std::io::Write;
    let fresh = std::fs::metadata(path).map_or(true, |m| m.len() == 0);
    let mut out = String::new();
    if fresh {
        out.push_str("kind\tlen\tcheapest\treads\tevents\tcontext\trefs\tbest\tfast\tbuilt\tcost\twon\tnanos\n");
    }
    let opt = |v: Option<String>| v.unwrap_or_default();
    for r in rows {
        let (built, cost, won, nanos) = match r.built {
            Some((len, cost, nanos)) => (len.to_string(), format!("{cost:.1}"), (cost < r.best) as u8, nanos.to_string()),
            None => (String::new(), String::new(), 0, String::new()),
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.1}\t{}\t{}\t{}\t{}\t{}\n",
            r.kind, r.len, r.cheapest, r.reads, r.events, r.context, r.refs, r.best,
            opt(r.fast.map(|f| f.to_string())), built, cost, won, nanos
        ));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(out.as_bytes()))
        .map_err(Error::from)
}

/// Block sizes a group may be stored in (see `dict::block_frames`).
const BLOCKS: [usize; 2] = [4 * 1024, 16 * 1024];
/// How far a trial's fast estimate may miss the best encoding so far and
/// still be built at the store level (`Repo::screen_trials`, E390).
const SCREEN_MARGIN: f64 = 0.05;

impl ReadModel {
    pub(crate) fn times(&self, id: &Id) -> usize {
        self.times.get(id).copied().unwrap_or(0)
    }

    /// Bytes decoded from content `id` (of `len` bytes) to read every file
    /// once.
    pub(crate) fn reads(&self, id: &Id, len: usize) -> usize {
        match self.groups.get(&id.as_bytes()[..GROUP_REF_LEN]) {
            Some(spans) => spans.iter().map(|&(_, end, n)| end * n).sum(),
            None => len * self.times(id),
        }
    }

    /// How many times content `id` is decoded (from its start) when every
    /// file is read once: once per member read for a group.
    pub(crate) fn events(&self, id: &Id) -> usize {
        match self.groups.get(&id.as_bytes()[..GROUP_REF_LEN]) {
            Some(spans) => spans.iter().map(|&(_, _, n)| n).sum(),
            None => self.times(id),
        }
    }

    fn is_group(&self, id: &Id) -> bool {
        self.groups.contains_key(&id.as_bytes()[..GROUP_REF_LEN])
    }

    /// Bytes decoded from group `id` (of `len` bytes) stored in blocks of
    /// `block` bytes: each member read decodes the blocks it overlaps.
    pub(crate) fn block_reads(&self, id: &Id, len: usize, block: usize) -> usize {
        let spans = self.groups.get(&id.as_bytes()[..GROUP_REF_LEN]);
        let covered = |s: usize, e: usize| (e.div_ceil(block) * block).min(len) - s / block * block;
        spans.map_or(len * self.times(id), |spans| {
            spans.iter().map(|&(s, e, n)| covered(s, e) * n).sum()
        })
    }
}

/// The id prefixes an encoding cannot be read without: what `needs` names,
/// and the content a tree or graph chunk stored as `t 2`/`g 2` points to.
fn waits_on(encoded: &[u8]) -> Vec<&[u8]> {
    let mut out = crate::dict::needs(encoded);
    if let [b'a'..=b'z', 2, content @ ..] = encoded {
        out.extend(content.get(..32));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repack of a store the last repack left unchanged is skipped; any
    /// change to the store makes the next repack run again (E067).
    #[test]
    fn repack_skips_an_unchanged_store() {
        let mut repo = Repo::new(MemStore::default());
        let commit = |repo: &mut Repo<MemStore>, text: &[u8]| {
            let id = repo.put_content(text).unwrap().id;
            let entry = crate::TreeEntry {
                name: "a".into(),
                kind: crate::Kind::File,
                id,
            };
            let tree = repo.put(&Object::tree(vec![entry]).unwrap()).unwrap();
            repo.commit("main", tree, "").unwrap();
        };
        commit(&mut repo, &b"some text that repeats; ".repeat(50));
        repo.repack().unwrap();
        let done = repo.store.get_ref(REPACKED_REF).unwrap();
        assert_eq!(done, Some(repo.repack_fingerprint().unwrap()));
        let ids = repo.store.ids().unwrap();
        repo.repack().unwrap();
        assert_eq!(
            repo.store.ids().unwrap(),
            ids,
            "a skipped repack changes nothing"
        );
        commit(&mut repo, &b"other text that repeats; ".repeat(50));
        assert_ne!(Some(repo.repack_fingerprint().unwrap()), done);
        repo.repack().unwrap();
        assert_ne!(repo.store.get_ref(REPACKED_REF).unwrap(), done);
    }

    /// A fact's inputs are planned before the content it rebuilds, whatever
    /// their sizes, so the fact can be verified as a candidate then (E056).
    #[test]
    fn replan_puts_fact_inputs_first() {
        let (big, small, other) = (
            Id::of_content(b"big"),
            Id::of_content(b"s"),
            Id::of_content(b"o"),
        );
        let files = vec![
            (big, vec![0; 30]),
            (other, vec![0; 20]),
            (small, vec![0; 10]),
        ];
        let fact = Derivation {
            output: big,
            func: func::concat(),
            args: vec![Arg::Whole(small)],
        };
        let hints = HashMap::from([(big, vec![fact]), (other, vec![]), (small, vec![])]);
        let order: Vec<Id> = inputs_first(&files, &hints)
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(order, vec![small, big, other]);
    }

    /// A source named by several arguments of one derivation is decoded
    /// once when that derivation is read (reads cache what they decode), so
    /// the read model counts it once (E048).
    #[test]
    fn read_model_counts_a_source_once_per_derivation() {
        let mut repo = Repo::new(MemStore::default());
        let source = repo.put_content(b"0123456789abcdefghij").unwrap().id;
        let range = |start, len| Arg::Range {
            id: source,
            start,
            len,
        };
        let out = b"0123cdefgh";
        let args = vec![range(0, 4), range(12, 6)];
        repo.put_derivation(out, func::concat(), args)
            .unwrap()
            .unwrap();
        let out = Id::of_content(out);
        assert_eq!(repo.read_model(&[source, out]).unwrap().times(&source), 2);
    }

    /// Recompression at the storing level keeps every content readable,
    /// never grows an encoding, and keeps the dictionary itself out of
    /// dictionary encodings (decoding never chains).
    #[test]
    fn recompress_shrinks_and_keeps_the_dictionary_plain() {
        let mut repo = Repo::new(MemStore::default());
        let docs: Vec<Vec<u8>> = (0..60)
            .map(|i| {
                format!(
                    "entry {i}: {}\n",
                    "shared words for the dictionary ".repeat(4 + i % 9)
                )
                .into_bytes()
            })
            .collect();
        let sizes: Vec<usize> = docs.iter().map(Vec::len).collect();
        let dict = zstd::dict::from_continuous(&docs.concat(), &sizes, 2048).unwrap();
        let dict_id = repo.set_dictionary(dict).unwrap();
        let ids: Vec<Id> = docs
            .iter()
            .map(|d| repo.put_content(d).unwrap().id)
            .collect();
        let size = |repo: &Repo<MemStore>, id: &Id| repo.store.read(id).unwrap().len();
        let before: Vec<usize> = ids.iter().map(|id| size(&repo, id)).collect();
        repo.recompress(&ids).unwrap();
        assert!(matches!(repo.store.read(&dict_id).unwrap()[0], b'B' | b'Z'));
        for ((id, d), b) in ids.iter().zip(&docs).zip(before) {
            assert_eq!(&repo.read_content(id).unwrap(), d);
            assert!(size(&repo, id) <= b);
        }
        assert_eq!(repo.level, MEASURE_LEVEL);
    }

    /// E390: screened trials still repack to a store that reads back
    /// exactly and passes fsck, and it is marked apart from an unscreened one.
    #[test]
    fn screened_trials_repack_to_an_exact_store() {
        let page = |i: usize| {
            format!(
                "<page><title>Page {i}</title><text>{} [[Page {}]] {}</text></page>\n",
                "shared wiki prose about rivers and towns ".repeat(3 + i % 11),
                i / 3,
                (0..i % 40).map(|k| format!("w{}", k * i % 97)).collect::<Vec<_>>().join(" ")
            )
            .into_bytes()
        };
        let pages: Vec<Vec<u8>> = (0..300).map(page).collect();
        let mut fingerprints = Vec::new();
        for screen in [false, true] {
            let mut repo = Repo::new(MemStore::default());
            repo.screen_trials = screen;
            let ids: Vec<Id> = (pages.iter())
                .map(|p| repo.put_content(p).unwrap().id)
                .collect();
            let entries = (ids.iter().enumerate())
                .map(|(i, id)| crate::TreeEntry {
                    name: format!("{i:04}.xml"),
                    kind: crate::Kind::File,
                    id: *id,
                })
                .collect();
            let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
            repo.commit("main", tree, "pages").unwrap();
            fingerprints.push(repo.repack_fingerprint().unwrap());
            repo.repack().unwrap();
            for (id, p) in ids.iter().zip(&pages) {
                assert_eq!(&repo.read_content(id).unwrap(), p);
            }
            assert!(repo.fsck().unwrap().is_empty());
        }
        assert_ne!(fingerprints[0], fingerprints[1]);
    }

    /// E390: trials run ahead on several threads leave every stored object
    /// as the sequential pass does, with screening off and on, and the trial
    /// log gets a line per trial.
    #[test]
    fn parallel_trials_store_the_same_bytes() {
        let page = |i: usize| {
            format!(
                "<page><title>Page {i}</title><text>{} [[Page {}]] {}</text></page>\n",
                "shared wiki prose about rivers and towns ".repeat(40 + i % 29),
                i / 3,
                (0..i % 60).map(|k| format!("w{}", k * i % 97)).collect::<Vec<_>>().join(" ")
            )
            .into_bytes()
        };
        let pages: Vec<Vec<u8>> = (0..400).map(page).collect();
        let dir = std::env::temp_dir().join(format!("ikam-trial-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for screen in [false, true] {
            let mut stores = Vec::new();
            for threads in [0, 4] {
                let mut repo = Repo::new(MemStore::default());
                repo.screen_trials = screen;
                repo.trial_threads = threads;
                let log = dir.join(format!("{screen}-{threads}.tsv"));
                let _ = std::fs::remove_file(&log);
                repo.trial_log = Some(log.clone());
                let ids: Vec<Id> = (pages.iter())
                    .map(|p| repo.put_content(p).unwrap().id)
                    .collect();
                let entries = (ids.iter().enumerate())
                    .map(|(i, id)| crate::TreeEntry {
                        name: format!("{i:04}.xml"),
                        kind: crate::Kind::File,
                        id: *id,
                    })
                    .collect();
                let tree = repo.put(&Object::tree(entries).unwrap()).unwrap();
                repo.commit("main", tree, "pages").unwrap();
                repo.repack().unwrap();
                for (id, p) in ids.iter().zip(&pages) {
                    assert_eq!(&repo.read_content(id).unwrap(), p);
                }
                assert!(repo.fsck().unwrap().is_empty());
                let mut objects: Vec<(Id, Vec<u8>)> = (repo.store.ids().unwrap().into_iter())
                    .map(|id| (id, repo.store.read(&id).unwrap()))
                    .collect();
                objects.sort();
                let lines = std::fs::read_to_string(&log).unwrap().lines().count();
                assert!(lines > 1, "a header and at least one trial");
                stores.push((objects, lines));
            }
            assert_eq!(stores[0], stores[1]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Ingest is greedy, so pair templates may overfit; induction finds one
    /// template generalized over the whole cluster, and no document keeps
    /// its bytes.
    #[test]
    fn induction_shares_one_template_across_a_cluster() {
        let invoice = |n: u32| -> Vec<u8> {
            (0..20u32)
                .map(|k| {
                    let v = (n.wrapping_mul(2654435761) ^ k.wrapping_mul(40503)) % 100_000;
                    format!("<section id=\"{k}\"><label>Line item {k}: standard terms and conditions apply; see master agreement clause {k}.</label><value>{v:x}</value></section>\n")
                })
                .collect::<String>()
                .into_bytes()
        };
        let files: Vec<(Id, Vec<u8>)> = (0..30)
            .map(invoice)
            .map(|d| (Id::of_content(&d), d))
            .collect();
        let plan = Repo::new(MemStore::default())
            .replan(&files, true, None)
            .unwrap();
        let templates: Vec<Id> = files
            .iter()
            .map(|(id, _)| {
                let d = plan.derivations(id).unwrap();
                d.into_iter()
                    .find(|d| d.func == func::fill())
                    .expect("fill")
                    .args[0]
                    .id()
            })
            .collect();
        assert!(
            templates.iter().all(|t| *t == templates[0]),
            "one shared template"
        );
        assert!(
            files.iter().all(|(id, _)| !plan.store().has(id)),
            "no document keeps its bytes"
        );
    }

    /// The repeat dictionary depends on the samples, not their order, and
    /// holds only content found in more than one sample.
    #[test]
    fn repeat_dictionary_ignores_sample_order() {
        let shared = (0..400)
            .map(|i| format!("shared clause {i}; "))
            .collect::<String>();
        let docs: Vec<Vec<u8>> = (0..12)
            .map(|n| format!("{shared} unique text {}", "x".repeat(n * 97)).into_bytes())
            .collect();
        let forward: Vec<&[u8]> = docs.iter().map(Vec::as_slice).collect();
        let backward: Vec<&[u8]> = forward.iter().rev().copied().collect();
        let dict = repeat_dictionary(&forward, 8192);
        assert!(!dict.is_empty() && dict.len() <= 8192);
        assert_eq!(dict, repeat_dictionary(&backward, 8192));
        assert!(repeat_dictionary(&forward[..1], 8192).is_empty());
    }

    /// Templates and fillers are content too, so induction templates them
    /// again, with no fixed number of levels: in the induced plan for a
    /// revision history, some template or filler list is itself a fill.
    #[test]
    fn induction_layers_templates_without_a_level_limit() {
        let spec = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/ikam/ikam-sheet-specification.md");
        let mut docs = vec![std::fs::read_to_string(spec).unwrap()];
        for i in 1..=20usize {
            let mut lines: Vec<String> = docs.last().unwrap().lines().map(String::from).collect();
            let k = (i * 37) % lines.len();
            lines[k].push_str(&format!(" (edit {i})"));
            let mut v = lines.join("\n") + "\n";
            if i % 5 == 0 {
                v.push_str(&format!(
                    "\n## Added section {i}\nNew text for revision {i}.\n"
                ));
            }
            docs.push(v);
        }
        let files: Vec<(Id, Vec<u8>)> = docs
            .into_iter()
            .map(|d| (Id::of_content(d.as_bytes()), d.into_bytes()))
            .collect();
        let plan = Repo::new(MemStore::default())
            .replan(&files, true, None)
            .unwrap();
        let fill_of = |id: &Id| {
            plan.derivations(id)
                .unwrap()
                .into_iter()
                .find(|d| d.func == func::fill())
        };
        let level1: Vec<Id> = files
            .iter()
            .filter_map(|(id, _)| fill_of(id))
            .flat_map(|d| d.args.into_iter().map(|a| a.id()))
            .collect();
        assert!(!level1.is_empty(), "revisions use templates");
        assert!(
            level1.iter().any(|part| fill_of(part).is_some()),
            "some template or fillers are themselves templated"
        );
    }
}
