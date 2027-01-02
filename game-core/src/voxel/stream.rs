//! 流式加载器：驻留档位变化的**数据生命周期**（装载 / 卸载 / 等待存档）
//! 与**渲染档落地**（分组实体 + 表现层缓存失效）。
//!
//! ## 职责边界
//!
//! - [Residency::Data]：把 [ResidencyChanged] 的升档请求变成「体素容器里真的
//!   有这棵树」，把降档请求变成「树被真正释放」。
//! - [Residency::Render]：在 Data 档**完成之后**真的产出该块的渲染分组实体
//!   （[VoxChunkGroupRaw]，`lod: 0`，单块单组）：先从容器取树 →
//!   [extract_raw_halo]（34³，[Neighbourhood::none] 让每块自封边，与 terrain
//!   的面邻居缺失策略一致）→ **无条件** spawn 分组实体：每个到达 Render 档的
//!   块恒有一个分组实体，全空气块的 `chunks` 里只有一份全空气 34³ 载荷
//!   （渲染出 0 个矩形）。理由：编辑后要能就地刷新，不能等重新加载。
//!   消息顺序固定：`ChunkReached{Data}` 在前，`ChunkReached{Render}` 在后。
//!
//! ## 档位语义
//!
//! - `None -> Data | Render`：入队 → 存档命中 / 真生成 / 已在容器，结算后发
//!   `ChunkReached{Data}`；目标档是 Render 时再产出分组实体并发
//!   `ChunkReached{Render}`。
//! - `Render -> Data`：销毁分组实体 + 失效四份表现层缓存（`wrapped`、
//!   `generated.own`、`generated.neighbors`、`neighbors.0`），**保留体素
//!   内容**；不发 [ChunkWillUnload]、不计 `unloaded`。
//! - `Render | Data -> None`：先销毁分组实体（若存在）、只把 `(body, key,
//!   from)` 记入 [PendingUnloads]；**不**发 [ChunkWillUnload]、**不**释放任何
//!   东西（树与实体都留在容器里）。整块内容与 `Persist` 实体**确认落盘**后
//!   才发消息并真正释放（见下）。
//! - 卸载未确认期间的升档（复活）：把该 pair 从 [PendingUnloads] 移除，树仍
//!   在容器里，走「已在容器」的快路径直接结算，不查存档、不重生成。
//! - 重复消息幂等：同一 `(body, key)` 最多一个分组实体（全空气块也有实体）；
//!   `Render` 消息只在首次产出时发一次。
//!
//! ## 每 tick 的流水线
//!
//! 0. [report_memory_pressure]：把 [VoxInterner](game_engine::voxel::VoxelInterner)
//!    的 `alive_nodes` / `capacity` 覆盖写进 [MemoryPressure]，供驻留层判断
//!    是否扣下升级（本插件只写、不读）。放在链首，同 tick 的后续系统看到最新值。
//! 1. [intake_residency_changes]：消费 [ResidencyChanged]。
//!    - 升档：先撤销同 pair 的 [PendingUnloads] 登记（复活；树还在容器里，
//!      绝不释放、绝不再发卸载消息），再 `KeyedStateTable::enqueue` + 记入
//!      [`DemandQueue`]；若块**已经在** `VoxVolume` 里且生成态是
//!      `Undetermined`（地形 Startup 已生成 / 上一轮装载留下的数据），或这是
//!      一次复活，直接结算并发 [ChunkReached]，不重生成、不查存档；
//!    - 降档（`to == None`，或 `Render -> Data`）：只有「请求还在队列里」或
//!      「块真的还在容器里」才动作，因此重复的降档消息既不二次释放也不二次计数。
//!      `to == None` 时只 `KeyedStateTable::cancel` 并把 `(pair, PendingUnload)`
//!      记进 [PendingUnloads]（不发 [ChunkWillUnload]、不释放）；同一 pair
//!      已在表里就什么都不再做（去重）。
//! 2. [release_pending_unloads]：无盘开发流式按驻留锁定复查后立即释放并发送
//!    [ChunkWillUnload]；安装 `CompiledStreamSlot` 后此步跳过，由 `Last` 的
//!    编译流式批次系统统一保存/释放。
//! 3. [advance_proposals]（`DemandQueue` 键序，每 tick 最多
//!    [VoxelStreamConfig::max_resolve_per_tick] 个，暂存积压受
//!    [VoxelStreamConfig::max_staged_chunks] 限制）：调用方选定加载源后经统一
//!    `StreamProvider` 接口查询/生成：编译流式只从 [UnloadedVoxelEdits] 取内容
//!    （成功安装并 `commit` 后才移除）；未安装适配器时查询 [ChunkPersistence]
//!    （默认 NoStore）。`Hit` 且有整块内容且版本匹配 → 装树；`Hit` 无内容
//!    （仅实体记录）→ 恢复实体并真正跑 [WorldGenerator]；已确认 `Miss` →
//!    真正跑 [WorldGenerator]；`Pending` → 留在队列，下一 tick 再问；
//!    `Corrupt` / `Failed`（损坏、读失败/超时、版本不匹配）→ 留在队列并记入
//!    [ReadFailures]，**阻止生成与覆盖**，直到显式调用 [retry_chunk_read]。
//!    暂存达到 `max_staged_chunks` 时，需要生成的请求留在队列里等容量释放
//!    （不改写加载源、不发实体消息），已加载/已驻留/读失败路径照常推进。
//! 4. [settle_chunks]：邻提案门 → 全序裁决 → realize 落体素 → 装容器 → 定稿。
//! 5. [report_queue_pressure]：把 [DemandQueue] 的真实排队数覆盖写进
//!    [QueuePressure]，供驻留层下一 tick 限制新增排队需求。
//!
//! ## 实体恢复
//!
//! 编译流式由检查点统一恢复实体，流式命中只装体素，不发旧 [ChunkEntities]。
//! 其余无盘注入路径存档命中且记录带实体时（含 `content = None` 的仅实体记录），
//! [advance_proposals] 发一条 [ChunkEntities]；仅实体记录随后仍按当前版本生成
//! 地形，实体记录不会丢。生成路径、空实体、intake 的「块已在容器」快路径不发。
//!
//! ## 持久化来源
//!
//! 编译流式适配器（[CompiledStreamSlot]）安装后走完全独立的
//! [UnloadedVoxelEdits] 索引与 `Last` 批次保存路径，不读取任何旧的流式存档源。
//! 未安装适配器时（开发无盘 / 测试注入）只查询 [ChunkPersistence] 注入点，默认
//! 是 `NoStore`（永远 `Miss`），保证流式层脱离存档也能单独运行。
//!
//! ## 依赖
//!
//! 插件假定 [GameVoxelPlugin](crate::voxel::GameVoxelPlugin) 已装配，并且
//! [ResidencyChanged] / [ChunkReached] 的消息资源存在（生产装配由
//! `ResidencyPlugin` 注册）——本插件只注册自己的 [ChunkWillUnload]。
//!
//! ## 顺序与确定性
//!
//! 队列是 [BTreeMap]：键序 = `(BodyKey, ChunkKey)` 升序，预算裁剪按同一顺序，
//! 不依赖哈希/墙钟。`KeyedStateTable` 的两条轴分工明确：调度轴（`enqueue` / `begin` /
//! `finish` / `cancel` / `reset`）由流式系统维护；内容态（`Unloaded` /
//! `Undetermined` / `Determined`）由 [advance_proposals] 与 [settle_chunks]
//! 推进。[finish_chunk] 是所有「数据已进容器」路径的统一出口，它负责把内容态
//! 定稿成 `Determined`。
//!
//! ## 两段流水线
//!
//! 生成不再「一 tick 一次到位」，而是按文档 §6/§7 分两段推进：
//!
//! 1. [advance_proposals]：只跑地形生成器 + 本块提案，把 `(基础地形树, 提案)`
//!    压进 [StagedChunks]（树**还没**进 [VoxVolume]），内容态推到 `Undetermined`；
//! 2. [settle_chunks]（下一次运行才消费，见 [StagedChunk::observed]）：26 邻提案门
//!    → 全序裁决 → `realize` 落体素 → 装容器 → [finish_chunk] 推 `Determined`。
//!
//! 暂存的树不在容器里，所以降档时**直接丢弃**（见 [demote]），不走
//! [PendingUnloads] 落盘——内容还没定稿，没有可落盘的东西（文档 §8）。
//! `VoxTree` 没有 `Drop`：每条失败/丢弃路径都必须 [release_tree]。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use game_engine::body_key::BodyKey;
use game_engine::identity::{StableEntityIndex, StableIdAllocator};
use game_engine::presentation::voxel::{extract_raw_halo, WrappedBlockCache, RAW_VOXELS};
use game_engine::presentation::RenderTransform;
use game_engine::residency::{
    ChunkReached, GameTickSet, MemoryPressure, QueuePressure, RequestGeneration, Residency,
    ResidencyChanged, ResidencyTable,
};
use game_engine::save::EntityRecord;
use game_engine::simulation::SimulationState;
use game_engine::spatial::Size;
use game_engine::streaming::voxel::{ChunkPersistence, ChunkRecord, GenState, ProposalRecord};
use game_engine::streaming::{
    bounded_ordered_map, DemandQueue, KeyedStateTable, LoadResult, PendingUnloads, PrefetchBudget,
    PrefetchDiagnostics, PrefetchLimits, ResidencyBudget, ResidencyBudgetDiagnostics,
    ResidencyBudgetLimits, StreamProvider,
};
use game_engine::voxel::{
    dec_ref_recursive, ChunkKey, Lod, MeshBlock, Neighbourhood, VoxTree, VoxVolume, VoxelBox,
    VoxelDirtySet, VoxelInterner,
};

use crate::presentation::{PresentedTransform, RenderGroupBody, VoxChunkGroupRaw};
use crate::simulation_rules::checkpoint::UnloadedVoxelEdits;
use crate::static_data::voxel::{DEFAULT_BIOME, DEFAULT_VOXEL_SIZE};
use crate::voxel::terrain::blocks::block_origin_meters;
use crate::voxel::terrain::generation::WorldGenerator;
use crate::voxel::terrain::{
    unload_chunk, TerrainConfig, TerrainGeneratedBlocks, TerrainNeighborBlocks,
};
use crate::voxel::{arbitrate, realize_chunk, FeatureError, WorldFeatureRegistry};
use crate::world::streaming::{check_legacy_save_host, SaveBlocked};
use crate::world::WorldSeed;

