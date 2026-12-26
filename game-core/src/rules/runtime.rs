//! 每个阶段独立观察变更。分组只读快照，所有写入推迟到提交点。
use super::{is_authority, trace, Hunger, PreparedRules, RuleTrace, TraceSubject as Subject};
use crate::gameplay::{
    death::{DamageEvent, DeathDecision, DeathRequest, PendingDespawn},
    GameplaySet,
};
use crate::privacy::ExactHealth;
use bevy::prelude::*;
use game_engine::identity::StableEntityId;
use game_engine::rules::{Action, Attribute, Phase, Trigger};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};

#[cfg(test)]
#[path = "slot_tests.rs"]
mod slot_tests;

#[cfg(test)]
#[path = "budget_tests.rs"]
mod budget_tests;

pub(super) const MAX_COMMANDS: usize = 65_536;
pub(super) const MAX_CANDIDATES: usize = 1_048_576;
pub(super) const MAX_ACTIVE: usize = 262_144;

/// 每步规则命令预算。缺省为 [`MAX_COMMANDS`]，可在装配前显式注入更低值。
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleCommandBudget(pub usize);

impl Default for RuleCommandBudget {
    fn default() -> Self {
        Self(MAX_COMMANDS)
    }
}

/// 最后执行的固定步。发生故障时不能发布当前步。
#[derive(Resource, Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleTick(pub u64);

/// 首个错误锁住结算，候选世界必须丢弃或从完整检查点重建。
#[derive(Resource, Default, Debug)]
pub struct RuleFault(pub Option<String>);

/// 当前权威步的计数，不进入存档和逻辑校验。耗时由调用方包围固定步测量。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuleMetrics {
    pub tick: u64,
    /// 两阶段变更查询覆盖的行数（同一行可在不同查询中出现）。
    pub scanned: usize,
    /// 变更查询实际返回的行数，不含移除通知。
    pub changed: usize,
    /// 到期项，含同时被标脏的项。
    pub due: usize,
    /// 各阶段去重后的候选总数。
    pub candidates: usize,
    /// 预算检查前的操作数。
    pub commands: usize,
    /// 通过整阶段校验并实际发送的操作数。
    pub committed: usize,
    /// 本步单个阶段排队的最大候选数。
    pub peak_queue: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Active {
    Entered,
    Due(u64),
}

fn advance(
    old: Option<Active>,
    matches: bool,
    trigger: Trigger,
    now: u64,
) -> Result<(Option<Active>, bool), String> {
    use Active::*;
    if !matches {
        return Ok((None, false));
    }
    match (trigger, old) {
        (Trigger::OnEnter, None | Some(Entered)) => Ok((Some(Entered), old.is_none())),
        (Trigger::Interval { ticks }, None) => next_due(now, ticks, false),
        (Trigger::Interval { .. }, Some(Due(d))) if d > now => Ok((old, false)),
        (Trigger::Interval { ticks }, Some(Due(d))) if d == now => next_due(d, ticks, true),
        _ => Err(format!("invalid trigger state {old:?} at {now}")),
    }
}

fn next_due(now: u64, ticks: u32, fire: bool) -> Result<(Option<Active>, bool), String> {
    let due = now
        .checked_add(u64::from(ticks))
        .ok_or("rule timer overflow")?;
    Ok((Some(Active::Due(due)), fire))
}

#[derive(Resource, Default)]
pub(super) struct State {
    pub(super) active: BTreeMap<Entity, BTreeMap<usize, Active>>,
    timers: BTreeMap<(u64, usize), BTreeSet<Entity>>,
    count: usize,
    used: usize,
}

impl State {
    pub(super) fn set(&mut self, entity: Entity, index: usize, value: Option<Active>) {
        if let Some(entries) = self.active.get_mut(&entity) {
            if let Some(old) = entries.remove(&index) {
                self.count -= 1;
                if let Active::Due(d) = old {
                    Self::unschedule(&mut self.timers, d, index, entity);
                }
            }
            if entries.is_empty() {
                self.active.remove(&entity);
            }
        }
        if let Some(active) = value {
            self.count += 1;
            self.active.entry(entity).or_default().insert(index, active);
            if let Active::Due(d) = active {
                self.timers.entry((d, index)).or_default().insert(entity);
            }
        }
    }

