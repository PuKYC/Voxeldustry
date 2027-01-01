//! 死亡：结算后受理一次；活 Actor 下一步 Collect 投递，Cleanup 确认并计数。
use bevy::prelude::*;
use game_engine::actor::{
    ActorInstance, ActorMessage, ActorOrder, ActorProducer, ActorRuntime, ActorSet,
    ExtensionIdAllocator,
};
use game_engine::identity::StableEntityId;
use game_engine::simulation::{self, HostRequestOutput, RuntimeSet, SimulationState};
use std::collections::{BTreeMap, BTreeSet};

mod checkpoint;
mod dynamic;
pub(crate) use checkpoint::DeathCheckpoint;

use crate::privacy::ExactHealth;
use crate::simulation_rules::{self, CompiledSurvivalHost, SimulationRole};

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DeathDecision;

/// 新版宿主整步共用的权威门控：六个 RuntimeSet 只判定一次。
/// 暂停与故障仍由运行时的阶段内检查和结算门控分别处理。
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct AuthorityFixedStep;

#[derive(Message)]
pub(crate) struct DeathRequest(pub Entity);

#[derive(Resource, Debug, Default)]
pub struct Deaths {
    pub count: u32,
}

/// 每个实体只发一次的 `actor.die` 请求。
#[derive(Resource)]
struct DeathProducer(ActorProducer);

/// 已收到死亡消息、等待 Actor 进入 `actor.dead` 后再销毁的实体。
#[derive(Component)]
pub struct PendingDespawn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    Queued,
    Sent(ActorOrder),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingDeath {
    accepted: u64,
    delivery: Delivery,
}

/// 只在权威固定步推进。Queued 一律在受理的下一步到期。
/// 无稳定 ID 的实体仅支持本地模拟，检查点拒绝保存它们。
#[derive(Resource, Default)]
struct PendingDeaths {
    tick: u64,
    entries: BTreeMap<(Option<u64>, Entity), PendingDeath>,
}

pub struct DeathPlugin;

impl Plugin for DeathPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Deaths>()
            .init_resource::<PendingDeaths>()
            .init_resource::<ExtensionIdAllocator>()
            .add_message::<DamageEvent>()
            .add_message::<DeathRequest>()
            .add_message::<EventDeath>();
        if app
            .world()
            .get_resource::<bevy::ecs::message::Messages<ActorMessage>>()
            .is_none()
        {
            app.add_message::<ActorMessage>();
        }
        let id = app
            .world_mut()
            .resource_mut::<ExtensionIdAllocator>()
            .allocate_producer();
        // 未显式选择宿主时同样使用正式 API4 内嵌生存宿主，不再隐式安装旧执行器。
        let host = match app.world().get_resource::<CompiledSurvivalHost>().cloned() {
            Some(host) => host,
            None => {
                let host =
                    CompiledSurvivalHost::builtin().expect("invalid embedded survival simulation");
                app.insert_resource(host.clone());
                host
            }
        };
        let dynamic_host = host.is_dynamic();
        app.insert_resource(DeathProducer(ActorProducer::new(id)))
            .configure_sets(FixedUpdate, AuthorityFixedStep.run_if(authority_condition))
            .configure_sets(
                FixedUpdate,
                DeathDecision.in_set(super::GameplaySet::Reaction),
            )
            .add_systems(
                FixedUpdate,
                (
                    deliver_deaths
                        .in_set(ActorSet::Collect)
                        .in_set(AuthorityFixedStep)
                        .before(super::GameplaySet::Combat)
                        .run_if(settlement_authority),
                    commit_death_requests
                        .after(DeathDecision)
                        .in_set(super::GameplaySet::Reaction)
                        .in_set(AuthorityFixedStep)
                        .run_if(settlement_authority),
                    finish_pending_deaths
                        .in_set(super::GameplaySet::Cleanup)
                        .in_set(AuthorityFixedStep)
                        .run_if(settlement_authority),
                ),
            );
        if !dynamic_host {
            app.add_systems(
                FixedUpdate,
                damage_system
                    .in_set(super::GameplaySet::Combat)
                    .in_set(AuthorityFixedStep)
                    .run_if(settlement_authority),
            );
        }
        // 安装前登记强类型排除标记：在途死亡主体下一步起不再参与规则观察/求值，
        // 但同一步受理死亡已有的激活状态仍进入快照，下一步再剔除。
        game_engine::dynamic::DynamicWorld::register_query_exclusion_marker::<PendingDespawn>(
            app.world_mut(),
        );
        if let Err(error) = simulation::install(app, host.simulation().clone(), host.budget()) {
            panic!("failed to install compiled survival simulation: {error}");
        }
        if host.is_dynamic() {
            let storage = host
                .dynamic_storage(app.world_mut())
                .unwrap_or_else(|error| {
                    panic!("failed to bind dynamic survival storage: {error}");
                });
            app.insert_resource(storage);
            configure_new_host(app);
            app.add_systems(
                FixedUpdate,
                dynamic::damage_system
                    .in_set(super::GameplaySet::Combat)
                    .in_set(AuthorityFixedStep)
                    .after(publish_survival_damage_requests)
                    .before(RuntimeSet::ReactionObserve)
                    .run_if(settlement_authority),
            );
        } else {
            configure_new_host(app);
        }
    }
}

