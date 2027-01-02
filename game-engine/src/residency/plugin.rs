//! ResidencyPlugin 的装配与每 tick 系统。
//!
//! 顺序固定（文档 §7）：
//! Anchor -> Collect -> Resolve -> Emit -> Gate，整条链挂在
//! GameTickSet::Residency 内，由本插件自己 configure_sets，不 chain 别人的集合。

use std::collections::{BTreeMap, BTreeSet};

use bevy::{ecs::system::SystemParam, prelude::*};

use super::Observer as ObserverTag;
use super::{
    body_key_for, chunk_of, observer_chunks, AwaitingChunks, BodyRef, ChunkAnchor, ChunkReached,
    GameTickSet, LogicPos, MemoryPressure, MemorySoftLimitOverride, PathCorridor, PinRequests,
    QueuePressure, Real, RequestSource, Residency, ResidencyChanged, ResidencyConfig, ResidencySet,
    ResidencySlot, ResidencyStats, ResidencyTable, UnsavedEditClear, UnsavedEditMark, WorkSites,
};
use crate::body_key::BodyKey;
use crate::identity::StableEntityId;
use crate::voxel::ChunkKey;

/// 驻留插件。
///
/// config 在 build 时作为资源插入；需要非默认防抖时长时直接构造：
/// ResidencyPlugin { config: ResidencyConfig { demote_grace_ticks: 2, ..default() } }。
#[derive(Debug, Clone, Default)]
pub struct ResidencyPlugin {
    /// 插件配置（作为 ResidencyConfig 资源插入）。
    pub config: ResidencyConfig,
}

impl Plugin for ResidencyPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(self.config.clone())
            .init_resource::<ResidencyTable>()
            .init_resource::<PinRequests>()
            .init_resource::<ResidencyStats>()
            .add_message::<ResidencyChanged>()
            .add_message::<ChunkReached>()
            .add_message::<UnsavedEditMark>()
            .add_message::<UnsavedEditClear>()
            .configure_sets(
                FixedUpdate,
                (
                    ResidencySet::Anchor,
                    ResidencySet::Collect,
                    ResidencySet::Resolve,
                    ResidencySet::Emit,
                    ResidencySet::Gate,
                )
                    .chain()
                    .in_set(GameTickSet::Residency),
            )
            // 标签的**移除 / 销毁**用 observer：此时实体还带着 StableEntityId，
            // 可以按 by_source 精确清理。新增不需要 observer：Collect 的
            // Added<Real> / Added<Observer> 已经覆盖，且同 tick 的 Anchor 先算好了位置。
            .add_observer(on_real_removed)
            .add_observer(on_real_despawned)
            .add_observer(on_observer_removed)
            .add_observer(on_observer_despawned)
            .add_systems(
                FixedUpdate,
                (
                    update_anchors.in_set(ResidencySet::Anchor),
                    (apply_chunk_reached, collect_requests)
                        .chain()
                        .in_set(ResidencySet::Collect),
                    resolve_levels.in_set(ResidencySet::Resolve),
                    emit_changes.in_set(ResidencySet::Emit),
                    gate_real_entities.in_set(ResidencySet::Gate),
                ),
            );
    }
}

// ───────────────────────────── Anchor ─────────────────────────────

/// [`update_anchors`] 的查询：锚点重算需要的组件组合。
type AnchorUpdateData = (
    Entity,
    &'static LogicPos,
    &'static mut ChunkAnchor,
    Option<&'static StableEntityId>,
    Option<&'static BodyRef>,
);

/// [`update_anchors`] 的过滤条件（位置、锚点或 BodyRef 变化）。
type AnchorUpdateFilter = Or<(Changed<LogicPos>, Added<ChunkAnchor>, Changed<BodyRef>)>;

/// 按 LogicPos 重算 ChunkAnchor（位置、锚点或 BodyRef 变化时算）。
///
/// **只用定点整数**：chunk_of 内部是 i64::div_euclid。禁止 f32 参与块归属。
/// 过渡期位置来源是 LogicPos；将来 BodyPose 落地后只改这里。
fn update_anchors(mut anchors: Query<AnchorUpdateData, AnchorUpdateFilter>) {
    for (entity, pos, mut anchor, id, body_ref) in &mut anchors {
        let Some(body) = body_key_for(entity, id, body_ref) else {
            continue;
        };
        let next = ChunkAnchor::new(body, chunk_of(pos.0));
        if *anchor != next {
            *anchor = next;
        }
    }
}

