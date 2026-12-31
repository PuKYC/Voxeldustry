//! 世界级存档采集与落盘（§2 `world.meta` + §3 region 文件的**编排层**）。
//!
//! 本模块只做「世界 -> [`WorldCapture`] -> 磁盘」的接线：字节编解码在
//! `game_engine::save`（format / codec / store），实体快照在
//! `game_engine::save::snapshot`，块内容在 `game_engine::save::content`。
//!
//! 两条铁律：
//!
//! 1. **世界级顺序**：先写全部 region，全部成功后才写 `world.meta`。中途崩溃最多
//!    留下孤儿 region 文件（下次覆盖 / 清理），绝不会出现「meta 指向不存在的 region」。
//! 2. **不静默丢数据**：缺资源、缺 `Body` 语义、`attach_to` 悬空、快照指向不存在的
//!    body …… 一律返回 [`SaveError`]，不跳过、不补默认值。
//!
//! 确定性（§8）：判定 / 分组只用 `BTreeMap` / `BTreeSet`，body 键与块键天然升序；
//! 定点量走 `FixedPoint::to_bits` 的**位模式**原样写盘，任何路径上都没有 f32 / f64。
//!
//! # 采集规则（与实现一一对应）
//!
//! | 来源 | kind | attach | attach_to | biome / anchored / drift |
//! | --- | --- | --- | --- | --- |
//! | `IslandRegistry` 命中（权威） | `Island` | `Free` | `INVALID` | 注册表 |
//! | `Body::island` 但注册表没条目 | `Island` | `Free` | `INVALID` | `Body` 的 anchored / biome，drift 全 0 |
//! | `Body::ship` | `Ship` | `Free` | `INVALID` | 全 0 |
//! | `Body::structure{attach}` | `Structure` | `Attachment` 映射 | `Attachment::Body` -> 目标 body，其余 `INVALID` | 全 0 |
//! | `Body::automaton` | `Automaton` | `Free` | `INVALID` | 全 0 |
//!
//! **偏离说明（岛不写 `attach = World`）**：任务书要求岛写 `World`，但存档规格 §2
//! 规定「attach_tag 非 2（Free）只有结构可用」，且 `encode_world_meta` 在写侧硬校验
//! （`game-engine/src/save/codec.rs` 的 "attach_tag on non-Structure body"）——写
//! `World` 会让每个带岛的世界都无法落盘。因此岛按 §2 写 `Free`，`attach_to` 仍
//! `INVALID`；岛的语义（anchored / biome / drift）完整保留，不丢数据。

use std::collections::{BTreeMap, BTreeSet};

use bevy::prelude::{warn, Entity, Resource, World};
use game_engine::body_key::BodyKey;
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::input::ResolvedActions;
use game_engine::modding::ParamTable;
use game_engine::save::{
    capture as capture_snapshot, export_chunk, read_region, read_world_meta_with_frozen, region_of,
    write_region, write_world_meta_with_frozen, ActionRecord, AttachTag, BodyKind as SaveBodyKind,
    BodyRecord, ChunkRecord, EntitySnapshot, FrozenWorld, ModRecord, OpaqueComponents,
    PersistRegistry, RegionFile, SaveError, SaveErrorKind, SavePaths, SavedWith, WorldMeta,
};
use game_engine::simulation::SimulationState;
use game_engine::voxel::{Attachment, ChunkKey, VoxVolume, VoxelDirtySet, VoxelInterner};

use crate::rules::{PreparedRules, RuleCheckpoint, RuleSaveSession, RuleTick, SimulationRole};
use crate::simulation_rules::CompiledSurvivalHost;
use crate::voxel::body::{Body, BodyKind};
use crate::world::{IslandId, IslandRegistry, WorldSeed};

/// 独立的流式存储调用方可指定严格创建或打开。未插入该资源时沿用自动模式。
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorldSlotMode {
    Create,
    Open,
}

fn has_frozen_header(paths: &SavePaths) -> bool {
    use std::io::Read;
    let main = paths.world_meta();
    [paths.recovered(&main), main].iter().any(|path| {
        let mut header = [0; 10];
        std::fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
            && header[..8] == game_engine::save::WORLD_MAGIC
            && u16::from_le_bytes([header[8], header[9]]) >= 3
    })
}

/// 存档闸门：存在时**任何**写盘入口都提前返回，一个字节都不写。
///
/// 读档被拒绝或规则状态无法安全保存时插入：档本身可能是好的，
/// 只是与当前装配不符，玩家可能装回某个 mod 再来。此时世界是「拒绝后的空壳」，
/// 任何落盘都会把原档覆盖成一个空世界 —— 宁可这次会话完全不存档。
///
/// # warn 策略
///
/// 每次**真正触发的**存档请求 warn 一次（不是每帧）：触发点都在 tick / 消息判定
/// 之后，一次请求最多一条日志，既不会刷屏，也不会让「按了保存但没反应」静默。
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveBlocked;

/// 只读预检看到的完整元数据版本。None 表示目标必须仍为空。
/// 每次成功提交后替换，避免下一次保存把外部写入或删除当作自己的结果。
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SlotRevision(Option<blake3::Hash>);

/// 初次落地需要等待流式地形。仅保存本地观察者的确定性出生意图，
/// 不序列化 ActorSpawnQueue 中的闭包，也不由玩家缺席反推出生。
#[derive(Resource)]
pub(crate) struct PendingViewerSpawn;

const VIEWER_SPAWN: &str = "core:viewer_spawn";

/// 宿主扩展独立于 RuleCheckpoint 的七个必需段。
pub(crate) fn take_viewer_spawn(data: &mut FrozenWorld) -> Result<bool, SaveError> {
    let Some(section) = data.sections.last().filter(|s| s.id == VIEWER_SPAWN) else {
        return Ok(false);
    };
    if section.schema != 1 || section.payload != [1] {
        return Err(rule_error("invalid viewer spawn intent"));
    }
    data.sections.pop();
    Ok(true)
}

impl SlotRevision {
    // v3 没有已知版本时只允许创建新档；旧 Auto 路径允许无版本恢复。
    fn expected(world: &World) -> Option<Self> {
        world.get_resource::<Self>().copied().or_else(|| {
            world
                .contains_resource::<RuleSaveSession>()
                .then(Self::default)
        })
    }

    pub(crate) fn of(meta: &WorldMeta, frozen: Option<&FrozenWorld>) -> Result<Self, SaveError> {
        let bytes = game_engine::save::encode_world_meta_with_frozen(meta, frozen)?;
        Ok(Self(Some(blake3::hash(&bytes))))
    }

    pub(super) fn check(self, current: Self) -> Result<(), SaveError> {
        if self != current {
            return Err(rule_error(
                "world.meta changed since preflight or last commit",
            ));
        }
        Ok(())
    }
}

pub(super) fn rule_error(detail: impl Into<String>) -> SaveError {
    SaveError::semantic(
        "world.rules",
        SaveErrorKind::Payload {
            what: "rule checkpoint",
            detail: detail.into(),
        },
    )
}

/// 新版模拟宿主安装后，旧存档路径必须在采集 / 换入 / 卸载写盘之前 fail closed：
/// 旧路径只认识旧持久实体与旧规则检查点，会丢失新版逻辑实体或覆盖旧槽位。
/// 新事务由 `simulation_rules::checkpoint` 负责，暂不支持旧格式迁移。
pub(crate) fn check_legacy_save_host(world: &World) -> Result<(), SaveError> {
    let simulation = world.contains_resource::<SimulationState>();
    let host = world.contains_resource::<CompiledSurvivalHost>();
    if !simulation && !host {
        return Ok(());
    }
    Err(SaveError::semantic(
        "world.legacy_save",
        SaveErrorKind::Unsupported {
            what: "legacy save/load with SimulationState or CompiledSurvivalHost; use simulation_rules::checkpoint (legacy migration unsupported)",
            value: u64::from(simulation) | (u64::from(host) << 1),
        },
    ))
}

/// 不写盘的只读/副本角色。流式卸载写盘跳过写、释放阶段仍需照常回收内存。
pub(crate) fn check_write_role(world: &World) -> Result<(), &'static str> {
    let role = world.get_resource::<SimulationRole>();
    if world.contains_resource::<crate::input::ReadOnlySession>()
        || matches!(role, Some(SimulationRole::ReadOnly))
    {
        return Err("read-only worlds cannot save");
    }
    if matches!(role, Some(SimulationRole::ClientReplica)) {
        return Err("client replica worlds cannot save");
    }
    Ok(())
}

/// 即使没有脏块，宿主冲突和规则故障也必须在 Flush 之前阻止写入。
fn check_save_health(world: &World) -> Result<(), SaveError> {
    check_legacy_save_host(world)?;
    if let Some(detail) = world
        .get_resource::<crate::rules::RuleFault>()
        .and_then(|fault| fault.0.as_ref())
    {
        return Err(SaveError::semantic(
            "world.rules",
            SaveErrorKind::Payload {
                what: "RuleFault",
                detail: detail.clone(),
            },
        ));
    }
    Ok(())
}

