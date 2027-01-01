//! 新版检查点的体素编辑段。
//!
//! 由显式可选的 [`VoxelCheckpointConfig`] 资源驱动：配置缺席时完全不触碰体素状态，
//! 保持无体素宿主的快照字节与行为不变。配置存在时只持久化：
//!
//! - 生成种子与生成器版本（未编辑地形由匹配生成器重建）；
//! - 每个体素卷的稳定主体身份与 `voxel_size`（必要卷身份）；
//! - 实际编辑过的块内容（已加载的走 `VoxVolume` + `export_chunk`，已卸载的走
//!   [`UnloadedVoxelEdits`] 索引）。
//!
//! 编码为魔数 + 内部格式版本 + 升序二进制，所有主体、块键与字节都有确定顺序和
//! 固定上限。恢复前先完整解码、校验块内容并确认主体存在，再绑定到候选宿主已恢复
//! 的稳定实体；缺失配置、未知主体、损坏、预算溢出、不支持的体素世界以及旧
//! `SaveStore` 混用一律拒绝，绝不静默漏存。

use std::collections::{BTreeMap, BTreeSet};

use bevy::prelude::{Entity, Resource, World};
use game_engine::body_key::BodyKey;
use game_engine::identity::StableEntityId;
use game_engine::math::FixedPoint;
use game_engine::save::{export_chunk, install_chunk};
use game_engine::snapshot::{ModuleSnapshot, MAX_MODULE_PAYLOAD_BYTES};
use game_engine::voxel::{
    dec_ref_recursive, ChunkKey, VoxInterner, VoxVolume, VoxelBox, VoxelDirtySet, VoxelInterner,
};

use super::{CheckpointError, VOXEL_MODULE_ID, VOXEL_MODULE_VERSION};
use crate::static_data::voxel::{BiomeId, DEFAULT_BIOME};
use crate::voxel::stream::VoxelStreamConfig;
use crate::voxel::terrain::TerrainConfig;
use crate::world::WorldSeed;

mod partitioned;

pub(super) use partitioned::{decode_partitioned_module, reject_unexpected_chunks};

const MAGIC: &[u8; 8] = b"VXCKVOX1";
const FORMAT_VERSION: u8 = 2;
const MAX_VOXEL_BODIES: usize = 4096;
const MAX_VOXEL_EDITS: usize = MAX_MODULE_PAYLOAD_BYTES / 16;
const HEADER_BYTES: usize = 8 + 1 + 8 + 4 + 1 + 4;
const BODY_FIXED_BYTES: usize = 8 + 8 + 4 + 4;
const CHUNK_FIXED_BYTES: usize = 12 + 4;

/// 体素检查点的显式宿主配置。
///
/// 只有插入该资源的宿主才会在检查点中写入体素模块；缺席时不得存在体素卷、节点池、
/// 脏集或卸载编辑索引，否则捕获会拒绝而不是静默漏存。
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoxelCheckpointConfig {
    /// 世界生成种子。
    pub seed: u64,
    /// 地形生成器版本。
    pub generator_version: u32,
    /// 地形生物群系（决定未编辑地形的重建结果）。
    pub biome: BiomeId,
}

impl VoxelCheckpointConfig {
    /// 构造体素检查点配置（默认 [`DEFAULT_BIOME`]）。
    #[must_use]
    pub const fn new(seed: u64, generator_version: u32) -> Self {
        Self {
            seed,
            generator_version,
            biome: DEFAULT_BIOME,
        }
    }

    /// 显式指定地形生物群系。
    #[must_use]
    pub const fn with_biome(mut self, biome: BiomeId) -> Self {
        self.biome = biome;
        self
    }
}

struct CaptureBudget {
    bytes: usize,
    edits: usize,
}

impl CaptureBudget {
    fn for_bodies(body_count: usize) -> Result<Self, CheckpointError> {
        let body_bytes = body_count
            .checked_mul(BODY_FIXED_BYTES)
            .ok_or_else(|| budget("module payload", MAX_MODULE_PAYLOAD_BYTES, usize::MAX))?;
        let bytes = HEADER_BYTES
            .checked_add(body_bytes)
            .ok_or_else(|| budget("module payload", MAX_MODULE_PAYLOAD_BYTES, usize::MAX))?;
        if bytes > MAX_MODULE_PAYLOAD_BYTES {
            return Err(budget("module payload", MAX_MODULE_PAYLOAD_BYTES, bytes));
        }
        Ok(Self { bytes, edits: 0 })
    }

    fn add_edit(&mut self, content_len: usize) -> Result<(), CheckpointError> {
        let next_edits = self
            .edits
            .checked_add(1)
            .ok_or_else(|| budget("voxel edits", MAX_VOXEL_EDITS, usize::MAX))?;
        if next_edits > MAX_VOXEL_EDITS {
            return Err(budget("voxel edits", MAX_VOXEL_EDITS, next_edits));
        }
        let chunk_bytes = CHUNK_FIXED_BYTES
            .checked_add(content_len)
            .ok_or_else(|| budget("module payload", MAX_MODULE_PAYLOAD_BYTES, usize::MAX))?;
        let next_bytes = self
            .bytes
            .checked_add(chunk_bytes)
            .ok_or_else(|| budget("module payload", MAX_MODULE_PAYLOAD_BYTES, usize::MAX))?;
        if next_bytes > MAX_MODULE_PAYLOAD_BYTES {
            return Err(budget(
                "module payload",
                MAX_MODULE_PAYLOAD_BYTES,
                next_bytes,
            ));
        }
        self.edits = next_edits;
        self.bytes = next_bytes;
        Ok(())
    }
}

trait VoxelEditBudget: Sized {
    fn new(body_count: usize) -> Result<Self, CheckpointError>;
    fn add_edit(&mut self, content_len: usize) -> Result<(), CheckpointError>;
}

impl VoxelEditBudget for CaptureBudget {
    fn new(body_count: usize) -> Result<Self, CheckpointError> {
        Self::for_bodies(body_count)
    }

    fn add_edit(&mut self, content_len: usize) -> Result<(), CheckpointError> {
        Self::add_edit(self, content_len)
    }
}

fn identity_mismatch(
    config: VoxelCheckpointConfig,
    actual_seed: u64,
    actual_generator_version: u32,
    actual_biome: BiomeId,
) -> CheckpointError {
    CheckpointError::VoxelIdentityMismatch {
        expected_seed: config.seed,
        expected_generator_version: config.generator_version,
        expected_biome: config.biome,
        actual_seed,
        actual_generator_version,
        actual_biome,
    }
}