// ───────────────────────────── Collect ─────────────────────────────

/// 把流式的实际到达档位写进表。只改 reached，不碰 target。
///
/// 放在 Collect 且先于 collect_requests：这样 Gate 读到的永远是
/// 「上一 tick 流式汇报的」状态，门控至少滞后一个 tick（见模块文档）。
fn apply_chunk_reached(
    mut table: ResMut<ResidencyTable>,
    mut reached: MessageReader<ChunkReached>,
) {
    // 同一 tick 多条消息时按 (body, key) 稳定排序；同键多条仍保持发送顺序（后者覆盖）。
    let mut messages: Vec<ChunkReached> = reached.read().copied().collect();
    messages.sort_by_key(|m| (m.body, m.key));
    for message in messages {
        table.accept_reached(message.body, message.key, message.level, message.generation);
    }
}

/// Real 实体请求收集需要的组件组合。
type AgentRequestData = (
    Entity,
    Option<&'static StableEntityId>,
    &'static ChunkAnchor,
    Option<&'static WorkSites>,
    Option<&'static PathCorridor>,
    Option<&'static BodyRef>,
);

/// Real 实体「本 tick 有变化」（新增 / 锚点或路径改动）的过滤条件。
type AgentChangeFilter = (
    With<Real>,
    Or<(
        Added<Real>,
        Changed<ChunkAnchor>,
        Changed<WorkSites>,
        Changed<PathCorridor>,
    )>,
);

/// Observer 实体请求收集需要的组件组合。
type ObserverRequestData = (
    Entity,
    Option<&'static StableEntityId>,
    &'static ChunkAnchor,
    &'static ObserverTag,
    Option<&'static BodyRef>,
);

/// Observer 实体「本 tick 有变化」（新增 / 锚点或标签改动）的过滤条件。
type ObserverChangeFilter = (
    With<ObserverTag>,
    Or<(
        Added<ObserverTag>,
        Changed<ChunkAnchor>,
        Changed<ObserverTag>,
    )>,
);

/// [`collect_requests`] 的三个实体查询。
///
/// 收进一个 `SystemParam` 把参数个数压回阈值内，字段顺序与原参数顺序一致，
/// 因此 bevy 的访问集不变。
#[derive(SystemParam)]
struct RequestQueries<'w, 's> {
    changed_agents: Query<'w, 's, AgentRequestData, AgentChangeFilter>,
    all_agents: Query<'w, 's, AgentRequestData, With<Real>>,
    changed_observers: Query<'w, 's, ObserverRequestData, ObserverChangeFilter>,
}

