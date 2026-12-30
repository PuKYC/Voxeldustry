//! 新型模拟宿主的 global 逻辑快照扩展段。
//!
//! 快照主体（时钟、稳定身份、动态组件及原生 `ExactHealth` / `Hunger`）由引擎的
//! `GlobalSnapshot` 负责；本模块只把宿主控制的 Actor、死亡与参与者控制/姿态状态
//! 编码为同一快照的 `ModuleSnapshot` 记录，复用现有 `ActorCheckpoint` /
//! `DeathCheckpoint` 的捕获、校验与恢复逻辑，不建立第二份生存状态。
//!
//! 恢复前在这里取走并严格校验全部模块（未知/缺失/版本/时钟/损坏一律拒绝），
//! 只在全部通过后才交给引擎创建候选实体，再依次恢复参与者、Actor 与死亡运行时。

use std::any::TypeId;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use bevy::app::PluginsState;
use bevy::prelude::{App, Entity, GlobalTransform, Transform, World};
use bevy::transform::components::TransformTreeChanged;
use game_engine::actor::ActorRuntime;
use game_engine::definition::{FieldId, FieldValue};
use game_engine::dynamic::DynamicWorld;
use game_engine::identity::StableEntityId;
use game_engine::save::SaveStore;
use game_engine::simulation::runtime::{
    capture as capture_engine, restore_candidate_ordered_with_host_into,
    CheckpointError as EngineCheckpointError,
};
use game_engine::snapshot::{
    FieldValue as SnapshotFieldValue, GlobalSnapshot, ModuleSnapshot, SnapshotError,
};
use game_engine::spatial::Size;

use crate::actor::ActorCheckpoint;
use crate::gameplay::death::DeathCheckpoint;
use crate::presentation::{PresentedTransform, RenderGroupBody, VoxChunkGroupRaw};
use crate::static_data::voxel::BiomeId;

use super::native::{self, HEALTH_TYPE_ID, HUNGER_TYPE_ID};

mod participant;
mod residency;
mod voxel;

use participant::ParticipantSet;
pub use voxel::{UnloadedVoxelEdits, VoxelCheckpointConfig};

/// 宿主 Actor 模块 ID。
pub const ACTOR_MODULE_ID: &str = "core:actor";
/// 宿主 Actor 模块编码版本。
pub const ACTOR_MODULE_VERSION: u32 = 1;
/// 宿主死亡模块 ID。
pub const DEATH_MODULE_ID: &str = "core:death";
/// 宿主死亡模块编码版本。
pub const DEATH_MODULE_VERSION: u32 = 1;
/// 宿主参与者控制/姿态模块 ID。
pub const PARTICIPANT_MODULE_ID: &str = "core:participants";
/// 宿主参与者控制/姿态模块编码版本。
pub const PARTICIPANT_MODULE_VERSION: u32 = 2;
/// 宿主可选体素编辑模块 ID。
pub const VOXEL_MODULE_ID: &str = "core:voxel";
/// 宿主可选体素编辑模块编码版本。
pub const VOXEL_MODULE_VERSION: u32 = 2;
/// 宿主可选驻留组件模块 ID。
pub const RESIDENCY_MODULE_ID: &str = "core:residency";
/// 宿主可选驻留组件模块编码版本。
pub const RESIDENCY_MODULE_VERSION: u32 = 1;

