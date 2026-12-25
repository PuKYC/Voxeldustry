//! The interpreter: macrosteps, selection, microsteps, rollback (design §6.3).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;
use core::time::Duration;

use plusthree_ir::{Body, Delay, Kind, Resolver, StateId, StateSet, TransitionId, TriggerKey};

use crate::actor::ActorEnv;
use crate::args::{Args, Enq, Op, Patch};
use crate::effects::{
    Effect, Effects, Microstep, MicrostepKind, Observer, Scratch, Sel, Taken, TimerUndo, Undo,
};
use crate::machine::Machine;
use crate::snapshot::{Snapshot, Status};
use crate::types::{
    Context, DoneData, Envelope, Event, ExecError, LogicalTimer, StateInput, TimerEvent, TimerKey,
    Types,
};

/// What a macrostep did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A transition was taken, an effect was produced, or the snapshot changed.
    Handled,
    /// Nothing happened; the snapshot is unchanged (v6 `isUnhandled`).
    Unhandled,
    /// An execution error was not recovered: the status is now
    /// [`Status::Error`].
    Errored,
}

type Res<T, R> = Result<R, ExecError<<T as Types>::Error>>;

/// The first input of a macrostep.
pub(crate) enum First<T: Types> {
    Init(Arc<T::Input>),
    Timer(TimerEvent<T>),
    Event(Envelope<T>),
    Error(Envelope<T>),
}

impl<T: Types> Machine<T> {
    /// Create an instance: build the context from `input`, enter the initial
    /// configuration and run the initial macrostep, writing its effects to
    /// `fx` (cleared first). An unrecovered error in
    /// that macrostep leaves the snapshot with [`Status::Error`]; an error
    /// from the context factory is returned.
    pub fn initial(&self, input: T::Input, fx: &mut Effects<T>) -> Result<Snapshot<T>, T::Error> {
        self.initial_with(input, fx, &(), &mut ())
    }

    /// [`initial`](Self::initial) for a machine running in an actor system
    /// described by `env` (`&()` outside a system), with an [`Observer`]
    /// (`&mut ()` for none).
    pub fn initial_with(
        &self,
        input: T::Input,
        fx: &mut Effects<T>,
        env: &dyn ActorEnv,
        obs: &mut impl Observer<T>,
    ) -> Result<Snapshot<T>, T::Error> {
        let context = (self.context)(&input)?;
        let mut snap = Snapshot {
            status: Status::Active,
            config: StateSet::with_capacity(self.def.state_count()),
            context,
            history: Vec::new(),
            timers: Vec::new(),
            output: None,
            error: None,
            next_seq: 0,
            children: Vec::new(),
            actor_ids: Vec::new(),
            state_inputs: Vec::new(),
        };
        self.macrostep(&mut snap, First::Init(Arc::new(input)), fx, env, obs);
        Ok(snap)
    }

    /// Process one external event to completion, in place. `fx` receives the
    /// macrostep's effects (it is cleared first).
    pub fn step(&self, snap: &mut Snapshot<T>, event: T::Event, fx: &mut Effects<T>) -> Outcome {
        self.macrostep(snap, First::Event(Envelope::Event(event)), fx, &(), &mut ())
    }

    /// Deliver a due timer (v6 `xstate.timer`): remove it from the snapshot
    /// and process what it raises. `key` is the [`LogicalTimer::key`] of an
    /// [`Effect::Schedule`] this machine emitted: the host starts a timer
    /// for each `Schedule`, drops it on [`Effect::Cancel`], and calls `fire`
    /// when it is due. Unknown keys are unhandled. `fx` is cleared first,
    /// as for [`step`](Self::step).
    pub fn fire(&self, snap: &mut Snapshot<T>, key: &TimerKey, fx: &mut Effects<T>) -> Outcome {
        self.fire_with(snap, key, fx, &(), &mut ())
    }

    /// [`fire`](Self::fire) for a machine running in an actor system
    /// described by `env` (`&()` outside a system), with an [`Observer`]
    /// (`&mut ()` for none).
    pub fn fire_with(
        &self,
        snap: &mut Snapshot<T>,
        key: &TimerKey,
        fx: &mut Effects<T>,
        env: &dyn ActorEnv,
        obs: &mut impl Observer<T>,
    ) -> Outcome {
        clear(&mut fx.list);
        if snap.status != Status::Active {
            return Outcome::Unhandled;
        }
        let Some(i) = snap.timers.iter().position(|t| &t.key == key) else {
            return Outcome::Unhandled;
        };
        // D7: the timer is consumed before the journal starts, so a recovered
        // error does not bring it back.
        let timer = snap.timers.remove(i);
        self.macrostep(snap, First::Timer(timer.event), fx, env, obs)
    }

    /// The pure form of [`step`](Self::step): clone the snapshot and step the
    /// clone (v6 `transition`).
    pub fn transition(&self, snap: &Snapshot<T>, event: T::Event) -> (Snapshot<T>, Vec<Effect<T>>)
    where
        T::Error: Clone,
    {
        let mut next = snap.clone();
        let mut fx = Effects::new();
        self.step(&mut next, event, &mut fx);
        (next, fx.list)
    }

    /// Whether `event` would take a transition that changes state, patches
    /// the context or enqueues something (v6 `can`). Runs selection only.
    pub fn can(&self, snap: &Snapshot<T>, event: &T::Event) -> bool {
        if snap.status != Status::Active {
            return false;
        }
        let mut scratch = Scratch::default();
        let ev = Envelope::Event(event.clone());
        let mut sel = Selector {
            m: self,
            snap,
            s: &mut scratch,
            env: &(),
        };
        if sel.select(&ev).is_err() {
            return false;
        }
        for i in 0..sel.s.taken.len() {
            if !sel.s.taken[i].targets.is_empty() {
                return true;
            }
            if sel.eval_content(i, &ev).is_err() {
                return false;
            }
            let x = &sel.s.sel[i];
            if x.patch.is_some() || !x.ops.is_empty() {
                return true;
            }
        }
        false
    }

    pub(crate) fn macrostep(
        &self,
        snap: &mut Snapshot<T>,
        first: First<T>,
        fx: &mut Effects<T>,
        env: &dyn ActorEnv,
        obs: &mut impl Observer<T>,
    ) -> Outcome {
        clear(&mut fx.list);
        let init = matches!(first, First::Init(_));
        if snap.status != Status::Active {
            return Outcome::Unhandled;
        }
        begin(snap, &mut fx.scratch);
        let mut run = Run {
            m: self,
            snap,
            s: &mut fx.scratch,
            fx: &mut fx.list,
            obs,
            env,
            changed: false,
        };
        let err = match run.run(first) {
            Ok(true) => return Outcome::Handled,
            Ok(false) => return Outcome::Unhandled,
            Err(e) => e,
        };
        run.abort();
        let err = if !init && run.snap.config.intersects(&self.on_error) {
            begin(run.snap, run.s);
            run.s.held = None;
            match run.run(First::Error(Envelope::ErrorExecution(err))) {
                Ok(_) => return Outcome::Handled,
                Err(e) => {
                    run.abort();
                    match run.s.held.take() {
                        Some(Envelope::ErrorExecution(first)) => first,
                        _ => e,
                    }
                }
            }
        } else {
            err
        };
        run.fail(err);
        Outcome::Errored
    }
}

/// Clear `v`, skipping the drop glue when it is already empty.
#[inline]
fn clear<X>(v: &mut Vec<X>) {
    if !v.is_empty() {
        v.clear();
    }
}

