//! A fast, typed Rust port of [XState v6](https://github.com/statelyai/xstate)
//! statecharts.
//!
//! plusthree runs statecharts with XState v6's semantics: hierarchical,
//! parallel, history and final states, guards, eventless and delayed
//! transitions, invoked and spawned actors, and XState's error model.
//! Machines are defined in typed Rust with [`machine!`] or loaded from
//! XState's MachineJSON ([`json`], feature `json`). The kernel is `no_std`,
//! allocation-free per event, and does no I/O: it returns what should happen
//! as data, and your code does it. Behavior is checked against XState
//! itself; where plusthree deliberately differs, `DEVIATIONS.md` in the
//! repository says how and why.
//!
//! # Quick start
//!
//! ```
//! use plusthree::prelude::*;
//!
//! #[derive(Context, Clone, Default)]
//! struct Ctx { count: u32 }
//!
//! #[derive(Event, Clone)]
//! enum Ev { Inc, Lock, Unlock }
//!
//! #[derive(Debug, PartialEq)]
//! enum Fx { Show(u32) }
//!
//! plusthree::machine! {
//!     Counter { context: Ctx, events: Ev, effects: Fx }
//!     id: "counter",
//!     initial: unlocked,
//!     states: {
//!         unlocked: {
//!             on: {
//!                 Ev::Inc => |a, enq| {
//!                     enq.action(Fx::Show(a.context.count + 1));
//!                     Transition::stay().patch(|p| p.count(a.context.count + 1))
//!                 },
//!                 Ev::Lock => locked,
//!             },
//!         },
//!         locked: { on: { Ev::Unlock => unlocked } },
//!     }
//! }
//!
//! # fn main() {
//! let m = Counter::machine();
//! let mut fx = Effects::new();
//! let mut snap = m.initial((), &mut fx).unwrap();
//! m.step(&mut snap, Ev::Inc, &mut fx);
//! assert_eq!(snap.context().count, 1);
//! assert!(matches!(fx.as_slice(), [Effect::Action(Fx::Show(1))]));
//!
//! m.step(&mut snap, Ev::Lock, &mut fx);
//! assert!(snap.matches(counter::states::LOCKED));
//! assert_eq!(m.step(&mut snap, Ev::Inc, &mut fx), Outcome::Unhandled);
//! # }
//! ```
//!
//! # Concepts
//!
//! - A [`Machine`] is the definition: built and validated once, immutable,
//!   and shared (`machine!` gives you a `&'static` one from `Name::machine()`).
//! - A [`Snapshot`] is one running instance: the active states, the
//!   context, history, pending timers, children and status. It is plain data
//!   with no reference to the machine; clone it, store it, persist it.
//! - [`Machine::step`] runs one event to completion (a *macrostep*) in place
//!   and reports an [`Outcome`]. [`Machine::initial`] creates a snapshot;
//!   [`Machine::fire`] runs a due timer.
//! - **Effects are data.** Actions do not run inside the machine. They are
//!   appended to an [`Effects`] buffer as [`Effect`]s in XState's order: your
//!   own action enum ([`Effect::Action`]), timers to start and cancel
//!   ([`Effect::Schedule`], [`Effect::Cancel`]), children to start and stop,
//!   messages to other actors. The host carries them out. Reuse one buffer:
//!   a steady-state step allocates nothing.
//! - **Context changes are patches.** A transition returns the fields it
//!   changes (`Transition::stay().patch(|p| p.count(n))`), the typed
//!   counterpart of XState's `assign`. `#[derive(Context)]` generates the
//!   patch type with a setter per field.
//! - **The host owns the clock.** `after`, `timeout` and delayed raises
//!   become [`Effect::Schedule`] with a [`TimerKey`] and a delay. When the
//!   delay has passed, call [`Machine::fire`] with the key.
//!   [`host::Driven`] runs a machine for a host on its own clock: it keeps
//!   the snapshot, the effects and the host's handle for each pending timer,
//!   and turns the timer effects into calls to the host's
//!   [`host::Scheduler`], which starts and stops the host's timers:
//!
//! ```
//! # use plusthree::prelude::*;
//! # #[derive(Context, Clone, Default)] struct Ctx {}
//! # #[derive(Event, Clone)] enum Ev { Go }
//! use std::time::Duration;
//! use plusthree::host::{Driven, schedule_with};
//!
//! plusthree::machine! {
//!     Light { context: Ctx, events: Ev }
//!     id: "light",
//!     initial: green,
//!     states: {
//!         green: { after: { 30s => yellow } },
//!         yellow: { after: { 3s => red } },
//!         red: {},
//!     }
//! }
//!
//! # fn main() {
//! // A simulated clock: a timer's handle is its deadline, and stopping a
//! // deadline needs nothing. A GUI host implements `Scheduler` on its
//! // context to start its loop's timeouts, whose callbacks hand `token`
//! // back to `fire`.
//! let clock = |now: Duration| schedule_with(move |delay, _token| now + delay, |_deadline| {});
//! let mut light = Driven::start(Light::machine(), (), clock(Duration::ZERO)).unwrap();
//! let mut now = Duration::ZERO;
//! // Fire the earliest pending timer until none is left.
//! while let Some((_, token, Some(&at))) = light.timers().iter().min_by_key(|(_, _, at)| *at) {
//!     now = at;
//!     light.fire(token, clock(now));
//! }
//! assert!(light.snapshot().matches(light::states::RED));
//! assert_eq!(now, Duration::from_secs(33));
//! # }
//! ```
//!
//! # Defining machines
//!
//! - [`machine!`] is the usual way: it checks every state reference at
//!   compile time, infers handler types, and generates typed state handles
//!   (`counter::states::LOCKED`). Its documentation lists every key.
//! - The builder, [`Machine::builder`], is what `machine!` expands to, for
//!   machines assembled at run time.
//! - [`json`] (feature `json`) loads XState MachineJSON, binding the names
//!   it refers to from a `Registry`, reads and writes XState's persisted
//!   snapshots, and exports any machine as MachineJSON (`ToJson`) for
//!   XState and Stately's tools.
//!
//! # Actors
//!
//! A machine can invoke and spawn children (`invoke`, [`Enq::spawn`]). The
//! kernel only describes them with [`Effect::Spawn`], [`Effect::Start`] and
//! [`Effect::Stop`]. [`system`] is a pure, deterministic actor system that
//! runs a whole tree of machines, async jobs and callbacks, and [`runtime`]
//! (feature `runtime`) runs one on tokio with real time. [`inspect`]
//! (feature `inspect`) shows machines in the Stately Inspector, whether the
//! host steps them or a system runs them.
//!
//! # Features
//!
//! - `json`: re-export `plusthree-json` as [`json`] (needs `std`).
//! - `runtime`: re-export `plusthree-runtime` as [`runtime`] (needs `std`
//!   and tokio).
//! - `inspect`: re-export `plusthree-inspect` as [`inspect`]: watch
//!   machines live in the Stately Inspector (needs `std`; implies `json`).
//! - `sim`: re-export `plusthree-sim` as [`sim`]: deterministic simulation
//!   testing for actor systems (`no_std` + `alloc`).
//!
//! Without features the crate is `no_std` + `alloc`.
//!
//! # Learning more
//!
//! The repository has runnable examples in `crates/plusthree/examples`
//! (counter, a traffic light with a timer loop, parallel regions and
//! history, guards and patches, errors, debounced search with async I/O,
//! JSON with persistence, an actor system, the tokio runtime, the Stately
//! Inspector), and `docs/guide.md`, a guide for XState users.
#![no_std]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