/// 流式加载配置。
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct VoxelStreamConfig {
    /// 每 tick 最多结算多少个排队区块（`Pending` 也占一个名额，
    /// 避免队首被存档卡住时饿死后面的块）。
    pub max_resolve_per_tick: usize,
    /// [StagedChunks] 允许滞留的最大区块数，限制生成提案的速度快于
    /// [settle_chunks] 结算时形成的积压。**不是**整体内存字节上限——只统计
    /// 已暂存块的数量，树节点与提案记录另有各自预算管理。
    ///
    /// 达到上限时只延后需要生成/暂存的请求：请求仍留在 [`DemandQueue`] 中，
    /// 不提交、不丢失，容量释放后下一 tick 继续推进；已加载、已驻留与读取
    /// 失败诊断路径不占暂存名额，仍照常处理，避免被暂存积压阻塞。
    /// 默认值与默认 [`Self::max_resolve_per_tick`]（8）的两段流水线适配：
    /// 新暂存块要到下一 tick 才能结算，故默认留出两倍预算（16）。
    pub max_staged_chunks: usize,
    /// 生成器版本（按块记录在 [ChunkRecord](game_engine::streaming::voxel::ChunkRecord) 里）。
    ///
    /// 读路径用它做运行期过滤：`Hit` 且 `content = Some` 的记录版本与这里不一致时，
    /// 旧整块内容不再可信；此时转成显式 `Failed` 阻止生成与覆盖，并保留诊断，
    /// 直到显式重试。不能静默当 `Miss` 重生成，否则会覆盖玩家编辑。
    ///
    /// 它不决定**实体**是否恢复：实体是玩家造的，与地形版本无关；`content = None`
    /// 的仅实体记录不带地形内容，版本不匹配也不阻止生成地形，实体照常恢复。
    pub generator_version: u32,
    /// 每步最多并行预取多少个唯一缺失邻块提案（硬上限）。
    ///
    /// 超出的项不丢失：`settle_chunks` 仍按原邻键序在 `gather` 时现算。
    pub max_neighbour_prefetch_items: usize,
    /// 预取结果 / [`ProposalCache`] 保留的字节预算（硬上限）。
    ///
    /// 只统计 `ProposalRecord` 的定长记录载荷（元素数 × `size_of`）；不含
    /// `Vec` 余量、`BTreeMap` 节点与分配器开销，**不是**整体驻留内存上限——
    /// 体素树、暂存块与 interner 由各自机制（如 [MemoryPressure]）管理。
    /// 超预算的结果不写入缓存，仍在 `gather` 当步按需算出并使用。
    pub max_proposal_cache_bytes: usize,
    /// [`ProposalCache`] 保留的条目总数硬上限（含零提案空条目）。
    ///
    /// 满额时缺失条目不再写入缓存，仍在 `gather` 当步按需算出并使用；
    /// 已有键的替换不增加条目数，不受此上限阻塞。
    pub max_proposal_cache_entries: usize,
    /// 统一驻留字节预算的权威确定性逻辑载荷硬上限。
    ///
    /// 只统计可确定、可复现的逻辑载荷（[`ProposalCache::payload_bytes`]、
    /// [StagedChunks] 提案记录载荷与 [UnloadedVoxelEdits] 载荷的精确和），
    /// 不含 RSS、节点池预分配或容器/分配器开销；`VoxelInterner::estimated_total_bytes`
    /// 仅写入诊断 `estimate_bytes`，不参与准入。默认 `usize::MAX` 不限制，保持既有行为。
    /// 达到上限只延后需要生成/预取的可延后新工作；已加载/已驻留/读失败/卸载取消
    /// 与已接纳暂存块结算照常推进，请求不丢失、确定性不变。
    pub max_residency_bytes: usize,
}

impl Default for VoxelStreamConfig {
    fn default() -> Self {
        Self {
            max_resolve_per_tick: 8,
            max_staged_chunks: 16,
            generator_version: 1,
            max_neighbour_prefetch_items: 64,
            max_proposal_cache_bytes: 1024 * 1024,
            max_proposal_cache_entries: 4096,
            max_residency_bytes: usize::MAX,
        }
    }
}

/// 流式加载统计（每 tick 由 [advance_proposals] / [settle_chunks] 刷新）。
#[derive(Resource, Debug, Default, Clone, PartialEq, Eq)]
pub struct StreamStats {
    /// 当前等待结算的区块数（[`DemandQueue`] 长度）。
    pub queued: usize,
    /// 其中本 tick 仍在等加载回结果（[`LoadResult::Pending`]）的数量。
    pub pending: usize,
    /// 累计从存档装树的块数。
    pub loaded_from_store: u64,
    /// 累计生成器产出的块数（进 [StagedChunks] 的那些；存档命中不算）。
    pub generated: u64,
    /// 累计把内容态推进到 `Undetermined` 的块数（[StagedChunks] 的累计入口数，
    /// 卸载后重新暂存会再计一次）。
    pub proposed: u64,
    /// 累计真正卸载的块数（重复降档消息不重复计数）。
    pub unloaded: u64,
    /// 当前待释放的待卸载块数（[PendingUnloads] 长度），
    /// 每次 [release_pending_unloads] 跑完刷新。
    pub pending_unloads: usize,
    /// 当前存活的分组实体数（[RenderGroups] 的长度），每次增删后刷新。
    pub render_groups: usize,
    /// 当前已算好提案、还没裁决进容器的块数（[StagedChunks] 长度），
    /// 每次 [advance_proposals] / [settle_chunks] 跑完刷新。
    pub staged: usize,
    /// 最近一次 `settle_chunks` 的邻块预取预算诊断（项上限 / 字节预算 / 背压）。
    pub prefetch: PrefetchDiagnostics,
    /// 当前 [ProposalCache] 保留的提案记录载荷字节（仅记录载荷，不是整体驻留内存）。
    pub proposal_cache_bytes: usize,
    /// 累计预取项上限 / 字节预算 / 缓存条目上限背压触发次数
    /// （含 `stage_chunk` 缓存保留被拒）。
    pub prefetch_backpressure_total: u64,
    /// 最近一次驻留字节预算诊断：`used_bytes` 仅含确定逻辑载荷；
    /// `estimate_bytes` 仅诊断（含节点池预分配估算，不是精确值/RSS，不参与准入）。
    pub residency: ResidencyBudgetDiagnostics,
}

/// 即将卸载一个区块的**数据**（在**落盘确认之后、释放之前**发出）。
///
/// 消息在真正释放前才发。**注意**：同一个系统里紧接着就做释放，所以后续系统读到
/// 这条消息时体素树已经从容器里拿走了——它只是一条「这个块的数据要没了」的通知，
/// 不要把容器内容当作仍可读。`WorldChunkPlugin` 的实体销毁只按 `ChunkAnchor` 走，
/// 不读体素。
///
/// 只有 `to == None` 的降档才发这个信息：`Render -> Data` 只是渲染档清理，
/// 不属于本轮数据生命周期的卸载。
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkWillUnload {
    /// 所属体素容器（body）。
    pub body: BodyKey,
    /// 要被卸载的区块。
    pub key: ChunkKey,
    /// 卸载前的驻留档位。
    pub from: Residency,
    /// 卸载后的驻留档位（恒为 [Residency::None]）。
    pub to: Residency,
}

/// 存档命中装块成功后要恢复的实体记录。
///
/// 由 [resolve_chunks] 在 `Hit(record)` 且 `record.entities` 非空、整块内容
/// `install_chunk` 成功之后发出；生成路径与空实体不发。消费方是
/// `WorldChunkPlugin` 的 Lifecycle 阶段（同一 tick，Streaming 之后）。
#[derive(Message, Clone, Debug, PartialEq, Eq)]
pub struct ChunkEntities {
    /// 所属体素容器（body）。
    pub body: BodyKey,
    /// 实体记录归属的区块。
    pub key: ChunkKey,
    /// 该块的实体记录，保持存档顺序（消费方自行按稳定 ID 排序）。
    pub entities: Vec<EntityRecord>,
}

/// 一次区块读取的显式失败诊断（读取失败 / 超时 / 损坏 / 版本不匹配）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadFailure {
    /// 失败涉及的 region 文件（版本不匹配等没有具体路径时为空）。
    pub path: PathBuf,
    /// 人类可读原因。
    pub reason: String,
}

/// 已被阻止生成/覆盖的区块：`(body, key) -> 失败诊断`。
///
/// 这些区块仍留在 [`DemandQueue`] 里等待显式重试，但不会反复查存档、不会生成，
/// 也不会覆盖存档。调用 [retry_chunk_read] 清除后下一 tick 才会重新查询。
#[derive(Resource, Debug, Default)]
pub struct ReadFailures(pub BTreeMap<(BodyKey, ChunkKey), ReadFailure>);

/// 显式重试一个因读取失败被阻止的区块：清除流式层失败缓存，下一 tick 会重新
/// 发起查询/安装。
///
/// 返回是否确实清掉了失败记录。
pub fn retry_chunk_read(world: &mut World, body: BodyKey, key: ChunkKey) -> bool {
    let pair = (body, key);
    world
        .get_resource_mut::<ReadFailures>()
        .is_some_and(|mut failures| failures.0.remove(&pair).is_some())
}

/// 一条待卸载登记的业务元数据。
///
/// 编译流式适配器安装时由 `Last` 的批次保存/释放处理；未安装时由
/// [release_pending_unloads] 在按驻留锁定复查后释放。队列本体是
/// [`game_engine::streaming::PendingUnloads`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingUnload {
    /// 卸载前的驻留档位（释放时原样带进 [ChunkWillUnload]）。
    pub from: Residency,
    /// 降档到 None 时保留的请求代次（释放时带回 [ChunkReached]）。
    pub generation: RequestGeneration,
}

/// 排队中的流式加载目标：档位与派发时保留的请求代次。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WantedChunk {
    /// 目标档位。
    pub level: Residency,
    /// 任务派发时保留的请求代次。
    pub generation: RequestGeneration,
}

/// 已到达 [Residency::Render] 的块 -> 分组实体。
///
/// **每个到达 Render 档的块恒有一个分组实体**，全空气块也不例外：它的
/// `chunks` 里只有一份全空气 34³ 载荷（渲染出 0 个矩形）。这样编辑后可以就地
/// 刷新 `VoxChunkGroupRaw`，不必等块被卸载重载——否则「空块里放第一块方块」
/// 要等下一次驻留变化才可见。
///
/// 键存在即代表该块**已经到达** Render 档，重复的 Render 请求可以直接忽略，
/// 不必重复提取 34³ halo。`StreamStats::render_groups` 统计的就是这里的长度。
#[derive(Resource, Debug, Default)]
pub struct RenderGroups(pub BTreeMap<(BodyKey, ChunkKey), Entity>);

/// 已算好提案、尚未裁决进容器的区块：基础地形树 + 本块提案。
///
/// 由 [advance_proposals] 写入，由 [settle_chunks] 取走并裁决。树在这里**还没**
/// 进 [VoxVolume]，所以降档时直接丢弃（见 [demote]），不进 [PendingUnloads]、
/// 也不落盘——内容还没定稿（文档 §8）。
#[derive(Resource, Debug, Default)]
pub struct StagedChunks(pub BTreeMap<(BodyKey, ChunkKey), StagedChunk>);

/// 一个已暂存、待裁决的区块。
pub struct StagedChunk {
    /// 基础地形树（生成器产出，feature 还没写进来），尚未进 [VoxVolume]。
    pub tree: VoxTree<u8>,
    /// 已盖章、已排序的本块提案（[WorldFeatureRegistry::propose_chunk] 的结果）。
    pub proposals: Vec<ProposalRecord>,
    /// [settle_chunks] 是否已经「看见」过这个暂存块。第一次看见只置位、不裁决，
    /// 下一次运行才真正结算：同一条 chain 里 advance 在前、settle 在后，若没有
    /// 这一步，本 tick 刚暂存的块会被同 tick 立刻结算，`Undetermined` 这个中间态
    /// 就永远观察不到，降档/取消也就没有可取消的窗口。
    pub observed: bool,
}

impl std::fmt::Debug for StagedChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StagedChunk")
            .field("proposals", &self.proposals.len())
            .field("observed", &self.observed)
            .finish_non_exhaustive()
    }
}

/// 提案缓存：邻居门的输入。纯函数、可随时补算。
///
/// 键是 `(body, chunk)`，值是 [WorldFeatureRegistry::propose_chunk] 为该块产出的
/// 提案（已按 `(feature_type, seq)` 排序，可直接当 union 的稳定顺序用）。
/// [advance_proposals] 写自己的块，[settle_chunks] 现算 26 邻并补齐；降档与真正
/// 卸载时清掉对应键。保留同时受 [VoxelStreamConfig::max_proposal_cache_bytes]
/// 与 [VoxelStreamConfig::max_proposal_cache_entries] 约束（后者也统计零提案空条目）。
/// 所有写入与清除都走本类型方法，保持载荷字节计数与条目数一致。
#[derive(Resource, Debug, Default)]
pub struct ProposalCache(BTreeMap<(BodyKey, ChunkKey), Vec<ProposalRecord>>, usize);

