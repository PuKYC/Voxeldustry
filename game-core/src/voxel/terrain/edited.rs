//! 粗 LOD 的编辑覆盖：未编辑的粗格保留生成器原有的高度与材质。

use std::collections::BTreeMap;

use bevy::math::IVec3;
use game_engine::voxel::{
    lod_block_origin, ChunkKey, Lod, MaxDepth, MeshBlock, VoxInterner, VoxOpsConfig, VoxOpsRead,
    VoxOpsWrite, VoxTree, VoxVolume, CHUNK_DEPTH,
};

use crate::static_data::voxel::AIR_BLOCK;
use crate::voxel::lod::MAX_LOD;

use super::generation::{WorldGenerator, CHUNK_SIZE};

/// 把编辑过的基础子块按覆盖它的各档粗块索引（不扫描未编辑的容器）。
///
/// 只在有编辑的帧重建；索引是 (origin, lod) 到被编辑细块 key 的映射。
#[derive(Default)]
pub(crate) struct EditedChunks(BTreeMap<(ChunkKey, Lod), Vec<ChunkKey>>);

impl EditedChunks {
    pub(super) fn new(keys: impl IntoIterator<Item = ChunkKey>) -> Self {
        let mut blocks = BTreeMap::<_, Vec<_>>::new();
        for key in keys {
            for level in 1..=MAX_LOD {
                let lod = Lod::new(level);
                blocks
                    .entry((lod_block_origin(key, lod), lod))
                    .or_default()
                    .push(key);
            }
        }
        Self(blocks)
    }

    /// 生成粗块，并用驻留的编辑块覆盖真正变过的粗格。
    ///
    /// 没有编辑的粗块直接返回生成器的纯结果，与 LOD 前的行为逐位相同。
    pub(super) fn generate(
        &self,
        interner: &mut VoxInterner<u8>,
        generator: &WorldGenerator,
        volume: &VoxVolume,
        block: MeshBlock,
    ) -> VoxTree<u8> {
        let tree = generator.generate_block_at_lod(interner, block.origin, block.lod.lod());
        let Some(keys) = self.0.get(&(block.origin, block.lod)) else {
            return tree;
        };
        // 粗树在网格视角下是 32³ 个粗格（深度 CHUNK_DEPTH），外层多出的
        // lod 层只是块覆盖范围的缩放。改写必须落在 32³ 粗格视角上，
        // 所以先按 CHUNK_DEPTH 解释同一份 root，改完再恢复原 max_depth。
        let out_depth = tree.max_depth(Lod::new(0));
        let mut coarse = VoxTree::from_root(MaxDepth::new(CHUNK_DEPTH), tree.get_root_id());
        for key in keys {
            if let Some(actual) = volume.get_chunk(key) {
                overlay_chunk(interner, generator, &mut coarse, block, *key, actual);
            }
        }
        VoxTree::from_root(out_depth, coarse.get_root_id())
    }
}

/// 把 key 这个细块中与生成器原始地形不同的粗格写进粗块。
///
/// 覆盖以「整格内任意体素变过」为准：只要格子里的地形被玩家改过，粗 LOD 就
/// 用格内最高的非空气体素表示，避免远景把挖空或垫高的地形画回原样。
fn overlay_chunk(
    interner: &mut VoxInterner<u8>,
    generator: &WorldGenerator,
    coarse: &mut VoxTree<u8>,
    block: MeshBlock,
    key: ChunkKey,
    actual: &VoxTree<u8>,
) {
    let span = 1 << block.lod.lod();
    let cells = CHUNK_SIZE / span;
    let base = IVec3::new(key.x, key.y, key.z) * CHUNK_SIZE;
    let cell_origin = IVec3::new(
        key.x - block.origin.x,
        key.y - block.origin.y,
        key.z - block.origin.z,
    ) * cells;
    for cz in 0..cells {
        for cx in 0..cells {
            for cy in 0..cells {
                let cell = IVec3::new(cx * span, cy * span, cz * span);
                if let Some(material) = edited_cell(interner, generator, actual, base, cell, span) {
                    coarse.set(interner, cell_origin + IVec3::new(cx, cy, cz), material);
                }
            }
        }
    }
}

/// 一格内是否有体素偏离原始地形；有则返回格内最高的非空气体素。
fn edited_cell(
    interner: &VoxInterner<u8>,
    generator: &WorldGenerator,
    actual: &VoxTree<u8>,
    base: IVec3,
    cell: IVec3,
    span: i32,
) -> Option<u8> {
    let mut changed = false;
    let mut top = AIR_BLOCK;
    for dz in 0..span {
        for dx in 0..span {
            let column = cell + IVec3::new(dx, 0, dz);
            let original = generator.column_materials(base.x + column.x, base.z + column.z);
            for dy in 0..span {
                let sample = column + IVec3::Y * dy;
                let value = actual.get(interner, sample).unwrap_or(AIR_BLOCK);
                changed |= value != original(base.y + sample.y);
                if value != AIR_BLOCK {
                    top = value;
                }
            }
        }
    }
    changed.then_some(top)
}
