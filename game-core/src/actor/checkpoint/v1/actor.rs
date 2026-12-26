use std::time::Duration;

use game_engine::actor::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(remote = "MovementIntent")]
enum Movement {
    Idle,
    Run,
    Fly,
    Swim,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AbilityPhase")]
enum Phase {
    Preparing,
    Executing,
    Recovering,
}

#[derive(Serialize, Deserialize)]
struct NextPhase(#[serde(with = "Phase")] AbilityPhase);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Action {
    ability: u32,
    instance: u64,
    #[serde(with = "Phase")]
    phase: AbilityPhase,
}

impl From<ActionIntent> for Action {
    fn from(a: ActionIntent) -> Self {
        Self {
            ability: a.ability.index() as u32,
            instance: a.instance.raw(),
            phase: a.phase,
        }
    }
}

impl From<Action> for ActionIntent {
    fn from(a: Action) -> Self {
        Self {
            ability: AbilityId::from_raw(a.ability),
            instance: ActionInstanceId::from_raw(a.instance),
            phase: a.phase,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Effect {
    Movement(#[serde(with = "Movement")] MovementIntent),
    ActionStarted(Action),
    ActionPhaseChanged(Action),
    ActionExecuted(Action),
    ActionStopped(Action),
    Signal(u64),
}

impl From<ActorEffect> for Effect {
    fn from(e: ActorEffect) -> Self {
        match e {
            ActorEffect::Movement(v) => Self::Movement(v),
            ActorEffect::ActionStarted(v) => Self::ActionStarted(v.into()),
            ActorEffect::ActionPhaseChanged(v) => Self::ActionPhaseChanged(v.into()),
            ActorEffect::ActionExecuted(v) => Self::ActionExecuted(v.into()),
            ActorEffect::ActionStopped(v) => Self::ActionStopped(v.into()),
            ActorEffect::Signal(v) => Self::Signal(v),
        }
    }
}

impl From<Effect> for ActorEffect {
    fn from(e: Effect) -> Self {
        match e {
            Effect::Movement(v) => Self::Movement(v),
            Effect::ActionStarted(v) => Self::ActionStarted(v.into()),
            Effect::ActionPhaseChanged(v) => Self::ActionPhaseChanged(v.into()),
            Effect::ActionExecuted(v) => Self::ActionExecuted(v.into()),
            Effect::ActionStopped(v) => Self::ActionStopped(v.into()),
            Effect::Signal(v) => Self::Signal(v),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Event {
    Move,
    Stop,
    Fly,
    Land,
    Swim,
    LeaveWater,
    RequestAbility(u32),
    CancelAbility,
    Die,
    Revive,
    Custom { id: u32, payload: u64 },
}

impl From<ActorEvent> for Event {
    fn from(e: ActorEvent) -> Self {
        match e {
            ActorEvent::Move => Self::Move,
            ActorEvent::Stop => Self::Stop,
            ActorEvent::Fly => Self::Fly,
            ActorEvent::Land => Self::Land,
            ActorEvent::Swim => Self::Swim,
            ActorEvent::LeaveWater => Self::LeaveWater,
            ActorEvent::RequestAbility(id) => Self::RequestAbility(id.index() as u32),
            ActorEvent::CancelAbility => Self::CancelAbility,
            ActorEvent::Die => Self::Die,
            ActorEvent::Revive => Self::Revive,
            ActorEvent::Custom { id, payload } => Self::Custom {
                id: id.index() as u32,
                payload,
            },
        }
    }
}

impl From<Event> for ActorEvent {
    fn from(e: Event) -> Self {
        match e {
            Event::Move => Self::Move,
            Event::Stop => Self::Stop,
            Event::Fly => Self::Fly,
            Event::Land => Self::Land,
            Event::Swim => Self::Swim,
            Event::LeaveWater => Self::LeaveWater,
            Event::RequestAbility(id) => Self::RequestAbility(AbilityId::from_raw(id)),
            Event::CancelAbility => Self::CancelAbility,
            Event::Die => Self::Die,
            Event::Revive => Self::Revive,
            Event::Custom { id, payload } => Self::Custom {
                id: EventId::from_raw(id),
                payload,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Key {
    Id(String),
    Seq(u32),
    Builtin(u32),
}

impl From<TimerKey> for Key {
    fn from(k: TimerKey) -> Self {
        match k {
            TimerKey::Id(name) => Self::Id(name.as_str().to_owned()),
            TimerKey::Seq(seq) => Self::Seq(seq),
            TimerKey::Builtin(id) => Self::Builtin(id.0),
        }
    }
}

impl From<Key> for TimerKey {
    fn from(k: Key) -> Self {
        match k {
            Key::Id(name) => Self::Id(name.into()),
            Key::Seq(seq) => Self::Seq(seq),
            Key::Builtin(id) => Self::Builtin(TimerId(id)),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Deadline {
    Builtin(u32),
    Raise(Event),
    AbilityPhase(u64, Option<NextPhase>),
}

impl From<ActorTimerEvent> for Deadline {
    fn from(event: ActorTimerEvent) -> Self {
        match event {
            ActorTimerEvent::Builtin(id) => Self::Builtin(id.0),
            ActorTimerEvent::Raise(e) => Self::Raise(e.into()),
            ActorTimerEvent::AbilityPhase { instance, next } => {
                Self::AbilityPhase(instance.raw(), next.map(NextPhase))
            }
        }
    }
}

impl From<Deadline> for ActorTimerEvent {
    fn from(event: Deadline) -> Self {
        match event {
            Deadline::Builtin(id) => Self::Builtin(TimerId(id)),
            Deadline::Raise(e) => Self::Raise(e.into()),
            Deadline::AbilityPhase(instance, next) => Self::AbilityPhase {
                instance: ActionInstanceId::from_raw(instance),
                next: next.map(|p| p.0),
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    grant_states: Vec<u32>,
    block_states: Vec<u32>,
    grant_capabilities: Vec<u32>,
    block_capabilities: Vec<u32>,
    speed_bits: u32,
    movement_locked: bool,
}

impl From<PermissionSource> for Source {
    fn from(s: PermissionSource) -> Self {
        let state = |id: StateKey| id.index() as u32;
        let capability = |id: CapabilityId| id.index() as u32;
        Self {
            grant_states: s.grant_states.into_iter().map(state).collect(),
            block_states: s.block_states.into_iter().map(state).collect(),
            grant_capabilities: s.grant_capabilities.into_iter().map(capability).collect(),
            block_capabilities: s.block_capabilities.into_iter().map(capability).collect(),
            speed_bits: s.modifiers.speed_multiplier.to_bits(),
            movement_locked: s.modifiers.movement_locked,
        }
    }
}

impl From<Source> for PermissionSource {
    fn from(s: Source) -> Self {
        let capability = CapabilityId::from_raw;
        Self {
            grant_states: s.grant_states.into_iter().map(StateKey::from_raw).collect(),
            block_states: s.block_states.into_iter().map(StateKey::from_raw).collect(),
            grant_capabilities: s.grant_capabilities.into_iter().map(capability).collect(),
            block_capabilities: s.block_capabilities.into_iter().map(capability).collect(),
            modifiers: MovementModifiers {
                speed_multiplier: f32::from_bits(s.speed_bits),
                movement_locked: s.movement_locked,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Actor {
    archetype: u32,
    spawn_tick: u64,
    config: Vec<u32>,
    #[serde(with = "Movement")]
    movement: MovementIntent,
    action: Option<Action>,
    last_action: u64,
    timers: Vec<(Key, Duration, Deadline)>,
    next_seq: u32,
    permissions: Vec<(u64, Source)>,
}

impl From<ActorParts> for Actor {
    fn from(a: ActorParts) -> Self {
        let m = a.machine;
        Self {
            archetype: a.archetype.index() as u32,
            spawn_tick: a.spawn_tick,
            config: m.config.into_iter().map(|id| id.index() as u32).collect(),
            movement: m.context.intents.movement,
            action: m.context.intents.action.map(Into::into),
            last_action: m.context.last_action,
            timers: m
                .timers
                .into_iter()
                .map(|t| (t.key.into(), t.delay, t.event.into()))
                .collect(),
            next_seq: m.next_seq,
            permissions: a
                .permissions
                .sources
                .into_iter()
                .map(|p| (p.token.0, p.source.into()))
                .collect(),
        }
    }
}

impl From<Actor> for ActorParts {
    fn from(a: Actor) -> Self {
        let mut machine = ActorMachineParts::new();
        machine.config = a.config.into_iter().map(StateKey::from_raw).collect();
        machine.context = ActorContextParts {
            intents: ActorIntentsParts {
                movement: a.movement,
                action: a.action.map(Into::into),
            },
            last_action: a.last_action,
        };
        machine.timers = a
            .timers
            .into_iter()
            .map(|(key, delay, event)| ActorTimerParts {
                key: key.into(),
                delay,
                event: event.into(),
            })
            .collect();
        machine.next_seq = a.next_seq;
        let mut parts = Self::new(ArchetypeId::from_raw(a.archetype), machine);
        parts.spawn_tick = a.spawn_tick;
        parts.permissions.sources = a
            .permissions
            .into_iter()
            .map(|(id, source)| PermissionSourceParts::new(SourceToken(id), source.into()))
            .collect();
        parts
    }
}