impl ProposalCache {
    /// 当前保留的条目总数（含零提案空条目）。
    fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否已有该键的缓存条目。
    fn contains_key(&self, pair: &(BodyKey, ChunkKey)) -> bool {
        self.0.contains_key(pair)
    }

    /// 读取该键的缓存提案。
    fn get(&self, pair: &(BodyKey, ChunkKey)) -> Option<&Vec<ProposalRecord>> {
        self.0.get(pair)
    }

    /// 是否还能容纳该键：已有键替换不增加条目数，缺失键受条目硬上限约束。
    fn has_capacity_for(&self, pair: &(BodyKey, ChunkKey), max_entries: usize) -> bool {
        self.contains_key(pair) || self.len() < max_entries
    }

    /// 当前保留的记录载荷字节（随写入/清除精确维护，不扫描全表）。
    fn payload_bytes(&self) -> usize {
        self.1
    }

    /// 写入/替换条目，并同步维护载荷字节计数。
    fn insert(&mut self, pair: (BodyKey, ChunkKey), records: Vec<ProposalRecord>) {
        let bytes = proposal_payload_bytes(&records);
        if let Some(old) = self.0.insert(pair, records) {
            self.1 = self
                .1
                .saturating_sub(proposal_payload_bytes(&old))
                .saturating_add(bytes);
        } else {
            self.1 = self.1.saturating_add(bytes);
        }
    }

    /// 清除条目，并同步维护载荷字节计数。
    fn remove(&mut self, pair: &(BodyKey, ChunkKey)) -> Option<Vec<ProposalRecord>> {
        let removed = self.0.remove(pair)?;
        self.1 = self.1.saturating_sub(proposal_payload_bytes(&removed));
        Some(removed)
    }
}

/// `ProposalRecord` 是 `Copy` 定长记录（无 `String` / `Vec` 动态字段），每条载荷
/// 恒为 `size_of::<ProposalRecord>()`；只把记录载荷计入预算，不虚报容器/分配器上限。
const PROPOSAL_RECORD_BYTES: usize = std::mem::size_of::<ProposalRecord>();

/// 一组提案的记录载荷字节（饱和累加，诊断与预算共用）。
fn proposal_payload_bytes(records: &[ProposalRecord]) -> usize {
    records.len().saturating_mul(PROPOSAL_RECORD_BYTES)
}

/// Data 档流式加载插件。
pub struct VoxelStreamPlugin;

impl Plugin for VoxelStreamPlugin {
    fn build(&self, app: &mut App) {
        assert!(
            app.is_plugin_added::<super::GameVoxelPlugin>(),
            "VoxelStreamPlugin 依赖 GameVoxelPlugin"
        );

        app.init_resource::<VoxelStreamConfig>()
            .init_resource::<StreamStats>()
            .init_resource::<ResidencyBudget>();
        // 首个诊断快照可能早于 FixedUpdate，装配时就同步配置。
        let limit = app
            .world()
            .resource::<VoxelStreamConfig>()
            .max_residency_bytes;
        let mut budget = app.world_mut().resource_mut::<ResidencyBudget>();
        budget.set_limits(ResidencyBudgetLimits::new(limit));
        let initial = budget.diagnostics();
        app.world_mut().resource_mut::<StreamStats>().residency = initial;
        app.init_resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .init_resource::<ChunkPersistence>()
            .init_resource::<DemandQueue<(BodyKey, ChunkKey), WantedChunk>>()
            .init_resource::<ReadFailures>()
            .init_resource::<WrappedBlockCache>()
            .init_resource::<TerrainGeneratedBlocks>()
            .init_resource::<TerrainNeighborBlocks>()
            .init_resource::<RenderGroups>()
            .init_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .init_resource::<StagedChunks>()
            .init_resource::<ProposalCache>()
            .init_resource::<MemoryPressure>()
            .init_resource::<QueuePressure>()
            .add_message::<ChunkWillUnload>()
            .add_message::<ChunkEntities>()
            .add_systems(
                FixedUpdate,
                (
                    report_memory_pressure,
                    intake_residency_changes,
                    release_pending_unloads,
                    advance_proposals,
                    settle_chunks,
                    report_queue_pressure,
                )
                    .chain()
                    .in_set(GameTickSet::Streaming),
            );
    }
}

/// 暂存侧资源的打包。
///
/// Bevy 0.19 的系统参数上限是 16 个，[advance_proposals] / [settle_chunks] 需要的
/// 资源超过这个数，所以把总是成对出现的 [StagedChunks] / [ProposalCache] 折成
/// 一个参数；[VoxelDirtySet] 也随包带上，避免再多占一个参数位。
#[derive(SystemParam)]
pub struct Staging<'w> {
    /// 已生成、待裁决的块。
    pub staged: ResMut<'w, StagedChunks>,
    /// 提案缓存（邻居门的输入）。
    pub cache: ResMut<'w, ProposalCache>,
    /// 编辑标记：存档命中装块成功后要把该块记成已编辑。
    pub dirty: Option<ResMut<'w, VoxelDirtySet>>,
}

/// 世界侧的只读输入：种子、地形配置、feature 注册表。
///
/// 三者都是可选的：缺 [WorldSeed] 时生成路径报错并放弃请求；缺 [TerrainConfig]
/// 用 [DEFAULT_BIOME]；缺 [WorldFeatureRegistry] 表示「世界里没有物体」，提案恒为
/// 空——这也是本轮不注册任何具体 feature 的装配方式。
#[derive(SystemParam)]
pub struct WorldInputs<'w> {
    pub tables: Option<Res<'w, crate::static_data::ObjectTables>>,
    /// 世界种子（区块内容与提案都从它派生）。
    pub seed: Option<Res<'w, WorldSeed>>,
    /// 地形配置（只有 `biome` 参与生成）。
    pub terrain: Option<Res<'w, TerrainConfig>>,
    /// 物体注册表；缺失 = 没有物体 = 提案为空、`realize` 跳过。
    pub registry: Option<Res<'w, WorldFeatureRegistry>>,
}

/// 流式系统共用的写侧资源包。
///
/// [intake_residency_changes] / [advance_proposals] / [settle_chunks] 需要的写侧
/// 资源高度重叠，逐个当参数会撞上 Bevy 16 参数上限；折成一个 [SystemParam]
/// 后每个系统只剩输入 + 这个包，[demote] / [stage_chunk] / [finish_chunk]
/// 也统一收 &mut StreamWriters，不再各自铺一长串 &mut 参数。
#[derive(SystemParam)]
pub struct StreamWriters<'w, 's> {
    /// 命令缓冲（spawn/despawn 分组实体）。
    pub commands: Commands<'w, 's>,
    /// 生成调度表。
    pub gen: ResMut<'w, KeyedStateTable<(BodyKey, ChunkKey), GenState>>,
    /// 排队中的目标档位与派发票号。
    pub wanted: ResMut<'w, DemandQueue<(BodyKey, ChunkKey), WantedChunk>>,
    /// 读取失败、阻止生成与覆盖的区块诊断。
    pub failures: ResMut<'w, ReadFailures>,
    /// 等待落盘确认的卸载登记。
    pub pending: ResMut<'w, PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>,
    /// 稳定实体索引（headless 下缺失）。
    pub index: Option<ResMut<'w, StableEntityIndex>>,
    /// 稳定 ID 分配器（headless 下缺失）。
    pub allocator: Option<ResMut<'w, StableIdAllocator>>,
    /// 各 body 的体素容器。
    pub volumes: Query<'w, 's, &'static mut VoxVolume>,
    /// 体素节点池。
    pub interner: ResMut<'w, VoxelInterner>,
    /// 表现层包裹块缓存。
    pub wrapped: ResMut<'w, WrappedBlockCache>,
    /// 生成过的块缓存。
    pub generated: ResMut<'w, TerrainGeneratedBlocks>,
    /// 邻块缓存。
    pub neighbors: ResMut<'w, TerrainNeighborBlocks>,
    /// 分组实体索引。
    pub groups: ResMut<'w, RenderGroups>,
    /// 暂存区与提案缓存。
    pub staging: Staging<'w>,
    /// 统计计数。
    pub stats: ResMut<'w, StreamStats>,
    /// 统一驻留字节预算（准入 + 统计）。
    pub residency: ResMut<'w, ResidencyBudget>,
    /// 到达消息出口。
    pub reached: MessageWriter<'w, ChunkReached>,
}

/// 暂存块提案的记录载荷总和（暂存数量受 `max_staged_chunks` 约束，非全表扫描）。
fn staged_proposal_payload_bytes(staging: &Staging<'_>) -> usize {
    staging.staged.0.values().fold(0usize, |total, chunk| {
        total.saturating_add(proposal_payload_bytes(&chunk.proposals))
    })
}

/// 同步权威确定性逻辑载荷与仅诊断估算字节。
///
/// 不遍历已卸载编辑或提案缓存等大表：它们各自维护 O(1) 字节计数；只在达到
/// 上限时抑制可延后新工作，不改变已加载数据或确定性。
fn sync_residency_budget(
    residency: &mut ResidencyBudget,
    staging: &Staging<'_>,
    interner: &VoxelInterner,
    edits: Option<&UnloadedVoxelEdits>,
    max_bytes: usize,
) {
    let used = staging
        .cache
        .payload_bytes()
        .saturating_add(staged_proposal_payload_bytes(staging))
        .saturating_add(edits.map_or(0, UnloadedVoxelEdits::payload_bytes));
    residency.set_limits(ResidencyBudgetLimits::new(max_bytes));
    residency.observe(used, interner.estimated_total_bytes());
}

/// 生成路径准入结果：只在真正需要生成时决定延后原因并保留请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenerateGate {
    Allowed,
    StagedCap,
    ResidencyBudget,
}

fn defer_for_gate(gate: GenerateGate) -> Resolution {
    match gate {
        GenerateGate::ResidencyBudget => Resolution::DeferredResidency,
        GenerateGate::Allowed | GenerateGate::StagedCap => Resolution::DeferredStaged,
    }
}

/// 系统 0：把体素节点池的已用 / 容量写进 [MemoryPressure]。
///
/// 覆盖写（不是累加）：每 tick 都是一份完整快照。驻留层的 `Resolve` 在
/// 上一 tick 就会读到它（`GameTickSet::Residency` 排在 `Streaming` 之前），
/// 本 tick 的值留给下一 tick 用；放在链首是为了让同 tick 后续系统也看到最新值。
pub fn report_memory_pressure(interner: Res<VoxelInterner>, mut pressure: ResMut<MemoryPressure>) {
    *pressure = MemoryPressure::new(interner.inner().alive_nodes(), interner.capacity());
}

/// 把 [DemandQueue] 的真实排队数写进 [QueuePressure]（驻留层下一 tick 只读）。
///
/// 放在 Streaming 链尾，汇总本 tick 入队 / 结算 / 降档后的真实队列长度；
/// 覆盖写而不是累加。只用于驻留层的新增需求准入，不截断已经排队的请求。
pub fn report_queue_pressure(
    wanted: Res<DemandQueue<(BodyKey, ChunkKey), WantedChunk>>,
    mut pressure: ResMut<QueuePressure>,
) {
    *pressure = QueuePressure::new(wanted.len());
}

