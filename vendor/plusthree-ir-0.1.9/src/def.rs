//! [`MachineDef`]: the flattened, immutable machine tables.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Range;

use crate::event::matches_descriptor;
use crate::{
    DataId, Delay, EventId, FnId, HistoryKind, InvokeId, Kind, StateId, StateSet, TagId, TimerId,
    TransitionId, TriggerKey, WildcardId,
};

/// What makes a transition a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Trigger {
    /// An exact event, with a payload key for built-in events.
    Event(TriggerKey),
    /// A wildcard descriptor (`"*"`, `"user.*"`).
    Wildcard(WildcardId),
    /// An eventless transition (`always`, or a choice state's function).
    Always,
    /// A compound state's initial transition. Not a candidate for selection.
    Initial,
    /// A history state's default transition. Not a candidate for selection.
    HistoryDefault,
}

/// A span of the shared target table; read it with [`MachineDef::targets`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Targets {
    pub(crate) start: u32,
    pub(crate) len: u32,
}

impl Targets {
    /// Whether there are no targets.
    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// What a transition does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Body {
    /// A transition object: static targets, `reenter`, and an optional
    /// context patch.
    Static {
        /// Resolved targets, possibly empty (targetless).
        targets: Targets,
        /// v6 `reenter` (default false).
        reenter: bool,
        /// v6 `context`.
        patch: Option<FnId>,
    },
    /// A transition function returning an optional transition.
    Function(FnId),
}

/// The precomputed exit and entry sets of a static transition.
///
/// Built when a static transition's targets are not history states and its
/// whole entry set is static (no history state or function initial is
/// reached while completing default entry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticPlan {
    /// The transition domain. `None` is the whole machine (a reentering
    /// transition whose targets have no common proper ancestor).
    pub domain: Option<StateId>,
    /// Exited states are `config ∩ exit` (ascending ids); exit them in
    /// descending order. Empty for a targetless transition.
    pub exit: Range<u32>,
    /// `exit` as a set, so the exit set is one intersection.
    pub exit_set: StateSet,
    /// The states to enter, including default-entry completion. Enter them in
    /// ascending order.
    pub enter: StateSet,
    /// v6 `statesForDefaultEntry`: entered compound states in this set run
    /// their initial transition's content (input, function).
    pub default_entry: StateSet,
}

/// One transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionDef {
    /// The state that declares it.
    pub source: StateId,
    /// What selects it.
    pub trigger: Trigger,
    /// A predicate checked before the body: a `matches` pattern or a guard.
    pub guard: Option<FnId>,
    /// What it does.
    pub body: Body,
    /// v6 `input` for the entered targets. A function's result overrides it.
    pub input: Option<FnId>,
    /// Metadata.
    pub meta: Option<DataId>,
    /// When taken, also cancel this timer. Set on invoke completion
    /// transitions of an invoke with a `timeout`, as v6 does.
    pub cancel_timer: Option<TimerId>,
    /// The precomputed plan, for static transitions (see [`StaticPlan`]).
    pub plan: Option<StaticPlan>,
}

/// Which sugar a timer comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimerKind {
    /// An `after` entry.
    After,
    /// The state's `timeout`.
    State,
    /// An invoke's `timeout`.
    Invoke(InvokeId),
}

/// A logical timer, scheduled when its state is entered and cancelled when it
/// is exited.
///
/// v6 order: a state's timers are scheduled after its entry function, in
/// [`MachineDef::timers_of`] order, and cancelled in reverse order before its
/// exit function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimerDef {
    /// This timer.
    pub id: TimerId,
    /// The state that schedules it.
    pub state: StateId,
    /// Where it comes from.
    pub kind: TimerKind,
    /// How long it waits.
    pub delay: Delay,
    /// The event raised when it fires.
    pub event: TriggerKey,
}

