//! [`System`]: the reducer over a tree of actors (port of v6
//! `systemTransition` / `advanceSystemTime`, D18).

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use plusthree_core::{ActorId, Status, Target, TimerKey};

use crate::logic::{
    Action, Address, Command, Cx, Delivery, Logic, Report, Sent, Settlement, Task,
    TransitionRecord, Universe, universe_debug,
};
use crate::persist::{PersistCx, PersistError, RemoteActor, RestoredActor, RestoredChildActor};

/// Why an event was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeadLetterReason {
    /// The target does not exist: an unknown child, the parent of a root,
    /// an unregistered key.
    MissingTarget,
    /// The target is stopped, done or failed.
    Stopped,
}

/// A rejected event (v6 `onRejectedEvent`).
#[non_exhaustive]
pub struct DeadLetter<U: Universe> {
    /// The sender; `None` from outside the system.
    pub source: Option<Address>,
    /// The target, when it exists.
    pub target: Option<Address>,
    /// The child id of a missing child target.
    pub target_id: Option<ActorId>,
    /// What was sent.
    pub event: Delivery<U>,
    /// Why it was rejected.
    pub reason: DeadLetterReason,
}

/// v6 inspection events.
#[non_exhaustive]
pub enum Inspection<U: Universe> {
    /// `@xstate.actor`: an actor was created.
    Actor {
        /// Its address.
        address: Address,
        /// Its parent; `None` for the root.
        parent: Option<Address>,
        /// Its id.
        id: ActorId,
        /// Its source name; `None` for the root.
        src: Option<Arc<str>>,
        /// Its snapshot when it was created.
        snapshot: U::Snapshot,
    },
    /// `@xstate.transition`: an actor published a macrostep.
    Transition {
        /// The actor.
        actor: Address,
        /// The sender of the event; `None` from outside and for the root's
        /// initial transition.
        source: Option<Address>,
        /// What the actor processed.
        event: Delivery<U>,
        /// The system's time.
        at: Duration,
        /// The actor was restored, not transitioned.
        restored: bool,
        /// The transitions taken.
        transitions: Vec<TransitionRecord>,
        /// The executed actions.
        actions: Vec<Action<U>>,
        /// The events sent or scheduled, and the notifications to the
        /// parent, by target address.
        sent: Vec<Sent<Option<Address>, U>>,
        /// The snapshot after the macrostep.
        snapshot: U::Snapshot,
    },
}

/// Something the system reports to its host.
#[non_exhaustive]
pub enum Notice<U: Universe> {
    /// An inspection event.
    Inspection(Inspection<U>),
    /// A user action to execute.
    Effect {
        /// The actor that produced it.
        actor: Address,
        /// The action.
        effect: U::Effect,
    },
    /// An emitted event.
    Emit {
        /// The actor that emitted it.
        actor: Address,
        /// The event.
        event: U::Emitted,
    },
    /// A rejected event.
    DeadLetter(DeadLetter<U>),
    /// An event for a child that lives with another runtime (a restored
    /// remote child): the host delivers it there.
    Remote {
        /// The sender; `None` from outside the system.
        source: Option<Address>,
        /// The child's address, as the other runtime knows it.
        address: Arc<str>,
        /// The event.
        event: U::Event,
    },
    /// Outside work an actor started: run `task` and settle the actor
    /// with its result through [`System::settle_task`].
    Task {
        /// The actor incarnation to settle.
        id: TaskId,
        /// The work.
        task: Task<U>,
    },
    /// An actor incarnation that started a [`Notice::Task`] has stopped or
    /// terminated while its task was still pending: drop the task.
    CancelTask {
        /// The actor incarnation whose task is no longer needed.
        id: TaskId,
    },
}