/// 若宿主还安装了真实生成资源，它们必须与检查点配置身份一致。
fn validate_world_identity(
    world: &World,
    config: VoxelCheckpointConfig,
) -> Result<(), CheckpointError> {
    if let Some(seed) = world.get_resource::<WorldSeed>() {
        if seed.0 != config.seed {
            return Err(identity_mismatch(
                config,
                seed.0,
                config.generator_version,
                config.biome,
            ));
        }
    }
    if let Some(stream) = world.get_resource::<VoxelStreamConfig>() {
        if stream.generator_version != config.generator_version {
            return Err(identity_mismatch(
                config,
                config.seed,
                stream.generator_version,
                config.biome,
            ));
        }
    }
    if let Some(terrain) = world.get_resource::<TerrainConfig>() {
        if terrain.seed != config.seed || terrain.biome != config.biome {
            return Err(identity_mismatch(
                config,
                terrain.seed,
                config.generator_version,
                terrain.biome,
            ));
        }
    }
    Ok(())
}

/// 已卸载但仍被编辑过的体素块索引。
///
/// 按 `(BodyKey, ChunkKey)` 升序保存 `export_chunk` 产生的确定字节；后续流式接线
/// 在卸载时写入、重新加载时按 `(body, key)` 取回。该资源由本模块恢复填充，也是
/// 检查点捕获时持久化已卸载编辑的唯一来源。
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct UnloadedVoxelEdits {
    entries: BTreeMap<(BodyKey, ChunkKey), Vec<u8>>,
    /// 条目数和单条长度均至多 64 位，宽计数器使替换和移除也能精确记账。
    payload_bytes: u128,
}

impl UnloadedVoxelEdits {
    /// 空索引。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 条目数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 按键取回已卸载块的导出字节（只读）。
    #[must_use]
    pub fn get(&self, body: BodyKey, key: ChunkKey) -> Option<&[u8]> {
        self.entries.get(&(body, key)).map(Vec::as_slice)
    }

    /// 写入（或替换）某个已卸载块的导出字节，返回被替换的旧字节。
    pub fn insert(&mut self, body: BodyKey, key: ChunkKey, bytes: Vec<u8>) -> Option<Vec<u8>> {
        let added = bytes.len();
        let old = self.entries.insert((body, key), bytes);
        let removed = old.as_ref().map_or(0, Vec::len);
        self.payload_bytes = self.payload_bytes - removed as u128 + added as u128;
        old
    }

    /// 按键取回并移除已卸载块字节，返回给流式重载安装。
    pub fn take(&mut self, body: BodyKey, key: ChunkKey) -> Option<Vec<u8>> {
        let removed = self.entries.remove(&(body, key))?;
        self.payload_bytes -= removed.len() as u128;
        Some(removed)
    }

    /// 按键移除并返回已卸载块字节（[`take`](Self::take) 的别名）。
    pub fn remove(&mut self, body: BodyKey, key: ChunkKey) -> Option<Vec<u8>> {
        self.take(body, key)
    }

    /// 按键升序遍历 `((body, key), bytes)`，顺序确定。
    pub fn iter(&self) -> impl Iterator<Item = ((BodyKey, ChunkKey), &[u8])> + '_ {
        self.entries
            .iter()
            .map(|(&key, bytes)| (key, bytes.as_slice()))
    }

    /// 已保留编辑的实际载荷总字节数（正常路径每次增删维护，O(1) 读取）。
    ///
    /// 超过平台整数范围时饱和为 `usize::MAX`；准入方按超预算处理。
    #[must_use]
    pub fn payload_bytes(&self) -> usize {
        self.checked_payload_bytes().unwrap_or(usize::MAX)
    }

    /// 已保留编辑的实际载荷总字节数；溢出返回 `None`。
    #[must_use]
    pub fn checked_payload_bytes(&self) -> Option<usize> {
        usize::try_from(self.payload_bytes).ok()
    }
}

fn corrupt(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::ModuleCorrupt {
        id: VOXEL_MODULE_ID,
        reason: reason.into(),
    }
}

fn unsupported(reason: impl Into<String>) -> CheckpointError {
    CheckpointError::VoxelUnsupportedWorld {
        reason: reason.into(),
    }
}

