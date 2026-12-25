//! [`MachineActor`]: a kernel [`Machine`] as an actor of a [`System`](crate::System).

use alloc::boxed::Box;
use alloc::sync::Arc;

use plusthree_core::{
    ActorEnv, ChildOutput, ChildSnapshot, Children, Effect, Effects, Envelope, ExecError, Machine,
    Message, Microstep, Observer, Outcome, Snapshot, Status, Target, TimerEvent, TimerKey, Types,
};

use crate::logic::{
    Action, Address, Command, Cx, Delivery, Logic, LogicKind, Sent, Spawn, TransitionRecord,
    Universe,
};
use crate::persist::{PersistCx, PersistError};

/// How a machine of types `T` lives in a system of universe `U`: the value
/// conversions between them, and how its children are created.
///
/// A JSON machine in a JSON universe converts nothing; a typed machine maps
/// its own types into the universe's enums.
pub trait Bridge<T: Types, U: Universe>: Send + Sync {
    /// A universe event as one of the machine's events; `None` when it is
    /// not in the machine's alphabet (the event is then ignored).
    fn event_in(&self, event: U::Event) -> Option<T::Event>;
    /// A child's output.
    fn output_in(&self, output: U::Output) -> ChildOutput<T>;
    /// A child's error, as the machine's error type.
    fn error_in(&self, error: U::Error) -> T::Error;
    /// A child's snapshot.
    fn snapshot_in(&self, snapshot: U::Snapshot) -> ChildSnapshot<T>;
    /// An event the machine sends to another actor.
    fn message_out(&self, message: Message<T>) -> U::Event;
    /// The event of one of the machine's logical timers, as inspection
    /// lists it in the macrostep that schedules it
    /// ([`Inspection::Transition`](crate::Inspection::Transition)'s `sent`).
    /// `None`, the default, leaves the timer out of inspection.
    fn timer_event_out(&self, event: &TimerEvent<T>) -> Option<U::Event> {
        let _ = event;
        None
    }
    /// The machine's output.
    fn output_out(&self, output: &T::Output) -> U::Output;
    /// The machine's error.
    fn error_out(&self, error: &ExecError<T::Error>) -> U::Error;
    /// A user action.
    fn effect_out(&self, effect: T::Effect) -> U::Effect;
    /// An emitted event.
    fn emitted_out(&self, event: T::Emitted) -> U::Emitted;
    /// The machine's snapshot as published.
    fn snapshot_out(&self, machine: &Machine<T>, snapshot: &Snapshot<T>) -> U::Snapshot;
    /// The logic of a child the machine spawns or invokes.
    fn spawn(&self, src: &T::Children) -> Box<dyn Logic<U>>;
    /// The machine's persisted snapshot (design §7), its children embedded
    /// through [`PersistCx::child`]. By default it cannot be persisted.
    fn persist(
        &self,
        machine: &Machine<T>,
        snapshot: &Snapshot<T>,
        cx: &PersistCx<'_, U>,
    ) -> Result<U::Persisted, PersistError> {
        let _ = (machine, snapshot);
        Err(cx.error("this machine cannot be persisted"))
    }
    /// A probe for a machine actor, called for each machine actor created
    /// (restored ones included). None by default.
    fn probe(&self) -> Option<Box<dyn Probe<T, U>>> {
        None
    }
}

/// A macrostep of a machine actor, as a [`Probe`] sees it once published.
#[non_exhaustive]
pub struct MacrostepInfo<'a, 'c, T: Types, U: Universe> {
    /// Where the actor is: its address, the time, its targets and timers.
    pub cx: &'a Cx<'c, U>,
    /// What it processed.
    pub delivery: &'a Delivery<U>,
    /// The kernel's outcome; `None` for a restored actor.
    pub outcome: Option<Outcome>,
    /// The machine.
    pub machine: &'a Machine<T>,
    /// The snapshot after the macrostep.
    pub snapshot: &'a Snapshot<T>,
    /// Effects after the last microstep (the deferred starts).
    pub trailing: &'a [Effect<T>],
}

/// Sees every microstep and published macrostep of one machine actor: for
/// tests, traces and debugging. The microsteps of the initial transition
/// arrive when the actor is created, its macrostep when it starts; an
/// actor stopped before it starts gets [`discarded`](Probe::discarded).
pub trait Probe<T: Types, U: Universe>: Send {
    /// A microstep.
    fn microstep(&mut self, step: &Microstep<'_, T>, cx: &Cx<'_, U>);
    /// The macrostep was aborted: drop its microsteps.
    fn aborted(&mut self) {}
    /// A macrostep was published.
    fn macrostep(&mut self, info: &MacrostepInfo<'_, '_, T, U>);
    /// The initial macrostep was never published.
    fn discarded(&mut self) {}
}