universe_debug! {
    impl for DeadLetter<U> => |s, f| f
        .debug_struct("DeadLetter")
        .field("source", &s.source)
        .field("target", &s.target)
        .field("target_id", &s.target_id)
        .field("event", &s.event)
        .field("reason", &s.reason)
        .finish();
    impl for Inspection<U> => |s, f| match s {
        Inspection::Actor { address, parent, id, src, snapshot } => f
            .debug_struct("Actor")
            .field("address", address)
            .field("parent", parent)
            .field("id", id)
            .field("src", src)
            .field("snapshot", snapshot)
            .finish(),
        Inspection::Transition {
            actor,
            source,
            event,
            at,
            restored,
            transitions,
            actions,
            sent,
            snapshot,
        } => f
            .debug_struct("Transition")
            .field("actor", actor)
            .field("source", source)
            .field("event", event)
            .field("at", at)
            .field("restored", restored)
            .field("transitions", transitions)
            .field("actions", actions)
            .field("sent", sent)
            .field("snapshot", snapshot)
            .finish(),
    };
    impl for Notice<U> => |s, f| match s {
        Notice::Inspection(i) => f.debug_tuple("Inspection").field(i).finish(),
        Notice::Effect { actor, effect } => f
            .debug_struct("Effect")
            .field("actor", actor)
            .field("effect", effect)
            .finish(),
        Notice::Emit { actor, event } => f
            .debug_struct("Emit")
            .field("actor", actor)
            .field("event", event)
            .finish(),
        Notice::DeadLetter(d) => f.debug_tuple("DeadLetter").field(d).finish(),
        Notice::Remote { source, address, event } => f
            .debug_struct("Remote")
            .field("source", source)
            .field("address", address)
            .field("event", event)
            .finish(),
        Notice::Task { id, .. } => f.debug_struct("Task").field("id", id).finish_non_exhaustive(),
        Notice::CancelTask { id } => f.debug_struct("CancelTask").field("id", id).finish(),
    };
}

/// Names one incarnation of an actor, so a late result does not settle an
/// actor started later at the same address.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId {
    /// The actor.
    pub actor: Address,
    incarnation: u64,
}

/// An error of the reducer itself.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SystemError {
    /// More than `max_steps` deliveries in one call: an unbounded message
    /// chain. The system is left as it was at the limit.
    MaxSteps,
    /// No actor at this address.
    UnknownActor(Address),
}

impl core::fmt::Display for SystemError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SystemError::MaxSteps => f.write_str("too many deliveries in one system transition"),
            SystemError::UnknownActor(a) => write!(f, "no actor at {a}"),
        }
    }
}

impl core::error::Error for SystemError {}

pub(crate) struct Cell<U: Universe> {
    id: ActorId,
    parent: Option<Address>,
    incarnation: u64,
    sync_snapshot: bool,
    started: bool,
    terminated: bool,
    pending_tasks: u32,
    pub(crate) logic: Box<dyn Logic<U>>,
    held: Option<(Vec<Command<U>>, Report<U>)>,
    /// A remote child: its address as the other runtime knows it, and that
    /// runtime's incarnation token.
    pub(crate) remote: Option<(Arc<str>, Option<Arc<str>>)>,
}

impl<U: Universe> Cell<U> {
    fn active(&self) -> bool {
        self.logic.status() == Status::Active
    }
}

struct Message<U: Universe> {
    source: Option<Address>,
    target: Address,
    incarnation: u64,
    delivery: Delivery<U>,
}

/// A pending timer of an actor, in the system's time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemTimer {
    /// The actor.
    pub actor: Address,
    /// Its key in the actor.
    pub key: TimerKey,
    /// When it is due.
    pub due: Duration,
    pub(crate) incarnation: u64,
    seq: u64,
}

/// A deterministic actor system: every actor's state, the registry, one
/// FIFO message queue for the whole system, and the timers in system time
/// (design §8, D18).
///
/// Each actor processes one delivery at a time and its macrostep completes,
/// and is published, before the next message is delivered. Messages are
/// delivered in the order they were sent. Every call settles the queue
/// before it returns. Nothing here sleeps or spawns threads: the host owns
/// the clock ([`advance`](Self::advance)) and the outside work of async
/// actors ([`settle`](Self::settle)).
pub struct System<U: Universe> {
    now: Duration,
    root: Address,
    cells: BTreeMap<Address, Cell<U>>,
    registry: Vec<(Arc<str>, Address)>,
    queue: VecDeque<Message<U>>,
    timers: Vec<SystemTimer>,
    incarnations: u64,
    seq: u64,
    notices: Vec<Notice<U>>,
    max_steps: u32,
    steps: u32,
}

impl<U: Universe> System<U> {
    /// Create a system at time `now` with the root actor `id`, run its
    /// initial transition, start it and settle the queue.
    pub fn new(id: &str, root: Box<dyn Logic<U>>, now: Duration) -> Result<Self, SystemError> {
        let mut sys = Self::empty(Address::root(id), now);
        sys.allocate(None, id.into(), None, root, None, false);
        sys.start(&sys.root.clone());
        sys.settle_queue()?;
        Ok(sys)
    }