fn budget(resource: &'static str, limit: usize, actual: usize) -> CheckpointError {
    CheckpointError::VoxelBudgetExceeded {
        resource,
        limit,
        actual,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BodyRecord {
    body: BodyKey,
    voxel_size_bits: i64,
    loaded: BTreeMap<ChunkKey, Vec<u8>>,
    unloaded: BTreeMap<ChunkKey, Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VoxelCheckpoint {
    seed: u64,
    generator_version: u32,
    biome: BiomeId,
    bodies: BTreeMap<BodyKey, BodyRecord>,
}

fn validate_chunk_content(bytes: &[u8]) -> Result<(), String> {
    let mut interner = VoxInterner::<u8>::with_memory_budget(64 * 1024);
    let mut volume = VoxVolume::new(FixedPoint::from_num(1));
    match install_chunk(&mut volume, ChunkKey::ZERO, bytes, &mut interner) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// 宿主世界是否携带任何体素状态（用于检测未配置的体素世界）。
pub(super) fn world_present(world: &World) -> bool {
    if world.contains_resource::<VoxelInterner>()
        || world.contains_resource::<VoxelDirtySet>()
        || world.contains_resource::<UnloadedVoxelEdits>()
        || world.contains_resource::<TerrainConfig>()
        || world.contains_resource::<VoxelStreamConfig>()
    {
        return true;
    }
    world
        .iter_entities()
        .any(|entity| entity.contains::<VoxVolume>())
}

fn captured_body_entities(
    world: &World,
    subjects: &BTreeSet<u64>,
) -> Result<BTreeMap<BodyKey, (Entity, i64)>, CheckpointError> {
    let mut bodies = BTreeMap::new();
    for entity_ref in world.iter_entities() {
        let Some(volume) = entity_ref.get::<VoxVolume>() else {
            continue;
        };
        let Some(&stable) = entity_ref.get::<StableEntityId>() else {
            return Err(unsupported("VoxVolume entity is missing StableEntityId"));
        };
        if stable.0 == 0 {
            return Err(unsupported("VoxVolume entity has invalid stable id 0"));
        }
        if !subjects.contains(&stable.0) {
            return Err(CheckpointError::VoxelUnknownSubject { body: stable.0 });
        }
        let bits = volume.voxel_size.to_bits();
        if bits <= 0 {
            return Err(unsupported(format!(
                "body {} has non-positive voxel_size bits {bits}",
                stable.0
            )));
        }
        let body = BodyKey::new(stable);
        if bodies.insert(body, (entity_ref.id(), bits)).is_some() {
            return Err(unsupported(format!(
                "duplicate VoxVolume body {}",
                stable.0
            )));
        }
    }
    Ok(bodies)
}

/// 捕获体素编辑模块；未显式配置时不产生模块，但存在体素状态则拒绝。
pub(super) fn capture_module(
    world: &World,
    subjects: &BTreeSet<u64>,
) -> Result<Option<ModuleSnapshot>, CheckpointError> {
    let Some(checkpoint) = collect_checkpoint::<CaptureBudget>(world, subjects)? else {
        return Ok(None);
    };
    let payload = checkpoint.encode()?;
    Ok(Some(ModuleSnapshot {
        id: VOXEL_MODULE_ID.to_owned(),
        version: VOXEL_MODULE_VERSION,
        payload,
    }))
}

/// 捕获分块体素模块：全局模块只保存地形身份与分块根哈希，块内容放入独立分块列表。
type PartitionedModule = (ModuleSnapshot, Vec<Vec<u8>>);

pub(super) fn capture_partitioned_module(
    world: &World,
    subjects: &BTreeSet<u64>,
) -> Result<Option<PartitionedModule>, CheckpointError> {
    let Some(checkpoint) =
        collect_checkpoint::<partitioned::PartitionCaptureBudget>(world, subjects)?
    else {
        return Ok(None);
    };
    let (payload, chunks) = partitioned::encode_partitioned(&checkpoint)?;
    Ok(Some((
        ModuleSnapshot {
            id: VOXEL_MODULE_ID.to_owned(),
            version: VOXEL_MODULE_VERSION,
            payload,
        },
        chunks,
    )))
}

fn collect_checkpoint<B: VoxelEditBudget>(
    world: &World,
    subjects: &BTreeSet<u64>,
) -> Result<Option<VoxelCheckpoint>, CheckpointError> {
    let Some(&config) = world.get_resource::<VoxelCheckpointConfig>() else {
        if world_present(world) {
            return Err(CheckpointError::VoxelConfigMissing);
        }
        return Ok(None);
    };
    validate_world_identity(world, config)?;
    let interner = world
        .get_resource::<VoxelInterner>()
        .ok_or_else(|| unsupported("voxel checkpoint requires VoxelInterner"))?;
    let dirty = world
        .get_resource::<VoxelDirtySet>()
        .ok_or_else(|| unsupported("voxel checkpoint requires VoxelDirtySet"))?;

    let body_entities = captured_body_entities(world, subjects)?;
    if body_entities.len() > MAX_VOXEL_BODIES {
        return Err(budget(
            "voxel bodies",
            MAX_VOXEL_BODIES,
            body_entities.len(),
        ));
    }
    let mut capture_budget = B::new(body_entities.len())?;
    let mut bodies: BTreeMap<BodyKey, BodyRecord> = body_entities
        .iter()
        .map(|(&body, &(_, voxel_size_bits))| {
            (
                body,
                BodyRecord {
                    body,
                    voxel_size_bits,
                    loaded: BTreeMap::new(),
                    unloaded: BTreeMap::new(),
                },
            )
        })
        .collect();

    let mut unloaded_edits: BTreeMap<(BodyKey, ChunkKey), Vec<u8>> = BTreeMap::new();
    if let Some(index) = world.get_resource::<UnloadedVoxelEdits>() {
        for (&(body, key), bytes) in &index.entries {
            if !body.is_valid() {
                return Err(unsupported("unloaded voxel edit has invalid body key"));
            }
            if !subjects.contains(&body.as_u64()) {
                return Err(CheckpointError::VoxelUnknownSubject {
                    body: body.as_u64(),
                });
            }
            let Some(&(entity, _)) = body_entities.get(&body) else {
                return Err(unsupported(format!(
                    "unloaded edit body {} has no VoxVolume",
                    body.as_u64()
                )));
            };
            let volume = world
                .get::<VoxVolume>(entity)
                .ok_or_else(|| unsupported("unloaded edit body lost VoxVolume"))?;
            if volume.contains_chunk(&key) {
                return Err(unsupported(format!(
                    "chunk {:?} of body {} is both loaded and in UnloadedVoxelEdits",
                    key,
                    body.as_u64()
                )));
            }
            capture_budget.add_edit(bytes.len())?;
            validate_chunk_content(bytes).map_err(|reason| {
                corrupt(format!(
                    "unloaded edited chunk {:?} of body {} is corrupt: {reason}",
                    key,
                    body.as_u64()
                ))
            })?;
            unloaded_edits.insert((body, key), bytes.clone());
        }
    }

    for (body, key) in dirty.edited_keys() {
        let Some(body) = body else {
            return Err(unsupported(
                "bodyless VoxelDirtySet edits cannot be checkpointed",
            ));
        };
        if !body.is_valid() {
            return Err(unsupported("voxel edit has invalid body key"));
        }
        if !subjects.contains(&body.as_u64()) {
            return Err(CheckpointError::VoxelUnknownSubject {
                body: body.as_u64(),
            });
        }
        let Some(&(entity, _)) = body_entities.get(&body) else {
            return Err(unsupported(format!(
                "edited body {} has no VoxVolume",
                body.as_u64()
            )));
        };
        let volume = world
            .get::<VoxVolume>(entity)
            .ok_or_else(|| unsupported("edited body lost VoxVolume"))?;
        if volume.contains_chunk(&key) {
            let bytes = export_chunk(volume, key, interner.inner()).ok_or_else(|| {
                unsupported(format!(
                    "edited chunk {:?} of body {} is missing from VoxVolume",
                    key,
                    body.as_u64()
                ))
            })?;
            capture_budget.add_edit(bytes.len())?;
            bodies
                .get_mut(&body)
                .expect("body map built from same entity scan")
                .loaded
                .insert(key, bytes);
        } else if !unloaded_edits.contains_key(&(body, key)) {
            return Err(unsupported(format!(
                "edited chunk {:?} of body {} is missing from both VoxVolume and UnloadedVoxelEdits",
                key,
                body.as_u64()
            )));
        }
    }

    for ((body, key), bytes) in unloaded_edits {
        bodies
            .get_mut(&body)
            .expect("unloaded edits validated body volume")
            .unloaded
            .insert(key, bytes);
    }

    Ok(Some(VoxelCheckpoint {
        seed: config.seed,
        generator_version: config.generator_version,
        biome: config.biome,
        bodies,
    }))
}

/// 解码并完整校验体素模块负载（包括每个块内容字节）。
pub(super) fn decode_module(payload: &[u8]) -> Result<VoxelCheckpoint, CheckpointError> {
    VoxelCheckpoint::decode(payload)
}

/// 在修改候选 App 之前校验体素主体、宿主配置与资源。
pub(super) fn preflight_restore(
    world: &World,
    checkpoint: &VoxelCheckpoint,
    subjects: &BTreeSet<u64>,
) -> Result<(), CheckpointError> {
    checkpoint.validate_subjects(subjects)?;
    let Some(config) = world.get_resource::<VoxelCheckpointConfig>() else {
        return Err(CheckpointError::VoxelConfigMissing);
    };
    if config.seed != checkpoint.seed
        || config.generator_version != checkpoint.generator_version
        || config.biome != checkpoint.biome
    {
        return Err(CheckpointError::VoxelIdentityMismatch {
            expected_seed: checkpoint.seed,
            expected_generator_version: checkpoint.generator_version,
            expected_biome: checkpoint.biome,
            actual_seed: config.seed,
            actual_generator_version: config.generator_version,
            actual_biome: config.biome,
        });
    }
    validate_world_identity(world, *config)?;
    if world.get_resource::<VoxelInterner>().is_none() {
        return Err(unsupported("voxel restore requires VoxelInterner"));
    }
    if world.get_resource::<VoxelDirtySet>().is_none() {
        return Err(unsupported("voxel restore requires VoxelDirtySet"));
    }
    if world
        .get_resource::<UnloadedVoxelEdits>()
        .is_some_and(|index| !index.is_empty())
    {
        return Err(unsupported("candidate already contains UnloadedVoxelEdits"));
    }
    if world
        .iter_entities()
        .any(|entity| entity.contains::<VoxVolume>())
    {
        return Err(unsupported("candidate already contains VoxVolume entities"));
    }
    Ok(())
}

impl VoxelCheckpoint {
    pub(super) fn validate_subjects(
        &self,
        subjects: &BTreeSet<u64>,
    ) -> Result<(), CheckpointError> {
        for body in self.bodies.keys() {
            if !subjects.contains(&body.as_u64()) {
                return Err(CheckpointError::VoxelUnknownSubject {
                    body: body.as_u64(),
                });
            }
        }
        Ok(())
    }

    fn encode(&self) -> Result<Vec<u8>, CheckpointError> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(FORMAT_VERSION);
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&self.generator_version.to_le_bytes());
        out.push(self.biome.0);
        put_count(&mut out, self.bodies.len(), "voxel bodies")?;
        for (body, record) in &self.bodies {
            out.extend_from_slice(&body.as_u64().to_le_bytes());
            out.extend_from_slice(&record.voxel_size_bits.to_le_bytes());
            put_count(&mut out, record.loaded.len(), "voxel edits")?;
            put_chunks(&mut out, &record.loaded)?;
            put_count(&mut out, record.unloaded.len(), "voxel edits")?;
            put_chunks(&mut out, &record.unloaded)?;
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
        let mut decoder = Decoder::new(payload)?;
        if decoder.take(MAGIC.len())? != MAGIC {
            return Err(corrupt("unknown voxel checkpoint module format"));
        }
        if decoder.u8()? != FORMAT_VERSION {
            return Err(corrupt("unsupported voxel checkpoint format version"));
        }
        let seed = decoder.u64()?;
        let generator_version = decoder.u32()?;
        let biome = BiomeId(decoder.u8()?);
        let body_count = decoder.u32()? as usize;
        if body_count > MAX_VOXEL_BODIES {
            return Err(budget("voxel bodies", MAX_VOXEL_BODIES, body_count));
        }
        let mut bodies = BTreeMap::new();
        let mut previous_body = None;
        let mut total_edits = 0usize;
        for _ in 0..body_count {
            let id = decoder.u64()?;
            if id == 0 {
                return Err(corrupt("voxel body id 0 is invalid"));
            }
            if previous_body.is_some_and(|previous| id <= previous) {
                return Err(corrupt("voxel body ids are not strictly increasing"));
            }
            previous_body = Some(id);
            let voxel_size_bits = decoder.i64()?;
            if voxel_size_bits <= 0 {
                return Err(corrupt(format!(
                    "voxel body {id} has non-positive voxel_size bits {voxel_size_bits}"
                )));
            }
            let loaded_count = decoder.u32()? as usize;
            total_edits = add_edit_count(total_edits, loaded_count)?;
            let loaded = decoder.chunk_map(loaded_count)?;
            let unloaded_count = decoder.u32()? as usize;
            total_edits = add_edit_count(total_edits, unloaded_count)?;
            let unloaded = decoder.chunk_map(unloaded_count)?;
            if loaded.keys().any(|key| unloaded.contains_key(key)) {
                return Err(corrupt(format!(
                    "voxel body {id} lists the same chunk as loaded and unloaded"
                )));
            }
            let body = BodyKey::new(StableEntityId(id));
            let record = BodyRecord {
                body,
                voxel_size_bits,
                loaded,
                unloaded,
            };
            if bodies.insert(body, record).is_some() {
                return Err(corrupt(format!("duplicate voxel body {id}")));
            }
        }
        decoder.ensure_end()?;
        Ok(Self {
            seed,
            generator_version,
            biome,
            bodies,
        })
    }

    fn restore_into(&self, world: &mut World) -> Result<(), CheckpointError> {
        let mut shell_map: BTreeMap<u64, Entity> = BTreeMap::new();
        for (entity, &stable) in world.query::<(Entity, &StableEntityId)>().iter(world) {
            if shell_map.insert(stable.0, entity).is_some() {
                return Err(unsupported(format!(
                    "duplicate restored stable entity {}",
                    stable.0
                )));
            }
        }
        for (body, record) in &self.bodies {
            let id = body.as_u64();
            let Some(&entity) = shell_map.get(&id) else {
                return Err(CheckpointError::VoxelUnknownSubject { body: id });
            };
            if world.get::<VoxVolume>(entity).is_some() {
                return Err(unsupported(format!(
                    "restored entity {id} already has VoxVolume"
                )));
            }
            world
                .entity_mut(entity)
                .insert(VoxVolume::new(FixedPoint::from_bits(
                    record.voxel_size_bits,
                )));
        }

        world.resource_scope::<VoxelInterner, _>(
            |world, mut interner| -> Result<(), CheckpointError> {
                for (body, record) in &self.bodies {
                    let entity = shell_map[&body.as_u64()];
                    let mut entity_mut = world.entity_mut(entity);
                    let mut volume = entity_mut
                        .get_mut::<VoxVolume>()
                        .ok_or_else(|| unsupported("restored body lost VoxVolume"))?;
                    for (key, bytes) in &record.loaded {
                        let old = install_chunk(&mut volume, *key, bytes, interner.inner_mut())
                            .map_err(|error| {
                                corrupt(format!(
                                    "cannot restore chunk {:?} of body {}: {error}",
                                    key,
                                    body.as_u64()
                                ))
                            })?;
                        if let Some(old) = old {
                            dec_ref_recursive(interner.inner_mut(), &old.get_root_id());
                        }
                    }
                }
                Ok(())
            },
        )?;

        {
            let mut dirty = world
                .get_resource_mut::<VoxelDirtySet>()
                .ok_or_else(|| unsupported("voxel restore requires VoxelDirtySet"))?;
            for (body, record) in &self.bodies {
                for &key in record.loaded.keys() {
                    dirty.mark_edited_for(Some(*body), key, VoxelBox::FULL);
                }
            }
        }

        if !world.contains_resource::<UnloadedVoxelEdits>() {
            world.insert_resource(UnloadedVoxelEdits::new());
        }
        {
            let mut index = world
                .get_resource_mut::<UnloadedVoxelEdits>()
                .ok_or_else(|| unsupported("voxel restore requires UnloadedVoxelEdits"))?;
            for (body, record) in &self.bodies {
                for (key, bytes) in &record.unloaded {
                    index.insert(*body, *key, bytes.clone());
                }
            }
        }
        Ok(())
    }
}

fn add_edit_count(total: usize, count: usize) -> Result<usize, CheckpointError> {
    let next = total
        .checked_add(count)
        .ok_or_else(|| budget("voxel edits", MAX_VOXEL_EDITS, usize::MAX))?;
    if next > MAX_VOXEL_EDITS {
        return Err(budget("voxel edits", MAX_VOXEL_EDITS, next));
    }
    Ok(next)
}

fn put_count(
    out: &mut Vec<u8>,
    count: usize,
    resource: &'static str,
) -> Result<(), CheckpointError> {
    let count = u32::try_from(count).map_err(|_| budget(resource, u32::MAX as usize, count))?;
    out.extend_from_slice(&count.to_le_bytes());
    Ok(())
}

fn put_chunks(
    out: &mut Vec<u8>,
    chunks: &BTreeMap<ChunkKey, Vec<u8>>,
) -> Result<(), CheckpointError> {
    for (key, bytes) in chunks {
        out.extend_from_slice(&key.x.to_le_bytes());
        out.extend_from_slice(&key.y.to_le_bytes());
        out.extend_from_slice(&key.z.to_le_bytes());
        let len = u32::try_from(bytes.len())
            .map_err(|_| budget("voxel chunk content", MAX_MODULE_PAYLOAD_BYTES, bytes.len()))?;
        let next_len = out
            .len()
            .checked_add(4)
            .and_then(|len| len.checked_add(bytes.len()))
            .ok_or_else(|| budget("module payload", MAX_MODULE_PAYLOAD_BYTES, usize::MAX))?;
        if next_len > MAX_MODULE_PAYLOAD_BYTES {
            return Err(budget("module payload", MAX_MODULE_PAYLOAD_BYTES, next_len));
        }
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
    }
    Ok(())
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, CheckpointError> {
        Self::bounded(bytes, MAX_MODULE_PAYLOAD_BYTES, "module payload")
    }

    fn bounded(
        bytes: &'a [u8],
        limit: usize,
        resource: &'static str,
    ) -> Result<Self, CheckpointError> {
        if bytes.len() > limit {
            return Err(budget(resource, limit, bytes.len()));
        }
        Ok(Self { bytes, pos: 0 })
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], CheckpointError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| corrupt("voxel module offset overflow"))?;
        if end > self.bytes.len() {
            return Err(corrupt("voxel module payload is truncated"));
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
            return Err(corrupt("voxel module payload has trailing bytes"));
        }
        Ok(())
    }

    fn chunk_map(&mut self, count: usize) -> Result<BTreeMap<ChunkKey, Vec<u8>>, CheckpointError> {
        let mut chunks = BTreeMap::new();
        let mut previous_key = None;
        for _ in 0..count {
            let key = ChunkKey::new(self.i32()?, self.i32()?, self.i32()?);
            if previous_key.is_some_and(|previous| key <= previous) {
                return Err(corrupt("voxel chunk keys are not strictly increasing"));
            }
            previous_key = Some(key);
            let len = self.u32()? as usize;
            if len == 0 {
                return Err(corrupt("voxel chunk content is empty"));
            }
            if len > MAX_MODULE_PAYLOAD_BYTES {
                return Err(budget("voxel chunk content", MAX_MODULE_PAYLOAD_BYTES, len));
            }
            let content = self.take(len)?;
            validate_chunk_content(content)
                .map_err(|reason| corrupt(format!("voxel chunk content is corrupt: {reason}")))?;
            chunks.insert(key, content.to_vec());
        }
        Ok(chunks)
    }
}

/// 检查点恢复时由父模块调用：先校验体素身份与主体，再在候选实体上安装体素。
pub(super) fn restore_voxel(
    world: &mut World,
    checkpoint: &VoxelCheckpoint,
    subjects: &BTreeSet<u64>,
) -> Result<(), CheckpointError> {
    checkpoint.validate_subjects(subjects)?;
    checkpoint.restore_into(world)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicU64, Ordering};

    use bevy::math::IVec3;
    use bevy::prelude::*;
    use game_engine::identity::StableIdAllocator;
    use game_engine::save::{SaveConfig, SaveStore};
    use game_engine::snapshot::GlobalSnapshot;
    use game_engine::voxel::{MaxDepth, VoxOpsRead, VoxOpsWrite, VoxTree, CHUNK_DEPTH};

    use crate::gameplay::{DeathPlugin, GameplayPlugin};
    use crate::simulation_rules::checkpoint::{capture, restore, CheckpointError};
    use crate::simulation_rules::CompiledSurvivalHost;

    const SEED: u64 = 0x51EED;
    const GENERATOR_VERSION: u32 = 7;
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(super) fn candidate_host(configured: bool) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(CompiledSurvivalHost::builtin().expect("生存宿主应可编译"));
        app.add_plugins((GameplayPlugin, DeathPlugin));
        if configured {
            app.insert_resource(VoxelCheckpointConfig::new(SEED, GENERATOR_VERSION));
            app.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
            app.init_resource::<VoxelDirtySet>();
            app.init_resource::<UnloadedVoxelEdits>();
        }
        app
    }

    pub(super) fn live_host(configured: bool) -> App {
        let mut app = candidate_host(configured);
        app.finish();
        app.cleanup();
        app.world_mut().init_resource::<StableIdAllocator>();
        app.world_mut()
            .resource_mut::<StableIdAllocator>()
            .restore(1000);
        app
    }

    pub(super) fn module<'a>(
        snapshot: &'a GlobalSnapshot,
        id: &str,
    ) -> &'a game_engine::snapshot::ModuleSnapshot {
        snapshot
            .modules
            .iter()
            .find(|module| module.id == id)
            .expect("模块应存在")
    }

    fn restore_err(snapshot: &GlobalSnapshot, candidate: App) -> CheckpointError {
        match restore(snapshot, candidate) {
            Err(error) => error,
            Ok(_) => panic!("restore 应当失败"),
        }
    }

    pub(super) fn spawn_body(app: &mut App, id: u64) -> Entity {
        app.world_mut()
            .spawn((StableEntityId(id), VoxVolume::new(FixedPoint::from_num(1))))
            .id()
    }

    fn build_tree(app: &mut App, material: u8) -> VoxTree<u8> {
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        tree.set(
            app.world_mut().resource_mut::<VoxelInterner>().inner_mut(),
            IVec3::new(1, 2, 3),
            material,
        );
        tree
    }

    pub(super) fn install_edit(app: &mut App, entity: Entity, key: ChunkKey, material: u8) {
        let tree = build_tree(app, material);
        app.world_mut()
            .entity_mut(entity)
            .get_mut::<VoxVolume>()
            .expect("body volume")
            .insert_chunk(key, tree);
    }

    pub(super) fn exported_chunk(key: ChunkKey, material: u8) -> Vec<u8> {
        let mut interner = VoxInterner::<u8>::with_memory_budget(64 * 1024);
        let mut volume = VoxVolume::new(FixedPoint::from_num(1));
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        tree.set(&mut interner, IVec3::new(1, 2, 3), material);
        volume.insert_chunk(key, tree);
        export_chunk(&volume, key, &interner).expect("临时块应可导出")
    }

    fn voxel_decoded(snapshot: &GlobalSnapshot) -> VoxelCheckpoint {
        decode_module(&module(snapshot, VOXEL_MODULE_ID).payload).expect("体素模块应可解码")
    }

    fn find_voxel_decoded(snapshot: &VoxelCheckpoint, body: u64) -> &BodyRecord {
        snapshot
            .bodies
            .get(&BodyKey::new(StableEntityId(body)))
            .expect("体素主体")
    }

    pub(super) fn voxel_material(world: &mut World, entity: Entity, key: ChunkKey) -> Option<u8> {
        let volume = world.get::<VoxVolume>(entity)?;
        let tree = volume.get_chunk(&key)?;
        let interner = world.resource::<VoxelInterner>();
        tree.get(interner.inner(), IVec3::new(1, 2, 3))
    }

    #[test]
    fn roundtrip_persists_edits_and_volume_identity_not_unedited_terrain() {
        let mut live = live_host(true);
        let entity = spawn_body(&mut live, 7);
        let edited = ChunkKey::new(1, 0, -1);
        let unedited = ChunkKey::new(2, 0, -1);
        install_edit(&mut live, entity, edited, 5);
        install_edit(&mut live, entity, unedited, 3);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(
                Some(BodyKey::new(StableEntityId(7))),
                edited,
                VoxelBox::FULL,
            );

        let snapshot = capture(live.world_mut()).expect("捕获体素检查点");
        assert_eq!(snapshot.modules.len(), 4, "有配置时追加体素模块");
        assert_eq!(
            module(&snapshot, VOXEL_MODULE_ID).version,
            VOXEL_MODULE_VERSION
        );
        let decoded_voxel = voxel_decoded(&snapshot);
        let record = find_voxel_decoded(&decoded_voxel, 7);
        assert_eq!(
            record.voxel_size_bits,
            FixedPoint::from_num(1).to_bits(),
            "必要卷身份必须保留"
        );
        assert!(record.loaded.contains_key(&edited));
        assert!(
            !record.loaded.contains_key(&unedited),
            "未编辑地形不得写入编辑模块"
        );
        assert!(record.unloaded.is_empty());

        let bytes = snapshot.encode().expect("编码快照");
        let decoded = game_engine::snapshot::GlobalSnapshot::decode(&bytes).expect("解码快照");
        let (mut restored, _dynamic) = restore(&decoded, candidate_host(true)).expect("恢复候选");

        let restored_entity = restored
            .world_mut()
            .query::<(Entity, &StableEntityId)>()
            .iter(restored.world())
            .find_map(|(entity, stable)| (stable.0 == 7).then_some(entity))
            .expect("恢复稳定实体");
        {
            let volume = restored
                .world()
                .get::<VoxVolume>(restored_entity)
                .expect("恢复 VoxVolume");
            assert_eq!(volume.voxel_size, FixedPoint::from_num(1));
            assert!(
                !volume.contains_chunk(&unedited),
                "未编辑块留给匹配生成器重建，不得写进恢复卷"
            );
        }
        assert_eq!(
            voxel_material(restored.world_mut(), restored_entity, edited),
            Some(5),
            "编辑后的真实体素内容必须恢复"
        );
        assert!(restored
            .world()
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(BodyKey::new(StableEntityId(7))), &edited));
        assert!(restored.world().resource::<UnloadedVoxelEdits>().is_empty());

        let recaptured = capture(restored.world_mut()).expect("恢复后重新捕获");
        assert_eq!(recaptured, snapshot, "保存/恢复/再捕获必须确定一致");
        assert_eq!(
            recaptured.encode().expect("重新编码"),
            bytes,
            "体素模块编码必须逐字节确定"
        );
    }

    #[test]
    fn unloaded_edit_index_roundtrips_and_supports_key_take() {
        let mut live = live_host(true);
        let entity = spawn_body(&mut live, 8);
        let loaded = ChunkKey::new(0, 0, 0);
        let unloaded = ChunkKey::new(-3, 1, 2);
        install_edit(&mut live, entity, loaded, 4);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(
                Some(BodyKey::new(StableEntityId(8))),
                loaded,
                VoxelBox::FULL,
            );
        let bytes = exported_chunk(unloaded, 6);
        let body = BodyKey::new(StableEntityId(8));
        live.world_mut()
            .resource_mut::<UnloadedVoxelEdits>()
            .insert(body, unloaded, bytes.clone());
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body), unloaded, VoxelBox::FULL);

        let snapshot = capture(live.world_mut()).expect("捕获含已卸载编辑的检查点");
        let decoded_voxel = voxel_decoded(&snapshot);
        let record = find_voxel_decoded(&decoded_voxel, 8);
        assert_eq!(record.unloaded.get(&unloaded), Some(&bytes));
        assert_eq!(record.loaded.len(), 1);

        let (mut restored, _dynamic) = restore(&snapshot, candidate_host(true)).expect("恢复候选");
        {
            let index = restored.world().resource::<UnloadedVoxelEdits>();
            assert_eq!(
                index.get(body, unloaded),
                Some(bytes.as_slice()),
                "已卸载编辑必须按键可取回"
            );
        }
        assert!(
            !restored.world().iter_entities().any(|entity| entity
                .get::<VoxVolume>()
                .is_some_and(|volume| volume.contains_chunk(&unloaded))),
            "已卸载编辑恢复后留在索引，不强行装入卷"
        );
        let taken = restored
            .world_mut()
            .resource_mut::<UnloadedVoxelEdits>()
            .take(body, unloaded)
            .expect("take 应取回字节");
        assert_eq!(taken, bytes);
        assert!(restored.world().resource::<UnloadedVoxelEdits>().is_empty());
    }

    #[test]
    fn rejects_missing_config_corrupt_unknown_subject_budget_and_unsupported_world() {
        // 无配置但存在体素世界 -> 拒绝而不是静默漏存。
        let mut unconfigured_voxel = live_host(false);
        spawn_body(&mut unconfigured_voxel, 7);
        assert_eq!(
            capture(unconfigured_voxel.world_mut()),
            Err(CheckpointError::VoxelConfigMissing)
        );

        // 无配置且无体素世界 -> 快照仍只有原有三个模块。
        let mut plain = live_host(false);
        let plain_snapshot = capture(plain.world_mut()).expect("无体素捕获");
        assert_eq!(plain_snapshot.modules.len(), 3);

        let mut live = live_host(true);
        let entity = spawn_body(&mut live, 7);
        let edited = ChunkKey::new(1, 0, -1);
        install_edit(&mut live, entity, edited, 5);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(
                Some(BodyKey::new(StableEntityId(7))),
                edited,
                VoxelBox::FULL,
            );
        let snapshot = capture(live.world_mut()).expect("捕获体素快照");

        // 恢复时缺配置。
        assert_eq!(
            restore_err(&snapshot, candidate_host(false)),
            CheckpointError::VoxelConfigMissing
        );

        // 未知主体：快照实体被移除，但体素模块仍引用它。
        let mut unknown_subject = snapshot.clone();
        unknown_subject.entities.retain(|entity| entity.id.0 != 7);
        unknown_subject.validate().expect("移除空主体后仍合法");
        assert_eq!(
            restore_err(&unknown_subject, candidate_host(true)),
            CheckpointError::VoxelUnknownSubject { body: 7 }
        );

        // 损坏：负载截断与非正 voxel_size。
        let mut corrupt = snapshot.clone();
        let payload = &mut corrupt
            .modules
            .iter_mut()
            .find(|module| module.id == VOXEL_MODULE_ID)
            .expect("体素模块")
            .payload;
        payload.pop();
        assert!(matches!(
            restore(&corrupt, candidate_host(true)),
            Err(CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            })
        ));

        let mut bad_magic = snapshot.clone();
        module_mut_payload(&mut bad_magic, VOXEL_MODULE_ID)[0] ^= 0xFF;
        assert!(matches!(
            restore(&bad_magic, candidate_host(true)),
            Err(CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            })
        ));

        let mut wrong_version = snapshot.clone();
        wrong_version
            .modules
            .iter_mut()
            .find(|module| module.id == VOXEL_MODULE_ID)
            .expect("体素模块")
            .version += 1;
        assert_eq!(
            restore_err(&wrong_version, candidate_host(true)),
            CheckpointError::ModuleVersionMismatch {
                id: VOXEL_MODULE_ID,
                expected: VOXEL_MODULE_VERSION,
                actual: VOXEL_MODULE_VERSION + 1,
            }
        );

        // 预算溢出：超长负载 / body 计数 / 捕获编码。
        let oversized = vec![0u8; MAX_MODULE_PAYLOAD_BYTES + 1];
        assert!(matches!(
            decode_module(&oversized),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "module payload",
                ..
            })
        ));
        let mut many_bodies = Vec::new();
        many_bodies.extend_from_slice(MAGIC);
        many_bodies.push(FORMAT_VERSION);
        many_bodies.extend_from_slice(&SEED.to_le_bytes());
        many_bodies.extend_from_slice(&GENERATOR_VERSION.to_le_bytes());
        many_bodies.push(DEFAULT_BIOME.0);
        many_bodies.extend_from_slice(&((MAX_VOXEL_BODIES + 1) as u32).to_le_bytes());
        assert!(matches!(
            decode_module(&many_bodies),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "voxel bodies",
                ..
            })
        ));
        let mut huge = VoxelCheckpoint {
            seed: SEED,
            generator_version: GENERATOR_VERSION,
            biome: DEFAULT_BIOME,
            bodies: BTreeMap::new(),
        };
        huge.bodies.insert(
            BodyKey::new(StableEntityId(1)),
            BodyRecord {
                body: BodyKey::new(StableEntityId(1)),
                voxel_size_bits: 1,
                loaded: BTreeMap::from([(ChunkKey::ZERO, vec![0u8; MAX_MODULE_PAYLOAD_BYTES])]),
                unloaded: BTreeMap::new(),
            },
        );
        assert!(matches!(
            huge.encode(),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "module payload",
                ..
            })
        ));

        // 未受支持：无主体编辑、缺 StableEntityId 的卷、非正 voxel_size。
        let mut bodyless = live_host(true);
        bodyless
            .world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_dirty(ChunkKey::ZERO);
        assert!(matches!(
            capture(bodyless.world_mut()),
            Err(CheckpointError::VoxelUnsupportedWorld { .. })
        ));

        let mut orphan_volume = live_host(true);
        orphan_volume
            .world_mut()
            .spawn(VoxVolume::new(FixedPoint::from_num(1)));
        assert!(matches!(
            capture(orphan_volume.world_mut()),
            Err(CheckpointError::VoxelUnsupportedWorld { .. })
        ));

        let mut bad_size = live_host(true);
        bad_size
            .world_mut()
            .spawn((StableEntityId(9), VoxVolume::default()));
        assert!(matches!(
            capture(bad_size.world_mut()),
            Err(CheckpointError::VoxelUnsupportedWorld { .. })
        ));

        // 编辑标记缺失对应卷与卸载索引 -> 拒绝。
        let mut missing_edit = live_host(true);
        spawn_body(&mut missing_edit, 10);
        missing_edit
            .world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(
                Some(BodyKey::new(StableEntityId(10))),
                ChunkKey::new(5, 0, 0),
                VoxelBox::FULL,
            );
        assert!(matches!(
            capture(missing_edit.world_mut()),
            Err(CheckpointError::VoxelUnsupportedWorld { .. })
        ));

        // 候选宿主缺失必要资源或生成身份不匹配。
        let mut missing_interner = candidate_host(true);
        missing_interner
            .world_mut()
            .remove_resource::<VoxelInterner>();
        assert!(matches!(
            restore_err(&snapshot, missing_interner),
            CheckpointError::VoxelUnsupportedWorld { .. }
        ));

        let mut wrong_identity = candidate_host(true);
        wrong_identity.insert_resource(VoxelCheckpointConfig::new(SEED + 1, GENERATOR_VERSION));
        assert!(matches!(
            restore_err(&snapshot, wrong_identity),
            CheckpointError::VoxelIdentityMismatch { .. }
        ));
    }

    #[test]
    fn biome_is_persisted_and_must_match_on_restore() {
        let custom = BiomeId(2);
        let key = ChunkKey::new(2, 0, 0);
        let mut live = live_host(true);
        live.insert_resource(
            VoxelCheckpointConfig::new(SEED, GENERATOR_VERSION).with_biome(custom),
        );
        let entity = spawn_body(&mut live, 21);
        install_edit(&mut live, entity, key, 3);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(BodyKey::new(StableEntityId(21))), key, VoxelBox::FULL);

        let snapshot = capture(live.world_mut()).expect("自定义群系捕获");
        let decoded_voxel = voxel_decoded(&snapshot);
        assert_eq!(decoded_voxel.biome, custom, "自定义 biome 必须完整持久化");
        assert_eq!(
            VoxelCheckpointConfig::new(SEED, GENERATOR_VERSION).biome,
            DEFAULT_BIOME,
            "VoxelCheckpointConfig::new 默认使用 DEFAULT_BIOME"
        );

        let mut matching = candidate_host(true);
        matching.insert_resource(
            VoxelCheckpointConfig::new(SEED, GENERATOR_VERSION).with_biome(custom),
        );
        let (restored, _dynamic) = restore(&snapshot, matching).expect("同群系恢复");
        assert!(restored.world().iter_entities().any(|entity| entity
            .get::<StableEntityId>()
            .is_some_and(|stable| stable.0 == 21)));

        let mismatch = restore_err(&snapshot, candidate_host(true));
        assert!(matches!(
            mismatch,
            CheckpointError::VoxelIdentityMismatch {
                expected_biome,
                actual_biome,
                ..
            } if expected_biome == custom && actual_biome == DEFAULT_BIOME
        ));
    }

    #[test]
    fn capture_identity_resources_must_match_config() {
        let biome = BiomeId(3);
        let mut live = live_host(true);
        live.insert_resource(VoxelCheckpointConfig::new(SEED, GENERATOR_VERSION).with_biome(biome));
        live.insert_resource(WorldSeed(SEED));
        live.insert_resource(VoxelStreamConfig {
            generator_version: GENERATOR_VERSION,
            ..VoxelStreamConfig::default()
        });
        live.insert_resource(TerrainConfig {
            radius_blocks: 0,
            max_lod: 0,
            seed: SEED,
            biome,
        });
        spawn_body(&mut live, 7);
        capture(live.world_mut())
            .expect("TerrainConfig / WorldSeed / VoxelStreamConfig 一致时捕获");

        live.insert_resource(WorldSeed(SEED + 1));
        assert!(matches!(
            capture(live.world_mut()),
            Err(CheckpointError::VoxelIdentityMismatch { .. })
        ));
        live.insert_resource(WorldSeed(SEED));

        live.insert_resource(VoxelStreamConfig {
            generator_version: GENERATOR_VERSION + 1,
            ..VoxelStreamConfig::default()
        });
        assert!(matches!(
            capture(live.world_mut()),
            Err(CheckpointError::VoxelIdentityMismatch { .. })
        ));
        live.insert_resource(VoxelStreamConfig {
            generator_version: GENERATOR_VERSION,
            ..VoxelStreamConfig::default()
        });

        live.insert_resource(TerrainConfig {
            seed: SEED + 1,
            ..TerrainConfig::default()
        });
        assert!(matches!(
            capture(live.world_mut()),
            Err(CheckpointError::VoxelIdentityMismatch { .. })
        ));
        live.insert_resource(TerrainConfig {
            seed: SEED,
            biome: BiomeId(biome.0.wrapping_add(1)),
            ..TerrainConfig::default()
        });
        assert!(matches!(
            capture(live.world_mut()),
            Err(CheckpointError::VoxelIdentityMismatch { .. })
        ));
    }

    #[test]
    fn restore_rejects_matching_config_with_mismatched_runtime_identity_resources() {
        let custom = BiomeId(4);
        let mut live = live_host(true);
        let entity = spawn_body(&mut live, 31);
        install_edit(&mut live, entity, ChunkKey::new(3, 0, 0), 5);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(
                Some(BodyKey::new(StableEntityId(31))),
                ChunkKey::new(3, 0, 0),
                VoxelBox::FULL,
            );
        let snapshot = capture(live.world_mut()).expect("捕获默认身份体素快照");

        // 候选配置与快照完全一致且真实资源也一致时允许恢复。
        let mut matching = candidate_host(true);
        matching.insert_resource(WorldSeed(SEED));
        matching.insert_resource(VoxelStreamConfig {
            generator_version: GENERATOR_VERSION,
            ..VoxelStreamConfig::default()
        });
        matching.insert_resource(TerrainConfig {
            radius_blocks: 0,
            max_lod: 0,
            seed: SEED,
            biome: DEFAULT_BIOME,
        });
        let _ = restore(&snapshot, matching).expect("配置与真实资源都匹配应可恢复");

        // 配置看似匹配快照，但各自真实生成资源偏离时必须在恢复前拒绝。
        let mut bad_seed = candidate_host(true);
        bad_seed.insert_resource(WorldSeed(SEED + 1));
        assert!(matches!(
            restore_err(&snapshot, bad_seed),
            CheckpointError::VoxelIdentityMismatch { .. }
        ));

        let mut bad_version = candidate_host(true);
        bad_version.insert_resource(VoxelStreamConfig {
            generator_version: GENERATOR_VERSION + 1,
            ..VoxelStreamConfig::default()
        });
        assert!(matches!(
            restore_err(&snapshot, bad_version),
            CheckpointError::VoxelIdentityMismatch { .. }
        ));

        let mut bad_terrain_seed = candidate_host(true);
        bad_terrain_seed.insert_resource(TerrainConfig {
            seed: SEED + 1,
            biome: DEFAULT_BIOME,
            ..TerrainConfig::default()
        });
        assert!(matches!(
            restore_err(&snapshot, bad_terrain_seed),
            CheckpointError::VoxelIdentityMismatch { .. }
        ));

        let mut bad_terrain_biome = candidate_host(true);
        bad_terrain_biome.insert_resource(TerrainConfig {
            seed: SEED,
            biome: custom,
            ..TerrainConfig::default()
        });
        assert!(matches!(
            restore_err(&snapshot, bad_terrain_biome),
            CheckpointError::VoxelIdentityMismatch { .. }
        ));
    }

    #[test]
    fn capture_rejects_cumulative_edit_bytes_during_collection() {
        let mut accounting = CaptureBudget::for_bodies(1).expect("初始预算");
        let chunk = exported_chunk(ChunkKey::ZERO, 3);
        let per_entry = CHUNK_FIXED_BYTES + chunk.len();
        let entries = (MAX_MODULE_PAYLOAD_BYTES - accounting.bytes) / per_entry;
        for _ in 0..entries {
            accounting.add_edit(chunk.len()).expect("预算内条目");
        }
        assert!(matches!(
            accounting.add_edit(chunk.len()),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "module payload",
                ..
            })
        ));

        let mut live = live_host(true);
        let _entity = spawn_body(&mut live, 12);
        let body = BodyKey::new(StableEntityId(12));
        live.world_mut()
            .resource_mut::<UnloadedVoxelEdits>()
            .insert(
                body,
                ChunkKey::new(4, 0, 0),
                vec![0u8; MAX_MODULE_PAYLOAD_BYTES],
            );
        assert!(matches!(
            capture(live.world_mut()),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "module payload",
                ..
            })
        ));
    }

    #[test]
    fn rejects_legacy_save_store_mixing() {
        let unique = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "voxeldustry-voxel-checkpoint-{}-{unique}",
            std::process::id()
        ));
        let config = SaveConfig {
            root: root.clone(),
            ..SaveConfig::default()
        };
        let mut live = live_host(true);
        live.world_mut()
            .insert_resource(SaveStore::new(config.clone()));
        assert_eq!(
            capture(live.world_mut()),
            Err(CheckpointError::LegacySaveStoreMix)
        );

        let mut live = live_host(true);
        let entity = spawn_body(&mut live, 7);
        install_edit(&mut live, entity, ChunkKey::ZERO, 1);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(
                Some(BodyKey::new(StableEntityId(7))),
                ChunkKey::ZERO,
                VoxelBox::FULL,
            );
        let snapshot = capture(live.world_mut()).expect("捕获体素快照");

        let mut candidate = candidate_host(true);
        candidate
            .world_mut()
            .insert_resource(SaveStore::new(config));
        assert_eq!(
            restore_err(&snapshot, candidate),
            CheckpointError::LegacySaveStoreMix
        );
        let _ = std::fs::remove_dir_all(root);
    }

    fn module_mut_payload<'a>(snapshot: &'a mut GlobalSnapshot, id: &str) -> &'a mut Vec<u8> {
        &mut snapshot
            .modules
            .iter_mut()
            .find(|module| module.id == id)
            .expect("模块应存在")
            .payload
    }
}