/// Restore the old value of `key` in a sorted list.
fn restore<V>(list: &mut Vec<(StateId, V)>, key: StateId, old: Option<V>) {
    match (list.binary_search_by_key(&key, |e| e.0), old) {
        (Ok(i), Some(v)) => list[i].1 = v,
        (Ok(i), None) => {
            list.remove(i);
        }
        (Err(i), Some(v)) => list.insert(i, (key, v)),
        (Err(_), None) => {}
    }
}

/// [`clear`] for vectors that own heap data, such as state inputs: the
/// drop loop stays out of line, so hot callers keep only the length check.
#[inline(always)]
fn clear_cold<X>(v: &mut Vec<X>) {
    #[cold]
    #[inline(never)]
    fn drop_all<X>(v: &mut Vec<X>) {
        v.clear();
    }
    if !v.is_empty() {
        drop_all(v);
    }
}

/// Start the rollback journal.
#[inline(always)]
pub(crate) fn begin<T: Types>(snap: &Snapshot<T>, s: &mut Scratch<T>) {
    let j = &mut s.journal;
    j.config.clone_from(&snap.config);
    clear(&mut j.context);
    clear(&mut j.history);
    clear(&mut j.timers);
    j.next_seq = snap.next_seq;
    clear(&mut j.children);
    if j.actor_ids.is_some() {
        j.actor_ids = None;
    }
    clear(&mut s.starts);
}

/// Read access for selection.
pub(crate) struct Selector<'a, T: Types> {
    pub(crate) m: &'a Machine<T>,
    pub(crate) snap: &'a Snapshot<T>,
    pub(crate) s: &'a mut Scratch<T>,
    pub(crate) env: &'a dyn ActorEnv,
}

/// How the current event is looked up.
#[derive(Clone, Copy)]
enum Key {
    Trigger(TriggerKey),
    Name,
}

