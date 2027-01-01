//! 流式世界装配：开发无盘流式把「驻留 → 流式 → 世界区块」接进 App。
//!
//! 正式持久化由 `streaming::compiled` / `SurvivalSlot` 与正式编译生存路径负责；
//! 本插件只服务开发演示与共享流式管线，传统存档引导、旧规则存档绑定和旧落盘
//! 模块装配已删除。
//!
//! ## 为什么由本插件集中定序
//!
//! 三个插件过去各自只声明自己集合**内部**的顺序（ResidencyPlugin 的
//! ResidencySet、VoxelStreamPlugin 的链、WorldChunkPlugin 的 WorldChunkSet），
//! 全仓没有任何 configure_sets 把 [GameTickSet] 的五个变体串起来。于是
//! 「Streaming 在 Residency 之后」只是文档约定，实际执行顺序由调度器决定。
//!
//! 本插件把全局顺序固定成一条单向流水线：
//!
//! 1. [GameTickSet::Residency]：收集 Real/Observer 请求、算目标档位，发
//!    ResidencyChanged；
//! 2. [GameTickSet::Streaming]：消费变化，装块 / 生成 / 释放，
//!    发 ChunkReached / ChunkWillUnload / ChunkEntities。**卸载消息由这一层发出**，
//!    所以它必须先于世界区块；
//! 3. [GameTickSet::WorldChunk]：按上面的消息维护 region 计数并**销毁实体**。
//!    必须在流式之后，否则同一 tick 的卸载消息要等到下一 tick 才看到，
//!    region 计数与实体归属会滞后一拍；
//! 4. [GameTickSet::Gameplay]：实体归属稳定后才跑 AI / 机器等玩法逻辑；
//! 5. [GameTickSet::Save]：保留正式固定步的存档位，正式路径由自身检查点/宿主
//!    保存，开发无盘流式不落盘。
//!
//! ## 启动引导：无盘空地形
//!
//! Startup 先跑 [bootstrap_streaming_world]：把 TerrainConfig.seed 同步到
//! [WorldSeed]，重置地形统计并 spawn 一个空 VoxVolume，块交给后续驻留 / 流式
//! 管线按请求装。引导与 [attach_terrain_body] 用 chain 串起来，保证「先建容器，
//! 再挂 body 身份」；用 chain 而不是依赖插件添加顺序，是因为 CoreGame 里
//! TerrainPlugin 先于本插件，而 Startup 的系统顺序由插入顺序 + chain 决定。
//!
//! ## 装配前提
//!
//! 必须先装 crate::voxel::GameVoxelPlugin 与 crate::voxel::terrain::TerrainPlugin
//! （TerrainMode::Streaming）：地形体由本插件的引导系统创建，TerrainPlugin 不再
//! 注册 Startup。Eager 地形也能接，只是 Startup 已经把块生成好，流式层会走
//! 「块已在容器」的快路径。
//!
//! ## 本地玩家 = 观察者（过渡）
//!
//! 玩家实体不是「体」：[LocalPlayer] 只是输入 / 表现标记，它没有自己的
//! [VoxVolume]。因此 [attach_local_player_streaming] 给玩家挂 [Observer]
//! （请求 `Render` 档）和 [BodyRef]（指向唯一地形体），而不是 [Real]：
//! `Real` 表示「需要真实模拟的体」，驻留层会按实体自己的稳定 ID 去找容器，
//! 而玩家没有容器。
//!
//! 位置来源仍是 [LogicPos]（过渡，单位是**体局部米**）：`Transform` 是渲染侧
//! f32 米坐标，不能参与块归属（确定性 L3），[logic_pos_for_transform] 在**体位于
//! 原点**时把它转成定点米并吸附到体素网格。这不是权威位姿：船体 / 多岛落地后
//! 必须改成 `BodyPose` + 世界→体变换，当前实现只支持原点地形体。
//!
//! 渲染半径来自 [StreamingPlayerConfig::render_radius_chunks]；缺
//! [ChunkAnchor] 由 [Observer] 的 `#[require(ChunkAnchor)]` 自动补，本插件
//! 不手写锚点。`IslandRegistry` 不是恰好一个岛时每个玩家只 warn 一次并
//! 跳过，避免把玩家锚到错误的体上。
//!
//! ## 世界物体（feature）
//!
//! 本插件补装 [FeaturePlugin]（判重）并注册 [TreeFeature]。注册前用
//! [WorldFeatureRegistry::contains] 判重：`register_world_feature` 撞同一
//! TYPE_ID 会 panic，而树是「世界的默认内容」，重复装配属于调用方错误。
//! 也可由上层先装 FeaturePlugin 并注册自己的物体，本插件只补默认那一棵。