    fn unschedule(
        timers: &mut BTreeMap<(u64, usize), BTreeSet<Entity>>,
        due: u64,
        index: usize,
        entity: Entity,
    ) {
        if let Some(bucket) = timers.get_mut(&(due, index)) {
            bucket.remove(&entity);
            if bucket.is_empty() {
                timers.remove(&(due, index));
            }
        }
    }

    fn cancel(&mut self, entity: Entity) {
        if let Some(entries) = self.active.remove(&entity) {
            self.count -= entries.len();
            for (index, active) in entries {
                if let Active::Due(d) = active {
                    Self::unschedule(&mut self.timers, d, index, entity);
                }
            }
        }
    }
}

#[derive(Resource)]
struct Layout {
    rules: PreparedRules,
    slots: BTreeMap<Phase, Vec<usize>>,
    routes: BTreeMap<Phase, Vec<(usize, usize)>>,
}

impl Layout {
    fn new(rules: PreparedRules) -> Self {
        let indices: BTreeMap<_, _> = rules
            .program
            .rules()
            .iter()
            .enumerate()
            .map(|(i, r)| (&r.id, i))
            .collect();
        let mut slots = BTreeMap::<_, Vec<_>>::new();
        let mut routes = BTreeMap::<_, Vec<_>>::new();
        for (slot, batch) in rules.plan.batches().iter().enumerate() {
            slots.entry(batch.phase).or_default().push(slot);
            for name in &batch.rules {
                routes
                    .entry(batch.phase)
                    .or_default()
                    .push((indices[name], slot));
            }
        }
        Self {
            rules,
            slots,
            routes,
        }
    }
}

struct Sample {
    entity: Entity,
    subject: Subject,
    index: usize,
    value: Option<i32>,
    old: Option<Active>,
}

struct Change {
    entity: Entity,
    subject: Subject,
    index: usize,
    value: Option<i32>,
    next: Option<Active>,
    fire: bool,
}

struct Publication {
    epoch: (u64, Phase),
    batch: u32,
    result: Result<Vec<Change>, String>,
}

#[derive(Default)]
struct Slot {
    inputs: Vec<Sample>,
    output: OnceLock<Publication>,
    duplicate: AtomicBool,
}

impl Slot {
    fn publish(&self, publication: Publication) {
        if self.output.set(publication).is_err() {
            // 求值系统仅写自己的槽；提交系统取得独占访问后统一拒绝整个阶段。
            self.duplicate.store(true, Ordering::Relaxed);
        }
    }

    fn take(&mut self, epoch: (u64, Phase), batch: u32) -> Result<Vec<Change>, String> {
        if *self.duplicate.get_mut() {
            return Err(format!("duplicate batch result {batch} at {epoch:?}"));
        }
        let output = self
            .output
            .take()
            .ok_or_else(|| format!("missing batch result {batch} at {epoch:?}"))?;
        if output.epoch != epoch || output.batch != batch {
            return Err(format!(
                "batch epoch mismatch: expected {batch} at {epoch:?}, got {} at {:?}",
                output.batch, output.epoch
            ));
        }
        output.result
    }
}

#[derive(Resource, Default)]
struct Frame {
    slots: Vec<Slot>,
    epoch: Option<(u64, Phase)>,
}

#[derive(Default, Resource)]
struct Bindings {
    entities: BTreeMap<u64, Entity>,
    ids: BTreeMap<Entity, u64>,
}

impl Bindings {
    fn check(&mut self, observer: &Observer, changed: &BTreeSet<Entity>) -> Result<(), String> {
        let strict = observer.role.as_deref() == Some(&super::SimulationRole::ServerAuthority);
        for &entity in changed {
            let Ok((_, _, id)) = observer.facts.get(entity) else {
                if let Some(old) = self.ids.remove(&entity) {
                    self.entities.remove(&old);
                }
                continue;
            };
            let Some(&StableEntityId(id)) = id else {
                if strict || self.ids.contains_key(&entity) {
                    return Err(format!("missing stable ID for {entity:?}"));
                }
                continue;
            };
            if id == 0
                || self.ids.insert(entity, id).is_some_and(|old| old != id)
                || self
                    .entities
                    .insert(id, entity)
                    .is_some_and(|old| old != entity)
            {
                return Err(format!("duplicate or rebound stable ID {id}"));
            }
        }
        Ok(())
    }
}

