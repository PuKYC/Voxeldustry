//! 分块体素检查点：全局模块只含地形身份与分块根哈希，块内容独立自含。

use std::collections::{BTreeMap, BTreeSet};

use game_engine::body_key::BodyKey;
use game_engine::identity::StableEntityId;
use game_engine::snapshot::MAX_MODULE_PAYLOAD_BYTES;
use game_engine::voxel::ChunkKey;

use crate::simulation_rules::checkpoint::CheckpointError;
use crate::static_data::voxel::BiomeId;

use super::{
    budget, corrupt, validate_chunk_content, BodyRecord, Decoder, VoxelCheckpoint, VoxelEditBudget,
};

/// 分块体素模块头（只含地形身份与分块数据根哈希，不含任何块内容）。
const PARTITIONED_MAGIC: &[u8; 8] = b"VXCKPAR1";
const PARTITIONED_FORMAT_VERSION: u8 = 1;
const PARTITIONED_HEADER_BYTES: usize = 8 + 1 + 8 + 4 + 1 + 4 + 8 + 32;
/// 单个分块记录：自含魔数/版本/类别/体/体素边长/坐标/内容长度与单块字节。
const PARTITION_CHUNK_MAGIC: &[u8; 8] = b"VXCHUNK1";
const PARTITION_CHUNK_VERSION: u8 = 1;
const PARTITION_CHUNK_KIND_LOADED: u8 = 0;
const PARTITION_CHUNK_KIND_UNLOADED: u8 = 1;
/// 无编辑块时的体身份记录（坐标为零、内容为空），用于保留空卷的 `voxel_size`。
const PARTITION_CHUNK_KIND_BODY: u8 = 2;
const PARTITION_CHUNK_HEADER_BYTES: usize = 8 + 1 + 1 + 8 + 8 + 12 + 4;
const MAX_PARTITIONED_BYTES: usize = 64 * 1024 * 1024;
const MAX_PARTITIONED_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_PARTITIONED_CHUNKS: usize = 65_536;

pub(super) struct PartitionCaptureBudget {
    bytes: usize,
    chunks: usize,
}

impl PartitionCaptureBudget {
    fn add_record(&mut self, record_bytes: usize, count: usize) -> Result<(), CheckpointError> {
        let next_chunks = self
            .chunks
            .checked_add(count)
            .ok_or_else(|| budget("voxel chunks", MAX_PARTITIONED_CHUNKS, usize::MAX))?;
        if next_chunks > MAX_PARTITIONED_CHUNKS {
            return Err(budget("voxel chunks", MAX_PARTITIONED_CHUNKS, next_chunks));
        }
        let next_bytes = self
            .bytes
            .checked_add(record_bytes)
            .ok_or_else(|| budget("chunk data", MAX_PARTITIONED_BYTES, usize::MAX))?;
        if next_bytes > MAX_PARTITIONED_BYTES {
            return Err(budget("chunk data", MAX_PARTITIONED_BYTES, next_bytes));
        }
        self.chunks = next_chunks;
        self.bytes = next_bytes;
        Ok(())
    }
}

impl VoxelEditBudget for PartitionCaptureBudget {
    fn new(_body_count: usize) -> Result<Self, CheckpointError> {
        Ok(Self {
            bytes: 0,
            chunks: 0,
        })
    }

    fn add_edit(&mut self, content_len: usize) -> Result<(), CheckpointError> {
        let record_bytes = PARTITION_CHUNK_HEADER_BYTES
            .checked_add(content_len)
            .ok_or_else(|| budget("voxel chunk", MAX_PARTITIONED_CHUNK_BYTES, usize::MAX))?;
        if record_bytes > MAX_PARTITIONED_CHUNK_BYTES {
            return Err(budget(
                "voxel chunk",
                MAX_PARTITIONED_CHUNK_BYTES,
                record_bytes,
            ));
        }
        self.add_record(record_bytes, 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PartitionedHeader {
    seed: u64,
    generator_version: u32,
    biome: BiomeId,
    chunk_count: u32,
    total_chunk_bytes: u64,
    root_hash: [u8; 32],
}

impl PartitionedHeader {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PARTITIONED_HEADER_BYTES);
        out.extend_from_slice(PARTITIONED_MAGIC);
        out.push(PARTITIONED_FORMAT_VERSION);
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&self.generator_version.to_le_bytes());
        out.push(self.biome.0);
        out.extend_from_slice(&self.chunk_count.to_le_bytes());
        out.extend_from_slice(&self.total_chunk_bytes.to_le_bytes());
        out.extend_from_slice(&self.root_hash);
        out
    }