/// 收集本 tick 的全部请求变化，整体替换对应来源的快照。
///
/// 来源：Real 实体、Observer 实体、PinRequests、UnsavedEdit* 消息。
/// 所有 Query 结果先收集进 BTreeMap<RequestSource, _>（键序确定），再应用，
/// 因此发射顺序与 Query 遍历顺序无关。
fn collect_requests(
    mut table: ResMut<ResidencyTable>,
    mut pins: ResMut<PinRequests>,
    queries: RequestQueries,
    mut removed_work_sites: RemovedComponents<WorkSites>,
    mut removed_corridors: RemovedComponents<PathCorridor>,
    mut unsaved_mark: MessageReader<UnsavedEditMark>,
    mut unsaved_clear: MessageReader<UnsavedEditClear>,
) {
    let RequestQueries {
        changed_agents,
        all_agents,
        changed_observers,
    } = queries;
    let tick = table.begin_tick();
    let mut plans: BTreeMap<RequestSource, BTreeMap<(BodyKey, ChunkKey), Residency>> =
        BTreeMap::new();

    // 1) Real 实体：锚点块 ∪ WorkSites ∪ PathCorridor，档位 Data。
    for (entity, id, anchor, sites, corridor, body_ref) in &changed_agents {
        let Some(body) = body_key_for(entity, id, body_ref) else {
            continue;
        };
        plans.insert(
            RequestSource::Agent(body.stable_id()),
            agent_snapshot(anchor, sites, corridor),
        );
    }

    // WorkSites / PathCorridor 被整个移除时 Changed 不会再触发，用 RemovedComponents 补一次重建。
    let mut removed_entities: BTreeSet<Entity> = BTreeSet::new();
    removed_entities.extend(removed_work_sites.read());
    removed_entities.extend(removed_corridors.read());
    for entity in removed_entities {
        // 实体已销毁时 observer 已经清理过，这里跳过。
        let Ok((_, id, anchor, sites, corridor, body_ref)) = all_agents.get(entity) else {
            continue;
        };
        let Some(body) = body_key_for(entity, id, body_ref) else {
            continue;
        };
        plans.insert(
            RequestSource::Agent(body.stable_id()),
            agent_snapshot(anchor, sites, corridor),
        );
    }

    // 2) Observer 实体：以锚点为中心、半径 radius 的三维球，档位 Render。
    for (entity, id, anchor, observer, body_ref) in &changed_observers {
        let Some(body) = body_key_for(entity, id, body_ref) else {
            continue;
        };
        plans.insert(
            RequestSource::Observer(body.stable_id()),
            observer_snapshot(anchor, observer.radius),
        );
    }

    // 3) 系统钉住。
    for (namespace, id) in pins.take_touched() {
        let source = RequestSource::System { namespace, id };
        plans.insert(source, pins.snapshot(namespace, id));
    }

    // 4) 未存档编辑。同一 tick 内 clear 优先于 mark（两条消息流无法还原全局顺序）。
    let mut edits: BTreeMap<(BodyKey, ChunkKey), bool> = BTreeMap::new();
    for message in unsaved_mark.read() {
        edits.insert((message.body, message.key), true);
    }
    for message in unsaved_clear.read() {
        edits.insert((message.body, message.key), false);
    }
    if !edits.is_empty() {
        let mut snapshot: BTreeMap<(BodyKey, ChunkKey), Residency> = table
            .requests_of(RequestSource::UnsavedEdit)
            .iter()
            .map(|&key| (key, Residency::Data))
            .collect();
        for (key, marked) in edits {
            if marked && key.0.is_valid() {
                snapshot.insert(key, Residency::Data);
            } else {
                snapshot.remove(&key);
            }
        }
        plans.insert(RequestSource::UnsavedEdit, snapshot);
    }

    // BTreeMap 键序 = RequestSource 的确定性顺序（乱序插入得出相同结果）。
    for (source, snapshot) in plans {
        table.apply_snapshot(source, snapshot, tick);
    }
}

/// Real 实体的请求集合：锚点所在块 ∪ WorkSites ∪ PathCorridor。
fn agent_snapshot(
    anchor: &ChunkAnchor,
    sites: Option<&WorkSites>,
    corridor: Option<&PathCorridor>,
) -> BTreeMap<(BodyKey, ChunkKey), Residency> {
    let mut out = BTreeMap::new();
    if anchor.body.is_valid() {
        out.insert((anchor.body, anchor.chunk), Residency::Data);
    }
    if let Some(sites) = sites {
        for &(body, key) in &sites.0 {
            push_site(&mut out, body, key, "WorkSites");
        }
    }
    if let Some(corridor) = corridor {
        for &(body, key) in &corridor.0 {
            push_site(&mut out, body, key, "PathCorridor");
        }
    }
    out
}

fn push_site(
    out: &mut BTreeMap<(BodyKey, ChunkKey), Residency>,
    body: BodyKey,
    key: ChunkKey,
    what: &str,
) {
    if body.is_valid() {
        out.insert((body, key), Residency::Data);
    } else {
        debug_assert!(false, "residency: {what} 含 BodyKey::INVALID");
        warn!("residency: {what} 含无效 BodyKey，已忽略（chunk={key:?}）");
    }
}

/// Observer 实体的请求集合：以锚点为中心、半径 radius 的三维球，档位 Render。
fn observer_snapshot(anchor: &ChunkAnchor, radius: u8) -> BTreeMap<(BodyKey, ChunkKey), Residency> {
    let mut out = BTreeMap::new();
    if !anchor.body.is_valid() {
        return out;
    }
    for key in observer_chunks(anchor.chunk, radius) {
        out.insert((anchor.body, key), Residency::Render);
    }
    out
}