impl<T: Types> Selector<'_, T> {
    fn args<'b>(&'b self, ev: &'b Envelope<T>, source: StateId) -> Args<'b, T> {
        Args {
            context: &self.snap.context,
            event: ev,
            source,
            def: &self.m.def,
            config: &self.snap.config,
            children: &self.snap.children,
            inputs: &self.snap.state_inputs,
        }
    }

    #[inline(always)]
    fn key(&self, ev: &Envelope<T>) -> Key {
        if let Envelope::Event(e) = ev
            && let Some(Some(id)) = e.index().and_then(|i| self.m.kinds.get(i))
        {
            return Key::Trigger(TriggerKey::event(*id));
        }
        if let Some(k) = ev.builtin_key() {
            return Key::Trigger(k);
        }
        if let Some(k) = self.actor_key(ev) {
            return Key::Trigger(k);
        }
        let Some(e) = ev.event() else {
            return Key::Name;
        };
        let id = e
            .index()
            .and_then(|i| self.m.kinds.get(i).copied().flatten())
            .or_else(|| self.m.def.event_id(e.name()));
        match id {
            Some(id) => Key::Trigger(TriggerKey::event(id)),
            None => Key::Name,
        }
    }

    fn clear(&mut self) {
        clear(&mut self.s.taken);
        clear(&mut self.s.sel);
        clear(&mut self.s.disabled);
    }

    /// Event selection: v6 `transitionNode`. A parent is tried only when no
    /// descendant took the event; children are visited in document order
    /// (D9).
    ///
    /// Only active states with candidates for the event can take it, so the
    /// recursion is replayed over those alone, in ascending (pre-order) id
    /// order: a state with such descendants waits on `pending` until its
    /// subtree is done, then is tried if nothing below it was taken. This
    /// tries the same states in the same (post-)order as the recursion.
    #[inline(always)]
    fn select(&mut self, ev: &Envelope<T>) -> Res<T, ()> {
        self.clear();
        let key = self.key(ev);
        let def = &self.m.def;
        let config = &self.snap.config;
        let listeners = match key {
            Key::Trigger(k) => def.listeners(k.event),
            Key::Name => def.wildcard_listeners(),
        };
        let mut states = config.intersection(listeners.unwrap_or(config)).peekable();
        self.s.pending.clear();
        while let Some(x) = states.next() {
            if !self.s.pending.is_empty() {
                self.pop_pending(x, key, ev)?;
            }
            if states.peek().is_some_and(|&y| y < def.subtree_end(x)) {
                self.s.pending.push((x, self.s.taken.len()));
            } else {
                self.try_state(x, key, ev)?;
            }
        }
        if !self.s.pending.is_empty() {
            self.pop_pending(def.subtree_end(StateId::ROOT), key, ev)?;
        }
        self.resolve_conflicts();
        Ok(())
    }

    /// Try the pending states whose subtrees end at or before `next`, if
    /// nothing in their subtree was taken.
    fn pop_pending(&mut self, next: StateId, key: Key, ev: &Envelope<T>) -> Res<T, ()> {
        while let Some(&(p, before)) = self.s.pending.last() {
            if next < self.m.def.subtree_end(p) {
                break;
            }
            self.s.pending.pop();
            if self.s.taken.len() == before {
                self.try_state(p, key, ev)?;
            }
        }
        Ok(())
    }

    /// v6 `StateNode.next`: the first enabled candidate of `s`.
    #[inline(always)]
    fn try_state(&mut self, s: StateId, key: Key, ev: &Envelope<T>) -> Res<T, bool> {
        let def = &self.m.def;
        match key {
            Key::Trigger(k) => {
                for &t in def.candidates(s, k) {
                    if self.evaluate(t, ev)? {
                        return Ok(true);
                    }
                }
            }
            Key::Name => {
                if let Some(e) = ev.event() {
                    for t in def.wildcard_candidates(s, e.name()) {
                        if self.evaluate(t, ev)? {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    /// Eventless selection (v6 `selectEventlessTransitions`): every active
    /// atomic state, in document order (D9), walks up to its first enabled
    /// eventless transition.
    fn select_eventless(&mut self, ev: &Envelope<T>) -> Res<T, ()> {
        self.clear();
        let def = &self.m.def;
        let snap = self.snap;
        for atom in snap.config.intersection(&self.m.eventless_atoms) {
            let mut s = Some(atom);
            'walk: while let Some(st) = s {
                for &t in def.always(st) {
                    if self.s.taken.iter().any(|x| x.transition == t) || self.evaluate(t, ev)? {
                        break 'walk;
                    }
                }
                s = def.parent(st);
            }
        }
        self.resolve_conflicts();
        Ok(())
    }

    /// v6 `evaluateCandidate`: the guard, then a function body (once, D2).
    /// Pushes the transition when enabled.
    #[inline(always)]
    fn evaluate(&mut self, t: TransitionId, ev: &Envelope<T>) -> Res<T, bool> {
        let td = self.m.def.transition(t);
        if let Some(g) = td.guard
            && !(self.m.guard_fn(g))(&self.args(ev, td.source)).map_err(ExecError::User)?
        {
            return Ok(false);
        }
        match td.body {
            Body::Static {
                targets,
                reenter,
                patch,
            } => {
                let mut taken = Taken {
                    transition: t,
                    targets: Default::default(),
                    reenter,
                };
                taken.targets.set(self.m.def.targets(targets));
                self.s.taken.push(taken);
                self.s.sel.push(Sel {
                    patch: None,
                    ops: 0..0,
                    domain: None,
                    exit: 0..0,
                    // Content without a patch function is empty.
                    evaluated: patch.is_none(),
                });
                Ok(true)
            }
            Body::Function(f) => self.evaluate_function(t, f, ev),
        }
    }

    /// The body of a transition function, once per selection (D2).
    #[inline(never)]
    fn evaluate_function(
        &mut self,
        t: TransitionId,
        f: plusthree_ir::FnId,
        ev: &Envelope<T>,
    ) -> Res<T, bool> {
        let td = self.m.def.transition(t);
        if self.s.disabled.contains(&t) {
            return Ok(false);
        }
        let start = self.s.ops.len();
        let args = Args {
            context: &self.snap.context,
            event: ev,
            source: td.source,
            def: &self.m.def,
            config: &self.snap.config,
            children: &self.snap.children,
            inputs: &self.snap.state_inputs,
        };
        let r = (self.m.transition_fn(f))(
            &args,
            &mut Enq {
                ops: &mut self.s.ops,
                children: &self.snap.children,
                env: self.env,
            },
        )
        .map_err(ExecError::User)?;
        let end = self.s.ops.len();
        let Some(r) = r.or_else(|| (end > start).then(crate::args::Transition::stay)) else {
            self.s.disabled.push(t);
            return Ok(false);
        };
        self.s.taken.push(Taken {
            transition: t,
            targets: r.targets,
            reenter: r.reenter.unwrap_or(self.m.def.semantics().default_reenter),
        });
        self.s.sel.push(Sel {
            patch: r.patch,
            ops: start..end,
            domain: None,
            exit: 0..0,
            evaluated: true,
        });
        if let Some(input) = r.input {
            self.s.inputs.push((t, input));
        }
        Ok(true)
    }

    /// Evaluate the content of a selected static transition (its actions
    /// and patch), once, against the context from before the microstep.
    #[inline]
    fn eval_content(&mut self, i: usize, ev: &Envelope<T>) -> Res<T, ()> {
        if self.s.sel[i].evaluated {
            return Ok(());
        }
        self.eval_content_slow(i, ev)
    }

    fn eval_content_slow(&mut self, i: usize, ev: &Envelope<T>) -> Res<T, ()> {
        self.s.sel[i].evaluated = true;
        let td = self.m.def.transition(self.s.taken[i].transition);
        let Body::Static { patch: Some(f), .. } = td.body else {
            return Ok(());
        };
        let start = self.s.ops.len();
        let args = Args {
            context: &self.snap.context,
            event: ev,
            source: td.source,
            def: &self.m.def,
            config: &self.snap.config,
            children: &self.snap.children,
            inputs: &self.snap.state_inputs,
        };
        let r = (self.m.action_fn(f))(
            &args,
            &mut Enq {
                ops: &mut self.s.ops,
                children: &self.snap.children,
                env: self.env,
            },
        )
        .map_err(ExecError::User)?;
        self.s.sel[i].patch = r;
        self.s.sel[i].ops = start..self.s.ops.len();
        Ok(())
    }

    /// The inputs of the selected transitions (v6 `res.input ??
    /// transition.input(..)`), against the snapshot from before the
    /// microstep. Only transitions with targets give one.
    #[inline(never)]
    fn eval_inputs(&mut self, ev: &Envelope<T>) -> Res<T, ()> {
        for i in 0..self.s.taken.len() {
            let t = self.s.taken[i].transition;
            let td = self.m.def.transition(t);
            if let Some(f) = td.input
                && !self.s.taken[i].targets.is_empty()
                && !self.s.inputs.iter().any(|e| e.0 == t)
            {
                let input =
                    (self.m.input_fn(f))(&self.args(ev, td.source)).map_err(ExecError::User)?;
                self.s.inputs.push((t, input));
            }
        }
        Ok(())
    }

    /// Domains and exit scopes of the selected transitions.
    fn resolve_domains(&mut self) {
        let def = &self.m.def;
        for i in 0..self.s.taken.len() {
            let taken = &self.s.taken[i];
            let td = def.transition(taken.transition);
            let (domain, exit) = match (&td.plan, td.body) {
                (Some(p), Body::Static { .. }) => (p.domain, p.exit.clone()),
                _ => {
                    let r = def.resolve(
                        td.source,
                        taken.targets.as_slice(),
                        taken.reenter,
                        &Hist {
                            old: &self.snap.history,
                            recorded: &[],
                            initials: None,
                        },
                        &mut self.s.ir,
                    );
                    (r.domain, r.exit)
                }
            };
            self.s.sel[i].domain = domain;
            self.s.sel[i].exit = exit;
        }
    }

    /// v6 `removeConflictingTransitions`.
    /// A single transition is left without its domain; the microstep
    /// resolves it if it needs it.
    #[inline]
    fn resolve_conflicts(&mut self) {
        if self.s.taken.len() >= 2 {
            self.resolve_conflicts_slow();
        }
    }

    fn resolve_conflicts_slow(&mut self) {
        let n = self.s.taken.len();
        self.resolve_domains();
        let def = &self.m.def;
        let config = &self.snap.config;
        let conflict = |a: &Range<u32>, b: &Range<u32>| {
            let lo = a.start.max(b.start);
            let hi = a.end.min(b.end);
            lo < hi && config.intersects_range(lo..hi)
        };
        let src = |s: &Scratch<T>, i: usize| def.transition(s.taken[i].transition).source;
        let n = n.min(64);
        let all = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        let mut alive = all;
        for i in 0..n {
            let mut hit = 0u64;
            for j in 0..i {
                if alive & (1 << j) != 0 && conflict(&self.s.sel[i].exit, &self.s.sel[j].exit) {
                    if !def.is_descendant(src(self.s, i), src(self.s, j)) {
                        // Preempted by an earlier transition.
                        alive &= !(1 << i);
                        hit = 0;
                        break;
                    }
                    hit |= 1 << j;
                }
            }
            alive &= !hit;
        }
        if alive == all && n == self.s.taken.len() {
            return;
        }
        let mut k = 0;
        for i in 0..n {
            if alive & (1 << i) != 0 {
                self.s.taken.swap(k, i);
                self.s.sel.swap(k, i);
                k += 1;
            }
        }
        self.s.taken.truncate(k);
        self.s.sel.truncate(k);
        // Inputs are consumed by the microstep; drop the losers' now.
        if !self.s.inputs.is_empty() {
            let taken = &self.s.taken;
            self.s
                .inputs
                .retain(|e| taken.iter().any(|t| t.transition == e.0));
        }
    }
}

/// History values for [`MachineDef::resolve`] and [`MachineDef::enter_set`],
/// and function initials for the latter. Not generic: the IR's plan walks
/// are instantiated with it once for every machine type, and reach the
/// typed function initials through a `dyn` call (only when a function
/// initial is entered).
struct Hist<'a> {
    old: &'a [(StateId, StateSet)],
    recorded: &'a [(StateId, StateSet)],
    /// `None` where no entry set is computed (domains only).
    initials: Option<&'a mut dyn RunInitial>,
}

/// Runs a function initial for [`Hist`].
trait RunInitial {
    fn initial_targets(&mut self, state: StateId, out: &mut Vec<StateId>);
}

/// What function initials need: they see the snapshot from before the
/// microstep, as v6 `getCurrentTransitionResult` does.
struct Initials<'a, T: Types> {
    m: &'a Machine<T>,
    context: &'a T::Context,
    config: &'a StateSet,
    children: &'a [crate::actor::Child<T>],
    env: &'a dyn ActorEnv,
    ev: &'a Envelope<T>,
    ops: &'a mut Vec<Op<T>>,
    runs: &'a mut Vec<crate::effects::InitialRun<T>>,
    inputs: &'a [(StateId, StateInput)],
    /// The first error; later function initials are skipped.
    err: Option<ExecError<T::Error>>,
}

fn lookup(list: &[(StateId, StateSet)], h: StateId) -> Option<&StateSet> {
    list.iter().find(|e| e.0 == h).map(|e| &e.1)
}

impl Resolver for Hist<'_> {
    fn history(&self, h: StateId) -> Option<&StateSet> {
        lookup(self.old, h)
    }

    fn recorded_history(&self, h: StateId) -> Option<&StateSet> {
        lookup(self.recorded, h).or_else(|| lookup(self.old, h))
    }

    fn initial_targets(&mut self, state: StateId, out: &mut Vec<StateId>) {
        if let Some(i) = self.initials.as_mut() {
            i.initial_targets(state, out);
        }
    }
}

impl<T: Types> RunInitial for Initials<'_, T> {
    /// Run the function initial of `state` once per microstep (D2) and
    /// record its content for when `state` is entered.
    fn initial_targets(&mut self, state: StateId, out: &mut Vec<StateId>) {
        let i = self;
        if i.err.is_some() {
            return;
        }
        if let Some(r) = i.runs.iter().find(|r| r.state == state) {
            out.extend_from_slice(r.targets.as_slice());
            return;
        }
        let def = &i.m.def;
        let Some(Body::Function(f)) = def.initial(state).map(|t| def.transition(t).body) else {
            unreachable!("called for function initials only")
        };
        let start = i.ops.len();
        let args = Args {
            context: i.context,
            event: i.ev,
            source: state,
            def,
            config: i.config,
            children: i.children,
            inputs: i.inputs,
        };
        let mut enq = Enq {
            ops: i.ops,
            children: i.children,
            env: i.env,
        };
        match (i.m.transition_fn(f))(&args, &mut enq) {
            Err(e) => i.err = Some(ExecError::User(e)),
            Ok(r) => {
                let (targets, patch, input) = r.map_or((Default::default(), None, None), |r| {
                    (r.targets, r.patch, r.input)
                });
                out.extend_from_slice(targets.as_slice());
                i.runs.push(crate::effects::InitialRun {
                    state,
                    targets,
                    patch,
                    input,
                    ops: start..i.ops.len(),
                });
            }
        }
    }
}