/// 新宿主检查点捕获/恢复错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointError {
    /// 引擎逻辑快照或候选恢复失败。
    Engine(EngineCheckpointError),
    /// 快照包含本宿主不认识的模块。
    UnknownModule { id: String },
    /// 快照缺少宿主必需模块。
    MissingModule { id: &'static str },
    /// 宿主模块版本与当前期望不一致。
    ModuleVersionMismatch {
        id: &'static str,
        expected: u32,
        actual: u32,
    },
    /// 宿主模块负载损坏或语义非法。
    ModuleCorrupt { id: &'static str, reason: String },
    /// 模块内的模拟时钟与 GlobalSnapshot 时钟不一致。
    ClockMismatch {
        module: &'static str,
        expected: u64,
        actual: u64,
    },
    /// Actor 模块是否存在与候选 App 是否安装 ActorRuntime 不一致。
    ActorHostMismatch,
    /// 存在体素模块或体素世界，但宿主没有显式配置 `VoxelCheckpointConfig`。
    VoxelConfigMissing,
    /// 体素检查点保存的生成种子/版本/群系身份与配置或候选不一致。
    VoxelIdentityMismatch {
        expected_seed: u64,
        expected_generator_version: u32,
        expected_biome: BiomeId,
        actual_seed: u64,
        actual_generator_version: u32,
        actual_biome: BiomeId,
    },
    /// 体素模块引用了快照中不存在的稳定主体。
    VoxelUnknownSubject { body: u64 },
    /// 当前体素世界状态无法无损保存或恢复。
    VoxelUnsupportedWorld { reason: String },
    /// 体素模块超过确定性预算。
    VoxelBudgetExceeded {
        resource: &'static str,
        limit: usize,
        actual: usize,
    },
    /// 旧的 `SaveStore` 与新检查点混用。
    LegacySaveStoreMix,
    /// 驻留模块引用了快照中不存在的主体。
    ResidencyUnknownSubject { entity: u64 },
    /// 驻留组件引用的体不是本次已存的 `VoxVolume`。
    ResidencyUnknownBody { body: u64 },
    /// 当前驻留组件状态无法无损保存或恢复。
    ResidencyUnsupportedWorld { reason: String },
    /// 驻留模块超过确定性预算。
    ResidencyBudgetExceeded {
        resource: &'static str,
        limit: usize,
        actual: usize,
    },
    /// 纯表现组实体混入了权威/未知组件或规则计时，不能安全排除。
    PresentationGroupMixed {
        stable_id: Option<u64>,
        reason: String,
    },
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "engine checkpoint error: {error}"),
            Self::UnknownModule { id } => write!(f, "unknown snapshot module {id}"),
            Self::MissingModule { id } => write!(f, "missing snapshot module {id}"),
            Self::ModuleVersionMismatch {
                id,
                expected,
                actual,
            } => write!(
                f,
                "snapshot module {id} version {actual} does not match supported version {expected}"
            ),
            Self::ModuleCorrupt { id, reason } => {
                write!(f, "snapshot module {id} is corrupt: {reason}")
            }
            Self::ClockMismatch {
                module,
                expected,
                actual,
            } => write!(
                f,
                "snapshot module {module} clock {actual} does not match snapshot tick {expected}"
            ),
            Self::ActorHostMismatch => {
                write!(f, "Actor module presence does not match candidate host")
            }
            Self::VoxelConfigMissing => {
                write!(f, "voxel checkpoint requires explicit VoxelCheckpointConfig")
            }
            Self::VoxelIdentityMismatch {
                expected_seed,
                expected_generator_version,
                expected_biome,
                actual_seed,
                actual_generator_version,
                actual_biome,
            } => write!(
                f,
                "voxel checkpoint identity seed {expected_seed:#x} / generator version {expected_generator_version} / biome {} does not match seed {actual_seed:#x} / generator version {actual_generator_version} / biome {}",
                expected_biome.0, actual_biome.0
            ),
            Self::VoxelUnknownSubject { body } => {
                write!(f, "voxel checkpoint references unknown subject {body}")
            }
            Self::VoxelUnsupportedWorld { reason } => {
                write!(f, "unsupported voxel world for checkpoint: {reason}")
            }
            Self::VoxelBudgetExceeded {
                resource,
                limit,
                actual,
            } => write!(
                f,
                "voxel checkpoint exceeds budget for {resource}: {actual} > {limit}"
            ),
            Self::LegacySaveStoreMix => {
                write!(
                    f,
                    "legacy SaveStore cannot be mixed with new simulation checkpoints"
                )
            }
            Self::ResidencyUnknownSubject { entity } => {
                write!(f, "residency checkpoint references unknown subject {entity}")
            }
            Self::ResidencyUnknownBody { body } => write!(
                f,
                "residency checkpoint references body {body} without a saved VoxVolume"
            ),
            Self::ResidencyUnsupportedWorld { reason } => {
                write!(f, "unsupported residency state for checkpoint: {reason}")
            }
            Self::ResidencyBudgetExceeded {
                resource,
                limit,
                actual,
            } => write!(
                f,
                "residency checkpoint exceeds budget for {resource}: {actual} > {limit}"
            ),
            Self::PresentationGroupMixed { stable_id, reason } => write!(
                f,
                "presentation group {stable_id:?} mixes authoritative state: {reason}"
            ),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl From<EngineCheckpointError> for CheckpointError {
    fn from(error: EngineCheckpointError) -> Self {
        Self::Engine(error)
    }
}

impl From<SnapshotError> for CheckpointError {
    fn from(error: SnapshotError) -> Self {
        Self::Engine(EngineCheckpointError::Snapshot(error))
    }
}

fn actor_error(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::ModuleCorrupt {
        id: ACTOR_MODULE_ID,
        reason: reason.into(),
    }
}

fn death_error(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::ModuleCorrupt {
        id: DEATH_MODULE_ID,
        reason: reason.into(),
    }
}

fn participant_error(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::ModuleCorrupt {
        id: PARTICIPANT_MODULE_ID,
        reason: reason.into(),
    }
}

fn validate_actor_order(
    ordered: &[StableEntityId],
    subjects: &BTreeSet<u64>,
) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for id in ordered {
        if id.0 == 0 {
            return Err("Actor entity id 0 is invalid".into());
        }
        if !seen.insert(id.0) {
            return Err(format!("duplicate Actor entity {}", id.0));
        }
        if !subjects.contains(&id.0) {
            return Err(format!("missing Actor entity reference {}", id.0));
        }
    }
    Ok(())
}