fn begin(
    mut tick: ResMut<RuleTick>,
    mut state: ResMut<State>,
    mut fault: ResMut<RuleFault>,
    mut metrics: ResMut<RuleMetrics>,
) {
    state.used = 0;
    match tick.0.checked_add(1) {
        Some(next) => tick.0 = next,
        None => fault.0 = Some("rule tick overflow".into()),
    }
    *metrics = RuleMetrics {
        tick: tick.0,
        ..default()
    };
}

type HealthChange = (
    With<ExactHealth>,
    Or<(
        Changed<ExactHealth>,
        Added<PendingDespawn>,
        Changed<StableEntityId>,
    )>,
);

type Facts = (
    &'static ExactHealth,
    Option<&'static Hunger>,
    Option<&'static StableEntityId>,
);

#[derive(bevy::ecs::system::SystemParam)]
struct Observer<'w, 's> {
    metrics: ResMut<'w, RuleMetrics>,
    health_rows: Query<'w, 's, (), With<ExactHealth>>,
    hunger_rows: Query<'w, 's, (), (With<ExactHealth>, With<Hunger>)>,
    role: Option<Res<'w, super::SimulationRole>>,
    changed: Query<'w, 's, Entity, HealthChange>,
    hunger: Query<'w, 's, Entity, (With<ExactHealth>, Changed<Hunger>)>,
    removed_health: RemovedComponents<'w, 's, ExactHealth>,
    removed_hunger: RemovedComponents<'w, 's, Hunger>,
    removed_id: RemovedComponents<'w, 's, StableEntityId>,
    facts: Query<'w, 's, Facts, Without<PendingDespawn>>,
}

impl Observer<'_, '_> {
    fn sample(&self, entity: Entity, index: usize, attribute: Attribute, state: &State) -> Sample {
        let facts = self.facts.get(entity).ok();
        let subject = facts
            .and_then(|(_, _, id)| id)
            .map_or(Subject::Local(entity), |id| Subject::Stable(id.0));
        let value = facts.and_then(|(hp, hunger, _)| match attribute {
            Attribute::Health => Some(hp.current),
            Attribute::Hunger => hunger.map(Hunger::current),
        });
        let old = state
            .active
            .get(&entity)
            .and_then(|items| items.get(&index))
            .copied();
        Sample {
            entity,
            subject,
            index,
            value,
            old,
        }
    }
}

fn observe<const PRE: bool>(
    mut observer: Observer,
    layout: Res<Layout>,
    state: Res<State>,
    tick: Res<RuleTick>,
    mut frame: ResMut<Frame>,
    mut fault: ResMut<RuleFault>,
    mut bindings: ResMut<Bindings>,
) {
    let phase = if PRE {
        Phase::PreCombat
    } else {
        Phase::Reaction
    };
    frame.epoch = Some((tick.0, phase));
    // With 过滤器的 len 按 archetype 统计，无需再逐行扫描。
    observer.metrics.scanned += observer.health_rows.iter().len();
    let mut health: BTreeSet<_> = observer.changed.iter().collect();
    observer.metrics.changed += health.len();
    health.extend(observer.removed_health.read());
    health.extend(observer.removed_id.read());
    let mut hunger = None;
    if let Err(reason) = bindings.check(&observer, &health) {
        fault.0 = Some(reason);
        return;
    }
    let Some(routes) = layout.routes.get(&phase) else {
        return;
    };
    let mut count = 0;
    for &(index, slot) in routes {
        let attribute = layout.rules.program.rules()[index].when.attribute;
        let dirty = match attribute {
            Attribute::Health => &health,
            Attribute::Hunger => hunger.get_or_insert_with(|| {
                observer.metrics.scanned += observer.hunger_rows.iter().len();
                let mut dirty: BTreeSet<_> = observer.hunger.iter().collect();
                observer.metrics.changed += dirty.len();
                dirty.extend(health.iter().copied());
                dirty.extend(observer.removed_hunger.read());
                dirty
            }),
        };
        let timers = state.timers.get(&(tick.0, index));
        observer.metrics.due += timers.map_or(0, BTreeSet::len);
        let due = timers
            .into_iter()
            .flatten()
            .copied()
            .filter(|e| !dirty.contains(e));
        for entity in dirty.iter().copied().chain(due) {
            count += 1;
            if count > MAX_CANDIDATES {
                fault.0 = Some(format!("rule candidates exceeded {MAX_CANDIDATES}"));
                return;
            }
            frame.slots[slot]
                .inputs
                .push(observer.sample(entity, index, attribute, &state));
        }
    }
    observer.metrics.candidates += count;
    observer.metrics.peak_queue = observer.metrics.peak_queue.max(count);
}