    fn empty(root: Address, now: Duration) -> Self {
        System {
            now,
            root,
            cells: BTreeMap::new(),
            registry: Vec::new(),
            queue: VecDeque::new(),
            timers: Vec::new(),
            incarnations: 0,
            seq: 0,
            notices: Vec::new(),
            max_steps: 10_000,
            steps: 0,
        }
    }

    /// Change the bound on deliveries per call (default 10,000).
    pub fn with_max_steps(mut self, max: u32) -> Self {
        self.max_steps = max;
        self
    }

    /// The root's address.
    pub fn root(&self) -> &Address {
        &self.root
    }

    /// The system's time.
    pub fn now(&self) -> Duration {
        self.now
    }

    /// The pending timers, in scheduling order.
    pub fn timers(&self) -> &[SystemTimer] {
        &self.timers
    }

    /// The earliest pending deadline.
    pub fn next_deadline(&self) -> Option<Duration> {
        self.timers.iter().map(|t| t.due).min()
    }

    /// The due time of an actor's timer.
    pub fn timer_due(&self, actor: &Address, key: &TimerKey) -> Option<Duration> {
        let inc = self.cells.get(actor)?.incarnation;
        self.timers
            .iter()
            .find(|t| &t.actor == actor && t.incarnation == inc && &t.key == key)
            .map(|t| t.due)
    }

    /// The logic of the actor at `address`, running or not.
    pub fn actor(&self, address: &Address) -> Option<&dyn Logic<U>> {
        self.cells.get(address).map(|c| &*c.logic)
    }

    /// The status of the actor at `address`.
    pub fn status(&self, address: &Address) -> Option<Status> {
        self.cells.get(address).map(|c| c.logic.status())
    }

    /// Every actor's address, sorted.
    pub fn addresses(&self) -> impl Iterator<Item = &Address> {
        self.cells.keys()
    }

    /// The actor registered under `key`.
    pub fn registered(&self, key: &str) -> Option<&Address> {
        self.registry
            .iter()
            .find(|(k, _)| &**k == key)
            .map(|e| &e.1)
    }

