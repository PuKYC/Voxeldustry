//! Microstep-level inspection (design §13.6): [`Machine::microsteps`],
//! [`Machine::initial_microsteps`] and [`Machine::next_transitions`], the
//! counterparts of v6 `getMicrosteps`, `getInitialMicrosteps` and
//! `getNextTransitions`. They are built on the [`Observer`] hook and never
//! touch the caller's snapshot.

use alloc::vec::Vec;
use core::ops::Range;

use plusthree_ir::{TransitionId, Trigger};

use crate::effects::{Effect, Effects, Microstep, MicrostepKind, Observer, Taken};
use crate::machine::Machine;
use crate::snapshot::{Snapshot, Status};
use crate::types::{ChildOutput, ChildSnapshot, Envelope, Types};

/// One microstep of a [`Microsteps`] run.
#[non_exhaustive]
pub struct MicrostepRecord<T: Types> {
    /// Its kind.
    pub kind: MicrostepKind,
    /// The event dequeued for selection, if any.
    pub event: Option<Envelope<T>>,
    /// The transitions taken, in selection order.
    pub transitions: Vec<Taken>,
    /// The snapshot after the microstep.
    pub snapshot: Snapshot<T>,
    effects: Range<usize>,
}

/// The microsteps of one macrostep, as a pure computation: each
/// microstep's transitions, effects and snapshot, and the macrostep's
/// result. A macrostep that failed and recovered lists only the recovering
/// microsteps, as the kernel reports them.
pub struct Microsteps<T: Types> {
    steps: Vec<MicrostepRecord<T>>,
    effects: Vec<Effect<T>>,
    snapshot: Snapshot<T>,
}

impl<T: Types> Microsteps<T> {
    /// The microsteps, in order.
    pub fn steps(&self) -> &[MicrostepRecord<T>] {
        &self.steps
    }

    /// The effects of microstep `i`.
    pub fn effects_of(&self, i: usize) -> &[Effect<T>] {
        &self.effects[self.steps[i].effects.clone()]
    }

    /// Every effect of the macrostep, including those after the last
    /// microstep (the deferred `Start`s of new children).
    pub fn effects(&self) -> &[Effect<T>] {
        &self.effects
    }

    /// The snapshot after the macrostep.
    pub fn snapshot(&self) -> &Snapshot<T> {
        &self.snapshot
    }
}

struct Collect<T: Types> {
    steps: Vec<MicrostepRecord<T>>,
    seen: usize,
}

impl<T: Types> Observer<T> for Collect<T>
where
    T::Error: Clone,
    ChildOutput<T>: Clone,
    ChildSnapshot<T>: Clone,
{
    fn microstep(&mut self, step: &Microstep<'_, T>) {
        let start = self.seen;
        self.seen += step.effects.len();
        self.steps.push(MicrostepRecord {
            kind: step.kind,
            event: step.event.cloned(),
            transitions: step.transitions.to_vec(),
            snapshot: step.snapshot.clone(),
            effects: start..self.seen,
        });
    }

    fn aborted(&mut self) {
        self.steps.clear();
        self.seen = 0;
    }
}

impl<T: Types> Machine<T>
where
    T::Error: Clone,
    ChildOutput<T>: Clone,
    ChildSnapshot<T>: Clone,
{
    /// The microsteps `event` would cause from `snap` (v6 `getMicrosteps`).
    /// `snap` is left as it is; nothing is executed.
    pub fn microsteps(&self, snap: &Snapshot<T>, event: T::Event) -> Microsteps<T> {
        let mut next = snap.clone();
        let mut fx = Effects::new();
        let mut obs = Collect {
            steps: Vec::new(),
            seen: 0,
        };
        self.step_with(&mut next, Envelope::Event(event), &mut fx, &(), &mut obs);
        Microsteps {
            steps: obs.steps,
            effects: fx.drain().collect(),
            snapshot: next,
        }
    }

    /// The microsteps of the initial transition from `input` (v6
    /// `getInitialMicrosteps`). `Err` when the context cannot be built.
    pub fn initial_microsteps(&self, input: T::Input) -> Result<Microsteps<T>, T::Error> {
        let mut fx = Effects::new();
        let mut obs = Collect {
            steps: Vec::new(),
            seen: 0,
        };
        let snapshot = self.initial_with(input, &mut fx, &(), &mut obs)?;
        Ok(Microsteps {
            steps: obs.steps,
            effects: fx.drain().collect(),
            snapshot,
        })
    }
}

impl<T: Types> Machine<T> {
    /// Every transition that could be taken next from `snap`, whatever its
    /// guard says (v6 `getNextTransitions`): for each active atomic state
    /// in document order, the transitions of the state and then of each
    /// ancestor not listed yet, with each state's event-triggered
    /// transitions (including `after`, done and invoke completions) before
    /// its eventless ones. Empty unless the machine is active.
    pub fn next_transitions(&self, snap: &Snapshot<T>) -> Vec<TransitionId> {
        let mut out = Vec::new();
        if snap.status() != Status::Active {
            return out;
        }
        let def = self.def();
        let mut visited = Vec::new();
        for leaf in snap.config().iter().filter(|&s| def.is_atomic(s)) {
            let mut s = Some(leaf);
            while let Some(st) = s {
                if !visited.contains(&st) {
                    visited.push(st);
                    let ts = || {
                        def.transitions_of(st)
                            .map(|t| (t, &def.transition(t).trigger))
                    };
                    out.extend(
                        ts().filter(|(_, tr)| {
                            matches!(tr, Trigger::Event(_) | Trigger::Wildcard(_))
                        })
                        .map(|(t, _)| t),
                    );
                    out.extend(
                        ts().filter(|(_, tr)| matches!(tr, Trigger::Always))
                            .map(|(t, _)| t),
                    );
                }
                s = def.parent(st);
            }
        }
        out
    }
}