/// 系统 1：把 [ResidencyChanged] 折成队列状态、渲染分组与真正的卸载。
///
/// 从消息携带的派发票号保留到结算/卸载，不在完成时反查最新代次；
/// 若消息已过期（与驻留表当前代次不一致）直接拒绝，不补发新票。
pub fn intake_residency_changes(
    mut changes: MessageReader<ResidencyChanged>,
    table: Option<Res<ResidencyTable>>,
    mut io: StreamWriters,
) {
    for change in changes.read() {
        let ResidencyChanged {
            body,
            key,
            from,
            to,
            generation,
        } = *change;
        let pair = (body, key);
        if let Some(table) = table.as_deref() {
            let current = table.partition_generation(body, key);
            if generation.is_none() || generation != current {
                debug!(
                    "stream: 忽略过期的 ResidencyChanged({body:?}, {key:?})：消息代次 {generation:?} != 当前 {current:?}"
                );
                continue;
            }
        }

        // 降档：`to == None` 是真卸载；`Render -> Data` 只是渲染档清理
        //（体素内容保留）。两者都交给 demote，由它按 from/to 分流。
        if to == Residency::None || (from == Residency::Render && to != Residency::Render) {
            demote(&mut io, pair, from, to, generation);
            continue;
        }

        // 复活：上一轮降档还挂在 [PendingUnloads]（写盘未确认）。树还在容器里，
        // 直接撤销登记即可——绝不能释放，也不能再发 ChunkWillUnload。
        // 这一步必须早于下面的 Render 幂等检查，否则一次「Render -> None 未确认
        // 就重新升 Render」的请求会被当成重复 Render 丢掉。
        let revived = io.pending.cancel(&pair);
        let refreshed = from == to;

        // 幂等：该块已经到过 Render（恒有分组实体）时，重复的 Render 请求
        // 不再入队、不再发第二条 Render 消息；同目标刷新仍需补发新票号。
        if to == Residency::Render && io.groups.0.contains_key(&pair) && !refreshed {
            continue;
        }

        // 升档：入队（已存在的 Err 不是错误——同一块重复请求是常态），
        // 再用「Wanted 是否新插入」判定这是不是一次新请求，避免重复发
        // ChunkReached。同键已有在途任务时直接换新目标与票号。
        if let Err(error) = io.gen.enqueue(pair) {
            debug!("stream: enqueue({body:?}, {key:?}) 被拒绝：{error:?}");
        }
        let is_new = io
            .wanted
            .insert(
                pair,
                WantedChunk {
                    level: to,
                    generation,
                },
            )
            .is_none();
        if !is_new {
            continue;
        }

        let Some(entity) = body_entity(io.index.as_deref(), body) else {
            continue;
        };
        let Ok(volume) = io.volumes.get(entity) else {
            continue;
        };
        // 快路径条件：树在容器里，且生成态是 Undetermined（地形 Startup /
        // 上一轮装载留下的数据）、这是一次复活（demote 已把 work 置为
        // Cancelled，内容态可能是任意值；树就在容器里，不该再查存档/重生成），
        // 或同目标刷新需要按新票号补发到达消息。
        if !volume.contains_chunk(&key)
            || (io.gen.content_state(pair) != GenState::Undetermined && !revived && !refreshed)
        {
            continue;
        }

        // 数据已在容器里：直接结算，不重生成、不查存档。
        // 快路径同样走 finish_chunk，Render 档才会拿到分组实体。
        let raw = extract_block_raw(volume, &io.interner, key, to);
        finish_chunk(&mut io, pair, to, raw, generation, refreshed);
    }

    io.stats.staged = io.staging.staged.0.len();
}

/// 系统 4：把排队块推进到「未确定」——生成基础地形 + 本块提案，暂存起来。
///
/// 这一段**不**进容器、不发 [ChunkReached]、也不给 `wanted` 出队：块只是从
/// 「什么都没有」变成「地形有了、提案盖章了」，内容态推进到
/// [GenState::Undetermined]，真正的定稿留给下一次运行的 [settle_chunks]。
///
/// 存档命中且带整块内容的记录仍然一步到位（装块 → [finish_chunk] →
/// `Determined`）：磁盘上的内容本来就是定稿，不必再走提案环。
#[allow(clippy::too_many_arguments)] // Bevy 系统参数由调度器注入。
pub fn advance_proposals(
    config: Res<VoxelStreamConfig>,
    compiled: Option<Res<CompiledStreamSlot>>,
    mut persistence: ResMut<ChunkPersistence>,
    mut unloaded_edits: Option<ResMut<UnloadedVoxelEdits>>,
    mut simulation: Option<ResMut<SimulationState>>,
    mut compiled_status: Option<ResMut<CompiledStreamSaveStatus>>,
    world: WorldInputs,
    mut entities_out: MessageWriter<ChunkEntities>,
    mut io: StreamWriters,
) {
    let budget = config.max_resolve_per_tick;
    // 跳过已经暂存的块：它们的树与提案已在 [StagedChunks] 里，再生成一次只会
    // 白烧一棵树、还会把 `observed` 重置成 false（`wanted` 要到 settle 才出队，
    // 不跳过就永远结算不了）。读取失败的块也跳过：保留诊断，等显式重试。
    let keys = io.wanted.select_ready(budget, |pair, _| {
        !io.staging.staged.0.contains_key(pair) && !io.failures.0.contains_key(pair)
    });
    let mut pending_count = 0usize;

    // 正式适配器安装后只使用 UnloadedVoxelEdits；索引缺失是显式故障门控，
    // 绝不回退到注入源。未安装适配器（开发无盘 / 测试注入）才使用注入源。
    let compiled_active = compiled.is_some();
    if compiled_active && unloaded_edits.is_none() && !keys.is_empty() {
        let message = compiled::missing_index_message("加载");
        error!("stream: {message}");
        if let Some(status) = compiled_status.as_deref_mut() {
            status.last_error = Some(message.clone());
        }
        if let Some(state) = simulation.as_deref_mut() {
            state.fail_host(message);
        }
    }
    for (pair, wanted) in keys {
        let level = wanted.level;
        sync_residency_budget(
            &mut io.residency,
            &io.staging,
            &io.interner,
            unloaded_edits.as_deref(),
            config.max_residency_bytes,
        );
        // 暂存满额或驻留预算达到上限时，仍允许解析已驻留 / 已加载 / 读失败等
        // 不占可延后新名额的路径；只有真正需要生成的请求延后并留在队列里。
        let gate = if io.staging.staged.0.len() >= config.max_staged_chunks {
            GenerateGate::StagedCap
        } else if !io.residency.can_admit() {
            GenerateGate::ResidencyBudget
        } else {
            GenerateGate::Allowed
        };
        let resolution = {
            let mut source = if compiled_active {
                VoxelSource::Compiled {
                    edits: unloaded_edits.as_deref_mut(),
                    generator_version: config.generator_version,
                }
            } else {
                VoxelSource::Injected {
                    persistence: &mut persistence,
                    generator_version: config.generator_version,
                }
            };
            resolve_request(
                &mut io,
                pair,
                level,
                &mut source,
                Some(&mut entities_out),
                gate,
            )
        };
        match resolution {
            Resolution::Pending => pending_count += 1,
            Resolution::DeferredStaged => {}
            Resolution::DeferredResidency => io.residency.note_deferred(),
            Resolution::Drop => drop_request(&mut io.gen, &mut io.wanted, pair),
            Resolution::Generate => {
                io.residency.note_admitted();
                stage_chunk(
                    &mut io,
                    pair,
                    &world,
                    config.max_proposal_cache_bytes,
                    config.max_proposal_cache_entries,
                );
            }
            Resolution::Resident(raw) => {
                finish_chunk(&mut io, pair, level, raw, wanted.generation, false)
            }
            Resolution::Loaded(raw) => {
                finish_chunk(&mut io, pair, level, raw, wanted.generation, false);
                io.stats.loaded_from_store += 1;
            }
            Resolution::Blocked { path, reason } => {
                let key = pair.1;
                if path.as_os_str().is_empty() {
                    error!(
                        "stream: 区块 {key:?} 存档读取失败（阻止生成与覆盖，需显式重试）：{reason}"
                    );
                } else {
                    error!(
                        "stream: 区块 {key:?} 存档读取失败（{}，阻止生成与覆盖，需显式重试）：{reason}",
                        path.display()
                    );
                }
                io.failures.0.insert(pair, ReadFailure { path, reason });
            }
        }
    }

    sync_residency_budget(
        &mut io.residency,
        &io.staging,
        &io.interner,
        unloaded_edits.as_deref(),
        config.max_residency_bytes,
    );
    io.stats.queued = io.wanted.len();
    io.stats.pending = pending_count;
    io.stats.staged = io.staging.staged.0.len();
    io.stats.proposal_cache_bytes = io.staging.cache.payload_bytes();
    io.stats.residency = io.residency.diagnostics();
}

// 只在调用方修改队列。已驻留的块只补发完成消息，不计入存档命中。
enum Resolution {
    Pending,
    /// 需要生成但暂存已达到上限：请求留在队列里，容量释放后重试。
    DeferredStaged,
    /// 需要生成但驻留字节预算达到上限：请求留在队列里，预算恢复后重试。
    DeferredResidency,
    Drop,
    Generate,
    Resident(Option<Vec<u8>>),
    Loaded(Option<Vec<u8>>),
    Blocked {
        path: PathBuf,
        reason: String,
    },
}

/// 调用方选定加载源后，`resolve_request` 只经这个统一接口读取。
enum VoxelSource<'a> {
    /// 正式适配器：只读卸载编辑索引；索引缺失保留显式失败门控。
    Compiled {
        edits: Option<&'a mut UnloadedVoxelEdits>,
        generator_version: u32,
    },
    /// 开发无盘 / 测试注入的纯内存读取源。
    Injected {
        persistence: &'a mut ChunkPersistence,
        generator_version: u32,
    },
}

impl StreamProvider<(BodyKey, ChunkKey)> for VoxelSource<'_> {
    type Output = ChunkRecord;

    fn load(&self, (body, key): (BodyKey, ChunkKey)) -> LoadResult<ChunkRecord> {
        match self {
            Self::Compiled { edits: None, .. } => LoadResult::Failed {
                path: PathBuf::new(),
                reason: compiled::missing_index_message("加载"),
            },
            Self::Compiled {
                edits: Some(edits),
                generator_version,
            } => match edits.get(body, key) {
                None => LoadResult::Miss,
                Some(bytes) => LoadResult::Hit(ChunkRecord {
                    generator_version: *generator_version,
                    content: Some(bytes.to_vec()),
                    proposals: Vec::new(),
                    entities: Vec::new(),
                }),
            },
            Self::Injected {
                persistence,
                generator_version,
            } => filter_store_version(persistence.load((body, key)), key, *generator_version),
        }
    }

    fn commit(&mut self, (body, key): (BodyKey, ChunkKey)) {
        match self {
            Self::Compiled {
                edits: Some(edits), ..
            } => {
                let _ = edits.take(body, key);
            }
            Self::Compiled { edits: None, .. } => {}
            Self::Injected { persistence, .. } => persistence.commit((body, key)),
        }
    }
}

