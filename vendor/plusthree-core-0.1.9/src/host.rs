//! Helpers for hosts that run a machine on their own event loop.
//!
//! [`Driven`] is one running machine with its timers: step it with an
//! event, deliver a due timer or stop it, passing the host's
//! [`Scheduler`], which starts and stops the host's timers; the host's own
//! effects are left to read. [`Watch`] lets an observer, such as the
//! Stately Inspector's actor handle, see each of its macrosteps.
//!
//! [`Timers`], which [`Driven`] uses, keeps the host's timer handle for
//! each pending timer and turns the [`Effect::Schedule`] and
//! [`Effect::Cancel`] effects of a step into "start this timer" and "stop
//! this handle" operations, for hosts that keep the snapshot themselves.

use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use crate::effects::{Effect, Effects, Observer};
use crate::kernel::Outcome;
use crate::machine::Machine;
use crate::snapshot::{Snapshot, Status};
use crate::types::{Envelope, TimerKey, Types};

/// The host's timers, as a [`Driven`] machine uses them: start one, and
/// stop one. `H` is the host's handle for a started timer: a GUI toolkit's
/// timeout id, a tokio `AbortHandle`, a deadline on a simulated clock.
///
/// Implement it on the host's context, or a thin wrapper around a borrow
/// of it, when starting and stopping both need it, as a GUI toolkit's
/// context or a transaction does; `&mut S` is a scheduler too, so a host
/// passes `&mut ctx` and keeps it. For two independent closures, use
/// [`schedule_with`].
///
/// ```
/// use core::time::Duration;
/// use plusthree_core::host::{Scheduler, TimerToken};
///
/// /// A host loop whose timers live in one table: both calls need it.
/// struct Ui { timeouts: Vec<Option<(Duration, TimerToken)>> }
///
/// impl Scheduler<usize> for Ui {
///     fn schedule(&mut self, delay: Duration, token: TimerToken) -> usize {
///         self.timeouts.push(Some((delay, token)));
///         self.timeouts.len() - 1
///     }
///     fn cancel(&mut self, id: usize) {
///         self.timeouts[id] = None;
///     }
/// }
/// ```
pub trait Scheduler<H> {
    /// Start a timer due after `delay` whose callback passes `token` to
    /// [`Driven::fire`], and return its handle.
    fn schedule(&mut self, delay: Duration, token: TimerToken) -> H;

    /// Stop the timer with this handle.
    fn cancel(&mut self, handle: H);
}

impl<H, S: Scheduler<H> + ?Sized> Scheduler<H> for &mut S {
    #[inline]
    fn schedule(&mut self, delay: Duration, token: TimerToken) -> H {
        (**self).schedule(delay, token)
    }

    #[inline]
    fn cancel(&mut self, handle: H) {
        (**self).cancel(handle);
    }
}

/// A [`Scheduler`] made of two closures: made by [`schedule_with`].
#[derive(Clone, Copy, Debug)]
pub struct ScheduleWith<S, C> {
    schedule: S,
    cancel: C,
}

/// A [`Scheduler`] that starts a timer with `schedule(delay, token)`,
/// which returns its handle, and stops one with `cancel(handle)`.
///
/// ```
/// # use core::time::Duration;
/// # use plusthree_core::host::{schedule_with, Scheduler};
/// // A simulated clock: the handle is the deadline, which needs no stopping.
/// let now = Duration::from_secs(2);
/// let mut clock = schedule_with(|delay, _token| now + delay, |_deadline| {});
/// # let _ = &mut clock as &mut dyn Scheduler<Duration>;
/// // The handle type comes from `schedule`, so `cancel` can call its methods.
/// let mut log = schedule_with(|delay, _| now + delay, |deadline| assert!(deadline.as_secs() > 1));
/// # log.cancel(Duration::from_secs(3));
/// ```
pub fn schedule_with<H, S, C>(schedule: S, cancel: C) -> ScheduleWith<S, C>
where
    S: FnMut(Duration, TimerToken) -> H,
    C: FnMut(H),
{
    ScheduleWith { schedule, cancel }
}