/// One macrostep in progress.
pub(crate) struct Run<'a, T: Types, O: Observer<T>> {
    pub(crate) m: &'a Machine<T>,
    pub(crate) snap: &'a mut Snapshot<T>,
    pub(crate) s: &'a mut Scratch<T>,
    pub(crate) fx: &'a mut Vec<Effect<T>>,
    pub(crate) obs: &'a mut O,
    pub(crate) env: &'a dyn ActorEnv,
    /// Whether the current microstep changed the snapshot.
    pub(crate) changed: bool,
}

impl<T: Types, O: Observer<T>> Run<'_, T, O> {
    fn selector(&mut self) -> Selector<'_, T> {
        Selector {
            m: self.m,
            snap: self.snap,
            s: self.s,
            env: self.env,
        }
    }

    /// Roll back to the journal and drop this macrostep's effects.
    #[cold]
    #[inline(never)]
    fn abort(&mut self) {
        let j = &mut self.s.journal;
        while let Some(inv) = j.context.pop() {
            self.snap.context.apply(inv);
        }
        rollback_history(
            &mut j.history,
            &mut self.snap.history,
            &mut self.snap.state_inputs,
            &mut self.s.inputs,
        );
        while let Some(u) = j.timers.pop() {
            match u {
                TimerUndo::Inserted => {
                    self.snap.timers.pop();
                }
                TimerUndo::Replaced(i, t) => self.snap.timers[i] = t,
                TimerUndo::Removed(i, t) => self.snap.timers.insert(i, t),
            }
        }
        self.snap.config.clone_from(&j.config);
        self.snap.next_seq = j.next_seq;
        self.rollback_children();
        self.snap.status = Status::Active;
        self.snap.output = None;
        clear(self.fx);
        if !self.s.queue.is_empty() {
            self.s.queue.clear();
        }
        clear(&mut self.s.ops);
        self.obs.aborted();
    }

    /// The whole macrostep. Returns whether it was handled.
    fn run(&mut self, first: First<T>) -> Res<T, bool> {
        let mut cur = Envelope::Init(None);
        let r = self.run_with(first, &mut cur);
        match r {
            Ok(handled) => {
                if !core::mem::needs_drop::<T::Event>()
                    && matches!(cur, Envelope::Init(None) | Envelope::Event(_))
                {
                    // Owns nothing: skip the drop glue.
                    core::mem::forget(cur);
                }
                Ok(self.emit_starts() || handled)
            }
            Err(e) => {
                self.hold(cur);
                Err(e)
            }
        }
    }

    /// Keep the `xstate.error.execution` event of a recovering rerun, so a
    /// failed rerun reports the original error, as v6 does.
    fn hold(&mut self, ev: Envelope<T>) {
        if matches!(ev, Envelope::ErrorExecution(_)) && self.s.held.is_none() {
            self.s.held = Some(ev);
        }
    }

    fn run_with(&mut self, first: First<T>, cur: &mut Envelope<T>) -> Res<T, bool> {
        self.s.moved = false;
        if !self.s.queue.is_empty() {
            self.s.queue.clear();
        }
        clear(&mut self.s.ops);
        let mut eventless = true;
        let mut iterations = 0u32;
        // `cur` is the last event dequeued; eventless guards see it (v6
        // `nextEvent`).
        let mut handled = match first {
            First::Init(input) => {
                // The initial microstep has no selection; drop the previous
                // macrostep's, whose op ranges point into the cleared `ops`.
                clear(&mut self.s.taken);
                clear(&mut self.s.sel);
                *cur = Envelope::Init(Some(input));
                self.microstep(MicrostepKind::Init, cur, true)?;
                true
            }
            First::Timer(ev) => {
                clear(&mut self.s.taken);
                clear(&mut self.s.sel);
                let fx_start = self.fx.len();
                match ev {
                    TimerEvent::Send { to, event } => {
                        self.fx.push(Effect::SendTo { to, event });
                        self.observe(MicrostepKind::Timer, None, fx_start, false);
                        eventless = false;
                    }
                    ev => {
                        let ev = ev.into_envelope(&self.m.def).expect("not a send");
                        self.observe(MicrostepKind::Timer, None, fx_start, false);
                        // The raised event is the first internal event: run
                        // the first loop iteration here, without queueing it.
                        iterations = 1;
                        if iterations > self.m.max_microsteps {
                            return Err(ExecError::MaxMicrosteps);
                        }
                        // `cur` is still `Init(None)`, which owns nothing.
                        core::mem::forget(core::mem::replace(cur, ev));
                        self.selector().select(cur)?;
                        self.microstep(MicrostepKind::Internal, cur, false)?;
                    }
                }
                true
            }
            First::Event(ev) | First::Error(ev) => {
                let kind = if matches!(ev, Envelope::ErrorExecution(_)) {
                    MicrostepKind::Error
                } else {
                    MicrostepKind::Event
                };
                // `cur` is still `Init(None)`, which owns nothing: skip its drop.
                core::mem::forget(core::mem::replace(cur, ev));
                self.selector().select(cur)?;
                if self.s.taken.is_empty() && matches!(cur, Envelope::ErrorActor { .. }) {
                    // v6: an unhandled child error fails this machine.
                    if let Some(id) = cur.actor_id().cloned() {
                        self.remove_child(&id);
                    }
                    let fx_start = self.fx.len();
                    self.shut_down(Status::Error);
                    self.observe(MicrostepKind::Event, Some(cur), fx_start, false);
                    let Envelope::ErrorActor { error, .. } =
                        core::mem::replace(cur, Envelope::Init(None))
                    else {
                        unreachable!()
                    };
                    self.snap.error = Some(ExecError::User(error));
                    return Ok(true);
                }
                if kind == MicrostepKind::Error && self.s.taken.is_empty() {
                    // v6: onError is declared but nothing handles the error.
                    let Envelope::ErrorExecution(e) = core::mem::replace(cur, Envelope::Init(None))
                    else {
                        unreachable!()
                    };
                    return Err(e);
                }
                let selected = !self.s.taken.is_empty();
                let changed = self.microstep(kind, cur, false)? || selected;
                // v6 `removeTerminatedChild`: whether handled or not.
                let removed = match cur {
                    Envelope::DoneActor { id, .. } | Envelope::ErrorActor { id, .. } => {
                        let id = id.clone();
                        self.remove_child(&id)
                    }
                    _ => false,
                };
                changed || removed
            }
        };
        if self.s.queue.is_empty() && !self.m.has_eventless {
            return Ok(handled || !self.fx.is_empty() || self.s.moved);
        }
        while self.snap.status == Status::Active {
            iterations += 1;
            if iterations > self.m.max_microsteps {
                return Err(ExecError::MaxMicrosteps);
            }
            let mut took_eventless = false;
            if eventless && self.m.has_eventless {
                self.selector().select_eventless(cur)?;
                took_eventless = !self.s.taken.is_empty();
            }
            let changed = if took_eventless {
                self.microstep(MicrostepKind::Eventless, cur, false)?
            } else {
                let Some(ev) = self.s.queue.pop_front() else {
                    break;
                };
                let old = core::mem::replace(cur, ev);
                self.hold(old);
                self.selector().select(cur)?;
                self.microstep(MicrostepKind::Internal, cur, false)?
            };
            eventless = !took_eventless || changed;
            handled |= changed;
        }
        Ok(handled || !self.fx.is_empty() || self.s.moved)
    }

    pub(crate) fn observe(
        &mut self,
        kind: MicrostepKind,
        ev: Option<&Envelope<T>>,
        fx_start: usize,
        done: bool,
    ) {
        if !O::ENABLED {
            return;
        }
        let empty = StateSet::new();
        let (exited, entered) = if matches!(kind, MicrostepKind::Timer)
            || self.s.taken.is_empty() && kind != MicrostepKind::Init
        {
            (&empty, &empty)
        } else {
            (&self.s.exit, &self.s.enter)
        };
        self.obs.microstep(&Microstep {
            kind,
            event: ev,
            transitions: &self.s.taken,
            exited,
            entered,
            exited_on_done: done.then_some(&self.s.done_exit),
            effects: &self.fx[fx_start..],
            snapshot: self.snap,
        });
    }

    pub(crate) fn args<'b>(
        m: &'b Machine<T>,
        snap: &'b Snapshot<T>,
        ev: &'b Envelope<T>,
        source: StateId,
    ) -> Args<'b, T> {
        Args {
            context: &snap.context,
            event: ev,
            source,
            def: &m.def,
            config: &snap.config,
            children: &snap.children,
            inputs: &snap.state_inputs,
        }
    }

    fn apply_patch(&mut self, patch: Patch<T>) {
        let inv = self.snap.context.apply(patch);
        self.s.journal.context.push(inv);
        self.changed = true;
    }

    /// Run an entry/exit function: apply its patch, then resolve its ops.
    fn run_action(
        &mut self,
        f: plusthree_ir::FnId,
        ev: &Envelope<T>,
        source: StateId,
    ) -> Res<T, ()> {
        let start = self.s.ops.len();
        let r = (self.m.action_fn(f))(
            &Self::args(self.m, self.snap, ev, source),
            &mut Enq {
                ops: &mut self.s.ops,
                children: &self.snap.children,
                env: self.env,
            },
        )
        .map_err(ExecError::User)?;
        if let Some(p) = r {
            self.apply_patch(p);
        }
        let end = self.s.ops.len();
        self.resolve_ops(start..end)?;
        Ok(())
    }

    /// Turn enqueued operations into effects, timers and internal events.
    #[inline]
    fn resolve_ops(&mut self, range: Range<usize>) -> Res<T, ()> {
        if range.is_empty() {
            return Ok(());
        }
        self.resolve_ops_slow(range)
    }

    fn resolve_ops_slow(&mut self, range: Range<usize>) -> Res<T, ()> {
        for i in range {
            match core::mem::replace(&mut self.s.ops[i], Op::Nop) {
                Op::Nop => {}
                Op::Action(a) => self.fx.push(Effect::Action(a)),
                Op::Emit(e) => self.fx.push(Effect::Emit(e)),
                Op::Log(r) => self.fx.push(Effect::Log(r)),
                Op::Raise(e) => self.s.queue.push_back(Envelope::Event(e)),
                Op::RaiseAfter { event, delay, id } => {
                    let key = match id {
                        Some(id) => TimerKey::Id(id),
                        None => {
                            let seq = self.snap.next_seq;
                            self.snap.next_seq += 1;
                            TimerKey::Seq(seq)
                        }
                    };
                    self.schedule(LogicalTimer {
                        key,
                        delay,
                        event: TimerEvent::Raise(event),
                    });
                }
                Op::Cancel(id) => self.cancel(TimerKey::Id(id)),
                op => self.resolve_actor_op(op)?,
            }
        }
        Ok(())
    }

    /// Add a timer, replacing a pending one with the same key in place.
    pub(crate) fn schedule(&mut self, timer: LogicalTimer<T>) {
        self.fx.push(Effect::Schedule(timer.clone()));
        self.changed = true;
        match self.snap.timers.iter().position(|t| t.key == timer.key) {
            Some(i) => {
                let old = core::mem::replace(&mut self.snap.timers[i], timer);
                self.s.journal.timers.push(TimerUndo::Replaced(i, old));
            }
            None => {
                self.snap.timers.push(timer);
                self.s.journal.timers.push(TimerUndo::Inserted);
            }
        }
    }

    /// [`schedule`](Self::schedule) for an `after`/`timeout` timer of the
    /// definition, without the generic key comparison and clone.
    fn schedule_builtin(&mut self, id: plusthree_ir::TimerId, delay: Duration) {
        let timer = || LogicalTimer {
            key: TimerKey::Builtin(id),
            delay,
            event: TimerEvent::Builtin(id),
        };
        self.fx.push(Effect::Schedule(timer()));
        self.changed = true;
        let pending = self
            .snap
            .timers
            .iter()
            .position(|t| matches!(t.key, TimerKey::Builtin(x) if x == id));
        match pending {
            Some(i) => {
                let old = core::mem::replace(&mut self.snap.timers[i], timer());
                self.s.journal.timers.push(TimerUndo::Replaced(i, old));
            }
            None => {
                self.snap.timers.push(timer());
                self.s.journal.timers.push(TimerUndo::Inserted);
            }
        }
    }

    /// Cancel a timer. The effect is produced even if it is not pending.
    pub(crate) fn cancel(&mut self, key: TimerKey) {
        if let Some(i) = self.snap.timers.iter().position(|t| t.key == key) {
            let old = self.snap.timers.remove(i);
            self.s.journal.timers.push(TimerUndo::Removed(i, old));
            self.changed = true;
        }
        self.fx.push(Effect::Cancel(key));
    }

    /// Cancel the state-owned timers of `s`, last first (v6 exit order).
    fn cancel_state_timers(&mut self, s: StateId) {
        let def = &self.m.def;
        if def.kind(s) == Kind::Final {
            return; // D5: final states have no timers.
        }
        for timer in def.timers_of(s).iter().rev() {
            let id = timer.id;
            let pending = self
                .snap
                .timers
                .iter()
                .position(|t| matches!(t.key, TimerKey::Builtin(x) if x == id));
            if let Some(i) = pending {
                let old = self.snap.timers.remove(i);
                self.s.journal.timers.push(TimerUndo::Removed(i, old));
                self.changed = true;
            }
            self.fx.push(Effect::Cancel(TimerKey::Builtin(id)));
        }
    }

    #[inline(always)]
    fn set_history(&mut self, h: StateId, value: StateSet) {
        set_history(
            &mut self.snap.history,
            &mut self.s.journal.history,
            h,
            value,
        );
    }

    /// A default-entered state's static initial input, for its targets.
    #[inline(never)]
    fn static_initial_input(&mut self, st: StateId, ev: &Envelope<T>) -> Res<T, ()> {
        if !self.m.initial_inputs.contains(st) || !self.s.default_entry.contains(st) {
            return Ok(());
        }
        let def = &self.m.def;
        let t = def.transition(def.initial(st).expect("initial_inputs are compound"));
        let (Some(f), Body::Static { targets, .. }) = (t.input, t.body) else {
            unreachable!("initial_inputs have a static initial with an input")
        };
        let input = (self.m.input_fn(f))(&Self::args(self.m, self.snap, ev, st))
            .map_err(ExecError::User)?;
        for &target in def.targets(targets) {
            self.set_input(target, input.clone());
        }
        Ok(())
    }

    #[inline(always)]
    fn set_input(&mut self, st: StateId, input: StateInput) {
        set_input(
            &mut self.snap.state_inputs,
            &mut self.s.journal.history,
            st,
            input,
        );
        self.changed = true;
    }

    #[inline(always)]
    fn update_inputs(&mut self) {
        let s = &mut *self.s;
        self.changed |= update_inputs(
            &mut self.snap.state_inputs,
            &mut s.journal.history,
            &self.snap.config,
            &mut s.inputs,
            &s.taken,
            &s.enter,
        );
    }

    /// The microstep of static transitions whose exits and entries only
    /// change the configuration: no exit or entry functions, timers,
    /// invokes, history to record or final states anywhere in its exit
    /// scope or entry set (`Machine::plain`, decided when the machine is
    /// built). Then the exit set is one intersection and the entry set is
    /// the precomputed plan, and the general microstep would do the same in
    /// the same order. Returns `None`, having changed nothing, when it does
    /// not apply.
    fn plain_microstep(
        &mut self,
        kind: MicrostepKind,
        ev: &Envelope<T>,
        fx_start: usize,
    ) -> Res<T, Option<bool>> {
        let m = self.m;
        if self.s.taken.len() == 1 {
            // The common case, without the loops.
            let t = &self.s.taken[0];
            if !m.plain[t.transition.index()] {
                return Ok(None);
            }
            match &m.def.transition(t.transition).plan {
                Some(plan) if !t.targets.is_empty() => {
                    self.s
                        .exit
                        .assign_intersection(&self.snap.config, &plan.exit_set);
                    self.s.enter.clone_from(&plan.enter);
                }
                _ => {
                    self.s.exit.clear();
                    self.s.enter.clear();
                }
            }
            self.selector().eval_content(0, ev)?;
            let (exit, enter) = (&self.s.exit, &self.s.enter);
            self.snap.config.difference_with(exit);
            self.changed = exit != enter;
            self.s.moved |= !exit.is_empty() || !enter.is_empty();
            if let Some(p) = self.s.sel[0].patch.take() {
                self.apply_patch(p);
            }
            let r = self.s.sel[0].ops.clone();
            self.resolve_ops(r)?;
            self.snap.config.union_with(&self.s.enter);
            let ev_ref = (kind != MicrostepKind::Eventless).then_some(ev);
            self.observe(kind, ev_ref, fx_start, false);
            clear(&mut self.s.ops);
            return Ok(Some(self.changed));
        }
        if !self.s.taken.iter().all(|t| m.plain[t.transition.index()]) {
            return Ok(None);
        }
        self.s.exit.clear();
        self.s.enter.clear();
        for i in 0..self.s.taken.len() {
            let t = &self.s.taken[i];
            if let Some(plan) = &m.def.transition(t.transition).plan
                && !t.targets.is_empty()
            {
                if i == 0 {
                    self.s
                        .exit
                        .assign_intersection(&self.snap.config, &plan.exit_set);
                    self.s.enter.clone_from(&plan.enter);
                } else {
                    let r = plan.exit.clone();
                    self.s.exit.union_with_range(&self.snap.config, r);
                    self.s.enter.union_with(&plan.enter);
                }
            }
            self.selector().eval_content(i, ev)?;
        }
        let (exit, enter) = (&self.s.exit, &self.s.enter);
        self.snap.config.difference_with(exit);
        self.changed = exit != enter;
        self.s.moved |= !exit.is_empty() || !enter.is_empty();
        for i in 0..self.s.sel.len() {
            if let Some(p) = self.s.sel[i].patch.take() {
                self.apply_patch(p);
            }
            let r = self.s.sel[i].ops.clone();
            self.resolve_ops(r)?;
        }
        self.snap.config.union_with(&self.s.enter);
        let ev_ref = (kind != MicrostepKind::Eventless).then_some(ev);
        self.observe(kind, ev_ref, fx_start, false);
        clear(&mut self.s.ops);
        Ok(Some(self.changed))
    }

    /// One microstep over the selected transitions (or the initial entry).
    /// Returns whether the snapshot changed.
    fn microstep(&mut self, kind: MicrostepKind, ev: &Envelope<T>, init: bool) -> Res<T, bool> {
        let fx_start = self.fx.len();
        self.changed = false;
        if !init && self.s.taken.is_empty() {
            self.observe(kind, Some(ev), fx_start, false);
            clear(&mut self.s.ops);
            return Ok(false);
        }
        // Dropping exited states' inputs is left to the general microstep.
        if !init
            && self.snap.state_inputs.is_empty()
            && let Some(changed) = self.plain_microstep(kind, ev, fx_start)?
        {
            return Ok(changed);
        }
        let m = self.m;
        let def = &m.def;
        if !init && self.s.taken.len() == 1 {
            let td = def.transition(self.s.taken[0].transition);
            match (&td.plan, td.body) {
                (Some(p), Body::Static { .. }) => self.s.sel[0].exit = p.exit.clone(),
                _ => self.selector().resolve_domains(),
            }
        }
        for i in 0..self.s.taken.len() {
            self.selector().eval_content(i, ev)?;
        }
        if m.has_inputs {
            self.selector().eval_inputs(ev)?;
        }
        let changes_state = init
            || self
                .s
                .taken
                .iter()
                .any(|t| !t.targets.is_empty() || t.reenter);

        // Exit set and history.
        self.s.exit.clear();
        self.s.enter.clear();
        clear(&mut self.s.recorded);
        clear(&mut self.s.initials);
        if changes_state && !init {
            for i in 0..self.s.taken.len() {
                if !self.s.taken[i].targets.is_empty() {
                    let r = self.s.sel[i].exit.clone();
                    self.s.exit.union_with_range(&self.snap.config, r);
                }
            }
            if self.s.exit.intersects(&m.history_parents) {
                self.record_history();
            }
        }

        // Entry set. It is computed before anything runs, so function
        // initials see the snapshot from before the microstep.
        if changes_state {
            self.entry_set(ev, init)?;
        }

        // Exit, descending. An exit function sees the states not exited yet.
        let mut next = self.s.exit.last_common_before(&m.exit_work, u32::MAX);
        while let Some(st) = next {
            self.cancel_state_timers(st);
            if let Some(f) = def.exit(st) {
                self.snap
                    .config
                    .difference_with_from(&self.s.exit, st.0 + 1);
                self.run_action(f, ev, st)?;
            }
            self.stop_invokes(st);
            next = self.s.exit.last_common_before(&m.exit_work, st.0);
        }
        self.snap.config.difference_with(&self.s.exit);
        // State inputs: drop those of exited states, then give each entered
        // target its transition's input. (No transitions are selected for
        // the initial microstep.)
        if !self.snap.state_inputs.is_empty() || !self.s.inputs.is_empty() {
            self.update_inputs();
        }

        // Transition content, in selection order.
        for i in 0..self.s.sel.len() {
            if let Some(p) = self.s.sel[i].patch.take() {
                self.apply_patch(p);
            }
            let r = self.s.sel[i].ops.clone();
            self.resolve_ops(r)?;
            // v6 cancels an invoke's timeout when its completion is handled.
            if let Some(t) = def.transition(self.s.taken[i].transition).cancel_timer {
                self.cancel(TimerKey::Builtin(t));
            }
        }

        let history_touched = !self.s.recorded.is_empty();
        if self.s.exit != self.s.enter || history_touched {
            self.changed = true;
        }
        self.s.moved |= !self.s.exit.is_empty() || !self.s.enter.is_empty();
        for i in 0..self.s.recorded.len() {
            let (h, v) = (self.s.recorded[i].0, self.s.recorded[i].1.clone());
            self.set_history(h, v);
        }

        // Enter, ascending. An entry function sees the states entered so
        // far, itself included.
        let mut next = self.s.enter.first_common_from(&m.entry_work, 0);
        if next.is_some() {
            self.s.completed.clear();
        }
        while let Some(st) = next {
            self.snap
                .config
                .union_with_range(&self.s.enter, 0..st.0 + 1);
            self.enter_state(st, ev)?;
            next = self.s.enter.first_common_from(&m.entry_work, st.0 + 1);
        }
        self.snap.config.union_with(&self.s.enter);

        let done = self.snap.status == Status::Done;
        if done {
            self.changed = true;
            let mut all = core::mem::take(&mut self.s.done_exit);
            all.clone_from(&self.snap.config);
            for st in all.iter().rev() {
                self.cancel_state_timers(st);
                if let Some(f) = def.exit(st) {
                    self.run_action(f, ev, st)?;
                }
            }
            self.s.done_exit = all;
            self.stop_children();
            self.cancel_all_timers();
        }

        let ev_ref =
            (!matches!(kind, MicrostepKind::Init | MicrostepKind::Eventless)).then_some(ev);
        self.observe(kind, ev_ref, fx_start, done);
        clear(&mut self.s.ops);
        Ok(self.changed)
    }

    #[inline(always)]
    fn record_history(&mut self) {
        record_history(
            &self.m.def,
            &self.s.exit,
            &self.snap.config,
            &mut self.s.recorded,
        );
    }

    /// Compute the entry set into `Scratch::enter`, running function
    /// initials against the snapshot from before the microstep.
    fn entry_set(&mut self, ev: &Envelope<T>, init: bool) -> Res<T, ()> {
        let def = &self.m.def;
        let s = &mut *self.s;
        let planned = |t: &Taken| {
            let td = def.transition(t.transition);
            t.targets.is_empty() || td.plan.is_some() && matches!(td.body, Body::Static { .. })
        };
        if !init && s.taken.iter().all(planned) {
            // Static plans only: no history or initials to resolve. The
            // default-entry marks matter only for initial inputs here.
            let marks = self.m.has_inputs;
            if marks {
                s.default_entry.clear();
            }
            for t in &s.taken {
                if let Some(p) = &def.transition(t.transition).plan
                    && !t.targets.is_empty()
                {
                    s.enter.union_with(&p.enter);
                    if marks && p.enter.intersects(&self.m.initial_inputs) {
                        s.default_entry.union_with(&p.default_entry);
                    }
                }
            }
            return Ok(());
        }
        let mut initials = Initials {
            m: self.m,
            context: &self.snap.context,
            config: &self.snap.config,
            children: &self.snap.children,
            env: self.env,
            ev,
            ops: &mut s.ops,
            runs: &mut s.initials,
            inputs: &self.snap.state_inputs,
            err: None,
        };
        let mut hist = Hist {
            old: &self.snap.history,
            recorded: &s.recorded,
            initials: Some(&mut initials),
        };
        s.default_entry.clear();
        if init {
            def.initial_entry(&mut hist, &mut s.ir, &mut s.enter, &mut s.default_entry);
        } else {
            for i in 0..s.taken.len() {
                let t = &s.taken[i];
                if t.targets.is_empty() {
                    continue;
                }
                let td = def.transition(t.transition);
                match &td.plan {
                    // Default-entry marks matter only for function initials,
                    // which a static plan never reaches, and initial inputs.
                    Some(p) if matches!(td.body, Body::Static { .. }) => {
                        s.enter.union_with(&p.enter);
                        if self.m.has_inputs && p.enter.intersects(&self.m.initial_inputs) {
                            s.default_entry.union_with(&p.default_entry);
                        }
                    }
                    _ => def.enter_set(
                        td.source,
                        t.targets.as_slice(),
                        t.reenter,
                        s.sel[i].domain,
                        &mut hist,
                        &mut s.ir,
                        &mut s.enter,
                        &mut s.default_entry,
                    ),
                }
            }
        }
        match initials.err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// The work of entering `st` after it joined the configuration: its entry
    /// function, timers, function-initial content, or final-state completion.
    fn enter_state(&mut self, st: StateId, ev: &Envelope<T>) -> Res<T, ()> {
        let def = &self.m.def;
        if def.kind(st) != Kind::Final {
            self.spawn_invokes(st, ev)?;
        }
        if let Some(f) = def.entry(st) {
            self.run_action(f, ev, st)?;
        }
        if def.kind(st) != Kind::Final {
            for ti in 0..def.timers_of(st).len() {
                let timer = &def.timers_of(st)[ti];
                let delay: Duration = match timer.delay {
                    Delay::Fixed(d) => d,
                    Delay::Fn(f) => (self.m.delay_fn(f))(&Self::args(self.m, self.snap, ev, st))
                        .map_err(ExecError::User)?,
                };
                self.schedule_builtin(timer.id, delay);
            }
            // The content of a function initial (v6 runs it for states
            // in statesForDefaultEntry, after the entry actions), then its
            // input for the child it enters.
            if let Some(k) = self.s.initials.iter().position(|r| r.state == st) {
                if let Some(p) = self.s.initials[k].patch.take() {
                    self.apply_patch(p);
                }
                let r = self.s.initials[k].ops.clone();
                self.resolve_ops(r)?;
                if let Some(input) = self.s.initials[k].input.take() {
                    for i in 0..self.s.initials[k].targets.as_slice().len() {
                        let target = self.s.initials[k].targets.as_slice()[i];
                        self.set_input(target, input.clone());
                    }
                }
            }
            if self.m.has_inputs {
                self.static_initial_input(st, ev)?;
            }
        } else {
            self.enter_final(st, ev)?;
        }
        Ok(())
    }

    fn output(&self, f: plusthree_ir::FnId, ev: &Envelope<T>, s: StateId) -> Res<T, T::Output> {
        (self.m.output_fn(f))(&Self::args(self.m, self.snap, ev, s)).map_err(ExecError::User)
    }

    #[inline(always)]
    fn in_final(&self, s: StateId) -> bool {
        in_final(&self.m.def, &self.snap.config, s)
    }

    fn queued_done(&self, s: StateId) -> Option<DoneData<T::Output>> {
        self.s.queue.iter().find_map(|e| match e {
            Envelope::DoneState { state, output } if *state == s => output.clone(),
            _ => None,
        })
    }

    /// Done events and machine completion after entering final state `st`.
    fn enter_final(&mut self, st: StateId, ev: &Envelope<T>) -> Res<T, ()> {
        let def = &self.m.def;
        let parent = def.parent(st);
        let mut marker = match parent {
            Some(p) if def.kind(p) == Kind::Parallel => Some(p),
            Some(p) => def.parent(p),
            None => None,
        };
        let mut completion = marker.unwrap_or(st);
        if let Some(p) = parent.filter(|&p| def.kind(p) == Kind::Compound) {
            let output = match def.output(st) {
                Some(f) => Some(DoneData::Value(self.output(f, ev, st)?)),
                None => None,
            };
            self.s
                .queue
                .push_back(Envelope::DoneState { state: p, output });
        }
        while let Some(mk) = marker
            && def.kind(mk) == Kind::Parallel
            && !self.s.completed.contains(mk)
            && self.in_final(mk)
        {
            self.s.completed.insert(mk);
            let mut regions = Vec::new();
            for &r in def.children(mk) {
                let out = match def.kind(r) {
                    Kind::Final => match def.output(r) {
                        Some(f) => Some(DoneData::Value(self.output(f, ev, r)?)),
                        None => None,
                    },
                    Kind::Parallel => self.queued_done(r),
                    _ => {
                        let fin =
                            def.children(r).iter().copied().find(|&c| {
                                def.kind(c) == Kind::Final && self.snap.config.contains(c)
                            });
                        match fin.and_then(|c| def.output(c).map(|f| (c, f))) {
                            Some((c, f)) => Some(DoneData::Value(self.output(f, ev, c)?)),
                            None => None,
                        }
                    }
                };
                regions.push((r, out));
            }
            self.s.queue.push_back(Envelope::DoneState {
                state: mk,
                output: Some(DoneData::Regions(regions)),
            });
            completion = mk;
            marker = def.parent(mk);
        }
        if marker.is_some() {
            return Ok(());
        }
        // The machine is done (v6 `getMachineOutput`).
        let completion_output = if completion != StateId::ROOT {
            match def.output(completion) {
                Some(f) => Some(DoneData::Value(self.output(f, ev, completion)?)),
                None => None,
            }
        } else if def.kind(completion) == Kind::Parallel {
            self.queued_done(completion)
        } else {
            None
        };
        let output = match def.output(StateId::ROOT) {
            Some(f) => {
                let done_ev = Envelope::DoneState {
                    state: completion,
                    output: completion_output,
                };
                Some(self.output(f, &done_ev, StateId::ROOT)?)
            }
            None if def.parent(completion) == Some(StateId::ROOT) => match completion_output {
                Some(DoneData::Value(o)) => Some(o),
                _ => None,
            },
            None => None,
        };
        self.snap.status = Status::Done;
        self.snap.output = output;
        Ok(())
    }
}

