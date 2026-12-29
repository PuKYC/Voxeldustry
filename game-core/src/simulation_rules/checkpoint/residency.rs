//! 新版检查点的可选驻留组件段（`core:residency`）。
//!
//! 仅在宿主显式配置 `VoxelCheckpointConfig` 时存在。编码稳定主体的
//! `ChunkAnchor`、`BodyRef`、`LogicPos`、`Real` 与 `Observer.radius` 逻辑值，
//! 不保存本地 `Entity`、驻留请求表或消息队列；候选恢复后由 `ResidencyPlugin`
//! 按新增/变更组件重建请求。配置缺席的无空间路径不产生该模块。

use std::collections::{BTreeMap, BTreeSet};

use bevy::prelude::{Entity, Vec3, World};
use game_engine::body_key::BodyKey;
use game_engine::identity::StableEntityId;
use game_engine::math::{FixedPoint, Vec3F};
use game_engine::residency::{chunk_of, BodyRef, ChunkAnchor, LogicPos, Observer, Real};
use game_engine::snapshot::{ModuleSnapshot, MAX_MODULE_PAYLOAD_BYTES};
use game_engine::voxel::{chunk_voxels_per_axis, ChunkKey, VoxVolume};

#[cfg(feature = "physics")]
use crate::gameplay::physics_player::{attach_player_capsule, PlayerCollider};
#[cfg(feature = "physics")]
use crate::gameplay::Velocity;
use crate::simulation_rules::SurvivalSaveOwnership;
use crate::world::actor::ActorFootprint;
#[cfg(feature = "physics")]
use game_engine::voxel::LinearVelocity;

use super::{
    CheckpointError, VoxelCheckpointConfig, RESIDENCY_MODULE_ID, RESIDENCY_MODULE_VERSION,
};

const MAGIC: &[u8; 8] = b"VXCRESID";
const FORMAT_VERSION: u8 = 1;
const MAX_RESIDENCY_SUBJECTS: usize = 4096;
const MAX_OBSERVER_REQUEST_CHUNKS: usize = 1_048_576;
const CHUNK_CONVERSION_MARGIN: i64 = 2;

const FLAG_ANCHOR: u8 = 1 << 0;
const FLAG_BODY_REF: u8 = 1 << 1;
const FLAG_LOGIC_POS: u8 = 1 << 2;
const FLAG_REAL: u8 = 1 << 3;
const FLAG_OBSERVER: u8 = 1 << 4;
const FLAG_FOOTPRINT: u8 = 1 << 5;
const FLAG_CAPSULE: u8 = 1 << 6;
const KNOWN_FLAGS: u8 = FLAG_ANCHOR
    | FLAG_BODY_REF
    | FLAG_LOGIC_POS
    | FLAG_REAL
    | FLAG_OBSERVER
    | FLAG_FOOTPRINT
    | FLAG_CAPSULE;

fn corrupt(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::ModuleCorrupt {
        id: RESIDENCY_MODULE_ID,
        reason: reason.into(),
    }
}

fn unsupported(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::ResidencyUnsupportedWorld {
        reason: reason.into(),
    }
}

fn budget(resource: &'static str, limit: usize, actual: usize) -> CheckpointError {
    CheckpointError::ResidencyBudgetExceeded {
        resource,
        limit,
        actual,
    }
}

fn transient_entity(world: &World, entity: Entity) -> bool {
    matches!(
        world.get::<SurvivalSaveOwnership>(entity),
        Some(SurvivalSaveOwnership::Transient)
    )
}

fn has_player_capsule(world: &World, entity: Entity) -> bool {
    #[cfg(feature = "physics")]
    {
        world.get::<PlayerCollider>(entity).is_some()
    }
    #[cfg(not(feature = "physics"))]
    {
        let _ = (world, entity);
        false
    }
}

fn has_residency_components(world: &World, entity: Entity) -> bool {
    world.get::<ChunkAnchor>(entity).is_some()
        || world.get::<BodyRef>(entity).is_some()
        || world.get::<LogicPos>(entity).is_some()
        || world.get::<Real>(entity).is_some()
        || world.get::<Observer>(entity).is_some()
        || world.get::<ActorFootprint>(entity).is_some()
        || has_player_capsule(world, entity)
}

fn world_has_residency_state(world: &World) -> bool {
    world
        .iter_entities()
        .any(|entity| has_residency_components(world, entity.id()))
}

#[derive(Clone, Debug)]
struct ResidencyEntry {
    id: u64,
    anchor: Option<ChunkAnchor>,
    body_ref: Option<BodyKey>,
    logic_pos: Option<Vec3F>,
    real: bool,
    observer_radius: Option<u8>,
    footprint: Option<ActorFootprint>,
    capsule: bool,
}

impl ResidencyEntry {
    fn flags(&self) -> u8 {
        let mut flags = 0;
        if self.anchor.is_some() {
            flags |= FLAG_ANCHOR;
        }
        if self.body_ref.is_some() {
            flags |= FLAG_BODY_REF;
        }
        if self.logic_pos.is_some() {
            flags |= FLAG_LOGIC_POS;
        }
        if self.real {
            flags |= FLAG_REAL;
        }
        if self.observer_radius.is_some() {
            flags |= FLAG_OBSERVER;
        }
        if self.footprint.is_some() {
            flags |= FLAG_FOOTPRINT;
        }
        if self.capsule {
            flags |= FLAG_CAPSULE;
        }
        flags
    }

