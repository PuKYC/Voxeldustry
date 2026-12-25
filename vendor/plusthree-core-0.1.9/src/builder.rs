//! The typed builder (design §5.3): states keyed by name, transitions keyed by
//! event kind, implementations given as closures. [`StateBuilder::build`]
//! numbers the [`FnId`]s, builds the [`MachineDef`] and binds a [`Machine`].
//!
//! ```
//! # use plusthree_core::*;
//! # use core::time::Duration;
//! # #[derive(Clone, Default)] struct Ctx { count: u32 }
//! # impl Context for Ctx { type Patch = Option<u32>;
//! #     fn apply(&mut self, p: Option<u32>) -> Option<u32> { p.map(|n| core::mem::replace(&mut self.count, n)) } }
//! # #[derive(Clone)] enum Ev { Inc }
//! # #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)] enum EvKind { Inc }
//! # impl Event for Ev { const NAMES: &'static [&'static str] = &["Inc"];
//! #     fn name(&self) -> &str { "Inc" } fn index(&self) -> Option<usize> { Some(0) } }
//! # impl EventKinds for Ev { type Kind = EvKind; fn kind(&self) -> EvKind { EvKind::Inc }
//! #     fn kind_index(_: EvKind) -> usize { 0 } }
//! # struct Counter;
//! # impl Types for Counter { type Context = Ctx; type Event = Ev; type Effect = ();
//! #     type Emitted = (); type Input = (); type Output = (); type Error = (); type Children = (); }
//! let m = Machine::<Counter>::builder("counter")
//!     .initial("active")
//!     .state("active", |s| s
//!         .on_fn(EvKind::Inc, |a, _| Transition::<Counter>::stay().patch(|_| Some(a.context.count + 1)))
//!         .after(Duration::from_secs(5), "idle"))
//!     .state("idle", |s| s.on(EvKind::Inc, "active"))
//!     .build()
//!     .unwrap();
//! # let _ = m;
//! ```
//!
//! # Closures and inference
//!
//! Every method that takes a closure names its signature directly, so
//! closures need no type annotations: `|a, enq| ...` gets
//! `a: &Args<T>` and `enq: &mut Enq<T>`. That is why a transition comes in
//! three forms, one method each:
//!
//! - `on(kind, "target")`: a static transition to targets (a `&str`, a
//!   `String`, an array of them, or a [`StateRef`]);
//! - `on_fn(kind, |a, enq| ...)`: a transition function. It returns any
//!   [`TransitionOutput`]: a `Transition`, an `Option<Transition>` or `()`
//!   (both may decline), or one of those in a `Result`;
//! - `on_with(kind, |t| t.to("target").guard(..).action(..))`: a static
//!   transition with a guard, content or `reenter`, configured on a
//!   [`TransitionBuilder`].
//!
//! One annotation remains: Rust checks `Transition::stay().patch(|p| ..)`
//! before it knows the closure returns a `Transition<T>`, so `p` has no
//! type yet. Name the machine there, `Transition::<Counter>::stay()`, or
//! pass the patch by value with `with_patch`. (`machine!` handlers need
//! neither: inside them `Transition` already means the machine's
//! transition type.)
//!
//! `on_wildcard`, `always`, `after`, `on_done` and `on_error` follow the
//! same pattern.
//!
//! # Wildcards, delay functions and function initials
//!
//! - `on_wildcard("user.*", ..)` handles every event matching a v6 wildcard
//!   descriptor. Its handlers can get any event, built-in ones included for
//!   `"*"`, so they read it from `a.event`, an [`Envelope`](crate::Envelope).
//! - `delay("backoff", |a| ..)` declares a delay function for the state and
//!   its descendants, and `after("backoff", ..)` uses it (v6 `delays`).
//! - `initial_fn(|a, enq| ..)` computes a compound state's initial child.
//!
//! # Children
//!
//! - `invoke(|a| Kids::Fetch(..), |i| i.on_done(..).on_error(..))` starts a
//!   child when the state is entered and stops it when the state is exited
//!   (v6 `invoke`), configured on an [`InvokeBuilder`]. Its `onDone`,
//!   `onError` and `onSnapshot` handlers read the child's typed output,
//!   error or snapshot with [`Args::actor_output`], [`Args::actor_error`]
//!   and [`Args::actor_snapshot`].
//! - Actions spawn, stop and message children with
//!   [`Enq::spawn`], [`Enq::stop`] and [`Enq::send_to`]. `on_actor(ActorEvent::Done,
//!   "id", ..)` handles the events of a child by id, spawned or invoked (v6
//!   `on: { "xstate.done.actor.id": .. }`).

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::fmt;
use core::marker::PhantomData;
use core::time::Duration;

use plusthree_ir::{
    BuildError, Delay, ErrorKind, FnId, HistoryKind, InvokeConfig, Kind, MachineDef, StateConfig,
    StateId, TransitionConfig,
};

use crate::args::{Args, Enq, Patch, Transition};
use crate::machine::{ContextFn, Implementation, Label, Machine};
use crate::types::{EventKinds, Types};

// The builders keep their definitions in the non-generic `*Data` structs
// below and hold each user implementation as an `Implementation<T>` behind
// `dyn Any`. Lowering the definition to the IR, and dropping it, then compile
// once instead of once per machine type; only registering a closure and the
// final `downcast` in `build` know `T`.

/// A type-erased `Implementation<T>`.
type AnyImp = Box<dyn Any + Send + Sync>;

/// An implementation and its label.
struct Imp {
    f: AnyImp,
    label: Label,
}

impl Imp {
    // Not inlined: one copy per machine type instead of one per closure.
    #[inline(never)]
    fn new<T: Types>(f: Implementation<T>, label: Label) -> Self {
        Imp {
            f: Box::new(f),
            label,
        }
    }
}

