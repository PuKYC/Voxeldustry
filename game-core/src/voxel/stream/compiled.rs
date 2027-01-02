//! 显式新版流式持久化适配器。
//!
//! 无适配器的旧卸载消息路径在新版模拟宿主下按原有约定 fail closed。
//! 本模块提供两个显式开关：
//!
//! - [`install_compiled_stream_slot`]：调用方已经创建或打开并绑定了一个
//!   [`SurvivalSlot`]，卸载批次成功写入槽位后才转存编辑；
//! - [`install_memory_stream`]：不绑定 `SurvivalSlot`，卸载成功仅把编辑保留在
//!   [`UnloadedVoxelEdits`] 中，由宿主主动导出快照；内存模式不受单批
//!   `MAX_MODULE_PAYLOAD_BYTES` 总字节上限约束，但仍受索引载荷硬预算约束。
//!
//! 两者安装后共用同一个 `CompiledStreamSlot` 卸载/重载流程，由 `Last` 的独占
//! 系统在完整步边界处理 [`PendingUnloads`] 以及正常退出自动保存：
//!
//! 1. 筛掉重新请求（`DemandQueue` / `ResidencyTable`）与驻留锁定（`resident_chunks`）
//!    的区块，保留它们的 pending；
//! 2. 预采集所有即将卸载活区块的编辑字节，并按
//!    [`CompiledStreamEditBudget`]（默认引用世界传输包上限，按已保留与本批新增
//!    实际载荷 checked 累计）限额；
//! 3. 对整批（含同一帧的 BackendShutdown / AppExit::Success 自动保存）只调用一次
//!    `slot.save(world)`（同代提交活区块）；
//! 4. 保存成功后在同一独占系统里把编辑字节转存到 [`UnloadedVoxelEdits`] 并释放
//!    对应体素；**不发**旧 `ChunkWillUnload` 消息，不销毁旧实体；同步维护
//!    `RegionIndex` 计数/末块 `WorldChunkUnloading`，并通知驻留层 reached 降回 None；
//! 5. 保存失败、运行时故障、只读/副本、World 未绑定、缺少
//!    [`VoxelCheckpointConfig`]、缺少 [`UnloadedVoxelEdits`] 索引或超出编辑预算时
//!    保留全部 pending 与活区块，并把错误写入 [`CompiledStreamSaveStatus`] 与日志。
//!
//! 新版读路径只从 [`UnloadedVoxelEdits`] 安装（成功后才移除，失败阻止生成），
//! 未命中索引只生成；完全不读取旧 `ChunkPersistence` 注入源，也不发送旧
//! `ChunkEntities`。索引只在安装时初始化，运行期缺失视为显式故障。

use std::collections::BTreeMap;

use bevy::ecs::message::MessageCursor;
use bevy::prelude::*;
use game_engine::backend::BackendShutdown;
use game_engine::body_key::BodyKey;
use game_engine::identity::StableEntityIndex;
use game_engine::residency::{ChunkReached, RequestGeneration, Residency, ResidencyTable};
use game_engine::save::export_chunk;
use game_engine::simulation::SimulationState;
use game_engine::snapshot::MAX_MODULE_PAYLOAD_BYTES;
use game_engine::streaming::{DemandQueue, PendingUnloadCandidate, PendingUnloads};
use game_engine::voxel::{ChunkKey, VoxVolume, VoxelDirtySet, VoxelInterner};

use crate::bevy_backend::compiled_survival::packet::MAX_PACKET_BYTES;
use crate::simulation_rules::checkpoint::{UnloadedVoxelEdits, VoxelCheckpointConfig};
use crate::simulation_rules::slot::SurvivalSlot;
use crate::world::chunk::{region_of, RegionIndex, WorldChunkConfig, WorldChunkUnloading};
use crate::world::streaming::{check_write_role, resident_chunks};

use super::{body_entity, PendingUnload, StreamStats, WantedChunk};

/// 已显式安装的新版流式持久化句柄资源。
///
/// 存在即代表已安装适配器；槽位模式由本适配器独占持有 `SurvivalSlot` 并推进
/// 代次，内存模式不持有槽位、只保留 [`UnloadedVoxelEdits`]。
#[derive(Resource)]
pub struct CompiledStreamSlot {
    slot: Option<SurvivalSlot>,
}

impl CompiledStreamSlot {
    fn is_memory(&self) -> bool {
        self.slot.is_none()
    }
}

/// 已卸载编辑索引的硬预算（已保留条目与本批新增编辑的实际载荷字节总和）。
///
/// 默认复用世界传输包上限，不另写协议常量；可通过替换该资源调整并重试。
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompiledStreamEditBudget {
    /// 允许保留在 [`UnloadedVoxelEdits`] 中的最大实际载荷字节数。
    pub max_payload_bytes: usize,
}

impl CompiledStreamEditBudget {
    /// 默认与现有世界传输包上限保持一致。
    pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = MAX_PACKET_BYTES;

    /// 构造显式预算。
    #[must_use]
    pub const fn new(max_payload_bytes: usize) -> Self {
        Self { max_payload_bytes }
    }
}

impl Default for CompiledStreamEditBudget {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_PAYLOAD_BYTES)
    }
}

/// 新版流式持久化保存状态（可见失败/成功记录）。
#[derive(Resource, Debug, Default, Clone, PartialEq, Eq)]
pub struct CompiledStreamSaveStatus {
    /// 成功落盘的次数。
    pub saves: u64,
    /// 最近一次成功落盘的槽位代次。
    pub last_generation: Option<u64>,
    /// 最近一次失败的原因；成功后清空。
    pub last_error: Option<String>,
}

/// 显式安装新版流式持久化适配器。
///
/// `slot` 必须已经通过 `SurvivalSlot::create` / `open` 绑定到 `app` 的 World。
/// 索引 [`UnloadedVoxelEdits`] 只在这里初始化；运行期缺失不会重建空索引。
pub fn install_compiled_stream_slot(app: &mut App, slot: SurvivalSlot) -> Result<(), String> {
    install_compiled_stream(app, Some(slot))
}

/// 显式安装纯内存编译流式适配器（供 Godot 编译生存世界使用）。
///
/// 复用 [`CompiledStreamSlot`] 的卸载/重载流程，但不持有 `SurvivalSlot`：卸载
/// 编辑块无需落盘，成功后编辑字节保留在 [`UnloadedVoxelEdits`] 中，由宿主主动
/// 导出快照。内存模式不受单批 `MAX_MODULE_PAYLOAD_BYTES` 上限约束，确保编辑总量
/// 超过 256 KiB 时仍可卸载；预采集、缺索引/配置、故障、只读/副本等异常仍保留
/// pending 与活区块，不丢编辑。已安装适配器时保持原状（不影响原有槽）。
pub(crate) fn install_memory_stream(app: &mut App) {
    if let Err(error) = install_compiled_stream(app, None) {
        warn!("stream: {error}，忽略内存流式安装");
    }
}

fn install_compiled_stream(app: &mut App, slot: Option<SurvivalSlot>) -> Result<(), String> {
    if app.world().contains_resource::<CompiledStreamSlot>() {
        return Err("新版流式持久化适配器已经安装".to_string());
    }
    app.init_resource::<UnloadedVoxelEdits>()
        .init_resource::<CompiledStreamSaveStatus>()
        .init_resource::<CompiledStreamEditBudget>()
        .insert_resource(CompiledStreamSlot { slot })
        .add_systems(Last, persist_compiled_unloads);
    Ok(())
}

/// 显式保存当前编译流式世界（复用适配器持有的同一 `SurvivalSlot::save`）。
///
/// 不要求存在待卸载区块；失败返回错误文本、更新 [`CompiledStreamSaveStatus`] 并
/// 不推进成功计数/槽位代次。故障或缺少 [`UnloadedVoxelEdits`] 索引时拒绝保存。
pub fn save_compiled_stream(world: &mut World) -> Result<u64, String> {
    save_compiled_slot(world)
}

pub(super) fn missing_index_message(action: &str) -> String {
    format!("编译流式持久化缺少 UnloadedVoxelEdits 索引，禁止{action}")
}

fn record_save_failure(world: &mut World, message: impl Into<String>) {
    let message = message.into();
    error!("stream: {message}");
    if let Some(mut status) = world.get_resource_mut::<CompiledStreamSaveStatus>() {
        status.last_error = Some(message);
    }
}

fn fail_missing_index(world: &mut World, action: &str) -> String {
    let message = missing_index_message(action);
    record_save_failure(world, message.clone());
    if let Some(mut state) = world.get_resource_mut::<SimulationState>() {
        state.fail_host(message.clone());
    }
    message
}