    fn validate(&self) -> Result<(), String> {
        if self.id == 0 {
            return Err("residency subject id 0 is invalid".into());
        }
        let flags = self.flags();
        if flags == 0 || flags & !KNOWN_FLAGS != 0 {
            return Err(format!("invalid residency component flags {flags:#x}"));
        }
        if (self.real || self.observer_radius.is_some()) && self.anchor.is_none() {
            return Err(format!(
                "residency subject {} has Real/Observer without ChunkAnchor",
                self.id
            ));
        }
        if self
            .footprint
            .is_some_and(|footprint| footprint.corners().is_none())
        {
            return Err(format!(
                "residency subject {} has non-finite or unordered ActorFootprint",
                self.id
            ));
        }
        let radius = self.observer_radius.unwrap_or(0);
        let limit = i64::from(i32::MAX) / i64::from(chunk_voxels_per_axis())
            - CHUNK_CONVERSION_MARGIN
            - i64::from(radius);
        let in_range = |coord: i32| {
            let coord = i64::from(coord);
            coord >= -limit && coord <= limit
        };
        if let Some(anchor) = self.anchor {
            if [anchor.chunk.x, anchor.chunk.y, anchor.chunk.z]
                .into_iter()
                .any(|coord| !in_range(coord))
            {
                return Err(format!(
                    "residency subject {} ChunkAnchor leaves no room for radius {} and generator conversion",
                    self.id, radius
                ));
            }
        }
        if let Some(logic_pos) = self.logic_pos {
            let key = chunk_of(logic_pos);
            if [key.x, key.y, key.z]
                .into_iter()
                .any(|coord| !in_range(coord))
            {
                return Err(format!(
                    "residency subject {} LogicPos chunk leaves no room for radius {} and generator conversion",
                    self.id, radius
                ));
            }
        }
        Ok(())
    }
}

/// 解码后的驻留组件段；条目按稳定 ID 严格升序且语义已校验。
#[derive(Clone, Debug)]
pub(super) struct ResidencyCheckpoint {
    entries: Vec<ResidencyEntry>,
}

fn validate_reference(body: BodyKey, saved_bodies: &BTreeSet<u64>) -> Result<(), CheckpointError> {
    if body.is_valid() && !saved_bodies.contains(&body.as_u64()) {
        return Err(CheckpointError::ResidencyUnknownBody {
            body: body.as_u64(),
        });
    }
    Ok(())
}

/// 捕获驻留组件模块；配置缺席时保持无空间路径不变（存在驻留状态则拒绝漏存）。
pub(super) fn capture_module(
    world: &World,
    subjects: &BTreeSet<u64>,
) -> Result<Option<ModuleSnapshot>, CheckpointError> {
    if world.get_resource::<VoxelCheckpointConfig>().is_none() {
        if world_has_residency_state(world) {
            return Err(CheckpointError::VoxelConfigMissing);
        }
        return Ok(None);
    }

    let mut live: BTreeMap<u64, Entity> = BTreeMap::new();
    let mut transient = BTreeSet::new();
    let mut saved_volumes = BTreeSet::new();
    for entity_ref in world.iter_entities() {
        let entity = entity_ref.id();
        let Some(&StableEntityId(id)) = entity_ref.get::<StableEntityId>() else {
            if has_residency_components(world, entity) {
                return Err(unsupported(
                    "residency component on entity without StableEntityId",
                ));
            }
            continue;
        };
        if id == 0 {
            if has_residency_components(world, entity) {
                return Err(unsupported("residency component on stable id 0"));
            }
            continue;
        }
        if live.insert(id, entity).is_some() {
            return Err(unsupported(format!("duplicate stable subject {id}")));
        }
        if transient_entity(world, entity) {
            transient.insert(id);
        } else if entity_ref.contains::<VoxVolume>() && subjects.contains(&id) {
            saved_volumes.insert(id);
        }
    }

    let mut entries = Vec::new();
    for (&id, &entity) in &live {
        if !has_residency_components(world, entity) {
            continue;
        }
        if transient.contains(&id) {
            continue;
        }
        if !subjects.contains(&id) {
            return Err(unsupported(format!(
                "residency component on excluded subject {id}"
            )));
        }
        let anchor = world.get::<ChunkAnchor>(entity).copied();
        let body_ref = world.get::<BodyRef>(entity).map(|body| body.0);
        let logic_pos = world.get::<LogicPos>(entity).map(|pos| pos.0);
        let real = world.get::<Real>(entity).is_some();
        let observer_radius = world
            .get::<Observer>(entity)
            .map(|observer| observer.radius);
        let footprint = world.get::<ActorFootprint>(entity).copied();
        let capsule = has_player_capsule(world, entity);
        if let Some(anchor) = anchor {
            validate_reference(anchor.body, &saved_volumes)?;
        }
        if let Some(body) = body_ref {
            validate_reference(body, &saved_volumes)?;
        }
        let entry = ResidencyEntry {
            id,
            anchor,
            body_ref,
            logic_pos,
            real,
            observer_radius,
            footprint,
            capsule,
        };
        entry.validate().map_err(unsupported)?;
        entries.push(entry);
    }

    if entries.is_empty() {
        return Ok(None);
    }
    if entries.len() > MAX_RESIDENCY_SUBJECTS {
        return Err(budget(
            "residency subjects",
            MAX_RESIDENCY_SUBJECTS,
            entries.len(),
        ));
    }
    let checkpoint = ResidencyCheckpoint { entries };
    checkpoint.validate_observer_budget()?;
    let payload = checkpoint.encode()?;
    Ok(Some(ModuleSnapshot {
        id: RESIDENCY_MODULE_ID.to_owned(),
        version: RESIDENCY_MODULE_VERSION,
        payload,
    }))
}