/// 有整块内容的记录版本不符时转成显式失败，阻止生成/覆盖并保留诊断。
///
/// `content = None` 的仅实体记录没有可被覆盖的旧地形内容，不受版本过滤影响；
/// 否则会把实体记录一起丢掉。真正不存在的记录（`Miss`）仍走生成。
fn filter_store_version(
    result: LoadResult<ChunkRecord>,
    key: ChunkKey,
    generator_version: u32,
) -> LoadResult<ChunkRecord> {
    match result {
        LoadResult::Hit(record)
            if record.content.is_some() && record.generator_version != generator_version =>
        {
            LoadResult::Failed {
                path: PathBuf::new(),
                reason: format!(
                    "chunk {key:?} generator version mismatch: saved {}, current {} (blocked to avoid overwriting saved content)",
                    record.generator_version, generator_version
                ),
            }
        }
        other => other,
    }
}

fn resolve_request(
    io: &mut StreamWriters,
    pair: (BodyKey, ChunkKey),
    level: Residency,
    provider: &mut impl StreamProvider<(BodyKey, ChunkKey), Output = ChunkRecord>,
    entities_out: Option<&mut MessageWriter<ChunkEntities>>,
    gate: GenerateGate,
) -> Resolution {
    let (body, key) = pair;

    let Some(entity) = body_entity(io.index.as_deref(), body) else {
        // body 没有实体就没有容器：这条请求永远无法完成，记错并出队。
        error!("stream: body {body:?} 找不到实体，放弃区块 {key:?}");
        return Resolution::Drop;
    };
    let Ok(mut volume) = io.volumes.get_mut(entity) else {
        error!("stream: 实体 {entity:?} 没有 VoxVolume，放弃区块 {key:?}");
        return Resolution::Drop;
    };

    if volume.contains_chunk(&key) {
        return Resolution::Resident(extract_block_raw(&volume, &io.interner, key, level));
    }
    let record = match provider.load(pair) {
        LoadResult::Pending => return Resolution::Pending,
        LoadResult::Miss if gate != GenerateGate::Allowed => return defer_for_gate(gate),
        LoadResult::Miss => return Resolution::Generate,
        LoadResult::Corrupt { path, reason } | LoadResult::Failed { path, reason } => {
            return Resolution::Blocked { path, reason };
        }
        LoadResult::Hit(record) => record,
    };
    let Some(bytes) = record.content else {
        // 仅实体记录也走生成并占暂存名额：延后时不能先提交或发实体消息，
        // 否则容量释放前降档/重试会丢记录或重复恢复实体。
        if gate != GenerateGate::Allowed {
            return defer_for_gate(gate);
        }
        provider.commit(pair);
        // 仅实体记录（content = None）：地形按当前生成器生成，但实体记录必须恢复，
        // 不能在进生成路径时静默丢掉。
        if let Some(entities_out) = entities_out.filter(|_| !record.entities.is_empty()) {
            entities_out.write(ChunkEntities {
                body,
                key,
                entities: record.entities,
            });
        }
        return Resolution::Generate;
    };
    let old =
        match game_engine::save::install_chunk(&mut volume, key, &bytes, io.interner.inner_mut()) {
            Ok(old) => old,
            Err(error) => {
                return Resolution::Blocked {
                    path: PathBuf::new(),
                    reason: format!("区块 {key:?} 存档内容安装失败：{error}"),
                };
            }
        };
    release_tree(&mut io.interner, old);
    provider.commit(pair);
    // 磁盘/卸载索引内容就是权威编辑结果：标成已编辑，下一次卸载
    // 必须继续写 content，不能当未编辑块删成墓碑。
    if let Some(dirty) = io.staging.dirty.as_mut() {
        dirty.mark_edited_for(Some(body), key, VoxelBox::FULL);
    }
    let entities = record.entities;
    if let Some(entities_out) = entities_out.filter(|_| !entities.is_empty()) {
        entities_out.write(ChunkEntities {
            body,
            key,
            entities,
        });
    }
    Resolution::Loaded(extract_block_raw(&volume, &io.interner, key, level))
}

/// 26 邻偏移，按邻键 `(x, y, z)` 升序排好。
///
/// 顺序与旧的「三轴 -1..=1 生成后 `sort()`」逐项一致（见测试
/// [`neighbour_offsets_match_the_sorted_vec`]）：[ChunkKey] 的 `Ord` 就是逐个
/// 比较 `x`、`y`、`z`，而三轴循环的生成顺序本来也是这个字典序，排序只是空转。
/// 常量数组省掉每块一次的 `Vec` 分配与排序。
const NEIGHBOUR_OFFSETS: [IVec3; 26] = [
    IVec3::new(-1, -1, -1),
    IVec3::new(-1, -1, 0),
    IVec3::new(-1, -1, 1),
    IVec3::new(-1, 0, -1),
    IVec3::new(-1, 0, 0),
    IVec3::new(-1, 0, 1),
    IVec3::new(-1, 1, -1),
    IVec3::new(-1, 1, 0),
    IVec3::new(-1, 1, 1),
    IVec3::new(0, -1, -1),
    IVec3::new(0, -1, 0),
    IVec3::new(0, -1, 1),
    IVec3::new(0, 0, -1),
    IVec3::new(0, 0, 1),
    IVec3::new(0, 1, -1),
    IVec3::new(0, 1, 0),
    IVec3::new(0, 1, 1),
    IVec3::new(1, -1, -1),
    IVec3::new(1, -1, 0),
    IVec3::new(1, -1, 1),
    IVec3::new(1, 0, -1),
    IVec3::new(1, 0, 0),
    IVec3::new(1, 0, 1),
    IVec3::new(1, 1, -1),
    IVec3::new(1, 1, 0),
    IVec3::new(1, 1, 1),
];

/// 单块结算的失败原因。
///
/// 每个变体对应旧实现里一条「放弃这个块」的分支；[`Display`](std::fmt::Display)
/// 逐字复现旧实现 `error!` 打的那句话（含 `stream:` 前缀），所以统一的失败出口
/// 只要 `error!("{error}")` 一次，日志内容与原来一致。
#[derive(Debug)]
pub enum SettleError {
    /// 暂存失去了对应的请求，禁止发布无票号的结果。
    RequestMissing {
        /// 被放弃的区块。
        key: ChunkKey,
    },
    /// 找不到 body 实体，没有容器可装。
    BodyMissing {
        /// 找不到实体的 body。
        body: BodyKey,
        /// 被放弃的区块。
        key: ChunkKey,
    },
    /// body 实体上没有 [VoxVolume] 组件。
    VolumeMissing {
        /// 缺组件的实体。
        entity: Entity,
        /// 被放弃的区块。
        key: ChunkKey,
    },
    /// 邻块提案算不出来。
    NeighbourProposal {
        /// 被放弃的区块。
        key: ChunkKey,
        /// 算不出提案的邻块。
        neighbour: ChunkKey,
        /// 注册表给出的原因。
        error: FeatureError,
    },
    /// 有注册表却没有 [WorldSeed]：提案 / realize 不可复现。
    SeedMissing {
        /// 当前结算的区块。
        key: ChunkKey,
        /// `Some` 是算不出提案的邻块；`None` 是 realize 前发现缺种子。
        neighbour: Option<ChunkKey>,
    },
    /// realize 失败。
    Realize {
        /// 被放弃的区块。
        key: ChunkKey,
        /// 注册表给出的原因。
        error: FeatureError,
    },
}

impl std::fmt::Display for SettleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestMissing { key } => write!(f, "stream: 暂存区块 {key:?} 缺少请求"),
            Self::BodyMissing { body, key } => {
                write!(f, "stream: body {body:?} 找不到实体，放弃区块 {key:?}")
            }
            Self::VolumeMissing { entity, key } => {
                write!(
                    f,
                    "stream: 实体 {entity:?} 没有 VoxVolume，放弃区块 {key:?}"
                )
            }
            Self::NeighbourProposal {
                key,
                neighbour,
                error,
            } => write!(
                f,
                "stream: 邻块 {neighbour:?} 提案失败，放弃区块 {key:?}：{error}"
            ),
            Self::SeedMissing {
                neighbour: Some(neighbour),
                ..
            } => write!(
                f,
                "stream: WorldSeed 资源缺失，算不出邻块 {neighbour:?} 的提案"
            ),
            Self::SeedMissing {
                key,
                neighbour: None,
            } => write!(f, "stream: WorldSeed 资源缺失，无法 realize 区块 {key:?}"),
            Self::Realize { key, error } => {
                write!(f, "stream: 区块 {key:?} realize 失败，放弃：{error}")
            }
        }
    }
}

/// [settle_chunks] 的全部系统参数。
#[derive(SystemParam)]
pub struct SettleParams<'w, 's> {
    config: Res<'w, VoxelStreamConfig>,
    world: WorldInputs<'w>,
    unloaded_edits: Option<Res<'w, UnloadedVoxelEdits>>,
    io: StreamWriters<'w, 's>,
}

/// 系统 5：结算暂存块——26 邻提案门 → 全序裁决 → realize 落体素 → 装容器 → 定稿。
///
/// 只处理**上一次运行**就已经暂存的块（[StagedChunk::observed]）：同一条 chain
/// 里 [advance_proposals] 在前、本系统在后，没有这一步的话，本 tick 刚暂存的块会
/// 被同 tick 立刻结算，`Undetermined` 这个中间态就没人观察得到，降档/取消也就
/// 没有可撤销的窗口。
///
/// 邻居门是「提案环」的惰性实现：提案是纯函数，现算即满足「所有可能与本块重叠
/// 的提案都已存在」，本轮不排 tick 等待。
pub fn settle_chunks(mut p: SettleParams) {
    // 先把所有暂存块标成「看见过」，再挑出上一次就已标记的来结算。
    let max_residency_bytes = p.config.max_residency_bytes;
    sync_residency_budget(
        &mut p.io.residency,
        &p.io.staging,
        &p.io.interner,
        p.unloaded_edits.as_deref(),
        max_residency_bytes,
    );
    let mut cache_entry_limit_hits = 0u64;
    let ready = collect_ready(&mut p.io.staging.staged, p.config.max_resolve_per_tick);
    let residency_allows_prefetch = p.io.residency.can_admit();
    if !residency_allows_prefetch && !ready.is_empty() {
        p.io.residency.note_deferred();
    }
    let (mut precomputed, mut prefetch_budget) = precompute_missing_neighbours(
        &ready,
        &p.io.staging.cache,
        p.io.index.as_deref(),
        &p.io.volumes,
        &p.world,
        PrefetchLimits::new(
            p.config.max_neighbour_prefetch_items,
            p.config.max_proposal_cache_bytes,
        ),
        residency_allows_prefetch,
    );
    for pair in ready {
        let Some(staged_chunk) = p.io.staging.staged.0.remove(&pair) else {
            continue;
        };
        sync_residency_budget(
            &mut p.io.residency,
            &p.io.staging,
            &p.io.interner,
            p.unloaded_edits.as_deref(),
            max_residency_bytes,
        );
        let StagedChunk {
            tree, proposals, ..
        } = staged_chunk;
        // 树放进 Option 槽：成功时被装进容器，失败时留给唯一出口 fail_staged。
        let mut tree = Some(tree);
        let settled = {
            let mut ctx = SettleCtx {
                precomputed: &mut precomputed,
                cache_budget: &mut prefetch_budget,
                interner: &mut p.io.interner,
                wanted: &p.io.wanted,
                index: p.io.index.as_deref(),
                max_cache_entries: p.config.max_proposal_cache_entries,
                cache_entry_limit_hits: &mut cache_entry_limit_hits,
                residency: &mut p.io.residency,
            };
            settle_one(
                pair,
                proposals,
                &mut tree,
                &mut p.io.volumes,
                &mut p.io.staging,
                &p.world,
                &mut ctx,
            )
        };

        match settled {
            Ok(Settled {
                level,
                raw,
                generation,
            }) => finish_chunk(&mut p.io, pair, level, raw, generation, false),
            Err(error) => {
                // 树一定还在槽里：装容器是 settle_one 的最后一步。
                if let Some(tree) = tree.take() {
                    abandon_settled(pair, error, tree, &mut p);
                }
            }
        }
    }

    sync_residency_budget(
        &mut p.io.residency,
        &p.io.staging,
        &p.io.interner,
        p.unloaded_edits.as_deref(),
        max_residency_bytes,
    );
    p.io.stats.queued = p.io.wanted.len();
    p.io.stats.staged = p.io.staging.staged.0.len();
    let diagnostics = prefetch_budget.diagnostics();
    p.io.stats.prefetch = diagnostics;
    p.io.stats.proposal_cache_bytes = p.io.staging.cache.payload_bytes();
    p.io.stats.residency = p.io.residency.diagnostics();
    let hits = diagnostics
        .item_limit_hits
        .saturating_add(diagnostics.byte_limit_hits)
        .saturating_add(cache_entry_limit_hits);
    p.io.stats.prefetch_backpressure_total =
        p.io.stats.prefetch_backpressure_total.saturating_add(hits);
}

