//! Transition domains, exit scopes and entry sets over the flat tables.
//!
//! This is a port of v6 `getEffectiveTargetStates`, `getTransitionDomain`,
//! `narrowParallelDomain`, `computeExitSet` and the entry-set part of
//! `microstep` (`addDescendantStatesToEnter`, `addAncestorStatesToEnter`) from
//! `packages/core/src/stateUtils.ts`, with v6's sets replaced by
//! [`StateSet`]s and tree walks by pre-order range checks.

use alloc::vec::Vec;
use core::ops::Range;

use crate::def::{Body, DefaultEntry};
use crate::{Kind, MachineDef, StateId, StateSet};

/// Runtime data the domain and entry computations need.
pub trait Resolver {
    /// The value of history state `history` before the current microstep
    /// (the snapshot's v6 `historyValue`), or `None` if it has none.
    fn history(&self, history: StateId) -> Option<&StateSet>;

    /// The value of history state `history` after the current microstep's
    /// exits recorded history. Defaults to [`history`](Self::history).
    fn recorded_history(&self, history: StateId) -> Option<&StateSet> {
        self.history(history)
    }

    /// Push the targets of the function initial transition of compound state
    /// `state` onto `out`. Called only for initial transitions with a
    /// [`Body::Function`] body. Push nothing if the function returned no
    /// target (v6 then enters no child).
    fn initial_targets(&mut self, state: StateId, out: &mut Vec<StateId>);
}

/// A [`Resolver`] with no history values and no function initials.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHistory;

impl Resolver for NoHistory {
    fn history(&self, _: StateId) -> Option<&StateSet> {
        None
    }

    fn initial_targets(&mut self, _: StateId, _: &mut Vec<StateId>) {}
}

/// Reusable buffers for [`MachineDef::resolve`] and [`MachineDef::enter_set`]. Keep one per machine
/// instance so steady-state resolution does not allocate.
#[derive(Clone, Debug, Default)]
pub struct Scratch {
    effective: StateSet,
    /// The effective targets in v6 insertion order.
    order: Vec<StateId>,
    stack: Vec<StateId>,
}

impl Scratch {
    /// Buffers sized for `def`.
    pub fn new(def: &MachineDef) -> Self {
        Scratch {
            effective: StateSet::with_capacity(def.state_count()),
            order: Vec::with_capacity(def.state_count()),
            stack: Vec::with_capacity(def.state_count()),
        }
    }
}

/// The domain and exit scope of one transition; see [`MachineDef::resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The transition domain. `None` is the whole machine.
    pub domain: Option<StateId>,
    /// Exited states are `config ∩ exit`. Empty when there are no targets.
    pub exit: Range<u32>,
}

impl MachineDef {
    /// The domain and exit scope of one selected transition (v6
    /// `getTransitionDomain` and `computeExitSet`).
    ///
    /// `targets` are the transition's targets as declared or returned by its
    /// function, possibly including history states, which are read with
    /// [`Resolver::history`]. Use the result for conflict resolution and for
    /// the exit set, then call [`enter_set`](Self::enter_set) once history
    /// has been recorded.
    pub fn resolve(
        &self,
        source: StateId,
        targets: &[StateId],
        reenter: bool,
        resolver: &impl Resolver,
        scratch: &mut Scratch,
    ) -> Resolved {
        let effective = &mut scratch.effective;
        effective.clear();
        self.effective_targets(targets, resolver, effective);
        let domain = self.transition_domain(source, targets, effective, reenter);
        let exit = if targets.is_empty() {
            0..0
        } else {
            self.exit_scope(source, domain, reenter)
        };
        Resolved { domain, exit }
    }

    /// Add the entry set of one transition to `enter` and its v6
    /// `statesForDefaultEntry` to `default_entry` (the per-transition body of
    /// v6 `enterStates`). `domain` comes from [`resolve`](Self::resolve).
    ///
    /// Both the effective targets that decide which ancestors are entered and
    /// the states a history state restores use [`Resolver::recorded_history`]
    /// (the values after this microstep's exits were recorded), so the entry
    /// set is a valid configuration (deviation D4). v6 uses the values from
    /// before the microstep for the ancestors, which can enter two children
    /// of a compound state. The domain from [`resolve`](Self::resolve) uses
    /// [`Resolver::history`]; it is the same either way, because a history
    /// value changes only when its parent is exited, and then the domain
    /// lies above the parent for the old and the new value alike. For a microstep
    /// with several transitions, call this for each in selection order with
    /// the same `enter` and `default_entry`, as v6 accumulates one
    /// `statesToEnter` set.
    #[allow(clippy::too_many_arguments)]
    pub fn enter_set(
        &self,
        source: StateId,
        targets: &[StateId],
        reenter: bool,
        domain: Option<StateId>,
        resolver: &mut impl Resolver,
        scratch: &mut Scratch,
        enter: &mut StateSet,
        default_entry: &mut StateSet,
    ) {
        let Scratch {
            effective,
            order,
            stack,
        } = scratch;
        effective.clear();
        order.clear();
        // D4: the effective targets that decide which ancestors are entered
        // use the same history values as the states entered: the values
        // after this microstep's exits recorded history.
        self.for_each_effective_in(targets, &|h| resolver.recorded_history(h), &mut |t| {
            if effective.insert(t) {
                order.push(t);
            }
        });
        Entry {
            def: self,
            resolver,
            stack,
            enter,
            marks: default_entry,
        }
        .add_transition(source, targets, order, domain, reenter);
    }