    fn decode(payload: &[u8]) -> Result<Self, CheckpointError> {
        let mut decoder = Decoder::new(payload)?;
        if decoder.take(PARTITIONED_MAGIC.len())? != PARTITIONED_MAGIC {
            return Err(corrupt(
                "voxel module is not in partitioned (chunked) format",
            ));
        }
        if decoder.u8()? != PARTITIONED_FORMAT_VERSION {
            return Err(corrupt(
                "unsupported partitioned voxel module format version",
            ));
        }
        let seed = decoder.u64()?;
        let generator_version = decoder.u32()?;
        let biome = BiomeId(decoder.u8()?);
        let chunk_count = decoder.u32()?;
        let total_chunk_bytes = decoder.u64()?;
        let root_hash: [u8; 32] = decoder
            .take(32)?
            .try_into()
            .expect("take returned 32 bytes");
        decoder.ensure_end()?;
        Ok(Self {
            seed,
            generator_version,
            biome,
            chunk_count,
            total_chunk_bytes,
            root_hash,
        })
    }
}

fn partition_root_hash(chunks: &[Vec<u8>]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(PARTITIONED_MAGIC);
    hasher.update(&(chunks.len() as u64).to_le_bytes());
    for chunk in chunks {
        hasher.update(&(chunk.len() as u64).to_le_bytes());
        hasher.update(chunk);
    }
    *hasher.finalize().as_bytes()
}

struct PartitionChunkEntry<'a> {
    kind: u8,
    body: BodyKey,
    voxel_size_bits: i64,
    key: ChunkKey,
    content: &'a [u8],
}

fn encode_partition_chunk(
    kind: u8,
    body: BodyKey,
    voxel_size_bits: i64,
    key: ChunkKey,
    content: &[u8],
) -> Result<Vec<u8>, CheckpointError> {
    let record_len = PARTITION_CHUNK_HEADER_BYTES
        .checked_add(content.len())
        .ok_or_else(|| budget("voxel chunk", MAX_PARTITIONED_CHUNK_BYTES, usize::MAX))?;
    if record_len > MAX_PARTITIONED_CHUNK_BYTES {
        return Err(budget(
            "voxel chunk",
            MAX_PARTITIONED_CHUNK_BYTES,
            record_len,
        ));
    }
    let content_len = u32::try_from(content.len())
        .map_err(|_| budget("voxel chunk", MAX_PARTITIONED_CHUNK_BYTES, content.len()))?;
    let mut out = Vec::with_capacity(record_len);
    out.extend_from_slice(PARTITION_CHUNK_MAGIC);
    out.push(PARTITION_CHUNK_VERSION);
    out.push(kind);
    out.extend_from_slice(&body.as_u64().to_le_bytes());
    out.extend_from_slice(&voxel_size_bits.to_le_bytes());
    out.extend_from_slice(&key.x.to_le_bytes());
    out.extend_from_slice(&key.y.to_le_bytes());
    out.extend_from_slice(&key.z.to_le_bytes());
    out.extend_from_slice(&content_len.to_le_bytes());
    out.extend_from_slice(content);
    Ok(out)
}