fn evaluate(slot: &Slot, layout: &Layout, tick: u64) -> Result<Vec<Change>, String> {
    slot.inputs
        .iter()
        .map(|sample| {
            let rule = &layout.rules.program.rules()[sample.index];
            let matches = sample.value.is_some_and(|v| v <= rule.when.lte);
            let (next, fire) = advance(sample.old, matches, rule.trigger, tick)?;
            Ok(Change {
                entity: sample.entity,
                subject: sample.subject,
                index: sample.index,
                value: sample.value,
                next,
                fire,
            })
        })
        .collect()
}

fn collect(
    frame: &mut Frame,
    layout: &Layout,
    phase: Phase,
    tick: u64,
    used: usize,
    budget: usize,
    metrics: &mut RuleMetrics,
) -> Result<Vec<Change>, String> {
    if frame.epoch.take() != Some((tick, phase)) {
        return Err("rule epoch mismatch".into());
    }
    let mut changes = Vec::new();
    for &slot in layout.slots.get(&phase).into_iter().flatten() {
        let batch = &mut frame.slots[slot];
        batch.inputs.clear();
        changes.extend(batch.take((tick, phase), layout.rules.plan.batches()[slot].id)?);
    }
    let rules = layout.rules.program.rules();
    let count: usize = changes
        .iter()
        .filter(|c| c.fire)
        .map(|c| rules[c.index].actions.len())
        .sum();
    metrics.commands += count;
    if used + count > budget {
        let key = |c: &Change| {
            let r = &rules[c.index];
            (Reverse(r.priority), &r.id, c.subject)
        };
        let mut ordered: Vec<&Change> = changes.iter().filter(|c| c.fire).collect();
        ordered.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
        let mut running = used;
        let culprit = ordered.into_iter().find(|c| {
            let cost = rules[c.index].actions.len();
            if running + cost > budget {
                true
            } else {
                running += cost;
                false
            }
        });
        let Some(culprit) = culprit else {
            return Err(format!(
                "rule commands exceed budget: {used} + {count} > {budget}; phase {phase:?}"
            ));
        };
        let rule = &rules[culprit.index];
        let batch = layout
            .rules
            .plan
            .batches()
            .iter()
            .find(|b| b.phase == rule.phase && b.rules.iter().any(|id| id == &rule.id))
            .map_or(u32::MAX, |b| b.id);
        let origin = match layout.rules.origin(&rule.id) {
            Some(origin) => format!(
                "package={} file={} location={}",
                origin.package, origin.file, origin.location
            ),
            None => "package=unknown file=unknown".into(),
        };
        return Err(format!(
            "rule commands exceed budget: {used} + {count} > {budget}; rule {} (index {}, phase {:?}, batch {}): {origin}",
            rule.id, culprit.index, rule.phase, batch
        ));
    }
    changes.sort_unstable_by(|a, b| {
        let key = |c: &Change| {
            let r = &rules[c.index];
            (Reverse(r.priority), &r.id, c.subject)
        };
        key(a).cmp(&key(b))
    });
    if changes
        .windows(2)
        .any(|p| p[0].index == p[1].index && p[0].subject == p[1].subject)
    {
        return Err("duplicate rule subject".into());
    }
    Ok(changes)
}

#[derive(bevy::ecs::system::SystemParam)]
struct Output<'w> {
    trace: Option<ResMut<'w, RuleTrace>>,
    metrics: ResMut<'w, RuleMetrics>,
    damage: MessageWriter<'w, DamageEvent>,
    deaths: MessageWriter<'w, DeathRequest>,
}