use std::collections::BTreeSet;

use bevy::prelude::*;
use game_engine::math::{FixedPoint, Vec3F};
use game_engine::residency::{BodyRef, GameTickSet, LogicPos, Observer};

use crate::gameplay::Velocity;
use crate::input::control::LocalPlayer;
use crate::input::ReadOnlySession;
use crate::static_data::voxel::DEFAULT_VOXEL_SIZE;
use crate::voxel::body::BodyKey;
use crate::voxel::stream::CompiledStreamSlot;
use crate::voxel::terrain::{TerrainConfig, TerrainStats, VoxelLodHandle};
use crate::voxel::{GameVoxelPlugin, VoxVolume};
use crate::world::actor::grid_floor;
use crate::world::actor::{ActorFootprint, ActorMotionGate};
use crate::world::seed::WorldSeed;
use crate::world::IslandRegistry;

pub mod compiled;
mod modules;

/// 安全卸载闸门：存在时旧卸载/旧成员消息路径必须 fail closed。
///
/// 新版模拟宿主已安装但缺少 `CompiledStreamSlot` 适配器时由
/// `voxel::stream::release_pending_unloads` 写入：保留 pending 与活区块、不发送
/// `ChunkWillUnload`。编译生存预检也会拒绝预装该资源的候选 App。正式编译流式
/// 走 `CompiledStreamSlot` / `SurvivalSlot`，不依赖本资源。
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveBlocked;

/// 新版模拟宿主安装后，旧存档/旧卸载消息路径必须在写入或释放前 fail closed。
///
/// 返回 `Err` 时调用方必须保留 pending/活区块或忽略旧成员消息；正式路径由
/// `simulation_rules::checkpoint` 与 `CompiledStreamSlot` 负责。
pub(crate) fn check_legacy_save_host(world: &World) -> Result<(), &'static str> {
    let simulation = world.contains_resource::<game_engine::simulation::SimulationState>();
    let host = world.contains_resource::<crate::simulation_rules::CompiledSurvivalHost>();
    if !simulation && !host {
        return Ok(());
    }
    Err("legacy save/load/unload path is disabled while SimulationState or CompiledSurvivalHost is installed; use simulation_rules::checkpoint")
}

/// 只读/副本角色禁止写入或内存卸载；释放阶段仍需照常回收内存。
pub(crate) fn check_write_role(world: &World) -> Result<(), &'static str> {
    let role = world.get_resource::<crate::simulation_rules::SimulationRole>();
    if world.contains_resource::<ReadOnlySession>()
        || matches!(
            role,
            Some(crate::simulation_rules::SimulationRole::ReadOnly)
        )
    {
        return Err("read-only worlds cannot save");
    }
    if matches!(
        role,
        Some(crate::simulation_rules::SimulationRole::ClientReplica)
    ) {
        return Err("client replica worlds cannot save");
    }
    Ok(())
}

/// 本地玩家作为流式观察者的参数。
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingPlayerConfig {
    /// 观察者渲染半径（体素块）。默认 2（约 5×5 块、72 m 见方）。
    pub render_radius_chunks: u8,
}

impl Default for StreamingPlayerConfig {
    fn default() -> Self {
        Self {
            render_radius_chunks: 2,
        }
    }
}

/// 开发入口：LOD 观察者可以先请求远端的块，等落点就绪再移动测试玩家。
/// 正式存档没有这个开关，相机不能移动玩家。
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObserverDrivenStreamingPlayer;

#[derive(Resource, Default)]
struct StreamingViewTarget(Option<Vec3>);

/// A read-only view requests render chunks without creating a gameplay actor.
#[derive(Component)]
pub(crate) struct PassiveStreamingView;