fn decode_partition_chunk(bytes: &[u8]) -> Result<PartitionChunkEntry<'_>, CheckpointError> {
    if bytes.len() > MAX_PARTITIONED_CHUNK_BYTES {
        return Err(budget(
            "voxel chunk",
            MAX_PARTITIONED_CHUNK_BYTES,
            bytes.len(),
        ));
    }
    let mut decoder = Decoder::bounded(bytes, MAX_PARTITIONED_CHUNK_BYTES, "voxel chunk")?;
    if decoder.take(PARTITION_CHUNK_MAGIC.len())? != PARTITION_CHUNK_MAGIC {
        return Err(corrupt("unknown partitioned voxel chunk format"));
    }
    if decoder.u8()? != PARTITION_CHUNK_VERSION {
        return Err(corrupt("unsupported partitioned voxel chunk version"));
    }
    let kind = decoder.u8()?;
    if kind > PARTITION_CHUNK_KIND_BODY {
        return Err(corrupt("unknown partitioned voxel chunk kind"));
    }
    let id = decoder.u64()?;
    if id == 0 {
        return Err(corrupt("partitioned voxel chunk body id 0 is invalid"));
    }
    let voxel_size_bits = decoder.i64()?;
    if voxel_size_bits <= 0 {
        return Err(corrupt(format!(
            "voxel body {id} has non-positive voxel_size bits {voxel_size_bits}"
        )));
    }
    let key = ChunkKey::new(decoder.i32()?, decoder.i32()?, decoder.i32()?);
    let len = decoder.u32()? as usize;
    let content = decoder.take(len)?;
    decoder.ensure_end()?;
    match kind {
        PARTITION_CHUNK_KIND_LOADED | PARTITION_CHUNK_KIND_UNLOADED => {
            if len == 0 {
                return Err(corrupt("voxel chunk content is empty"));
            }
            validate_chunk_content(content)
                .map_err(|reason| corrupt(format!("voxel chunk content is corrupt: {reason}")))?;
        }
        PARTITION_CHUNK_KIND_BODY => {
            if len != 0 || key != ChunkKey::ZERO {
                return Err(corrupt(
                    "partitioned voxel body record must have zero key and empty content",
                ));
            }
        }
        _ => unreachable!("kind range checked above"),
    }
    Ok(PartitionChunkEntry {
        kind,
        body: BodyKey::new(StableEntityId(id)),
        voxel_size_bits,
        key,
        content,
    })
}

pub(super) fn encode_partitioned(
    checkpoint: &VoxelCheckpoint,
) -> Result<(Vec<u8>, Vec<Vec<u8>>), CheckpointError> {
    let mut entries: Vec<(BodyKey, ChunkKey, u8, i64, &[u8])> = Vec::new();
    for (body, record) in &checkpoint.bodies {
        if record.loaded.is_empty() && record.unloaded.is_empty() {
            entries.push((
                *body,
                ChunkKey::ZERO,
                PARTITION_CHUNK_KIND_BODY,
                record.voxel_size_bits,
                &[],
            ));
            continue;
        }
        for (key, bytes) in &record.loaded {
            entries.push((
                *body,
                *key,
                PARTITION_CHUNK_KIND_LOADED,
                record.voxel_size_bits,
                bytes.as_slice(),
            ));
        }
        for (key, bytes) in &record.unloaded {
            entries.push((
                *body,
                *key,
                PARTITION_CHUNK_KIND_UNLOADED,
                record.voxel_size_bits,
                bytes.as_slice(),
            ));
        }
    }
    entries.sort_by_key(|&(body, key, _, _, _)| (body.as_u64(), key));
    if entries.len() > MAX_PARTITIONED_CHUNKS {
        return Err(budget(
            "voxel chunks",
            MAX_PARTITIONED_CHUNKS,
            entries.len(),
        ));
    }
    for pair in entries.windows(2) {
        if (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1) {
            return Err(corrupt(format!(
                "duplicate voxel chunk {:?} of body {}",
                pair[0].1,
                pair[0].0.as_u64()
            )));
        }
    }

    let mut chunks: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    let mut total_bytes = 0usize;
    for (body, key, kind, voxel_size_bits, content) in entries {
        let bytes = encode_partition_chunk(kind, body, voxel_size_bits, key, content)?;
        total_bytes = total_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| budget("chunk data", MAX_PARTITIONED_BYTES, usize::MAX))?;
        if total_bytes > MAX_PARTITIONED_BYTES {
            return Err(budget("chunk data", MAX_PARTITIONED_BYTES, total_bytes));
        }
        chunks.push(bytes);
    }
    let chunk_count = u32::try_from(chunks.len())
        .map_err(|_| budget("voxel chunks", MAX_PARTITIONED_CHUNKS, chunks.len()))?;
    let total_chunk_bytes = u64::try_from(total_bytes)
        .map_err(|_| budget("chunk data", MAX_PARTITIONED_BYTES, total_bytes))?;
    let header = PartitionedHeader {
        seed: checkpoint.seed,
        generator_version: checkpoint.generator_version,
        biome: checkpoint.biome,
        chunk_count,
        total_chunk_bytes,
        root_hash: partition_root_hash(&chunks),
    };
    let payload = header.encode();
    if payload.len() > MAX_MODULE_PAYLOAD_BYTES {
        return Err(budget(
            "module payload",
            MAX_MODULE_PAYLOAD_BYTES,
            payload.len(),
        ));
    }
    Ok((payload, chunks))
}