fn commit_memory_unloads(world: &mut World) -> Result<(), String> {
    if let Some(fault) = world
        .get_resource::<SimulationState>()
        .and_then(|state| state.fault())
        .cloned()
    {
        let message = format!("模拟运行时已故障，禁止内存卸载：{fault}");
        record_save_failure(world, message.clone());
        return Err(message);
    }
    if let Err(reason) = check_write_role(world) {
        let message = format!("当前世界角色禁止内存卸载：{reason}");
        record_save_failure(world, message.clone());
        return Err(message);
    }
    if let Some(mut status) = world.get_resource_mut::<CompiledStreamSaveStatus>() {
        status.last_error = None;
    }
    Ok(())
}

fn save_compiled_slot(world: &mut World) -> Result<u64, String> {
    if !world.contains_resource::<CompiledStreamSlot>() {
        let message = "新版流式持久化适配器未安装".to_string();
        record_save_failure(world, message.clone());
        return Err(message);
    }
    if world
        .get_resource::<CompiledStreamSlot>()
        .is_some_and(CompiledStreamSlot::is_memory)
    {
        let message = "内存流式世界没有 SurvivalSlot，快照由宿主主动导出".to_string();
        record_save_failure(world, message.clone());
        return Err(message);
    }
    if !world.contains_resource::<UnloadedVoxelEdits>() {
        return Err(fail_missing_index(world, "保存"));
    }
    // 故障禁止保存：任何槽位 I/O 之前直接拒绝（slot.save 也会再次校验）。
    if let Some(fault) = world
        .get_resource::<SimulationState>()
        .and_then(|state| state.fault())
        .cloned()
    {
        let message = format!("模拟运行时已故障，禁止保存：{fault}");
        record_save_failure(world, message.clone());
        return Err(message);
    }
    let result = world.resource_scope::<CompiledStreamSlot, _>(|world, mut compiled| {
        compiled
            .slot
            .as_mut()
            .expect("内存流式模式已在保存前拒绝")
            .save(world)
            .map(|info| info.generation)
            .map_err(|error| error.to_string())
    });
    match result {
        Ok(generation) => {
            if let Some(mut status) = world.get_resource_mut::<CompiledStreamSaveStatus>() {
                status.saves += 1;
                status.last_generation = Some(generation);
                status.last_error = None;
            }
            Ok(generation)
        }
        Err(error) => {
            record_save_failure(world, format!("新版流式持久化保存失败：{error}"));
            Err(error)
        }
    }
}

fn read_app_exits(world: &World, cursor: &mut MessageCursor<AppExit>) -> (bool, bool) {
    let Some(messages) = world.get_resource::<Messages<AppExit>>() else {
        return (false, false);
    };
    let mut success = false;
    let mut error = false;
    for exit in cursor.read(messages) {
        if exit.is_error() {
            error = true;
        } else if exit.is_success() {
            success = true;
        }
    }
    (success, error)
}

fn escalate_exit_failure(world: &mut World) {
    if let Some(mut exits) = world.get_resource_mut::<Messages<AppExit>>() {
        exits.write(AppExit::error());
    }
}

fn notify_chunk_released(
    world: &mut World,
    body: BodyKey,
    key: ChunkKey,
    generation: RequestGeneration,
) {
    if let Some(mut reached) = world.get_resource_mut::<Messages<ChunkReached>>() {
        reached.write(ChunkReached {
            body,
            key,
            level: Residency::None,
            generation,
        });
    }
}

/// 直接在 `RegionIndex` 中幂等记一次区块退出；仅在 WorldChunkPlugin 就绪时执行。
fn note_region_unloaded(world: &mut World, body: BodyKey, key: ChunkKey) {
    if !world.contains_resource::<WorldChunkConfig>()
        || !world.contains_resource::<RegionIndex>()
        || !world.contains_resource::<Messages<WorldChunkUnloading>>()
    {
        return;
    }
    let region_size = world.resource::<WorldChunkConfig>().region_size;
    if region_size == 0 {
        return;
    }
    if !world.resource::<RegionIndex>().is_chunk_loaded(body, key) {
        return;
    }
    let emptied = match world.get_resource_mut::<RegionIndex>() {
        Some(mut index) => index.chunk_unloaded(body, key, region_size),
        None => return,
    };
    if emptied {
        if let Some(mut unloading) = world.get_resource_mut::<Messages<WorldChunkUnloading>>() {
            unloading.write(WorldChunkUnloading {
                body,
                region: region_of(key, region_size),
            });
        }
    }
}

/// `Last` 独占系统：在完整步边界批量提交待卸载区块、正常退出自动保存并转存编辑索引。
fn persist_compiled_unloads(world: &mut World, mut app_exits: Local<MessageCursor<AppExit>>) {
    let backend_shutdown = world.remove_resource::<BackendShutdown>().is_some();
    let (exit_success, exit_error) = read_app_exits(world, &mut app_exits);
    let exit_save = (backend_shutdown || exit_success) && !exit_error;

    if exit_error {
        // 错误退出即使还有 pending 也不得覆盖上一代：直接保留现场返回。
        update_pending_stat(world);
        return;
    }

    let has_pending = world
        .get_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
        .is_some_and(|pending| !pending.is_empty());
    if !has_pending && !exit_save {
        update_pending_stat(world);
        return;
    }

    let memory_stream = world
        .get_resource::<CompiledStreamSlot>()
        .is_some_and(CompiledStreamSlot::is_memory);
    // 索引只在安装时初始化；运行期缺失不得重建空索引，直接阻止并显式故障。
    if !world.contains_resource::<UnloadedVoxelEdits>() {
        let action = if has_pending {
            "保存/卸载"
        } else {
            "保存"
        };
        let _ = fail_missing_index(world, action);
        if exit_save {
            escalate_exit_failure(world);
        }
        update_pending_stat(world);
        return;
    }
    // 缺配置时保留 pending 与活区块，错误必须可见。
    if !world.contains_resource::<VoxelCheckpointConfig>() {
        record_save_failure(
            world,
            "编译流式持久化缺少 VoxelCheckpointConfig，保留 pending 与活区块",
        );
        if exit_save {
            escalate_exit_failure(world);
        }
        update_pending_stat(world);
        return;
    }

    let pinned = resident_chunks(world);
    let eligible: Vec<PendingUnloadCandidate<(BodyKey, ChunkKey)>> = if has_pending {
        let Some(pending) =
            world.get_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
        else {
            update_pending_stat(world);
            return;
        };
        let wanted = world.get_resource::<DemandQueue<(BodyKey, ChunkKey), WantedChunk>>();
        let residency = world.get_resource::<ResidencyTable>();
        pending.select_ready(|&pair, _| {
            let (body, key) = pair;
            let re_requested = wanted.is_some_and(|wanted| wanted.contains_key(&pair))
                || residency.is_some_and(|table| {
                    table.is_requested(body, key) || table.target(body, key) != Residency::None
                });
            // 重新请求或仍被驻留锁定的区块留在 pending 里，本批不碰。
            !re_requested && !pinned.contains(&pair)
        })
    } else {
        Vec::new()
    };
    if eligible.is_empty() && !exit_save {
        update_pending_stat(world);
        return;
    }

    // 保存前预采集编辑字节；保存成功后用同一份字节转存到 UnloadedVoxelEdits。
    let collected = if eligible.is_empty() {
        BTreeMap::new()
    } else {
        type ChunkUpdates = BTreeMap<(BodyKey, ChunkKey), Option<Vec<u8>>>;
        let result: Result<ChunkUpdates, String> = (|| {
            let Some(interner) = world.get_resource::<VoxelInterner>() else {
                return Err("缺少 VoxelInterner".to_string());
            };
            let index = world.get_resource::<StableEntityIndex>();
            let dirty = world.get_resource::<VoxelDirtySet>();
            let edits_index = world.get_resource::<UnloadedVoxelEdits>();
            let budget = world
                .get_resource::<CompiledStreamEditBudget>()
                .copied()
                .unwrap_or_default();
            let mut payload_total = match edits_index {
                Some(edits) => edits
                    .checked_payload_bytes()
                    .ok_or_else(|| "已保留卸载编辑字节总量溢出".to_string())?,
                None => 0,
            };
            let mut collected = BTreeMap::new();
            let mut batch_bytes = 0usize;
            for candidate in &eligible {
                let pair = *candidate.key();
                let (body, key) = pair;
                let Some(volume) =
                    body_entity(index, body).and_then(|entity| world.get::<VoxVolume>(entity))
                else {
                    // 容器里已无该块（请求撤回等）：不预采集，成功后只做释放/清理。
                    continue;
                };
                if !volume.contains_chunk(&key) {
                    continue;
                }
                let edited = dirty.is_none_or(|dirty| dirty.is_edited_for(Some(body), &key));
                let bytes = if edited {
                    let bytes = export_chunk(volume, key, interner.inner())
                        .ok_or_else(|| "无法导出待卸载区块的编辑字节".to_string())?;
                    // 槽位的单批快照上限独立于长期保留的卸载索引预算。
                    if !memory_stream {
                        batch_bytes = batch_bytes
                            .checked_add(bytes.len())
                            .ok_or_else(|| "待卸载编辑字节总量溢出".to_string())?;
                        if batch_bytes > MAX_MODULE_PAYLOAD_BYTES {
                            return Err(format!(
                                "待卸载编辑字节总量 {batch_bytes} 超过上限 {MAX_MODULE_PAYLOAD_BYTES}"
                            ));
                        }
                    }
                    let replaced_len = edits_index
                        .and_then(|edits| edits.get(body, key))
                        .map_or(0, <[u8]>::len);
                    payload_total = payload_total
                        .checked_sub(replaced_len)
                        .and_then(|total| total.checked_add(bytes.len()))
                        .ok_or_else(|| "卸载编辑字节总量溢出".to_string())?;
                    if payload_total > budget.max_payload_bytes {
                        return Err(format!(
                            "卸载编辑索引已保留与本批新增字节总量 {payload_total} 超过硬预算 {}",
                            budget.max_payload_bytes
                        ));
                    }
                    Some(bytes)
                } else {
                    None
                };
                collected.insert(pair, bytes);
            }
            if payload_total > budget.max_payload_bytes {
                return Err(format!(
                    "卸载编辑索引已保留与本批新增字节总量 {payload_total} 超过硬预算 {}",
                    budget.max_payload_bytes
                ));
            }
            Ok(collected)
        })();
        match result {
            Ok(collected) => collected,
            Err(reason) => {
                record_save_failure(
                    world,
                    format!("新版流式卸载预采集失败（{reason}），保留 pending 与活区块"),
                );
                if exit_save {
                    escalate_exit_failure(world);
                }
                update_pending_stat(world);
                return;
            }
        }
    };

    // 槽位模式整批（卸载 + 同帧退出自动保存）只保存一次；内存模式不落盘，只校验
    // 异常并保留卸载编辑。失败/故障/副本/只读都保留现场。
    if memory_stream {
        if commit_memory_unloads(world).is_err() {
            if exit_save {
                escalate_exit_failure(world);
            }
            update_pending_stat(world);
            return;
        }
    } else {
        match save_compiled_slot(world) {
            Ok(generation) => {
                debug!("stream: 新版流式末步已保存槽位第 {} 代", generation);
            }
            Err(_) => {
                if exit_save {
                    escalate_exit_failure(world);
                }
                update_pending_stat(world);
                return;
            }
        }
    }

    // 同一独占系统内先成功移交编辑字节，再按代次确认提交并释放体素；不发送旧
    // ChunkWillUnload。已重新请求撤销或重新登记的旧候选会被 commit_ready 跳过。
    if collected.values().any(Option::is_some) && !world.contains_resource::<UnloadedVoxelEdits>() {
        let _ = fail_missing_index(world, "移交卸载编辑");
        if exit_save {
            escalate_exit_failure(world);
        }
        update_pending_stat(world);
        return;
    }
    let mut collected = collected;
    if !eligible.is_empty()
        && world.contains_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
    {
        world.resource_scope::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>, _>(
            |world, mut pending| {
                pending.commit_ready(eligible, |pair, entry| {
                    let (body, key) = pair;
                    if let Some(bytes) = collected.remove(&pair).flatten() {
                        world
                            .resource_mut::<UnloadedVoxelEdits>()
                            .insert(body, key, bytes);
                    }
                    super::release_unloaded_chunk(world, body, key, entry.from);
                    note_region_unloaded(world, body, key);
                    notify_chunk_released(world, body, key, entry.generation);
                });
            },
        );
    }
    update_pending_stat(world);
}