/// 把驻留 / 流式 / 世界区块无盘管线接进 App（开发演示与共享流式行为）。
///
/// 依赖：先装 crate::voxel::GameVoxelPlugin 与 crate::voxel::terrain::TerrainPlugin
/// （TerrainMode::Streaming）。Startup 引导创建空地形体，见模块文档。
/// 正式 API4 编译流式由 `streaming::compiled` 显式装配，不使用本插件的旧存档
/// 引导或旧落盘模块。
pub struct StreamingWorldPlugin;

impl Plugin for StreamingWorldPlugin {
    fn build(&self, app: &mut App) {
        assert!(
            app.is_plugin_added::<GameVoxelPlugin>(),
            "StreamingWorldPlugin 依赖 GameVoxelPlugin"
        );

        let role = crate::world::modules::module_role_from_app(app);
        let selection = modules::streaming_module_selection(role);
        modules::install_streaming_plan(app, &selection);
    }
}

/// Streaming 模式的无盘 Startup 引导：同步新世界种子并建空地形体。
///
/// 传统存档读档、身份拒绝与首次落盘装配已删除；正式恢复走
/// `CompiledStreaming::open` / `SurvivalSlot`。这里只建空 VoxVolume，块交给
/// 驻留 / 流式管线按请求装，body 身份交给紧随其后的 `attach_terrain_body`。
fn bootstrap_streaming_world(world: &mut World) {
    // 新世界的种子取自 TerrainConfig.seed：Eager 模式用它生成地形，流式模式的
    // 生成（stream.rs）、世界物体读的却是 WorldSeed，不同步的话同一个配置在两种
    // 模式下会长出两个不同的世界，而 TerrainConfig.seed 被静默忽略。
    if let Some(seed) = world
        .get_resource::<TerrainConfig>()
        .map(|config| config.seed)
    {
        if world.resource::<WorldSeed>().0 != seed {
            info!("world: 新世界种子 {seed:#x}（来自 TerrainConfig.seed）");
            world.insert_resource(WorldSeed(seed));
        }
    }

    // 只出空容器，块由驻留 / 流式管线按请求装；TerrainStats 由 TerrainPlugin
    // 注册；缺资源时跳过，避免引导系统依赖插件注册的先后细节。
    if let Some(mut stats) = world.get_resource_mut::<TerrainStats>() {
        *stats = TerrainStats::default();
    }
    let volume = VoxVolume::new(DEFAULT_VOXEL_SIZE);
    // 地形根必须是静态刚体：派生的区块 Collider 作为它的子碰撞体参与求解。
    world.spawn((
        volume,
        game_engine::voxel::VoxelCollider,
        game_engine::voxel::RigidBody::Static,
    ));
}

type CompiledResidentAnchors = (
    &'static game_engine::identity::StableEntityId,
    &'static game_engine::residency::ChunkAnchor,
    Option<&'static crate::simulation_rules::SurvivalSaveOwnership>,
);

pub(crate) fn resident_chunks(
    world: &mut World,
) -> BTreeSet<(BodyKey, game_engine::voxel::ChunkKey)> {
    if !world.contains_resource::<CompiledStreamSlot>() {
        return BTreeSet::new();
    }
    // 新版宿主由检查点保存整个活世界，不维护旧区块归属账本；所有带有效
    // 稳定身份与区块锚点的活主体都必须锁住当前区块，显式 Transient 除外。
    let mut pinned = BTreeSet::new();
    let mut anchors = world.query::<CompiledResidentAnchors>();
    for (stable, anchor, ownership) in anchors.iter(world) {
        if stable.0 == 0 || !anchor.is_valid() {
            continue;
        }
        if matches!(
            ownership,
            Some(crate::simulation_rules::SurvivalSaveOwnership::Transient)
        ) {
            continue;
        }
        pinned.insert((anchor.body, anchor.chunk));
    }
    pinned
}

/// 固定 [GameTickSet] 的全局顺序：驻留 → 流式 → 世界区块 → 玩法 → 存档。
///
/// 单独抽出来是为了让测试能只装探针系统验证顺序，而不必装配整条管线
/// （整条管线的系统在缺资源时会 panic）。
fn configure_tick_sets(app: &mut App) {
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
}