/// One invoked actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvokeDef {
    /// This invoke.
    pub id: InvokeId,
    /// The state that invokes it.
    pub state: StateId,
    /// The child's id: explicit, or `"{state id}:{index}"`.
    pub actor_id: Box<str>,
    /// The actor source.
    pub src: FnId,
    /// The child's input.
    pub input: Option<FnId>,
    /// v6 `registryKey`.
    pub registry_key: Option<Box<str>>,
    /// The invoke's timeout timer.
    pub timeout: Option<TimerId>,
    /// Whether it has `onSnapshot` transitions (v6 `syncSnapshot`).
    pub sync_snapshot: bool,
}

/// The precomputed default entry of a state; see [`MachineDef::default_entry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultEntry {
    /// The state, its initial chain, and every region of each parallel state,
    /// recursively.
    pub states: StateSet,
    /// v6 `statesForDefaultEntry` for this expansion.
    pub default_entry: StateSet,
}

/// The semantics profile (`docs/design.md` §4.4). Only v6 is built.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Semantics {
    /// `reenter` when a transition does not say.
    pub default_reenter: bool,
}

/// An immutable, validated, flattened machine.
///
/// All per-state tables are indexed by [`StateId`] in pre-order.
#[derive(Clone, Debug)]
pub struct MachineDef {
    pub(crate) id: Box<str>,
    pub(crate) semantics: Semantics,
    // States.
    pub(crate) parent: Vec<StateId>,
    pub(crate) depth: Vec<u8>,
    pub(crate) kind: Vec<Kind>,
    pub(crate) subtree_end: Vec<StateId>,
    pub(crate) key: Vec<Box<str>>,
    pub(crate) state_id: Vec<Box<str>>,
    pub(crate) ids: BTreeMap<Box<str>, StateId>,
    pub(crate) children: Vec<(u32, u32)>,
    pub(crate) child_ids: Vec<StateId>,
    pub(crate) entry: Vec<Option<FnId>>,
    pub(crate) exit: Vec<Option<FnId>>,
    pub(crate) output: Vec<Option<FnId>>,
    pub(crate) meta: Vec<Option<DataId>>,
    pub(crate) tags: Vec<(u32, u32)>,
    pub(crate) tag_ids: Vec<TagId>,
    pub(crate) tag_names: Vec<Box<str>>,
    pub(crate) initial: Vec<Option<TransitionId>>,
    pub(crate) history_default: Vec<Option<TransitionId>>,
    pub(crate) atomic: StateSet,
    pub(crate) histories: Vec<StateId>,
    pub(crate) on_error: StateSet,
    // Transitions.
    pub(crate) transitions: Vec<TransitionDef>,
    pub(crate) state_transitions: Vec<(u32, u32)>,
    pub(crate) target_pool: Vec<StateId>,
    pub(crate) always: Vec<(u32, u32)>,
    // Candidate index: per state, sorted `(key, span of candidate_pool)`.
    pub(crate) index: Vec<(u32, u32)>,
    pub(crate) index_keys: Vec<(TriggerKey, (u32, u32))>,
    // Per state, the wildcard groups longest first, for names not interned.
    pub(crate) wild_groups: Vec<(u32, u32)>,
    pub(crate) wild_group_list: Vec<(WildcardId, (u32, u32))>,
    pub(crate) candidate_pool: Vec<TransitionId>,
    // Per interned event, the states with candidates for it; then the states
    // with wildcard groups (for names not interned). Empty above
    // `DEFAULT_ENTRY_LIMIT` states.
    pub(crate) listeners: Vec<StateSet>,
    // `direct[s * events + e]`: the candidates of `s` for event `e` with any
    // payload, as a span of `candidate_pool`. Empty when the table would be
    // larger than `DIRECT_LIMIT` entries.
    pub(crate) direct: Vec<(u32, u32)>,
    pub(crate) wild_listeners: StateSet,
    // Events.
    pub(crate) events: Vec<Box<str>>,
    pub(crate) event_ids: BTreeMap<Box<str>, EventId>,
    pub(crate) wildcards: Vec<Box<str>>,
    // Timers and invokes.
    pub(crate) timers: Vec<TimerDef>,
    pub(crate) state_timers: Vec<(u32, u32)>,
    pub(crate) invokes: Vec<InvokeDef>,
    pub(crate) state_invokes: Vec<(u32, u32)>,
    // Default entry, when the machine has at most `DEFAULT_ENTRY_LIMIT` states.
    pub(crate) default_entry: Vec<Option<DefaultEntry>>,
}