// ───────────────────────────── Resolve ─────────────────────────────

/// 汇总请求为 target：升级立即生效，降级走 demote_grace_ticks 防抖，每次只降一档。
///
/// 防抖计时锚点是 last_requested_tick：只要「当前 target 档位仍被请求」
/// （desired >= target）就每 tick 刷新；降级成功后再重置为当 tick，
/// 于是 Render -> Data -> None 每一档都重新计时。
///
/// 内存压力（[`MemoryPressure`]，流式层每 tick 写入）只影响**升级**：
/// `memory_soft_limit` 已配置且填充率超限时，升级只记录、不兑现。降级
/// 与同档刷新照旧；压力消失后被扣下的升级在下一 tick 自动兑现。
/// 上限本身可被 [`MemorySoftLimitOverride`] 在运行期覆盖（Godot 测试用）。
///
/// 队列准入（[`QueuePressure`] 存在时）复用同一套延迟升级机制：在发出
/// [`ResidencyChanged`] 前，只对需要新增排队项的升级按
/// [`ResidencyConfig::max_queued_demands`] 限额准入；被扣下的槽位保持原 target、
/// 留在脏集里按键序重试，不另建待处理 backlog。压力资源缺失时不做该限制。
fn resolve_levels(
    mut table: ResMut<ResidencyTable>,
    config: Res<ResidencyConfig>,
    mut stats: ResMut<ResidencyStats>,
    pressure: Option<Res<MemoryPressure>>,
    limit_override: Option<Res<MemorySoftLimitOverride>>,
    queue_pressure: Option<Res<QueuePressure>>,
) {
    let tick = table.tick();

    // 运行期覆盖优先于配置：None = 沿用配置 / Some(None) = 关闭 / Some(Some(p)) = 该上限。
    let limit = limit_override
        .as_deref()
        .and_then(MemorySoftLimitOverride::get)
        .unwrap_or(config.memory_soft_limit);
    let blocked = limit
        .zip(pressure.as_deref())
        .is_some_and(|(limit, p)| p.is_over(limit));
    let queue_limit = config.max_queued_demands;
    let queue_base = queue_pressure.as_deref().map(|p| p.queued);
    // 同一 tick 多次放行的新增需求要一起计入，避免一次突发绕过限额。
    let mut admitted_new = 0usize;

    // 消费本轮的有序集合。重试写入下一轮，不会在同一 tick 连降两档。
    for key in table.demand.take_dirty() {
        let Some(slot) = table.demand.slot(&key) else {
            continue;
        };
        let from = slot.target();
        let adds_queue_entry = upgrade_needs_queue_entry(slot);
        let queue_blocked = queue_base.is_some_and(|queued| {
            adds_queue_entry && queued.saturating_add(admitted_new) >= queue_limit
        });
        let decision = resolve_slot(
            slot,
            tick,
            config.demote_grace_ticks,
            blocked || queue_blocked,
        );
        match decision {
            SlotDecision::Stable => {
                // 目标未变但代次已变（典型是防抖期内取消后重请求）：补发一条
                // 同目标刷新消息把新票号交给流式层；同目标多持有者变化不会改代次。
                let from = slot.target();
                let generation = table.demand.generation(&key);
                if from != Residency::None
                    && table.emitted_generations.get(&key).copied() != Some(generation)
                {
                    table.emitted_generations.insert(key, generation);
                    table.pending_changes.push(ResidencyChanged {
                        body: key.0,
                        key: key.1,
                        from,
                        to: from,
                        generation,
                    });
                }
            }
            SlotDecision::Blocked => {
                stats.deferred_upgrades = stats.deferred_upgrades.saturating_add(1);
                table.demand.mark_dirty(&key);
            }
            SlotDecision::WaitForGrace => {
                table.demand.mark_dirty(&key);
            }
            SlotDecision::Change { to, retry } => {
                if to > from && adds_queue_entry {
                    admitted_new = admitted_new.saturating_add(1);
                }
                table.demand.set_target(&key, to, tick);
                if retry {
                    table.demand.mark_dirty(&key);
                }
                let generation = table.demand.generation(&key);
                table.emitted_generations.insert(key, generation);
                table.pending_changes.push(ResidencyChanged {
                    body: key.0,
                    key: key.1,
                    from,
                    to,
                    generation,
                });
            }
        }
    }
    refresh_and_count(&mut table, &mut stats);
}