impl<H, S, C> Scheduler<H> for ScheduleWith<S, C>
where
    S: FnMut(Duration, TimerToken) -> H,
    C: FnMut(H),
{
    #[inline]
    fn schedule(&mut self, delay: Duration, token: TimerToken) -> H {
        (self.schedule)(delay, token)
    }

    #[inline]
    fn cancel(&mut self, handle: H) {
        (self.cancel)(handle);
    }
}

/// A [`Scheduler`] for when no timer can start: a machine without `after`
/// or delayed events, or a [`Driven::start`] whose initial states have no
/// timers, made before the host's own scheduler exists. It works for any
/// handle type.
///
/// # Panics
///
/// If the machine starts or stops a timer.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoTimers;

impl<H> Scheduler<H> for NoTimers {
    fn schedule(&mut self, _: Duration, _: TimerToken) -> H {
        panic!("the machine started a timer, but the host passed NoTimers")
    }

    fn cancel(&mut self, _: H) {
        panic!("the machine stopped a timer, but the host passed NoTimers")
    }
}

/// A timer a [`Recorder`] started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// Its handle: 1 for the first timer started, then counting up.
    pub handle: u32,
    /// Its delay.
    pub delay: Duration,
    /// Its token, which [`Recorder::fire`] passes to [`Driven::fire`].
    pub token: TimerToken,
}

/// What a [`Recorder`] was asked to do, in order: see [`Recorder::take`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerCall {
    /// A timer started.
    Started(Recorded),
    /// The timer with this handle stopped.
    Stopped(u32),
}

/// A [`Scheduler`] for tests: it records each timer started and stopped,
/// with handles counting up from 1, and keeps which are running.
///
/// ```
/// # use core::time::Duration;
/// # use plusthree_core::{Machine, Outcome, Types};
/// # use plusthree_derive::{Context, Event};
/// # #[derive(Context, Clone, Default)]
/// # #[context(crate = "plusthree_core")]
/// # struct Ctx;
/// # #[derive(Event, Clone)]
/// # #[event(crate = "plusthree_core")]
/// # enum Ev { Reset }
/// # struct Light;
/// # impl Types for Light {
/// #     type Context = Ctx; type Event = Ev; type Effect = (); type Emitted = ();
/// #     type Input = (); type Output = (); type Error = (); type Children = ();
/// # }
/// # let machine = Machine::<Light>::builder("light")
/// #     .initial("green")
/// #     .state("green", |s| s.after(Duration::from_secs(30), "yellow"))
/// #     .state("yellow", |s| s)
/// #     .build()
/// #     .unwrap();
/// use plusthree_core::host::{Driven, Recorder};
///
/// let mut timers = Recorder::new();
/// let mut light = Driven::start(&machine, (), &mut timers).unwrap();
/// let green = *timers.running().next().unwrap();
/// assert_eq!(green.delay, Duration::from_secs(30));
/// assert_eq!(timers.fire(&mut light, green.token), Some(Outcome::Handled));
/// assert_eq!(timers.running().count(), 0);
/// assert!(timers.stopped().is_empty());
/// ```
#[derive(Clone, Debug, Default)]
pub struct Recorder {
    started: Vec<Recorded>,
    stopped: Vec<u32>,
    running: Vec<u32>,
    calls: Vec<TimerCall>,
}

impl Recorder {
    /// A recorder with nothing started.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every timer started, in order.
    pub fn started(&self) -> &[Recorded] {
        &self.started
    }

    /// The handle of every timer stopped, in order.
    pub fn stopped(&self) -> &[u32] {
        &self.stopped
    }

    /// The timers running now: started, and neither stopped nor fired
    /// through [`fire`](Self::fire), in the order they started.
    pub fn running(&self) -> impl Iterator<Item = &Recorded> {
        self.started
            .iter()
            .filter(|r| self.running.contains(&r.handle))
    }

    /// The starts and stops since the last call, in the order they
    /// happened, so a test can check what one step did: say, stopped
    /// handle 1, then started handle 2.
    pub fn take(&mut self) -> Vec<TimerCall> {
        core::mem::take(&mut self.calls)
    }