/// 渲染世界坐标（米，f32）→ 体局部 `LogicPos`（定点米）。
///
/// **过渡换算**：当前没有权威 `BodyPose`，只能从 `Transform` 反推；只在「体位于
/// 原点、无旋转 / 缩放」时成立（地形体就是这样），船体 / 多岛必须先做世界→体变换。
///
/// 落点吸附到体素网格（0.45 m）：f32 的 28.8 实际是 28.799999，正好落在块边界
/// （2 × 14.4 m）下方一点，不吸附会被 `chunk_of` 的向下取整算进前一块。f32 只出现
/// 在这一步，块归属仍由 `chunk_of` 用定点整数计算。
pub(crate) fn logic_pos_for_transform(pos: Vec3) -> LogicPos {
    let inv = FixedPoint::from_num(1) / DEFAULT_VOXEL_SIZE;
    let snap = |v: f32| (FixedPoint::from_num(v) * inv).round() * DEFAULT_VOXEL_SIZE;
    LogicPos(Vec3F::new(snap(pos.x), snap(pos.y), snap(pos.z)))
}

pub(crate) fn single_terrain_body(registry: &IslandRegistry) -> Option<BodyKey> {
    if registry.len() != 1 {
        return None;
    }
    registry.ids().next().map(BodyKey::from)
}

type MissingStreamingIdentity = Or<(
    Added<LocalPlayer>,
    Changed<BodyRef>,
    Without<BodyRef>,
    Without<Observer>,
    Without<LogicPos>,
)>;
type LocalStreamingPlayers<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Transform,
        Option<&'static BodyRef>,
        Option<&'static Observer>,
        Option<&'static LogicPos>,
    ),
    (With<LocalPlayer>, MissingStreamingIdentity),
>;

/// 补齐本地玩家的流式观察者身份。原点地形体不唯一时不自动选体。
fn attach_local_player_streaming(
    mut commands: Commands,
    config: Res<StreamingPlayerConfig>,
    registry: Res<IslandRegistry>,
    mut warned: Local<BTreeSet<Entity>>,
    players: LocalStreamingPlayers,
) {
    let Some(terrain_body) = single_terrain_body(&registry) else {
        for (entity, ..) in &players {
            if warned.insert(entity) {
                warn!(
                    "streaming: IslandRegistry 有 {} 个岛（需要恰好 1 个地形体），玩家 {entity:?} 暂不挂 Observer/BodyRef",
                    registry.len()
                );
            }
        }
        return;
    };

    for (entity, transform, body_ref, observer, logic) in &players {
        if observer.is_none() {
            commands.entity(entity).insert(Observer {
                radius: config.render_radius_chunks,
            });
        }
        if body_ref.is_none_or(|body| !body.0.is_valid()) {
            commands.entity(entity).insert(BodyRef(terrain_body));
        }
        if logic.is_none() {
            commands
                .entity(entity)
                .insert(logic_pos_for_transform(transform.translation));
        }
    }
}

fn sample_streaming_view_target(
    lod: Option<Res<VoxelLodHandle>>,
    dev: Option<Res<ObserverDrivenStreamingPlayer>>,
    read_only: Option<Res<ReadOnlySession>>,
    mut target: ResMut<StreamingViewTarget>,
) {
    if dev.is_none() && read_only.is_none() {
        return;
    }
    let span =
        DEFAULT_VOXEL_SIZE.to_num::<f64>() * f64::from(game_engine::voxel::chunk_voxels_per_axis());
    target.0 = lod
        .as_deref()
        .and_then(observer_position)
        .map(Vec3::from_array)
        .filter(|pos| grid_floor(pos.as_dvec3(), span).is_some());
}

type StreamingView = Or<(With<LocalPlayer>, With<PassiveStreamingView>)>;

fn sync_streaming_view_anchors(
    target: Res<StreamingViewTarget>,
    mut views: Query<(&Transform, &mut LogicPos), StreamingView>,
) {
    for (transform, mut logic) in &mut views {
        let next = logic_pos_for_transform(target.0.unwrap_or(transform.translation));
        if logic.0 != next.0 {
            *logic = next;
        }
    }
}

type ObserverPlayers<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        &'static ActorFootprint,
        &'static BodyRef,
        &'static mut Velocity,
        Option<&'static mut game_engine::voxel::LinearVelocity>,
    ),
    With<LocalPlayer>,
>;