/// 规则和 v3 会话必须同时存在。未显式选择 v3 的旧世界继续用原格式。
pub(super) fn check_save_session(world: &World) -> Result<(), SaveError> {
    check_save_health(world)?;
    check_write_role(world).map_err(rule_error)?;
    let rules = world.contains_resource::<PreparedRules>();
    if rules != world.contains_resource::<RuleSaveSession>() {
        return Err(SaveError::semantic(
            "world.rules",
            SaveErrorKind::Unsupported {
                what: "PreparedRules and RuleSaveSession must be installed together",
                value: 3,
            },
        ));
    }
    Ok(())
}

fn check_identity(saved: &FrozenWorld, current: &FrozenWorld) -> Result<(), SaveError> {
    if saved.definition_version != current.definition_version
        || saved.definition_fingerprint != current.definition_fingerprint
    {
        return Err(rule_error("simulation definition mismatch"));
    }
    Ok(())
}

/// 已恢复或采集过实体的块。即使没有体素，也要记住死亡或迁移前的归属。
/// 只有已提交的卸载才能交还归属；失败的全量写保留旧锚点供重试。
#[derive(Resource, Default)]
pub(super) struct EntityChunks(pub BTreeSet<(BodyKey, ChunkKey)>);

/// 一次**世界级**采集结果：一份 `world.meta` 的语义 + 按 (body, region) 分组的 region 文件。
///
/// `regions` 的键是 **(body, region 键)**，不是块键：同一个 body 的同一 region 里
/// 的所有块合并在一个 [`RegionFile::chunks`] 里（§3 一个文件一个 region）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorldCapture {
    expected: Option<SlotRevision>,
    /// 世界元数据（body 表按 `BodyKey` 升序）。
    pub meta: WorldMeta,
    /// 仅显式 v3 会话携带规则、主体、Actor 与死亡时钟。
    pub frozen: Option<FrozenWorld>,
    /// 本次对实体列表有完整所有权的块（含空块）。
    pub captured_chunks: BTreeSet<(BodyKey, ChunkKey)>,
    /// 无新记录的已采集块：清空旧实体，合并后仍为空才删除。
    pub deletions: BTreeSet<(BodyKey, ChunkKey)>,
    /// (body, region 键) -> region 文件；键升序，落盘顺序即此顺序。
    pub regions: BTreeMap<(BodyKey, ChunkKey), RegionFile>,
}

/// 当前构建写出存档时记录的身份：游戏版本 + `engine_api`。
#[must_use]
pub fn current_saved_with() -> SavedWith {
    SavedWith {
        game_version: crate::GAME_VERSION.to_string(),
        engine_api: game_engine::modding::api4::CURRENT_ENGINE_API,
    }
}

/// 采集当前世界：`world.meta` + 全部 region。
///
/// 要求 `PersistRegistry` / `OpaqueComponents`（`PersistPlugin` 注册）、
/// `IslandRegistry` / `WorldSeed`（`WorldPlugin` 注册）、`VoxelInterner`
/// （`VoxelPlugin` 注册）、`StableIdAllocator`（`StableIdPlugin` 注册）都已就位；
/// 缺任何一个都返回 Err，绝不静默跳过（跳过等于丢数据）。
///
/// body 集合 = 同时带 `StableEntityId` 与 `VoxVolume` 的实体；块集合 = 该 body
/// 的 `VoxVolume.chunks` ∪ 快照里属于它的块（后者可能是「只有实体、没有体素」的块）。
pub fn capture_world(
    world: &mut World,
    world_tick: u64,
    generator_version: u32,
) -> Result<WorldCapture, SaveError> {
    check_save_session(world)?;
    if world.contains_resource::<SaveBlocked>() {
        return Err(rule_error("save session blocked"));
    }
    let (world_tick, frozen) = if world.contains_resource::<RuleSaveSession>() {
        let mut data = RuleCheckpoint::freeze(world).map_err(rule_error)?;
        if world.contains_resource::<PendingViewerSpawn>() {
            data.sections.push(game_engine::save::FrozenSection {
                id: VIEWER_SPAWN.into(),
                schema: 1,
                payload: vec![1],
            });
        }
        if let Some(saved) = &world.resource::<RuleSaveSession>().0 {
            check_identity(saved, &data)?;
        }
        // SaveStore::tick 从本次会话开始计数，不能覆盖已恢复的模拟时钟。
        (world.resource::<RuleTick>().0, Some(data))
    } else {
        (world_tick, None)
    };
    // 查询状态要在 `&mut World` 上建；校验通过后再登记实体归属。
    let mut query =
        world.query_filtered::<(Entity, &StableEntityId, &VoxVolume, Option<&Body>), ()>();

    // 实体快照（Persist 实体）：缺注册表 / 不透明组件直接报错。
    let snapshot = {
        let registry = world
            .get_resource::<PersistRegistry>()
            .ok_or_else(|| missing_resource("PersistRegistry"))?;
        let opaque = world
            .get_resource::<OpaqueComponents>()
            .ok_or_else(|| missing_resource("OpaqueComponents"))?;
        capture_snapshot(world, registry, opaque)?
    };

    let islands = world
        .get_resource::<IslandRegistry>()
        .ok_or_else(|| missing_resource("IslandRegistry"))?;
    let interner = world
        .get_resource::<VoxelInterner>()
        .ok_or_else(|| missing_resource("VoxelInterner"))?;
    // 可选资源：缺失时按「已编辑」处理（fail-safe，宁可多存也不静默丢编辑）。
    // 生产装配里 `VoxelPlugin` 一定注册它；只有直接搭 World 的单测才可能没有。
    let dirty = world.get_resource::<VoxelDirtySet>();
    let seed = world
        .get_resource::<WorldSeed>()
        .ok_or_else(|| missing_resource("WorldSeed"))?
        .0;
    let next_stable_entity_id = world
        .get_resource::<StableIdAllocator>()
        .ok_or_else(|| missing_resource("StableIdAllocator"))?
        .next_id();
    let bodies = collect_bodies(query.iter(world), islands)?;
    let snapshot_chunks = index_snapshot(&snapshot, &bodies)?;
    let regions = capture_regions(
        world,
        &bodies,
        snapshot_chunks,
        &snapshot,
        interner,
        dirty,
        generator_version,
    )?;
    let mut captured_chunks = BTreeSet::new();
    for (body, (entity, _)) in &bodies {
        if let Some(volume) = world.get::<VoxVolume>(*entity) {
            captured_chunks.extend(volume.chunks.keys().map(|key| (*body, *key)));
        }
    }
    let meta = capture_meta(world, seed, world_tick, next_stable_entity_id, bodies);
    let mut history = world.get_resource_or_init::<EntityChunks>();
    history.0.extend(snapshot.chunks().map(|(pair, _)| pair));
    captured_chunks.extend(
        history
            .0
            .iter()
            .filter(|(body, _)| meta.bodies.contains_key(body))
            .copied(),
    );
    let deletions = captured_chunks
        .iter()
        .copied()
        .filter(|(body, key)| {
            !regions
                .get(&(*body, region_of(*key)))
                .is_some_and(|file| file.chunks.contains_key(key))
        })
        .collect();
    Ok(WorldCapture {
        expected: SlotRevision::expected(world),
        meta,
        frozen,
        regions,
        captured_chunks,
        deletions,
    })
}

type CapturedBodies = BTreeMap<BodyKey, (Entity, BodyRecord)>;
type SnapshotChunks = BTreeMap<BodyKey, BTreeSet<ChunkKey>>;

fn collect_bodies<'a>(
    volumes: impl Iterator<Item = (Entity, &'a StableEntityId, &'a VoxVolume, Option<&'a Body>)>,
    islands: &IslandRegistry,
) -> Result<CapturedBodies, SaveError> {
    // body 表：BTreeMap 保证按 BodyKey 严格升序，且重复稳定 ID 会被发现。
    let mut bodies: BTreeMap<BodyKey, (Entity, BodyRecord)> = BTreeMap::new();
    for (entity, stable, volume, body) in volumes {
        let key = BodyKey::new(*stable);
        let record = body_record(entity, key, volume, body, islands)?;
        if bodies.insert(key, (entity, record)).is_some() {
            return Err(SaveError::semantic(
                format!("capture.body[{key:?}]"),
                SaveErrorKind::Duplicate {
                    what: "capture body StableEntityId",
                    id: key.as_u64(),
                },
            ));
        }
    }
    Ok(bodies)
}