/// 解码分块体素模块并与外部块列表逐项核对：缺失、替换、重复或顺序漂移一律拒绝。
pub(in crate::simulation_rules::checkpoint) fn decode_partitioned_module(
    payload: &[u8],
    chunks: &[Vec<u8>],
) -> Result<VoxelCheckpoint, CheckpointError> {
    let header = PartitionedHeader::decode(payload)?;
    if header.chunk_count as usize > MAX_PARTITIONED_CHUNKS {
        return Err(budget(
            "voxel chunks",
            MAX_PARTITIONED_CHUNKS,
            header.chunk_count as usize,
        ));
    }
    let expected_count = header.chunk_count as usize;
    if chunks.len() != expected_count {
        return Err(corrupt(format!(
            "partitioned voxel chunk count mismatch: expected {expected_count}, got {}",
            chunks.len()
        )));
    }
    let mut total_bytes = 0usize;
    for chunk in chunks {
        if chunk.len() > MAX_PARTITIONED_CHUNK_BYTES {
            return Err(budget(
                "voxel chunk",
                MAX_PARTITIONED_CHUNK_BYTES,
                chunk.len(),
            ));
        }
        total_bytes = total_bytes
            .checked_add(chunk.len())
            .ok_or_else(|| budget("chunk data", MAX_PARTITIONED_BYTES, usize::MAX))?;
        if total_bytes > MAX_PARTITIONED_BYTES {
            return Err(budget("chunk data", MAX_PARTITIONED_BYTES, total_bytes));
        }
    }
    if total_bytes as u64 != header.total_chunk_bytes {
        return Err(corrupt("partitioned voxel chunk total byte count mismatch"));
    }
    if partition_root_hash(chunks) != header.root_hash {
        return Err(corrupt("partitioned voxel chunk root hash mismatch"));
    }

    let mut bodies: BTreeMap<BodyKey, BodyRecord> = BTreeMap::new();
    let mut previous_key: Option<(u64, ChunkKey)> = None;
    let mut body_only = BTreeSet::new();
    for bytes in chunks {
        let entry = decode_partition_chunk(bytes)?;
        let order_key = (entry.body.as_u64(), entry.key);
        if previous_key.is_some_and(|previous| order_key <= previous) {
            return Err(corrupt(
                "partitioned voxel chunk entries are not strictly ordered or contain duplicates",
            ));
        }
        previous_key = Some(order_key);
        match entry.kind {
            PARTITION_CHUNK_KIND_LOADED | PARTITION_CHUNK_KIND_UNLOADED => {
                if body_only.contains(&entry.body.as_u64()) {
                    return Err(corrupt(format!(
                        "partitioned voxel body {} has both body record and chunks",
                        entry.body.as_u64()
                    )));
                }
                let record = bodies.entry(entry.body).or_insert_with(|| BodyRecord {
                    body: entry.body,
                    voxel_size_bits: entry.voxel_size_bits,
                    loaded: BTreeMap::new(),
                    unloaded: BTreeMap::new(),
                });
                if record.voxel_size_bits != entry.voxel_size_bits {
                    return Err(corrupt(format!(
                        "partitioned voxel body {} has inconsistent voxel_size bits",
                        entry.body.as_u64()
                    )));
                }
                let target = if entry.kind == PARTITION_CHUNK_KIND_LOADED {
                    &mut record.loaded
                } else {
                    &mut record.unloaded
                };
                if target.insert(entry.key, entry.content.to_vec()).is_some() {
                    return Err(corrupt(format!(
                        "duplicate partitioned voxel chunk {:?} of body {}",
                        entry.key,
                        entry.body.as_u64()
                    )));
                }
            }
            PARTITION_CHUNK_KIND_BODY => {
                if bodies.contains_key(&entry.body) {
                    return Err(corrupt(format!(
                        "duplicate partitioned voxel body {}",
                        entry.body.as_u64()
                    )));
                }
                body_only.insert(entry.body.as_u64());
                bodies.insert(
                    entry.body,
                    BodyRecord {
                        body: entry.body,
                        voxel_size_bits: entry.voxel_size_bits,
                        loaded: BTreeMap::new(),
                        unloaded: BTreeMap::new(),
                    },
                );
            }
            _ => unreachable!("kind range checked above"),
        }
    }
    Ok(VoxelCheckpoint {
        seed: header.seed,
        generator_version: header.generator_version,
        biome: header.biome,
        bodies,
    })
}