    /// Add the states entered when the machine starts (v6 `initialMicrostep`)
    /// to `enter`, and their v6 `statesForDefaultEntry` to `default_entry`.
    pub fn initial_entry(
        &self,
        resolver: &mut impl Resolver,
        scratch: &mut Scratch,
        enter: &mut StateSet,
        default_entry: &mut StateSet,
    ) {
        enter.insert(StateId::ROOT);
        Entry {
            def: self,
            resolver,
            stack: &mut scratch.stack,
            enter,
            marks: default_entry,
        }
        .add_descendants(StateId::ROOT);
    }

    /// v6 `getEffectiveTargetStates`: `targets` with each history state
    /// replaced by its recorded value or, without one, by the effective
    /// targets of its default transition. Adds them to `out`.
    pub fn effective_targets(
        &self,
        targets: &[StateId],
        resolver: &impl Resolver,
        out: &mut StateSet,
    ) {
        self.for_each_effective(targets, resolver, &mut |t| {
            out.insert(t);
        });
    }

    /// The effective targets in v6 order (declared order, history values in
    /// ascending order), possibly repeated.
    fn for_each_effective(
        &self,
        targets: &[StateId],
        resolver: &impl Resolver,
        f: &mut impl FnMut(StateId),
    ) {
        self.for_each_effective_in(targets, &|h| resolver.history(h), f);
    }