fn is_authority(
    role: Option<&SimulationRole>,
    read_only: bool,
    state: Option<&SimulationState>,
) -> bool {
    !read_only
        && matches!(
            role.copied().unwrap_or_default(),
            SimulationRole::OfflineAuthority | SimulationRole::ServerAuthority
        )
        && state.is_none_or(|state| state.fault().is_none())
}

fn authority_condition(
    role: Option<Res<SimulationRole>>,
    read_only: Option<Res<crate::input::ReadOnlySession>>,
    state: Option<Res<SimulationState>>,
) -> bool {
    is_authority(role.as_deref(), read_only.is_some(), state.as_deref())
}

fn settlement_authority(
    role: Option<Res<SimulationRole>>,
    read_only: Option<Res<crate::input::ReadOnlySession>>,
    simulation: Option<Res<SimulationState>>,
) -> bool {
    is_authority(role.as_deref(), read_only.is_some(), simulation.as_deref())
}

fn configure_new_host(app: &mut App) {
    crate::simulation_rules::gate::install(app);
    app.configure_sets(
        FixedUpdate,
        (
            RuntimeSet::SimulateObserve,
            RuntimeSet::SimulateEvaluate,
            RuntimeSet::SimulateCommit,
            RuntimeSet::ReactionObserve,
            RuntimeSet::ReactionEvaluate,
            RuntimeSet::ReactionCommit,
        )
            .in_set(AuthorityFixedStep),
    )
    .configure_sets(FixedUpdate, DeathDecision.after(RuntimeSet::ReactionCommit))
    .add_systems(
        FixedUpdate,
        publish_survival_damage_requests
            .in_set(super::GameplaySet::Combat)
            .in_set(AuthorityFixedStep)
            .after(RuntimeSet::SimulateCommit)
            .before(damage_system)
            .run_if(settlement_authority),
    )
    .add_systems(
        FixedUpdate,
        publish_survival_death_requests
            .in_set(super::GameplaySet::Reaction)
            .in_set(AuthorityFixedStep)
            .after(RuntimeSet::ReactionCommit)
            .before(commit_death_requests)
            .run_if(settlement_authority),
    );
}

fn unique_stable_targets<'a>(
    targets: impl IntoIterator<Item = (Entity, &'a StableEntityId)>,
) -> BTreeMap<u64, Entity> {
    let mut by_id = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    for (entity, id) in targets {
        if id.0 == 0 || duplicates.contains(&id.0) {
            continue;
        }
        if by_id.insert(id.0, entity).is_some() {
            by_id.remove(&id.0);
            duplicates.insert(id.0);
        }
    }
    by_id
}

fn publish_survival_damage_requests(
    output: Option<Res<HostRequestOutput>>,
    targets: Query<(Entity, &StableEntityId), Without<PendingDespawn>>,
    mut damage: MessageWriter<DamageEvent>,
) {
    let Some(output) = output else {
        return;
    };
    let requests: Vec<_> = output
        .simulate()
        .iter()
        .filter_map(simulation_rules::host_damage_request)
        .collect();
    if requests.is_empty() {
        return;
    }
    let by_id = unique_stable_targets(targets.iter());
    for (stable_id, amount) in requests {
        if let Some(&entity) = by_id.get(&stable_id) {
            damage.write(DamageEvent { entity, amount });
        }
    }
}