fn update_pending_stat(world: &mut World) {
    let remaining = world
        .get_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
        .map_or(0, |pending| pending.len());
    if let Some(mut stats) = world.get_resource_mut::<StreamStats>() {
        stats.pending_unloads = remaining;
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use bevy::app::AppExit;
    use game_engine::backend::BackendShutdown;
    use game_engine::identity::{StableIdPlugin, StableIdWorldExt};
    use game_engine::math::FixedPoint;
    use game_engine::residency::{
        ChunkAnchor, ChunkReached, GameTickSet, PinRequests, ResidencyChanged, ResidencyConfig,
        ResidencyPlugin, ResidencyTable,
    };
    use game_engine::save::export_chunk;
    use game_engine::snapshot::SnapshotSlotStore;
    use game_engine::streaming::voxel::{ChunkPersistence, ChunkRecord, EntityRecord, GenState};
    use game_engine::streaming::{KeyedStateTable, LoadResult, StreamProvider, WorkState};
    use game_engine::voxel::{
        MaxDepth, VoxInterner, VoxOpsBulkWrite, VoxOpsRead, VoxOpsWrite, VoxTree, VoxelBox,
        CHUNK_DEPTH,
    };

    use super::*;
    use crate::gameplay::{DeathPlugin, GameplayPlugin};
    use crate::simulation_rules::slot::SurvivalSlotBinding;
    use crate::simulation_rules::CompiledSurvivalHost;
    use crate::simulation_rules::SimulationRole;
    use crate::static_data::voxel::DEFAULT_BIOME;
    use crate::voxel::stream::{
        retry_chunk_read, ChunkEntities, ChunkWillUnload, ReadFailures, VoxelStreamConfig,
        VoxelStreamPlugin,
    };
    use crate::voxel::terrain::TerrainConfig;
    use crate::voxel::GameVoxelPlugin;
    use crate::world::chunk::{
        region_of, RegionIndex, WorldChunkConfig, WorldChunkLoaded, WorldChunkPlugin,
        WorldChunkUnloading,
    };
    use crate::world::WorldSeed;

    const SEED: u64 = 0x51EE_D700_7007;
    const GENERATOR_VERSION: u32 = 3;
    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempSlot(PathBuf);

    impl Drop for TempSlot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp_root(tag: &str) -> TempSlot {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟早于 UNIX_EPOCH")
            .as_nanos();
        TempSlot(std::env::temp_dir().join(format!(
            "voxeldustry-compiled-stream-{tag}-{}-{nanos}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn stream_app_impl(world_chunk: bool) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.insert_resource(CompiledSurvivalHost::builtin().expect("内置生存宿主应可编译"));
        app.add_plugins((GameplayPlugin, DeathPlugin));
        app.insert_resource(WorldSeed(SEED));
        app.insert_resource(VoxelStreamConfig {
            generator_version: GENERATOR_VERSION,
            ..VoxelStreamConfig::default()
        });
        app.insert_resource(TerrainConfig {
            radius_blocks: 0,
            max_lod: 0,
            seed: SEED,
            biome: DEFAULT_BIOME,
        });
        app.add_plugins(GameVoxelPlugin);
        app.add_plugins(ResidencyPlugin {
            config: ResidencyConfig {
                demote_grace_ticks: 0,
                ..ResidencyConfig::default()
            },
        });
        app.add_plugins(VoxelStreamPlugin);
        if world_chunk {
            app.add_plugins(WorldChunkPlugin);
        }
        app.insert_resource(VoxelCheckpointConfig::new(SEED, GENERATOR_VERSION));
        app.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
        app.init_resource::<VoxelDirtySet>();
        app.init_resource::<UnloadedVoxelEdits>();
        app.configure_sets(
            FixedUpdate,
            (
                GameTickSet::Residency,
                GameTickSet::Streaming,
                GameTickSet::WorldChunk,
                GameTickSet::Gameplay,
                GameTickSet::Save,
            )
                .chain(),
        );
        app.finish();
        app.cleanup();
        app
    }

    fn stream_app() -> App {
        stream_app_impl(false)
    }

    fn stream_app_with_world_chunk() -> App {
        stream_app_impl(true)
    }

    fn spawn_body(app: &mut App) -> (Entity, BodyKey) {
        let (entity, id) = app
            .world_mut()
            .spawn_stable(VoxVolume::new(FixedPoint::from_num(1)));
        (entity, BodyKey::new(id))
    }

    fn install_edit(app: &mut App, entity: Entity, body: BodyKey, key: ChunkKey, material: u8) {
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        {
            let mut interner = app.world_mut().resource_mut::<VoxelInterner>();
            tree.fill(interner.inner_mut(), material);
            let _ = tree.set(
                interner.inner_mut(),
                IVec3::new(1, 2, 3),
                material.wrapping_add(1),
            );
        }
        app.world_mut()
            .entity_mut(entity)
            .get_mut::<VoxVolume>()
            .expect("body 必须带 VoxVolume")
            .insert_chunk(key, tree);
        app.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body), key, VoxelBox::FULL);
    }

    fn exported_bytes(key: ChunkKey, material: u8) -> Vec<u8> {
        let mut interner = VoxInterner::<u8>::with_memory_budget(64 * 1024);
        let mut volume = VoxVolume::new(FixedPoint::from_num(1));
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        tree.fill(&mut interner, material);
        volume.insert_chunk(key, tree);
        export_chunk(&volume, key, &interner).expect("临时块应可导出")
    }

    fn volume_export(app: &App, entity: Entity, key: ChunkKey) -> Vec<u8> {
        let interner = app.world().resource::<VoxelInterner>();
        export_chunk(
            app.world()
                .get::<VoxVolume>(entity)
                .expect("body 必须带 VoxVolume"),
            key,
            interner.inner(),
        )
        .expect("活区块应可导出")
    }

    fn voxel_at(app: &App, entity: Entity, key: ChunkKey) -> Option<u8> {
        let volume = app.world().get::<VoxVolume>(entity)?;
        let tree = volume.get_chunk(&key)?;
        let interner = app.world().resource::<VoxelInterner>();
        tree.get(interner.inner(), IVec3::new(1, 2, 3))
    }

    fn fixed(app: &mut App) {
        app.world_mut().run_schedule(FixedUpdate);
    }

    fn last(app: &mut App) {
        app.world_mut().run_schedule(Last);
    }

    fn demote(app: &mut App, body: BodyKey, key: ChunkKey) {
        if !app
            .world()
            .resource::<ResidencyTable>()
            .is_requested(body, key)
        {
            upgrade(app, body, key);
        }
        app.world_mut()
            .resource_mut::<PinRequests>()
            .pin(0, 0, body, key, Residency::None);
        fixed(app);
    }

    fn upgrade(app: &mut App, body: BodyKey, key: ChunkKey) {
        app.world_mut()
            .resource_mut::<PinRequests>()
            .pin(0, 0, body, key, Residency::Data);
        fixed(app);
    }

    fn save_installed_slot(app: &mut App) -> Result<u64, String> {
        save_compiled_stream(app.world_mut())
    }

    fn expected_generation(app: &mut App) -> u64 {
        app.world_mut()
            .resource_scope::<CompiledStreamSlot, _>(|_, compiled| {
                compiled
                    .slot
                    .as_ref()
                    .expect("槽位模式必须持有 SurvivalSlot")
                    .expected_generation()
            })
    }

    fn disk_generation(root: &Path) -> Option<u64> {
        SnapshotSlotStore::open(root)
            .expect("打开槽位")
            .read_current()
            .expect("读取当前代")
            .map(|loaded| loaded.generation)
    }

    fn will_unloads(app: &mut App) -> Vec<ChunkWillUnload> {
        app.world_mut()
            .resource_mut::<Messages<ChunkWillUnload>>()
            .drain()
            .collect()
    }

    fn drain_reached(app: &mut App) -> Vec<ChunkReached> {
        app.world_mut()
            .resource_mut::<Messages<ChunkReached>>()
            .drain()
            .collect()
    }

    fn drain_chunk_entities(app: &mut App) -> Vec<ChunkEntities> {
        app.world_mut()
            .resource_mut::<Messages<ChunkEntities>>()
            .drain()
            .collect()
    }

    fn drain_unloading(app: &mut App) -> Vec<WorldChunkUnloading> {
        app.world_mut()
            .resource_mut::<Messages<WorldChunkUnloading>>()
            .drain()
            .collect()
    }

    fn drain_loaded(app: &mut App) -> Vec<WorldChunkLoaded> {
        app.world_mut()
            .resource_mut::<Messages<WorldChunkLoaded>>()
            .drain()
            .collect()
    }

    struct CountingStore {
        calls: Arc<AtomicU64>,
        record: ChunkRecord,
    }

    impl StreamProvider<(BodyKey, ChunkKey)> for CountingStore {
        type Output = ChunkRecord;

        fn load(&self, _key: (BodyKey, ChunkKey)) -> LoadResult<ChunkRecord> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            LoadResult::Hit(self.record.clone())
        }
    }

    #[test]
    fn compiled_stream_persists_unloads_saves_again_and_reloads_after_reopen() {
        let temp = temp_root("roundtrip");
        let root = temp.0.clone();
        let key = ChunkKey::new(1, 0, -1);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 5);
        let expected = volume_export(&app, entity, key);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");

        demote(&mut app, body, key);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(will_unloads(&mut app).is_empty(), "保存前不得发旧卸载消息");
        assert_eq!(disk_generation(&root), None, "固定步内不应落盘");

        last(&mut app);
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(expected.as_slice()),
            "保存成功后编辑字节必须转存到卸载索引"
        );
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(
            will_unloads(&mut app).is_empty(),
            "新版路径不得发旧卸载消息销毁实体"
        );
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 1);
        assert_eq!(app.world().resource::<StreamStats>().pending_unloads, 0);
        assert_eq!(disk_generation(&root), Some(1));

        // 再次保存：已卸载编辑必须继续随新代槽位持久化。
        assert_eq!(save_installed_slot(&mut app).expect("再次保存"), 2);
        assert_eq!(disk_generation(&root), Some(2));
        drop(app);

        // 复开候选 App：恢复卷与卸载编辑索引，但区块仍不在卷中。
        let candidate = stream_app();
        let (mut reopened, _dynamic, reopened_slot) =
            SurvivalSlot::open(&root, candidate).expect("重新打开槽位");
        reopened.world_mut().rebuild_stable_index();
        let restored_entity = reopened
            .world()
            .resource::<StableEntityIndex>()
            .entity(body.stable_id())
            .expect("恢复 body 的稳定索引");
        assert!(reopened.world().get::<VoxVolume>(restored_entity).is_some());
        assert!(!reopened
            .world()
            .get::<VoxVolume>(restored_entity)
            .expect("恢复卷")
            .contains_chunk(&key));
        assert_eq!(
            reopened
                .world()
                .resource::<UnloadedVoxelEdits>()
                .get(body, key),
            Some(expected.as_slice()),
            "复开后必须保留卸载编辑索引"
        );
        install_compiled_stream_slot(&mut reopened, reopened_slot).expect("重新安装适配器");

        // 重载请求优先从 UnloadedVoxelEdits 安装，成功后才移除条目。
        upgrade(&mut reopened, body, key);
        assert!(reopened
            .world()
            .get::<VoxVolume>(restored_entity)
            .expect("恢复卷")
            .contains_chunk(&key));
        assert_eq!(voxel_at(&reopened, restored_entity, key), Some(6));
        assert!(reopened.world().resource::<UnloadedVoxelEdits>().is_empty());
        assert_eq!(reopened.world().resource::<StreamStats>().generated, 0);
        assert_eq!(
            reopened.world().resource::<StreamStats>().loaded_from_store,
            1
        );
        assert!(reopened.world().resource::<ReadFailures>().0.is_empty());
        assert!(will_unloads(&mut reopened).is_empty());

        // 重载后的块再次卸载保存：安装时补记的编辑态必须让它重新进入卸载索引。
        demote(&mut reopened, body, key);
        last(&mut reopened);
        assert!(!reopened
            .world()
            .get::<VoxVolume>(restored_entity)
            .expect("恢复卷")
            .contains_chunk(&key));
        assert_eq!(
            reopened
                .world()
                .resource::<UnloadedVoxelEdits>()
                .get(body, key),
            Some(expected.as_slice())
        );
        assert_eq!(disk_generation(&root), Some(3));
        assert!(will_unloads(&mut reopened).is_empty());
    }

    #[test]
    fn unloaded_edit_install_failure_blocks_generation_until_retry() {
        let temp = temp_root("corrupt-index");
        let root = temp.0.clone();
        let key = ChunkKey::new(2, 0, 0);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        let bad = vec![0u8; 8];
        let _ = app
            .world_mut()
            .resource_mut::<UnloadedVoxelEdits>()
            .insert(body, key, bad.clone());
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");

        upgrade(&mut app, body, key);
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app
            .world()
            .resource::<ReadFailures>()
            .0
            .contains_key(&(body, key)));
        assert_eq!(app.world().resource::<StreamStats>().generated, 0);
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(bad.as_slice()),
            "安装失败不得移除索引条目"
        );
        assert!(
            app.world()
                .resource::<DemandQueue<(BodyKey, ChunkKey), WantedChunk>>()
                .contains_key(&(body, key)),
            "失败必须留在队列阻止生成"
        );

        let valid = exported_bytes(key, 4);
        let _ = app
            .world_mut()
            .resource_mut::<UnloadedVoxelEdits>()
            .insert(body, key, valid);
        assert!(retry_chunk_read(app.world_mut(), body, key));
        fixed(&mut app);
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
        assert!(app.world().resource::<ReadFailures>().0.is_empty());
        assert_eq!(app.world().resource::<StreamStats>().generated, 0);
        assert_eq!(voxel_at(&app, entity, key), Some(4));
        assert!(will_unloads(&mut app).is_empty());
    }

    #[test]
    fn cancellation_before_settlement_discards_staging_and_rejects_empty_ticket() {
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        let key = ChunkKey::new(4, 0, 0);
        app.world_mut().write_message(ResidencyChanged {
            body,
            key,
            from: Residency::None,
            to: Residency::Data,
            generation: RequestGeneration::NONE,
        });
        fixed(&mut app);
        assert_eq!(app.world().resource::<StreamStats>().staged, 0);
        upgrade(&mut app, body, key);
        assert_eq!(app.world().resource::<StreamStats>().staged, 1);
        demote(&mut app, body, key);
        assert_eq!(app.world().resource::<StreamStats>().staged, 0);
        fixed(&mut app);
        assert!(app
            .world()
            .resource::<ResidencyTable>()
            .partition_generation(body, key)
            .is_none());
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .unwrap()
            .contains_chunk(&key));
        assert!(drain_reached(&mut app).is_empty());
    }

    #[test]
    fn stale_reached_ticket_is_rejected_and_refresh_reports_current_ticket() {
        let mut app = stream_app();
        app.insert_resource(ResidencyConfig {
            demote_grace_ticks: 5,
            ..ResidencyConfig::default()
        });
        let (_entity, body) = spawn_body(&mut app);
        let key = ChunkKey::new(7, 0, 0);
        app.world_mut()
            .resource_mut::<PinRequests>()
            .pin(1, 1, body, key, Residency::Data);

        // tick 1：Residency 发出 Data（票号 first），Streaming 生成并暂存。
        fixed(&mut app);
        let first = app
            .world()
            .resource::<ResidencyTable>()
            .partition_generation(body, key);
        assert!(!first.is_none());

        // tick 2：防抖期内取消请求（目标仍 Data，代次已变）；旧暂存仍按 first 结算。
        app.world_mut()
            .resource_mut::<PinRequests>()
            .unpin_all(1, 1);
        fixed(&mut app);
        let second = app
            .world()
            .resource::<ResidencyTable>()
            .partition_generation(body, key);
        assert!(second > first);
        let stale = {
            let messages = app.world().resource::<Messages<ChunkReached>>();
            messages
                .get_cursor()
                .read(messages)
                .copied()
                .collect::<Vec<_>>()
        };
        assert!(stale
            .iter()
            .any(|m| m.key == key && m.level == Residency::Data && m.generation == first));

        // tick 3：旧票号被拒绝；重新请求恢复同目标并拿到新票号，刷新消息让流式层补报。
        app.world_mut()
            .resource_mut::<PinRequests>()
            .pin(1, 1, body, key, Residency::Data);
        fixed(&mut app);
        let current = app
            .world()
            .resource::<ResidencyTable>()
            .partition_generation(body, key);
        assert!(current > second);
        assert_eq!(
            app.world().resource::<ResidencyTable>().reached(body, key),
            Residency::None,
            "旧票号必须在 Collect 被拒绝，不能把 reached 写成 Data"
        );
        let refreshed = {
            let messages = app.world().resource::<Messages<ChunkReached>>();
            messages
                .get_cursor()
                .read(messages)
                .copied()
                .collect::<Vec<_>>()
        };
        assert!(
            refreshed
                .iter()
                .any(|m| m.key == key && m.level == Residency::Data && m.generation == current),
            "刷新必须携带当前票号而不是旧票号：{refreshed:?}"
        );

        // tick 4：当前票号被接纳。
        fixed(&mut app);
        let table = app.world().resource::<ResidencyTable>();
        assert_eq!(table.reached(body, key), Residency::Data);
        let _ = drain_reached(&mut app);

        // 延迟送达的旧 Data -> None 消息必须被 intake 拒绝：不卸载、不发新票。
        app.world_mut().write_message(ResidencyChanged {
            body,
            key,
            from: Residency::Data,
            to: Residency::None,
            generation: first,
        });
        fixed(&mut app);
        let table = app.world().resource::<ResidencyTable>();
        assert_eq!(table.target(body, key), Residency::Data);
        assert_eq!(table.reached(body, key), Residency::Data);
        assert!(app
            .world()
            .get::<VoxVolume>(_entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(will_unloads(&mut app).is_empty());
        assert!(
            drain_reached(&mut app).is_empty(),
            "被拒绝的旧消息不得产生新的到达汇报或票号"
        );
    }

    #[test]
    fn compiled_batch_skips_re_requested_and_resident_locked_chunks() {
        let temp = temp_root("skip-locked");
        let root = temp.0.clone();
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        let re_requested = ChunkKey::new(3, 0, 0);
        let locked = ChunkKey::new(4, 0, 0);
        let ready = ChunkKey::new(5, 0, 0);
        for key in [re_requested, locked, ready] {
            install_edit(&mut app, entity, body, key, 7);
        }
        let expected_ready = volume_export(&app, entity, ready);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");
        for key in [re_requested, locked, ready] {
            demote(&mut app, body, key);
        }
        app.world_mut()
            .resource_mut::<DemandQueue<(BodyKey, ChunkKey), WantedChunk>>()
            .insert(
                (body, re_requested),
                WantedChunk {
                    level: Residency::Data,
                    generation: RequestGeneration::NONE,
                },
            );
        // 真实稳定身份 + ChunkAnchor，不借助旧存档层模拟驻留锁定。
        app.world_mut().spawn_stable(ChunkAnchor::new(body, locked));

        last(&mut app);
        let pending = app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>();
        assert!(pending.contains_key(&(body, re_requested)));
        assert!(pending.contains_key(&(body, locked)));
        assert!(!pending.contains_key(&(body, ready)));
        let volume = app.world().get::<VoxVolume>(entity).expect("body volume");
        assert!(volume.contains_chunk(&re_requested));
        assert!(volume.contains_chunk(&locked));
        assert!(!volume.contains_chunk(&ready));
        let edits = app.world().resource::<UnloadedVoxelEdits>();
        assert!(edits.get(body, re_requested).is_none());
        assert!(edits.get(body, locked).is_none());
        assert_eq!(edits.get(body, ready), Some(expected_ready.as_slice()));
        assert_eq!(disk_generation(&root), Some(1));
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 1);
        assert!(will_unloads(&mut app).is_empty());
    }

    #[test]
    fn save_without_unload_and_shutdown_merges_single_commit() {
        let temp = temp_root("save-shutdown");
        let root = temp.0.clone();
        let key = ChunkKey::new(8, 0, 0);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 12);
        let expected = volume_export(&app, entity, key);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");

        assert_eq!(
            save_compiled_stream(app.world_mut()).expect("无卸载保存"),
            1
        );
        assert_eq!(disk_generation(&root), Some(1));
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 1);
            assert_eq!(status.last_generation, Some(1));
            assert!(status.last_error.is_none());
        }
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));

        // BackendShutdown 无 pending 也自动保存。
        app.world_mut().insert_resource(BackendShutdown);
        last(&mut app);
        assert!(!app.world().contains_resource::<BackendShutdown>());
        assert_eq!(disk_generation(&root), Some(2));
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 2);
            assert_eq!(status.last_generation, Some(2));
            assert!(status.last_error.is_none());
        }
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));

        // 退出与卸载同帧必须合并为单次提交。
        demote(&mut app, body, key);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        let _ = drain_reached(&mut app);
        app.world_mut().insert_resource(BackendShutdown);
        last(&mut app);
        assert_eq!(
            disk_generation(&root),
            Some(3),
            "退出与卸载同帧只能推进一代"
        );
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 3);
            assert_eq!(status.last_generation, Some(3));
            assert!(status.last_error.is_none());
        }
        assert!(!app.world().contains_resource::<BackendShutdown>());
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(expected.as_slice())
        );
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 1);
        assert!(will_unloads(&mut app).is_empty());
        let reached = drain_reached(&mut app);
        assert!(reached.iter().any(|message| {
            message.body == body && message.key == key && message.level == Residency::None
        }));
    }

    #[test]
    fn app_exit_success_autosaves_and_error_exit_keeps_state() {
        let temp = temp_root("exit-success");
        let root = temp.0.clone();
        let key = ChunkKey::new(9, 0, 0);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 21);
        let expected = volume_export(&app, entity, key);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");

        app.world_mut().write_message(AppExit::Success);
        last(&mut app);
        assert_eq!(disk_generation(&root), Some(1));
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 1);
            assert_eq!(status.last_generation, Some(1));
            assert!(status.last_error.is_none());
        }
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));

        demote(&mut app, body, key);
        app.world_mut().write_message(AppExit::Success);
        last(&mut app);
        assert_eq!(disk_generation(&root), Some(2));
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 2);
            assert_eq!(status.last_generation, Some(2));
            assert!(status.last_error.is_none());
        }
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(expected.as_slice())
        );
        assert!(matches!(app.should_exit(), Some(AppExit::Success)));

        // AppExit::Error 即使有 pending 也不覆盖上一代，保留现场。
        let temp2 = temp_root("exit-error");
        let root2 = temp2.0.clone();
        let key2 = ChunkKey::new(10, 0, 0);
        let mut error_app = stream_app();
        let (entity2, body2) = spawn_body(&mut error_app);
        install_edit(&mut error_app, entity2, body2, key2, 22);
        let slot2 = SurvivalSlot::create(&root2, error_app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut error_app, slot2).expect("安装适配器");
        assert_eq!(
            save_compiled_stream(error_app.world_mut()).expect("先写上一代"),
            1
        );
        demote(&mut error_app, body2, key2);
        assert!(error_app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body2, key2)));
        error_app.world_mut().write_message(AppExit::error());
        last(&mut error_app);
        assert_eq!(disk_generation(&root2), Some(1), "错误退出不得覆盖上一代");
        assert!(error_app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body2, key2)));
        assert!(error_app
            .world()
            .get::<VoxVolume>(entity2)
            .expect("body volume")
            .contains_chunk(&key2));
        assert!(error_app
            .world()
            .resource::<UnloadedVoxelEdits>()
            .is_empty());
        assert_eq!(error_app.world().resource::<StreamStats>().unloaded, 0);
        {
            let status = error_app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 1);
            assert_eq!(status.last_generation, Some(1));
            assert!(status.last_error.is_none());
        }
        assert!(will_unloads(&mut error_app).is_empty());
        assert!(matches!(error_app.should_exit(), Some(AppExit::Error(_))));
    }

    #[test]
    fn compiled_missing_index_blocks_and_ignores_injected_source() {
        let temp = temp_root("injected-source");
        let root = temp.0.clone();
        let key = ChunkKey::new(2, 1, 0);
        let sentinel = exported_bytes(key, 99);
        let calls = Arc::new(AtomicU64::new(0));
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");
        app.insert_resource(ChunkPersistence(Box::new(CountingStore {
            calls: calls.clone(),
            record: ChunkRecord {
                generator_version: GENERATOR_VERSION,
                content: Some(sentinel.clone()),
                proposals: Vec::new(),
                entities: vec![EntityRecord {
                    stable_entity_id: 999,
                    stable_type_id: 7,
                    payload: vec![1, 2, 3],
                }],
            },
        })));

        // 索引存在但未命中：只能生成，不访问注入源、不发旧 ChunkEntities。
        upgrade(&mut app, body, key);
        fixed(&mut app);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "新版不得访问注入源");
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_ne!(
            volume_export(&app, entity, key),
            sentinel,
            "不得装入注入源旧档内容"
        );
        assert_eq!(app.world().resource::<StreamStats>().generated, 1);
        assert_eq!(app.world().resource::<StreamStats>().loaded_from_store, 0);
        assert!(drain_chunk_entities(&mut app).is_empty());

        // 索引被移除：不得重建空索引；加载阻止并显式故障，保存也拒绝。
        let blocked_key = ChunkKey::new(2, 2, 0);
        let _ = app.world_mut().remove_resource::<UnloadedVoxelEdits>();
        assert!(!app.world().contains_resource::<UnloadedVoxelEdits>());
        let generated_before = app.world().resource::<StreamStats>().generated;
        upgrade(&mut app, body, blocked_key);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "缺索引也不得访问注入源");
        assert!(
            !app.world().contains_resource::<UnloadedVoxelEdits>(),
            "不得在运行期重建空索引"
        );
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&blocked_key));
        assert_eq!(
            app.world().resource::<StreamStats>().generated,
            generated_before
        );
        let failure = app
            .world()
            .resource::<ReadFailures>()
            .0
            .get(&(body, blocked_key))
            .expect("缺索引必须阻止加载并记录失败");
        assert!(failure.reason.contains("UnloadedVoxelEdits"));
        assert!(
            game_engine::simulation::state(app.world())
                .expect("SimulationState")
                .fault()
                .is_some(),
            "缺索引必须显式故障"
        );
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 0);
            assert_eq!(status.last_generation, None);
            assert!(status
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("UnloadedVoxelEdits")));
        }
        assert!(drain_chunk_entities(&mut app).is_empty());
        let error = save_compiled_stream(app.world_mut()).expect_err("缺索引必须阻止保存");
        assert!(error.contains("UnloadedVoxelEdits"));
        assert_eq!(disk_generation(&root), None, "缺索引保存不得落盘");
    }

    #[test]
    fn compiled_release_updates_region_index_and_reentry() {
        let temp = temp_root("region-index");
        let root = temp.0.clone();
        let key = ChunkKey::new(1, 0, 1);
        let mut app = stream_app_with_world_chunk();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 7);
        let expected = volume_export(&app, entity, key);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");
        let region_size = app.world().resource::<WorldChunkConfig>().region_size;
        let region = region_of(key, region_size);

        app.world_mut()
            .resource_mut::<PinRequests>()
            .pin(1, 1, body, key, Residency::Data);
        for _ in 0..4 {
            fixed(&mut app);
            if app.world().resource::<ResidencyTable>().reached(body, key) == Residency::Data {
                break;
            }
        }
        assert_eq!(
            app.world().resource::<ResidencyTable>().reached(body, key),
            Residency::Data
        );
        {
            let index = app.world().resource::<RegionIndex>();
            assert_eq!(index.loaded_count(body, region), 1);
            assert!(index.is_chunk_loaded(body, key));
        }
        let _ = drain_loaded(&mut app);
        let _ = drain_reached(&mut app);

        // 卸载保存失败：不得减 RegionIndex 计数、不得释放/发通知。
        app.world_mut()
            .resource_mut::<PinRequests>()
            .unpin_all(1, 1);
        for _ in 0..2 {
            fixed(&mut app);
        }
        // 仅在保存边界撤权，避免在副本状态下推进部分权威时钟。
        app.world_mut()
            .insert_resource(SimulationRole::ClientReplica);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        last(&mut app);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        {
            let index = app.world().resource::<RegionIndex>();
            assert_eq!(index.loaded_count(body, region), 1, "卸载失败不得减计数");
            assert!(index.is_chunk_loaded(body, key));
        }
        assert!(drain_unloading(&mut app).is_empty());
        assert!(will_unloads(&mut app).is_empty());
        assert!(app
            .world()
            .resource::<CompiledStreamSaveStatus>()
            .last_error
            .is_some());

        // 清除故障角色后重试成功：减计数、末块发 WorldChunkUnloading、通知 reached=None。
        let _ = app.world_mut().remove_resource::<SimulationRole>();
        last(&mut app);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(expected.as_slice())
        );
        {
            let index = app.world().resource::<RegionIndex>();
            assert_eq!(index.loaded_count(body, region), 0);
            assert!(!index.is_chunk_loaded(body, key));
        }
        assert_eq!(
            drain_unloading(&mut app),
            vec![WorldChunkUnloading { body, region }],
            "最后一块退出必须发 WorldChunkUnloading"
        );
        assert!(will_unloads(&mut app).is_empty());
        fixed(&mut app);
        assert_eq!(
            app.world().resource::<ResidencyTable>().reached(body, key),
            Residency::None,
            "释放后 ResidencyTable.reached 必须降回 None"
        );
        let reached = drain_reached(&mut app);
        assert!(reached.iter().any(|message| {
            message.body == body && message.key == key && message.level == Residency::None
        }));

        // 重入：从卸载索引恢复，RegionIndex 计数只恢复一次，reached 回到 Data。
        let _ = drain_loaded(&mut app);
        app.world_mut()
            .resource_mut::<PinRequests>()
            .pin(1, 1, body, key, Residency::Data);
        for _ in 0..4 {
            fixed(&mut app);
            if app.world().resource::<ResidencyTable>().reached(body, key) == Residency::Data {
                break;
            }
        }
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
        {
            let index = app.world().resource::<RegionIndex>();
            assert_eq!(index.loaded_count(body, region), 1, "重入只能恢复计数一次");
            assert!(index.is_chunk_loaded(body, key));
        }
        assert_eq!(
            app.world().resource::<ResidencyTable>().reached(body, key),
            Residency::Data
        );
        assert_eq!(
            drain_loaded(&mut app),
            vec![WorldChunkLoaded { body, region }]
        );
        assert!(will_unloads(&mut app).is_empty());
    }

    fn pending_app(tag: &str) -> (TempSlot, App, Entity, BodyKey, ChunkKey) {
        let temp = temp_root(tag);
        let root = temp.0.clone();
        let key = ChunkKey::new(6, 0, 0);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 3);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");
        demote(&mut app, body, key);
        (temp, app, entity, body, key)
    }

    fn assert_retained(app: &mut App, entity: Entity, body: BodyKey, key: ChunkKey) {
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(will_unloads(app).is_empty(), "失败不得发旧卸载消息");
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 0);
        assert_eq!(app.world().resource::<StreamStats>().pending_unloads, 1);
        assert!(app
            .world()
            .get_resource::<UnloadedVoxelEdits>()
            .is_none_or(UnloadedVoxelEdits::is_empty));
        assert_eq!(expected_generation(app), 0, "失败不得推进槽位代次");
        let status = app.world().resource::<CompiledStreamSaveStatus>();
        assert_eq!(status.saves, 0, "失败不得计入成功");
        assert_eq!(status.last_generation, None, "失败不得报告成功代次");
        assert!(status.last_error.is_some(), "失败必须有可见错误");
    }

    #[test]
    fn compiled_stream_failures_keep_pending_and_live_chunks() {
        // 运行时故障。
        {
            let (temp, mut app, entity, body, key) = pending_app("fault");
            let root = temp.0.clone();
            app.world_mut()
                .resource_mut::<game_engine::simulation::SimulationState>()
                .fail_host("test fault");
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            assert_eq!(disk_generation(&root), None);
        }
        // 副本角色。
        {
            let (temp, mut app, entity, body, key) = pending_app("replica");
            let root = temp.0.clone();
            app.world_mut()
                .insert_resource(SimulationRole::ClientReplica);
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            assert_eq!(disk_generation(&root), None);
        }
        // 未绑定 World。
        {
            let (temp, mut app, entity, body, key) = pending_app("unbound");
            let root = temp.0.clone();
            let _ = app.world_mut().remove_resource::<SurvivalSlotBinding>();
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            assert_eq!(disk_generation(&root), None);
        }
        // 缺少体素检查点配置。
        {
            let (temp, mut app, entity, body, key) = pending_app("missing-config");
            let root = temp.0.clone();
            let _ = app.world_mut().remove_resource::<VoxelCheckpointConfig>();
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            assert_eq!(disk_generation(&root), None);
        }
        // 缺少卸载编辑索引：不得重建空索引，阻止卸载并显式故障。
        {
            let (temp, mut app, entity, body, key) = pending_app("missing-index");
            let root = temp.0.clone();
            let _ = app.world_mut().remove_resource::<UnloadedVoxelEdits>();
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            assert!(
                !app.world().contains_resource::<UnloadedVoxelEdits>(),
                "卸载路径不得重建空索引"
            );
            assert!(
                game_engine::simulation::state(app.world())
                    .expect("SimulationState")
                    .fault()
                    .is_some(),
                "缺索引必须显式故障"
            );
            assert_eq!(disk_generation(&root), None);
        }
        // 磁盘写入失败。
        {
            let (temp, mut app, entity, body, key) = pending_app("write-failure");
            let root = temp.0.clone();
            std::fs::remove_dir_all(&root).expect("清理槽位目录");
            std::fs::write(&root, b"not a slot").expect("替换为普通文件");
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            let _ = std::fs::remove_file(&root);
        }
        // 退出自动保存失败：可见错误且不报告成功（追加 AppExit 错误）。
        {
            let (temp, mut app, entity, body, key) = pending_app("shutdown-fault");
            let root = temp.0.clone();
            app.world_mut()
                .resource_mut::<game_engine::simulation::SimulationState>()
                .fail_host("shutdown fault");
            app.world_mut().insert_resource(BackendShutdown);
            last(&mut app);
            assert_retained(&mut app, entity, body, key);
            assert!(!app.world().contains_resource::<BackendShutdown>());
            assert!(
                matches!(app.should_exit(), Some(AppExit::Error(_))),
                "退出保存失败不得报告成功"
            );
            assert_eq!(disk_generation(&root), None);
        }
    }

    #[test]
    fn failed_or_cancelled_unload_keeps_determined_slot_until_safe_commit() {
        let temp = temp_root("determined-retained");
        let root = temp.0.clone();
        let key = ChunkKey::new(16, 0, 0);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 19);
        let pair = (body, key);
        app.world_mut()
            .resource_mut::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .advance(pair, GenState::Determined)
            .expect("Unloaded -> Determined 是合法推进");
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");
        let old_epoch = app
            .world()
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .epoch(pair);

        // 保存失败：保留 pending 与活区块，已定稿槽不得被回收或结束生命周期。
        demote(&mut app, body, key);
        app.world_mut()
            .insert_resource(SimulationRole::ClientReplica);
        last(&mut app);
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&pair));
        {
            let table = app
                .world()
                .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
            assert_eq!(table.content_state(pair), GenState::Determined);
            assert!(table.slot(pair).is_some(), "失败不得删除已定稿槽");
            assert_eq!(table.work_state(pair), WorkState::Idle);
            assert!(
                !table.is_stale(pair, old_epoch),
                "未结束生命周期前槽保持有效"
            );
        }
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 0);
        assert_eq!(disk_generation(&root), None);

        // 取消卸载（提交前复活）：撤销 pending，槽与体素树保持有效。
        let _ = app.world_mut().remove_resource::<SimulationRole>();
        upgrade(&mut app, body, key);
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        {
            let table = app
                .world()
                .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
            assert_eq!(table.content_state(pair), GenState::Determined);
            assert!(table.slot(pair).is_some(), "取消卸载不得回收槽");
            let active = table.epoch(pair);
            assert!(!table.is_stale(pair, active));
        }
        last(&mut app);
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 0);
        assert_eq!(disk_generation(&root), None);

        // 真正提交成功：移交编辑、移除体素树后显式删除已定稿槽。
        demote(&mut app, body, key);
        last(&mut app);
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(!app.world().resource::<UnloadedVoxelEdits>().is_empty());
        {
            let table = app
                .world()
                .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
            assert!(table.is_empty(), "安全卸载后不得保留已定稿槽");
            assert_eq!(table.slot(pair), None);
            assert!(table.is_stale(pair, old_epoch));
        }
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 1);
        assert_eq!(disk_generation(&root), Some(1));

        // 同键重载从卸载编辑索引恢复，拿到更高票号并拒绝旧票。
        upgrade(&mut app, body, key);
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        let table = app
            .world()
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
        assert_eq!(table.content_state(pair), GenState::Determined);
        let rebuilt = table.epoch(pair);
        assert!(rebuilt > old_epoch, "同键重建必须取更高票号");
        assert!(!table.is_stale(pair, rebuilt));
        assert!(table.is_stale(pair, old_epoch), "重载后旧结果必须被拒绝");
    }

    #[test]
    fn compiled_edit_budget_rejects_transfer_and_retries_after_budget_raises() {
        let temp = temp_root("edit-budget");
        let root = temp.0.clone();
        let first_key = ChunkKey::new(14, 0, 0);
        let second_key = ChunkKey::new(15, 0, 0);
        let mut app = stream_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, first_key, 31);
        install_edit(&mut app, entity, body, second_key, 32);
        let first = volume_export(&app, entity, first_key);
        let second = volume_export(&app, entity, second_key);
        let slot = SurvivalSlot::create(&root, app.world_mut()).expect("创建槽位");
        install_compiled_stream_slot(&mut app, slot).expect("安装适配器");

        demote(&mut app, body, first_key);
        last(&mut app);
        assert_eq!(disk_generation(&root), Some(1));
        assert_eq!(
            app.world()
                .resource::<UnloadedVoxelEdits>()
                .get(body, first_key),
            Some(first.as_slice())
        );

        let total = first.len() + second.len();
        app.world_mut()
            .insert_resource(CompiledStreamEditBudget::new(total - 1));
        demote(&mut app, body, second_key);
        last(&mut app);
        assert_eq!(disk_generation(&root), Some(1), "超预算不得推进槽位代次");
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, second_key)));
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&second_key));
        {
            let edits = app.world().resource::<UnloadedVoxelEdits>();
            assert_eq!(
                edits.get(body, first_key),
                Some(first.as_slice()),
                "既有已保留编辑不得在拒绝时丢失"
            );
            assert!(edits.get(body, second_key).is_none());
            assert_eq!(edits.len(), 1);
        }
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 1);
        assert_eq!(app.world().resource::<StreamStats>().pending_unloads, 1);
        assert!(will_unloads(&mut app).is_empty());
        assert!(
            game_engine::simulation::state(app.world())
                .expect("SimulationState")
                .fault()
                .is_none(),
            "预算拒绝必须可重试而不是永久故障"
        );
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 1);
            assert_eq!(status.last_generation, Some(1));
            assert!(status
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("硬预算") && message.contains("超过")));
        }

        app.world_mut()
            .insert_resource(CompiledStreamEditBudget::new(total));
        last(&mut app);
        assert_eq!(disk_generation(&root), Some(2));
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&second_key));
        {
            let edits = app.world().resource::<UnloadedVoxelEdits>();
            assert_eq!(edits.get(body, first_key), Some(first.as_slice()));
            assert_eq!(edits.get(body, second_key), Some(second.as_slice()));
        }
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 2);
        assert_eq!(app.world().resource::<StreamStats>().pending_unloads, 0);
        assert!(will_unloads(&mut app).is_empty());
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 2);
            assert_eq!(status.last_generation, Some(2));
            assert!(status.last_error.is_none());
        }
    }

    fn memory_app() -> App {
        let mut app = stream_app();
        install_memory_stream(&mut app);
        app
    }

    fn install_dense_edit(app: &mut App, entity: Entity, body: BodyKey, key: ChunkKey, salt: u32) {
        let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
        {
            let mut interner = app.world_mut().resource_mut::<VoxelInterner>();
            tree.fill(interner.inner_mut(), salt as u8);
            for x in 0..32u32 {
                for y in 0..32u32 {
                    for z in 0..32u32 {
                        let hash = x.wrapping_mul(0x9E37_79B1)
                            ^ y.wrapping_mul(0x85EB_CA6B)
                            ^ z.wrapping_mul(0xC2B2_AE35)
                            ^ salt.wrapping_mul(0x27D4_EB2D);
                        let _ = tree.set(
                            interner.inner_mut(),
                            IVec3::new(x as i32, y as i32, z as i32),
                            (hash >> 24) as u8,
                        );
                    }
                }
            }
        }
        app.world_mut()
            .entity_mut(entity)
            .get_mut::<VoxVolume>()
            .expect("body 必须带 VoxVolume")
            .insert_chunk(key, tree);
        app.world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body), key, VoxelBox::FULL);
    }

    fn pending_memory_app() -> (App, Entity, BodyKey, ChunkKey) {
        let mut app = memory_app();
        let key = ChunkKey::new(6, 0, 0);
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 3);
        demote(&mut app, body, key);
        (app, entity, body, key)
    }

    fn assert_memory_retained(app: &mut App, entity: Entity, body: BodyKey, key: ChunkKey) {
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(will_unloads(app).is_empty(), "失败不得发旧卸载消息");
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 0);
        assert_eq!(app.world().resource::<StreamStats>().pending_unloads, 1);
        assert!(app
            .world()
            .get_resource::<UnloadedVoxelEdits>()
            .is_none_or(UnloadedVoxelEdits::is_empty));
        let status = app.world().resource::<CompiledStreamSaveStatus>();
        assert_eq!(status.saves, 0);
        assert_eq!(status.last_generation, None);
        assert!(status.last_error.is_some(), "失败必须有可见错误");
    }

    #[test]
    fn memory_stream_unloads_and_reloads_using_unloaded_edits_only() {
        let key = ChunkKey::new(7, 0, 0);
        let mut app = memory_app();
        let (entity, body) = spawn_body(&mut app);
        install_edit(&mut app, entity, body, key, 5);
        let expected = volume_export(&app, entity, key);

        demote(&mut app, body, key);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .contains_key(&(body, key)));
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
        last(&mut app);
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(expected.as_slice()),
            "内存模式卸载必须保留编辑字节"
        );
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert_eq!(app.world().resource::<StreamStats>().unloaded, 1);
        assert_eq!(app.world().resource::<StreamStats>().pending_unloads, 0);
        assert!(will_unloads(&mut app).is_empty());
        {
            let status = app.world().resource::<CompiledStreamSaveStatus>();
            assert_eq!(status.saves, 0, "内存模式不写槽位");
            assert_eq!(status.last_generation, None);
            assert!(status.last_error.is_none());
        }

        // 重载复用既有 UnloadedVoxelEdits 安装路径。
        upgrade(&mut app, body, key);
        assert!(app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_eq!(volume_export(&app, entity, key), expected);
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
        assert_eq!(app.world().resource::<StreamStats>().generated, 0);
        assert_eq!(app.world().resource::<StreamStats>().loaded_from_store, 1);

        // 内存模式显式槽位保存必须拒绝；随后正常退出卸载仍只保留在内存。
        let error = save_compiled_stream(app.world_mut()).expect_err("内存模式不得写槽位");
        assert!(error.contains("SurvivalSlot") || error.contains("宿主主动导出"));
        assert!(app
            .world()
            .resource::<CompiledStreamSaveStatus>()
            .last_error
            .is_some());
        demote(&mut app, body, key);
        app.world_mut().insert_resource(BackendShutdown);
        last(&mut app);
        assert!(!app.world().contains_resource::<BackendShutdown>());
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert!(!app
            .world()
            .get::<VoxVolume>(entity)
            .expect("body volume")
            .contains_chunk(&key));
        assert_eq!(
            app.world().resource::<UnloadedVoxelEdits>().get(body, key),
            Some(expected.as_slice())
        );
        assert!(app
            .world()
            .resource::<CompiledStreamSaveStatus>()
            .last_error
            .is_none());
    }

    #[test]
    fn memory_stream_unloads_edits_over_payload_limit_and_reloads() {
        let keys = [
            ChunkKey::new(10, 0, 0),
            ChunkKey::new(11, 0, 0),
            ChunkKey::new(12, 0, 0),
            ChunkKey::new(13, 0, 0),
        ];
        let mut app = memory_app();
        let (entity, body) = spawn_body(&mut app);
        let mut expected = Vec::new();
        let mut total_bytes = 0usize;
        for (index, &key) in keys.iter().enumerate() {
            install_dense_edit(&mut app, entity, body, key, index as u32 + 1);
            let bytes = volume_export(&app, entity, key);
            total_bytes += bytes.len();
            expected.push(bytes);
        }
        assert!(
            total_bytes > MAX_MODULE_PAYLOAD_BYTES,
            "测试编辑总量必须超过 256 KiB，实际 {total_bytes}"
        );

        for &key in &keys {
            demote(&mut app, body, key);
        }
        last(&mut app);
        assert!(app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty());
        assert_eq!(
            app.world().resource::<StreamStats>().unloaded,
            keys.len() as u64
        );
        {
            let edits = app.world().resource::<UnloadedVoxelEdits>();
            let volume = app.world().get::<VoxVolume>(entity).expect("body volume");
            for (&key, bytes) in keys.iter().zip(&expected) {
                assert!(!volume.contains_chunk(&key));
                assert_eq!(edits.get(body, key), Some(bytes.as_slice()));
            }
        }
        assert!(app
            .world()
            .resource::<CompiledStreamSaveStatus>()
            .last_error
            .is_none());

        for &key in &keys {
            upgrade(&mut app, body, key);
        }
        assert!(app.world().resource::<UnloadedVoxelEdits>().is_empty());
        let volume = app.world().get::<VoxVolume>(entity).expect("body volume");
        for (&key, bytes) in keys.iter().zip(&expected) {
            assert!(volume.contains_chunk(&key));
            assert_eq!(&volume_export(&app, entity, key), bytes);
        }
        assert_eq!(app.world().resource::<StreamStats>().generated, 0);
    }

    #[test]
    fn memory_stream_failures_keep_pending_and_live_chunks_without_losing_edits() {
        // 缺少检查点配置：保留现场；恢复配置后可重试成功且不丢编辑。
        {
            let (mut app, entity, body, key) = pending_memory_app();
            let expected = volume_export(&app, entity, key);
            let config = app
                .world_mut()
                .remove_resource::<VoxelCheckpointConfig>()
                .expect("测试装配应有 VoxelCheckpointConfig");
            last(&mut app);
            assert_memory_retained(&mut app, entity, body, key);
            app.world_mut().insert_resource(config);
            last(&mut app);
            assert!(app
                .world()
                .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
                .is_empty());
            assert!(!app
                .world()
                .get::<VoxVolume>(entity)
                .expect("body volume")
                .contains_chunk(&key));
            assert_eq!(
                app.world().resource::<UnloadedVoxelEdits>().get(body, key),
                Some(expected.as_slice())
            );
            assert!(app
                .world()
                .resource::<CompiledStreamSaveStatus>()
                .last_error
                .is_none());
        }
        // 缺少卸载编辑索引：不得重建空索引，阻止卸载并显式故障。
        {
            let (mut app, entity, body, key) = pending_memory_app();
            let _ = app.world_mut().remove_resource::<UnloadedVoxelEdits>();
            last(&mut app);
            assert_memory_retained(&mut app, entity, body, key);
            assert!(!app.world().contains_resource::<UnloadedVoxelEdits>());
            assert!(
                game_engine::simulation::state(app.world())
                    .expect("SimulationState")
                    .fault()
                    .is_some(),
                "缺索引必须显式故障"
            );
        }
        // 运行时故障。
        {
            let (mut app, entity, body, key) = pending_memory_app();
            app.world_mut()
                .resource_mut::<game_engine::simulation::SimulationState>()
                .fail_host("memory unload fault");
            last(&mut app);
            assert_memory_retained(&mut app, entity, body, key);
        }
        // 副本角色。
        {
            let (mut app, entity, body, key) = pending_memory_app();
            app.world_mut()
                .insert_resource(SimulationRole::ClientReplica);
            last(&mut app);
            assert_memory_retained(&mut app, entity, body, key);
            assert_eq!(app.world().resource::<StreamStats>().unloaded, 0);
        }
        // 只读角色。
        {
            let (mut app, entity, body, key) = pending_memory_app();
            app.world_mut()
                .insert_resource(crate::input::ReadOnlySession);
            last(&mut app);
            assert_memory_retained(&mut app, entity, body, key);
            assert_eq!(app.world().resource::<StreamStats>().unloaded, 0);
        }
        // 预采集失败（缺少 VoxelInterner）：保留 pending 与活区块。
        {
            let (mut app, entity, body, key) = pending_memory_app();
            let interner = app
                .world_mut()
                .remove_resource::<VoxelInterner>()
                .expect("测试装配应有 VoxelInterner");
            last(&mut app);
            assert_memory_retained(&mut app, entity, body, key);
            app.world_mut().insert_resource(interner);
            let expected = volume_export(&app, entity, key);
            last(&mut app);
            assert!(app
                .world()
                .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
                .is_empty());
            assert_eq!(
                app.world().resource::<UnloadedVoxelEdits>().get(body, key),
                Some(expected.as_slice())
            );
        }
    }
}