fn index_snapshot(
    snapshot: &EntitySnapshot,
    bodies: &CapturedBodies,
) -> Result<SnapshotChunks, SaveError> {
    // 快照里每个 body 的块集合：先按 body 归档，便于和体素的块做并集。
    let mut snapshot_chunks: BTreeMap<BodyKey, BTreeSet<ChunkKey>> = BTreeMap::new();
    for ((body_key, chunk_key), _) in snapshot.chunks() {
        snapshot_chunks
            .entry(body_key)
            .or_default()
            .insert(chunk_key);
    }

    // 快照指向的 body 必须存在：否则这些实体在落盘时会凭空消失。
    for body_key in snapshot_chunks.keys() {
        if !bodies.contains_key(body_key) {
            return Err(SaveError::semantic(
                format!("capture.snapshot[{body_key:?}]"),
                SaveErrorKind::Missing {
                    what: "body entity (StableEntityId + VoxVolume) for persisted entity",
                    id: body_key.as_u64(),
                },
            ));
        }
    }

    // attach_to 必须引用 body 表里的另一个 body（§2）。
    for (body_key, (_, record)) in bodies {
        if record.attach == AttachTag::Body && !bodies.contains_key(&record.attach_to) {
            return Err(SaveError::semantic(
                format!("capture.body[{body_key:?}].attach_to"),
                SaveErrorKind::Missing {
                    what: "attach_to body (structure attached to a body outside the save)",
                    id: record.attach_to.as_u64(),
                },
            ));
        }
    }
    Ok(snapshot_chunks)
}

fn capture_regions(
    world: &World,
    bodies: &CapturedBodies,
    mut snapshot_chunks: SnapshotChunks,
    snapshot: &EntitySnapshot,
    interner: &VoxelInterner,
    dirty: Option<&VoxelDirtySet>,
    generator_version: u32,
) -> Result<BTreeMap<(BodyKey, ChunkKey), RegionFile>, SaveError> {
    // region：同 (body, region) 的块合并进一个文件。
    let mut regions: BTreeMap<(BodyKey, ChunkKey), RegionFile> = BTreeMap::new();
    for (body_key, (entity, _)) in bodies {
        let Some(volume) = world.get::<VoxVolume>(*entity) else {
            return Err(SaveError::semantic(
                format!("capture.body[{body_key:?}].VoxVolume"),
                SaveErrorKind::Missing {
                    what: "VoxVolume component for captured body",
                    id: body_key.as_u64(),
                },
            ));
        };

        // 引用校验已经完成，直接复用本 body 的集合来做并集。
        let mut chunk_keys = snapshot_chunks.remove(body_key).unwrap_or_default();
        chunk_keys.extend(volume.chunks.keys().copied());
        for chunk_key in chunk_keys {
            // 只有玩家实际写过的块才导出内容；未编辑块由生成器按种子重算。
            let edited = dirty.is_none_or(|dirty| dirty.is_edited_for(Some(*body_key), &chunk_key));
            let content = if edited {
                export_chunk(volume, chunk_key, interner.inner())
            } else {
                None
            };
            let entities = snapshot.for_chunk(*body_key, chunk_key).to_vec();
            // 空记录不得写入（§3.1）：没有体素内容也没有实体就整条丢掉。
            if content.is_none() && entities.is_empty() {
                continue;
            }
            let record = ChunkRecord {
                generator_version,
                content,
                proposals: Vec::new(),
                entities,
            };
            regions
                .entry((*body_key, region_of(chunk_key)))
                .or_default()
                .chunks
                .insert(chunk_key, record);
        }
    }
    Ok(regions)
}

fn capture_meta(
    world: &World,
    seed: u64,
    world_tick: u64,
    next_stable_entity_id: u64,
    bodies: CapturedBodies,
) -> WorldMeta {
    let mut body_table: BTreeMap<BodyKey, BodyRecord> = BTreeMap::new();
    for (key, (_, record)) in bodies {
        body_table.insert(key, record);
    }

    // 参数表是可选资源：直接搭 World 的单测没有它，此时按「没有 mod / 没有覆盖」落盘。
    // 生产装配里 `CoreGame` 一定先插 `ParamTable`，所以真存档不会丢 mod 清单。
    let (mods, params) = match world.get_resource::<ParamTable>() {
        Some(table) => (
            table
                .mods()
                .map(|(id, version)| ModRecord {
                    id: id.to_string(),
                    version,
                })
                .collect(),
            table.world_values(),
        ),
        None => (Vec::new(), Vec::new()),
    };

    let actions = capture_actions(world);
    // 插件清单同理：装配过 profile 的会话有 `ActivePlugins`，直接搭 World 的单测没有。
    // 顺序原样写盘（不是字典序），读档要逐项比对。
    let plugins: Vec<String> = match world.get_resource::<super::ActivePlugins>() {
        Some(active) => active.ids().iter().map(|id| (*id).to_string()).collect(),
        None => Vec::new(),
    };

    WorldMeta {
        seed,
        world_tick,
        next_stable_entity_id,
        bodies: body_table,
        mods,
        params,
        actions,
        plugins,
        saved_with: current_saved_with(),
    }
}

fn capture_actions(world: &World) -> Vec<ActionRecord> {
    // 动作表同理：装配过 mod 的会话有 `ResolvedActions`，直接搭 World 的单测没有，写空表。
    match world.get_resource::<ResolvedActions>() {
        Some(resolved) => {
            let mut actions: Vec<ActionRecord> = resolved
                .table()
                .iter()
                .map(|def| ActionRecord {
                    name: def.name.to_string(),
                    action: def.action.0,
                    channel_bit: def.channel_bit,
                })
                .collect();
            actions.sort_by(|a, b| a.name.cmp(&b.name));
            actions
        }
        None => Vec::new(),
    }
}

pub(super) fn check_pending_writes(
    world: &World,
    store: &game_engine::save::SaveStore,
) -> Result<(), SaveError> {
    if store.config().read_only {
        return Ok(());
    }
    if store.dirty_count() == 0 {
        return check_save_health(world);
    }
    check_save_session(world)?;
    if world
        .get_resource::<game_engine::save::SaveConfig>()
        .is_some_and(|c| c.read_only || c.root != store.config().root)
    {
        return Err(rule_error("只读会话或存档根目录不一致，已阻止后台写入"));
    }
    read_target(
        &SavePaths::new(store.config().root.clone()),
        SlotRevision::expected(world),
        world.contains_resource::<RuleSaveSession>(),
    )
    .map(drop)
}

/// 屏障、后台卸载、直接写入共用只读预检。不能触发 .corrupt 备份。
fn read_target(
    paths: &SavePaths,
    expected: Option<SlotRevision>,
    rules: bool,
) -> Result<Option<(WorldMeta, FrozenWorld)>, SaveError> {
    if paths.is_read_only() || paths.is_quarantined(&paths.world_meta()) {
        return Err(rule_error("save target is read-only or quarantined"));
    }
    let check = SavePaths::read_only(paths.root().to_path_buf());
    let existing = match read_world_meta_with_frozen(&check) {
        // 保留旧 Auto 入口对损坏档的恢复策略。v3 始终要求预检成功。
        Err(error)
            if expected.is_none()
                && !rules
                && !error.kind().is_world_rejection()
                && !has_frozen_header(&check) =>
        {
            None
        }
        result => result?,
    };
    if check.is_quarantined(&check.world_meta()) {
        return Err(rule_error("recovery file is quarantined"));
    }
    if let Some(expected) = expected {
        let current = match &existing {
            Some((meta, frozen)) => SlotRevision::of(meta, frozen.as_ref())?,
            None => SlotRevision::default(),
        };
        expected.check(current)?;
    }
    // 仅已有 v3 档需要继续核对世界身份。
    match (existing, rules) {
        (None, _) | (Some((_, None)), false) => Ok(None),
        (Some((meta, Some(saved))), true) => Ok(Some((meta, saved))),
        _ => Err(rule_error("cannot switch save format in place")),
    }
}