    /// Take the timer with `token` off [`running`](Self::running): its
    /// callback ran. Use it when the test delivers the timer itself, with
    /// [`Driven::fire`]; [`fire`](Self::fire) does both.
    pub fn fired(&mut self, token: TimerToken) {
        if let Some(r) = self.started.iter().find(|r| r.token == token) {
            let handle = r.handle;
            self.running.retain(|&h| h != handle);
        }
    }

    /// Deliver the timer with `token` to `driven`, as its callback would,
    /// and take it off [`running`](Self::running). `None` for a stale
    /// token, as [`Driven::fire`] returns.
    pub fn fire<T: Types, O: Watch<T>>(
        &mut self,
        driven: &mut Driven<'_, T, u32, O>,
        token: TimerToken,
    ) -> Option<Outcome> {
        self.fired(token);
        driven.fire(token, &mut *self)
    }
}

impl Scheduler<u32> for Recorder {
    fn schedule(&mut self, delay: Duration, token: TimerToken) -> u32 {
        let handle = self.started.len() as u32 + 1;
        let r = Recorded {
            handle,
            delay,
            token,
        };
        self.started.push(r);
        self.calls.push(TimerCall::Started(r));
        self.running.push(handle);
        handle
    }

    fn cancel(&mut self, handle: u32) {
        self.stopped.push(handle);
        self.calls.push(TimerCall::Stopped(handle));
        self.running.retain(|&h| h != handle);
    }
}

/// One machine instance a host runs on its own clock: the machine, its
/// snapshot, a reused effects buffer, its pending timers with the host's
/// handle `H` for each, and an optional [`Watch`] observer `O`.
///
/// [`step`](Self::step) runs an event, [`fire`](Self::fire) a due timer and
/// [`stop`](Self::stop) stops the machine. Each takes the host's
/// [`Scheduler`], by value or as `&mut`: it starts a timer due after a
/// delay whose callback later passes its token to [`fire`](Self::fire),
/// and stops a handle. The timer effects are netted as [`Timers::apply`]
/// does, and taken out of the buffer; the machine's other effects stay in
/// [`effects`](Self::effects), in order, until the next call.
///
/// A steady-state step allocates nothing beyond what the scheduler does.
///
/// ```
/// use core::time::Duration;
/// use plusthree_core::host::{Driven, schedule_with};
/// # use plusthree_core::{Machine, Types};
/// # use plusthree_derive::{Context, Event};
/// # #[derive(Context, Clone, Default)]
/// # #[context(crate = "plusthree_core")]
/// # struct Ctx;
/// # #[derive(Event, Clone)]
/// # #[event(crate = "plusthree_core")]
/// # enum Ev { Go }
/// # struct Light;
/// # impl Types for Light {
/// #     type Context = Ctx; type Event = Ev; type Effect = (); type Emitted = ();
/// #     type Input = (); type Output = (); type Error = (); type Children = ();
/// # }
/// # let machine = Machine::<Light>::builder("light")
/// #     .initial("green")
/// #     .state("green", |s| s.after(Duration::from_secs(30), "yellow"))
/// #     .state("yellow", |s| s)
/// #     .build()
/// #     .unwrap();
///
/// // A simulated clock: the handle is the timer's deadline, and stopping
/// // a deadline needs nothing.
/// let now = Duration::ZERO;
/// let clock = || schedule_with(move |delay, _| now + delay, |_| {});
/// let mut light = Driven::start(&machine, (), clock()).unwrap();
/// let (_, token, deadline) = light.timers().iter().next().unwrap();
/// assert_eq!(deadline, Some(&Duration::from_secs(30)));
/// // The timer is due: its callback passes back its token.
/// let outcome = light.fire(token, clock());
/// assert_eq!(outcome, Some(plusthree_core::Outcome::Handled));
/// // Now in `yellow`, which has no timer.
/// assert!(light.timers().is_empty());
/// ```
pub struct Driven<'m, T: Types, H, O = ()> {
    machine: &'m Machine<T>,
    snap: Snapshot<T>,
    fx: Effects<T>,
    timers: Timers<H>,
    ops: Vec<TimerOp<H>>,
    obs: O,
}