// Type-independent pieces of the microstep. They touch only the parts of
// the snapshot and scratch that do not depend on `T`, so they compile once
// instead of once per machine type.

fn set_history(
    history: &mut Vec<(StateId, StateSet)>,
    undo: &mut Vec<Undo>,
    h: StateId,
    value: StateSet,
) {
    match history.binary_search_by_key(&h, |e| e.0) {
        Ok(i) => {
            let old = core::mem::replace(&mut history[i].1, value);
            undo.push(Undo::History(h, Some(old)));
        }
        Err(i) => {
            history.insert(i, (h, value));
            undo.push(Undo::History(h, None));
        }
    }
}

fn set_input(
    inputs: &mut Vec<(StateId, StateInput)>,
    undo: &mut Vec<Undo>,
    st: StateId,
    input: StateInput,
) {
    match inputs.binary_search_by_key(&st, |e| e.0) {
        Ok(i) => {
            let old = core::mem::replace(&mut inputs[i].1, input);
            undo.push(Undo::Input(st, Some(old)));
        }
        Err(i) => {
            inputs.insert(i, (st, input));
            undo.push(Undo::Input(st, None));
        }
    }
}

/// After the exits: drop the inputs of states that are no longer active
/// (v6 keeps only the inputs of states still active), then give the
/// targets each selected transition entered its input. The initial
/// microstep selects no transitions. Returns whether an input changed.
#[inline(never)]
fn update_inputs(
    inputs: &mut Vec<(StateId, StateInput)>,
    undo: &mut Vec<Undo>,
    config: &StateSet,
    selected: &mut Vec<(TransitionId, StateInput)>,
    taken: &[Taken],
    enter: &StateSet,
) -> bool {
    let mut changed = false;
    let mut i = 0;
    while i < inputs.len() {
        let st = inputs[i].0;
        if config.contains(st) {
            i += 1;
        } else {
            let (_, old) = inputs.remove(i);
            undo.push(Undo::Input(st, Some(old)));
            changed = true;
        }
    }
    for (t, input) in selected.drain(..) {
        // Inputs of transitions that lost a conflict are left out.
        let Some(k) = taken.iter().position(|e| e.transition == t) else {
            continue;
        };
        for &st in taken[k].targets.as_slice() {
            if enter.contains(st) {
                set_input(inputs, undo, st, input.clone());
                changed = true;
            }
        }
    }
    changed
}