/// 结算失败的统一出口：打日志，再把暂存树交回 fail_staged 释放。
fn abandon_settled(
    pair: (BodyKey, ChunkKey),
    error: SettleError,
    tree: VoxTree<u8>,
    p: &mut SettleParams,
) {
    error!("{error}");
    fail_staged(
        pair,
        tree,
        &mut p.io.interner,
        &mut p.io.gen,
        &mut p.io.wanted,
        &mut p.io.staging,
    );
}

/// 单块结算要用的世界侧引用。
///
/// 只收没有 Bevy 生命周期参数的纯借用：Query / [Staging] / [WorldInputs] 各自带
/// 独立的系统生命周期，塞进同一个结构体会让编译器要求它们相等，因此它们作为
/// [settle_one] 的独立参数传入。
struct SettleCtx<'a> {
    precomputed: &'a mut NeighbourProposalMap,
    /// 预取/缓存保留预算：预取阶段已计入记录字节，gather 现算的结果也在这里判。
    cache_budget: &'a mut PrefetchBudget,
    interner: &'a mut VoxelInterner,
    wanted: &'a DemandQueue<(BodyKey, ChunkKey), WantedChunk>,
    index: Option<&'a StableEntityIndex>,
    max_cache_entries: usize,
    cache_entry_limit_hits: &'a mut u64,
    residency: &'a mut ResidencyBudget,
}

/// 单块结算成功的产物：目标档位 + 该档位抽出的原始体素载荷。
struct Settled {
    level: Residency,
    raw: Option<Vec<u8>>,
    generation: RequestGeneration,
}

/// 并行预取的邻块提案表：键与 [ProposalCache] 相同，值只是纯 `propose_chunk` 结果。
type NeighbourProposalMap =
    BTreeMap<(BodyKey, ChunkKey), Result<Vec<ProposalRecord>, FeatureError>>;

/// 每批最多同时在途的邻块提案计算任务数。
const NEIGHBOUR_PROPOSAL_IN_FLIGHT: usize = 4;

/// 结算单个暂存块：邻居门 → 全序裁决 → realize → 装容器 → 抽载荷。
///
/// 失败时**不动** tree：装容器是最后一步，此前的任何错误都让树留在槽里，
/// 由外层唯一出口 fail_staged 释放（VoxTree 没有 Drop，漏一次就泄漏节点）。
fn settle_one(
    pair: (BodyKey, ChunkKey),
    proposals: Vec<ProposalRecord>,
    tree: &mut Option<VoxTree<u8>>,
    volumes: &mut Query<&'static mut VoxVolume>,
    staging: &mut Staging<'_>,
    world: &WorldInputs<'_>,
    ctx: &mut SettleCtx<'_>,
) -> Result<Settled, SettleError> {
    let (body, key) = pair;
    let Some(entity) = body_entity(ctx.index, body) else {
        return Err(SettleError::BodyMissing { body, key });
    };
    let Ok(mut volume) = volumes.get_mut(entity) else {
        return Err(SettleError::VolumeMissing { entity, key });
    };

    let wanted = ctx
        .wanted
        .get(&pair)
        .copied()
        .ok_or(SettleError::RequestMissing { key })?;
    let union = gather_neighbour_proposals(pair, proposals, staging, world, ctx)?;
    arbitrate_and_realize(key, &union, tree, world, ctx.interner)?;

    let level = wanted.level;
    let owned = tree.take().expect("装容器之前树必须还在槽里");
    let raw = install_chunk(&mut volume, key, owned, ctx.interner, level);
    Ok(Settled {
        level,
        raw,
        generation: wanted.generation,
    })
}

/// 预取本步会进入邻居门的区块缺失的邻块提案（受硬上限与字节预算约束）。
///
/// 只并行纯计算的 `propose_chunk`：输入按「就绪块键序 × 邻键升序」去重收集，
/// 唯一项数先受 [PrefetchLimits::max_items] 截断，结果再按同序受字节预算保留；
/// 超限的项不进入预取表，仍由 [gather_neighbour_proposals] 按原邻键序现算，
/// 请求不丢失、结果不变。缺注册表 / 缺种子时不启动批处理，交给顺序路径。
fn precompute_missing_neighbours(
    pending: &[(BodyKey, ChunkKey)],
    cache: &ProposalCache,
    index: Option<&StableEntityIndex>,
    volumes: &Query<&'static mut VoxVolume>,
    world: &WorldInputs<'_>,
    limits: PrefetchLimits,
    residency_allows: bool,
) -> (NeighbourProposalMap, PrefetchBudget) {
    let mut budget = PrefetchBudget::with_used_bytes(limits, cache.payload_bytes());
    let (Some(registry), Some(seed)) = (world.registry.as_deref(), world.seed.as_deref()) else {
        return (NeighbourProposalMap::new(), budget);
    };
    if !residency_allows {
        // 预算达到上限只抑制可延后预取；结算仍由 gather 按需现算，结果不变。
        return (NeighbourProposalMap::new(), budget);
    }
    let mut missing = Vec::new();
    let mut queued = BTreeSet::new();
    for pair in pending {
        let Some(entity) = body_entity(index, pair.0) else {
            continue;
        };
        if !volumes.contains(entity) {
            continue;
        }
        let (body, key) = *pair;
        for offset in NEIGHBOUR_OFFSETS {
            let neighbour = ChunkKey::new(key.x + offset.x, key.y + offset.y, key.z + offset.z);
            let neighbour_pair = (body, neighbour);
            if cache.contains_key(&neighbour_pair) {
                continue;
            }
            if !queued.contains(&neighbour_pair) && budget.admit_item() {
                queued.insert(neighbour_pair);
                missing.push(neighbour_pair);
            }
        }
    }
    if missing.is_empty() {
        return (NeighbourProposalMap::new(), budget);
    }
    let seed = seed.0;
    let computed = bounded_ordered_map(
        &missing,
        NEIGHBOUR_PROPOSAL_IN_FLIGHT,
        |&(_body, neighbour)| registry.propose_chunk(seed, neighbour),
    );
    let mut precomputed = NeighbourProposalMap::new();
    for (pair, result) in missing.into_iter().zip(computed) {
        let bytes = result
            .as_ref()
            .map_or(0, |records| proposal_payload_bytes(records));
        if budget.retain_result(bytes) {
            precomputed.insert(pair, result);
        }
    }
    (precomputed, budget)
}

/// 邻居门：本块提案加上 26 个邻块的提案，缺失的邻块按 (registry, seed) 现算并缓存。
///
/// `precomputed` 里已有本步并行算好的缺失邻块时直接取用（其字节已在预取阶段
/// 计入预算）；若该键在预取后被其它失败块清出缓存、未预取或预取结果被字节
/// 预算拒绝，则按原邻键序现算；现算结果仅在字节预算与条目硬上限都允许时才
/// 写入缓存，条目满额时仍使用本次结果但不保留。
fn gather_neighbour_proposals(
    pair: (BodyKey, ChunkKey),
    proposals: Vec<ProposalRecord>,
    staging: &mut Staging<'_>,
    world: &WorldInputs<'_>,
    ctx: &mut SettleCtx<'_>,
) -> Result<Vec<ProposalRecord>, SettleError> {
    let precomputed = &mut *ctx.precomputed;
    let cache_budget = &mut *ctx.cache_budget;
    let residency = &mut *ctx.residency;
    let max_cache_entries = ctx.max_cache_entries;
    let cache_entry_limit_hits = &mut *ctx.cache_entry_limit_hits;
    let (body, key) = pair;
    // 常量里就是 26 个邻块，按邻键升序排列（无自身）。
    let mut union = proposals;
    for offset in NEIGHBOUR_OFFSETS {
        let neighbour = ChunkKey::new(key.x + offset.x, key.y + offset.y, key.z + offset.z);
        let neighbour_pair = (body, neighbour);
        if let Some(records) = staging.cache.get(&neighbour_pair) {
            union.extend(records.iter().copied());
            continue;
        }
        let (computed, reserved) = if let Some(result) = precomputed.remove(&neighbour_pair) {
            let computed = result.map_err(|error| SettleError::NeighbourProposal {
                key,
                neighbour,
                error,
            })?;
            (computed, true)
        } else {
            let computed =
                match (world.registry.as_deref(), world.seed.as_deref()) {
                    (Some(registry), Some(seed)) => registry
                        .propose_chunk(seed.0, neighbour)
                        .map_err(|error| SettleError::NeighbourProposal {
                            key,
                            neighbour,
                            error,
                        })?,
                    // 有注册表却没有种子：提案不可复现，按错误放弃。
                    (Some(_), None) => {
                        return Err(SettleError::SeedMissing {
                            key,
                            neighbour: Some(neighbour),
                        });
                    }
                    // 没有注册表 = 没有物体：邻块提案是空。
                    (None, _) => Vec::new(),
                };
            (computed, false)
        };
        let has_room = staging
            .cache
            .has_capacity_for(&neighbour_pair, max_cache_entries);
        if !has_room {
            *cache_entry_limit_hits = (*cache_entry_limit_hits).saturating_add(1);
        }
        let computed_bytes = proposal_payload_bytes(&computed);
        let residency_allows = residency.can_admit_bytes(computed_bytes);
        let retain = has_room
            && residency_allows
            && (reserved || cache_budget.retain_result(computed_bytes));
        if has_room && !residency_allows {
            residency.note_deferred();
        }
        union.extend(computed.iter().copied());
        if retain {
            staging.cache.insert(neighbour_pair, computed);
            let diagnostics = residency.diagnostics();
            residency.observe(
                diagnostics.used_bytes.saturating_add(computed_bytes),
                diagnostics.estimate_bytes,
            );
        }
    }
    Ok(union)
}

/// 全序裁决出赢家，再把赢家 realize 进暂存树。
fn arbitrate_and_realize(
    key: ChunkKey,
    union: &[ProposalRecord],
    tree: &mut Option<VoxTree<u8>>,
    world: &WorldInputs<'_>,
    interner: &mut VoxelInterner,
) -> Result<(), SettleError> {
    let winners = arbitrate(union);
    // 没有注册表 = 没有物体：winners 必为空，realize 直接跳过。
    if let Some(registry) = world.registry.as_deref() {
        let Some(seed) = world.seed.as_deref() else {
            return Err(SettleError::SeedMissing {
                key,
                neighbour: None,
            });
        };
        let owned = tree.as_mut().expect("realize 之前树必须还在槽里");
        realize_chunk(registry, seed.0, key, &winners, owned, interner.inner_mut())
            .map_err(|error| SettleError::Realize { key, error })?;
    }
    Ok(())
}