struct Obs<'a, 'c, T: Types, U: Universe> {
    def: &'a plusthree_ir::MachineDef,
    probe: Option<&'a mut (dyn Probe<T, U> + 'static)>,
    cx: &'a mut Cx<'c, U>,
    seen: usize,
}

impl<T: Types, U: Universe> Observer<T> for Obs<'_, '_, T, U> {
    fn microstep(&mut self, step: &Microstep<'_, T>) {
        for t in step.transitions {
            self.cx.report.transitions.push(TransitionRecord {
                source: self.def.transition(t.transition).source,
                transition: t.transition,
                targets: t.targets.as_slice().to_vec(),
                reenter: t.reenter,
            });
        }
        self.seen += step.effects.len();
        if let Some(p) = self.probe.as_mut() {
            p.microstep(step, self.cx);
        }
    }

    fn aborted(&mut self) {
        self.cx.report.transitions.clear();
        self.seen = 0;
        if let Some(p) = self.probe.as_mut() {
            p.aborted();
        }
    }
}

/// What a [`MachineActor`] runs: a [`Machine`], or something that holds one
/// (a JSON machine with its lowering tables).
pub trait MachineSource<T: Types>: Send + Sync {
    /// The machine.
    fn machine(&self) -> &Machine<T>;
}

impl<T: Types> MachineSource<T> for Machine<T> {
    fn machine(&self) -> &Machine<T> {
        self
    }
}

/// For the `&'static Machine` that `machine!`'s `X::machine()` returns.
impl<T: Types> MachineSource<T> for &'static Machine<T> {
    fn machine(&self) -> &Machine<T> {
        self
    }
}

/// A kernel [`Machine`] as an actor (design §8): it runs the kernel for each
/// delivery and turns the effects into system [`Command`]s.
pub struct MachineActor<T: Types, U: Universe> {
    machine: Arc<dyn MachineSource<T>>,
    bridge: Arc<dyn Bridge<T, U>>,
    input: Option<T::Input>,
    snap: Option<Snapshot<T>>,
    fx: Effects<T>,
    probe: Option<Box<dyn Probe<T, U>>>,
    restored: bool,
    discarded: bool,
}