/// 解码并校验驻留模块负载语法与组件存在性约束。
pub(super) fn decode_module(payload: &[u8]) -> Result<ResidencyCheckpoint, CheckpointError> {
    ResidencyCheckpoint::decode(payload)
}

/// 将驻留组件恢复到已还原的候选实体，随后由驻留插件重建请求。
pub(super) fn restore_residency(
    world: &mut World,
    checkpoint: &ResidencyCheckpoint,
    subjects: &BTreeSet<u64>,
) -> Result<(), CheckpointError> {
    checkpoint.validate_subjects(subjects)?;
    let mut shell_map: BTreeMap<u64, Entity> = BTreeMap::new();
    for (entity, stable) in world.query::<(Entity, &StableEntityId)>().iter(world) {
        if shell_map.insert(stable.0, entity).is_some() {
            return Err(unsupported(format!(
                "duplicate restored stable subject {}",
                stable.0
            )));
        }
    }
    let mut restored_volumes = BTreeSet::new();
    for entity_ref in world.iter_entities() {
        if !entity_ref.contains::<VoxVolume>() {
            continue;
        }
        if let Some(&StableEntityId(id)) = entity_ref.get::<StableEntityId>() {
            if id != 0 {
                restored_volumes.insert(id);
            }
        }
    }
    for entry in &checkpoint.entries {
        let Some(&entity) = shell_map.get(&entry.id) else {
            return Err(CheckpointError::ResidencyUnknownSubject { entity: entry.id });
        };
        if let Some(anchor) = entry.anchor {
            validate_reference(anchor.body, &restored_volumes)?;
        }
        if let Some(body) = entry.body_ref {
            validate_reference(body, &restored_volumes)?;
        }
        if entry.capsule && !cfg!(feature = "physics") {
            return Err(unsupported(
                "physics player capsule requires the physics feature",
            ));
        }
        if (entry.anchor.is_some() && world.get::<ChunkAnchor>(entity).is_some())
            || (entry.body_ref.is_some() && world.get::<BodyRef>(entity).is_some())
            || (entry.logic_pos.is_some() && world.get::<LogicPos>(entity).is_some())
            || (entry.real && world.get::<Real>(entity).is_some())
            || (entry.observer_radius.is_some() && world.get::<Observer>(entity).is_some())
            || (entry.footprint.is_some() && world.get::<ActorFootprint>(entity).is_some())
            || (entry.capsule && has_player_capsule(world, entity))
        {
            return Err(unsupported(format!(
                "restored subject {} already has residency components",
                entry.id
            )));
        }
    }
    for entry in &checkpoint.entries {
        let entity = shell_map[&entry.id];
        {
            let mut entity_mut = world.entity_mut(entity);
            if let Some(anchor) = entry.anchor {
                entity_mut.insert(anchor);
            }
            if let Some(body) = entry.body_ref {
                entity_mut.insert(BodyRef(body));
            }
            if let Some(pos) = entry.logic_pos {
                entity_mut.insert(LogicPos(pos));
            }
            if entry.real {
                entity_mut.insert(Real);
            }
            if let Some(radius) = entry.observer_radius {
                entity_mut.insert(Observer { radius });
            }
            if let Some((min, max)) = entry.footprint.and_then(ActorFootprint::corners) {
                entity_mut.insert(ActorFootprint::new(min, max));
            }
        }
        #[cfg(feature = "physics")]
        if entry.capsule {
            attach_player_capsule(world, entity);
            if let Some(linear) = world
                .get::<Velocity>(entity)
                .map(|velocity| velocity.linear)
            {
                if let Some(mut physics_velocity) = world.get_mut::<LinearVelocity>(entity) {
                    physics_velocity.0 = linear;
                }
            }
        }
    }
    Ok(())
}