/// The implementation in `f`, which a builder for machine `T` erased.
fn unerase<T: Types>(f: AnyImp) -> Implementation<T> {
    *f.downcast()
        .expect("a builder for machine T holds T's implementations")
}

/// Something that names a state of machine `T`: a [`StateId`] or a typed
/// [`StateRef`].
pub trait StateKey<T: Types> {
    /// The state.
    fn state_id(&self) -> StateId;
}

impl<T: Types> StateKey<T> for StateId {
    fn state_id(&self) -> StateId {
        *self
    }
}

impl<T: Types> StateKey<T> for StateRef<T> {
    fn state_id(&self) -> StateId {
        self.id
    }
}

/// A typed handle to a state of machine `T`, as generated by `machine!`
/// (`counter::states::ACTIVE`). Pass it to
/// [`Snapshot::matches`](crate::Snapshot::matches), [`Transition::to`], or
/// use it as a builder target.
///
/// Handles are constants, so they work as `match` patterns against
/// [`Snapshot::leaf`](crate::Snapshot::leaf) and
/// [`Snapshot::active_child`](crate::Snapshot::active_child):
/// `Some(counter::states::ACTIVE) => ..`. That needs `T: PartialEq + Eq`,
/// which `machine!` derives for the types it generates.
#[derive(PartialEq, Eq)]
pub struct StateRef<T> {
    id: StateId,
    _machine: PhantomData<fn() -> T>,
}

impl<T> StateRef<T> {
    /// A handle to the state numbered `id`. `machine!` checks its handles
    /// against the built definition.
    pub const fn new(id: StateId) -> Self {
        StateRef {
            id,
            _machine: PhantomData,
        }
    }

    /// The state.
    pub const fn id(self) -> StateId {
        self.id
    }
}

impl<T> Clone for StateRef<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for StateRef<T> {}

impl<T> fmt::Debug for StateRef<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StateRef({})", self.id.0)
    }
}

impl<T> From<StateRef<T>> for StateId {
    fn from(s: StateRef<T>) -> StateId {
        s.id
    }
}

/// What a transition function may return.
pub trait TransitionOutput<T: Types> {
    /// The full result type.
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error>;
}

impl<T: Types> TransitionOutput<T> for Transition<T> {
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error> {
        Ok(Some(self))
    }
}

impl<T: Types> TransitionOutput<T> for Option<Transition<T>> {
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error> {
        Ok(self)
    }
}

/// Like `None`: the transition is taken, targetless, only when the function
/// enqueued something; otherwise the event is declined and passes to the
/// parent state. Return [`Transition::stay`] to take it regardless.
impl<T: Types> TransitionOutput<T> for () {
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error> {
        Ok(None)
    }
}

impl<T: Types> TransitionOutput<T> for Result<Transition<T>, T::Error> {
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error> {
        self.map(Some)
    }
}

impl<T: Types> TransitionOutput<T> for Result<Option<Transition<T>>, T::Error> {
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error> {
        self
    }
}

impl<T: Types> TransitionOutput<T> for Result<(), T::Error> {
    fn into_result(self) -> Result<Option<Transition<T>>, T::Error> {
        self.map(|()| None)
    }
}

/// What an entry/exit function or transition content may return: nothing,
/// an optional patch, or either in a `Result`.
pub trait ActionOutput<T: Types> {
    /// The full result type.
    fn into_result(self) -> Result<Option<Patch<T>>, T::Error>;
}

impl<T: Types> ActionOutput<T> for () {
    fn into_result(self) -> Result<Option<Patch<T>>, T::Error> {
        Ok(None)
    }
}

impl<T: Types> ActionOutput<T> for Option<Patch<T>> {
    fn into_result(self) -> Result<Option<Patch<T>>, T::Error> {
        Ok(self)
    }
}

impl<T: Types> ActionOutput<T> for Result<(), T::Error> {
    fn into_result(self) -> Result<Option<Patch<T>>, T::Error> {
        self.map(|()| None)
    }
}

impl<T: Types> ActionOutput<T> for Result<Option<Patch<T>>, T::Error> {
    fn into_result(self) -> Result<Option<Patch<T>>, T::Error> {
        self
    }
}

/// What a guard may return: `bool` or `Result<bool, T::Error>`.
pub trait GuardOutput<T: Types> {
    /// The full result type.
    fn into_result(self) -> Result<bool, T::Error>;
}

impl<T: Types> GuardOutput<T> for bool {
    fn into_result(self) -> Result<bool, T::Error> {
        Ok(self)
    }
}

impl<T: Types> GuardOutput<T> for Result<bool, T::Error> {
    fn into_result(self) -> Result<bool, T::Error> {
        self
    }
}

/// What a delay function may return: a `Duration` or
/// `Result<Duration, T::Error>`.
pub trait DelayOutput<T: Types> {
    /// The full result type.
    fn into_result(self) -> Result<Duration, T::Error>;
}

impl<T: Types> DelayOutput<T> for Duration {
    fn into_result(self) -> Result<Duration, T::Error> {
        Ok(self)
    }
}

impl<T: Types> DelayOutput<T> for Result<Duration, T::Error> {
    fn into_result(self) -> Result<Duration, T::Error> {
        self
    }
}

/// The delay of an `after` transition: a fixed `Duration`, or the name of a
/// delay function declared with [`StateBuilder::delay`] (v6 `delays`).
/// Transitions with equal delays share one timer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AfterDelay {
    /// A delay known when the machine is built.
    Fixed(Duration),
    /// A delay function, computed when the timer is scheduled.
    Named(String),
}

impl From<Duration> for AfterDelay {
    fn from(d: Duration) -> Self {
        AfterDelay::Fixed(d)
    }
}