/// 初次创建发布前的只读回验：在临时槽上走正式只读解码路径，核对刚写入的
/// 元数据摘要、完整 region 文件与 v3 冻结段；绝不修改/备份/回收任何文件。
///
/// `SavePaths::read_only` 保证读失败不会产生 `.corrupt` / `.recovered` /
/// quarantine 落盘。冻结段先与 capture 逐字节比对（含定义版本和指纹），再用
/// 现有规则预检接口验证必需段（旧七段、带 `core:identity` 的八段或含
/// `core:diagnostics` 的新布局）、固定步配置与引用一致性。
pub(super) fn validate_captured_slot(
    paths: &SavePaths,
    capture: &WorldCapture,
    expected_step: Option<std::time::Duration>,
) -> Result<(), SaveError> {
    let readback = |detail: &str| {
        SaveError::semantic(
            "publish.initial.readback",
            SaveErrorKind::Payload {
                what: "initial slot readback",
                detail: detail.to_string(),
            },
        )
    };
    let check = SavePaths::read_only(paths.root().to_path_buf());
    let Some((meta, frozen)) = read_world_meta_with_frozen(&check)? else {
        return Err(readback("world.meta missing after write"));
    };
    if meta != capture.meta {
        return Err(readback("world.meta differs from capture"));
    }
    match (&frozen, &capture.frozen) {
        (None, None) => {}
        (Some(saved), Some(expected)) => {
            check_identity(saved, expected)?;
            if saved.sections != expected.sections {
                return Err(rule_error(
                    "initial slot frozen sections differ from capture",
                ));
            }
            let mut checked = saved.clone();
            // 初始检查点可能带未完成的观察者出生意图；移除后按规范段预检。
            let _ = take_viewer_spawn(&mut checked)?;
            crate::rules::RuleCheckpoint::preflight_read_only(
                &checked,
                meta.world_tick,
                meta.next_stable_entity_id,
            )
            .map_err(|reason| rule_error(format!("initial slot frozen structure: {reason}")))?;
            if let Some(expected_step) = expected_step {
                let config =
                    crate::rules::RuleCheckpoint::frozen_summary(&checked).map_err(|reason| {
                        rule_error(format!("initial slot frozen config: {reason}"))
                    })?;
                if config.step != expected_step {
                    return Err(rule_error(format!(
                        "initial slot fixed step {:?} differs from running {:?}",
                        config.step, expected_step
                    )));
                }
            }
        }
        _ => {
            return Err(rule_error(
                "initial slot frozen presence differs from capture",
            ))
        }
    }
    for (&(body, region_key), expected) in &capture.regions {
        let anchor = region_anchor_of(body, region_key, expected)?;
        let actual = read_region(&check, body, anchor)?
            .ok_or_else(|| readback("region missing after write"))?;
        if actual != *expected {
            return Err(readback("region differs from capture"));
        }
    }
    Ok(())
}

impl WorldCapture {
    pub(super) fn check_target(&self, paths: &SavePaths) -> Result<(), SaveError> {
        let existing = read_target(paths, self.expected, self.frozen.is_some())?;
        if let (Some((meta, old)), Some(new)) = (existing, &self.frozen) {
            check_identity(&old, new)?;
            if meta.seed != self.meta.seed
                || meta.mods != self.meta.mods
                || meta.plugins != self.meta.plugins
                || meta.actions != self.meta.actions
                || meta.params != self.meta.params
            {
                return Err(rule_error("target world identity mismatch"));
            }
        }
        Ok(())
    }
}

/// 落盘：**先**按 `BTreeMap` 顺序写完所有 region，**全部成功**后才写 `world.meta`。
///
/// 崩溃一致性（§5）：region 先落、meta 后落，所以磁盘上永远不会出现「meta 指向
/// 不存在的 region」；最坏情况是孤儿 region 文件，可被下次写入覆盖。
///
/// **写失败回滚**：任意一个 region 写失败（磁盘满 / 权限 / IO 错误）或 meta 写失败，
/// 本次已覆盖的 region 都会按写前内容写回，meta 保持旧版本——磁盘停在「完整的旧
/// 存档」，不会出现一半旧一半新。进程在写入中途崩溃仍是残留窗口：region 先落、
/// meta 后落，崩溃后可能留下新版本 region + 旧 meta；读档侧的生成器版本校验会
/// 拒绝这种混合档，而不是把旧地形静默重新生成。
///
/// **region 键的口径**：`regions` 的键是 §1 的 region 键（逐轴 `div_euclid(4)`），
/// 而 `store::write_region` 的第三个参数吃的是**块键**——它自己再 `region_of` 一次
/// 得到文件名。所以这里传该 region 里最小的块键（`region_of(块键) == 键`，文件名
/// 恰好是 region 键）；直接传 region 键会被再除一次，region 索引 ≥ 2 时落错文件。
///
/// **为什么必须合并写**：SaveNow 是「当前已加载块」的快照，而一个 region 文件里
/// 还可能有更早卸载时由流式层写入的块（整块内容 + 实体都写进同一个文件）。如果
/// 按 capture 整文件重写，那些已卸载块的记录就会被抹掉——静默丢失存档。所以写
/// 每个 region 前先 `read_region`，把磁盘上已有、本次 capture 没覆盖的块原样保留
///（capture 里的块优先）；文件不存在时行为与以前一致。
///
/// **并发前提**：调用方必须先做 `SaveStore::quiesce`（见 `world/save_plugin.rs`
/// 的 `save_now_system`），否则在途的「读旧 region -> 整文件覆盖」写会与本函数
/// 竞争：后台那条写可能在 SaveNow 之后落地，用旧内容盖掉这里刚写下的块。
pub fn write_capture(paths: &SavePaths, capture: &WorldCapture) -> Result<(), SaveError> {
    capture.check_target(paths)?;
    // 删除也可能是该 region 唯一的变更。回滚和写入都要用块键，不能再除一次。
    let mut anchors = BTreeMap::new();
    for (&(body, region), file) in &capture.regions {
        anchors.insert((body, region), region_anchor_of(body, region, file)?);
    }
    for &(body, key) in &capture.deletions {
        anchors.entry((body, region_of(key))).or_insert(key);
    }
    let mut prior = Vec::new();
    let mut updates = Vec::new();
    for ((body, region), anchor) in anchors {
        let old = read_region(paths, body, anchor)?;
        let mut merged = old.clone().unwrap_or_default();
        merged.chunks.retain(|key, record| {
            if capture.deletions.contains(&(body, *key)) {
                record.entities.clear();
            }
            !record.is_empty()
        });
        if let Some(file) = capture.regions.get(&(body, region)) {
            for (&key, record) in &file.chunks {
                // 只采集到实体时，原来的地形或提案仍然有效。
                if record.content.is_none() && record.proposals.is_empty() {
                    if let Some(previous) = merged.chunks.get_mut(&key) {
                        previous.entities.clone_from(&record.entities);
                        continue;
                    }
                }
                merged.chunks.insert(key, record.clone());
            }
        } else if old.as_ref().is_none_or(|file| *file == merged) {
            continue;
        }
        prior.push((body, anchor, old));
        updates.push(merged);
    }
    let mut written = 0usize;
    let result = (|| -> Result<(), SaveError> {
        if capture.expected.is_some() {
            capture.check_target(paths)?;
        }
        for ((body, anchor, _), file) in prior.iter().zip(&updates) {
            write_region(paths, *body, *anchor, file)?;
            written += 1;
        }
        if written != 0 && capture.expected.is_some() {
            capture.check_target(paths)?;
        }
        write_world_meta_with_frozen(paths, &capture.meta, capture.frozen.as_ref())?;
        Ok(())
    })();

    if let Err(err) = &result {
        let failed = written.min(prior.len());
        rollback_regions(paths, &prior[..failed]);
        warn!(
            error = %err,
            rolled_back = failed,
            "存档写入失败：已把本次覆盖的 region 写回旧内容，world.meta 未改动"
        );
    }
    result
}

/// 校验并取出一个 region 文件的锚点块键（§1：region 键 == 其块键的 region_of）。
fn region_anchor_of(
    body: BodyKey,
    region_key: ChunkKey,
    file: &RegionFile,
) -> Result<ChunkKey, SaveError> {
    let Some(anchor) = file.chunks.keys().next().copied() else {
        return Err(SaveError::semantic(
            format!("write_capture.region[{body:?},{region_key:?}]"),
            SaveErrorKind::InvalidCombination {
                what: "empty RegionFile in WorldCapture (采集不会产生空 region)",
            },
        ));
    };
    debug_assert_eq!(
        region_of(anchor),
        region_key,
        "WorldCapture 的 region 键必须是其块键的 region_of"
    );
    Ok(anchor)
}

/// 把本次已写入的 region 按写入前的状态恢复（尽力而为，逐条 warn）。
///
/// 恢复顺序与写入相反：后写的先还原。旧内容存在就整文件写回（仍走原子写与
/// 恢复文件粘性规则）；旧内容不存在就删掉本次新建的文件。
fn rollback_regions(paths: &SavePaths, written: &[(BodyKey, ChunkKey, Option<RegionFile>)]) {
    for (body, anchor, previous) in written.iter().rev() {
        let outcome = match previous {
            Some(file) => write_region(paths, *body, *anchor, file).map(|_| ()),
            None => remove_region_files(paths, *body, *anchor),
        };
        if let Err(err) = outcome {
            warn!(
                error = %err,
                body = ?body,
                anchor = ?anchor,
                "回滚 region 失败：磁盘上可能保留本次写入的内容（world.meta 仍是旧版本）"
            );
        }
    }
}

/// 删除一个本次新建的 region 文件（主文件与恢复文件都删）。
fn remove_region_files(
    paths: &SavePaths,
    body: BodyKey,
    anchor: ChunkKey,
) -> Result<(), SaveError> {
    let main = paths.region(body, anchor);
    for file in [main.clone(), paths.recovered(&main)] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(SaveError::semantic(
                    file.display().to_string(),
                    SaveErrorKind::Io {
                        stage: "remove",
                        kind: err.kind(),
                        raw: err.raw_os_error(),
                    },
                ));
            }
        }
    }
    Ok(())
}