/// 没有体素模块时若仍提供了分块数据，必须拒绝而不是静默忽略。
pub(in crate::simulation_rules::checkpoint) fn reject_unexpected_chunks(
    chunks: &[Vec<u8>],
) -> Result<(), CheckpointError> {
    if chunks.is_empty() {
        Ok(())
    } else {
        Err(corrupt(
            "partitioned voxel chunks were provided without a core:voxel module",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::tests::{
        candidate_host as candidate, exported_chunk, install_edit, live_host as live, module,
        spawn_body, voxel_material,
    };
    use bevy::prelude::*;
    use game_engine::math::FixedPoint;
    use game_engine::save::export_chunk;
    use game_engine::snapshot::GlobalSnapshot;
    use game_engine::voxel::{
        MaxDepth, VoxInterner, VoxOpsWrite, VoxTree, VoxVolume, VoxelBox, VoxelDirtySet,
        CHUNK_DEPTH,
    };

    use crate::simulation_rules::checkpoint::{
        capture, capture_partitioned, restore_into, restore_partitioned, CheckpointError,
        UnloadedVoxelEdits, VOXEL_MODULE_ID, VOXEL_MODULE_VERSION,
    };

    use bevy::math::IVec3;

    fn candidate_host() -> App {
        candidate(true)
    }

    fn live_host() -> App {
        live(true)
    }

    fn exported_large_chunk(key: ChunkKey) -> Vec<u8> {
        let mut interner = VoxInterner::<u8>::with_memory_budget(64 * 1024);
        let mut volume = VoxVolume::new(FixedPoint::from_num(1));
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        for i in 0..64usize {
            let x = (i % 8) as i32;
            let y = ((i / 8) % 8) as i32;
            tree.set(
                &mut interner,
                IVec3::new(x, y, 0),
                (i as u8).wrapping_add(1),
            );
        }
        volume.insert_chunk(key, tree);
        export_chunk(&volume, key, &interner).expect("临时大块应可导出")
    }

    fn find_stable_entity(world: &mut World, id: u64) -> Option<Entity> {
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find_map(|(entity, stable)| (stable.0 == id).then_some(entity))
    }

    fn restore_partitioned_err(snapshot: &GlobalSnapshot, chunks: &[Vec<u8>]) -> CheckpointError {
        let mut candidate = candidate_host();
        match restore_partitioned(snapshot, chunks, &mut candidate) {
            Err(error) => error,
            Ok(_) => panic!("restore_partitioned 应当失败"),
        }
    }

    #[test]
    fn partitioned_roundtrip_restores_loaded_unloaded_empty_body_and_deterministic_chunks() {
        let mut live = live_host();
        let entity7 = spawn_body(&mut live, 7);
        let loaded = ChunkKey::new(1, 0, -1);
        let unloaded = ChunkKey::new(-3, 1, 2);
        install_edit(&mut live, entity7, loaded, 5);
        let body7 = BodyKey::new(StableEntityId(7));
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body7), loaded, VoxelBox::FULL);
        let unloaded_bytes = exported_chunk(unloaded, 6);
        live.world_mut()
            .resource_mut::<UnloadedVoxelEdits>()
            .insert(body7, unloaded, unloaded_bytes.clone());
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body7), unloaded, VoxelBox::FULL);
        let _entity8 = spawn_body(&mut live, 8);

        let (snapshot, chunks) = capture_partitioned(live.world_mut()).expect("捕获分块检查点");
        assert_eq!(
            module(&snapshot, VOXEL_MODULE_ID).version,
            VOXEL_MODULE_VERSION
        );
        assert!(
            module(&snapshot, VOXEL_MODULE_ID).payload.len() <= PARTITIONED_HEADER_BYTES,
            "全局 core:voxel 只含身份与根哈希"
        );
        assert_eq!(chunks.len(), 3, "两块编辑 + 无编辑体的身份记录");
        let first = decode_partition_chunk(&chunks[0]).expect("首块记录");
        assert_eq!(first.body, body7);
        assert_eq!(first.key, unloaded);
        assert_eq!(first.kind, PARTITION_CHUNK_KIND_UNLOADED);
        let second = decode_partition_chunk(&chunks[1]).expect("次块记录");
        assert_eq!(second.body, body7);
        assert_eq!(second.key, loaded);
        assert_eq!(second.kind, PARTITION_CHUNK_KIND_LOADED);
        let third = decode_partition_chunk(&chunks[2]).expect("体身份记录");
        assert_eq!(third.body, BodyKey::new(StableEntityId(8)));
        assert_eq!(third.kind, PARTITION_CHUNK_KIND_BODY);

        let (snapshot_again, chunks_again) =
            capture_partitioned(live.world_mut()).expect("再次捕获确定一致");
        assert_eq!(snapshot_again, snapshot);
        assert_eq!(chunks_again, chunks);

        let mut app = candidate_host();
        let _dynamic = restore_partitioned(&snapshot, &chunks, &mut app).expect("恢复分块检查点");
        let restored7 = find_stable_entity(app.world_mut(), 7).expect("恢复体 7");
        let restored8 = find_stable_entity(app.world_mut(), 8).expect("恢复体 8");
        {
            let volume7 = app
                .world()
                .get::<VoxVolume>(restored7)
                .expect("恢复体 7 的 VoxVolume");
            assert_eq!(volume7.voxel_size, FixedPoint::from_num(1));
            assert!(volume7.contains_chunk(&loaded));
            assert!(!volume7.contains_chunk(&unloaded));
            let volume8 = app
                .world()
                .get::<VoxVolume>(restored8)
                .expect("无编辑体也必须重建 VoxVolume");
            assert_eq!(volume8.voxel_size, FixedPoint::from_num(1));
            assert!(volume8.is_empty());
        }
        assert_eq!(voxel_material(app.world_mut(), restored7, loaded), Some(5));
        assert_eq!(
            app.world()
                .resource::<UnloadedVoxelEdits>()
                .get(body7, unloaded),
            Some(unloaded_bytes.as_slice())
        );
        assert!(app
            .world()
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(body7), &loaded));
        assert!(!app
            .world()
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(body7), &unloaded));

        let (recaptured, recaptured_chunks) =
            capture_partitioned(app.world_mut()).expect("恢复后再次捕获");
        assert_eq!(recaptured, snapshot);
        assert_eq!(recaptured_chunks, chunks);
    }

    #[test]
    fn partitioned_zero_edit_body_preserves_voxel_identity_and_size() {
        let mut live = live_host();
        let _entity = spawn_body(&mut live, 11);
        let (snapshot, chunks) = capture_partitioned(live.world_mut()).expect("捕获无编辑世界");
        assert_eq!(chunks.len(), 1, "无编辑体仍需一条体身份记录");
        assert_eq!(
            decode_partitioned_module(&module(&snapshot, VOXEL_MODULE_ID).payload, &chunks)
                .expect("解码分块模块")
                .bodies
                .len(),
            1
        );

        let mut app = candidate_host();
        let _dynamic = restore_partitioned(&snapshot, &chunks, &mut app).expect("恢复无编辑世界");
        let entity = find_stable_entity(app.world_mut(), 11).expect("恢复地形体 11");
        let volume = app
            .world()
            .get::<VoxVolume>(entity)
            .expect("无编辑体也必须恢复 VoxVolume");
        assert_eq!(volume.voxel_size, FixedPoint::from_num(1));
        assert!(volume.is_empty());
        assert!(!app
            .world()
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(BodyKey::new(StableEntityId(11))), &ChunkKey::ZERO));
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
    }

    #[test]
    fn partitioned_capture_allows_total_chunks_over_module_budget() {
        let mut live = live_host();
        let _entity = spawn_body(&mut live, 9);
        let body = BodyKey::new(StableEntityId(9));
        let sample = exported_large_chunk(ChunkKey::new(0, 0, 0));
        let per_chunk = PARTITION_CHUNK_HEADER_BYTES + sample.len();
        let needed = (MAX_MODULE_PAYLOAD_BYTES / per_chunk) + 1;
        assert!(needed <= MAX_PARTITIONED_CHUNKS);
        {
            let mut index = live.world_mut().resource_mut::<UnloadedVoxelEdits>();
            for i in 0..needed {
                index.insert(body, ChunkKey::new(i as i32, 0, 0), sample.clone());
            }
        }
        assert!(needed * per_chunk > MAX_MODULE_PAYLOAD_BYTES);

        let (snapshot, chunks) = capture_partitioned(live.world_mut()).expect("超过模块预算的分块");
        assert_eq!(chunks.len(), needed);
        assert_eq!(
            chunks.iter().map(Vec::len).sum::<usize>(),
            needed * per_chunk
        );
        assert!(chunks.iter().map(Vec::len).sum::<usize>() > MAX_MODULE_PAYLOAD_BYTES);
        assert!(module(&snapshot, VOXEL_MODULE_ID).payload.len() <= PARTITIONED_HEADER_BYTES);
        let mut app = candidate_host();
        let _dynamic = restore_partitioned(&snapshot, &chunks, &mut app)
            .expect("总量超过 256KiB 但未超过 64MiB 应可恢复");
        assert!(find_stable_entity(app.world_mut(), 9).is_some());
    }

    #[test]
    fn partitioned_budget_enforces_chunk_size_count_and_total_limits() {
        let mut budget = PartitionCaptureBudget::new(0).expect("初始分块预算");
        assert!(matches!(
            budget.add_edit(MAX_PARTITIONED_CHUNK_BYTES),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "voxel chunk",
                limit: MAX_PARTITIONED_CHUNK_BYTES,
                ..
            })
        ));
        assert!(matches!(
            budget.add_record(0, MAX_PARTITIONED_CHUNKS + 1),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "voxel chunks",
                limit: MAX_PARTITIONED_CHUNKS,
                ..
            })
        ));
        assert!(matches!(
            budget.add_record(MAX_PARTITIONED_BYTES + 1, 1),
            Err(CheckpointError::VoxelBudgetExceeded {
                resource: "chunk data",
                limit: MAX_PARTITIONED_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn partitioned_restore_rejects_missing_replaced_duplicate_and_reordered_chunks() {
        let mut live = live_host();
        let entity = spawn_body(&mut live, 7);
        let first = ChunkKey::new(1, 0, 0);
        let second = ChunkKey::new(2, 0, 0);
        install_edit(&mut live, entity, first, 3);
        install_edit(&mut live, entity, second, 4);
        let body = BodyKey::new(StableEntityId(7));
        {
            let mut dirty = live.world_mut().resource_mut::<VoxelDirtySet>();
            dirty.mark_edited_for(Some(body), first, VoxelBox::FULL);
            dirty.mark_edited_for(Some(body), second, VoxelBox::FULL);
        }
        let (snapshot, chunks) = capture_partitioned(live.world_mut()).expect("捕获两块");
        assert_eq!(chunks.len(), 2);

        let missing = &chunks[..1];
        assert!(matches!(
            restore_partitioned_err(&snapshot, missing),
            CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            }
        ));

        let mut duplicate = chunks.clone();
        duplicate.push(chunks[0].clone());
        assert!(matches!(
            restore_partitioned_err(&snapshot, &duplicate),
            CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            }
        ));

        let mut swapped = chunks.clone();
        swapped.swap(0, 1);
        assert!(matches!(
            restore_partitioned_err(&snapshot, &swapped),
            CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            }
        ));

        let mut replaced = chunks.clone();
        let last = replaced[0].last_mut().expect("块内容非空");
        *last ^= 0xFF;
        assert!(matches!(
            restore_partitioned_err(&snapshot, &replaced),
            CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            }
        ));

        let mut duplicate_replacement = chunks.clone();
        duplicate_replacement[1] = chunks[0].clone();
        assert!(matches!(
            restore_partitioned_err(&snapshot, &duplicate_replacement),
            CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            }
        ));
    }

    #[test]
    fn partitioned_and_inline_snapshot_formats_do_not_mix() {
        let mut live = live_host();
        let entity = spawn_body(&mut live, 7);
        let key = ChunkKey::new(1, 0, 0);
        install_edit(&mut live, entity, key, 2);
        live.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(BodyKey::new(StableEntityId(7))), key, VoxelBox::FULL);
        let inline = capture(live.world_mut()).expect("捕获内联快照");
        let (partitioned, chunks) = capture_partitioned(live.world_mut()).expect("捕获分块快照");

        assert!(matches!(
            restore_partitioned_err(&inline, &[]),
            CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            }
        ));
        let mut inline_candidate = candidate_host();
        assert!(restore_into(&inline, &mut inline_candidate).is_ok());
        let mut partitioned_candidate = candidate_host();
        assert!(matches!(
            restore_into(&partitioned, &mut partitioned_candidate),
            Err(CheckpointError::ModuleCorrupt {
                id: VOXEL_MODULE_ID,
                ..
            })
        ));
        let mut restored_candidate = candidate_host();
        let _ = restore_partitioned(&partitioned, &chunks, &mut restored_candidate)
            .expect("分块格式自行恢复");
    }
}