fn prepare_candidate(app: &mut App) {
    match app.plugins_state() {
        PluginsState::Adding | PluginsState::Ready => {
            app.finish();
            app.cleanup();
        }
        PluginsState::Finished => app.cleanup(),
        PluginsState::Cleaned => {}
    }
}

fn allowed_presentation_component(type_id: TypeId) -> bool {
    type_id == TypeId::of::<StableEntityId>()
        || type_id == TypeId::of::<VoxChunkGroupRaw>()
        || type_id == TypeId::of::<RenderGroupBody>()
        || type_id == TypeId::of::<Transform>()
        || type_id == TypeId::of::<GlobalTransform>()
        || type_id == TypeId::of::<TransformTreeChanged>()
        || type_id == TypeId::of::<Size>()
        || type_id == TypeId::of::<PresentedTransform>()
}

/// 判定实体是否为只用于渲染的纯表现分组：只允许稳定身份、原始分组载荷、
/// 流式 body 归属以及渲染变换/尺寸组件；任何权威或未知组件都拒绝。
fn classify_presentation_group(world: &World, entity: Entity) -> Result<bool, String> {
    let has_raw = world.get::<VoxChunkGroupRaw>(entity).is_some();
    let has_body = world.get::<RenderGroupBody>(entity).is_some();
    if !has_raw && !has_body {
        return Ok(false);
    }
    if !has_raw {
        return Err("RenderGroupBody entity lacks VoxChunkGroupRaw".into());
    }
    let components = world
        .inspect_entity(entity)
        .map_err(|_| "presentation group entity no longer exists".to_string())?;
    for component in components {
        let allowed = component
            .type_id()
            .is_some_and(allowed_presentation_component);
        if !allowed {
            return Err(format!(
                "presentation group mixes component {}",
                component.name()
            ));
        }
    }
    Ok(true)
}

fn presentation_group_ids(world: &World) -> Result<BTreeSet<u64>, CheckpointError> {
    let mut excluded = BTreeSet::new();
    for entity_ref in world.iter_entities() {
        let entity = entity_ref.id();
        if classify_presentation_group(world, entity).map_err(|reason| {
            CheckpointError::PresentationGroupMixed {
                stable_id: entity_ref.get::<StableEntityId>().map(|id| id.0),
                reason,
            }
        })? {
            if let Some(&StableEntityId(id)) = entity_ref.get::<StableEntityId>() {
                excluded.insert(id);
            }
        }
    }
    Ok(excluded)
}