/// 缺资源：`what` 里写清是哪个 Resource，`path` 定位到采集阶段。
fn missing_resource(what: &'static str) -> SaveError {
    SaveError::semantic(
        format!("capture.resources.{what}"),
        SaveErrorKind::Missing {
            what: "required resource for world capture",
            id: 0,
        },
    )
}

/// 单个 body 的 [`BodyRecord`]。
///
/// 岛的语义权威是 [`IslandRegistry`]（命中优先）；没命中就必须有 `Body` 组件，
/// 否则返回 Err —— 一个带稳定 ID 和体素、却没有语义的 body 不能猜。
fn body_record(
    entity: Entity,
    key: BodyKey,
    volume: &VoxVolume,
    body: Option<&Body>,
    islands: &IslandRegistry,
) -> Result<BodyRecord, SaveError> {
    let voxel_size = volume.voxel_size.to_bits();
    if voxel_size <= 0 {
        return Err(SaveError::semantic(
            format!("capture.body[{entity:?}].voxel_size"),
            SaveErrorKind::InvalidValue {
                what: "body voxel_size (must be positive)",
                value: voxel_size,
            },
        ));
    }

    // 注册表命中：岛的一切语义以注册表为准（drift / anchored / biome）。
    if let Some(island) = islands.get(IslandId(key.as_u64())) {
        return Ok(BodyRecord {
            id: key,
            kind: SaveBodyKind::Island,
            // §2：非 Structure 的 attach_tag 必须是 Free（写侧 codec 会拒绝 World）。
            attach: AttachTag::Free,
            biome: island.biome.0,
            anchored: u8::from(island.anchored),
            voxel_size,
            drift: [
                island.drift.x.to_bits(),
                island.drift.y.to_bits(),
                island.drift.z.to_bits(),
            ],
            attach_to: BodyKey::INVALID,
        });
    }

    let Some(body) = body else {
        return Err(SaveError::semantic(
            format!("capture.body[{entity:?}]"),
            SaveErrorKind::Missing {
                what: "Body component for voxel body outside IslandRegistry",
                id: key.as_u64(),
            },
        ));
    };

    let (kind, attach, attach_to, biome, anchored, drift) = match body.kind {
        // 注册表没条目但组件说是岛：组件是唯一真相，drift 没有来源，写 0。
        BodyKind::Island { anchored, biome } => (
            SaveBodyKind::Island,
            AttachTag::Free,
            BodyKey::INVALID,
            biome.0,
            u8::from(anchored),
            [0_i64; 3],
        ),
        BodyKind::Ship => (
            SaveBodyKind::Ship,
            AttachTag::Free,
            BodyKey::INVALID,
            0,
            0,
            [0_i64; 3],
        ),
        BodyKind::Structure { attach } => {
            let (tag, target) = match attach {
                Attachment::World => (AttachTag::World, BodyKey::INVALID),
                Attachment::Body(stable) => (AttachTag::Body, BodyKey::new(stable)),
                Attachment::Free => (AttachTag::Free, BodyKey::INVALID),
            };
            if tag == AttachTag::Body && !target.is_valid() {
                return Err(SaveError::semantic(
                    format!("capture.body[{entity:?}].attach"),
                    SaveErrorKind::InvalidValue {
                        what: "structure attach body",
                        value: 0,
                    },
                ));
            }
            (SaveBodyKind::Structure, tag, target, 0, 0, [0_i64; 3])
        }
        BodyKind::Automaton => (
            SaveBodyKind::Automaton,
            AttachTag::Free,
            BodyKey::INVALID,
            0,
            0,
            [0_i64; 3],
        ),
    };

    Ok(BodyRecord {
        id: key,
        kind,
        attach,
        biome,
        anchored,
        voxel_size,
        drift,
        attach_to,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use game_engine::identity::StableEntityIndex;
    use game_engine::math::{FixedPoint, Vec3F};
    use game_engine::residency::ChunkAnchor;
    use game_engine::save::{read_region, read_world_meta, Persist};
    use game_engine::voxel::{MaxDepth, VoxOpsBulkWrite, VoxTree, VoxelBox, CHUNK_DEPTH};

    use crate::static_data::voxel::BiomeId;
    use crate::voxel::body::spawn_island_entity;

    /// 采集需要的全部资源：插件在真实 App 里注册它们，测试里手工插入。
    fn test_world(seed: u64) -> World {
        let mut world = World::new();
        world.insert_resource(WorldSeed(seed));
        world.insert_resource(IslandRegistry::new());
        world.insert_resource(StableIdAllocator::default());
        world.insert_resource(StableEntityIndex::default());
        world.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
        world.insert_resource(PersistRegistry::new());
        world.insert_resource(OpaqueComponents::default());
        world
    }

    /// 造一个"实心"块并挂到 volume 上（用世界里的 interner，导出的字节才认得出节点）。
    fn insert_filled_chunk(world: &mut World, volume: &mut VoxVolume, key: ChunkKey, value: u8) {
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        {
            let mut interner = world.resource_mut::<VoxelInterner>();
            tree.fill(interner.inner_mut(), value);
        }
        volume.insert_chunk(key, tree);
    }

    /// `std::env::temp_dir` 下的唯一子目录；Drop 时整棵删掉。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时钟早于 UNIX_EPOCH")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ecs_game_world_save_{tag}_{}_{nanos}_{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 只挂一个带一个块的岛 body（岛走唯一生成入口）。
    fn spawn_island_with_chunks(
        world: &mut World,
        drift: Vec3F,
        anchored: bool,
        biome: BiomeId,
        chunks: &[ChunkKey],
    ) -> (Entity, BodyKey) {
        let (entity, island_id) = spawn_island_entity(world, drift, anchored, biome);
        let mut volume = VoxVolume::new(FixedPoint::from_num(1));
        for (index, chunk) in chunks.iter().enumerate() {
            insert_filled_chunk(
                world,
                &mut volume,
                *chunk,
                u8::try_from(index + 1).unwrap_or(1),
            );
        }
        world.entity_mut(entity).insert(volume);
        (entity, BodyKey::from(island_id))
    }

    #[test]
    fn empty_world_captures_meta_only() {
        let mut world = test_world(7);
        world.resource_mut::<StableIdAllocator>().restore(41);

        let capture = capture_world(&mut world, 99, 3).expect("空世界也必须能采集");

        assert_eq!(
            capture.meta,
            WorldMeta {
                seed: 7,
                world_tick: 99,
                next_stable_entity_id: 41,
                bodies: BTreeMap::new(),
                mods: Vec::new(),
                params: Vec::new(),
                actions: Vec::new(),
                plugins: Vec::new(),
                saved_with: current_saved_with(),
            }
        );
        assert!(capture.regions.is_empty(), "空世界不产生 region");
    }

    #[test]
    fn island_body_captures_record_and_chunks() {
        const TICK: u64 = 1234;
        const GENERATOR_VERSION: u32 = 9;

        let mut world = test_world(0x5EED);
        world.resource_mut::<StableIdAllocator>().restore(100);

        let drift = Vec3F::new(
            FixedPoint::from_num(3),
            FixedPoint::from_num(-4),
            FixedPoint::from_num(5),
        );
        let (island_entity, island_id) = spawn_island_entity(&mut world, drift, true, BiomeId(3));
        let body_key = BodyKey::from(island_id);

        let chunk_a = ChunkKey::new(0, 0, 0);
        let chunk_b = ChunkKey::new(1, 0, 0);
        // 只在快照里、不在 volume 里的块：内容必须是 None，但记录要留下。
        let chunk_c = ChunkKey::new(2, 0, 0);

        let mut volume = VoxVolume::new(FixedPoint::from_num(2));
        insert_filled_chunk(&mut world, &mut volume, chunk_a, 1);
        insert_filled_chunk(&mut world, &mut volume, chunk_b, 2);
        world.entity_mut(island_entity).insert(volume);

        let entity_in_a = world.resource_mut::<StableIdAllocator>().allocate();
        world.spawn((
            entity_in_a,
            Persist {
                prototype_type_id: 7,
            },
            ChunkAnchor::new(body_key, chunk_a),
        ));
        let entity_in_c = world.resource_mut::<StableIdAllocator>().allocate();
        world.spawn((
            entity_in_c,
            Persist {
                prototype_type_id: 8,
            },
            ChunkAnchor::new(body_key, chunk_c),
        ));

        let capture = capture_world(&mut world, TICK, GENERATOR_VERSION).expect("采集成功");

        assert_eq!(capture.meta.seed, 0x5EED);
        assert_eq!(capture.meta.world_tick, TICK);
        assert_eq!(capture.meta.next_stable_entity_id, 103, "岛 + 2 个实体");
        assert_eq!(capture.meta.bodies.len(), 1);

        let record = capture
            .meta
            .bodies
            .get(&body_key)
            .expect("岛 body 必须在表里");
        assert_eq!(record.id, body_key);
        assert_eq!(record.kind, SaveBodyKind::Island);
        // §2：只有 Structure 可以 attach_tag != Free，岛写 Free（raw 编码会拒绝 World）。
        assert_eq!(record.attach, AttachTag::Free);
        assert_eq!(record.attach_to, BodyKey::INVALID);
        assert_eq!(record.anchored, 1);
        assert_eq!(record.biome, 3);
        assert_eq!(record.voxel_size, FixedPoint::from_num(2).to_bits());
        assert_eq!(
            record.drift,
            [drift.x.to_bits(), drift.y.to_bits(), drift.z.to_bits()],
            "drift 必须是定点位模式，不是浮点"
        );

        assert_eq!(capture.regions.len(), 1, "三个块同属一个 region");
        let region = capture
            .regions
            .get(&(body_key, region_of(chunk_a)))
            .expect("region 必须存在");
        let keys: Vec<ChunkKey> = region.chunks.keys().copied().collect();
        assert_eq!(
            keys,
            vec![chunk_a, chunk_b, chunk_c],
            "空块不出现、块键升序"
        );

        let a = region.chunks.get(&chunk_a).expect("chunk_a");
        assert_eq!(a.generator_version, GENERATOR_VERSION);
        assert!(a.content.is_some(), "有体素的块必须带 content");
        assert_eq!(a.entities.len(), 1);
        assert_eq!(a.entities[0].stable_entity_id, entity_in_a.0);
        assert!(a.proposals.is_empty(), "采集不产生提案");

        let b = region.chunks.get(&chunk_b).expect("chunk_b");
        assert!(b.content.is_some());
        assert!(b.entities.is_empty(), "只有体素的块也要留记录");

        let c = region.chunks.get(&chunk_c).expect("只有实体的块必须留记录");
        assert!(c.content.is_none(), "块不在 volume 里就没有 content");
        assert_eq!(c.entities.len(), 1);
        assert_eq!(c.entities[0].stable_entity_id, entity_in_c.0);
    }

    #[test]
    fn capture_world_writes_content_only_for_edited_chunks() {
        let mut world = test_world(0xE11);
        world.insert_resource(VoxelDirtySet::default());

        let edited = ChunkKey::new(0, 0, 0);
        let unedited = ChunkKey::new(1, 0, 0);
        // 两块都真的在 volume 里，只有 edited 标过编辑。
        let (_, body_key) = spawn_island_with_chunks(
            &mut world,
            Vec3F::new(
                FixedPoint::from_num(0),
                FixedPoint::from_num(0),
                FixedPoint::from_num(0),
            ),
            false,
            BiomeId(0),
            &[edited, unedited],
        );
        world.resource_mut::<VoxelDirtySet>().mark_edited_for(
            Some(body_key),
            edited,
            VoxelBox::FULL,
        );

        let capture = capture_world(&mut world, 7, 1).expect("采集必须成功");

        let region = capture
            .regions
            .values()
            .next()
            .expect("已编辑块必须产生 region");
        assert_eq!(
            region.chunks.keys().copied().collect::<Vec<_>>(),
            vec![edited],
            "未编辑块不得产生记录（BTreeMap 升序）"
        );
        assert!(
            region.chunks[&edited].content.is_some(),
            "已编辑块必须带 content"
        );
        assert!(region.chunks[&edited].entities.is_empty(), "测试块没有实体");
        assert!(
            capture
                .regions
                .values()
                .all(|region| !region.chunks.contains_key(&unedited)),
            "未编辑且无实体的块不得写进任何 region"
        );
        assert_eq!(
            capture.meta.bodies.keys().copied().collect::<Vec<_>>(),
            vec![body_key]
        );
    }

    #[test]
    fn capture_is_deterministic() {
        let mut world = test_world(11);
        let (_, body_key) = spawn_island_with_chunks(
            &mut world,
            Vec3F::new(
                FixedPoint::from_num(-1),
                FixedPoint::from_num(2),
                FixedPoint::from_num(0),
            ),
            false,
            BiomeId(4),
            &[ChunkKey::new(0, 0, 0), ChunkKey::new(0, 1, 0)],
        );
        let stable = world.resource_mut::<StableIdAllocator>().allocate();
        world.spawn((
            stable,
            Persist {
                prototype_type_id: 3,
            },
            ChunkAnchor::new(body_key, ChunkKey::new(0, 1, 0)),
        ));

        let first = capture_world(&mut world, 5, 1).expect("第一次采集");
        let second = capture_world(&mut world, 5, 1).expect("第二次采集");

        assert_eq!(first.meta, second.meta, "WorldMeta 必须逐字段相等");
        assert_eq!(first.regions, second.regions, "regions 必须逐字节相等");
        assert_eq!(first, second);
    }

    #[test]
    fn capture_world_rejects_new_simulation_host_before_collecting() {
        for use_compiled_host in [false, true] {
            let mut world = test_world(0x51A7);
            world.resource_mut::<StableIdAllocator>().restore(50);
            let (_, body_key) = spawn_island_with_chunks(
                &mut world,
                Vec3F::ZERO,
                true,
                BiomeId(1),
                &[ChunkKey::ZERO],
            );
            let stable = world.resource_mut::<StableIdAllocator>().allocate();
            world.spawn((
                stable,
                Persist {
                    prototype_type_id: 3,
                },
                ChunkAnchor::new(body_key, ChunkKey::ZERO),
            ));
            if use_compiled_host {
                world.insert_resource(
                    crate::simulation_rules::CompiledSurvivalHost::builtin()
                        .expect("内置生存宿主应编译成功"),
                );
            } else {
                world.insert_resource(SimulationState::default());
            }
            let next_before = world.resource::<StableIdAllocator>().next_id();
            let entities_before = world.iter_entities().count();

            let error = capture_world(&mut world, 12, 3)
                .expect_err("新版宿主安装后旧采集路径必须 fail closed");
            assert_eq!(error.kind().code(), "save.unsupported");
            assert!(error.kind().is_world_rejection());
            assert_eq!(error.path(), "world.legacy_save");
            assert!(
                error.to_string().contains("SimulationState")
                    || error.to_string().contains("CompiledSurvivalHost"),
                "{error}"
            );
            assert_eq!(
                world.resource::<StableIdAllocator>().next_id(),
                next_before,
                "采集拒绝不得推进发号器"
            );
            assert_eq!(
                world.iter_entities().count(),
                entities_before,
                "采集拒绝不得增删实体"
            );
            assert!(
                !world.contains_resource::<EntityChunks>(),
                "拒绝必须在登记实体归属之前返回"
            );
        }
    }

    #[test]
    fn capture_world_rejects_replica_and_readonly_roles_without_rules() {
        for (role, expected) in [
            (SimulationRole::ClientReplica, "replica"),
            (SimulationRole::ReadOnly, "read-only"),
        ] {
            let mut world = test_world(0xA11);
            world.insert_resource(role);
            let error =
                capture_world(&mut world, 1, 1).expect_err("无规则世界也必须拒绝副本与只读角色");
            assert_eq!(error.path(), "world.rules");
            assert!(error.to_string().contains(expected), "{role:?}: {error}");
            assert!(
                !world.contains_resource::<EntityChunks>(),
                "角色拒绝必须在登记实体归属之前返回"
            );
        }
        for role in [
            None,
            Some(SimulationRole::OfflineAuthority),
            Some(SimulationRole::ServerAuthority),
        ] {
            let mut world = test_world(0xA11);
            if let Some(role) = role {
                world.insert_resource(role);
            }
            capture_world(&mut world, 1, 1)
                .expect("合法无规则权威（含未显式设置角色）仍必须可以采集");
        }
    }

    #[test]
    fn voxel_body_without_body_component_is_an_error() {
        let mut world = test_world(1);
        let stable = world.resource_mut::<StableIdAllocator>().allocate();
        let mut volume = VoxVolume::new(FixedPoint::from_num(1));
        insert_filled_chunk(&mut world, &mut volume, ChunkKey::ZERO, 1);
        // 有稳定 ID + 体素，但没有 Body，也不在 IslandRegistry 里。
        world.spawn((stable, volume));

        let err = capture_world(&mut world, 0, 1).expect_err("缺 Body 语义必须报错");

        match err.kind() {
            SaveErrorKind::Missing { what, id } => {
                assert!(what.contains("Body"), "错误里要写清缺什么：{what}");
                assert_eq!(*id, stable.0, "错误里要带上是哪个稳定 ID");
            }
            other => panic!("期望 SaveErrorKind::Missing，得到 {other:?}"),
        }
        assert!(
            err.path().contains("capture.body"),
            "路径要能定位到 body：{}",
            err.path()
        );
    }

    #[test]
    fn write_capture_round_trips_through_disk() {
        let mut world = test_world(0xABCD);
        let (_, body_key) = spawn_island_with_chunks(
            &mut world,
            Vec3F::new(
                FixedPoint::from_num(1),
                FixedPoint::from_num(1),
                FixedPoint::from_num(1),
            ),
            true,
            BiomeId(2),
            &[ChunkKey::new(0, 0, 0), ChunkKey::new(4, 0, 0)],
        );
        let stable = world.resource_mut::<StableIdAllocator>().allocate();
        world.spawn((
            stable,
            Persist {
                prototype_type_id: 5,
            },
            ChunkAnchor::new(body_key, ChunkKey::new(0, 0, 0)),
        ));

        let capture = capture_world(&mut world, 8, 2).expect("采集成功");
        let dir = TempDir::new("round_trip");
        let paths = SavePaths::new(dir.path());

        write_capture(&paths, &capture).expect("落盘成功");

        assert!(paths.world_meta().exists(), "world.meta 必须存在");
        assert_eq!(
            read_world_meta(&paths).expect("读 meta"),
            Some(capture.meta.clone()),
            "meta 往返必须逐字段相等"
        );
        assert!(!capture.regions.is_empty());
        for ((body, region_key), file) in &capture.regions {
            // read_region 的键同样是"region 里的块键"（内部再 region_of）。
            let anchor = *file.chunks.keys().next().expect("采集不会产生空 region");
            assert_eq!(region_of(anchor), *region_key);
            assert_eq!(
                read_region(&paths, *body, anchor)
                    .expect("读 region")
                    .as_ref(),
                Some(file),
                "region ({body:?}, {region_key:?}) 往返必须逐字段相等"
            );
        }
    }

    /// 磁盘上已有的、与 capture 无关的块记录；marker 区分不同版本。
    fn stored_record(marker: u8) -> ChunkRecord {
        ChunkRecord {
            generator_version: 3,
            content: Some(vec![marker; 4]),
            proposals: Vec::new(),
            entities: Vec::new(),
        }
    }

    #[test]
    fn write_capture_preserves_records_not_in_capture() {
        let chunk_a = ChunkKey::new(0, 0, 0);
        let chunk_b = ChunkKey::new(1, 0, 0); // 与 A 同 region
        let mut world = test_world(0xC0FFEE);
        let (_, body_key) =
            spawn_island_with_chunks(&mut world, Vec3F::ZERO, true, BiomeId(1), &[chunk_a]);
        let capture = capture_world(&mut world, 3, 1).expect("采集成功");
        let captured_a = capture.regions[&(body_key, region_of(chunk_a))].chunks[&chunk_a].clone();

        // 磁盘上先有一个更完整的旧 region：A 是旧版本，B 是 capture 完全没采集到的块
        //（现实中是更早卸载时由流式层写进去的）。
        let dir = TempDir::new("merge_keep");
        let paths = SavePaths::new(dir.path());
        let mut existing = RegionFile::default();
        existing.chunks.insert(chunk_a, stored_record(9));
        existing.chunks.insert(chunk_b, stored_record(7));
        write_region(&paths, body_key, chunk_a, &existing).expect("预写旧 region");

        write_capture(&paths, &capture).expect("合并落盘成功");

        let merged = read_region(&paths, body_key, chunk_a)
            .expect("读 region")
            .expect("region 必须存在");
        assert_eq!(
            merged.chunks.get(&chunk_a),
            Some(&captured_a),
            "capture 里的块优先，不能被磁盘旧版本盖住"
        );
        assert_eq!(
            merged.chunks.get(&chunk_b),
            Some(&stored_record(7)),
            "磁盘上已有、本次没采集到的块必须原样保留"
        );
        assert_eq!(merged.chunks.len(), 2, "不能多也不能少");
    }

    #[test]
    fn write_capture_replaces_record_when_capture_has_same_chunk() {
        let chunk_a = ChunkKey::new(0, 0, 0);
        let mut world = test_world(0xBEEF);
        let (_, body_key) =
            spawn_island_with_chunks(&mut world, Vec3F::ZERO, true, BiomeId(1), &[chunk_a]);
        let capture = capture_world(&mut world, 4, 1).expect("采集成功");
        let captured_a = capture.regions[&(body_key, region_of(chunk_a))].chunks[&chunk_a].clone();

        let dir = TempDir::new("merge_replace");
        let paths = SavePaths::new(dir.path());
        let mut existing = RegionFile::default();
        existing.chunks.insert(chunk_a, stored_record(9));
        write_region(&paths, body_key, chunk_a, &existing).expect("预写旧 region");

        write_capture(&paths, &capture).expect("落盘成功");

        let merged = read_region(&paths, body_key, chunk_a)
            .expect("读 region")
            .expect("region 必须存在");
        assert_eq!(
            merged.chunks.get(&chunk_a),
            Some(&captured_a),
            "同块必须用 capture 的新内容覆盖磁盘旧内容"
        );
        assert_ne!(
            merged.chunks.get(&chunk_a),
            Some(&stored_record(9)),
            "覆盖后不能残留旧内容"
        );
    }

    #[test]
    fn write_capture_creates_region_when_missing() {
        let chunk_a = ChunkKey::new(0, 0, 0);
        let mut world = test_world(0x1234);
        let (_, body_key) =
            spawn_island_with_chunks(&mut world, Vec3F::ZERO, true, BiomeId(1), &[chunk_a]);
        let capture = capture_world(&mut world, 5, 1).expect("采集成功");
        let dir = TempDir::new("merge_new");
        let paths = SavePaths::new(dir.path());
        assert!(
            !paths.region(body_key, chunk_a).exists(),
            "前提：目标 region 文件不存在"
        );

        write_capture(&paths, &capture).expect("没有旧文件时照常创建");

        let written = read_region(&paths, body_key, chunk_a)
            .expect("读 region")
            .expect("region 必须被创建");
        assert_eq!(
            written.chunks.get(&chunk_a),
            capture.regions[&(body_key, region_of(chunk_a))]
                .chunks
                .get(&chunk_a),
            "没有旧文件时内容应完全来自 capture"
        );
    }

    /// 把某个 region 的 `.tmp` 占成目录：create_tmp 的 create_new 撞 EEXIST 后
    /// remove_file 撞 EISDIR，write_atomic 必在改名之前失败，且目标文件保持原样。
    fn block_region_tmp(paths: &SavePaths, body: BodyKey, chunk: ChunkKey) {
        let mut tmp = paths.region(body, chunk).into_os_string();
        tmp.push(".tmp");
        std::fs::create_dir_all(PathBuf::from(tmp)).expect("占位 .tmp 目录");
    }

    fn unblock_region_tmp(paths: &SavePaths, body: BodyKey, chunk: ChunkKey) {
        let mut tmp = paths.region(body, chunk).into_os_string();
        tmp.push(".tmp");
        std::fs::remove_dir_all(PathBuf::from(tmp)).expect("移除占位 .tmp 目录");
    }

    #[test]
    fn write_capture_rolls_back_every_region_written_before_the_failure() {
        let chunk_a = ChunkKey::new(0, 0, 0); // region (0,0,0)，先写
        let chunk_b = ChunkKey::new(4, 0, 0); // region (1,0,0)，注入失败
        let mut world = test_world(0x5A5A);
        let (_, body_key) = spawn_island_with_chunks(
            &mut world,
            Vec3F::ZERO,
            true,
            BiomeId(1),
            &[chunk_a, chunk_b],
        );
        let first = capture_world(&mut world, 1, 1).expect("采集成功");
        let dir = TempDir::new("rollback_regions");
        let paths = SavePaths::new(dir.path());
        write_capture(&paths, &first).expect("首次落盘");

        let old_a = std::fs::read(paths.region(body_key, chunk_a)).expect("旧 region A");
        let old_b = std::fs::read(paths.region(body_key, chunk_b)).expect("旧 region B");
        let old_meta = std::fs::read(paths.world_meta()).expect("旧 world.meta");

        // 第二份快照和第一份内容不同（世界 tick 前进），否则回滚断言无从区分。
        let second = capture_world(&mut world, 9, 1).expect("采集成功");

        // 一、已存在的 region：先写的 A 被覆盖后，B 失败必须把 A 写回旧内容。
        block_region_tmp(&paths, body_key, chunk_b);
        let err = write_capture(&paths, &second).expect_err("B 的 tmp 被占住时必须报错");
        assert_eq!(
            err.kind().code(),
            "save.io",
            "写失败要保留可诊断的 IO 错误码：{err}"
        );
        assert_eq!(
            std::fs::read(paths.region(body_key, chunk_a)).expect("读 A"),
            old_a,
            "失败后 A 必须是写前的内容（完整旧存档）"
        );
        assert_eq!(
            std::fs::read(paths.region(body_key, chunk_b)).expect("读 B"),
            old_b,
            "失败点自己的目标文件必须保持原样"
        );
        assert_eq!(
            std::fs::read(paths.world_meta()).expect("读 meta"),
            old_meta,
            "region 失败时 world.meta 必须保持旧版本"
        );

        // 二、本次新建的 region：先写的 A 被删掉，不能让半份新档留在磁盘上。
        unblock_region_tmp(&paths, body_key, chunk_b);
        std::fs::remove_file(paths.region(body_key, chunk_a)).expect("删掉 A 模拟磁盘缺 region");
        block_region_tmp(&paths, body_key, chunk_b);
        write_capture(&paths, &second).expect_err("B 仍被占住时必须报错");
        assert!(
            !paths.region(body_key, chunk_a).exists(),
            "回滚必须删掉本次新建的 region 文件"
        );
        assert_eq!(
            std::fs::read(paths.region(body_key, chunk_b)).expect("读 B"),
            old_b,
            "失败点自己的目标文件仍须保持原样"
        );
        assert_eq!(
            std::fs::read(paths.world_meta()).expect("读 meta"),
            old_meta,
            "新建 region 回滚时 world.meta 仍必须是旧版本"
        );

        // 三、故障排除后同一份快照能完整落地：回滚不会把存档卡死。
        unblock_region_tmp(&paths, body_key, chunk_b);
        write_capture(&paths, &second).expect("故障排除后必须能重新落盘");
        assert_eq!(
            read_world_meta(&paths).expect("读 meta"),
            Some(second.meta.clone()),
            "重放成功后 meta 必须换成新版本"
        );
        assert!(paths.region(body_key, chunk_a).is_file());
        assert!(paths.region(body_key, chunk_b).is_file());
        assert!(
            read_region(&paths, body_key, chunk_a)
                .expect("读 A")
                .is_some(),
            "重放成功后新 region 必须存在"
        );
    }

    #[test]
    fn move_then_death_clears_entity_only_chunks_and_retries_failed_move() {
        let dir = TempDir::new("move_death");
        let paths = SavePaths::new(dir.path());
        let mut world = test_world(17);
        world
            .resource_mut::<PersistRegistry>()
            .register::<Persist>()
            .unwrap();
        let (_, body) = spawn_island_with_chunks(&mut world, Vec3F::ZERO, true, BiomeId(1), &[]);
        let old = ChunkKey::new(-9, 0, 0);
        let new = ChunkKey::new(8, 0, 0);
        let id = world.resource_mut::<StableIdAllocator>().allocate();
        let entity = world
            .spawn((
                id,
                Persist {
                    prototype_type_id: 7,
                },
                ChunkAnchor::new(body, old),
            ))
            .id();
        write_capture(&paths, &capture_world(&mut world, 1, 1).unwrap()).unwrap();
        let original = std::fs::read(paths.region(body, old)).unwrap();
        world.entity_mut(entity).insert(ChunkAnchor::new(body, new));
        block_region_tmp(&paths, body, new);
        write_capture(&paths, &capture_world(&mut world, 2, 1).unwrap()).unwrap_err();
        assert_eq!(std::fs::read(paths.region(body, old)).unwrap(), original);
        unblock_region_tmp(&paths, body, new);
        let moved = capture_world(&mut world, 3, 1).unwrap();
        assert!(moved.deletions.contains(&(body, old)));
        write_capture(&paths, &moved).unwrap();
        assert!(read_region(&paths, body, old).unwrap().unwrap().is_empty());
        let mut loaded = test_world(0);
        loaded
            .resource_mut::<PersistRegistry>()
            .register::<Persist>()
            .unwrap();
        let info = crate::world::load_world(&mut loaded, &paths, 1)
            .unwrap()
            .unwrap();
        assert_eq!(info.stats.entities, 1);
        let restored = loaded.resource::<StableEntityIndex>().entity(id).unwrap();
        assert_eq!(loaded.get::<ChunkAnchor>(restored).unwrap().chunk, new);
        loaded.despawn(restored);
        write_capture(&paths, &capture_world(&mut loaded, 4, 1).unwrap()).unwrap();
        let info = crate::world::load_world(&mut test_world(0), &paths, 1)
            .unwrap()
            .unwrap();
        assert_eq!(info.stats.entities, 0);
        assert_eq!(info.stats.chunks, 0);
    }

    #[test]
    fn empty_owned_chunks_keep_terrain_and_proposals_but_unloaded_entities_survive() {
        let dir = TempDir::new("empty_owned");
        let paths = SavePaths::new(dir.path());
        let mut world = test_world(18);
        let keys = [
            ChunkKey::ZERO,
            ChunkKey::new(1, 0, 0),
            ChunkKey::new(2, 0, 0),
        ];
        let (_, body) =
            spawn_island_with_chunks(&mut world, Vec3F::ZERO, true, BiomeId(1), &keys[..2]);
        world.insert_resource(VoxelDirtySet::default());
        let mut file = RegionFile::default();
        for (i, key) in keys.into_iter().enumerate() {
            let mut record = stored_record(5);
            record.entities.push(game_engine::save::EntityRecord {
                stable_entity_id: 10 + i as u64,
                stable_type_id: 7,
                payload: game_engine::save::encode_component_table(&[]).unwrap(),
            });
            if i == 1 {
                record.content = None;
                record
                    .proposals
                    .push(game_engine::streaming::ProposalRecord {
                        feature_type: 1,
                        seq: 0,
                        priority: 1,
                        tie_break: 0,
                        origin: [0; 3],
                        bounds_min: [0; 3],
                        bounds_max: [1; 3],
                    });
            }
            file.chunks.insert(key, record);
        }
        write_region(&paths, body, keys[0], &file).unwrap();
        write_capture(&paths, &capture_world(&mut world, 2, 3).unwrap()).unwrap();
        for key in &keys[..2] {
            file.chunks.get_mut(key).unwrap().entities.clear();
        }
        assert_eq!(read_region(&paths, body, keys[0]).unwrap(), Some(file));
    }

    #[test]
    fn chunks_in_different_regions_are_split() {
        let mut world = test_world(3);
        let chunk_low = ChunkKey::new(0, 0, 0);
        let chunk_high = ChunkKey::new(4, 0, 0);
        let (_, body_key) = spawn_island_with_chunks(
            &mut world,
            Vec3F::ZERO,
            true,
            BiomeId(1),
            &[chunk_low, chunk_high],
        );

        let capture = capture_world(&mut world, 1, 1).expect("采集成功");

        assert_eq!(region_of(chunk_low), ChunkKey::new(0, 0, 0));
        assert_eq!(region_of(chunk_high), ChunkKey::new(1, 0, 0));
        assert_eq!(capture.regions.len(), 2, "两个块必须落进两个 region");

        let low = capture
            .regions
            .get(&(body_key, ChunkKey::new(0, 0, 0)))
            .expect("低 region");
        let low_keys: Vec<ChunkKey> = low.chunks.keys().copied().collect();
        assert_eq!(low_keys, vec![chunk_low], "低 region 只含自己的块");

        let high = capture
            .regions
            .get(&(body_key, ChunkKey::new(1, 0, 0)))
            .expect("高 region");
        let high_keys: Vec<ChunkKey> = high.chunks.keys().copied().collect();
        assert_eq!(high_keys, vec![chunk_high], "高 region 只含自己的块");
    }

    #[test]
    fn missing_persist_registry_is_an_error() {
        let mut world = test_world(1);
        world.remove_resource::<PersistRegistry>();

        let err = capture_world(&mut world, 0, 1).expect_err("缺 PersistRegistry 必须报错");

        assert!(matches!(err.kind(), SaveErrorKind::Missing { .. }));
        assert!(
            err.path().contains("PersistRegistry"),
            "路径要写清缺的是哪个资源：{}",
            err.path()
        );
    }

    #[test]
    fn body_kinds_map_to_kind_and_attach_tags() {
        let mut world = test_world(1);
        let (_, island_key) =
            spawn_island_with_chunks(&mut world, Vec3F::ZERO, true, BiomeId(0), &[ChunkKey::ZERO]);

        let structure_stable = world.resource_mut::<StableIdAllocator>().allocate();
        world.spawn((
            structure_stable,
            Body::structure(Attachment::Body(island_key.stable_id())),
            VoxVolume::new(FixedPoint::from_num(1)),
        ));
        let ship_stable = world.resource_mut::<StableIdAllocator>().allocate();
        world.spawn((
            ship_stable,
            Body::ship(),
            VoxVolume::new(FixedPoint::from_num(1)),
        ));

        let capture = capture_world(&mut world, 0, 1).expect("采集成功");

        let structure = capture
            .meta
            .bodies
            .get(&BodyKey::new(structure_stable))
            .expect("结构 body");
        assert_eq!(structure.kind, SaveBodyKind::Structure);
        assert_eq!(structure.attach, AttachTag::Body);
        assert_eq!(structure.attach_to, island_key);

        let ship = capture
            .meta
            .bodies
            .get(&BodyKey::new(ship_stable))
            .expect("船 body");
        assert_eq!(ship.kind, SaveBodyKind::Ship);
        assert_eq!(ship.attach, AttachTag::Free);
        assert_eq!(ship.attach_to, BodyKey::INVALID);
        assert_eq!(ship.biome, 0);
        assert_eq!(ship.anchored, 0);
        assert_eq!(ship.drift, [0; 3]);
    }
}