impl<T: Types, U: Universe> MachineActor<T, U>
where
    T::Error: Clone,
{
    /// An actor running `machine` from `input`, living in its system
    /// through `bridge`.
    pub fn new(
        machine: Arc<dyn MachineSource<T>>,
        bridge: Arc<dyn Bridge<T, U>>,
        input: T::Input,
    ) -> Self {
        let probe = bridge.probe();
        MachineActor {
            machine,
            bridge,
            input: Some(input),
            snap: None,
            fx: Effects::new(),
            probe,
            restored: false,
            discarded: false,
        }
    }

    /// An actor that resumes from `snapshot`: it publishes a restored
    /// macrostep and starts its children when it starts.
    pub fn restored(
        machine: Arc<dyn MachineSource<T>>,
        bridge: Arc<dyn Bridge<T, U>>,
        snapshot: Snapshot<T>,
    ) -> Self {
        let probe = bridge.probe();
        MachineActor {
            machine,
            bridge,
            input: None,
            snap: Some(snapshot),
            fx: Effects::new(),
            probe,
            restored: true,
            discarded: false,
        }
    }

    /// The machine.
    pub fn machine(&self) -> &Machine<T> {
        self.machine.machine()
    }

    /// The kernel snapshot, once initialized.
    pub fn snapshot(&self) -> Option<&Snapshot<T>> {
        self.snap.as_ref()
    }

    /// Turn the effects of a macrostep into commands and inspection data.
    fn lower_effects(&mut self, cx: &mut Cx<'_, U>) {
        let b = &*self.bridge;
        for e in self.fx.drain() {
            let (cmd, action) = match e {
                Effect::Action(a) => {
                    let e = b.effect_out(a);
                    (Command::Effect(e.clone()), Action::Custom(e))
                }
                Effect::Emit(ev) => {
                    let e = b.emitted_out(ev);
                    (Command::Emit(e.clone()), Action::Emit(e))
                }
                Effect::Schedule(t) => {
                    let (to, ty) = match &t.event {
                        TimerEvent::Send { to, .. } => (to.clone(), "@xstate.sendTo"),
                        _ => (Target::Myself, "@xstate.raise"),
                    };
                    if let Some(e) = b.timer_event_out(&t.event) {
                        cx.report.sent.push(Sent {
                            to,
                            delivery: Delivery::Event(e),
                            delay: Some((t.delay, t.key.clone())),
                        });
                    }
                    (
                        Command::Schedule {
                            key: t.key,
                            delay: t.delay,
                        },
                        Action::Builtin(ty),
                    )
                }
                Effect::Cancel(k) => (Command::Cancel(k), Action::Builtin("@xstate.cancel")),
                // The system has no logger: a log only shows in inspection.
                Effect::Log(_) => {
                    cx.report.actions.push(Action::Builtin("@xstate.log"));
                    continue;
                }
                Effect::Spawn(c) => {
                    let logic = b.spawn(&c.src);
                    (
                        Command::Spawn(Spawn {
                            id: c.id,
                            src: c.src.src().into(),
                            logic,
                            registry_key: c.registry_key,
                            sync_snapshot: c.sync_snapshot,
                        }),
                        Action::Builtin("@xstate.spawn"),
                    )
                }
                Effect::Start(id) => (Command::Start(id), Action::Builtin("@xstate.start")),
                Effect::Stop(id) => (Command::Stop(id), Action::Builtin("@xstate.stop")),
                Effect::SendTo { to, event } => {
                    let e = b.message_out(event);
                    cx.report.sent.push(Sent::now(to.clone(), e.clone()));
                    (
                        Command::Send { to, event: e },
                        Action::Builtin("@xstate.sendTo"),
                    )
                }
                Effect::DeadLetter { to, event } => {
                    let e = b.message_out(event);
                    (
                        Command::DeadLetter { to, event: e },
                        Action::Builtin("@xstate.deadLetter"),
                    )
                }
                // plusthree-core is released in lockstep with this crate;
                // a new effect is handled here in the same release.
                _ => unreachable!("an effect plusthree-system does not know"),
            };
            cx.commands.push(cmd);
            cx.report.actions.push(action);
        }
    }

    /// Report the macrostep to the probe (with the effects after the last
    /// microstep), then lower its effects.
    fn finish(
        &mut self,
        delivery: &Delivery<U>,
        outcome: Option<Outcome>,
        seen: usize,
        cx: &mut Cx<'_, U>,
    ) {
        cx.report.publish = true;
        if let (Some(p), Some(snap)) = (self.probe.as_mut(), self.snap.as_ref()) {
            let tail = &self.fx.as_slice()[seen.min(self.fx.len())..];
            p.macrostep(&MacrostepInfo {
                cx,
                delivery,
                outcome,
                machine: self.machine.machine(),
                snapshot: snap,
                trailing: tail,
            });
        }
        self.lower_effects(cx);
        // `sent` lists the delayed sends and raises whose timers the
        // macrostep leaves pending, as v6 does: a timer scheduled and
        // cancelled within the macrostep is not reported.
        if let Some(snap) = &self.snap {
            cx.report.sent.retain(|s| {
                s.delay
                    .as_ref()
                    .is_none_or(|d| snap.timers().iter().any(|t| t.key == d.1))
            });
        }
        // The machine terminated in this macrostep (v6 `@xstate.terminate`);
        // an execution error publishes no actions of its own.
        let status = self.snap.as_ref().map(|s| s.status());
        if status == Some(Status::Done)
            || (status == Some(Status::Error) && outcome != Some(Outcome::Errored))
        {
            cx.report.actions.push(Action::Builtin("@xstate.terminate"));
        }
    }
}