/// 直接校验已采集的 `ComponentSnapshot`，复用原生恢复构造器检查跨字段约束，
/// 不额外扫描 World；缺失整个生存组件仍合法。
fn validate_survival_components(snapshot: &GlobalSnapshot) -> Result<(), CheckpointError> {
    for entity in &snapshot.entities {
        for component in &entity.components {
            let is_health = component.type_id == HEALTH_TYPE_ID;
            let is_hunger = component.type_id == HUNGER_TYPE_ID;
            if !is_health && !is_hunger {
                continue;
            }
            let component_name = if is_health {
                "core:health"
            } else {
                "core:hunger"
            };
            let mut fields = BTreeMap::<FieldId, FieldValue>::new();
            for field in &component.fields {
                let value = match &field.value {
                    SnapshotFieldValue::I32(value) => FieldValue::I32(*value),
                    SnapshotFieldValue::Bool(value) => FieldValue::Bool(*value),
                    SnapshotFieldValue::Raw { .. } => {
                        return Err(SnapshotError::Invalid(format!(
                            "实体 {} 的 {component_name} 含不支持的原始字段",
                            entity.id.0
                        ))
                        .into());
                    }
                };
                fields.insert(field.field_id, value);
            }
            let restored: Result<(), String> = if is_health {
                native::restore_health(&fields).map(|_| ())
            } else {
                native::restore_hunger(&fields).map(|_| ())
            };
            restored.map_err(|reason| {
                CheckpointError::from(SnapshotError::Invalid(format!(
                    "实体 {} 的 {component_name} 非法：{reason}",
                    entity.id.0
                )))
            })?;
        }
    }
    Ok(())
}

fn extract_module<'a>(
    snapshot: &'a GlobalSnapshot,
    modules: &BTreeSet<&'a str>,
    id: &'static str,
    version: u32,
) -> Result<&'a ModuleSnapshot, CheckpointError> {
    if !modules.contains(id) {
        return Err(CheckpointError::MissingModule { id });
    }
    let module = snapshot
        .modules
        .iter()
        .find(|module| module.id == id)
        .ok_or(CheckpointError::MissingModule { id })?;
    if module.version != version {
        return Err(CheckpointError::ModuleVersionMismatch {
            id,
            expected: version,
            actual: module.version,
        });
    }
    Ok(module)
}