#[allow(clippy::too_many_arguments)]
fn commit<const PRE: bool>(
    mut frame: ResMut<Frame>,
    mut state: ResMut<State>,
    layout: Res<Layout>,
    tick: Res<RuleTick>,
    mut fault: ResMut<RuleFault>,
    mut out: Output,
    budget: Option<Res<RuleCommandBudget>>,
    ids: Query<Option<&StableEntityId>, With<ExactHealth>>,
) {
    let phase = if PRE {
        Phase::PreCombat
    } else {
        Phase::Reaction
    };
    let budget = budget.map_or(MAX_COMMANDS, |budget| budget.0);
    let changes = match collect(
        &mut frame,
        &layout,
        phase,
        tick.0,
        state.used,
        budget,
        &mut out.metrics,
    ) {
        Ok(changes) => changes,
        Err(error) => {
            fault.0 = Some(error);
            return;
        }
    };
    if let Err(reason) = validate_commit(&changes, &state, &ids) {
        fault.0 = Some(reason);
        return;
    }
    for c in changes {
        let entity = c.entity;
        let rule = &layout.rules.program.rules()[c.index];
        let evaluation = out.trace.as_ref().map(|_| trace::Evaluation {
            tick: tick.0,
            subject: c.subject,
            rule,
            value: c.value,
            old: state
                .active
                .get(&entity)
                .and_then(|a| a.get(&c.index))
                .copied(),
            next: c.next,
        });
        state.set(entity, c.index, c.next);
        if !c.fire {
            if let (Some(trace), Some(evaluation)) = (&mut out.trace, evaluation) {
                trace.record(evaluation, None);
            }
            continue;
        }
        for (index, &action) in rule.actions.iter().enumerate() {
            state.used += 1;
            let message = match action {
                Action::Damage { amount } => out.damage.write(DamageEvent { entity, amount }).id,
                Action::RequestDeath => {
                    state.cancel(entity);
                    out.deaths.write(DeathRequest(entity)).id
                }
            };
            if let (Some(trace), Some(evaluation)) = (&mut out.trace, evaluation) {
                trace.record(evaluation, Some((index, message)));
            }
        }
    }
    out.metrics.committed = state.used;
}

fn validate_commit(
    changes: &[Change],
    state: &State,
    ids: &Query<Option<&StableEntityId>, With<ExactHealth>>,
) -> Result<(), String> {
    let mut count = state.count;
    for c in changes {
        if state
            .active
            .get(&c.entity)
            .is_some_and(|a| a.contains_key(&c.index))
        {
            count -= 1;
        }
        if c.next.is_some() {
            count += 1;
            let id = ids.get(c.entity).map_err(|_| "rule target removed")?;
            if id.map_or(Subject::Local(c.entity), |id| Subject::Stable(id.0)) != c.subject {
                return Err("rule subject changed before commit".into());
            }
        }
    }
    if count > MAX_ACTIVE {
        return Err(format!("active rules exceed budget: {count}"));
    }
    Ok(())
}

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Evaluate(Phase);

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RuleBatchSet(u32);

pub(super) fn install(app: &mut App, rules: PreparedRules) {
    let mut frame = Frame::default();
    for (slot, batch) in rules.plan.batches().iter().enumerate() {
        frame.slots.push(Slot::default());
        let (id, phase) = (batch.id, batch.phase);
        let run = move |frame: Res<Frame>, layout: Res<Layout>, tick: Res<RuleTick>| {
            let slot = &frame.slots[slot];
            slot.publish(Publication {
                epoch: (tick.0, phase),
                batch: id,
                result: evaluate(slot, &layout, tick.0),
            });
        };
        app.add_systems(
            FixedUpdate,
            run.in_set(RuleBatchSet(batch.id))
                .in_set(Evaluate(batch.phase))
                .run_if(is_authority),
        );
    }
    app.init_resource::<RuleTick>()
        .init_resource::<RuleMetrics>()
        .init_resource::<Bindings>()
        .init_resource::<RuleFault>()
        .init_resource::<State>()
        .init_resource::<RuleCommandBudget>()
        .insert_resource(frame)
        .insert_resource(Layout::new(rules))
        .add_systems(
            FixedUpdate,
            begin.before(GameplaySet::Input).run_if(is_authority),
        );
    stages::<true>(app, Phase::PreCombat);
    stages::<false>(app, Phase::Reaction);
    trace::install(app);
}

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Stage(pub(super) Phase);

fn stages<const PRE: bool>(app: &mut App, phase: Phase) {
    let stage = Stage(phase);
    if PRE {
        app.configure_sets(
            FixedUpdate,
            stage.after(GameplaySet::Motion).before(GameplaySet::Combat),
        );
    } else {
        app.configure_sets(FixedUpdate, stage.in_set(DeathDecision));
    }
    app.configure_sets(FixedUpdate, Evaluate(phase).in_set(stage))
        .add_systems(
            FixedUpdate,
            (
                observe::<PRE>.before(Evaluate(phase)).run_if(is_authority),
                commit::<PRE>.after(Evaluate(phase)).run_if(is_authority),
            )
                .in_set(stage)
                .chain(),
        );
}