    /// Take the notices produced since the last call, in order.
    pub fn drain(&mut self) -> alloc::vec::Drain<'_, Notice<U>> {
        self.notices.drain(..)
    }

    /// Send `event` from outside to the actor at `to`, and settle. An actor
    /// that is not running rejects it (a [`DeadLetter`]).
    pub fn send(&mut self, to: &Address, event: U::Event) -> Result<(), SystemError> {
        self.deliver(None, to, Delivery::Event(event))
    }

    /// Settle a pending async actor with the result of its outside work.
    /// The actor delivers it to itself, as v6 does. Settling an actor that
    /// is not pending, or does not exist, does nothing.
    pub fn settle(&mut self, to: &Address, result: Settlement<U>) -> Result<(), SystemError> {
        if !self.cells.contains_key(to) {
            return Ok(());
        }
        self.deliver(Some(to.clone()), to, Delivery::Settle(result))
    }

    /// Settle the actor incarnation that started a [`Notice::Task`] with the
    /// task's result. Nothing happens when that incarnation is no longer
    /// pending.
    pub fn settle_task(&mut self, id: &TaskId, result: Settlement<U>) -> Result<(), SystemError> {
        let Some(cell) = self.cells.get_mut(&id.actor) else {
            return Ok(());
        };
        if cell.incarnation != id.incarnation {
            return Ok(());
        }
        cell.pending_tasks = cell.pending_tasks.saturating_sub(1);
        self.deliver(Some(id.actor.clone()), &id.actor, Delivery::Settle(result))
    }

    fn deliver(
        &mut self,
        source: Option<Address>,
        to: &Address,
        delivery: Delivery<U>,
    ) -> Result<(), SystemError> {
        self.steps = 0;
        let cell = self
            .cells
            .get(to)
            .ok_or_else(|| SystemError::UnknownActor(to.clone()))?;
        let inc = cell.incarnation;
        self.enqueue(source, to.clone(), inc, delivery);
        self.settle_queue()
    }

    /// Stop the root actor (and with it every actor), and settle.
    pub fn stop(&mut self) -> Result<(), SystemError> {
        self.steps = 0;
        let root = self.root.clone();
        self.stop_actor(&root);
        self.settle_queue()
    }

    /// Move the clock to `now`, delivering every timer due by then in order
    /// of due time (ties in scheduling order), one at a time, settling the
    /// queue after each (v6 `advanceSystemTime`).
    pub fn advance(&mut self, now: Duration) -> Result<(), SystemError> {
        self.steps = 0;
        self.settle_queue()?;
        while let Some(i) = (0..self.timers.len())
            .filter(|&i| self.timers[i].due <= now)
            .min_by_key(|&i| (self.timers[i].due, self.timers[i].seq))
        {
            let t = self.timers.remove(i);
            self.now = self.now.max(t.due);
            let pending = self.cells.get(&t.actor).is_some_and(|c| {
                c.incarnation == t.incarnation && c.active() && c.logic.has_timer(&t.key)
            });
            if pending {
                self.enqueue(
                    Some(t.actor.clone()),
                    t.actor,
                    t.incarnation,
                    Delivery::Timer(t.key),
                );
                self.settle_queue()?;
            }
        }
        self.now = self.now.max(now);
        Ok(())
    }

    /// The persisted snapshot of the root actor, its children embedded
    /// recursively (design §7). Timers are persisted with their deadlines
    /// in system time, so a system restored at the same time keeps them
    /// (D19).
    pub fn persist(&self) -> Result<U::Persisted, PersistError> {
        let cx = PersistCx {
            system: self,
            address: &self.root,
        };
        self.cells[&self.root].logic.persist(&cx)
    }

    /// A system restored at time `now` from a tree of restored actors, the
    /// root's id `id` (design §7). Each actor gets its timers with their
    /// remaining delays; machines publish a restored macrostep when they
    /// start, and other logic starts over, as in v6 (NOTES #15). The root
    /// starts and the queue settles at once.
    pub fn restore_from(
        id: &str,
        root: RestoredActor<U>,
        now: Duration,
    ) -> Result<Self, SystemError> {
        let mut sys = Self::empty(Address::root(id), now);
        sys.place(None, id.into(), None, None, false, root);
        let root = sys.root.clone();
        sys.start(&root);
        sys.settle_queue()?;
        Ok(sys)
    }

    /// Allocate a restored actor and its children, parents first.
    fn place(
        &mut self,
        parent: Option<Address>,
        id: ActorId,
        src: Option<Arc<str>>,
        registry_key: Option<Arc<str>>,
        sync_snapshot: bool,
        actor: RestoredActor<U>,
    ) {
        let addr = match &parent {
            Some(p) => p.child(id.as_str()),
            None => Address::root(id.as_str()),
        };
        // The timers are in place before the actor's initial (restored)
        // macrostep, under the incarnation it is about to get.
        let inc = self.incarnations + 1;
        for (key, remaining) in actor.timers {
            self.seq += 1;
            self.timers.push(SystemTimer {
                actor: addr.clone(),
                key,
                due: self.now + remaining,
                incarnation: inc,
                seq: self.seq,
            });
        }
        self.allocate(parent, id, src, actor.logic, registry_key, sync_snapshot);
        if !self.cells[&addr].active() {
            self.cells.get_mut(&addr).unwrap().terminated = true;
        }
        for c in actor.children {
            match c.actor {
                RestoredChildActor::Local(a) => self.place(
                    Some(addr.clone()),
                    c.id,
                    c.src,
                    c.registry_key,
                    c.sync_snapshot,
                    a,
                ),
                RestoredChildActor::Remote {
                    address,
                    incarnation,
                    snapshot,
                } => {
                    let child = addr.child(c.id.as_str());
                    self.incarnations += 1;
                    if let Some(key) = &c.registry_key {
                        self.registry.retain(|(k, _)| k != key);
                        self.registry.push((key.clone(), child.clone()));
                    }
                    self.cells.insert(
                        child,
                        Cell {
                            id: c.id,
                            parent: Some(addr.clone()),
                            incarnation: self.incarnations,
                            sync_snapshot: c.sync_snapshot,
                            started: true,
                            terminated: false,
                            pending_tasks: 0,
                            logic: Box::new(RemoteActor {
                                snapshot,
                                status: Status::Active,
                            }),
                            held: None,
                            remote: Some((address, incarnation)),
                        },
                    );
                }
            }
        }
    }

    pub(crate) fn cell(&self, address: &Address) -> Option<&Cell<U>> {
        self.cells.get(address)
    }

    fn enqueue(
        &mut self,
        source: Option<Address>,
        target: Address,
        incarnation: u64,
        delivery: Delivery<U>,
    ) {
        self.queue.push_back(Message {
            source,
            target,
            incarnation,
            delivery,
        });
    }

    fn settle_queue(&mut self) -> Result<(), SystemError> {
        while let Some(m) = self.queue.pop_front() {
            self.steps += 1;
            if self.steps > self.max_steps {
                return Err(SystemError::MaxSteps);
            }
            self.process(m);
        }
        Ok(())
    }

    /// Run one call of the logic at `addr` with a fresh context.
    fn run_logic(
        &mut self,
        addr: &Address,
        f: impl FnOnce(&mut dyn Logic<U>, &mut Cx<'_, U>),
    ) -> (Vec<Command<U>>, Report<U>) {
        let cell = self.cells.get_mut(addr).expect("a live actor");
        let mut cx = Cx::new(
            addr,
            self.now,
            cell.parent.is_some(),
            &self.registry,
            &self.timers,
            cell.incarnation,
        );
        f(&mut *cell.logic, &mut cx);
        (cx.commands, cx.report)
    }

    fn process(&mut self, m: Message<U>) {
        let cell = self.cells.get(&m.target);
        let live = cell.is_some_and(|c| c.incarnation == m.incarnation && c.active());
        if !live {
            let target_id = cell.map(|c| c.id.clone());
            if matches!(
                m.delivery,
                Delivery::Event(_)
                    | Delivery::Done { .. }
                    | Delivery::Error { .. }
                    | Delivery::Snapshot { .. }
            ) {
                self.notices.push(Notice::DeadLetter(DeadLetter {
                    source: m.source,
                    target: Some(m.target),
                    target_id,
                    event: m.delivery,
                    reason: DeadLetterReason::Stopped,
                }));
            }
            return;
        }
        if let Some((address, _)) = &self.cells[&m.target].remote {
            if let Delivery::Event(event) = m.delivery {
                self.notices.push(Notice::Remote {
                    source: m.source,
                    address: address.clone(),
                    event,
                });
            }
            return;
        }
        let addr = m.target;
        let delivery = m.delivery.clone();
        let (commands, report) = self.run_logic(&addr, |l, cx| l.receive(delivery, cx));
        self.finish(&addr, m.source, m.delivery, report, commands);
    }

    /// After a macrostep of `addr`: add the notification to its parent (its
    /// snapshot, or its completion) to the report, publish it, carry out the
    /// commands, then send the notification.
    fn finish(
        &mut self,
        addr: &Address,
        source: Option<Address>,
        event: Delivery<U>,
        mut report: Report<U>,
        commands: Vec<Command<U>>,
    ) {
        let cell = &self.cells[addr];
        let status = cell.logic.status();
        let terminating = matches!(status, Status::Done | Status::Error) && !cell.terminated;
        let note = if terminating {
            match status {
                Status::Done => Some(Delivery::Done {
                    id: cell.id.clone(),
                    output: cell.logic.output(),
                }),
                _ => cell.logic.error().map(|error| Delivery::Error {
                    id: cell.id.clone(),
                    error,
                }),
            }
        } else if status == Status::Active && cell.sync_snapshot && cell.started && report.publish {
            Some(Delivery::Snapshot {
                id: cell.id.clone(),
                snapshot: cell.logic.snapshot(),
            })
        } else {
            None
        };
        let parent = cell.parent.clone();
        let note = note.filter(|_| parent.is_some());
        if let Some(n) = &note {
            report.sent.push(Sent {
                to: Target::Parent,
                delivery: n.clone(),
                delay: None,
            });
        }
        self.publish(addr, source, event, report);
        self.execute(addr, commands);
        if terminating {
            let cell = self.cells.get_mut(addr).unwrap();
            cell.terminated = true;
            let inc = cell.incarnation;
            self.timers
                .retain(|t| !(&t.actor == addr && t.incarnation == inc));
            self.registry.retain(|(_, a)| a != addr);
        }
        if let Some(cell) = self.cells.get_mut(addr)
            && !cell.active()
            && cell.pending_tasks > 0
        {
            let inc = cell.incarnation;
            cell.pending_tasks = 0;
            self.notices.push(Notice::CancelTask {
                id: TaskId {
                    actor: addr.clone(),
                    incarnation: inc,
                },
            });
        }
        if let (Some(n), Some(p)) = (note, parent)
            && let Some(pinc) = self.cells.get(&p).map(|c| c.incarnation)
        {
            self.enqueue(Some(addr.clone()), p, pinc, n);
        }
    }

    fn publish(
        &mut self,
        addr: &Address,
        source: Option<Address>,
        event: Delivery<U>,
        report: Report<U>,
    ) {
        if !report.publish {
            return;
        }
        let sent = report
            .sent
            .into_iter()
            .map(|s| Sent {
                to: self.resolve(addr, &s.to),
                delivery: s.delivery,
                delay: s.delay,
            })
            .collect();
        let snapshot = self.cells[addr].logic.snapshot();
        self.notices
            .push(Notice::Inspection(Inspection::Transition {
                actor: addr.clone(),
                source,
                event,
                at: self.now,
                restored: report.restored,
                transitions: report.transitions,
                actions: report.actions,
                sent,
                snapshot,
            }));
    }

    /// The address of a target of `addr`, if it exists now.
    pub(crate) fn resolve(&self, addr: &Address, to: &Target) -> Option<Address> {
        match to {
            Target::Child(id) => Some(addr.child(id.as_str())),
            Target::Parent => self.cells.get(addr)?.parent.clone(),
            Target::Myself => Some(addr.clone()),
            Target::System(key) => self.registered(key).cloned(),
        }
    }

    fn execute(&mut self, addr: &Address, commands: Vec<Command<U>>) {
        for c in commands {
            match c {
                Command::Send { to, event } => self.send_from(addr, to, event),
                Command::Myself(d) => {
                    let inc = self.cells[addr].incarnation;
                    self.enqueue(Some(addr.clone()), addr.clone(), inc, d);
                }
                Command::DeadLetter { to, event } => {
                    let target_id = match &to {
                        Target::Child(id) => Some(id.clone()),
                        _ => None,
                    };
                    self.notices.push(Notice::DeadLetter(DeadLetter {
                        source: Some(addr.clone()),
                        target: None,
                        target_id,
                        event: Delivery::Event(event),
                        reason: DeadLetterReason::MissingTarget,
                    }));
                }
                Command::Spawn(s) => {
                    self.allocate(
                        Some(addr.clone()),
                        s.id,
                        Some(s.src),
                        s.logic,
                        s.registry_key,
                        s.sync_snapshot,
                    );
                }
                Command::Start(id) => self.start(&addr.child(id.as_str())),
                Command::Stop(id) => self.stop_actor(&addr.child(id.as_str())),
                Command::Schedule { key, delay } => {
                    let inc = self.cells[addr].incarnation;
                    self.timers
                        .retain(|t| !(&t.actor == addr && t.incarnation == inc && t.key == key));
                    self.seq += 1;
                    self.timers.push(SystemTimer {
                        actor: addr.clone(),
                        key,
                        due: self.now + delay,
                        incarnation: inc,
                        seq: self.seq,
                    });
                }
                Command::Cancel(key) => {
                    let inc = self.cells[addr].incarnation;
                    self.timers
                        .retain(|t| !(&t.actor == addr && t.incarnation == inc && t.key == key));
                }
                Command::Effect(effect) => self.notices.push(Notice::Effect {
                    actor: addr.clone(),
                    effect,
                }),
                Command::Emit(event) => self.notices.push(Notice::Emit {
                    actor: addr.clone(),
                    event,
                }),
                Command::Task(task) => {
                    let cell = self.cells.get_mut(addr).expect("a live actor");
                    cell.pending_tasks += 1;
                    let id = TaskId {
                        actor: addr.clone(),
                        incarnation: cell.incarnation,
                    };
                    self.notices.push(Notice::Task { id, task });
                }
            }
        }
    }

    fn send_from(&mut self, addr: &Address, to: Target, event: U::Event) {
        let target = self.resolve(addr, &to);
        let live = target
            .as_ref()
            .and_then(|t| self.cells.get(t))
            .map(|c| c.incarnation);
        match (target, live) {
            (Some(t), Some(inc)) => {
                self.enqueue(Some(addr.clone()), t, inc, Delivery::Event(event))
            }
            (target, _) => {
                let target_id = match &to {
                    Target::Child(id) => Some(id.clone()),
                    _ => None,
                };
                self.notices.push(Notice::DeadLetter(DeadLetter {
                    source: Some(addr.clone()),
                    target,
                    target_id,
                    event: Delivery::Event(event),
                    reason: DeadLetterReason::MissingTarget,
                }));
            }
        }
    }

    /// Create an actor and compute its initial state (v6 `allocate`). Its
    /// commands wait for [`start`](Self::start).
    fn allocate(
        &mut self,
        parent: Option<Address>,
        id: ActorId,
        src: Option<Arc<str>>,
        logic: Box<dyn Logic<U>>,
        registry_key: Option<Arc<str>>,
        sync_snapshot: bool,
    ) {
        let addr = match &parent {
            Some(p) => p.child(id.as_str()),
            None => Address::root(id.as_str()),
        };
        self.incarnations += 1;
        if let Some(key) = &registry_key {
            self.registry.retain(|(k, _)| k != key);
            self.registry.push((key.clone(), addr.clone()));
        }
        if let Some(old) = self.cells.insert(
            addr.clone(),
            Cell {
                id: id.clone(),
                parent: parent.clone(),
                incarnation: self.incarnations,
                sync_snapshot,
                started: false,
                terminated: false,
                pending_tasks: 0,
                logic,
                held: None,
                remote: None,
            },
        ) && old.pending_tasks > 0
        {
            self.notices.push(Notice::CancelTask {
                id: TaskId {
                    actor: addr.clone(),
                    incarnation: old.incarnation,
                },
            });
        }
        let (commands, report) = self.run_logic(&addr, |l, cx| l.init(cx));
        let cell = self.cells.get_mut(&addr).unwrap();
        cell.held = Some((commands, report));
        let snapshot = cell.logic.snapshot();
        self.notices.push(Notice::Inspection(Inspection::Actor {
            address: addr,
            parent,
            id,
            src,
            snapshot,
        }));
    }

    /// Start an actor: run its start work, publish its initial macrostep
    /// (with what the start work did), then run the commands of its
    /// initial transition and of its start work.
    fn start(&mut self, addr: &Address) {
        let Some(cell) = self.cells.get_mut(addr) else {
            return;
        };
        if cell.started || cell.logic.status() == Status::Stopped {
            return;
        }
        cell.started = true;
        let source = cell.parent.clone();
        let (mut commands, mut report) = cell.held.take().unwrap_or_default();
        let (more, extra) = self.run_logic(addr, |l, cx| l.start(cx));
        commands.extend(more);
        report.publish |= extra.publish;
        report.actions.extend(extra.actions);
        report.sent.extend(extra.sent);
        self.finish(addr, source, Delivery::Init, report, commands);
    }

    /// Stop an actor at once (v6 `stop`): it processes `xstate.stop`, its
    /// timers are cancelled, it leaves the registry, and messages queued
    /// for it are dropped.
    fn stop_actor(&mut self, addr: &Address) {
        let Some(cell) = self.cells.get(addr) else {
            return;
        };
        if !cell.active() {
            return;
        }
        let inc = cell.incarnation;
        if cell.started {
            let (commands, report) = self.run_logic(addr, |l, cx| l.receive(Delivery::Stop, cx));
            self.publish(addr, None, Delivery::Stop, report);
            self.execute(addr, commands);
        } else {
            let cell = self.cells.get_mut(addr).unwrap();
            cell.logic.discard();
            cell.held = None;
        }
        if let Some(cell) = self.cells.get_mut(addr)
            && cell.incarnation == inc
            && cell.pending_tasks > 0
        {
            cell.pending_tasks = 0;
            self.notices.push(Notice::CancelTask {
                id: TaskId {
                    actor: addr.clone(),
                    incarnation: inc,
                },
            });
        }
        self.timers
            .retain(|t| !(&t.actor == addr && t.incarnation == inc));
        self.registry.retain(|(_, a)| a != addr);
        // Events still queued for it are rejected (v6 drops them silently).
        let (dropped, kept) = core::mem::take(&mut self.queue)
            .into_iter()
            .partition::<VecDeque<_>, _>(|m| &m.target == addr && m.incarnation == inc);
        self.queue = kept;
        let id = self.cells[addr].id.clone();
        for m in dropped {
            if let Delivery::Event(_) = m.delivery {
                self.notices.push(Notice::DeadLetter(DeadLetter {
                    source: m.source,
                    target: Some(addr.clone()),
                    target_id: Some(id.clone()),
                    event: m.delivery,
                    reason: DeadLetterReason::Stopped,
                }));
            }
        }
    }
}