fn validate_module_set(snapshot: &GlobalSnapshot) -> Result<(), CheckpointError> {
    let mut known = BTreeSet::new();
    for module in &snapshot.modules {
        match module.id.as_str() {
            ACTOR_MODULE_ID
            | DEATH_MODULE_ID
            | PARTICIPANT_MODULE_ID
            | VOXEL_MODULE_ID
            | RESIDENCY_MODULE_ID => {
                known.insert(module.id.as_str());
            }
            other => {
                return Err(CheckpointError::UnknownModule {
                    id: other.to_string(),
                });
            }
        }
    }
    for id in [ACTOR_MODULE_ID, DEATH_MODULE_ID, PARTICIPANT_MODULE_ID] {
        if !known.contains(id) {
            return Err(CheckpointError::MissingModule { id });
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum VoxelCaptureMode {
    Inline,
    Partitioned,
}

/// 在健康固定步边界捕获完整 GlobalSnapshot（引擎实体/时钟 + 宿主模块）。
pub fn capture(world: &mut World) -> Result<GlobalSnapshot, CheckpointError> {
    capture_internal(world, VoxelCaptureMode::Inline).map(|(snapshot, _)| snapshot)
}

/// 捕获分块快照：`GlobalSnapshot` 的 `core:voxel` 只含地形身份与分块根哈希，
/// 每个编辑块作为独立自含记录放入返回的分块列表，顺序确定。
pub(crate) fn capture_partitioned(
    world: &mut World,
) -> Result<(GlobalSnapshot, Vec<Vec<u8>>), CheckpointError> {
    capture_internal(world, VoxelCaptureMode::Partitioned)
}

fn capture_internal(
    world: &mut World,
    voxel_mode: VoxelCaptureMode,
) -> Result<(GlobalSnapshot, Vec<Vec<u8>>), CheckpointError> {
    if world.contains_resource::<SaveStore>() {
        return Err(CheckpointError::LegacySaveStoreMix);
    }
    let presentation_groups = presentation_group_ids(world)?;
    let mut snapshot = capture_engine(world)?;
    if !presentation_groups.is_empty() {
        if let Some(timer) = snapshot
            .rule_timers
            .iter()
            .find(|timer| presentation_groups.contains(&timer.entity.0))
        {
            return Err(CheckpointError::PresentationGroupMixed {
                stable_id: Some(timer.entity.0),
                reason: format!("rule timer {} attached to presentation group", timer.rule),
            });
        }
        if let Some(entered) = snapshot
            .entered
            .iter()
            .find(|entered| presentation_groups.contains(&entered.entity.0))
        {
            return Err(CheckpointError::PresentationGroupMixed {
                stable_id: Some(entered.entity.0),
                reason: format!(
                    "rule entered state {} attached to presentation group",
                    entered.rule
                ),
            });
        }
        snapshot
            .entities
            .retain(|entity| !presentation_groups.contains(&entity.id.0));
    }
    validate_survival_components(&snapshot)?;
    let subjects: BTreeSet<u64> = snapshot.entities.iter().map(|entity| entity.id.0).collect();

    let actors = ActorCheckpoint::capture(world).map_err(actor_error)?;
    actors.validate_subjects(&subjects).map_err(actor_error)?;
    if let Some(tick) = actors.tick() {
        if tick != snapshot.tick {
            return Err(CheckpointError::ClockMismatch {
                module: "actor",
                expected: snapshot.tick,
                actual: tick,
            });
        }
    }
    let actor_order = actors.ordered_entities().map_err(actor_error)?;
    validate_actor_order(&actor_order, &subjects).map_err(actor_error)?;
    let actor_payload = actors.encode_v1().map_err(actor_error)?;

    let deaths = DeathCheckpoint::capture(world).map_err(death_error)?;
    let death_tick = deaths.tick();
    if death_tick != snapshot.tick {
        return Err(CheckpointError::ClockMismatch {
            module: "death",
            expected: snapshot.tick,
            actual: death_tick,
        });
    }
    deaths.validate_subjects(&subjects).map_err(death_error)?;
    let death_payload = deaths.encode().map_err(death_error)?;

    let participants = ParticipantSet::capture(world).map_err(participant_error)?;
    participants
        .validate_subjects(&subjects)
        .map_err(participant_error)?;
    let participant_payload = participants.encode().map_err(participant_error)?;

    let mut modules = vec![
        ModuleSnapshot {
            id: ACTOR_MODULE_ID.to_owned(),
            version: ACTOR_MODULE_VERSION,
            payload: actor_payload,
        },
        ModuleSnapshot {
            id: DEATH_MODULE_ID.to_owned(),
            version: DEATH_MODULE_VERSION,
            payload: death_payload,
        },
        ModuleSnapshot {
            id: PARTICIPANT_MODULE_ID.to_owned(),
            version: PARTICIPANT_MODULE_VERSION,
            payload: participant_payload,
        },
    ];
    let mut chunks = Vec::new();
    match voxel_mode {
        VoxelCaptureMode::Inline => {
            if let Some(voxel_module) = voxel::capture_module(world, &subjects)? {
                modules.push(voxel_module);
            }
        }
        VoxelCaptureMode::Partitioned => {
            if let Some((voxel_module, voxel_chunks)) =
                voxel::capture_partitioned_module(world, &subjects)?
            {
                modules.push(voxel_module);
                chunks = voxel_chunks;
            }
        }
    }
    if let Some(residency_module) = residency::capture_module(world, &subjects)? {
        modules.push(residency_module);
    }
    snapshot.modules = modules;
    snapshot.validate()?;
    Ok((snapshot, chunks))
}

fn extract_and_validate(
    snapshot: &GlobalSnapshot,
    actor_module: &ModuleSnapshot,
    death_module: &ModuleSnapshot,
    participant_module: &ModuleSnapshot,
) -> Result<
    (
        Vec<StableEntityId>,
        ActorCheckpoint,
        DeathCheckpoint,
        ParticipantSet,
    ),
    CheckpointError,
> {
    let subjects: BTreeSet<u64> = snapshot.entities.iter().map(|entity| entity.id.0).collect();

    let actor = ActorCheckpoint::decode_v1(&actor_module.payload).map_err(actor_error)?;
    if let Some(tick) = actor.tick() {
        if tick != snapshot.tick {
            return Err(CheckpointError::ClockMismatch {
                module: "actor",
                expected: snapshot.tick,
                actual: tick,
            });
        }
    }
    actor.validate_subjects(&subjects).map_err(actor_error)?;
    let actor_order = actor.ordered_entities().map_err(actor_error)?;
    validate_actor_order(&actor_order, &subjects).map_err(actor_error)?;

    let death = DeathCheckpoint::decode(&death_module.payload).map_err(death_error)?;
    let death_tick = death.tick();
    if death_tick != snapshot.tick {
        return Err(CheckpointError::ClockMismatch {
            module: "death",
            expected: snapshot.tick,
            actual: death_tick,
        });
    }
    death.validate_subjects(&subjects).map_err(death_error)?;

    let participants =
        ParticipantSet::decode(&participant_module.payload).map_err(participant_error)?;
    participants
        .validate_subjects(&subjects)
        .map_err(participant_error)?;

    Ok((actor_order, actor, death, participants))
}

/// 在全新候选 App 中恢复完整 GlobalSnapshot。
///
/// 候选 App 须已经安装新版模拟与宿主插件但尚未安装实体；调用方/本函数完成
/// `finish`/`cleanup`。所有模块在交给引擎恢复前完成取走与解码校验，任何损坏、
/// 未知/缺失模块、版本或时钟不符都会在修改候选前拒绝。
pub fn restore(
    snapshot: &GlobalSnapshot,
    app: App,
) -> Result<(App, DynamicWorld), CheckpointError> {
    restore_with_mode(snapshot, app, true)
}

/// 与 [`restore`] 相同，但保留快照里的瞬时 `PlayerInput`（用于内存回滚而非读盘）。
pub fn restore_in_memory(
    snapshot: &GlobalSnapshot,
    app: App,
) -> Result<(App, DynamicWorld), CheckpointError> {
    restore_with_mode(snapshot, app, false)
}

/// 在调用方现有 `App` 中按磁盘语义恢复完整 GlobalSnapshot。
///
/// 供插件 `build` 阶段不能 `finish`/`cleanup` 或丢弃当前 `App` 的宿主复用；不调用
/// `finish`/`cleanup`，不修改时钟步频，也不保留瞬时 `PlayerInput`。
#[cfg(test)]
pub(crate) fn restore_into(
    snapshot: &GlobalSnapshot,
    app: &mut App,
) -> Result<DynamicWorld, CheckpointError> {
    restore_validated(snapshot, app, true, false, VoxelRestoreMode::Inline)
}

/// 在现有候选 `App` 中恢复分块快照：全局快照只提供地形身份与块根哈希，
/// 块内容由调用方传入的 `chunks` 逐项严格核对并安装。
pub(crate) fn restore_partitioned(
    snapshot: &GlobalSnapshot,
    chunks: &[Vec<u8>],
    app: &mut App,
) -> Result<DynamicWorld, CheckpointError> {
    restore_validated(
        snapshot,
        app,
        true,
        false,
        VoxelRestoreMode::Partitioned(chunks),
    )
}

#[derive(Clone, Copy)]
enum VoxelRestoreMode<'a> {
    Inline,
    Partitioned(&'a [Vec<u8>]),
}

fn restore_with_mode(
    snapshot: &GlobalSnapshot,
    mut app: App,
    disk: bool,
) -> Result<(App, DynamicWorld), CheckpointError> {
    let dynamic = restore_validated(snapshot, &mut app, disk, true, VoxelRestoreMode::Inline)?;
    Ok((app, dynamic))
}

fn restore_validated(
    snapshot: &GlobalSnapshot,
    app: &mut App,
    disk: bool,
    prepare: bool,
    voxel_mode: VoxelRestoreMode<'_>,
) -> Result<DynamicWorld, CheckpointError> {
    if app.world().contains_resource::<SaveStore>() {
        return Err(CheckpointError::LegacySaveStoreMix);
    }
    snapshot.validate()?;
    validate_survival_components(snapshot)?;
    validate_module_set(snapshot)?;
    let ids: BTreeSet<&str> = snapshot
        .modules
        .iter()
        .map(|module| module.id.as_str())
        .collect();
    let actor_module = extract_module(snapshot, &ids, ACTOR_MODULE_ID, ACTOR_MODULE_VERSION)?;
    let death_module = extract_module(snapshot, &ids, DEATH_MODULE_ID, DEATH_MODULE_VERSION)?;
    let participant_module = extract_module(
        snapshot,
        &ids,
        PARTICIPANT_MODULE_ID,
        PARTICIPANT_MODULE_VERSION,
    )?;
    let (actor_order, actor, death, participants) =
        extract_and_validate(snapshot, actor_module, death_module, participant_module)?;

    let actor_runtime = app.world().contains_resource::<ActorRuntime>();
    if actor.tick().is_some() != actor_runtime {
        return Err(CheckpointError::ActorHostMismatch);
    }

    let subjects: BTreeSet<u64> = snapshot.entities.iter().map(|entity| entity.id.0).collect();
    let voxel_checkpoint = if ids.contains(VOXEL_MODULE_ID) {
        let module = extract_module(snapshot, &ids, VOXEL_MODULE_ID, VOXEL_MODULE_VERSION)?;
        let checkpoint = match voxel_mode {
            VoxelRestoreMode::Inline => voxel::decode_module(&module.payload)?,
            VoxelRestoreMode::Partitioned(chunks) => {
                voxel::decode_partitioned_module(&module.payload, chunks)?
            }
        };
        checkpoint.validate_subjects(&subjects)?;
        Some(checkpoint)
    } else {
        if let VoxelRestoreMode::Partitioned(chunks) = voxel_mode {
            voxel::reject_unexpected_chunks(chunks)?;
        }
        None
    };
    let residency_checkpoint = if ids.contains(RESIDENCY_MODULE_ID) {
        let module = extract_module(
            snapshot,
            &ids,
            RESIDENCY_MODULE_ID,
            RESIDENCY_MODULE_VERSION,
        )?;
        let checkpoint = residency::decode_module(&module.payload)?;
        checkpoint.validate_subjects(&subjects)?;
        Some(checkpoint)
    } else {
        None
    };
    let voxel_configured = app.world().contains_resource::<VoxelCheckpointConfig>();
    if residency_checkpoint.is_some() && !voxel_configured {
        return Err(CheckpointError::VoxelConfigMissing);
    }
    match (&voxel_checkpoint, voxel_configured) {
        (Some(checkpoint), true) => {
            voxel::preflight_restore(app.world(), checkpoint, &subjects)?;
        }
        (Some(_), false) => return Err(CheckpointError::VoxelConfigMissing),
        (None, true) => {
            return Err(CheckpointError::MissingModule {
                id: VOXEL_MODULE_ID,
            });
        }
        (None, false) => {
            if voxel::world_present(app.world()) {
                return Err(CheckpointError::VoxelConfigMissing);
            }
        }
    }

    if prepare {
        // 候选已完成 finish/cleanup 时不再重复调用。
        prepare_candidate(app);
    }

    // 传入前取走宿主模块，引擎只恢复 GlobalSnapshot 主体；Actor 主体按源 Entity
    // 相对次序占用本地 Entity，其余主体仍按稳定 ID 升序。
    let mut engine_snapshot = snapshot.clone();
    engine_snapshot.modules.clear();
    let residency_subjects = subjects.clone();
    let dynamic = restore_candidate_ordered_with_host_into(
        &engine_snapshot,
        app,
        &actor_order,
        move |world| {
            participants
                .restore(world, &subjects, disk)
                .map_err(|reason| participant_error(reason).to_string())?;
            actor
                .restore(world)
                .map_err(|reason| actor_error(reason).to_string())?;
            death
                .restore(world)
                .map_err(|reason| death_error(reason).to_string())?;
            if let Some(checkpoint) = &voxel_checkpoint {
                voxel::restore_voxel(world, checkpoint, &subjects)
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        },
    )?;
    if let Some(checkpoint) = &residency_checkpoint {
        residency::restore_residency(app.world_mut(), checkpoint, &residency_subjects)?;
    }
    Ok(dynamic)
}

#[cfg(test)]
mod tests;