impl<'m, T: Types, H> Driven<'m, T, H> {
    /// Run `machine` from `snap`, with no timers pending: a host that made
    /// the snapshot itself, as by restoring one, starts its timers with
    /// [`restore`](Self::restore).
    pub fn new(machine: &'m Machine<T>, snap: Snapshot<T>) -> Self {
        Driven {
            machine,
            snap,
            fx: Effects::new(),
            timers: Timers::new(),
            ops: Vec::new(),
            obs: (),
        }
    }

    /// Start `machine` with `input` ([`Machine::initial`]) and its first
    /// timers. The initial macrostep's other effects are in
    /// [`effects`](Self::effects). A machine whose initial states start no
    /// timer can start before the host's scheduler exists, with
    /// [`NoTimers`].
    ///
    /// A machine that will be watched should start with
    /// [`start_with`](Driven::start_with) instead: this runs the first
    /// macrostep with no observer, so it compiles the kernel for that
    /// observer type as well as for the watched one.
    pub fn start(
        machine: &'m Machine<T>,
        input: T::Input,
        scheduler: impl Scheduler<H>,
    ) -> Result<Self, T::Error> {
        Driven::start_with(machine, input, scheduler, ())
    }
}

impl<'m, T: Types, H, O: Watch<T>> Driven<'m, T, H, O> {
    /// [`start`](Driven::start), watched by `obs` from the first macrostep
    /// on. The kernel is compiled once per observer type, so a machine
    /// whose observer is an `Option` of an inspector's actor handle, which
    /// can only be registered once the snapshot exists, starts with `None`
    /// and sets it through [`observer_mut`](Self::observer_mut).
    pub fn start_with(
        machine: &'m Machine<T>,
        input: T::Input,
        scheduler: impl Scheduler<H>,
        mut obs: O,
    ) -> Result<Self, T::Error> {
        let mut fx = Effects::new();
        let snap = machine.initial_with(input, &mut fx, &(), &mut obs)?;
        let mut d = Driven {
            machine,
            snap,
            fx,
            timers: Timers::new(),
            ops: Vec::new(),
            obs,
        };
        d.settle(scheduler);
        Ok(d)
    }
}