fn publish_survival_death_requests(
    output: Option<Res<HostRequestOutput>>,
    targets: Query<(Entity, &StableEntityId), Without<PendingDespawn>>,
    mut deaths: MessageWriter<DeathRequest>,
) {
    let Some(output) = output else {
        return;
    };
    let requests: Vec<_> = output
        .reaction()
        .iter()
        .filter_map(simulation_rules::host_death_request)
        .collect();
    if requests.is_empty() {
        return;
    }
    let by_id = unique_stable_targets(targets.iter());
    for stable_id in requests {
        if let Some(&entity) = by_id.get(&stable_id) {
            deaths.write(DeathRequest(entity));
        }
    }
}

fn damage_system(
    mut events: MessageReader<DamageEvent>,
    mut query: Query<&mut ExactHealth, Without<PendingDespawn>>,
) {
    for damage in events.read() {
        if let Ok(mut health) = query.get_mut(damage.entity) {
            health.current = health.current.saturating_sub(damage.amount);
        }
    }
}

fn needs_die(runtime: Option<&ActorRuntime>, actor: Option<&ActorInstance>) -> bool {
    matches!((runtime, actor), (Some(runtime), Some(actor)) if actor.fault().is_none() && !actor.is_dead(runtime))
}

fn commit_death_requests(
    mut requests: MessageReader<DeathRequest>,
    targets: Query<Option<&StableEntityId>, Without<PendingDespawn>>,
    mut commands: Commands,
    mut pending: ResMut<PendingDeaths>,
    mut deaths: MessageWriter<EventDeath>,
) {
    let mut batch: Vec<_> = requests
        .read()
        .filter_map(|&DeathRequest(entity)| {
            let id = targets.get(entity).ok()?;
            Some((id.map(|id| id.0), entity))
        })
        .collect();
    batch.sort_unstable();
    batch.dedup();
    let accepted = pending.tick;
    for (id, entity) in batch {
        let std::collections::btree_map::Entry::Vacant(slot) = pending.entries.entry((id, entity))
        else {
            continue;
        };
        slot.insert(PendingDeath {
            accepted,
            delivery: Delivery::Queued,
        });
        commands.entity(entity).try_insert(PendingDespawn);
        deaths.write(EventDeath { entity });
    }
}

fn deliver_deaths(
    mut pending: ResMut<PendingDeaths>,
    runtime: Option<Res<ActorRuntime>>,
    actors: Query<&ActorInstance>,
    mut actor_messages: MessageWriter<ActorMessage>,
    mut producer: ResMut<DeathProducer>,
) {
    pending.tick += 1;
    for (&(_, entity), record) in &mut pending.entries {
        if record.delivery == Delivery::Queued
            && needs_die(runtime.as_deref(), actors.get(entity).ok())
        {
            let order = producer.0.next_order();
            actor_messages.write(ActorMessage {
                target: entity,
                order,
                event: game_engine::actor::ActorEvent::Die,
            });
            record.delivery = Delivery::Sent(order);
        }
    }
}

fn finish_pending_deaths(
    runtime: Option<Res<ActorRuntime>>,
    mut commands: Commands,
    query: Query<Option<&ActorInstance>, With<PendingDespawn>>,
    mut pending: ResMut<PendingDeaths>,
) {
    let tick = pending.tick;
    pending.entries.retain(|&(id, entity), record| {
        let Ok(actor) = query.get(entity) else {
            return false;
        };
        if needs_die(runtime.as_deref(), actor) {
            if tick == record.accepted + 1 {
                error!("actor.die 未确认: stable_id={id:?} entity={entity:?} tick={tick} delivery={:?}", record.delivery);
            }
            return true;
        }
        commands.queue(move |world: &mut World| {
            if world.try_despawn(entity).is_ok() {
                world.resource_mut::<Deaths>().count += 1;
                if let Some(stable_id) = id {
                    if let Some(mut state) = world.get_resource_mut::<SimulationState>() {
                        state.forget_subject(stable_id);
                    }
                }
            }
        });
        false
    });
}

/// 造成伤害（瞬时消息）。来源只管写 Health，不判定死亡
#[derive(Message)]
pub struct DamageEvent {
    pub entity: Entity,
    pub amount: i32,
}

/// 死亡（一次性事实，用消息表达，而非 `IsDead` 状态字段）。
#[derive(Message)]
pub struct EventDeath {
    pub entity: Entity,
}

// 血量组件已统一为 `crate::privacy::ExactHealth`：它既是唯一的
// 逻辑真值（本模块的 damage/death 系统直接读写），又作为隐私门控载体
// 注册进 `CorePrivacyScope`。不要在这里再新建第二套 Health。
// 类型文档见 `privacy.rs`。

#[cfg(test)]
mod checksum_tests;
#[cfg(test)]
mod tests;