/// 这次档位变化是否会给流式层新增一个待处理队列项。
///
/// 引擎只依据槽位自身状态判断，不复制队列内容：
/// - 待卸载复活（`target == None` 且 `reached != None`）走已有数据快路径，不占新增名额；
/// - `target > reached` 表示当前目标还在队列/处理中，更新目标不会新增队列项；
/// - 其余升级（如 `None -> Data` 或已到达后 `Data -> Render`）需要新增排队需求。
fn upgrade_needs_queue_entry(slot: &ResidencySlot) -> bool {
    let target = slot.target();
    let reached = slot.reached();
    if target == Residency::None && reached != Residency::None {
        return false;
    }
    target <= reached
}

enum SlotDecision {
    Stable,
    Blocked,
    WaitForGrace,
    Change { to: Residency, retry: bool },
}

/// 单槽只读决策，不写表、不发事件。只有脏槽需要计算精确的最高档位。
///
/// `blocked` 合并当前槽的内存与队列准入判断，降级与宽限期不受影响。
fn resolve_slot(slot: &ResidencySlot, tick: u64, grace: u64, blocked: bool) -> SlotDecision {
    let desired = slot.desired();
    let target = slot.target();
    if desired == target {
        return SlotDecision::Stable;
    }
    if desired > target {
        return if blocked {
            SlotDecision::Blocked
        } else {
            SlotDecision::Change {
                to: desired,
                retry: false,
            }
        };
    }
    if tick.saturating_sub(slot.last_requested_tick()) < grace {
        return SlotDecision::WaitForGrace;
    }
    let to = match target {
        Residency::Render => Residency::Data,
        Residency::Data | Residency::None => Residency::None,
    };
    SlotDecision::Change {
        to,
        retry: to > desired,
    }
}

/// 已变档的槽位在提交时重置计时；其余槽位只需判断是否仍有足够高的请求。
/// 等待降级时所有请求都低于目标，因此不会在这里意外延长宽限期。
fn refresh_and_count(table: &mut ResidencyTable, stats: &mut ResidencyStats) {
    let tick = table.tick();
    stats.none_chunks = 0;
    stats.data_chunks = 0;
    stats.render_chunks = 0;
    let mut touches = Vec::new();
    let mut prune = Vec::new();
    for (key, slot) in table.demand.iter() {
        if slot.requests().is_empty()
            && slot.target() == Residency::None
            && slot.reached() == Residency::None
        {
            // 本步刚降到 None 时，流式层还要用该代次验证取消消息。
            if slot.last_requested_tick() != tick {
                prune.push(*key);
            }
            continue;
        }
        if slot.target() == Residency::None
            || slot
                .requests()
                .values()
                .any(|&level| level >= slot.target())
        {
            touches.push(*key);
        }
        match slot.target() {
            Residency::None => stats.none_chunks += 1,
            Residency::Data => stats.data_chunks += 1,
            Residency::Render => stats.render_chunks += 1,
        }
    }
    for key in touches {
        table.demand.set_last_requested_tick(&key, tick);
    }
    for key in prune {
        table.demand.prune_inactive(&key);
        table.emitted_generations.remove(&key);
    }
}

// ───────────────────────────── Emit ─────────────────────────────

/// 按键序写出 ResidencyChanged（Resolve 已经按 BTreeSet 升序排好）。
fn emit_changes(mut table: ResMut<ResidencyTable>, mut writer: MessageWriter<ResidencyChanged>) {
    for change in table.pending_changes.drain(..) {
        writer.write(change);
    }
}

// ───────────────────────────── Gate ─────────────────────────────

/// [`gate_real_entities`] 的查询：门控需要的组件组合。
type GateAgentData = (
    Entity,
    &'static ChunkAnchor,
    Option<&'static WorkSites>,
    Option<&'static PathCorridor>,
    Option<&'static AwaitingChunks>,
);