/// 把暂存树装进容器：先摘旧树、装新树、释放旧树，再抽出该档位载荷。
fn install_chunk(
    volume: &mut VoxVolume,
    key: ChunkKey,
    tree: VoxTree<u8>,
    interner: &mut VoxelInterner,
    level: Residency,
) -> Option<Vec<u8>> {
    // 防御式先取旧树（insert_chunk 覆盖会 debug_assert!）。
    let old = volume.take_chunk_raw(&key);
    volume.insert_chunk(key, tree);
    release_tree(interner, old);
    extract_block_raw(volume, interner, key, level)
}

/// 把暂存块标成「看见过」，挑出上一次就已标记、本 tick 可以结算的块。
///
/// 预算按 tick 截断（`Pending` 也占一个名额，见 [VoxelStreamConfig::max_resolve_per_tick]）。
fn collect_ready(staged: &mut StagedChunks, budget: usize) -> Vec<(BodyKey, ChunkKey)> {
    let mut ready = Vec::new();
    // 预算只限制入选数，不能提前退出：余下的新块也必须在本轮置位。
    for (pair, chunk) in &mut staged.0 {
        if !chunk.observed {
            chunk.observed = true;
        } else if ready.len() < budget {
            ready.push(*pair);
        }
    }
    ready
}

/// 结算失败的统一出口：清缓存、释放暂存树、放弃请求。
///
/// `VoxTree` 没有 `Drop`，所有「暂存块不能落地」的路径都必须走这里，
/// 否则每失败一次就泄漏一棵树的节点。
fn fail_staged(
    pair: (BodyKey, ChunkKey),
    tree: VoxTree<u8>,
    interner: &mut VoxelInterner,
    gen: &mut KeyedStateTable<(BodyKey, ChunkKey), GenState>,
    wanted: &mut DemandQueue<(BodyKey, ChunkKey), WantedChunk>,
    staging: &mut Staging,
) {
    staging.cache.remove(&pair);
    release_tree(interner, Some(tree));
    drop_request(gen, wanted, pair);
}

/// 降档处理：先按需清理渲染档，再把数据卸载**登记**进 [PendingUnloads]。
///
/// **重复消息不二次释放的判据**：第一次降档会把队列项移除、把
/// `(pair, PendingUnload { from })` 记进 [PendingUnloads]；第二次同样的消息在
/// 去重检查处直接返回——不重复登记。
/// 此时**不发** [ChunkWillUnload]、**不**释放任何东西（树与实体都留着）。
/// 真正的释放（缓存 / `KeyedStateTable::reset` / `stats.unloaded`）由无盘
/// [release_pending_unloads] 或编译流式 `Last` 批次系统在提交后做。
///
/// `Render -> Data` 只销毁分组实体 + 失效四份表现层缓存，体素内容原样保留，
/// 因此**不**进 [PendingUnloads]、**不**发卸载消息、**不**计 `unloaded`。
fn demote(
    w: &mut StreamWriters,
    pair: (BodyKey, ChunkKey),
    from: Residency,
    to: Residency,
    generation: RequestGeneration,
) {
    let (body, key) = pair;

    // 1) 渲染档先退：实体销毁 + 四份表现层缓存失效（体素内容保留）。
    if from == Residency::Render && to != Residency::Render {
        despawn_render_group(
            pair,
            &mut w.commands,
            &mut w.groups,
            w.index.as_deref_mut(),
            &mut w.stats,
        );
        w.wrapped.invalidate_covered(w.interner.inner_mut(), key);
        w.generated
            .own
            .invalidate_covered(w.interner.inner_mut(), key);
        w.generated
            .neighbors
            .invalidate_covered(w.interner.inner_mut(), key);
        w.neighbors
            .0
            .invalidate_covered(w.interner.inner_mut(), key);
    }

    // Render -> Data 只撤表现。还在生成/读盘也要继续，更新最终目标与票号。
    if to != Residency::None {
        if let Some(wanted) = w.wanted.get_mut(&pair) {
            wanted.level = to;
            wanted.generation = generation;
        }
        return;
    }

    // 降档到 None 会取消这条读取请求：清掉对应的读失败缓存，避免残留诊断。
    w.failures.0.remove(&pair);

    // 暂存块还没进容器、内容也没定稿：直接丢弃，**不**进 [PendingUnloads]、
    // 不落盘（文档 §8：降档时半成品不能进容器）。
    if let Some(chunk) = w.staging.staged.0.remove(&pair) {
        release_tree(&mut w.interner, Some(chunk.tree));
        w.staging.cache.remove(&pair);
        drop_request(&mut w.gen, &mut w.wanted, pair);
        return;
    }
    w.staging.cache.remove(&pair);

    let removed = w.wanted.remove(&pair).is_some();
    let entity = body_entity(w.index.as_deref(), body);
    let present = entity
        .and_then(|entity| w.volumes.get(entity).ok())
        .is_some_and(|volume| volume.contains_chunk(&key));
    if !removed && !present {
        return;
    }

    // 去重：同一 pair 已经登记过（同一 tick 里的第二次降档）就什么都不再做。
    // 释放前树还在容器里，`present` 仍成立；第二次消息必须在这里被挡住。
    // register 只在首次登记生效，保留首次元数据且不覆盖。
    if !w.pending.register(pair, PendingUnload { from, generation }) {
        return;
    }

    // 只取消生成并登记；消息与释放都推到确认落盘之后
    // （[release_pending_unloads]）。
    w.gen.cancel(pair);
}

/// 系统 3：释放 [PendingUnloads] 里可回收的区块（exclusive）。
///
/// 编译流式适配器安装后由 `Last` 的 `persist_compiled_unloads` 独占批次处理，
/// 这里直接返回；新版模拟宿主已安装但适配器缺失时 fail closed：保留 pending、
/// 写入 [SaveBlocked]、不发送旧卸载消息。其余无盘流式在每次固定步按驻留锁定
/// 复查后立即释放，并发送 [ChunkWillUnload]。
pub fn release_pending_unloads(world: &mut World) {
    if world.contains_resource::<CompiledStreamSlot>() {
        return;
    }
    if let Err(error) = check_legacy_save_host(world) {
        if !world.contains_resource::<SaveBlocked>() {
            warn!("stream: 新版模拟宿主已安装，旧卸载释放路径已禁用：{error}");
            world.insert_resource(SaveBlocked);
        }
        if let Some(pending) =
            world.get_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
        {
            let remaining = pending.len();
            if let Some(mut stats) = world.get_resource_mut::<StreamStats>() {
                stats.pending_unloads = remaining;
            }
        }
        return;
    }
    if !world.contains_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>() {
        return;
    }

    // 提交后、确认前主体可能移入；释放前必须复查驻留锁定。候选快照不修改
    // 登记表；只有确认提交的键才真正释放并收到旧卸载消息。
    let pinned = crate::world::streaming::resident_chunks(world);
    world.resource_scope::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>, _>(
        |world, mut pending| {
            let ready = pending.select_ready(|pair, _| !pinned.contains(pair));
            pending.commit_ready(ready, |(body, key), entry| {
                // 消息紧贴在释放之前发出；监听方读到它时树已经被取走（见类型文档）。
                world.write_message(ChunkWillUnload {
                    body,
                    key,
                    from: entry.from,
                    to: Residency::None,
                });
                release_unloaded_chunk(world, body, key, entry.from);
            });
        },
    );
    let remaining = world
        .get_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
        .map_or(0, |pending| pending.len());
    world.resource_mut::<StreamStats>().pending_unloads = remaining;
}

/// 释放单个已登记卸载的区块（exclusive 版本，语义与旧 demote 收尾一致）。
///
/// 调用方必须先完成安全提交与必要编辑移交（编译流式在插入
/// [`UnloadedVoxelEdits`] 之后调用，无盘路径无待持久化编辑）。本函数从容器
/// 真正取回并释放树后，才显式 `retire` 已定稿槽，避免长期移动累积状态槽。
fn release_unloaded_chunk(world: &mut World, body: BodyKey, key: ChunkKey, from: Residency) {
    // 防御：暂存块在 demote 时已经丢弃，这里再清一次，避免异常路径残留树。
    let pair = (body, key);
    let orphan = world
        .get_resource_mut::<StagedChunks>()
        .and_then(|mut staged| staged.0.remove(&pair));
    if let Some(chunk) = orphan {
        let mut interner = world.resource_mut::<VoxelInterner>();
        release_tree(&mut interner, Some(chunk.tree));
    }
    if let Some(mut cache) = world.get_resource_mut::<ProposalCache>() {
        cache.remove(&pair);
    }

    let entity = body_entity(world.get_resource::<StableEntityIndex>(), body);
    let freed = release_chunk_from_volume(world, entity, key);
    if !freed {
        // 正常的「排队中就被撤回」：没有树可释放，缓存已失效。
        debug!("stream: 区块 {key:?}（{from:?} -> None）卸载时容器里没有树（请求被撤回）");
    }
    let mut generation = world.resource_mut::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
    let _ = generation.reset((body, key));
    if freed {
        // 调用点已完成安全提交与编辑移交，树也已从容器移除：显式结束该键的
        // 驻留生命周期并删除已定稿槽；同键重建会取更高票号，旧结果继续失效。
        generation.retire((body, key));
    } else {
        // 请求撤回等没有树可释放的路径：内容应已回退到默认，按普通回收清理。
        generation.reclaim((body, key));
    }
    world.resource_mut::<StreamStats>().unloaded += 1;
    // 块已离开内存，编辑标记不再需要；缺资源就跳过（下一次写入会重新标）。
    if let Some(mut dirty) = world.get_resource_mut::<VoxelDirtySet>() {
        dirty.forget_edited(Some(body), key);
    }
}

/// 从 body 的容器里取树并按旧顺序失效四份缓存，返回是否真的取回了树。
fn release_chunk_from_volume(world: &mut World, entity: Option<Entity>, key: ChunkKey) -> bool {
    let Some(entity) = entity else {
        return false;
    };
    // 实体可能已被别的路径 despawn：先探一下，避免 entity_mut panic。
    if world.get::<VoxVolume>(entity).is_none() {
        return false;
    }
    world.resource_scope::<VoxelInterner, _>(|world, mut interner| {
        world.resource_scope::<WrappedBlockCache, _>(|world, mut wrapped| {
            world.resource_scope::<TerrainGeneratedBlocks, _>(|world, mut generated| {
                world.resource_scope::<TerrainNeighborBlocks, _>(|world, mut neighbors| {
                    let mut body_mut = world.entity_mut(entity);
                    let Some(mut volume) = body_mut.get_mut::<VoxVolume>() else {
                        return false;
                    };
                    // 四份缓存实例缺一不可：只有真正从容器取回树的那次返回 true，
                    // 其余调用只负责失效各自的 LOD 缓存。
                    let mut freed = unload_chunk(
                        &mut interner,
                        &mut volume,
                        &mut wrapped,
                        &mut generated.own,
                        key,
                    );
                    freed |= unload_chunk(
                        &mut interner,
                        &mut volume,
                        &mut neighbors.0,
                        &mut generated.own,
                        key,
                    );
                    freed |= unload_chunk(
                        &mut interner,
                        &mut volume,
                        &mut wrapped,
                        &mut generated.neighbors,
                        key,
                    );
                    freed |= unload_chunk(
                        &mut interner,
                        &mut volume,
                        &mut neighbors.0,
                        &mut generated.neighbors,
                        key,
                    );
                    freed
                })
            })
        })
    })
}