impl ResidencyCheckpoint {
    fn validate_observer_budget(&self) -> Result<(), CheckpointError> {
        let mut total = 0u64;
        for entry in &self.entries {
            let Some(radius) = entry.observer_radius else {
                continue;
            };
            let edge = 2u64 * u64::from(radius) + 1;
            let chunks = edge * edge * edge;
            total = total.saturating_add(chunks);
            if total > MAX_OBSERVER_REQUEST_CHUNKS as u64 {
                return Err(budget(
                    "observer request chunks",
                    MAX_OBSERVER_REQUEST_CHUNKS,
                    usize::try_from(total).unwrap_or(usize::MAX),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_subjects(
        &self,
        subjects: &BTreeSet<u64>,
    ) -> Result<(), CheckpointError> {
        self.validate_observer_budget()?;
        if self.entries.len() > MAX_RESIDENCY_SUBJECTS {
            return Err(budget(
                "residency subjects",
                MAX_RESIDENCY_SUBJECTS,
                self.entries.len(),
            ));
        }
        let mut previous = None;
        for entry in &self.entries {
            entry.validate().map_err(corrupt)?;
            if previous.is_some_and(|previous| entry.id <= previous) {
                return Err(corrupt(format!(
                    "residency subject ids are not strictly increasing: {}",
                    entry.id
                )));
            }
            previous = Some(entry.id);
            if !subjects.contains(&entry.id) {
                return Err(CheckpointError::ResidencyUnknownSubject { entity: entry.id });
            }
            if let Some(anchor) = entry.anchor {
                if anchor.body.is_valid() && !subjects.contains(&anchor.body.as_u64()) {
                    return Err(CheckpointError::ResidencyUnknownBody {
                        body: anchor.body.as_u64(),
                    });
                }
            }
            if let Some(body) = entry.body_ref {
                if body.is_valid() && !subjects.contains(&body.as_u64()) {
                    return Err(CheckpointError::ResidencyUnknownBody {
                        body: body.as_u64(),
                    });
                }
            }
        }
        Ok(())
    }

    fn encode(&self) -> Result<Vec<u8>, CheckpointError> {
        if self.entries.len() > MAX_RESIDENCY_SUBJECTS {
            return Err(budget(
                "residency subjects",
                MAX_RESIDENCY_SUBJECTS,
                self.entries.len(),
            ));
        }
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(FORMAT_VERSION);
        let count = u32::try_from(self.entries.len()).map_err(|_| {
            budget(
                "residency subjects",
                MAX_RESIDENCY_SUBJECTS,
                self.entries.len(),
            )
        })?;
        out.extend_from_slice(&count.to_le_bytes());
        for entry in &self.entries {
            entry.validate().map_err(corrupt)?;
            out.extend_from_slice(&entry.id.to_le_bytes());
            out.push(entry.flags());
            if let Some(anchor) = entry.anchor {
                out.extend_from_slice(&anchor.body.as_u64().to_le_bytes());
                out.extend_from_slice(&anchor.chunk.x.to_le_bytes());
                out.extend_from_slice(&anchor.chunk.y.to_le_bytes());
                out.extend_from_slice(&anchor.chunk.z.to_le_bytes());
            }
            if let Some(body) = entry.body_ref {
                out.extend_from_slice(&body.as_u64().to_le_bytes());
            }
            if let Some(pos) = entry.logic_pos {
                out.extend_from_slice(&pos.x.to_bits().to_le_bytes());
                out.extend_from_slice(&pos.y.to_bits().to_le_bytes());
                out.extend_from_slice(&pos.z.to_bits().to_le_bytes());
            }
            if let Some(radius) = entry.observer_radius {
                out.push(radius);
            }
            if let Some((min, max)) = entry.footprint.and_then(ActorFootprint::corners) {
                for value in [min.x, min.y, min.z, max.x, max.y, max.z] {
                    out.extend_from_slice(&value.to_bits().to_le_bytes());
                }
            }
        }
        if out.len() > MAX_MODULE_PAYLOAD_BYTES {
            return Err(budget(
                "module payload",
                MAX_MODULE_PAYLOAD_BYTES,
                out.len(),
            ));
        }
        Ok(out)
    }

    fn decode(payload: &[u8]) -> Result<Self, CheckpointError> {
        if payload.len() > MAX_MODULE_PAYLOAD_BYTES {
            return Err(budget(
                "module payload",
                MAX_MODULE_PAYLOAD_BYTES,
                payload.len(),
            ));
        }
        let mut decoder = Decoder::new(payload)?;
        if decoder.take(MAGIC.len())? != MAGIC {
            return Err(corrupt("unknown residency checkpoint module format"));
        }
        if decoder.u8()? != FORMAT_VERSION {
            return Err(corrupt("unsupported residency checkpoint format version"));
        }
        let count = decoder.u32()? as usize;
        if count > MAX_RESIDENCY_SUBJECTS {
            return Err(budget("residency subjects", MAX_RESIDENCY_SUBJECTS, count));
        }
        let mut entries = Vec::with_capacity(count);
        let mut previous = None;
        for _ in 0..count {
            let id = decoder.u64()?;
            if id == 0 {
                return Err(corrupt("residency subject id 0 is invalid"));
            }
            if previous.is_some_and(|previous| id <= previous) {
                return Err(corrupt("residency subject ids are not strictly increasing"));
            }
            previous = Some(id);
            let flags = decoder.u8()?;
            if flags == 0 || flags & !KNOWN_FLAGS != 0 {
                return Err(corrupt(format!(
                    "invalid residency component flags {flags:#x}"
                )));
            }
            let anchor = if flags & FLAG_ANCHOR != 0 {
                Some(ChunkAnchor::new(
                    BodyKey::new(StableEntityId(decoder.u64()?)),
                    ChunkKey::new(decoder.i32()?, decoder.i32()?, decoder.i32()?),
                ))
            } else {
                None
            };
            let body_ref = if flags & FLAG_BODY_REF != 0 {
                Some(BodyKey::new(StableEntityId(decoder.u64()?)))
            } else {
                None
            };
            let logic_pos = if flags & FLAG_LOGIC_POS != 0 {
                Some(Vec3F::new(
                    FixedPoint::from_bits(decoder.i64()?),
                    FixedPoint::from_bits(decoder.i64()?),
                    FixedPoint::from_bits(decoder.i64()?),
                ))
            } else {
                None
            };
            let real = flags & FLAG_REAL != 0;
            let observer_radius = if flags & FLAG_OBSERVER != 0 {
                Some(decoder.u8()?)
            } else {
                None
            };
            let footprint = if flags & FLAG_FOOTPRINT != 0 {
                let min = Vec3::new(
                    f32::from_bits(decoder.u32()?),
                    f32::from_bits(decoder.u32()?),
                    f32::from_bits(decoder.u32()?),
                );
                let max = Vec3::new(
                    f32::from_bits(decoder.u32()?),
                    f32::from_bits(decoder.u32()?),
                    f32::from_bits(decoder.u32()?),
                );
                Some(ActorFootprint::new(min, max))
            } else {
                None
            };
            let capsule = flags & FLAG_CAPSULE != 0;
            let entry = ResidencyEntry {
                id,
                anchor,
                body_ref,
                logic_pos,
                real,
                observer_radius,
                footprint,
                capsule,
            };
            entry.validate().map_err(corrupt)?;
            entries.push(entry);
        }
        decoder.ensure_end()?;
        let checkpoint = Self { entries };
        checkpoint.validate_observer_budget()?;
        Ok(checkpoint)
    }
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, CheckpointError> {
        if bytes.len() > MAX_MODULE_PAYLOAD_BYTES {
            return Err(budget(
                "module payload",
                MAX_MODULE_PAYLOAD_BYTES,
                bytes.len(),
            ));
        }
        Ok(Self { bytes, pos: 0 })
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], CheckpointError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| corrupt("residency module offset overflow"))?;
        if end > self.bytes.len() {
            return Err(corrupt("residency module payload is truncated"));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, CheckpointError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, CheckpointError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes(
            bytes.try_into().expect("take returned four bytes"),
        ))
    }

    fn i32(&mut self) -> Result<i32, CheckpointError> {
        let bytes = self.take(4)?;
        Ok(i32::from_le_bytes(
            bytes.try_into().expect("take returned four bytes"),
        ))
    }

    fn u64(&mut self) -> Result<u64, CheckpointError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(
            bytes.try_into().expect("take returned eight bytes"),
        ))
    }

    fn i64(&mut self) -> Result<i64, CheckpointError> {
        let bytes = self.take(8)?;
        Ok(i64::from_le_bytes(
            bytes.try_into().expect("take returned eight bytes"),
        ))
    }

    fn ensure_end(&self) -> Result<(), CheckpointError> {
        if self.pos != self.bytes.len() {
            return Err(corrupt("residency module payload has trailing bytes"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use bevy::prelude::{App, FixedUpdate, MinimalPlugins, Transform};
    use game_engine::identity::StableIdAllocator;
    use game_engine::residency::{RequestSource, ResidencyPlugin, ResidencyTable};
    use game_engine::snapshot::GlobalSnapshot;
    use game_engine::voxel::{VoxelDirtySet, VoxelInterner};

    use crate::gameplay::{DeathPlugin, GameplayPlugin};
    use crate::simulation_rules::checkpoint::{capture, restore, VOXEL_MODULE_ID};
    use crate::simulation_rules::{CompiledSurvivalHost, UnloadedVoxelEdits};

    fn candidate_host(configured: bool) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(CompiledSurvivalHost::builtin().expect("生存宿主应可编译"));
        app.add_plugins((GameplayPlugin, DeathPlugin, ResidencyPlugin::default()));
        if configured {
            app.insert_resource(VoxelCheckpointConfig::new(0x51EE, 1));
            app.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
            app.init_resource::<VoxelDirtySet>();
            app.init_resource::<UnloadedVoxelEdits>();
        }
        app
    }

    fn live_host(configured: bool) -> App {
        let mut app = candidate_host(configured);
        app.finish();
        app.cleanup();
        app.world_mut().init_resource::<StableIdAllocator>();
        app.world_mut()
            .resource_mut::<StableIdAllocator>()
            .restore(1000);
        app
    }

    fn entity_by_id(world: &mut World, id: u64) -> Option<Entity> {
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(entity, stable)| (stable.0 == id).then_some(entity))
    }

    fn restore_error(snapshot: &GlobalSnapshot, candidate: App) -> CheckpointError {
        match restore(snapshot, candidate) {
            Err(error) => error,
            Ok(_) => panic!("restore 应当失败"),
        }
    }

    fn residency_module(snapshot: &GlobalSnapshot) -> &ModuleSnapshot {
        snapshot
            .modules
            .iter()
            .find(|module| module.id == RESIDENCY_MODULE_ID)
            .expect("驻留模块应存在")
    }

    #[test]
    fn moved_components_roundtrip_exactly_and_plugin_rebuilds_requests() {
        let mut live = live_host(true);
        let body_id = 7u64;
        let body = BodyKey::new(StableEntityId(body_id));
        let terrain = live
            .world_mut()
            .spawn((
                StableEntityId(body_id),
                VoxVolume::new(FixedPoint::from_num(1)),
            ))
            .id();
        assert!(live.world().get::<VoxVolume>(terrain).is_some());

        let initial_logic = LogicPos(Vec3F::new(
            FixedPoint::from_bits(123),
            FixedPoint::from_bits(-5),
            FixedPoint::from_bits(77),
        ));
        let moved_logic = LogicPos(Vec3F::new(
            FixedPoint::from_bits(game_engine::residency::CHUNK_EDGE_RAW * 2 + 123),
            FixedPoint::from_bits(-5),
            FixedPoint::from_bits(-game_engine::residency::CHUNK_EDGE_RAW - 7),
        ));
        let moved_chunk = game_engine::residency::chunk_of(moved_logic.0);
        let footprint = crate::world::actor::ActorFootprint::new(
            Vec3::new(-0.35, 0.0, -0.35),
            Vec3::new(0.35, 1.7, 0.35),
        );
        let observer_entity = live
            .world_mut()
            .spawn((
                StableEntityId(8),
                Transform::from_xyz(3.0, 4.0, 5.0),
                initial_logic,
                BodyRef(body),
                ChunkAnchor::new(body, ChunkKey::ZERO),
                Observer { radius: 3 },
                footprint,
            ))
            .id();
        let real_entity = live
            .world_mut()
            .spawn((
                StableEntityId(9),
                Transform::from_xyz(1.0, 0.0, 0.0),
                LogicPos(Vec3F::ZERO),
                BodyRef(body),
                ChunkAnchor::new(body, ChunkKey::ZERO),
                Real,
            ))
            .id();
        let _invalid_anchor = live
            .world_mut()
            .spawn((
                StableEntityId(10),
                ChunkAnchor::new(BodyKey::INVALID, ChunkKey::new(9, 0, 0)),
            ))
            .id();
        let transient_entity = live
            .world_mut()
            .spawn((
                StableEntityId(11),
                ChunkAnchor::new(body, ChunkKey::new(9, 1, 1)),
                SurvivalSaveOwnership::transient(),
            ))
            .id();

        live.world_mut()
            .entity_mut(observer_entity)
            .get_mut::<LogicPos>()
            .expect("逻辑位置")
            .0 = moved_logic.0;
        live.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            live.world().get::<ChunkAnchor>(observer_entity).copied(),
            Some(ChunkAnchor::new(body, moved_chunk))
        );
        assert_eq!(
            live.world().get::<ChunkAnchor>(real_entity).copied(),
            Some(ChunkAnchor::new(body, ChunkKey::ZERO))
        );
        assert!(live
            .world()
            .resource::<ResidencyTable>()
            .is_requested(body, moved_chunk));
        let _ = transient_entity;

        let snapshot = capture(live.world_mut()).expect("捕获驻留检查点");
        assert_eq!(
            residency_module(&snapshot).version,
            RESIDENCY_MODULE_VERSION
        );
        let decoded = decode_module(&residency_module(&snapshot).payload).expect("解码驻留模块");
        assert_eq!(
            decoded
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![8, 9, 10],
            "稳定主体升序且排除 Transient"
        );

        let (mut restored, _dynamic) = restore(&snapshot, candidate_host(true)).expect("恢复候选");
        let world = restored.world_mut();
        let observer = entity_by_id(world, 8).expect("观察者实体");
        assert_eq!(
            world.get::<LogicPos>(observer).map(|pos| pos.0),
            Some(moved_logic.0),
            "固定点逻辑位置逐位精确保真"
        );
        assert_eq!(
            world.get::<ChunkAnchor>(observer).copied(),
            Some(ChunkAnchor::new(body, moved_chunk))
        );
        assert_eq!(world.get::<BodyRef>(observer).map(|b| b.0), Some(body));
        assert_eq!(
            world.get::<Observer>(observer).map(|o| o.radius),
            Some(3),
            "Observer.radius 必须恢复"
        );
        assert_eq!(
            world
                .get::<crate::world::actor::ActorFootprint>(observer)
                .copied()
                .and_then(crate::world::actor::ActorFootprint::corners),
            footprint.corners(),
            "ActorFootprint 两角必须精确保真"
        );
        let real = entity_by_id(world, 9).expect("真实实体");
        assert!(world.get::<Real>(real).is_some());
        assert_eq!(
            world.get::<ChunkAnchor>(real).copied(),
            Some(ChunkAnchor::new(body, ChunkKey::ZERO))
        );
        let invalid = entity_by_id(world, 10).expect("未初始化锚点实体");
        assert_eq!(
            world.get::<ChunkAnchor>(invalid).copied(),
            Some(ChunkAnchor::new(BodyKey::INVALID, ChunkKey::new(9, 0, 0))),
            "合法未初始化锚点原样保留"
        );
        let transient = entity_by_id(world, 11).expect("Transient 主体仍按快照存在");
        assert!(
            world.get::<ChunkAnchor>(transient).is_none(),
            "Transient 不编码"
        );

        restored.world_mut().run_schedule(FixedUpdate);
        let table = restored.world().resource::<ResidencyTable>();
        assert!(
            table
                .requests_of(RequestSource::Observer(StableEntityId(8)))
                .contains(&(body, moved_chunk)),
            "恢复后驻留插件必须按恢复的锚点重建观察者请求"
        );
        assert!(
            table
                .requests_of(RequestSource::Agent(StableEntityId(9)))
                .contains(&(body, ChunkKey::ZERO)),
            "恢复后驻留插件必须重建 Real 请求"
        );
    }

    #[test]
    fn capture_and_restore_reject_invalid_references_and_contradictions() {
        // 引用非本次已存 VoxVolume 的主体。
        let mut live = live_host(true);
        live.world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        live.world_mut().spawn(StableEntityId(9));
        live.world_mut().spawn((
            StableEntityId(8),
            ChunkAnchor::new(BodyKey::new(StableEntityId(9)), ChunkKey::ZERO),
        ));
        assert_eq!(
            capture(live.world_mut()),
            Err(CheckpointError::ResidencyUnknownBody { body: 9 })
        );

        // Real 缺少 ChunkAnchor 属于存在性矛盾。
        let mut missing_anchor = live_host(true);
        let entity = missing_anchor
            .world_mut()
            .spawn((StableEntityId(8), Real, LogicPos::default()))
            .id();
        missing_anchor
            .world_mut()
            .entity_mut(entity)
            .remove::<ChunkAnchor>();
        assert!(matches!(
            capture(missing_anchor.world_mut()),
            Err(CheckpointError::ResidencyUnsupportedWorld { .. })
        ));

        // 损坏、版本不符、未知主体与引用非 VoxVolume 都拒绝。
        let mut valid = live_host(true);
        valid
            .world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        valid.world_mut().spawn(StableEntityId(9));
        valid.world_mut().spawn((
            StableEntityId(8),
            ChunkAnchor::new(BodyKey::new(StableEntityId(7)), ChunkKey::ZERO),
            BodyRef(BodyKey::new(StableEntityId(7))),
            LogicPos::default(),
            Real,
            Observer { radius: 1 },
        ));
        let snapshot = capture(valid.world_mut()).expect("捕获有效驻留快照");

        let mut truncated = snapshot.clone();
        truncated
            .modules
            .iter_mut()
            .find(|module| module.id == RESIDENCY_MODULE_ID)
            .expect("驻留模块")
            .payload
            .pop();
        assert!(matches!(
            restore(&truncated, candidate_host(true)),
            Err(CheckpointError::ModuleCorrupt {
                id: RESIDENCY_MODULE_ID,
                ..
            })
        ));

        let mut wrong_version = snapshot.clone();
        wrong_version
            .modules
            .iter_mut()
            .find(|module| module.id == RESIDENCY_MODULE_ID)
            .expect("驻留模块")
            .version += 1;
        assert_eq!(
            restore_error(&wrong_version, candidate_host(true)),
            CheckpointError::ModuleVersionMismatch {
                id: RESIDENCY_MODULE_ID,
                expected: RESIDENCY_MODULE_VERSION,
                actual: RESIDENCY_MODULE_VERSION + 1,
            }
        );

        let mut unknown_subject = snapshot.clone();
        unknown_subject.entities.retain(|item| item.id.0 != 8);
        unknown_subject.validate().expect("移除主体后仍合法");
        assert_eq!(
            restore_error(&unknown_subject, candidate_host(true)),
            CheckpointError::ResidencyUnknownSubject { entity: 8 }
        );

        let mut tampered = snapshot.clone();
        let payload = &residency_module(&tampered).payload;
        let mut decoded = decode_module(payload).expect("解码原始驻留模块");
        decoded.entries[0].anchor = Some(ChunkAnchor::new(
            BodyKey::new(StableEntityId(9)),
            ChunkKey::ZERO,
        ));
        decoded.entries[0].body_ref = Some(BodyKey::new(StableEntityId(9)));
        let module = tampered
            .modules
            .iter_mut()
            .find(|module| module.id == RESIDENCY_MODULE_ID)
            .expect("驻留模块");
        module.payload = decoded.encode().expect("重编码驻留模块");
        assert_eq!(
            restore_error(&tampered, candidate_host(true)),
            CheckpointError::ResidencyUnknownBody { body: 9 }
        );
    }

    #[cfg(feature = "physics")]
    #[test]
    fn physics_capsule_is_marked_and_rebuilt_with_velocity_linear() {
        use crate::gameplay::physics_player::PlayerCollider;
        use crate::gameplay::Velocity;
        use game_engine::voxel::LinearVelocity;

        let mut live = live_host(true);
        let body_id = 7u64;
        let body = BodyKey::new(StableEntityId(body_id));
        live.world_mut().spawn((
            StableEntityId(body_id),
            VoxVolume::new(FixedPoint::from_num(1)),
        ));
        let player = live
            .world_mut()
            .spawn((
                StableEntityId(8),
                Transform::from_xyz(1.0, 2.0, 3.0),
                Velocity {
                    linear: Vec3::new(0.5, -1.0, 2.0),
                },
                BodyRef(body),
                ChunkAnchor::new(body, ChunkKey::ZERO),
                LogicPos::default(),
                Observer { radius: 2 },
                crate::gameplay::physics_player::player_footprint(),
            ))
            .id();
        crate::gameplay::physics_player::attach_player_capsule(live.world_mut(), player);
        assert!(live.world().get::<PlayerCollider>(player).is_some());

        let snapshot = capture(live.world_mut()).expect("捕获带胶囊玩家");
        let decoded = decode_module(&residency_module(&snapshot).payload).expect("解码");
        let entry = decoded
            .entries
            .iter()
            .find(|entry| entry.id == 8)
            .expect("玩家驻留条目");
        assert!(entry.capsule, "physics PlayerCollider 存在性必须保存");
        assert!(entry.footprint.is_some());

        let (mut restored, _dynamic) =
            restore(&snapshot, candidate_host(true)).expect("恢复带胶囊玩家");
        let world = restored.world_mut();
        let restored_player = entity_by_id(world, 8).expect("恢复玩家");
        assert!(
            world.get::<PlayerCollider>(restored_player).is_some(),
            "恢复时必须用 attach_player_capsule 重建胶囊"
        );
        assert_eq!(
            world.get::<LinearVelocity>(restored_player).map(|v| v.0),
            Some(Vec3::new(0.5, -1.0, 2.0)),
            "LinearVelocity 必须从 Velocity 还原"
        );
    }

    #[cfg(not(feature = "physics"))]
    #[test]
    fn capsule_snapshot_is_rejected_without_physics_feature() {
        let mut live = live_host(true);
        let body = BodyKey::new(StableEntityId(7));
        live.world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        live.world_mut()
            .spawn((StableEntityId(8), ChunkAnchor::new(body, ChunkKey::ZERO)));
        let snapshot = capture(live.world_mut()).expect("捕获");
        let mut decoded =
            decode_module(&residency_module(&snapshot).payload).expect("解码驻留模块");
        decoded.entries[0].capsule = true;
        let mut tampered = snapshot.clone();
        tampered
            .modules
            .iter_mut()
            .find(|module| module.id == RESIDENCY_MODULE_ID)
            .expect("驻留模块")
            .payload = decoded.encode().expect("重编码");
        assert!(matches!(
            restore(&tampered, candidate_host(true)),
            Err(CheckpointError::ResidencyUnsupportedWorld { .. })
        ));
    }

    #[test]
    fn rejects_excessive_observer_radius_and_extreme_chunk_coordinates() {
        let mut radius_budget = live_host(true);
        let body = BodyKey::new(StableEntityId(7));
        radius_budget
            .world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        radius_budget.world_mut().spawn((
            StableEntityId(8),
            ChunkAnchor::new(body, ChunkKey::ZERO),
            Observer { radius: 255 },
        ));
        assert!(matches!(
            capture(radius_budget.world_mut()),
            Err(CheckpointError::ResidencyBudgetExceeded {
                resource: "observer request chunks",
                ..
            })
        ));

        let mut cumulative = live_host(true);
        cumulative
            .world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        for id in [8u64, 9] {
            cumulative.world_mut().spawn((
                StableEntityId(id),
                ChunkAnchor::new(body, ChunkKey::ZERO),
                Observer { radius: 50 },
            ));
        }
        assert!(matches!(
            capture(cumulative.world_mut()),
            Err(CheckpointError::ResidencyBudgetExceeded {
                resource: "observer request chunks",
                ..
            })
        ));

        let mut extreme_anchor = live_host(true);
        extreme_anchor
            .world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        extreme_anchor.world_mut().spawn((
            StableEntityId(8),
            ChunkAnchor::new(body, ChunkKey::new(i32::MAX, 0, 0)),
        ));
        assert!(matches!(
            capture(extreme_anchor.world_mut()),
            Err(CheckpointError::ResidencyUnsupportedWorld { .. })
        ));

        let mut extreme_logic = live_host(true);
        extreme_logic
            .world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        extreme_logic.world_mut().spawn((
            StableEntityId(8),
            LogicPos(Vec3F::new(
                FixedPoint::from_bits(i64::MAX / 2),
                FixedPoint::ZERO,
                FixedPoint::ZERO,
            )),
        ));
        assert!(matches!(
            capture(extreme_logic.world_mut()),
            Err(CheckpointError::ResidencyUnsupportedWorld { .. })
        ));
    }

    #[test]
    fn no_space_path_remains_unchanged_without_voxel_config() {
        let mut plain = live_host(false);
        plain
            .world_mut()
            .spawn((StableEntityId(1), Transform::from_xyz(1.0, 2.0, 3.0)));
        let snapshot = capture(plain.world_mut()).expect("无空间捕获");
        assert_eq!(snapshot.modules.len(), 3);
        assert!(snapshot
            .modules
            .iter()
            .all(|module| module.id != RESIDENCY_MODULE_ID));
        let (mut restored, _dynamic) =
            restore(&snapshot, candidate_host(false)).expect("无空间恢复");
        assert!(entity_by_id(restored.world_mut(), 1).is_some());

        let mut no_space_anchor = live_host(false);
        no_space_anchor
            .world_mut()
            .spawn((StableEntityId(2), ChunkAnchor::default()));
        assert_eq!(
            capture(no_space_anchor.world_mut()),
            Err(CheckpointError::VoxelConfigMissing)
        );
    }

    #[test]
    fn residency_module_is_absent_when_no_residency_components_exist() {
        let mut live = live_host(true);
        live.world_mut()
            .spawn((StableEntityId(7), VoxVolume::new(FixedPoint::from_num(1))));
        let snapshot = capture(live.world_mut()).expect("仅体素捕获");
        assert!(
            snapshot
                .modules
                .iter()
                .all(|module| module.id != RESIDENCY_MODULE_ID),
            "空驻留段不产生模块，保持已有体素快照模块集合"
        );
        assert!(snapshot
            .modules
            .iter()
            .any(|module| module.id == VOXEL_MODULE_ID));
    }
}