impl<T: Types, U: Universe> Logic<U> for MachineActor<T, U>
where
    T::Error: Clone,
    Self: Send,
{
    fn kind(&self) -> LogicKind {
        LogicKind::Machine
    }

    fn init(&mut self, cx: &mut Cx<'_, U>) {
        if self.restored {
            // A finished machine is restored as it is: nothing to publish.
            if self.snap.as_ref().unwrap().status() != Status::Active {
                return;
            }
            cx.report.restored = true;
            for c in self.snap.as_ref().unwrap().children() {
                cx.commands.push(Command::Start(c.id.clone()));
                cx.report.actions.push(Action::Builtin("@xstate.start"));
            }
            self.finish(&Delivery::Init, None, 0, cx);
            return;
        }
        let input = self.input.take().expect("initialized once");
        let env = EnvOf(cx.has_parent, cx.registry);
        let mut obs = Obs {
            def: self.machine.machine().def(),
            probe: self.probe.as_deref_mut(),
            cx,
            seen: 0,
        };
        // A context factory error leaves no snapshot: the actor fails.
        if let Ok(s) = self
            .machine
            .machine()
            .initial_with(input, &mut self.fx, &env, &mut obs)
        {
            let seen = obs.seen;
            let outcome = if s.status() == Status::Error {
                Outcome::Errored
            } else {
                Outcome::Handled
            };
            self.snap = Some(s);
            self.finish(&Delivery::Init, Some(outcome), seen, cx);
        }
    }

    fn receive(&mut self, delivery: Delivery<U>, cx: &mut Cx<'_, U>) {
        let Some(snap) = self.snap.as_mut() else {
            return;
        };
        let b = &*self.bridge;
        let env = EnvOf(cx.has_parent, cx.registry);
        let mut obs = Obs {
            def: self.machine.machine().def(),
            probe: self.probe.as_deref_mut(),
            cx,
            seen: 0,
        };
        let m = self.machine.machine();
        let fx = &mut self.fx;
        let outcome = match delivery.clone() {
            Delivery::Event(e) => match b.event_in(e) {
                Some(e) => m.step_with(snap, Envelope::Event(e), fx, &env, &mut obs),
                None => return,
            },
            Delivery::Done { id, output } => m.step_with(
                snap,
                Envelope::DoneActor {
                    id,
                    output: output.map(|o| b.output_in(o)),
                },
                fx,
                &env,
                &mut obs,
            ),
            Delivery::Error { id, error } => m.step_with(
                snap,
                Envelope::ErrorActor {
                    id,
                    error: b.error_in(error),
                },
                fx,
                &env,
                &mut obs,
            ),
            Delivery::Snapshot { id, snapshot } => m.step_with(
                snap,
                Envelope::SnapshotActor {
                    id,
                    snapshot: b.snapshot_in(snapshot),
                },
                fx,
                &env,
                &mut obs,
            ),
            Delivery::Timer(key) => {
                if !snap.timers().iter().any(|t| t.key == key) {
                    return;
                }
                m.fire_with(snap, &key, fx, &env, &mut obs)
            }
            Delivery::Stop => m.stop_with(snap, fx, &mut obs),
            Delivery::Init | Delivery::Settle(_) | Delivery::SendBack(_) => return,
        };
        let seen = obs.seen;
        self.finish(&delivery, Some(outcome), seen, cx);
    }

    fn discard(&mut self) {
        self.discarded = true;
        if let Some(p) = self.probe.as_mut() {
            p.discarded();
        }
    }

    fn status(&self) -> Status {
        if self.discarded {
            return Status::Stopped;
        }
        match &self.snap {
            Some(s) => s.status(),
            None if self.input.is_none() => Status::Error,
            None => Status::Active,
        }
    }

    fn snapshot(&self) -> U::Snapshot {
        let snap = self
            .snap
            .as_ref()
            .expect("a machine actor has a snapshot once created");
        self.bridge.snapshot_out(self.machine.machine(), snap)
    }

    fn output(&self) -> Option<U::Output> {
        self.snap
            .as_ref()?
            .output()
            .map(|o| self.bridge.output_out(o))
    }

    fn error(&self) -> Option<U::Error> {
        self.snap
            .as_ref()?
            .error()
            .map(|e| self.bridge.error_out(e))
    }

    fn has_timer(&self, key: &TimerKey) -> bool {
        self.snap
            .as_ref()
            .is_some_and(|s| s.timers().iter().any(|t| &t.key == key))
    }

    fn persist(&self, cx: &PersistCx<'_, U>) -> Result<U::Persisted, PersistError> {
        match &self.snap {
            Some(snap) => self.bridge.persist(self.machine.machine(), snap, cx),
            None => Err(cx.error("the machine failed to start")),
        }
    }
}

/// The kernel's view of the system, from a [`Cx`].
struct EnvOf<'a>(bool, &'a [(Arc<str>, Address)]);

impl ActorEnv for EnvOf<'_> {
    fn has_parent(&self) -> bool {
        self.0
    }

    fn is_registered(&self, key: &str) -> bool {
        self.1.iter().any(|(k, _)| &**k == key)
    }
}