/// Above this many states the [`MachineDef::default_entry`] table is not built.
pub const DEFAULT_ENTRY_LIMIT: usize = 2048;

/// The largest direct candidate table (states × events) that is built.
pub(crate) const DIRECT_LIMIT: usize = 1 << 18;

#[inline]
pub(crate) fn span<T>(pool: &[T], (start, end): (u32, u32)) -> &[T] {
    &pool[start as usize..end as usize]
}

impl MachineDef {
    /// The machine id (the root's id).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The semantics profile.
    #[inline]
    pub fn semantics(&self) -> Semantics {
        self.semantics
    }

    /// The number of states, including history states.
    #[inline]
    pub fn state_count(&self) -> usize {
        self.kind.len()
    }

    /// The parent of `s`; `None` for the root.
    #[inline]
    pub fn parent(&self, s: StateId) -> Option<StateId> {
        (s != StateId::ROOT).then(|| self.parent[s.index()])
    }

    /// The depth of `s`; the root has depth 0.
    #[inline]
    pub fn depth(&self, s: StateId) -> u8 {
        self.depth[s.index()]
    }

    /// The kind of `s`.
    #[inline]
    pub fn kind(&self, s: StateId) -> Kind {
        self.kind[s.index()]
    }

    /// Whether `s` is atomic for selection: atomic, final or choice (v6
    /// `isAtomicStateNode`).
    #[inline]
    pub fn is_atomic(&self, s: StateId) -> bool {
        matches!(self.kind(s), Kind::Atomic | Kind::Final | Kind::Choice)
    }

    /// Whether `s` is a history state.
    #[inline]
    pub fn is_history(&self, s: StateId) -> bool {
        matches!(self.kind(s), Kind::History(_))
    }

    /// The history kind of `s`, if it is a history state.
    #[inline]
    pub fn history_kind(&self, s: StateId) -> Option<HistoryKind> {
        match self.kind(s) {
            Kind::History(h) => Some(h),
            _ => None,
        }
    }

    /// One past the last descendant of `s`.
    #[inline]
    pub fn subtree_end(&self, s: StateId) -> StateId {
        self.subtree_end[s.index()]
    }

    /// The ids of the strict descendants of `s`.
    #[inline]
    pub fn descendants(&self, s: StateId) -> Range<u32> {
        s.0 + 1..self.subtree_end(s).0
    }

    /// Whether `a` is a strict descendant of `b`. O(1).
    #[inline]
    pub fn is_descendant(&self, a: StateId, b: StateId) -> bool {
        b < a && a < self.subtree_end(b)
    }

    /// The children of `s` that are not history states (v6 `getChildren`),
    /// ascending. For a parallel state these are its regions.
    #[inline]
    pub fn children(&self, s: StateId) -> &[StateId] {
        span(&self.child_ids, self.children[s.index()])
    }

    /// The key of `s` in its parent; empty for the root.
    pub fn key(&self, s: StateId) -> &str {
        &self.key[s.index()]
    }

    /// The v6 id of `s` (`"machine.a.b"` or its declared `id`), used by
    /// `#id` targets. [`state_by_id`](Self::state_by_id) is the inverse.
    pub fn id_of(&self, s: StateId) -> &str {
        &self.state_id[s.index()]
    }

    /// The state with id `id` (without the `#`).
    pub fn state_by_id(&self, id: &str) -> Option<StateId> {
        self.ids.get(id).copied()
    }

    /// The entry function of `s`.
    #[inline]
    pub fn entry(&self, s: StateId) -> Option<FnId> {
        self.entry[s.index()]
    }

    /// The exit function of `s`.
    #[inline]
    pub fn exit(&self, s: StateId) -> Option<FnId> {
        self.exit[s.index()]
    }

    /// The output of a final state or of the root.
    #[inline]
    pub fn output(&self, s: StateId) -> Option<FnId> {
        self.output[s.index()]
    }