/// 生成基础地形 + 本块提案，压进暂存区，并把内容态推到 `Undetermined`。
///
/// 树**不进**容器（那是 [settle_chunks] 的事），也不发 [ChunkReached]。失败
///（缺 [WorldSeed]、提案出错）时立刻 [release_tree] + [drop_request]：`VoxTree`
/// 没有 `Drop`，漏一条路径就是泄漏节点。
fn stage_chunk(
    w: &mut StreamWriters,
    pair: (BodyKey, ChunkKey),
    world: &WorldInputs,
    max_proposal_cache_bytes: usize,
    max_proposal_cache_entries: usize,
) {
    let (body, key) = pair;
    let Some(seed) = world.seed.as_deref() else {
        // 没有种子就没有确定性世界：移除而不是无限重试。
        error!("stream: WorldSeed 资源缺失，无法生成区块 {key:?}");
        drop_request(&mut w.gen, &mut w.wanted, pair);
        return;
    };
    let biome = world
        .terrain
        .as_deref()
        .map_or(DEFAULT_BIOME, |config| config.biome);
    let tree = WorldGenerator::new(*seed, biome)
        .with_tables(world.tables.as_deref())
        .generate_chunk(w.interner.inner_mut(), key);
    w.stats.generated += 1;

    let proposals = match world.registry.as_deref() {
        Some(registry) => match registry.propose_chunk(seed.0, key) {
            Ok(proposals) => proposals,
            Err(error) => {
                error!("stream: 区块 {key:?} 提案失败，放弃：{error}");
                release_tree(&mut w.interner, Some(tree));
                drop_request(&mut w.gen, &mut w.wanted, pair);
                return;
            }
        },
        // 没有注册表 = 世界里没有物体 = 提案为空（本轮就是这种装配）。
        None => Vec::new(),
    };
    // 缓存是邻居门的输入：先写自己的，等 settle 现算 26 邻时再补齐邻键。
    // 保留同时受缓存字节预算与条目总数硬上限约束；任一超限只跳过缓存，
    // 提案仍在暂存块里使用。
    let proposal_bytes = proposal_payload_bytes(&proposals);
    let mut cache_budget = PrefetchBudget::with_used_bytes(
        PrefetchLimits::new(0, max_proposal_cache_bytes),
        w.staging.cache.payload_bytes(),
    );
    let has_room = w
        .staging
        .cache
        .has_capacity_for(&pair, max_proposal_cache_entries);
    // 暂存块本身已被接纳（即使随后超出预算也必须能结算），只抑制可延后的
    // 提案缓存保留；暂存提案与缓存副本都计入确定性载荷，故按两份之和检查。
    let residency_allows_cache = w
        .residency
        .can_admit_bytes(proposal_bytes.saturating_mul(2));
    if !residency_allows_cache {
        w.residency.note_deferred();
    }
    if has_room && residency_allows_cache && cache_budget.retain_result(proposal_bytes) {
        w.staging.cache.insert(pair, proposals.clone());
    }
    let hits = cache_budget
        .diagnostics()
        .byte_limit_hits
        .saturating_add(u64::from(!has_room));
    w.stats.prefetch_backpressure_total = w.stats.prefetch_backpressure_total.saturating_add(hits);
    w.staging.staged.0.insert(
        pair,
        StagedChunk {
            tree,
            proposals,
            observed: false,
        },
    );
    if let Err(error) = w.gen.advance(pair, GenState::Undetermined) {
        debug!("stream: advance({body:?}, {key:?}) 被拒绝：{error:?}");
    }
    // 调度态收敛回 Idle：真正的工作已经做完，别让后续系统看到一个没关的 Running。
    let _ = w.gen.begin(pair);
    let _ = w.gen.finish(pair);
    w.stats.proposed += 1;
}

/// Data 档的**统一出口**：先发 `ChunkReached{Data}`，目标档是 Render 时
/// 再产出分组实体、发 `ChunkReached{Render}`。
///
/// 四个成功路径（存档命中 / 真生成 / 已在容器快路径 / resolve 防御分支）
/// 都必须从这里出，否则 Render 档会漏掉分组实体。
fn finish_chunk(
    w: &mut StreamWriters,
    pair: (BodyKey, ChunkKey),
    level: Residency,
    raw: Option<Vec<u8>>,
    generation: RequestGeneration,
    report_existing_render: bool,
) {
    let (body, key) = pair;
    w.failures.0.remove(&pair);
    // 顺序：Data 消息在前，渲染实体在后，最后才是 Render 消息。
    settle(&mut w.gen, pair);
    w.reached.write(ChunkReached {
        body,
        key,
        level: Residency::Data,
        generation,
    });
    w.wanted.remove(&pair);

    if level != Residency::Render {
        return;
    }
    let Some(raw) = raw else {
        // 树不在容器里（或已产出过）：保持 Data 档完成，不伪造 Render。
        debug!("stream: 区块 {key:?} 没有可提取的树，跳过分组产出");
        return;
    };
    match ensure_render_group(
        pair,
        &raw,
        &mut w.allocator,
        w.index.as_deref_mut(),
        &mut w.commands,
        &mut w.groups,
    ) {
        Ok(created) => {
            if created || report_existing_render {
                refresh_render_groups(&w.groups, &mut w.stats);
                w.reached.write(ChunkReached {
                    body,
                    key,
                    level: Residency::Render,
                    generation,
                });
            } else {
                debug!("stream: 区块 {key:?} 已有渲染分组，跳过重复产出");
            }
        }
        Err(error) => error!("stream: 区块 {key:?} 无法产出渲染分组：{error}"),
    }
}

/// 从容器取树并抽 34³ 原始体素；只有目标档是 Render 才需要。
///
/// 无邻块时用 [Neighbourhood::none]：每块自封边，与 terrain 的面邻居缺失
/// 策略一致。
fn extract_block_raw(
    volume: &VoxVolume,
    interner: &VoxelInterner,
    key: ChunkKey,
    level: Residency,
) -> Option<Vec<u8>> {
    if level != Residency::Render {
        return None;
    }
    let tree = volume.get_chunk(&key)?;
    let raw = extract_raw_halo(
        tree,
        interner.inner(),
        MeshBlock::new(key, Lod::new(0)),
        Neighbourhood::none(),
    );
    debug_assert_eq!(raw.len(), RAW_VOXELS, "extract_raw_halo 必须产出 34³");
    Some(raw)
}

/// 确保该块有渲染分组实体；返回「本次是否新产出了这个块」。
///
/// - 已在 [RenderGroups] 里 → `Ok(false)`，幂等。
/// - 否则 spawn 分组实体并登记进 [StableEntityIndex]，`Ok(true)`。
///
/// **全空气块也 spawn**：`chunks` 里放一份全空气 34³ 载荷（渲染 0 个矩形），
/// 并挂 [RenderGroupBody] 标出所属 body；之后在空块里放方块时，刷新系统能
/// 直接就地更新这个实体，不必等块重新加载。
fn ensure_render_group(
    pair: (BodyKey, ChunkKey),
    raw: &[u8],
    allocator: &mut Option<ResMut<'_, StableIdAllocator>>,
    index: Option<&mut StableEntityIndex>,
    commands: &mut Commands<'_, '_>,
    groups: &mut RenderGroups,
) -> Result<bool, &'static str> {
    if groups.0.contains_key(&pair) {
        return Ok(false);
    }
    let (body, key) = pair;
    debug_assert_eq!(raw.len(), RAW_VOXELS, "extract_raw_halo 必须产出 34³");

    let (Some(allocator), Some(index)) = (allocator.as_deref_mut(), index) else {
        return Err("缺少 StableIdAllocator / StableEntityIndex 资源");
    };
    let id = allocator.allocate();
    let position = Vec3::from_array(block_origin_meters(key, voxel_size_f32()));
    let mut presented = PresentedTransform::default();
    presented.set_sampled(
        RenderTransform::from_translation(position),
        RenderTransform::from_translation(position),
    );
    // 单块单组：lod 0，自封边；掩码 0（无跨 LOD / 无邻块的裙边需求）。
    let mut chunks = BTreeMap::new();
    chunks.insert(key, (raw.to_vec(), 0u8));
    let entity = commands
        .spawn((
            id,
            VoxChunkGroupRaw { lod: 0, chunks },
            Transform::from_translation(position),
            Size(None),
            presented,
            RenderGroupBody(body),
        ))
        .id();
    index.insert(id, entity);
    groups.0.insert(pair, entity);
    Ok(true)
}

/// 销毁该块的分组实体并清掉 [RenderGroups] 里的记录（幂等）。
fn despawn_render_group(
    pair: (BodyKey, ChunkKey),
    commands: &mut Commands<'_, '_>,
    groups: &mut RenderGroups,
    index: Option<&mut StableEntityIndex>,
    stats: &mut StreamStats,
) {
    if let Some(entity) = groups.0.remove(&pair) {
        if let Some(index) = index {
            index.remove_by_entity(entity);
        }
        commands.entity(entity).despawn();
    }
    refresh_render_groups(groups, stats);
}

/// 把 `stats.render_groups` 刷成存活分组实体数。
fn refresh_render_groups(groups: &RenderGroups, stats: &mut StreamStats) {
    stats.render_groups = groups.0.len();
}

/// 单个体素边长（米），与 terrain 分组使用的尺度一致。
fn voxel_size_f32() -> f32 {
    DEFAULT_VOXEL_SIZE.to_num::<f32>()
}
/// 把 `KeyedStateTable` 从任意工作态干净地结算回 `Idle`，并把内容态**定稿**。
///
/// `finish` 只接受 `Running`，所以固定先 `begin` 再 `finish`；
/// 两个结果都容忍（`Idle` / `Running` 都能收敛）。
///
/// 内容态在这里推进到 [GenState::Determined]：所有「数据已进容器」的路径都从
/// [finish_chunk] 出去，所以这是内容定稿的唯一出口。`Unloaded -> Determined`
/// 与 `Undetermined -> Determined` 都是文档允许的跳级；已经是 `Determined`
/// 时 `advance` 返回 `Ok(false)`，忽略即可。
fn settle(gen: &mut KeyedStateTable<(BodyKey, ChunkKey), GenState>, pair: (BodyKey, ChunkKey)) {
    let _ = gen.begin(pair);
    let _ = gen.finish(pair);
    let _ = gen.advance(pair, GenState::Determined);
}

/// 放弃一个请求：取消 → 复位调度态 → 出队（失败路径统一走这里，不重试）。
fn drop_request(
    gen: &mut KeyedStateTable<(BodyKey, ChunkKey), GenState>,
    wanted: &mut DemandQueue<(BodyKey, ChunkKey), WantedChunk>,
    pair: (BodyKey, ChunkKey),
) {
    gen.cancel(pair);
    let _ = gen.reset(pair);
    gen.reclaim(pair);
    wanted.remove(&pair);
}

/// 释放一棵被替换下来的旧树的引用（`VoxTree` 没有 `Drop`）。
fn release_tree(interner: &mut VoxelInterner, tree: Option<VoxTree<u8>>) {
    if let Some(tree) = tree {
        let root = tree.get_root_id();
        dec_ref_recursive(interner.inner_mut(), &root);
    }
}

/// body 的 stable id -> 实体（索引缺失或未登记都返回 `None`）。
fn body_entity(index: Option<&StableEntityIndex>, body: BodyKey) -> Option<Entity> {
    index?.entity(body.stable_id())
}

pub mod compiled;
pub(crate) use compiled::install_memory_stream;
pub use compiled::{
    install_compiled_stream_slot, save_compiled_stream, CompiledStreamEditBudget,
    CompiledStreamSaveStatus, CompiledStreamSlot,
};

#[cfg(test)]
#[path = "stream/tests.rs"]
mod tests;