/// Record the history of every history state whose parent is exited.
#[inline(never)]
fn record_history(
    def: &plusthree_ir::MachineDef,
    exit: &StateSet,
    config: &StateSet,
    recorded: &mut Vec<(StateId, StateSet)>,
) {
    for &h in def.history_states() {
        let p = def.parent(h).expect("history states have a parent");
        if !exit.contains(p) {
            continue;
        }
        let mut v = StateSet::new();
        let deep = def.history_kind(h) == Some(plusthree_ir::HistoryKind::Deep);
        for st in config.iter() {
            if if deep {
                def.is_atomic(st) && def.is_descendant(st, p)
            } else {
                def.parent(st) == Some(p) && st != StateId::ROOT
            } {
                v.insert(st);
            }
        }
        recorded.push((h, v));
    }
}

/// Whether `s` is in a final configuration (v6 `isInFinalState`).
fn in_final(def: &plusthree_ir::MachineDef, config: &StateSet, s: StateId) -> bool {
    match def.kind(s) {
        Kind::Compound => def
            .children(s)
            .iter()
            .any(|&c| def.kind(c) == Kind::Final && config.contains(c)),
        Kind::Parallel => def.children(s).iter().all(|&c| in_final(def, config, c)),
        k => k == Kind::Final,
    }
}

/// Undo this macrostep's history values and state inputs.
#[inline(never)]
fn rollback_history(
    undo: &mut Vec<Undo>,
    history: &mut Vec<(StateId, StateSet)>,
    inputs: &mut Vec<(StateId, StateInput)>,
    selected: &mut Vec<(TransitionId, StateInput)>,
) {
    while let Some(u) = undo.pop() {
        match u {
            Undo::History(h, old) => restore(history, h, old),
            Undo::Input(st, old) => restore(inputs, st, old),
        }
    }
    clear_cold(selected);
}
