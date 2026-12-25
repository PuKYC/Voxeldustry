//! [`Machine`]: a [`MachineDef`] bound to its implementations.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use plusthree_ir::{Body, Delay, EventId, FnId, Kind, MachineDef, StateId, StateSet, Trigger};

use crate::args::{Args, Enq, Patch, Transition};
use crate::types::{Event, StateInput, Types};

/// A transition function (`Body::Function`, a choice state, a function
/// initial). Enabled when it returns `Some` or enqueues something.
pub type TransitionFn<T> = dyn Fn(&Args<'_, T>, &mut Enq<'_, T>) -> Result<Option<Transition<T>>, <T as Types>::Error>
    + Send
    + Sync;
/// An entry or exit function, or the content of a static transition (its
/// actions and context patch).
pub type ActionFn<T> = dyn Fn(&Args<'_, T>, &mut Enq<'_, T>) -> Result<Option<Patch<T>>, <T as Types>::Error>
    + Send
    + Sync;
/// A guard, or a `matches` predicate.
pub type GuardFn<T> = dyn Fn(&Args<'_, T>) -> Result<bool, <T as Types>::Error> + Send + Sync;
/// A delay computed when its timer is scheduled.
pub type DelayFn<T> = dyn Fn(&Args<'_, T>) -> Result<Duration, <T as Types>::Error> + Send + Sync;
/// The input a transition gives the states it enters (v6 `input`).
pub type InputFn<T> = dyn Fn(&Args<'_, T>) -> Result<StateInput, <T as Types>::Error> + Send + Sync;
/// The output of a final state or of the machine.
pub type OutputFn<T> =
    dyn Fn(&Args<'_, T>) -> Result<<T as Types>::Output, <T as Types>::Error> + Send + Sync;
/// Builds the source of an invoked child (its logic and input) when its
/// state is entered.
pub type ActorFn<T> =
    dyn Fn(&Args<'_, T>) -> Result<<T as Types>::Children, <T as Types>::Error> + Send + Sync;
/// Creates the initial context from the machine input.
pub type ContextFn<T> = dyn Fn(&<T as Types>::Input) -> Result<<T as Types>::Context, <T as Types>::Error>
    + Send
    + Sync;

/// The implementation behind one [`FnId`]. Its role is fixed by where the
/// id appears in the [`MachineDef`]:
///
/// | Where | Role |
/// | --- | --- |
/// | `Body::Function` (incl. choice states and function initials) | [`Transition`](Implementation::Transition) |
/// | `entry`, `exit`, `Body::Static { patch }` | [`Action`](Implementation::Action) |
/// | `TransitionDef::guard` | [`Guard`](Implementation::Guard) |
/// | `Delay::Fn` | [`Delay`](Implementation::Delay) |
/// | `output` | [`Output`](Implementation::Output) |
/// | `InvokeDef::src` | [`Actor`](Implementation::Actor) |
/// | `TransitionDef::input` (incl. initial transitions) | [`Input`](Implementation::Input) |
///
/// An invoke's `input` is not called by the kernel: its
/// [`Actor`](Implementation::Actor) builds the whole child source, input
/// included. [`Machine::new`] ignores it.
pub enum Implementation<T: Types> {
    /// A transition function.
    Transition(Arc<TransitionFn<T>>),
    /// An entry/exit function or static transition content.
    Action(Arc<ActionFn<T>>),
    /// A guard.
    Guard(Arc<GuardFn<T>>),
    /// A delay.
    Delay(Arc<DelayFn<T>>),
    /// An output.
    Output(Arc<OutputFn<T>>),
    /// The source of an invoked child.
    Actor(Arc<ActorFn<T>>),
    /// A transition's input.
    Input(Arc<InputFn<T>>),
    /// Not used by the kernel (invoke inputs).
    Unused,
}

impl<T: Types> Clone for Implementation<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Transition(f) => Self::Transition(f.clone()),
            Self::Action(f) => Self::Action(f.clone()),
            Self::Guard(f) => Self::Guard(f.clone()),
            Self::Delay(f) => Self::Delay(f.clone()),
            Self::Output(f) => Self::Output(f.clone()),
            Self::Actor(f) => Self::Actor(f.clone()),
            Self::Input(f) => Self::Input(f.clone()),
            Self::Unused => Self::Unused,
        }
    }
}

impl<T: Types> Implementation<T> {
    /// Wrap a transition function.
    pub fn transition(
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> Result<Option<Transition<T>>, T::Error>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::Transition(Arc::new(f))
    }

    /// Wrap an action function.
    pub fn action(
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> Result<Option<Patch<T>>, T::Error>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::Action(Arc::new(f))
    }

    /// Wrap a guard.
    pub fn guard(
        f: impl Fn(&Args<'_, T>) -> Result<bool, T::Error> + Send + Sync + 'static,
    ) -> Self {
        Self::Guard(Arc::new(f))
    }

    /// Wrap a delay.
    pub fn delay(
        f: impl Fn(&Args<'_, T>) -> Result<Duration, T::Error> + Send + Sync + 'static,
    ) -> Self {
        Self::Delay(Arc::new(f))
    }

    /// Wrap an output.
    pub fn output(
        f: impl Fn(&Args<'_, T>) -> Result<T::Output, T::Error> + Send + Sync + 'static,
    ) -> Self {
        Self::Output(Arc::new(f))
    }

    /// Wrap an invoke source.
    pub fn actor(
        f: impl Fn(&Args<'_, T>) -> Result<T::Children, T::Error> + Send + Sync + 'static,
    ) -> Self {
        Self::Actor(Arc::new(f))
    }

    /// Wrap a transition input.
    pub fn input(
        f: impl Fn(&Args<'_, T>) -> Result<StateInput, T::Error> + Send + Sync + 'static,
    ) -> Self {
        Self::Input(Arc::new(f))
    }

    fn role(&self) -> Role {
        match self {
            Self::Transition(_) => Role::Transition,
            Self::Action(_) => Role::Action,
            Self::Guard(_) => Role::Guard,
            Self::Delay(_) => Role::Delay,
            Self::Output(_) => Role::Output,
            Self::Actor(_) => Role::Actor,
            Self::Input(_) => Role::Input,
            Self::Unused => Role::Unused,
        }
    }
}

/// What an implementation is called, for exporting a machine as MachineJSON
/// (design §7). The kernel never reads it.
///
/// Export writes the name where MachineJSON takes a reference, such as a
/// guard's `{"type": name}`, and names an [`Anonymous`](Label::Anonymous)
/// implementation after where the machine uses it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Label {
    /// A closure, or an implementation nobody named.
    #[default]
    Anonymous,
    /// A named function.
    Named(Arc<str>),
    /// The guard of a transition for one child's events
    /// ([`StateBuilder::on_actor`](crate::StateBuilder::on_actor)): it
    /// checks that the event comes from the child `actor`, then calls the
    /// transition's own guard, if it has one.
    Actor {
        /// The child id.
        actor: Arc<str>,
        /// The label of the transition's own guard.
        guard: Option<Box<Label>>,
    },
}

impl Label {
    /// The label of `f`: [`Named`](Label::Named) with the function's name
    /// when `f` is a function item or method, such as `is_positive` for
    /// `self::is_positive`, and [`Anonymous`](Label::Anonymous) for a
    /// closure. The name is the last path segment of
    /// [`core::any::type_name`].
    pub fn of<F>(f: &F) -> Label {
        let _ = f;
        let path = core::any::type_name::<F>();
        if path.contains("{{") {
            // A closure, or a function inside one.
            return Label::Anonymous;
        }
        // The last segment outside generic arguments: `a::F<b::C>::g` is `g`.
        let (mut depth, mut start, mut end) = (0, 0, path.len());
        for (i, c) in path.char_indices() {
            match c {
                '<' => {
                    if depth == 0 {
                        end = i;
                    }
                    depth += 1;
                }
                '>' => depth -= 1,
                ':' if depth == 0 => {
                    start = i + 1;
                    end = path.len();
                }
                _ => {}
            }
        }
        let name = path.get(start..end).unwrap_or_default();
        let ident = name
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_alphanumeric() || c == '_');
        if ident {
            Label::Named(name.into())
        } else {
            Label::Anonymous
        }
    }
}

/// What a [`FnId`] is used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// See [`Implementation::Transition`].
    Transition,
    /// See [`Implementation::Action`].
    Action,
    /// See [`Implementation::Guard`].
    Guard,
    /// See [`Implementation::Delay`].
    Delay,
    /// See [`Implementation::Output`].
    Output,
    /// See [`Implementation::Actor`].
    Actor,
    /// See [`Implementation::Input`].
    Input,
    /// See [`Implementation::Unused`].
    Unused,
}

/// Why [`Machine::new`] rejected the implementations.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BindError {
    /// The definition uses a [`FnId`] that has no implementation.
    Missing(FnId),
    /// The implementation has the wrong role for where the id is used.
    WrongRole {
        /// The id.
        id: FnId,
        /// The role the definition needs.
        expected: Role,
        /// The role supplied.
        found: Role,
    },
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BindError::Missing(id) => write!(f, "no implementation for FnId({})", id.0),
            BindError::WrongRole {
                id,
                expected,
                found,
            } => write!(
                f,
                "FnId({}) is used as {expected:?} but implements {found:?}",
                id.0
            ),
        }
    }
}

impl core::error::Error for BindError {}

/// A machine definition bound to its implementations. Immutable and
/// shareable; all per-instance state lives in a [`Snapshot`](crate::Snapshot).
pub struct Machine<T: Types> {
    pub(crate) def: MachineDef,
    pub(crate) fns: Box<[Implementation<T>]>,
    labels: Box<[Label]>,
    pub(crate) context: Arc<ContextFn<T>>,
    /// `Event::NAMES[i]` -> interned id.
    pub(crate) kinds: Box<[Option<EventId>]>,
    /// States that declare `onError` (v6 checks the declaration).
    pub(crate) on_error: StateSet,
    /// States whose exit does more than leave the configuration: an exit
    /// function or timers to cancel. Exits of other states are one bit
    /// operation.
    pub(crate) exit_work: StateSet,
    /// States whose entry does more than join the configuration: an entry
    /// function, timers to schedule, function-initial content, or final-state
    /// completion.
    pub(crate) entry_work: StateSet,
    /// Compound states whose static initial transition has an input.
    pub(crate) initial_inputs: StateSet,
    /// Whether any transition, initial ones included, has an input. When
    /// not, the microstep skips all state-input work but dropping.
    pub(crate) has_inputs: bool,
    /// Parents of history states: exiting one records history.
    pub(crate) history_parents: StateSet,
    pub(crate) has_eventless: bool,
    /// Per transition: whether it always takes the plain microstep when it
    /// is the only one selected (see `Run::plain_microstep`).
    pub(crate) plain: Box<[bool]>,
    /// Atomic states with an eventless transition on themselves or an
    /// ancestor: the only ones eventless selection can take anything for.
    pub(crate) eventless_atoms: StateSet,
    pub(crate) max_microsteps: u32,
}

/// The tables [`Machine::new`] derives from the definition. Computed
/// without `T`, so they compile once rather than once per machine type.
struct Tables {
    kinds: Box<[Option<EventId>]>,
    on_error: StateSet,
    exit_work: StateSet,
    entry_work: StateSet,
    initial_inputs: StateSet,
    has_inputs: bool,
    history_parents: StateSet,
    has_eventless: bool,
    plain: Box<[bool]>,
    eventless_atoms: StateSet,
}

impl Tables {
    /// Check that `roles` (indexed by [`FnId`]) fit where `def` uses each
    /// id, and derive the tables. `names` are the event names
    /// (`Event::NAMES`).
    fn new(def: &MachineDef, roles: &[Role], names: &[&str]) -> Result<Tables, BindError> {
        let check = |id: FnId, expected: Role| -> Result<(), BindError> {
            let found = roles
                .get(id.index())
                .copied()
                .ok_or(BindError::Missing(id))?;
            if found == expected {
                Ok(())
            } else {
                Err(BindError::WrongRole {
                    id,
                    expected,
                    found,
                })
            }
        };
        let mut on_error = StateSet::with_capacity(def.state_count());
        let mut exit_work = StateSet::with_capacity(def.state_count());
        let mut entry_work = StateSet::with_capacity(def.state_count());
        let mut history_parents = StateSet::with_capacity(def.state_count());
        let mut initial_inputs = StateSet::with_capacity(def.state_count());
        let mut has_inputs = false;
        let mut has_eventless = false;
        let mut eventless_scope = StateSet::with_capacity(def.state_count());
        for i in 0..def.state_count() {
            let s = StateId(i as u32);
            if let Some(f) = def.entry(s) {
                check(f, Role::Action)?;
            }
            if let Some(f) = def.exit(s) {
                check(f, Role::Action)?;
            }
            if let Some(f) = def.output(s) {
                check(f, Role::Output)?;
            }
            if def.declares_on_error(s) {
                on_error.insert(s);
            }
            has_eventless |= !def.always(s).is_empty();
            // Pre-order: the parent's scope is already known.
            if !def.always(s).is_empty()
                || def.parent(s).is_some_and(|p| eventless_scope.contains(p))
            {
                eventless_scope.insert(s);
            }
            let timers = def.kind(s) != Kind::Final && !def.timers_of(s).is_empty();
            // Invokes are spawned on entry and stopped on exit.
            let invokes = !def.invokes_of(s).is_empty();
            if def.exit(s).is_some() || timers || invokes {
                exit_work.insert(s);
            }
            let function_initial = def
                .initial(s)
                .is_some_and(|t| matches!(def.transition(t).body, Body::Function(_)));
            let initial_input = !function_initial
                && def
                    .initial(s)
                    .is_some_and(|t| def.transition(t).input.is_some());
            if initial_input {
                initial_inputs.insert(s);
            }
            if def.entry(s).is_some()
                || timers
                || invokes
                || function_initial
                || initial_input
                || def.kind(s) == Kind::Final
            {
                entry_work.insert(s);
            }
            if def.is_history(s) {
                history_parents.insert(def.parent(s).expect("history states have a parent"));
            }
            for timer in def.timers_of(s) {
                if let Delay::Fn(f) = timer.delay {
                    check(f, Role::Delay)?;
                }
            }
            for inv in def.invokes_of(s) {
                check(inv.src, Role::Actor)?;
            }
            let _ = def.kind(s) == Kind::Final;
        }
        for i in 0..def.transition_count() {
            let t = def.transition(plusthree_ir::TransitionId(i as u32));
            if let Some(g) = t.guard {
                check(g, Role::Guard)?;
            }
            if let Some(f) = t.input {
                check(f, Role::Input)?;
                has_inputs = true;
            }
            match t.body {
                Body::Function(f) => check(f, Role::Transition)?,
                Body::Static { patch: Some(f), .. } => check(f, Role::Action)?,
                Body::Static { .. } => {}
            }
            let _ = matches!(t.trigger, Trigger::Always);
        }
        eventless_scope.intersect_with(def.atomic_states());
        let mut exit_check = exit_work.clone();
        exit_check.union_with(&history_parents);
        let plain = (0..def.transition_count())
            .map(|i| {
                let t = def.transition(plusthree_ir::TransitionId(i as u32));
                let Body::Static {
                    targets, reenter, ..
                } = t.body
                else {
                    return false;
                };
                if t.cancel_timer.is_some() || t.input.is_some() {
                    return false;
                }
                match &t.plan {
                    _ if targets.is_empty() => !reenter,
                    Some(p) => {
                        !p.exit_set.intersects(&exit_check) && !p.enter.intersects(&entry_work)
                    }
                    None => false,
                }
            })
            .collect();
        let kinds = names.iter().map(|n| def.event_id(n)).collect();
        Ok(Tables {
            kinds,
            on_error,
            exit_work,
            entry_work,
            initial_inputs,
            has_inputs,
            history_parents,
            has_eventless,
            plain,
            eventless_atoms: eventless_scope,
        })
    }
}

impl<T: Types> Machine<T> {
    /// Bind `def` to `fns` (indexed by [`FnId`]) and a context factory.
    pub fn new(
        def: MachineDef,
        fns: Vec<Implementation<T>>,
        context: impl Fn(&T::Input) -> Result<T::Context, T::Error> + Send + Sync + 'static,
    ) -> Result<Self, BindError> {
        let roles: Vec<Role> = fns.iter().map(Implementation::role).collect();
        let Tables {
            kinds,
            on_error,
            exit_work,
            entry_work,
            initial_inputs,
            has_inputs,
            history_parents,
            has_eventless,
            plain,
            eventless_atoms,
        } = Tables::new(&def, &roles, T::Event::NAMES)?;
        Ok(Machine {
            def,
            labels: alloc::vec![Label::Anonymous; fns.len()].into_boxed_slice(),
            fns: fns.into_boxed_slice(),
            context: Arc::new(context),
            kinds,
            on_error,
            exit_work,
            entry_work,
            initial_inputs,
            has_inputs,
            history_parents,
            has_eventless,
            plain,
            eventless_atoms,
            max_microsteps: 10_000,
        })
    }

    /// The definition.
    pub fn def(&self) -> &MachineDef {
        &self.def
    }

    /// The label of implementation `f`, for export.
    /// [`Anonymous`](Label::Anonymous) unless the builder or
    /// [`with_labels`](Self::with_labels) named it.
    pub fn label(&self, f: FnId) -> &Label {
        static ANONYMOUS: Label = Label::Anonymous;
        self.labels.get(f.index()).unwrap_or(&ANONYMOUS)
    }

    /// Set the labels of implementations. The builder labels the
    /// implementations it binds; [`Machine::new`] leaves them all
    /// [`Anonymous`](Label::Anonymous). Ids without an implementation are
    /// ignored.
    pub fn with_labels(mut self, labels: impl IntoIterator<Item = (FnId, Label)>) -> Self {
        for (f, label) in labels {
            if let Some(l) = self.labels.get_mut(f.index()) {
                *l = label;
            }
        }
        self
    }

    /// Change the microstep bound of one macrostep (D1; default 10,000).
    pub fn with_max_microsteps(mut self, max: u32) -> Self {
        self.max_microsteps = max;
        self
    }

    pub(crate) fn transition_fn(&self, f: FnId) -> &TransitionFn<T> {
        match &self.fns[f.index()] {
            Implementation::Transition(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }

    pub(crate) fn action_fn(&self, f: FnId) -> &ActionFn<T> {
        match &self.fns[f.index()] {
            Implementation::Action(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }

    pub(crate) fn guard_fn(&self, f: FnId) -> &GuardFn<T> {
        match &self.fns[f.index()] {
            Implementation::Guard(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }

    pub(crate) fn delay_fn(&self, f: FnId) -> &DelayFn<T> {
        match &self.fns[f.index()] {
            Implementation::Delay(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }

    pub(crate) fn input_fn(&self, f: FnId) -> &InputFn<T> {
        match &self.fns[f.index()] {
            Implementation::Input(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }

    pub(crate) fn actor_fn(&self, f: FnId) -> &ActorFn<T> {
        match &self.fns[f.index()] {
            Implementation::Actor(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }

    pub(crate) fn output_fn(&self, f: FnId) -> &OutputFn<T> {
        match &self.fns[f.index()] {
            Implementation::Output(f) => &**f,
            _ => unreachable!("checked by Machine::new"),
        }
    }
}