    /// [`for_each_effective`](Self::for_each_effective) with the history
    /// values given by `history`.
    fn for_each_effective_in<'r>(
        &self,
        targets: &[StateId],
        history: &dyn Fn(StateId) -> Option<&'r StateSet>,
        f: &mut impl FnMut(StateId),
    ) {
        for &t in targets {
            if !self.is_history(t) {
                f(t);
            } else if let Some(value) = history(t) {
                value.iter().for_each(&mut *f);
            } else if let Some(d) = self.history_default(t) {
                self.for_each_effective_in(self.transition_targets(d), history, f);
            }
        }
    }

    /// v6 `getTransitionDomain` for the v6 profile. `targets` are the declared
    /// targets and `effective` their [`effective targets`](Self::effective_targets).
    /// `None` is the whole machine.
    pub fn transition_domain(
        &self,
        source: StateId,
        targets: &[StateId],
        effective: &StateSet,
        reenter: bool,
    ) -> Option<StateId> {
        // A history target that restores the source itself must exit and
        // reenter the source.
        let restores_source_via_history =
            targets.iter().any(|&t| self.is_history(t)) && effective.contains(source);
        let bounds = effective.first().zip(effective.last());
        let within_source =
            bounds.is_none_or(|(lo, hi)| source <= lo && hi < self.subtree_end(source));
        if !restores_source_via_history && within_source {
            return Some(if reenter {
                source
            } else {
                self.narrow_parallel_domain(source, effective)
            });
        }
        let (lo, hi) = bounds.map_or((source, source), |(lo, hi)| {
            (lo.min(source), hi.max(source))
        });
        match self.proper_lca_of_bounds(lo, hi) {
            Some(lca) if reenter => Some(lca),
            Some(lca) => Some(self.narrow_parallel_domain(lca, effective)),
            None if reenter => None,
            None => Some(self.narrow_parallel_domain(StateId::ROOT, effective)),
        }
    }

    /// v6 `narrowParallelDomain`: while `domain` is parallel, descend into the
    /// region that contains every state in `targets` (a region contains
    /// itself).
    pub fn narrow_parallel_domain(&self, mut domain: StateId, targets: &StateSet) -> StateId {
        let bounds = targets.first().zip(targets.last());
        while self.kind(domain) == Kind::Parallel {
            let region = self
                .children(domain)
                .iter()
                .copied()
                .find(|&c| match bounds {
                    Some((lo, hi)) => c <= lo && hi < self.subtree_end(c),
                    None => true,
                });
            match region {
                Some(r) => domain = r,
                None => break,
            }
        }
        domain
    }

    /// The deepest state that is a strict ancestor of every member of
    /// `states`, as v6 `getTransitionDomain` searches it: `None` if `states`
    /// contains the root or is empty.
    pub fn proper_lca(&self, states: &StateSet) -> Option<StateId> {
        let (lo, hi) = states.first().zip(states.last())?;
        self.proper_lca_of_bounds(lo, hi)
    }

    /// [`proper_lca`](Self::proper_lca) of a set whose smallest member is `lo`
    /// and largest is `hi`. In pre-order, a state contains every member iff it
    /// contains both.
    fn proper_lca_of_bounds(&self, lo: StateId, hi: StateId) -> Option<StateId> {
        let mut a = self.parent(lo)?;
        loop {
            // `a` is an ancestor of `lo`, so `a < lo`; it contains every
            // member iff it contains the largest.
            if hi < self.subtree_end(a) {
                return Some(a);
            }
            a = self.parent(a)?;
        }
    }

    /// v6 `computeExitSet` for one transition with targets, as a range:
    /// exited states are `config ∩ exit_scope`. The strict descendants of the
    /// domain, plus the domain when the transition reenters its own source.
    pub fn exit_scope(
        &self,
        source: StateId,
        domain: Option<StateId>,
        reenter: bool,
    ) -> Range<u32> {
        match domain {
            None => 0..self.state_count() as u32,
            Some(d) if reenter && d == source => d.0..self.subtree_end(d).0,
            Some(d) => self.descendants(d),
        }
    }

    /// Compute `default_entry(s)` statically; `None` if it needs runtime data.
    pub(crate) fn compute_default_entry(
        &self,
        s: StateId,
        stack: &mut Vec<StateId>,
    ) -> Option<DefaultEntry> {
        let mut resolver = StaticResolver::default();
        let mut states = StateSet::with_capacity(self.state_count());
        let mut marks = StateSet::with_capacity(self.state_count());
        states.insert(s);
        Entry {
            def: self,
            resolver: &mut resolver,
            stack,
            enter: &mut states,
            marks: &mut marks,
        }
        .add_descendants(s);
        (!resolver.dynamic.get()).then_some(DefaultEntry {
            states,
            default_entry: marks,
        })
    }

    /// The static plan of a transition, if its entry set is static.
    pub(crate) fn compute_plan(
        &self,
        source: StateId,
        targets: &[StateId],
        reenter: bool,
        scratch: &mut Scratch,
    ) -> Option<crate::StaticPlan> {
        if targets.iter().any(|&t| self.is_history(t)) {
            return None;
        }
        let mut resolver = StaticResolver::default();
        let mut enter = StateSet::with_capacity(self.state_count());
        let mut marks = StateSet::with_capacity(self.state_count());
        let r = self.resolve(source, targets, reenter, &resolver, scratch);
        self.enter_set(
            source,
            targets,
            reenter,
            r.domain,
            &mut resolver,
            scratch,
            &mut enter,
            &mut marks,
        );
        let mut exit_set = StateSet::with_capacity(self.state_count());
        exit_set.insert_range(r.exit.clone());
        (!resolver.dynamic.get()).then_some(crate::StaticPlan {
            domain: r.domain,
            exit: r.exit,
            exit_set,
            enter,
            default_entry: marks,
        })
    }
}

/// Flags any need for runtime data.
#[derive(Default)]
struct StaticResolver {
    dynamic: core::cell::Cell<bool>,
}

impl Resolver for StaticResolver {
    fn history(&self, _: StateId) -> Option<&StateSet> {
        self.dynamic.set(true);
        None
    }

    fn recorded_history(&self, h: StateId) -> Option<&StateSet> {
        self.history(h)
    }

    fn initial_targets(&mut self, _: StateId, _: &mut Vec<StateId>) {
        self.dynamic.set(true);
    }
}

/// The v6 entry-set computation: `statesToEnter` is `enter`,
/// `statesForDefaultEntry` is `marks`.
struct Entry<'a, R: Resolver> {
    def: &'a MachineDef,
    resolver: &'a mut R,
    stack: &'a mut Vec<StateId>,
    enter: &'a mut StateSet,
    marks: &'a mut StateSet,
}