impl<'m, T: Types, H, O: Watch<T>> Driven<'m, T, H, O> {
    /// The same instance, watched by `obs` from the next call on, such as
    /// an inspector's actor handle registered with
    /// [`snapshot`](Self::snapshot). The kernel is compiled once for each
    /// observer type a machine runs with, so a machine that is always
    /// watched should start with [`start_with`](Self::start_with) and an
    /// observer of the type it keeps (`None` for an `Option`).
    pub fn with_observer<P: Watch<T>>(self, obs: P) -> Driven<'m, T, H, P> {
        let Driven {
            machine,
            snap,
            fx,
            timers,
            ops,
            obs: _,
        } = self;
        Driven {
            machine,
            snap,
            fx,
            timers,
            ops,
            obs,
        }
    }

    /// Run `event` to completion ([`Machine::step`]), then start and stop
    /// timers as it asks. Its other effects are left in
    /// [`effects`](Self::effects).
    pub fn step(&mut self, event: T::Event, scheduler: impl Scheduler<H>) -> Outcome {
        self.obs.before(Macrostep::Event(&event));
        let outcome = self.machine.step_with(
            &mut self.snap,
            Envelope::Event(event),
            &mut self.fx,
            &(),
            &mut self.obs,
        );
        self.obs.after(&self.snap);
        self.settle(scheduler);
        outcome
    }

    /// The host timer started for `token` is due: run it
    /// ([`Machine::fire`]), then start and stop timers as it asks. A stale
    /// token, from a callback queued before a step cancelled or re-armed
    /// its timer, runs nothing and returns `None`; the effects buffer is
    /// then empty.
    pub fn fire(&mut self, token: TimerToken, scheduler: impl Scheduler<H>) -> Option<Outcome> {
        let Some(key) = self.timers.fired(token) else {
            self.fx.list.clear();
            return None;
        };
        self.obs.before(Macrostep::Timer(&key));
        let outcome =
            self.machine
                .fire_with(&mut self.snap, &key, &mut self.fx, &(), &mut self.obs);
        self.obs.after(&self.snap);
        self.settle(scheduler);
        Some(outcome)
    }

    /// Stop the machine ([`Machine::stop`]), as on teardown, and stop every
    /// host timer still pending. Its other effects, such as stopping
    /// children, are left in [`effects`](Self::effects). A machine that is
    /// no longer active is unhandled; its timers are stopped all the same.
    pub fn stop(&mut self, mut scheduler: impl Scheduler<H>) -> Outcome {
        let active = self.snap.status() == Status::Active;
        if active {
            self.obs.before(Macrostep::Stop);
        }
        let outcome = self
            .machine
            .stop_with(&mut self.snap, &mut self.fx, &mut self.obs);
        if active {
            self.obs.after(&self.snap);
        }
        self.settle(&mut scheduler);
        self.timers.restore(core::iter::empty(), &mut self.ops);
        self.run_ops(scheduler);
        outcome
    }

    /// Start a timer for each `(key, remaining delay)` of a restored
    /// snapshot (`plusthree-json`'s `Restored::timers`), stopping the
    /// timers pending before. The effects buffer is left alone.
    pub fn restore(
        &mut self,
        timers: impl IntoIterator<Item = (TimerKey, Duration)>,
        scheduler: impl Scheduler<H>,
    ) {
        self.timers.restore(timers, &mut self.ops);
        self.run_ops(scheduler);
    }

    /// The machine.
    pub fn machine(&self) -> &'m Machine<T> {
        self.machine
    }

    /// The current snapshot.
    pub fn snapshot(&self) -> &Snapshot<T> {
        &self.snap
    }

    /// The last call's effects, timers taken out, in order. Read them in
    /// place, or [`drain`](Effects::drain) them through
    /// [`effects_mut`](Self::effects_mut); the next call clears them
    /// either way.
    pub fn effects(&self) -> &Effects<T> {
        &self.fx
    }

    /// The last call's effects, to drain.
    pub fn effects_mut(&mut self) -> &mut Effects<T> {
        &mut self.fx
    }

    /// The pending timers and the host's handles, as for a simulated clock
    /// to find the next one due.
    pub fn timers(&self) -> &Timers<H> {
        &self.timers
    }

    /// The observer.
    pub fn observer(&self) -> &O {
        &self.obs
    }

    /// The observer, mutably.
    pub fn observer_mut(&mut self) -> &mut O {
        &mut self.obs
    }

    /// Take the snapshot, the timers and the observer back.
    pub fn into_parts(self) -> (Snapshot<T>, Timers<H>, O) {
        (self.snap, self.timers, self.obs)
    }
}

impl<T: Types, H, O> Driven<'_, T, H, O> {
    /// Net the timer effects of the last macrostep into the host's timers.
    fn settle(&mut self, scheduler: impl Scheduler<H>) {
        self.timers.apply(&mut self.fx, &mut self.ops);
        self.run_ops(scheduler);
    }

    fn run_ops(&mut self, mut scheduler: impl Scheduler<H>) {
        for op in self.ops.drain(..) {
            match op {
                TimerOp::Arm { delay, token, .. } => {
                    let h = scheduler.schedule(delay, token);
                    if let Some(stale) = self.timers.armed(token, h) {
                        scheduler.cancel(stale);
                    }
                }
                TimerOp::Disarm(h) => scheduler.cancel(h),
            }
        }
    }
}

impl<T: Types, H: fmt::Debug, O> fmt::Debug for Driven<'_, T, H, O> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Driven")
            .field("machine", &self.machine.def().id())
            .field("timers", &self.timers)
            .finish_non_exhaustive()
    }
}