/// 给「所需区块还没全部到达 Data」的 Real 实体挂 AwaitingChunks。
///
/// **只读 slot.reached**：同 tick 里流式还没跑（Streaming 在 Residency 之后），
/// 所以门控最多滞后一个 tick，且同一 tick 内所有系统看到一致的门控。
/// Observer 不门控。
fn gate_real_entities(
    mut commands: Commands,
    agents: Query<GateAgentData, With<Real>>,
    table: Res<ResidencyTable>,
    mut stats: ResMut<ResidencyStats>,
) {
    let mut awaiting = 0;
    for (entity, anchor, sites, corridor, marker) in &agents {
        if real_ready(&table, anchor, sites, corridor) {
            if marker.is_some() {
                commands.entity(entity).remove::<AwaitingChunks>();
            }
        } else {
            awaiting += 1;
            if marker.is_none() {
                commands.entity(entity).try_insert(AwaitingChunks);
            }
        }
    }
    stats.awaiting_entities = awaiting;
}

/// Real 实体的放行条件：锚点块 ∪ WorkSites ∪ PathCorridor 全部 reached >= Data。
fn real_ready(
    table: &ResidencyTable,
    anchor: &ChunkAnchor,
    sites: Option<&WorkSites>,
    corridor: Option<&PathCorridor>,
) -> bool {
    if !anchor.is_valid() {
        // 还没锚定（没有 LogicPos 或没算出来）：不能让 AI 先跑起来。
        return false;
    }
    if table.reached(anchor.body, anchor.chunk) < Residency::Data {
        return false;
    }
    let sites = sites.map_or(&[][..], |sites| sites.0.as_slice());
    if !all_reached(table, sites) {
        return false;
    }
    let corridor = corridor.map_or(&[][..], |corridor| corridor.0.as_slice());
    all_reached(table, corridor)
}

fn all_reached(table: &ResidencyTable, entries: &[(BodyKey, ChunkKey)]) -> bool {
    for &(body, key) in entries {
        if !body.is_valid() {
            debug_assert!(false, "residency: 门控遇到 BodyKey::INVALID");
            return false;
        }
        if table.reached(body, key) < Residency::Data {
            return false;
        }
    }
    true
}

// ───────────────────────────── 标签生命周期 ─────────────────────────────

fn on_real_removed(
    removed: On<Remove, Real>,
    ids: Query<&StableEntityId>,
    mut table: ResMut<ResidencyTable>,
) {
    clear_agent(&mut table, removed.entity, &ids);
}

fn on_real_despawned(
    despawned: On<Despawn, Real>,
    ids: Query<&StableEntityId>,
    mut table: ResMut<ResidencyTable>,
) {
    clear_agent(&mut table, despawned.entity, &ids);
}

fn on_observer_removed(
    removed: On<Remove, ObserverTag>,
    ids: Query<&StableEntityId>,
    mut table: ResMut<ResidencyTable>,
) {
    clear_observer(&mut table, removed.entity, &ids);
}

fn on_observer_despawned(
    despawned: On<Despawn, ObserverTag>,
    ids: Query<&StableEntityId>,
    mut table: ResMut<ResidencyTable>,
) {
    clear_observer(&mut table, despawned.entity, &ids);
}

fn clear_agent(table: &mut ResidencyTable, entity: Entity, ids: &Query<&StableEntityId>) {
    match ids.get(entity) {
        Ok(id) => table.clear_source(RequestSource::Agent(*id)),
        Err(_) => {
            debug_assert!(
                false,
                "residency: {entity:?} 移除 Real 时读不到 StableEntityId"
            );
            warn!("residency: {entity:?} 移除 Real 时读不到 StableEntityId，请求无法清理");
        }
    }
}

fn clear_observer(table: &mut ResidencyTable, entity: Entity, ids: &Query<&StableEntityId>) {
    match ids.get(entity) {
        Ok(id) => table.clear_source(RequestSource::Observer(*id)),
        Err(_) => {
            debug_assert!(
                false,
                "residency: {entity:?} 移除 Observer 时读不到 StableEntityId"
            );
            warn!("residency: {entity:?} 移除 Observer 时读不到 StableEntityId，请求无法清理");
        }
    }
}