impl From<&str> for AfterDelay {
    fn from(name: &str) -> Self {
        AfterDelay::Named(name.into())
    }
}

impl From<String> for AfterDelay {
    fn from(name: String) -> Self {
        AfterDelay::Named(name)
    }
}

macro_rules! transition_methods {
    ($(#[$doc:meta])* $plain:ident, $func:ident, $with:ident, |$s:ident, $t:ident| $push:expr) => {
        $(#[$doc])*
        ///
        /// Static targets; see [`Machine::builder`](crate::Machine::builder) for
        /// the three forms.
        pub fn $plain(mut self, target: impl Into<TransitionBuilder<T>>) -> Self {
            let $s = &mut self.data;
            let $t = target.into().data;
            $push;
            self
        }

        $(#[$doc])*
        ///
        /// A transition function.
        pub fn $func<R: TransitionOutput<T>>(
            self,
            f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
        ) -> Self {
            self.$plain(TransitionBuilder::new().func(f))
        }

        $(#[$doc])*
        ///
        /// A static transition configured on a [`TransitionBuilder`].
        pub fn $with(
            self,
            configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
        ) -> Self {
            self.$plain(configure(TransitionBuilder::new()))
        }
    };
}

/// The event kind of `T`'s events.
pub type KindOf<T> = <<T as Types>::Event as EventKinds>::Kind;

/// One transition: static targets or a function, plus a guard, content and
/// `reenter`. Converts from targets: `"sibling"`, `".child"`, `"#id"`, an
/// array of them, or a [`StateRef`].
pub struct TransitionBuilder<T: Types> {
    data: TransitionData,
    _machine: PhantomData<fn() -> T>,
}

/// The definition a [`TransitionBuilder`] holds.
#[derive(Default)]
struct TransitionData {
    targets: Vec<String>,
    reenter: bool,
    guard: Option<Imp>,
    content: Option<Imp>,
    func: Option<Imp>,
    input: Option<Imp>,
    /// Added by `on_wildcard*`, whose descriptor must be a wildcard.
    wildcard: bool,
}

impl TransitionData {
    fn targets(targets: Vec<String>) -> Self {
        TransitionData {
            targets,
            ..Self::default()
        }
    }

    fn set_label(&mut self, slot: &str, name: &str) {
        let label = Label::Named(name.into());
        let f = match slot {
            "func" => &mut self.func,
            "guard" => &mut self.guard,
            "action" => &mut self.content,
            "input" => &mut self.input,
            _ => panic!("unknown slot {slot}"),
        };
        if let Some(f) = f {
            f.label = label;
        }
    }
}

impl<T: Types> Default for TransitionBuilder<T> {
    fn default() -> Self {
        Self::from_data(TransitionData::default())
    }
}

impl<T: Types> TransitionBuilder<T> {
    /// A targetless transition with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a target. Several targets must be in different regions of a
    /// parallel state.
    pub fn to(mut self, target: impl Into<TransitionBuilder<T>>) -> Self {
        self.data.targets.extend(target.into().data.targets);
        self
    }

    /// Exit and re-enter the domain (v6 `reenter`).
    pub fn reenter(mut self, reenter: bool) -> Self {
        self.data.reenter = reenter;
        self
    }

    /// A guard, checked before the transition is taken.
    pub fn guard<R: GuardOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        let label = Label::of(&f);
        let f = Implementation::<T>::Guard(Arc::new(move |a: &Args<'_, T>| f(a).into_result()));
        self.data.guard = Some(Imp::new(f, label));
        self
    }

    /// The transition's content: actions to enqueue and a context patch.
    /// Replaces earlier content.
    pub fn action<R: ActionOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.data.content = Some(action_fn(f));
        self
    }

    /// Name one of this transition's implementations for export, by slot:
    /// `"func"`, `"guard"`, `"action"` or `"input"`. Used by `machine!` for
    /// path handlers, which it wraps in closures.
    #[doc(hidden)]
    pub fn __label(mut self, slot: &str, name: &str) -> Self {
        self.data.set_label(slot, name);
        self
    }

    /// The input of the states this transition enters among its targets
    /// (v6 `input`), computed from the context and event before the
    /// microstep. They read it as [`Args::input`] while they stay active.
    /// On a transition function, a `Transition::input` it returns wins.
    pub fn input<V: core::any::Any + fmt::Debug + Send + Sync>(
        mut self,
        f: impl Fn(&Args<'_, T>) -> V + Send + Sync + 'static,
    ) -> Self {
        let label = Label::of(&f);
        let f = Implementation::<T>::Input(Arc::new(move |a: &Args<'_, T>| {
            Ok(crate::StateInput::new(f(a)))
        }));
        self.data.input = Some(Imp::new(f, label));
        self
    }

    /// Make this a transition function: it decides at runtime whether the
    /// transition is enabled and where it goes. It cannot be combined with
    /// targets, `reenter` or content.
    pub fn func<R: TransitionOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.data.func = Some(transition_fn(f));
        self
    }
}

impl<T: Types> TransitionBuilder<T> {
    fn from_data(data: TransitionData) -> Self {
        TransitionBuilder {
            data,
            _machine: PhantomData,
        }
    }

    fn wildcard(mut self) -> Self {
        self.data.wildcard = true;
        self
    }

    /// Only for events of the child `id`, before the transition's own guard.
    fn for_actor(mut self, id: Arc<str>) -> Self {
        let (guard, inner) = match self.data.guard.take() {
            Some(Imp { f, label }) => {
                let Implementation::<T>::Guard(g) = unerase(f) else {
                    unreachable!("a guard slot holds a guard")
                };
                (Some(g), Some(label))
            }
            None => (None, None),
        };
        let label = Label::Actor {
            actor: id.clone(),
            guard: inner.map(Box::new),
        };
        let f = move |a: &Args<'_, T>| {
            if a.event.actor_id().map(|i| i.as_str()) != Some(&*id) {
                return Ok(false);
            }
            guard.as_ref().map_or(Ok(true), |g| g(a))
        };
        self.data.guard = Some(Imp::new(Implementation::<T>::Guard(Arc::new(f)), label));
        self
    }
}

/// The events a child sends its parent, for
/// [`StateBuilder::on_actor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorEvent {
    /// `xstate.done.actor`: the child completed; [`Args::actor_output`].
    Done,
    /// `xstate.error.actor`: the child failed; [`Args::actor_error`].
    Error,
    /// `xstate.snapshot.actor`: the child published a snapshot;
    /// [`Args::actor_snapshot`].
    Snapshot,
}

impl ActorEvent {
    fn name(self) -> &'static str {
        match self {
            ActorEvent::Done => "xstate.done.actor",
            ActorEvent::Error => "xstate.error.actor",
            ActorEvent::Snapshot => "xstate.snapshot.actor",
        }
    }
}