/// What a macrostep of a [`Driven`] machine runs, as [`Watch::before`]
/// sees it.
#[non_exhaustive]
pub enum Macrostep<'a, T: Types> {
    /// An event ([`Driven::step`]).
    Event(&'a T::Event),
    /// A due timer, v6 `xstate.timer` ([`Driven::fire`]).
    Timer(&'a TimerKey),
    /// Stopping the machine, v6 `xstate.stop` ([`Driven::stop`]).
    Stop,
}

/// An [`Observer`] that a [`Driven`] machine also tells about each
/// macrostep it runs: what it runs before, the snapshot after. The Stately
/// Inspector's actor handle (`plusthree-inspect`) implements it to report
/// each macrostep with its event; `()` and `Option<O>` implement it too, so
/// optional inspection needs one code path. Both methods do nothing by
/// default, so any observer can implement it with an empty `impl`.
pub trait Watch<T: Types>: Observer<T> {
    /// A macrostep is about to run `step`.
    fn before(&mut self, step: Macrostep<'_, T>) {
        let _ = step;
    }

    /// The macrostep ended in `snap`.
    fn after(&mut self, snap: &Snapshot<T>) {
        let _ = snap;
    }
}

impl<T: Types> Watch<T> for () {}

impl<T: Types, O: Watch<T>> Watch<T> for Option<O> {
    #[inline]
    fn before(&mut self, step: Macrostep<'_, T>) {
        if let Some(o) = self {
            o.before(step);
        }
    }

    #[inline]
    fn after(&mut self, snap: &Snapshot<T>) {
        if let Some(o) = self {
            o.after(snap);
        }
    }
}

/// One start of a timer. Each [`TimerOp::Arm`] has a fresh token, so a
/// timer the host started for an earlier arm of the same [`TimerKey`] is
/// told apart from the current one: [`Timers::fired`] and
/// [`Timers::armed`] reject it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerToken(u64);

/// What the host must do with its timers after a step.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TimerOp<H> {
    /// Start a timer due after `delay` and give its handle to
    /// [`Timers::armed`] with `token`. When it is due, pass `token` to
    /// [`Timers::fired`], and the key it returns to
    /// [`Machine::fire`](crate::Machine::fire).
    Arm {
        /// The timer.
        key: TimerKey,
        /// How long from now it is due.
        delay: Duration,
        /// This start of the timer: give it to the host's timer callback.
        token: TimerToken,
    },
    /// Stop the host timer with this handle.
    Disarm(H),
}

/// The pending timers of one machine instance, each with the host's timer
/// handle `H` once the host has started it: a tokio `AbortHandle`, a GUI
/// toolkit's timeout id, a deadline in a simulated clock.
///
/// After each step, [`apply`](Self::apply) takes the timer effects out of
/// the buffer and nets them into [`TimerOp`]s. A state re-entered by
/// `reenter: true` yields `Cancel(k)` then `Schedule(k)`: the old handle is
/// disarmed and a new timer armed. A state entered and left again in one
/// macrostep, as by an eventless transition, yields `Schedule(k)` then
/// `Cancel(k)`: nothing is armed at all.
///
/// Each arm has a [`TimerToken`], and the host's timer callback reports
/// the token, not the key. A callback already queued when a step cancelled
/// or re-armed its key carries an old token, so [`fired`](Self::fired)
/// rejects it instead of firing the new timer early. A host may also start
/// its timers later than it steps, for example after a transaction
/// commits, and in any order: [`armed`](Self::armed) hands back the handle
/// of a start that a step has since cancelled or superseded.
pub struct Timers<H> {
    /// Each pending timer: its key, the token of its current arm, and the
    /// handle once the host attached one.
    pending: Vec<(TimerKey, TimerToken, Option<H>)>,
    next: u64,
}

impl<H> Default for Timers<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: fmt::Debug> fmt::Debug for Timers<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.pending.iter().map(|(k, t, h)| (k, (t, h))))
            .finish()
    }
}

impl<H> Timers<H> {
    /// No pending timers.
    pub const fn new() -> Self {
        Timers {
            pending: Vec::new(),
            next: 0,
        }
    }