impl<R: Resolver> Entry<'_, R> {
    /// The per-transition loop body of v6 `enterStates`.
    fn add_transition(
        &mut self,
        source: StateId,
        targets: &[StateId],
        effective: &[StateId],
        domain: Option<StateId>,
        reenter: bool,
    ) {
        let def = self.def;
        for &t in targets {
            if !def.is_history(t) && (source != t || Some(source) != domain || reenter) {
                self.enter.insert(t);
                self.marks.insert(t);
            }
            self.add_descendants(t);
        }
        let reentrancy_domain = if source == StateId::ROOT && reenter {
            None
        } else {
            domain
        };
        for &s in effective {
            // getProperAncestors(s, domain), then the domain if it is parallel.
            if Some(s) != domain {
                let mut a = def.parent(s);
                while let Some(anc) = a {
                    if Some(anc) == domain {
                        break;
                    }
                    self.add_ancestor(anc, reentrancy_domain);
                    a = def.parent(anc);
                }
            }
            if let Some(d) = domain.filter(|&d| def.kind(d) == Kind::Parallel) {
                self.add_ancestor(d, reentrancy_domain);
            }
        }
        if !targets.is_empty() && reenter && domain == Some(source) {
            self.enter.insert(source);
        }
    }

    /// One iteration of v6 `addAncestorStatesToEnter`.
    fn add_ancestor(&mut self, anc: StateId, reentrancy_domain: Option<StateId>) {
        let def = self.def;
        if reentrancy_domain.is_none_or(|d| def.is_descendant(anc, d)) {
            self.enter.insert(anc);
        }
        if def.kind(anc) == Kind::Parallel {
            for &child in def.children(anc) {
                if !self.enter.intersects_range(def.descendants(child)) {
                    self.enter.insert(child);
                    self.add_descendants(child);
                }
            }
        }
    }

    /// v6 `addAncestorStatesToEnter(getProperAncestors(s, stop), undefined)`.
    fn add_ancestors_up_to(&mut self, s: StateId, stop: StateId) {
        let mut a = self.def.parent(s);
        while let Some(anc) = a.filter(|&a| a != stop) {
            self.add_ancestor(anc, None);
            a = self.def.parent(anc);
        }
    }

    /// v6 `addDescendantStatesToEnter`.
    fn add_descendants(&mut self, s: StateId) {
        let def = self.def;
        // Fast path: nothing below `s` is entered yet, so the expansion is the
        // precomputed one. It adds only strict descendants of `s`.
        if let Some(de) = def.default_entry(s)
            && !self.enter.intersects_range(def.descendants(s))
        {
            let had = self.enter.contains(s);
            self.enter.union_with(&de.states);
            if !had {
                self.enter.remove(s);
            }
            self.marks.union_with(&de.default_entry);
            return;
        }
        match def.kind(s) {
            Kind::History(_) => {
                let parent = def.parent(s).expect("history states are never the root");
                let base = self.stack.len();
                if let Some(value) = self.resolver.recorded_history(s) {
                    self.stack.extend(value.iter());
                    let top = self.stack.len();
                    for i in base..top {
                        let n = self.stack[i];
                        self.enter.insert(n);
                        self.add_descendants(n);
                    }
                    for i in base..top {
                        self.add_ancestors_up_to(self.stack[i], parent);
                    }
                    self.stack.truncate(base);
                } else if let Some(d) = def.history_default(s) {
                    self.marks.insert(parent);
                    let targets = def.transition_targets(d);
                    for &t in targets {
                        self.enter.insert(t);
                        self.add_descendants(t);
                    }
                    for &t in targets {
                        self.add_ancestors_up_to(t, parent);
                    }
                }
            }
            Kind::Compound => {
                let Some(init) = def.initial(s) else { return };
                let base = self.stack.len();
                match def.transition(init).body {
                    Body::Static { targets, .. } => {
                        self.stack.extend_from_slice(def.targets(targets))
                    }
                    Body::Function(_) => self.resolver.initial_targets(s, self.stack),
                }
                let top = self.stack.len();
                for i in base..top {
                    let t = self.stack[i];
                    if !def.is_history(t) {
                        self.enter.insert(t);
                    }
                }
                self.marks.insert(s);
                for i in base..top {
                    self.add_descendants(self.stack[i]);
                }
                for i in base..top {
                    self.add_ancestors_up_to(self.stack[i], s);
                }
                self.stack.truncate(base);
            }
            Kind::Parallel => {
                for &child in def.children(s) {
                    if !self.enter.intersects_range(def.descendants(child)) {
                        self.enter.insert(child);
                        self.marks.insert(child);
                        self.add_descendants(child);
                    }
                }
            }
            Kind::Atomic | Kind::Final | Kind::Choice => {}
        }
    }
}
