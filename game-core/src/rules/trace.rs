//! 权威世界的本地诊断。插入 `RuleTrace::new` 开启，移除资源即关闭。
//! 不参与存档、校验、网络复制或规则决策。每个伤害来源展示同一结算区间，
//! 不能据此把合并后的死亡归因于某一个操作。
use super::{
    is_authority,
    runtime::{Active, Stage},
    DamageEvent, EventDeath, RuleTick,
};
use crate::{
    gameplay::{death::PendingDespawn, GameplaySet},
    privacy::ExactHealth,
};
use bevy::prelude::*;
use game_engine::{
    actor::{ActorEvent, ActorInstance, ActorMessage, ActorRuntime, ActorSet},
    identity::StableEntityId,
    rules::{Action, Condition, Phase, Rule, Trigger},
};
use std::collections::{BTreeMap, VecDeque};

#[cfg(test)]
#[path = "trace_tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TraceSubject {
    Stable(u64),
    Local(Entity),
}

fn subject(entity: Entity, id: Option<&StableEntityId>) -> TraceSubject {
    id.map_or(TraceSubject::Local(entity), |id| TraceSubject::Stable(id.0))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TracePhase {
    Collect,
    PreCombat,
    Combat,
    Reaction,
    Cleanup,
}

#[derive(Clone, Debug, Default)]
pub struct TraceFilter {
    pub subject: Option<TraceSubject>,
    pub rule: Option<String>,
    pub phase: Option<TracePhase>,
}

impl TraceFilter {
    fn allows(&self, subject: TraceSubject, phase: TracePhase, rule: Option<&str>) -> bool {
        self.subject.is_none_or(|s| s == subject)
            && self.phase.is_none_or(|p| p == phase)
            && self.rule.as_deref().is_none_or(|r| Some(r) == rule)
    }

    pub fn matches(&self, entry: &TraceEntry) -> bool {
        self.allows(entry.subject, entry.phase, entry.rule.as_deref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceEntry {
    pub tick: u64,
    pub subject: TraceSubject,
    pub phase: TracePhase,
    /// 非规则输入或已被有界旁表淘汰的来源为 None。
    pub rule: Option<String>,
    pub event: TraceEvent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceEvent {
    Evaluation {
        condition: Condition,
        value: Option<i32>,
        trigger: Trigger,
        matched: bool,
        due: Option<u64>,
        next_due: Option<u64>,
        /// 已提交的操作下标、内容与对应消息流中的 ID；未触发时为 None。
        operation: Option<(usize, Action, usize)>,
    },
    Combat {
        message: usize,
        amount: i32,
        before: i32,
        after: Option<i32>,
    },
    DeathAccepted {
        delivery_due: Option<u64>,
    },
    ActorDieSent,
    Despawned,
}

#[derive(Clone, Copy)]
pub(super) struct Evaluation<'a> {
    pub tick: u64,
    pub subject: TraceSubject,
    pub rule: &'a Rule,
    pub value: Option<i32>,
    pub old: Option<Active>,
    pub next: Option<Active>,
}

/// 只保留最近的记录；各阶段临时旁表也分别受相同条数上限约束。
#[derive(Resource)]
pub struct RuleTrace {
    limit: usize,
    filter: TraceFilter,
    entries: VecDeque<TraceEntry>,
    sources: BTreeMap<usize, String>,
    combat: VecDeque<(Entity, TraceEntry)>,
    pending: VecDeque<(Entity, TraceSubject)>,
}

impl RuleTrace {
    pub const MAX_ENTRIES: usize = 65_536;

    pub fn new(limit: usize, filter: TraceFilter) -> Self {
        Self {
            limit: limit.min(Self::MAX_ENTRIES),
            filter,
            entries: VecDeque::new(),
            sources: BTreeMap::new(),
            combat: VecDeque::new(),
            pending: VecDeque::new(),
        }
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &TraceEntry> + ExactSizeIterator {
        self.entries.iter()
    }

    fn push(&mut self, entry: TraceEntry) {
        if self.filter.matches(&entry) {
            append(&mut self.entries, self.limit, entry);
        }
    }

    pub(super) fn record(&mut self, sample: Evaluation, command: Option<(usize, usize)>) {
        let rule = sample.rule;
        let phase = match rule.phase {
            Phase::PreCombat => TracePhase::PreCombat,
            Phase::Reaction => TracePhase::Reaction,
        };
        let operation = command.map(|(i, message)| (i, rule.actions[i], message));
        if let Some((_, Action::Damage { .. }, message)) = operation {
            if self
                .filter
                .allows(sample.subject, TracePhase::Combat, Some(&rule.id))
            {
                self.sources.insert(message, rule.id.clone());
                if self.sources.len() > self.limit {
                    self.sources.pop_first();
                }
            }
        }
        if !self.filter.allows(sample.subject, phase, Some(&rule.id)) {
            return;
        }
        let due = |state| match state {
            Some(Active::Due(tick)) => Some(tick),
            _ => None,
        };
        self.push(TraceEntry {
            tick: sample.tick,
            subject: sample.subject,
            phase,
            rule: Some(rule.id.clone()),
            event: TraceEvent::Evaluation {
                condition: rule.when,
                value: sample.value,
                trigger: rule.trigger,
                matched: sample.next.is_some(),
                due: due(sample.old),
                next_due: due(sample.next),
                operation,
            },
        });
    }
}

fn append<T>(buffer: &mut VecDeque<T>, limit: usize, entry: T) {
    if limit == 0 {
        return;
    }
    if buffer.len() == limit {
        buffer.pop_front();
    }
    buffer.push_back(entry);
}

// 即使未开启，也推进独立消息游标，防止运行中开启时错记上一步的消息。
fn before_combat(
    trace: Option<ResMut<RuleTrace>>,
    tick: Res<RuleTick>,
    mut damage: MessageReader<DamageEvent>,
    targets: Query<(&ExactHealth, Option<&StableEntityId>), Without<PendingDespawn>>,
) {
    let Some(mut trace) = trace else {
        damage.clear();
        return;
    };
    let limit = trace.limit;
    for (event, message) in damage.read_with_id() {
        let Ok((hp, id)) = targets.get(event.entity) else {
            continue;
        };
        let entry = TraceEntry {
            tick: tick.0,
            subject: subject(event.entity, id),
            phase: TracePhase::Combat,
            rule: trace.sources.remove(&message.id),
            event: TraceEvent::Combat {
                message: message.id,
                amount: event.amount,
                before: hp.current,
                after: None,
            },
        };
        if trace.filter.matches(&entry) {
            append(&mut trace.combat, limit, (event.entity, entry));
        }
    }
    trace.sources.clear();
}

fn after_combat(mut trace: ResMut<RuleTrace>, targets: Query<&ExactHealth>) {
    while let Some((entity, mut entry)) = trace.combat.pop_front() {
        if let TraceEvent::Combat { after, .. } = &mut entry.event {
            *after = targets.get(entity).ok().map(|hp| hp.current);
        }
        trace.push(entry);
    }
}

fn actor_messages(
    trace: Option<ResMut<RuleTrace>>,
    tick: Res<RuleTick>,
    mut messages: MessageReader<ActorMessage>,
    dying: Query<Option<&StableEntityId>, With<PendingDespawn>>,
) {
    let Some(mut trace) = trace else {
        messages.clear();
        return;
    };
    for msg in messages.read() {
        if !matches!(msg.event, ActorEvent::Die) {
            continue;
        }
        if let Ok(id) = dying.get(msg.target) {
            trace.push(TraceEntry {
                tick: tick.0,
                subject: subject(msg.target, id),
                phase: TracePhase::Collect,
                rule: Some("core:death".into()),
                event: TraceEvent::ActorDieSent,
            });
        }
    }
}

#[allow(clippy::type_complexity)]
fn accepted(
    trace: Option<ResMut<RuleTrace>>,
    tick: Res<RuleTick>,
    mut deaths: MessageReader<EventDeath>,
    runtime: Option<Res<ActorRuntime>>,
    dying: Query<(Entity, Option<&StableEntityId>, Option<&ActorInstance>), With<PendingDespawn>>,
) {
    let Some(mut trace) = trace else {
        deaths.clear();
        return;
    };
    for event in deaths.read() {
        let Ok((entity, id, actor)) = dying.get(event.entity) else {
            continue;
        };
        let delivery_due = match (runtime.as_deref(), actor) {
            (Some(runtime), Some(actor)) if actor.fault().is_none() && !actor.is_dead(runtime) => {
                tick.0.checked_add(1)
            }
            _ => None,
        };
        trace.push(TraceEntry {
            tick: tick.0,
            subject: subject(entity, id),
            phase: TracePhase::Reaction,
            rule: Some("core:death".into()),
            event: TraceEvent::DeathAccepted { delivery_due },
        });
    }
    let limit = trace.limit;
    for (entity, id, _) in &dying {
        let key = subject(entity, id);
        if trace
            .filter
            .allows(key, TracePhase::Cleanup, Some("core:death"))
        {
            append(&mut trace.pending, limit, (entity, key));
        }
    }
}

fn cleanup(mut trace: ResMut<RuleTrace>, tick: Res<RuleTick>, alive: Query<()>) {
    while let Some((entity, key)) = trace.pending.pop_front() {
        if !alive.contains(entity) {
            trace.push(TraceEntry {
                tick: tick.0,
                subject: key,
                phase: TracePhase::Cleanup,
                rule: Some("core:death".into()),
                event: TraceEvent::Despawned,
            });
        }
    }
}

pub(super) fn install(app: &mut App) {
    app.add_systems(
        FixedUpdate,
        (
            actor_messages
                .after(ActorSet::Collect)
                .after(GameplaySet::Decision)
                .before(ActorSet::UpdateCapabilities)
                .before(GameplaySet::Motion),
            before_combat
                .after(Stage(Phase::PreCombat))
                .before(GameplaySet::Combat),
            after_combat
                .after(GameplaySet::Combat)
                .before(GameplaySet::Reaction)
                .run_if(resource_exists::<RuleTrace>),
            accepted
                .after(GameplaySet::Reaction)
                .before(GameplaySet::Cleanup),
            cleanup
                .after(GameplaySet::Cleanup)
                .run_if(resource_exists::<RuleTrace>),
        )
            .distributive_run_if(is_authority),
    );
}