    /// Take the [`Effect::Schedule`] and [`Effect::Cancel`] effects out of
    /// `fx` and append what the host must do with its timers to `ops`. The
    /// other effects stay in `fx`, in order. Reuse `ops` across steps, as
    /// with `fx`, and a steady-state step allocates nothing.
    ///
    /// The operations are netted over the step: a timer scheduled and
    /// cancelled in it is never armed, and a timer cancelled and scheduled
    /// again is disarmed and then armed with its new delay.
    pub fn apply<T: Types>(&mut self, fx: &mut Effects<T>, ops: &mut Vec<TimerOp<H>>) {
        let start = ops.len();
        fx.list.retain_mut(|e| match e {
            Effect::Schedule(t) => {
                self.cancel(&t.key, ops, start);
                self.arm(t.key.clone(), t.delay, ops);
                false
            }
            Effect::Cancel(key) => {
                self.cancel(key, ops, start);
                false
            }
            _ => true,
        });
    }

    /// Start a timer for each `(key, remaining delay)`, as a restored
    /// snapshot needs (`plusthree-json`'s `Restored::timers`), appending the
    /// operations to `ops`. Timers pending before are disarmed first.
    pub fn restore(
        &mut self,
        timers: impl IntoIterator<Item = (TimerKey, Duration)>,
        ops: &mut Vec<TimerOp<H>>,
    ) {
        ops.extend(
            self.pending
                .drain(..)
                .filter_map(|(_, _, h)| h.map(TimerOp::Disarm)),
        );
        for (key, delay) in timers {
            self.pending.retain(|(k, _, _)| *k != key);
            self.arm(key, delay, ops);
        }
    }

    /// The host started the timer of the arm `token` with `handle`.
    /// Returns `handle` back when that arm is no longer current (a step
    /// cancelled or re-armed its key since): the host must stop it.
    #[must_use = "a returned handle is a timer the host must stop"]
    pub fn armed(&mut self, token: TimerToken, handle: H) -> Option<H> {
        match self.pending.iter_mut().find(|(_, t, _)| *t == token) {
            Some((_, _, h)) => h.replace(handle),
            None => Some(handle),
        }
    }

    /// The host timer of the arm `token` is due: forget it and return its
    /// key for [`Machine::fire`](crate::Machine::fire). `None` means the arm
    /// is stale, as when a step cancelled or re-armed the key while the
    /// host's callback was queued; then do nothing.
    pub fn fired(&mut self, token: TimerToken) -> Option<TimerKey> {
        let i = self.pending.iter().position(|(_, t, _)| *t == token)?;
        Some(self.pending.swap_remove(i).0)
    }

    /// Whether `key` is pending, armed or not.
    pub fn contains(&self, key: &TimerKey) -> bool {
        self.pending.iter().any(|(k, _, _)| k == key)
    }

    /// The handle of the pending timer `key`, once the host attached one.
    pub fn handle(&self, key: &TimerKey) -> Option<&H> {
        self.pending
            .iter()
            .find(|(k, _, _)| k == key)
            .and_then(|(_, _, h)| h.as_ref())
    }

    /// Iterate over the pending timers: each key, the token of its current
    /// arm, and its handle.
    pub fn iter(&self) -> impl Iterator<Item = (&TimerKey, TimerToken, Option<&H>)> {
        self.pending.iter().map(|(k, t, h)| (k, *t, h.as_ref()))
    }

    /// The number of pending timers.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether no timer is pending.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    fn arm(&mut self, key: TimerKey, delay: Duration, ops: &mut Vec<TimerOp<H>>) {
        let token = TimerToken(self.next);
        self.next += 1;
        self.pending.push((key.clone(), token, None));
        ops.push(TimerOp::Arm { key, delay, token });
    }

    /// Forget the pending timer `key`. Disarm it if it was started, and
    /// drop an [`Arm`](TimerOp::Arm) of this step (`ops[start..]`) so it
    /// never starts.
    fn cancel(&mut self, key: &TimerKey, ops: &mut Vec<TimerOp<H>>, start: usize) {
        if let Some(i) = ops[start..]
            .iter()
            .position(|o| matches!(o, TimerOp::Arm { key: k, .. } if k == key))
        {
            ops.remove(start + i);
        }
        if let Some(i) = self.pending.iter().position(|(k, _, _)| k == key)
            && let (_, _, Some(h)) = self.pending.swap_remove(i)
        {
            ops.push(TimerOp::Disarm(h));
        }
    }
}