/// One invoke of a state (v6 `invoke`), configured in
/// [`StateBuilder::invoke`]: the child's id and registry key, and the
/// transitions taken when it completes, fails, publishes a snapshot or
/// times out. Each kind of transition comes in the three forms of the
/// [`Machine::builder`](crate::Machine::builder) and is tried in the order
/// added.
pub struct InvokeBuilder<T: Types> {
    data: InvokeData,
    _machine: PhantomData<fn() -> T>,
}

/// The definition an [`InvokeBuilder`] holds.
#[derive(Default)]
struct InvokeData {
    id: Option<String>,
    registry_key: Option<String>,
    on_done: Vec<TransitionData>,
    on_error: Vec<TransitionData>,
    on_snapshot: Vec<TransitionData>,
    timeout: Option<AfterDelay>,
    on_timeout: Vec<TransitionData>,
}

impl<T: Types> InvokeBuilder<T> {
    fn new() -> Self {
        InvokeBuilder {
            data: InvokeData::default(),
            _machine: PhantomData,
        }
    }

    /// The child's id, for [`Enq::send_to`] and [`Enq::stop`]. Defaults to
    /// `"{state id}:{index}"`.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.data.id = Some(id.into());
        self
    }

    /// Register the child in the system under `key` (v6 `registryKey`).
    pub fn registry_key(mut self, key: impl Into<String>) -> Self {
        self.data.registry_key = Some(key.into());
        self
    }

    transition_methods!(
        /// Add an `onDone` transition, taken when the child completes. Its
        /// handlers read the output with [`Args::actor_output`].
        on_done,
        on_done_fn,
        on_done_with,
        |s, t| s.on_done.push(t)
    );

    transition_methods!(
        /// Add an `onError` transition, taken when the child fails. Its
        /// handlers read the error with [`Args::actor_error`].
        on_error,
        on_error_fn,
        on_error_with,
        |s, t| s.on_error.push(t)
    );

    transition_methods!(
        /// Add an `onSnapshot` transition, taken when the child publishes a
        /// snapshot; the child then sends them. Its handlers read the
        /// snapshot with [`Args::actor_snapshot`].
        on_snapshot,
        on_snapshot_fn,
        on_snapshot_with,
        |s, t| s.on_snapshot.push(t)
    );

    /// Time the child out after `delay` (a `Duration` or the name of a
    /// [`delay`](StateBuilder::delay) function) unless it completes first,
    /// and add a transition for the timeout. Calls add transitions; the
    /// last delay wins.
    pub fn timeout(
        mut self,
        delay: impl Into<AfterDelay>,
        target: impl Into<TransitionBuilder<T>>,
    ) -> Self {
        self.data.timeout = Some(delay.into());
        self.data.on_timeout.push(target.into().data);
        self
    }

    /// [`timeout`](Self::timeout) with a transition function.
    pub fn timeout_fn<R: TransitionOutput<T>>(
        self,
        delay: impl Into<AfterDelay>,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.timeout(delay, TransitionBuilder::new().func(f))
    }

    /// [`timeout`](Self::timeout) with a transition configured on a
    /// [`TransitionBuilder`].
    pub fn timeout_with(
        self,
        delay: impl Into<AfterDelay>,
        configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
    ) -> Self {
        self.timeout(delay, configure(TransitionBuilder::new()))
    }
}

/// A wildcard descriptor as v6 matches it: `*`, or a prefix of tokens
/// followed by `.*`. An infix `*` never matches in v6, so it is refused.
fn is_wildcard(d: &str) -> bool {
    d == "*"
        || d.strip_suffix(".*")
            .is_some_and(|p| !p.is_empty() && p.split('.').all(|t| !t.is_empty() && t != "*"))
}

impl<T: Types> From<&str> for TransitionBuilder<T> {
    fn from(target: &str) -> Self {
        String::from(target).into()
    }
}

impl<T: Types> From<String> for TransitionBuilder<T> {
    fn from(target: String) -> Self {
        Self::from_data(TransitionData::targets(alloc::vec![target]))
    }
}

impl<T: Types, const N: usize> From<[&str; N]> for TransitionBuilder<T> {
    fn from(targets: [&str; N]) -> Self {
        Self::from_data(TransitionData::targets(
            targets.iter().map(|t| t.to_string()).collect(),
        ))
    }
}

fn action_fn<T: Types, R: ActionOutput<T>>(
    f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
) -> Imp {
    let label = Label::of(&f);
    let f = Implementation::<T>::Action(Arc::new(move |a: &Args<'_, T>, enq: &mut Enq<'_, T>| {
        f(a, enq).into_result()
    }));
    Imp::new(f, label)
}