extern crate alloc;

pub use plusthree_core::*;
pub use plusthree_derive::{Children, Context, Event, VariantName, machine};
pub use plusthree_ir::{
    BuildError, HistoryKind, MachineDef, StateId, StateSet, TagId, TransitionId,
};

#[cfg(feature = "inspect")]
#[doc(inline)]
pub use plusthree_inspect as inspect;
#[doc(inline)]
pub use plusthree_ir as ir;
#[cfg(feature = "json")]
#[doc(inline)]
pub use plusthree_json as json;
#[cfg(feature = "runtime")]
#[doc(inline)]
pub use plusthree_runtime as runtime;
#[cfg(feature = "sim")]
#[doc(inline)]
pub use plusthree_sim as sim;
#[doc(inline)]
pub use plusthree_system as system;

/// The traits, macros and types nearly every machine uses:
/// `use plusthree::prelude::*;`.
pub mod prelude {
    pub use plusthree_core::{
        Args, Children, Context, Effect, Effects, Enq, Event, EventKinds, Machine, Outcome, Patch,
        Snapshot, StateKey, TimerKey, Transition, Types, VariantName,
    };
    pub use plusthree_derive::{Children, Context, Event, VariantName, machine};
}

/// Support code for `machine!`. Not public API.
#[doc(hidden)]
pub mod __private {
    pub use alloc::boxed::Box;
    pub use once_cell::race::OnceBox;

    use plusthree_core::{
        ActionOutput, Args, Enq, GuardOutput, Patch, Transition, TransitionOutput, Types,
    };

    // These name the handler's signature, so a closure given to `machine!`
    // infers its argument types.

    pub fn call_transition<T: Types, F, R>(
        f: F,
        a: &Args<'_, T>,
        enq: &mut Enq<'_, T>,
    ) -> Result<Option<Transition<T>>, T::Error>
    where
        F: FnOnce(&Args<'_, T>, &mut Enq<'_, T>) -> R,
        R: TransitionOutput<T>,
    {
        TransitionOutput::into_result(f(a, enq))
    }