    /// The metadata of `s`.
    pub fn meta(&self, s: StateId) -> Option<DataId> {
        self.meta[s.index()]
    }

    /// The tags of `s`.
    pub fn tags(&self, s: StateId) -> &[TagId] {
        span(&self.tag_ids, self.tags[s.index()])
    }

    /// The name of a tag.
    pub fn tag_name(&self, tag: TagId) -> &str {
        &self.tag_names[tag.index()]
    }

    /// The tag named `name`, if any state has it.
    pub fn tag_id(&self, name: &str) -> Option<TagId> {
        self.tag_names
            .iter()
            .position(|t| &**t == name)
            .map(|i| TagId(i as u32))
    }

    /// The initial transition of a compound state.
    #[inline]
    pub fn initial(&self, s: StateId) -> Option<TransitionId> {
        self.initial[s.index()]
    }

    /// The default transition of a history state.
    #[inline]
    pub fn history_default(&self, s: StateId) -> Option<TransitionId> {
        self.history_default[s.index()]
    }

    /// The atomic states (v6 `isAtomicStateNode`).
    pub fn atomic_states(&self) -> &StateSet {
        &self.atomic
    }

    /// Whether `s` declares `onError` transitions. v6 recovers from an
    /// execution error only when an active state declares `onError`, whatever
    /// its guards (`getExecutionErrorEvent`).
    pub fn declares_on_error(&self, s: StateId) -> bool {
        self.on_error.contains(s)
    }

    /// All history states, ascending.
    #[inline]
    pub fn history_states(&self) -> &[StateId] {
        &self.histories
    }

    /// A transition.
    #[inline]
    pub fn transition(&self, t: TransitionId) -> &TransitionDef {
        &self.transitions[t.index()]
    }

    /// The number of transitions.
    pub fn transition_count(&self) -> usize {
        self.transitions.len()
    }