/// 开发用瞬移没有中间路径；只允许放到已就绪的落点，不影响正式玩家。
fn follow_observer_streaming_player(
    target: Res<StreamingViewTarget>,
    mut gate: ActorMotionGate,
    mut players: ObserverPlayers,
) {
    let Some(target) = target.0 else { return };
    for (mut transform, footprint, body, mut velocity, physics_velocity) in &mut players {
        if gate.allows(Some(footprint), Some(body), target, target) {
            transform.translation = target;
            velocity.linear = Vec3::ZERO;
            if let Some(mut velocity) = physics_velocity {
                *velocity = game_engine::voxel::LinearVelocity::ZERO;
            }
        }
    }
}

/// 读当前 observer 覆写值（[VoxelLodHandle] 内部锁，poison 用 into_inner）。
fn observer_position(handle: &VoxelLodHandle) -> Option<[f32; 3]> {
    match handle.0.lock() {
        Ok(runtime) => runtime.observer,
        Err(poisoned) => poisoned.into_inner().observer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};

    use game_engine::identity::{StableEntityId, StableIdPlugin, StableIdWorldExt};
    use game_engine::residency::{
        BodyRef, ChunkAnchor, ChunkReached, LogicPos, Observer, ResidencyTable,
    };
    use game_engine::save::{PersistPlugin, SaveConfig, SavePlugin, SaveStore};
    use game_engine::streaming::voxel::{ChunkPersistence, GenState};
    use game_engine::streaming::{KeyedStateTable, LoadResult, PendingUnloads, StreamProvider};
    use game_engine::voxel::{chunk_key, VoxVolume};

    use crate::input::control::LocalPlayer;
    use crate::voxel::stream::{
        ChunkEntities, ChunkWillUnload, PendingUnload, RenderGroups, StreamStats,
    };
    use crate::voxel::terrain::{
        TerrainConfig, TerrainGroups, TerrainMode, TerrainPlugin, TerrainStats, VoxelLodHandle,
        VoxelLodRuntime,
    };
    use crate::voxel::{
        FeaturePlugin, TreeFeature, WorldFeature, WorldFeatureAppExt, WorldFeatureRegistry,
    };
    use crate::world::chunk::RegionIndex;
    use crate::world::{IslandRegistry, WorldPlugin};

    /// 地形测试 App：半径 0 / max_lod 0（9 个基础子块），debug 下也足够便宜。
    ///
    /// 不插 TerrainMode 等价于 Eager；需要 Streaming 时显式插入。
    fn terrain_app(mode: Option<TerrainMode>, with_pipeline: bool) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(WorldPlugin);
        app.add_plugins(GameVoxelPlugin);
        app.insert_resource(TerrainConfig {
            radius_blocks: 0,
            max_lod: 0,
            ..TerrainConfig::default()
        });
        if let Some(mode) = mode {
            app.insert_resource(mode);
        }
        app.add_plugins(TerrainPlugin);
        if with_pipeline {
            app.add_plugins(StreamingWorldPlugin);
        }
        // 只用 app.update() 的测试必须显式 finish，Avian 在 Plugin::finish 注册诊断资源。
        app.finish();
        app.cleanup();
        app
    }

    /// 世界里唯一带 VoxVolume 的地形根实体。
    fn only_volume(app: &mut App) -> &VoxVolume {
        let world = app.world_mut();
        let mut query = world.query_filtered::<Entity, With<VoxVolume>>();
        let entities: Vec<Entity> = query.iter(world).collect();
        assert_eq!(entities.len(), 1, "世界里应恰有一个地形体素实体");
        world
            .get::<VoxVolume>(entities[0])
            .expect("地形根实体必须带 VoxVolume")
    }

    #[test]
    fn read_only_streaming_keeps_observation_without_dev_follow() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(WorldPlugin);
        app.add_plugins(GameVoxelPlugin);
        app.insert_resource(TerrainConfig {
            radius_blocks: 0,
            max_lod: 0,
            ..TerrainConfig::default()
        });
        app.insert_resource(TerrainMode::Streaming);
        app.insert_resource(ReadOnlySession);
        app.add_plugins(TerrainPlugin);
        app.add_plugins(StreamingWorldPlugin);
        app.finish();
        app.cleanup();
        app.insert_resource(VoxelLodHandle(Arc::new(Mutex::new(VoxelLodRuntime {
            observer: Some([10.0, 0.0, 0.0]),
            config: None,
        }))));
        app.update();

        let view = {
            let world = app.world_mut();
            world
                .spawn((
                    PassiveStreamingView,
                    Transform::from_xyz(0.0, 0.0, 0.0),
                    logic_pos_for_transform(Vec3::ZERO),
                ))
                .id()
        };
        app.world_mut().run_schedule(FixedUpdate);

        assert_eq!(
            app.world()
                .get::<LogicPos>(view)
                .expect("只读视图必须保留逻辑位置")
                .0,
            logic_pos_for_transform(Vec3::new(10.0, 0.0, 0.0)).0,
            "只读流式仍需把 LOD 观察者位置同步到观察视图"
        );
    }

    #[test]
    fn streaming_boot_without_save_creates_empty_terrain() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        app.update();

        // 先拿实体，再读卷：空容器里一个块都没有。
        let world = app.world_mut();
        let mut query = world.query_filtered::<Entity, With<VoxVolume>>();
        let entities: Vec<Entity> = query.iter(world).collect();
        assert_eq!(entities.len(), 1, "世界里应恰有一个地形体素实体");
        let entity = entities[0];
        assert_eq!(
            world
                .get::<VoxVolume>(entity)
                .expect("带 VoxVolume")
                .chunk_count(),
            0,
            "Streaming 地形 Startup 不能生成任何块"
        );
        assert!(
            world.get::<StableEntityId>(entity).is_some(),
            "地形根实体必须有正式 body 身份"
        );
        assert_eq!(
            world.resource::<IslandRegistry>().len(),
            1,
            "岛屿注册表必须有且只有地形这一个岛"
        );

        let stats = *world.resource::<TerrainStats>();
        assert_eq!(stats.chunks, 0);
        assert_eq!(stats.blocks, 0);
        assert_eq!(stats.groups, 0);
        assert_eq!(stats.lod_blocks, [0; 4]);
        assert_eq!(stats.lod_groups, [0; 4]);
        assert_eq!(stats.skipped_empty, 0);
        assert!(world.resource::<TerrainGroups>().is_empty());
    }

    #[test]
    fn streaming_boot_seeds_new_world_from_terrain_config() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        app.insert_resource(TerrainConfig {
            seed: 0x5EED,
            ..TerrainConfig::default()
        });
        app.update();

        assert_eq!(
            app.world().resource::<WorldSeed>().0,
            0x5EED,
            "新世界的种子必须来自 TerrainConfig.seed，否则流式生成与配置脱节"
        );
    }

    #[test]
    fn streaming_world_plugin_registers_messages_and_resources() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(GameVoxelPlugin);
        app.add_plugins(StreamingWorldPlugin);

        let world = app.world();
        assert!(world.contains_resource::<Messages<ChunkReached>>());
        assert!(world.contains_resource::<Messages<ChunkWillUnload>>());
        assert!(world.contains_resource::<Messages<ChunkEntities>>());
        assert!(world.contains_resource::<ResidencyTable>());
        assert!(world.contains_resource::<KeyedStateTable<
            (game_engine::body_key::BodyKey, game_engine::voxel::ChunkKey),
            GenState,
        >>());
        assert!(world.contains_resource::<RegionIndex>());
        assert!(world.contains_resource::<PendingUnloads<
            (game_engine::body_key::BodyKey, game_engine::voxel::ChunkKey),
            PendingUnload,
        >>());

        assert!(
            !world.contains_resource::<SaveStore>(),
            "无盘流式模块计划不得安装存档层"
        );
        assert!(
            !app.is_plugin_added::<PersistPlugin>(),
            "无盘流式模块计划不得安装旧 PersistPlugin"
        );
        let lookup = world
            .resource::<ChunkPersistence>()
            .load((BodyKey::new(StableEntityId(1)), chunk_key(0, 0, 0)));
        assert_eq!(
            lookup,
            LoadResult::Miss,
            "默认 ChunkPersistence 必须是 Miss"
        );

        // 世界物体：默认注册了那棵树，注册表必须带它的 TYPE_ID。
        let features = world.resource::<WorldFeatureRegistry>();
        assert!(
            features.contains(TreeFeature::TYPE_ID),
            "StreamingWorldPlugin 应注册默认的 TreeFeature"
        );
        assert_eq!(features.len(), 1, "默认只注册树一个世界物体");
    }

    #[test]
    fn streaming_world_plugin_does_not_install_legacy_save_layer() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(GameVoxelPlugin);
        app.add_plugins(StreamingWorldPlugin);

        assert!(!app.world().contains_resource::<SaveStore>());
        assert!(app.world().get_resource::<SaveConfig>().is_none());
        assert!(!app.is_plugin_added::<PersistPlugin>());
        assert!(!app.is_plugin_added::<SavePlugin>());
        assert!(app
            .world()
            .get_resource::<game_engine::simulation::SimulationState>()
            .is_none());
        assert!(!app
            .world()
            .contains_resource::<crate::simulation_rules::CompiledSurvivalHost>());
    }

    #[test]
    fn streaming_world_plugin_does_not_reregister_tree() {
        // 上层先装 FeaturePlugin 并注册树，本插件再加一次不能 panic
        // （register_world_feature 撞 TYPE_ID 会 panic，所以必须先判重）。
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(GameVoxelPlugin);
        app.add_plugins(FeaturePlugin);
        app.register_world_feature::<TreeFeature>();
        app.add_plugins(StreamingWorldPlugin);

        let features = app.world().resource::<WorldFeatureRegistry>();
        assert_eq!(features.len(), 1);
        assert!(features.contains(TreeFeature::TYPE_ID));
    }

    #[derive(Resource, Default)]
    struct Probe(Vec<&'static str>);

    fn probe_residency(mut probe: ResMut<Probe>) {
        probe.0.push("Residency");
    }

    fn probe_streaming(mut probe: ResMut<Probe>) {
        probe.0.push("Streaming");
    }

    fn probe_world_chunk(mut probe: ResMut<Probe>) {
        probe.0.push("WorldChunk");
    }

    fn probe_gameplay(mut probe: ResMut<Probe>) {
        probe.0.push("Gameplay");
    }

    fn probe_save(mut probe: ResMut<Probe>) {
        probe.0.push("Save");
    }

    #[test]
    fn tick_set_order_is_chained() {
        // 只装探针：不装任何会因缺资源 panic 的插件，只验证 configure_sets 本身。
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<Probe>();
        configure_tick_sets(&mut app);

        app.add_systems(FixedUpdate, probe_residency.in_set(GameTickSet::Residency));
        app.add_systems(FixedUpdate, probe_streaming.in_set(GameTickSet::Streaming));
        app.add_systems(
            FixedUpdate,
            probe_world_chunk.in_set(GameTickSet::WorldChunk),
        );
        app.add_systems(FixedUpdate, probe_gameplay.in_set(GameTickSet::Gameplay));
        app.add_systems(FixedUpdate, probe_save.in_set(GameTickSet::Save));

        app.world_mut().run_schedule(FixedUpdate);

        assert_eq!(
            app.world().resource::<Probe>().0,
            vec!["Residency", "Streaming", "WorldChunk", "Gameplay", "Save"],
            "GameTickSet 必须按 驻留→流式→世界区块→玩法→存档 排序"
        );
    }

    #[test]
    fn streaming_mode_does_not_stream_without_requests() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        // 没有 Real/Observer，就没有驻留请求；旧 LOD 流式系统也不应注册。
        for _ in 0..5 {
            app.update();
        }
        assert_eq!(
            only_volume(&mut app).chunk_count(),
            0,
            "没有请求时流式管线不应偷偷生成任何块"
        );
    }

    #[test]
    fn player_becomes_observer_anchored_to_terrain_body() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        app.update();

        let (player, _) = app
            .world_mut()
            .spawn_stable((LocalPlayer, Transform::from_xyz(0.0, 0.0, 0.0)));
        app.world_mut().run_schedule(FixedUpdate);

        let terrain_body = {
            let world = app.world();
            let registry = world.resource::<IslandRegistry>();
            assert_eq!(registry.len(), 1, "测试地形必须恰好是一个岛");
            BodyKey::from(registry.ids().next().expect("唯一岛必须有 id"))
        };

        let world = app.world();
        let observer = world
            .get::<Observer>(player)
            .expect("玩家第一 tick 就必须是 Observer");
        assert_eq!(observer.radius, 2, "默认渲染半径来自 StreamingPlayerConfig");
        assert_eq!(
            world.get::<BodyRef>(player).expect("玩家必须挂 BodyRef").0,
            terrain_body,
            "玩家应锚到唯一地形体"
        );
        let anchor = world
            .get::<ChunkAnchor>(player)
            .expect("Observer 的 #[require] 必须补 ChunkAnchor");
        assert!(anchor.is_valid(), "锚点必须已经解析出 body");
        assert_eq!(anchor.body, terrain_body);
        assert_eq!(anchor.chunk, chunk_key(0, 0, 0), "原点玩家在 (0,0,0) 块");

        // 幂等：第二 tick 不再重复插入，锚点也不漂移。
        app.world_mut().run_schedule(FixedUpdate);
        let world = app.world();
        assert_eq!(
            world
                .get::<Observer>(player)
                .expect("Observer 不能消失")
                .radius,
            2
        );
        assert_eq!(
            world.get::<BodyRef>(player).expect("BodyRef 不能消失").0,
            terrain_body
        );
        assert_eq!(
            world
                .get::<ChunkAnchor>(player)
                .expect("ChunkAnchor 不能消失")
                .chunk,
            chunk_key(0, 0, 0),
            "静止玩家第二 tick 的锚点不能变化"
        );
    }

    #[test]
    fn player_requests_load_render_chunks() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        app.update();

        app.world_mut()
            .spawn_stable((LocalPlayer, Transform::from_xyz(0.0, 0.0, 0.0)));
        // 半径 2 的球约 33 块，流式预算 8 块/tick；留足余量等全部结算。
        for _ in 0..16 {
            app.world_mut().run_schedule(FixedUpdate);
        }

        assert!(
            only_volume(&mut app).chunk_count() > 0,
            "Observer 必须把 Render 请求送进流式层并装块"
        );

        let world = app.world();
        let stats = world.resource::<StreamStats>();
        assert!(stats.generated > 0, "生成路径必须真的产出区块");
        assert!(stats.render_groups > 0, "统计数据也应记录存活分组");

        let groups = world.resource::<RenderGroups>();
        assert!(!groups.0.is_empty(), "RenderGroups 不能为空");
        assert!(
            groups.0.values().all(|entity| world
                .get::<crate::presentation::VoxChunkGroupRaw>(*entity)
                .is_some()),
            "每个到达 Render 的块都必须有存活的分组实体（全空气块也有 0 矩形载荷）"
        );
    }

    #[test]
    fn logic_pos_follows_transform() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        app.update();

        let (player, _) = app
            .world_mut()
            .spawn_stable((LocalPlayer, Transform::from_xyz(0.0, 0.0, 0.0)));
        app.world_mut().run_schedule(FixedUpdate);

        app.world_mut()
            .entity_mut(player)
            .get_mut::<Transform>()
            .expect("玩家必须有 Transform")
            .translation = Vec3::new(28.8, 0.0, 0.0);
        app.world_mut().run_schedule(FixedUpdate);

        let world = app.world();
        let anchor = world.get::<ChunkAnchor>(player).expect("玩家必须已锚定");
        assert_eq!(anchor.chunk.x, 2, "28.8 m = 64 体素 = 第 2 块（0 起算）");
        let logic = world.get::<LogicPos>(player).expect("玩家必须有 LogicPos");
        // LogicPos 在本仓库按体局部米存放（chunk_of 的块边 = 0.45 * 32 米），
        // 换算回体素应为 64。
        assert_eq!(
            (logic.0.x / DEFAULT_VOXEL_SIZE).round().to_num::<i64>(),
            64,
            "28.8 m / 0.45 m 每体素 = 64 体素"
        );
    }

    #[test]
    fn player_without_terrain_body_is_not_anchored() {
        let mut app = terrain_app(Some(TerrainMode::Streaming), true);
        app.update();
        app.world_mut().resource_mut::<IslandRegistry>().clear();

        let (player, _) = app
            .world_mut()
            .spawn_stable((LocalPlayer, Transform::from_xyz(0.0, 0.0, 0.0)));
        for _ in 0..3 {
            app.world_mut().run_schedule(FixedUpdate);
        }

        let world = app.world();
        assert!(
            world.get::<Observer>(player).is_none(),
            "没有地形体时不能瞎挂 Observer"
        );
        assert!(
            world.get::<BodyRef>(player).is_none(),
            "没有地形体时不能瞎写 BodyRef"
        );
    }
}