    pub fn call_action<T: Types, F, R>(
        f: F,
        a: &Args<'_, T>,
        enq: &mut Enq<'_, T>,
    ) -> Result<Option<Patch<T>>, T::Error>
    where
        F: FnOnce(&Args<'_, T>, &mut Enq<'_, T>) -> R,
        R: ActionOutput<T>,
    {
        ActionOutput::into_result(f(a, enq))
    }

    pub fn call_guard<T: Types, F, R>(f: F, a: &Args<'_, T>) -> Result<bool, T::Error>
    where
        F: FnOnce(&Args<'_, T>) -> R,
        R: GuardOutput<T>,
    {
        GuardOutput::into_result(f(a))
    }

    // A handler given as a path to a function may take `(a, enq)` or just
    // `(a)`. A function item has one signature, so the marker type picks
    // the impl; closures keep the two-argument helpers above, which give
    // them their argument types.

    /// Marks a handler that takes `(a, enq)`.
    pub struct WithEnq;
    /// Marks a handler that takes `(a)`.
    pub struct ArgsOnly;

    #[diagnostic::on_unimplemented(
        message = "`{Self}` is not a transition function of this machine",
        label = "expected `fn(&Args<M>, &mut Enq<M>) -> R` or `fn(&Args<M>) -> R`",
        note = "R is `Transition<M>`, `Option<Transition<M>>`, `()`, or one of those in a `Result<_, M::Error>`"
    )]
    pub trait TransitionPath<T: Types, Marker> {
        fn call(
            self,
            a: &Args<'_, T>,
            enq: &mut Enq<'_, T>,
        ) -> Result<Option<Transition<T>>, T::Error>;
    }

    impl<T: Types, F, R> TransitionPath<T, WithEnq> for F
    where
        F: FnOnce(&Args<'_, T>, &mut Enq<'_, T>) -> R,
        R: TransitionOutput<T>,
    {
        fn call(
            self,
            a: &Args<'_, T>,
            enq: &mut Enq<'_, T>,
        ) -> Result<Option<Transition<T>>, T::Error> {
            self(a, enq).into_result()
        }
    }

    impl<T: Types, F, R> TransitionPath<T, ArgsOnly> for F
    where
        F: FnOnce(&Args<'_, T>) -> R,
        R: TransitionOutput<T>,
    {
        fn call(
            self,
            a: &Args<'_, T>,
            _: &mut Enq<'_, T>,
        ) -> Result<Option<Transition<T>>, T::Error> {
            self(a).into_result()
        }
    }

    #[diagnostic::on_unimplemented(
        message = "`{Self}` is not an action of this machine",
        label = "expected `fn(&Args<M>, &mut Enq<M>) -> R` or `fn(&Args<M>) -> R`",
        note = "R is `()`, `Option<Patch>`, or one of those in a `Result<_, M::Error>`"
    )]
    pub trait ActionPath<T: Types, Marker> {
        fn call(self, a: &Args<'_, T>, enq: &mut Enq<'_, T>) -> Result<Option<Patch<T>>, T::Error>;
    }

    impl<T: Types, F, R> ActionPath<T, WithEnq> for F
    where
        F: FnOnce(&Args<'_, T>, &mut Enq<'_, T>) -> R,
        R: ActionOutput<T>,
    {
        fn call(self, a: &Args<'_, T>, enq: &mut Enq<'_, T>) -> Result<Option<Patch<T>>, T::Error> {
            self(a, enq).into_result()
        }
    }

    impl<T: Types, F, R> ActionPath<T, ArgsOnly> for F
    where
        F: FnOnce(&Args<'_, T>) -> R,
        R: ActionOutput<T>,
    {
        fn call(self, a: &Args<'_, T>, _: &mut Enq<'_, T>) -> Result<Option<Patch<T>>, T::Error> {
            self(a).into_result()
        }
    }

    pub fn call_transition_path<T: Types, M, F: TransitionPath<T, M>>(
        f: F,
        a: &Args<'_, T>,
        enq: &mut Enq<'_, T>,
    ) -> Result<Option<Transition<T>>, T::Error> {
        f.call(a, enq)
    }

    pub fn call_action_path<T: Types, M, F: ActionPath<T, M>>(
        f: F,
        a: &Args<'_, T>,
        enq: &mut Enq<'_, T>,
    ) -> Result<Option<Patch<T>>, T::Error> {
        f.call(a, enq)
    }

    pub fn call_input<T: Types, F, V>(f: F, a: &Args<'_, T>) -> V
    where
        F: FnOnce(&Args<'_, T>) -> V,
    {
        f(a)
    }

    #[cold]
    pub fn build_failed(machine: &str, e: plusthree_ir::BuildError) -> ! {
        panic!("machine `{machine}` is invalid: {e}")
    }
}

/// Runs the README's code as a doctest, so it cannot go stale.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct ReadmeDoctests;