    /// All transitions declared by `s`, in definition order: initial or
    /// history default, eventless, then event transitions.
    pub fn transitions_of(&self, s: StateId) -> impl ExactSizeIterator<Item = TransitionId> + '_ {
        let (a, b) = self.state_transitions[s.index()];
        (a..b).map(TransitionId)
    }

    /// The targets of a static body.
    #[inline]
    pub fn targets(&self, targets: Targets) -> &[StateId] {
        &self.target_pool[targets.start as usize..(targets.start + targets.len) as usize]
    }

    /// The static targets of a transition; empty for a function body.
    #[inline]
    pub fn transition_targets(&self, t: TransitionId) -> &[StateId] {
        match self.transition(t).body {
            Body::Static { targets, .. } => self.targets(targets),
            Body::Function(_) => &[],
        }
    }

    /// The eventless transitions of `s`, in order.
    #[inline]
    pub fn always(&self, s: StateId) -> &[TransitionId] {
        span(&self.candidate_pool, self.always[s.index()])
    }

    /// The candidate transitions of `s` for an event, in v6 `getCandidates`
    /// order: transitions for the exact event name first (in definition
    /// order), then wildcard descriptors, longest first.
    ///
    /// For a built-in event, pass its payload key as `key.arg`; transitions
    /// matching another payload are left out. Final states have no candidates
    /// (they are inert). An event name that is not interned can only match
    /// wildcards; see [`MachineDef::wildcard_candidates`].
    #[inline(always)]
    pub fn candidates(&self, s: StateId, key: TriggerKey) -> &[TransitionId] {
        if key.arg == TriggerKey::ANY && !self.direct.is_empty() {
            let i = s.index() * self.events.len() + key.event.0 as usize;
            return span(&self.candidate_pool, self.direct[i]);
        }
        let entries = span(&self.index_keys, self.index[s.index()]);
        let find = |k: TriggerKey| -> Option<(u32, u32)> {
            if entries.len() <= 8 {
                entries.iter().find(|e| e.0 == k).map(|e| e.1)
            } else {
                entries
                    .binary_search_by(|e| e.0.cmp(&k))
                    .ok()
                    .map(|i| entries[i].1)
            }
        };
        let hit = find(key).or_else(|| {
            (key.arg != TriggerKey::ANY)
                .then(|| find(TriggerKey::event(key.event)))
                .flatten()
        });
        hit.map_or(&[], |r| span(&self.candidate_pool, r))
    }

    /// The states that have candidates for `event` (any payload key), or
    /// `None` if the table is not built (above 2,048
    /// states). Selection only needs to try active states in this set.
    #[inline]
    pub fn listeners(&self, event: EventId) -> Option<&StateSet> {
        self.listeners.get(event.0 as usize)
    }

    /// The states with wildcard candidates, which are the only ones that can
    /// take an event name that is not interned; `None` if the table is not
    /// built.
    #[inline]
    pub fn wildcard_listeners(&self) -> Option<&StateSet> {
        (!self.listeners.is_empty()).then_some(&self.wild_listeners)
    }

    /// The candidates of `s` for an event name that is not interned
    /// ([`MachineDef::event_id`] returns `None`), in v6 order. Only wildcard
    /// descriptors can match such a name.
    pub fn wildcard_candidates<'a>(
        &'a self,
        s: StateId,
        name: &'a str,
    ) -> impl Iterator<Item = TransitionId> + 'a {
        let groups = span(&self.wild_group_list, self.wild_groups[s.index()]);
        // A descriptor equal to the name is an exact match and comes first.
        let exact = groups
            .iter()
            .filter(move |(w, _)| self.wildcard(*w) == name);
        let wild = groups.iter().filter(move |(w, _)| {
            let d = self.wildcard(*w);
            d != name && matches_descriptor(name, d)
        });
        exact
            .chain(wild)
            .flat_map(move |(_, r)| span(&self.candidate_pool, *r).iter().copied())
    }

    /// The interned id of an event name.
    #[inline]
    pub fn event_id(&self, name: &str) -> Option<EventId> {
        self.event_ids.get(name).copied()
    }

    /// The name of an event.
    pub fn event_name(&self, event: EventId) -> &str {
        &self.events[event.index()]
    }

    /// The number of interned events, built-ins included. Ids are dense.
    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// A wildcard descriptor.
    pub fn wildcard(&self, w: WildcardId) -> &str {
        &self.wildcards[w.index()]
    }

    /// A timer.
    pub fn timer(&self, t: TimerId) -> &TimerDef {
        &self.timers[t.index()]
    }

    /// The timers of `s`, in scheduling order.
    #[inline]
    pub fn timers_of(&self, s: StateId) -> &[TimerDef] {
        span(&self.timers, self.state_timers[s.index()])
    }

    /// An invoke.
    pub fn invoke(&self, i: InvokeId) -> &InvokeDef {
        &self.invokes[i.index()]
    }

    /// The number of invokes.
    pub fn invoke_count(&self) -> usize {
        self.invokes.len()
    }

    /// The invokes of `s`, in order. Final states never start theirs.
    #[inline]
    pub fn invokes_of(&self, s: StateId) -> &[InvokeDef] {
        span(&self.invokes, self.state_invokes[s.index()])
    }

    /// The precomputed default entry of `s`: `s`, its initial chain and every
    /// region of each parallel state, recursively, plus the matching v6
    /// `statesForDefaultEntry`.
    ///
    /// `None` when the expansion reaches a history state or a function
    /// initial (it then depends on runtime data), or when the machine has more
    /// than 2,048 states. [`MachineDef::enter_set`] falls back to walking the
    /// tree in those cases.
    #[inline]
    pub fn default_entry(&self, s: StateId) -> Option<&DefaultEntry> {
        self.default_entry.get(s.index())?.as_ref()
    }

    /// Resolve a target string relative to `source` the way v6
    /// `resolveTarget` does: `"#id"`, `".child.path"` (inside `source`), or
    /// `"sibling.path"` (from `source`'s parent). For transition functions
    /// that return string targets.
    pub fn resolve_target(&self, source: StateId, target: &str) -> Option<StateId> {
        crate::build::resolve_target(self, source, target).ok()
    }
}