fn transition_fn<T: Types, R: TransitionOutput<T>>(
    f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
) -> Imp {
    let label = Label::of(&f);
    let f =
        Implementation::<T>::Transition(Arc::new(move |a: &Args<'_, T>, enq: &mut Enq<'_, T>| {
            f(a, enq).into_result()
        }));
    Imp::new(f, label)
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Declared {
    #[default]
    Auto,
    Parallel,
    Final,
    History(HistoryKind),
}

enum Initial {
    Static(TransitionData),
    Func(Imp),
}

struct Root {
    id: String,
    /// An `Arc<ContextFn<T>>`.
    context: Box<dyn Any + Send + Sync>,
}

/// One state and its subtree. A state with children is compound unless it is
/// declared [`parallel`](Self::parallel); one without is atomic unless it is
/// declared [`final_state`](Self::final_state) or
/// [`history`](Self::history).
pub struct StateBuilder<T: Types> {
    data: StateData,
    _machine: PhantomData<fn() -> T>,
}

/// The definition a [`StateBuilder`] holds.
#[derive(Default)]
struct StateData {
    declared: Declared,
    id: Option<String>,
    initial: Option<Initial>,
    history_targets: Vec<String>,
    choice: Option<Imp>,
    children: Vec<(String, StateData)>,
    entry: Option<Imp>,
    exit: Option<Imp>,
    output: Option<Imp>,
    on: Vec<(String, TransitionData)>,
    always: Vec<TransitionData>,
    after: Vec<(AfterDelay, TransitionData)>,
    /// Labeled with their names when lowered.
    delays: Vec<(String, Imp)>,
    on_done: Vec<TransitionData>,
    on_error: Vec<TransitionData>,
    invokes: Vec<(Imp, InvokeData)>,
    tags: Vec<String>,
    root: Option<Box<Root>>,
}

impl<T: Types> Machine<T> {
    /// A builder for a machine with id `id` whose initial context is
    /// `T::Context::default()`.
    ///
    /// `machine!` expands to these calls; use the builder directly for
    /// machines assembled at run time. Transitions are keyed by the event
    /// kinds `#[derive(Event)]` generates. Each form has a static variant
    /// (`on`, a target), a function variant (`on_fn`) and a configured one
    /// (`on_with`, for guards, actions and `reenter`).
    ///
    /// ```
    /// # use core::time::Duration;
    /// use plusthree_core::{Effects, Machine, Transition, Types};
    /// # use plusthree_derive::{Context, Event};
    ///
    /// #[derive(Context, Clone, Default)]
    /// # #[context(crate = "plusthree_core")]
    /// struct Ctx { count: u32 }
    /// #[derive(Event, Clone)]
    /// # #[event(crate = "plusthree_core")]
    /// enum Ev { Inc, Stop }
    ///
    /// struct Counter;
    /// impl Types for Counter {
    ///     type Context = Ctx;
    ///     type Event = Ev;
    ///     type Effect = ();
    ///     type Emitted = ();
    ///     type Input = ();
    ///     type Output = ();
    ///     type Error = ();
    ///     type Children = ();
    /// }
    ///
    /// let m = Machine::<Counter>::builder("counter")
    ///     .initial("active")
    ///     .state("active", |s| {
    ///         s.on_fn(EvKind::Inc, |a, _| {
    ///             Transition::<Counter>::stay().patch(|p| p.count(a.context.count + 1))
    ///         })
    ///         .on_with(EvKind::Stop, |t| t.to("idle").guard(|a| a.context.count > 0))
    ///         .after(Duration::from_secs(5), "idle")
    ///     })
    ///     .state("idle", |s| s)
    ///     .build()
    ///     .expect("a valid machine");
    ///
    /// let mut fx = Effects::new();
    /// let mut snap = m.initial((), &mut fx).unwrap();
    /// m.step(&mut snap, Ev::Inc, &mut fx);
    /// m.step(&mut snap, Ev::Stop, &mut fx);
    /// assert_eq!(snap.context().count, 1);
    /// assert!(snap.matches(m.def().state_by_id("counter.idle").unwrap()));
    /// ```
    pub fn builder(id: impl Into<String>) -> StateBuilder<T>
    where
        T::Context: Default,
    {
        Self::builder_with(id, |_| T::Context::default())
    }

    /// A builder for a machine with id `id` whose initial context `context`
    /// creates from the machine input.
    pub fn builder_with(
        id: impl Into<String>,
        context: impl Fn(&T::Input) -> T::Context + Send + Sync + 'static,
    ) -> StateBuilder<T> {
        let mut b = StateBuilder::new();
        let context: Arc<ContextFn<T>> = Arc::new(move |input: &T::Input| Ok(context(input)));
        b.data.root = Some(Box::new(Root {
            id: id.into(),
            context: Box::new(context),
        }));
        b
    }
}

impl<T: Types> Default for StateBuilder<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Types> StateBuilder<T> {
    /// An empty state.
    pub fn new() -> Self {
        StateBuilder {
            data: StateData::default(),
            _machine: PhantomData,
        }
    }

    /// Add a child state, configured by `configure`. Children are in
    /// document order.
    pub fn state(
        mut self,
        key: impl Into<String>,
        configure: impl FnOnce(StateBuilder<T>) -> StateBuilder<T>,
    ) -> Self {
        self.data
            .children
            .push((key.into(), configure(StateBuilder::new()).data));
        self
    }

    /// The initial child of a compound state: a child key, a dotted path to
    /// a descendant, or `#id`.
    pub fn initial(mut self, key: impl Into<String>) -> Self {
        self.data.initial = Some(Initial::Static(TransitionData::targets(alloc::vec![
            key.into()
        ])));
        self
    }

    /// The initial transition configured on a [`TransitionBuilder`], for an
    /// initial with an input: `initial_with(|t| t.to("child").input(|a| ..))`.
    /// v6 allows no guard, content or `reenter` here; they are build errors.
    pub fn initial_with(
        mut self,
        configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
    ) -> Self {
        self.data.initial = Some(Initial::Static(configure(TransitionBuilder::new()).data));
        self
    }

    /// A function initial: `f` picks the child entered by default, from the
    /// context and the event that entered this state (v6 `initial` as a
    /// function). Return `Transition::to(..)` with descendants of this state;
    /// [`Args::source`] is this state and [`Args::resolve`] finds them by key
    /// (`a.resolve(".child")`). Its patch and enqueued effects apply when this
    /// state is entered. Replaces an earlier `initial`.
    pub fn initial_fn<R: TransitionOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.data.initial = Some(Initial::Func(transition_fn(f)));
        self
    }

    /// Make this a parallel state: all its children are active.
    pub fn parallel(mut self) -> Self {
        self.data.declared = Declared::Parallel;
        self
    }

    /// Make this a final state.
    pub fn final_state(mut self) -> Self {
        self.data.declared = Declared::Final;
        self
    }

    /// Make this a history state whose default is `target`, resolved
    /// relative to the parent.
    pub fn history(mut self, kind: HistoryKind, target: impl Into<TransitionBuilder<T>>) -> Self {
        self.data.declared = Declared::History(kind);
        self.data.history_targets = target.into().data.targets;
        self
    }

    /// Make this a choice state: `f` must return a transition with a target.
    pub fn choice<R: TransitionOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.data.choice = Some(transition_fn(f));
        self
    }

    /// The state id, used by `#id` targets. Defaults to the dotted path
    /// prefixed by the machine id.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.data.id = Some(id.into());
        self
    }

    /// The entry function (one per state, as in v6). Replaces an earlier one.
    pub fn entry<R: ActionOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.data.entry = Some(action_fn(f));
        self
    }

    /// The exit function (one per state, as in v6). Replaces an earlier one.
    pub fn exit<R: ActionOutput<T>>(
        mut self,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.data.exit = Some(action_fn(f));
        self
    }

    /// The output of a final state, or of the machine on the root.
    pub fn output(mut self, f: impl Fn(&Args<'_, T>) -> T::Output + Send + Sync + 'static) -> Self {
        let label = Label::of(&f);
        let f = Implementation::<T>::Output(Arc::new(move |a: &Args<'_, T>| Ok(f(a))));
        self.data.output = Some(Imp::new(f, label));
        self
    }

    /// Name one of this state's implementations for export, by slot:
    /// `"initial"`, `"choice"`, `"entry"`, `"exit"` or `"output"`. Used by
    /// `machine!` for path handlers, which it wraps in closures.
    #[doc(hidden)]
    pub fn __label(mut self, slot: &str, name: &str) -> Self {
        self.data.set_label(slot, name);
        self
    }

    /// Add a tag.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.data.tags.push(tag.into());
        self
    }

    /// Add a transition for events of kind `kind`. Transitions for the same
    /// kind are tried in the order they were added.
    pub fn on(mut self, kind: KindOf<T>, target: impl Into<TransitionBuilder<T>>) -> Self
    where
        T::Event: EventKinds,
    {
        self.data.on.push((
            <T::Event as EventKinds>::kind_name(kind).into(),
            target.into().data,
        ));
        self
    }

    /// Add a transition function for events of kind `kind`.
    pub fn on_fn<R: TransitionOutput<T>>(
        self,
        kind: KindOf<T>,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self
    where
        T::Event: EventKinds,
    {
        self.on(kind, TransitionBuilder::new().func(f))
    }

    /// Add a static transition for events of kind `kind`, configured on a
    /// [`TransitionBuilder`]: `|t| t.to("b").guard(|a| ..).action(|a, enq| ..)`.
    pub fn on_with(
        self,
        kind: KindOf<T>,
        configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
    ) -> Self
    where
        T::Event: EventKinds,
    {
        self.on(kind, configure(TransitionBuilder::new()))
    }

    /// Add a transition for every event matching the wildcard descriptor
    /// `descriptor`: `"*"` matches any event, built-in ones included, and
    /// `"user.*"` matches `user` and every event whose name starts with
    /// `user.`. A state tries transitions for the exact event first, then
    /// wildcards, longest first; the order they were added breaks ties (v6
    /// `getCandidates`).
    ///
    /// The handlers see the event as an [`Envelope`](crate::Envelope), since
    /// it can be any event: `a.event.event()` is the user event, if it is one.
    /// A descriptor that is not a wildcard is a build error.
    pub fn on_wildcard(
        mut self,
        descriptor: impl Into<String>,
        target: impl Into<TransitionBuilder<T>>,
    ) -> Self {
        self.data
            .on
            .push((descriptor.into(), target.into().wildcard().data));
        self
    }

    /// Add a transition function for every event matching `descriptor`; see
    /// [`on_wildcard`](Self::on_wildcard).
    pub fn on_wildcard_fn<R: TransitionOutput<T>>(
        self,
        descriptor: impl Into<String>,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.on_wildcard(descriptor, TransitionBuilder::new().func(f))
    }

    /// Add a static transition for every event matching `descriptor`,
    /// configured on a [`TransitionBuilder`]; see
    /// [`on_wildcard`](Self::on_wildcard).
    pub fn on_wildcard_with(
        self,
        descriptor: impl Into<String>,
        configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
    ) -> Self {
        self.on_wildcard(descriptor, configure(TransitionBuilder::new()))
    }

    /// Add a transition for event `event` of the child `id`, spawned or
    /// invoked (v6 `on: { "xstate.done.actor.id": .. }`). For an invoked
    /// child, these come before the invoke's own transitions, as in v6.
    pub fn on_actor(
        mut self,
        event: ActorEvent,
        id: impl Into<String>,
        target: impl Into<TransitionBuilder<T>>,
    ) -> Self {
        let id: String = id.into();
        let t = target.into().for_actor(id.into());
        self.data.on.push((event.name().into(), t.data));
        self
    }

    /// Add a transition function for event `event` of the child `id`; see
    /// [`on_actor`](Self::on_actor).
    pub fn on_actor_fn<R: TransitionOutput<T>>(
        self,
        event: ActorEvent,
        id: impl Into<String>,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.on_actor(event, id, TransitionBuilder::new().func(f))
    }

    /// Add a static transition for event `event` of the child `id`,
    /// configured on a [`TransitionBuilder`]; see
    /// [`on_actor`](Self::on_actor).
    pub fn on_actor_with(
        self,
        event: ActorEvent,
        id: impl Into<String>,
        configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
    ) -> Self {
        self.on_actor(event, id, configure(TransitionBuilder::new()))
    }

    /// Invoke a child while this state is active (v6 `invoke`): `src`
    /// builds its source, logic and input, from the context and the event
    /// when the state is entered (before its entry function). The child is
    /// stopped when the state is exited, after its exit function.
    /// `configure` sets its id and its transitions on an [`InvokeBuilder`].
    /// Invokes start in the order added.
    pub fn invoke(
        mut self,
        src: impl Fn(&Args<'_, T>) -> T::Children + Send + Sync + 'static,
        configure: impl FnOnce(InvokeBuilder<T>) -> InvokeBuilder<T>,
    ) -> Self {
        let label = Label::of(&src);
        let src = Implementation::<T>::Actor(Arc::new(move |a: &Args<'_, T>| Ok(src(a))));
        self.data
            .invokes
            .push((Imp::new(src, label), configure(InvokeBuilder::new()).data));
        self
    }

    transition_methods!(
        /// Add an eventless (`always`) transition.
        always,
        always_fn,
        always_with,
        |s, t| s.always.push(t)
    );

    /// Declare a delay function named `name` for `after` transitions in
    /// this state and its descendants (v6 `delays`). It computes the delay
    /// from the context and the event that entered the state, when the
    /// timer is scheduled. A declaration on a descendant shadows one with
    /// the same name on an ancestor.
    pub fn delay<R: DelayOutput<T>>(
        mut self,
        name: impl Into<String>,
        f: impl Fn(&Args<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        let f = Implementation::<T>::Delay(Arc::new(move |a: &Args<'_, T>| f(a).into_result()));
        self.data
            .delays
            .push((name.into(), Imp::new(f, Label::Anonymous)));
        self
    }

    /// Add a delayed transition: a timer started on entry, cancelled on
    /// exit. `delay` is a `Duration` or the name of a [`delay`](Self::delay)
    /// function. Static targets.
    pub fn after(
        mut self,
        delay: impl Into<AfterDelay>,
        target: impl Into<TransitionBuilder<T>>,
    ) -> Self {
        self.data.after.push((delay.into(), target.into().data));
        self
    }

    /// Add a delayed transition function.
    pub fn after_fn<R: TransitionOutput<T>>(
        self,
        delay: impl Into<AfterDelay>,
        f: impl Fn(&Args<'_, T>, &mut Enq<'_, T>) -> R + Send + Sync + 'static,
    ) -> Self {
        self.after(delay, TransitionBuilder::new().func(f))
    }

    /// Add a delayed static transition configured on a [`TransitionBuilder`].
    /// Calls with the same delay share one timer, tried in order.
    pub fn after_with(
        self,
        delay: impl Into<AfterDelay>,
        configure: impl FnOnce(TransitionBuilder<T>) -> TransitionBuilder<T>,
    ) -> Self {
        self.after(delay, configure(TransitionBuilder::new()))
    }

    transition_methods!(
        /// Add an `onDone` transition, taken when this state is done.
        on_done,
        on_done_fn,
        on_done_with,
        |s, t| s.on_done.push(t)
    );

    transition_methods!(
        /// Add an `onError` transition, taken on `xstate.error.*` events.
        on_error,
        on_error_fn,
        on_error_with,
        |s, t| s.on_error.push(t)
    );

    /// Validate the definition and bind its implementations. Errors carry
    /// the dotted path of the offending state.
    ///
    /// # Panics
    ///
    /// When called on a builder that did not come from
    /// [`Machine::builder`] or [`Machine::builder_with`].
    pub fn build(self) -> Result<Machine<T>, BuildError> {
        let (def, context, fns) = self.data.build()?;
        let context: Arc<ContextFn<T>> = *context
            .downcast()
            .expect("the root of a builder for machine T holds T's context");
        let imps = fns.imps.into_iter().map(unerase::<T>).collect();
        Ok(Machine::new(def, imps, move |input| context(input))
            .expect("the typed builder numbers and binds every FnId")
            .with_labels(fns.labels))
    }
}

impl StateData {
    fn set_label(&mut self, slot: &str, name: &str) {
        let label = Label::Named(name.into());
        let f = match slot {
            "initial" => match &mut self.initial {
                Some(Initial::Func(f)) => Some(f),
                _ => None,
            },
            "choice" => self.choice.as_mut(),
            "entry" => self.entry.as_mut(),
            "exit" => self.exit.as_mut(),
            "output" => self.output.as_mut(),
            _ => panic!("unknown slot {slot}"),
        };
        if let Some(f) = f {
            f.label = label;
        }
    }

    /// The definition of the root state, its context function and its
    /// numbered implementations.
    fn build(mut self) -> Result<(MachineDef, Box<dyn Any + Send + Sync>, Fns), BuildError> {
        let root = self
            .root
            .take()
            .expect("build() is called on the builder from Machine::builder");
        let mut fns = Fns {
            imps: Vec::new(),
            labels: Vec::new(),
        };
        let config = self.lower("", &mut fns, &mut Vec::new())?.id(root.id);
        let def = MachineDef::build(config)?;
        Ok((def, root.context, fns))
    }

    /// `delays` holds the delay functions declared by the ancestors, nearest
    /// last.
    fn lower(
        mut self,
        path: &str,
        fns: &mut Fns,
        delays: &mut Vec<(String, FnId)>,
    ) -> Result<StateConfig, BuildError> {
        let error = |kind| BuildError {
            path: path.to_string(),
            kind,
        };
        let mut s = match (self.declared, self.choice.take()) {
            (_, Some(f)) => StateConfig::choice(fns.push(f)),
            (Declared::History(kind), _) => {
                StateConfig::history_targets(kind, self.history_targets)
            }
            (Declared::Final, _) => StateConfig::final_state(),
            (Declared::Parallel, _) => StateConfig::parallel(),
            (Declared::Auto, _) if self.children.is_empty() && self.initial.is_none() => {
                StateConfig::atomic()
            }
            (Declared::Auto, _) => match self.initial {
                Some(Initial::Static(t)) => {
                    StateConfig::new(Kind::Compound).initial(lower_transition(t, path, fns)?)
                }
                Some(Initial::Func(f)) => {
                    StateConfig::new(Kind::Compound).initial(TransitionConfig::func(fns.push(f)))
                }
                None => StateConfig::new(Kind::Compound),
            },
        };
        let scope = delays.len();
        for (name, f) in self.delays {
            let label = Label::Named(name.as_str().into());
            delays.push((name, fns.push(Imp { label, ..f })));
        }
        if let Some(id) = self.id {
            s = s.id(id);
        }
        if let Some(f) = self.entry {
            s = s.entry(fns.push(f));
        }
        if let Some(f) = self.exit {
            s = s.exit(fns.push(f));
        }
        if let Some(f) = self.output {
            s = s.output(fns.push(f));
        }
        for tag in self.tags {
            s = s.tag(tag);
        }
        let tc = |t: TransitionData, fns: &mut Fns| lower_transition(t, path, fns);
        for (event, t) in self.on {
            if t.wildcard && !is_wildcard(&event) {
                return Err(error(ErrorKind::NotAWildcard(event)));
            }
            s = s.on(event, tc(t, fns)?);
        }
        for t in self.always {
            s = s.always(tc(t, fns)?);
        }
        let delay = |d: AfterDelay, delays: &[(String, FnId)]| match d {
            AfterDelay::Fixed(d) => Ok(Delay::Fixed(d)),
            AfterDelay::Named(name) => match delays.iter().rev().find(|(n, _)| *n == name) {
                Some(&(_, f)) => Ok(Delay::Fn(f)),
                None => Err(error(ErrorKind::UnknownDelay(name))),
            },
        };
        // Transitions with the same delay share one timer, as v6 `after`
        // keys do.
        let mut after: Vec<(Delay, Vec<TransitionConfig>)> = Vec::new();
        for (d, t) in self.after {
            let d = delay(d, delays)?;
            let t = tc(t, fns)?;
            match after.iter_mut().find(|(e, _)| *e == d) {
                Some((_, ts)) => ts.push(t),
                None => after.push((d, alloc::vec![t])),
            }
        }
        for (d, ts) in after {
            s = s.after_all(d, ts);
        }
        for t in self.on_done {
            s = s.on_done(tc(t, fns)?);
        }
        for t in self.on_error {
            s = s.on_error(tc(t, fns)?);
        }
        for (src, i) in self.invokes {
            let mut ic = InvokeConfig::new(fns.push(src));
            if let Some(id) = i.id {
                ic = ic.id(id);
            }
            if let Some(key) = i.registry_key {
                ic = ic.registry_key(key);
            }
            for t in i.on_done {
                ic = ic.on_done(tc(t, fns)?);
            }
            for t in i.on_error {
                ic = ic.on_error(tc(t, fns)?);
            }
            for t in i.on_snapshot {
                ic = ic.on_snapshot(tc(t, fns)?);
            }
            if let Some(d) = i.timeout {
                ic = ic.timeout(delay(d, delays)?);
            }
            for t in i.on_timeout {
                ic = ic.on_timeout(tc(t, fns)?);
            }
            s = s.invoke(ic);
        }
        for (key, child) in self.children {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                alloc::format!("{path}.{key}")
            };
            let child = child.lower(&child_path, fns, delays)?;
            s = s.state(key, child);
        }
        delays.truncate(scope);
        Ok(s)
    }
}

/// The implementations being numbered, and the labels of the named ones.
struct Fns {
    imps: Vec<AnyImp>,
    labels: Vec<(FnId, Label)>,
}

impl Fns {
    fn push(&mut self, f: Imp) -> FnId {
        let id = FnId(self.imps.len() as u32);
        self.imps.push(f.f);
        if f.label != Label::Anonymous {
            self.labels.push((id, f.label));
        }
        id
    }
}

fn lower_transition(
    t: TransitionData,
    path: &str,
    fns: &mut Fns,
) -> Result<TransitionConfig, BuildError> {
    let mut c = match t.func {
        Some(f) => {
            if !t.targets.is_empty() || t.reenter || t.content.is_some() {
                return Err(BuildError {
                    path: path.to_string(),
                    kind: ErrorKind::FunctionWithStaticFields,
                });
            }
            TransitionConfig::func(fns.push(f))
        }
        None => TransitionConfig::targets(t.targets).reenter(t.reenter),
    };
    if let Some(f) = t.content {
        c = c.patch(fns.push(f));
    }
    if let Some(g) = t.guard {
        c = c.guard(fns.push(g));
    }
    if let Some(f) = t.input {
        c = c.input(fns.push(f));
    }
    Ok(c)
}
