//! 显式新版单地形流式权威 App 构造入口（RFC §7.4 / M7）。
//!
//! 本模块只提供显式的 `create` / `open`：
//! - 先用无体素编译生存 profile 安装可信 API4 宿主，再显式补装 `GameVoxelPlugin`、
//!   世界语义资源与编译流式模块子集；
//! - 不安装旧 `PersistPlugin` / `SavePlugin`，也不安装旧
//!   `StreamingWorldPlugin`（其传统存档引导与落盘装配已删除）；
//! - `create` 只创建唯一稳定地形体、绑定点新一代 `SurvivalSlot` 并完成首次保存；
//! - `open` 只从已有新槽位恢复：缺失、损坏或旧格式目录一律拒绝，绝不自动回退建档；
//! - `VoxelCheckpointConfig` 与 `TerrainConfig` / `WorldSeed` / `VoxelStreamConfig`
//!   绑定同一份真实 seed、生成器版本与 biome，恢复时身份不符由检查点直接拒绝。
//! - `create_with_plugins` / `open_with_plugins` 在候选 App 装配末尾、`finish` 前执行
//!   可选宿主插件回调（如 RepliconPlugins / CompiledNet*）；回调只能安装插件、资源
//!   与系统，**禁止提前出生地形/玩家等实体，也禁止启动旧持久化/启动加载**，否则会
//!   破坏候选纯净性；回调失败原样透传并在触碰槽位前返回。
//!
//! 旧档迁移不在本模块范围内；旧 `world.meta` 目录会被明确拒绝且保持原样。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bevy::app::PluginsState;
use bevy::prelude::*;
use game_engine::identity::{StableEntityId, StableEntityIndex, StableIdWorldExt};
use game_engine::math::Vec3F;
use game_engine::snapshot::SlotError;

use crate::app::CoreGameBuilder;
use crate::bevy_backend::compiled_survival::{COMPILED_SURVIVAL_HZ, COMPILED_SURVIVAL_PROFILE};
use crate::mods::default_core_mods;
use crate::simulation_rules::slot::{SurvivalSlot, SurvivalSlotError};
use crate::simulation_rules::{UnloadedVoxelEdits, VoxelCheckpointConfig};
use crate::static_data::voxel::{BiomeId, DEFAULT_BIOME, DEFAULT_VOXEL_SIZE};
use crate::voxel::body::attach_island_entity;
use crate::voxel::stream::VoxelStreamConfig;
use crate::voxel::terrain::TerrainConfig;
use crate::voxel::{GameVoxelPlugin, VoxVolume};
use crate::world::{IslandId, IslandRegistry, WorldRng, WorldSeed};

/// 新版单地形流式权威 App 的显式生成身份。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompiledStreamingConfig {
    /// 真实世界生成种子。
    pub seed: u64,
    /// 真实地形生成器版本。
    pub generator_version: u32,
    /// 地形生物群系。
    pub biome: BiomeId,
}

impl CompiledStreamingConfig {
    /// 构造只含种子与生成器版本的配置（默认生物群系）。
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

    fn terrain_config(self) -> TerrainConfig {
        TerrainConfig {
            radius_blocks: 0,
            max_lod: 0,
            seed: self.seed,
            biome: self.biome,
        }
    }
}

/// 编译流式 App 构造/恢复失败。
#[derive(Debug)]
pub enum CompiledStreamingError {
    /// 无体素编译 profile 准备失败。
    Prepare(String),
    /// `PreparedGame::install_compiled_survival` 安装失败。
    Install { code: &'static str, message: String },
    /// 新一代 `SurvivalSlot` 创建/读取/恢复失败。
    Slot(SurvivalSlotError),
    /// 目标目录是旧 `world.meta` 存档或非新版槽目录；绝不迁移或覆盖。
    LegacyArchive(String),
    /// 编译流式槽桥接安装失败。
    Stream(String),
    /// 单地形体创建、恢复或身份索引重关联失败。
    Terrain(String),
    /// 调用方宿主插件回调安装失败。
    Plugins(String),
}

impl CompiledStreamingError {
    /// 稳定错误码，供上层按 code 分支。
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Prepare(_) => "compiled_streaming.prepare",
            Self::Install { .. } => "compiled_streaming.install",
            Self::Slot(_) => "compiled_streaming.slot",
            Self::LegacyArchive(_) => "compiled_streaming.legacy_archive",
            Self::Stream(_) => "compiled_streaming.stream",
            Self::Terrain(_) => "compiled_streaming.terrain",
            Self::Plugins(_) => "compiled_streaming.plugins",
        }
    }
}

impl std::fmt::Display for CompiledStreamingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prepare(message) => write!(f, "编译流式世界准备失败：{message}"),
            Self::Install { code, message } => {
                write!(f, "编译流式生存宿主安装失败（{code}）：{message}")
            }
            Self::Slot(error) => write!(f, "编译流式槽位失败：{error}"),
            Self::LegacyArchive(path) => write!(
                f,
                "拒绝旧存档或非新版快照槽目录 {path}；不自动回退建档、不迁移旧格式"
            ),
            Self::Stream(message) => write!(f, "编译流式槽桥接失败：{message}"),
            Self::Terrain(message) => write!(f, "单地形体装配失败：{message}"),
            Self::Plugins(message) => write!(f, "宿主插件安装失败：{message}"),
        }
    }
}

impl std::error::Error for CompiledStreamingError {}

impl From<SurvivalSlotError> for CompiledStreamingError {
    fn from(error: SurvivalSlotError) -> Self {
        Self::Slot(error)
    }
}

/// 创建一个全新的单地形流式权威 App 并绑定新格式槽位。
///
/// 等价的空宿主插件回调版本见 [`create_with_plugins`]。
///
/// 只有尚无槽位清单的目标目录可创建；已有旧档（`world.meta`）或非专用目录拒绝，
/// 且不修改磁盘。地形体是唯一稳定实体，不运行旧启动系统；装配完成后立即写入
/// 首代槽位，保证即使从未卸载也能直接重开。
pub fn create(
    root: impl Into<PathBuf>,
    config: CompiledStreamingConfig,
) -> Result<App, CompiledStreamingError> {
    create_with_plugins(root, config, |_| Ok(()))
}

/// 与 [`create`] 相同，但在候选 App 装配末尾、`finish` 前执行宿主插件回调。
///
/// 回调用于安装 `RepliconPlugins` / `CompiledNet*` 等需要在 `finish` 前登记插件的
/// 宿主扩展；不得提前出生地形/玩家等实体，也不得启动旧持久化或旧启动读档。
/// 回调返回错误时原样透传为 [`CompiledStreamingError::Plugins`]，且在创建槽位前
/// 返回，不改动目标目录。
pub fn create_with_plugins<F>(
    root: impl Into<PathBuf>,
    config: CompiledStreamingConfig,
    install_plugins: F,
) -> Result<App, CompiledStreamingError>
where
    F: FnOnce(&mut App) -> Result<(), String>,
{
    let root = root.into();
    reject_legacy_archive(&root)?;
    let mut app = build_candidate(config, install_plugins)?;
    settle_plugins(&mut app);
    let slot = SurvivalSlot::create(&root, app.world_mut())
        .map_err(|error| map_slot_error(&root, error))?;
    spawn_terrain_body(app.world_mut(), config)?;
    crate::voxel::stream::install_compiled_stream_slot(&mut app, slot)
        .map_err(CompiledStreamingError::Stream)?;
    crate::voxel::stream::save_compiled_stream(app.world_mut())
        .map_err(CompiledStreamingError::Stream)?;
    Ok(app)
}

/// 只从已有新格式槽位恢复单地形流式权威 App。
///
/// 等价的空宿主插件回调版本见 [`open_with_plugins`]。
///
/// 缺失目录、旧档/非专用目录、损坏槽位、生成身份不符或体素模块异常一律拒绝；
/// 不自动创建新世界，也不重复出生地形或已恢复实体。
pub fn open(
    root: impl Into<PathBuf>,
    config: CompiledStreamingConfig,
) -> Result<App, CompiledStreamingError> {
    open_with_plugins(root, config, |_| Ok(()))
}

/// 与 [`open`] 相同，但在候选 App 装配末尾、`finish` 前执行宿主插件回调。
///
/// 回调安装的插件在 [`SurvivalSlot::open`] 的候选 `finish`/`cleanup` 前完成登记；
/// 不得提前出生地形/玩家等实体或启动旧存档读写，候选必须保持纯净以接受检查点
/// 恢复。回调返回错误时原样透传为 [`CompiledStreamingError::Plugins`]，且在触碰
/// 槽位前返回，槽位文件保持不变。
pub fn open_with_plugins<F>(
    root: impl Into<PathBuf>,
    config: CompiledStreamingConfig,
    install_plugins: F,
) -> Result<App, CompiledStreamingError>
where
    F: FnOnce(&mut App) -> Result<(), String>,
{
    let root = root.into();
    reject_legacy_archive(&root)?;
    if !root.exists() {
        return Err(CompiledStreamingError::Slot(SurvivalSlotError::SlotMissing));
    }
    let candidate = build_candidate(config, install_plugins)?;
    let (mut app, _dynamic, slot) =
        SurvivalSlot::open(&root, candidate).map_err(|error| map_slot_error(&root, error))?;
    reattach_terrain_body(app.world_mut(), config)?;
    crate::voxel::stream::install_compiled_stream_slot(&mut app, slot)
        .map_err(CompiledStreamingError::Stream)?;
    settle_plugins(&mut app);
    Ok(app)
}

fn reject_legacy_archive(root: &Path) -> Result<(), CompiledStreamingError> {
    if root.join("world.meta").exists() {
        return Err(CompiledStreamingError::LegacyArchive(
            root.display().to_string(),
        ));
    }
    Ok(())
}

fn map_slot_error(root: &Path, error: SurvivalSlotError) -> CompiledStreamingError {
    match error {
        SurvivalSlotError::Slot(SlotError::NotDedicated) => {
            CompiledStreamingError::LegacyArchive(root.display().to_string())
        }
        other => CompiledStreamingError::Slot(other),
    }
}

fn build_candidate<F>(
    config: CompiledStreamingConfig,
    install_plugins: F,
) -> Result<App, CompiledStreamingError>
where
    F: FnOnce(&mut App) -> Result<(), String>,
{
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Time::<Fixed>::from_hz(COMPILED_SURVIVAL_HZ));

    let prepared = CoreGameBuilder::new(default_core_mods(), &BTreeMap::new())
        .profile(COMPILED_SURVIVAL_PROFILE)
        .try_prepare()
        .map_err(|error| CompiledStreamingError::Prepare(error.to_string()))?;
    prepared
        .install_compiled_survival(&mut app)
        .map_err(|error| CompiledStreamingError::Install {
            code: error.code(),
            message: error.to_string(),
        })?;

    install_terrain_stream(&mut app, config);
    install_plugins(&mut app).map_err(CompiledStreamingError::Plugins)?;
    Ok(app)
}

/// 只负责流式地形装配。宿主单独选择持久化方式及表现插件。
pub(crate) fn install_terrain_stream(app: &mut App, config: CompiledStreamingConfig) {
    app.init_resource::<IslandRegistry>()
        .insert_resource(WorldSeed(config.seed))
        .insert_resource(WorldRng::from_seed(config.seed))
        .add_plugins(GameVoxelPlugin);
    app.insert_resource(config.terrain_config());
    app.insert_resource(VoxelStreamConfig {
        generator_version: config.generator_version,
        ..VoxelStreamConfig::default()
    });
    app.insert_resource(
        VoxelCheckpointConfig::new(config.seed, config.generator_version).with_biome(config.biome),
    );
    app.init_resource::<UnloadedVoxelEdits>();

    super::modules::install_compiled_streaming_plan(app);
}

pub(crate) fn spawn_terrain_body(
    world: &mut World,
    config: CompiledStreamingConfig,
) -> Result<(), CompiledStreamingError> {
    if world
        .iter_entities()
        .any(|entity| entity.contains::<VoxVolume>())
    {
        return Err(CompiledStreamingError::Terrain(
            "新建世界前已存在 VoxVolume，拒绝重复出生地形".into(),
        ));
    }
    let volume = VoxVolume::new(DEFAULT_VOXEL_SIZE);
    let entity = world
        .spawn((
            volume,
            game_engine::voxel::VoxelCollider,
            game_engine::voxel::RigidBody::Static,
        ))
        .id();

    let stable = attach_island_entity(world, entity, Vec3F::ZERO, true, config.biome);
    let registry = world.resource::<IslandRegistry>();
    if registry.len() != 1 || !registry.contains(IslandId(stable.0)) {
        return Err(CompiledStreamingError::Terrain(
            "新建地形体未注册为唯一岛屿身份".into(),
        ));
    }
    let index = world.resource::<StableEntityIndex>();
    if index.entity(stable) != Some(entity) || index.id(entity) != Some(stable) {
        return Err(CompiledStreamingError::Terrain(
            "新建地形体稳定身份索引不一致".into(),
        ));
    }
    Ok(())
}

pub(crate) fn reattach_terrain_body(
    world: &mut World,
    config: CompiledStreamingConfig,
) -> Result<(), CompiledStreamingError> {
    let volumes: Vec<Entity> = {
        let mut query = world.query_filtered::<Entity, With<VoxVolume>>();
        query.iter(world).collect()
    };
    if volumes.len() != 1 {
        return Err(CompiledStreamingError::Terrain(format!(
            "恢复后必须恰好有一个地形 VoxVolume，实际为 {}",
            volumes.len()
        )));
    }
    let entity = volumes[0];
    let stable = *world.get::<StableEntityId>(entity).ok_or_else(|| {
        CompiledStreamingError::Terrain("恢复的地形 VoxVolume 缺少 StableEntityId".into())
    })?;
    if stable.0 == 0 {
        return Err(CompiledStreamingError::Terrain(
            "恢复的地形稳定 ID 不能为 0".into(),
        ));
    }
    world.entity_mut(entity).insert((
        game_engine::voxel::RigidBody::Static,
        game_engine::voxel::VoxelCollider,
    ));
    // 检查点恢复只装 VoxVolume 组件；这里补回岛屿注册表与稳定身份索引。
    attach_island_entity(world, entity, Vec3F::ZERO, true, config.biome);
    world.rebuild_stable_index();
    let registry = world.resource::<IslandRegistry>();
    if registry.len() != 1 || !registry.contains(IslandId(stable.0)) {
        return Err(CompiledStreamingError::Terrain(
            "恢复的地形体未重新关联唯一岛屿身份".into(),
        ));
    }
    let index = world.resource::<StableEntityIndex>();
    if index.entity(stable) != Some(entity) || index.id(entity) != Some(stable) {
        return Err(CompiledStreamingError::Terrain(
            "恢复的地形体稳定身份索引不一致".into(),
        ));
    }
    Ok(())
}

/// 完成插件构建；清理后仍可 `add_systems`（Bevy 只禁止 cleanup/finish 后
/// `add_plugins`，`Last` 流式槽系统由 `install_compiled_stream_slot` 动态追加）。
fn settle_plugins(app: &mut App) {
    match app.plugins_state() {
        PluginsState::Adding | PluginsState::Ready => {
            app.finish();
            app.cleanup();
        }
        PluginsState::Finished => app.cleanup(),
        PluginsState::Cleaned => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeSet;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use bevy::math::IVec3;
    use game_engine::body_key::BodyKey;
    use game_engine::identity::StableIdWorldExt;
    use game_engine::residency::{
        BodyRef, ChunkAnchor, RequestGeneration, Residency, ResidencyChanged, ResidencyTable,
    };
    use game_engine::save::{PersistPlugin, SavePlugin, SaveStore};
    use game_engine::snapshot::SnapshotSlotStore;
    use game_engine::streaming::PendingUnloads;
    use game_engine::voxel::{
        body_voxel, chunk_content_hash, chunk_voxels_per_axis, set_voxel_for, ChunkKey, MaxDepth,
        VoxOpsRead, VoxOpsWrite, VoxTree, VoxelBox, VoxelDirtySet, VoxelInterner, CHUNK_DEPTH,
    };

    use crate::input::control::LocalPlayer;
    use crate::simulation_rules::{CompiledSurvivalHost, SurvivalSaveOwnership};
    use crate::static_data::voxel::{AIR_BLOCK, DIRT_BLOCK, GRASS_BLOCK, STONE_BLOCK};
    use crate::voxel::stream::{CompiledStreamSlot, PendingUnload, StreamStats, VoxelStreamConfig};
    use crate::world::{StreamingWorldPlugin, WorldPlugin};

    const SEED: u64 = 0x51EE_D700_7007;
    const GENERATOR_VERSION: u32 = 7;
    const MATERIAL: u8 = 5;
    const EDIT_KEY: ChunkKey = ChunkKey::new(1, 0, -1);

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时钟早于 UNIX_EPOCH")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "voxeldustry-compiled-streaming-{tag}-{}-{nanos}-{}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&path).expect("创建临时目录");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config() -> CompiledStreamingConfig {
        CompiledStreamingConfig::new(SEED, GENERATOR_VERSION)
    }

    #[derive(bevy::prelude::Resource, Default)]
    struct HostPluginPhase {
        built: bool,
        finished: bool,
        cleaned: bool,
    }

    struct HostTimingPlugin;

    impl bevy::prelude::Plugin for HostTimingPlugin {
        fn build(&self, app: &mut App) {
            app.init_resource::<HostPluginPhase>();
            app.world_mut().resource_mut::<HostPluginPhase>().built = true;
        }

        fn finish(&self, app: &mut App) {
            app.world_mut().resource_mut::<HostPluginPhase>().finished = true;
        }

        fn cleanup(&self, app: &mut App) {
            app.world_mut().resource_mut::<HostPluginPhase>().cleaned = true;
        }
    }

    fn install_host_timing_plugin(app: &mut App) -> Result<(), String> {
        app.add_plugins(HostTimingPlugin);
        Ok(())
    }

    fn only_terrain(world: &mut World) -> (Entity, StableEntityId) {
        let mut query = world.query_filtered::<Entity, With<VoxVolume>>();
        let entities: Vec<Entity> = query.iter(world).collect();
        assert_eq!(entities.len(), 1, "必须恰好有一个地形 VoxVolume");
        let entity = entities[0];
        let stable = *world
            .get::<StableEntityId>(entity)
            .expect("地形体必须有 StableEntityId");
        (entity, stable)
    }

    fn install_edit(world: &mut World, entity: Entity, body: BodyKey, key: ChunkKey, material: u8) {
        world.resource_scope::<VoxelInterner, _>(|world, mut interner| {
            let mut entity_mut = world.entity_mut(entity);
            let mut volume = entity_mut.get_mut::<VoxVolume>().expect("地形 VoxVolume");
            let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
            tree.set(interner.inner_mut(), IVec3::new(1, 2, 3), material);
            volume.insert_chunk(key, tree);
        });
        world
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(body), key, VoxelBox::FULL);
    }

    fn material_at(world: &mut World, entity: Entity, key: ChunkKey) -> Option<u8> {
        world.resource_scope::<VoxelInterner, _>(|world, interner| {
            let volume = world.get::<VoxVolume>(entity)?;
            let tree = volume.get_chunk(&key)?;
            tree.get(interner.inner(), IVec3::new(1, 2, 3))
        })
    }

    fn save_through_unload(app: &mut App, body: BodyKey) {
        app.world_mut()
            .resource_mut::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .register(
                (body, EDIT_KEY),
                PendingUnload {
                    from: Residency::Data,
                    generation: RequestGeneration::NONE,
                },
            );
        app.world_mut().run_schedule(Last);
        assert!(
            app.world()
                .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
                .is_empty(),
            "新版流式保存成功后必须清掉 pending"
        );
    }

    fn save_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(dir).expect("读目录") {
                let path = entry.expect("目录项").path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    out.push((
                        path.strip_prefix(root).expect("相对路径").to_path_buf(),
                        fs::read(&path).expect("读文件"),
                    ));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn request_generated_chunk(app: &mut App, body: BodyKey, key: ChunkKey) {
        let generation = app
            .world()
            .get_resource::<ResidencyTable>()
            .map_or(RequestGeneration::NONE, |table| {
                table.partition_generation(body, key)
            });
        app.world_mut().write_message(ResidencyChanged {
            body,
            key,
            from: Residency::None,
            to: Residency::Data,
            generation,
        });
        for _ in 0..200 {
            app.world_mut().run_schedule(FixedUpdate);
            let (terrain, _) = only_terrain(app.world_mut());
            if app
                .world()
                .get::<VoxVolume>(terrain)
                .expect("地形 VoxVolume")
                .contains_chunk(&key)
            {
                return;
            }
        }
        panic!("区块 {key:?} 未在 200 tick 内生成");
    }

    fn edit_voxel(app: &mut App, body: BodyKey, voxel: [i32; 3], value: u8) {
        let (entity, _) = only_terrain(app.world_mut());
        let changed = app
            .world_mut()
            .resource_scope::<VoxelInterner, _>(|world, mut interner| {
                world.resource_scope::<VoxelDirtySet, _>(|world, mut dirty| {
                    let mut volume = world
                        .get_mut::<VoxVolume>(entity)
                        .expect("地形体必须带 VoxVolume");
                    set_voxel_for(
                        &mut volume,
                        &mut interner,
                        &mut dirty,
                        Some(body),
                        voxel,
                        value,
                    )
                })
            });
        assert_eq!(changed, Ok(true), "编辑 {voxel:?} 必须实际改变一格");
    }

    fn voxel_value(app: &mut App, key: ChunkKey, [x, y, z]: [i32; 3]) -> u8 {
        let entity = {
            let (terrain, _) = only_terrain(app.world_mut());
            terrain
        };
        let world = app.world();
        let interner = world.resource::<VoxelInterner>();
        world
            .get::<VoxVolume>(entity)
            .expect("地形 VoxVolume")
            .get_chunk(&key)
            .expect("读体素时区块必须已驻留")
            .get(interner.inner(), IVec3::new(x, y, z))
            .unwrap_or(AIR_BLOCK)
    }

    fn chunk_hash(app: &mut App, key: ChunkKey) -> u64 {
        let entity = {
            let (terrain, _) = only_terrain(app.world_mut());
            terrain
        };
        let world = app.world();
        let interner = world.resource::<VoxelInterner>();
        chunk_content_hash(
            interner.inner(),
            world
                .get::<VoxVolume>(entity)
                .expect("地形 VoxVolume")
                .get_chunk(&key)
                .expect("读哈希时区块必须已驻留"),
        )
    }

    fn save_pending_chunks(app: &mut App, body: BodyKey, keys: &[ChunkKey]) {
        for &key in keys {
            app.world_mut()
                .resource_mut::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
                .register(
                    (body, key),
                    PendingUnload {
                        from: Residency::Data,
                        generation: RequestGeneration::NONE,
                    },
                );
        }
        app.world_mut().run_schedule(Last);
        assert!(
            app.world()
                .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
                .is_empty(),
            "新版流式保存成功后必须清掉 pending"
        );
        crate::voxel::stream::save_compiled_stream(app.world_mut())
            .expect("保存卸载后的槽位与索引");
    }

    #[test]
    fn boundary_voxel_edits_survive_unload_reload_and_world_reopen() {
        const SEED: u64 = 0x00C0_FFEE;
        let cfg = CompiledStreamingConfig::new(SEED, 1);
        let dir = TempDir::new("boundary-voxel-edits");
        let mut app = create(dir.path(), cfg).expect("创建编译流式世界");
        let (_, stable) = only_terrain(app.world_mut());
        let body = BodyKey::new(stable);

        // 深层 y < 0 的相邻两块是石头；共享面横跨 body 坐标 x=-1 与 x=0。
        let left = ChunkKey::new(-1, -1, 0);
        let right = ChunkKey::new(0, -1, 0);
        let keys = [left, right];
        let edge = chunk_voxels_per_axis() - 1;
        let left_cell = [edge, 7, 11];
        let right_cell = [0, 7, 11];
        let left_edit = body_voxel(left, left_cell);
        let right_edit = body_voxel(right, right_cell);
        for key in keys {
            request_generated_chunk(&mut app, body, key);
        }
        let values = |app: &mut App| {
            [
                voxel_value(app, left, left_cell),
                voxel_value(app, right, right_cell),
                voxel_value(app, left, [edge, 7, 12]),
                voxel_value(app, right, [0, 7, 12]),
            ]
        };
        let hashes = |app: &mut App| [chunk_hash(app, left), chunk_hash(app, right)];
        assert_eq!(values(&mut app), [STONE_BLOCK; 4]);
        let baseline = hashes(&mut app);
        assert_eq!(app.world().resource::<StreamStats>().loaded_from_store, 0);

        // 先腾空左格再放置泥土，破坏紧邻的右格；两边各有一格未编辑对照。
        edit_voxel(&mut app, body, left_edit, AIR_BLOCK);
        edit_voxel(&mut app, body, left_edit, DIRT_BLOCK);
        edit_voxel(&mut app, body, right_edit, AIR_BLOCK);
        let edited_values = [DIRT_BLOCK, AIR_BLOCK, STONE_BLOCK, STONE_BLOCK];
        assert_eq!(values(&mut app), edited_values);
        let edited_hashes = hashes(&mut app);
        assert_ne!(edited_hashes[0], baseline[0]);
        assert_ne!(edited_hashes[1], baseline[1]);
        save_pending_chunks(&mut app, body, &keys);

        for key in keys {
            request_generated_chunk(&mut app, body, key);
        }
        assert_eq!(app.world().resource::<StreamStats>().loaded_from_store, 2);
        assert_eq!(app.world().resource::<StreamStats>().generated, 2);
        assert_eq!(values(&mut app), edited_values, "同会话回读");
        assert_eq!(hashes(&mut app), edited_hashes, "同会话回读");
        drop(app);

        // 新会话只从同一槽位打开并重新请求块，恢复编辑后的地形。
        let mut reopened = open(dir.path(), cfg).expect("打开新槽位应成功");
        let (_, restored_stable) = only_terrain(reopened.world_mut());
        assert_eq!(BodyKey::new(restored_stable), body);
        for key in keys {
            request_generated_chunk(&mut reopened, body, key);
        }
        assert_eq!(values(&mut reopened), edited_values, "新会话开档");
        assert_eq!(hashes(&mut reopened), edited_hashes, "新会话开档");

        // 再编辑之前被挖掉的右格；只卸载右块，左块的编辑也必须留在槽位。
        edit_voxel(&mut reopened, body, right_edit, GRASS_BLOCK);
        let second_values = [DIRT_BLOCK, GRASS_BLOCK, STONE_BLOCK, STONE_BLOCK];
        assert_eq!(values(&mut reopened), second_values);
        let second_hashes = hashes(&mut reopened);
        assert_eq!(second_hashes[0], edited_hashes[0]);
        assert_ne!(second_hashes[1], edited_hashes[1]);
        save_pending_chunks(&mut reopened, body, &[right]);
        drop(reopened);

        let mut reopened_again = open(dir.path(), cfg).expect("再次打开新槽位应成功");
        for key in keys {
            request_generated_chunk(&mut reopened_again, body, key);
        }
        assert_eq!(
            values(&mut reopened_again),
            second_values,
            "再编辑后重新开档"
        );
        assert_eq!(
            hashes(&mut reopened_again),
            second_hashes,
            "再编辑后重新开档"
        );
    }

    #[test]
    fn create_uses_explicit_identity_and_skips_legacy_persistence_and_startup() {
        let dir = TempDir::new("create");
        let config = config();
        let mut app = create(dir.path(), config).expect("显式创建编译流式世界应成功");

        {
            let world = app.world();
            assert!(world.contains_resource::<CompiledSurvivalHost>());
            assert!(world.contains_resource::<game_engine::simulation::SimulationState>());
            assert!(world.contains_resource::<CompiledStreamSlot>());
            assert!(world.contains_resource::<UnloadedVoxelEdits>());
            assert!(world.contains_resource::<Messages<game_engine::residency::ChunkReached>>());
            assert!(world.contains_resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>());
            assert!(app.is_plugin_added::<GameVoxelPlugin>());
            assert!(!app.is_plugin_added::<StreamingWorldPlugin>());
            assert!(!app.is_plugin_added::<WorldPlugin>());
            assert!(!app.is_plugin_added::<PersistPlugin>());
            assert!(!app.is_plugin_added::<SavePlugin>());
            assert!(!world.contains_resource::<SaveStore>());
            assert!(!world.contains_resource::<game_engine::save::SaveConfig>());

            let checkpoint = world.resource::<VoxelCheckpointConfig>();
            assert_eq!(
                (
                    checkpoint.seed,
                    checkpoint.generator_version,
                    checkpoint.biome
                ),
                (SEED, GENERATOR_VERSION, config.biome)
            );
            let terrain = world.resource::<TerrainConfig>();
            assert_eq!((terrain.seed, terrain.biome), (SEED, config.biome));
            assert_eq!(world.resource::<WorldSeed>().0, SEED);
            assert_eq!(
                world.resource::<VoxelStreamConfig>().generator_version,
                GENERATOR_VERSION
            );
        }
        assert_eq!(
            SnapshotSlotStore::open_existing(dir.path())
                .expect("检查首存槽位")
                .expect("槽位应存在")
                .info()
                .expect("读首存清单")
                .expect("create 必须写入首代清单")
                .generation,
            1,
            "create 完成装配后必须立即保存首代快照"
        );

        // 旧 Startup 引导若被误装会再 spawn 一个空地形体；运行完整帧后仍只有唯一体。
        app.update();
        let world = app.world_mut();
        let (entity, stable) = only_terrain(world);
        assert_ne!(stable.0, 0);
        assert_eq!(world.resource::<IslandRegistry>().len(), 1);
        let island = world
            .resource::<IslandRegistry>()
            .get(IslandId(stable.0))
            .expect("地形必须登记为唯一岛屿");
        assert!(island.anchored);
        assert_eq!(island.drift, Vec3F::ZERO);
        assert_eq!(island.biome, config.biome);
        {
            let index = world.resource::<StableEntityIndex>();
            assert_eq!(index.entity(stable), Some(entity));
            assert_eq!(index.id(entity), Some(stable));
        }
        assert_eq!(
            world
                .get::<VoxVolume>(entity)
                .expect("VoxVolume")
                .chunk_count(),
            0,
            "新世界地形体初始为空，块交给流式管线按需生成"
        );
    }

    #[test]
    fn created_streaming_world_generates_chunk_through_real_fixed_pipeline() {
        let dir = TempDir::new("generate");
        let mut app = create(dir.path(), config()).expect("创建世界");
        app.world_mut()
            .resource_mut::<crate::world::streaming::StreamingPlayerConfig>()
            .render_radius_chunks = 0;
        app.world_mut()
            .spawn_stable((LocalPlayer, Transform::from_xyz(0.0, 0.0, 0.0)));

        let mut generated = false;
        for _ in 0..24 {
            app.world_mut().run_schedule(FixedUpdate);
            // generated 统计进入暂存区的树，邻块提案完成后才会装入容器。
            let (terrain, _) = only_terrain(app.world_mut());
            if app.world().resource::<StreamStats>().generated > 0
                && app.world().get::<VoxVolume>(terrain).unwrap().chunk_count() > 0
            {
                generated = true;
                break;
            }
        }
        assert!(generated, "固定步流式管线必须真实生成请求区块");
        let world = app.world_mut();
        let (entity, _) = only_terrain(world);
        let volume = world.get::<VoxVolume>(entity).expect("地形体");
        assert!(
            volume.chunk_count() > 0,
            "生成完成后地形 VoxVolume 必须包含真实区块"
        );
        let bound_players = {
            let mut query = world.query_filtered::<Entity, (With<LocalPlayer>, With<BodyRef>)>();
            query.iter(world).count()
        };
        assert_eq!(bound_players, 1, "本地玩家必须绑定唯一地形体");
    }

    #[test]
    fn unload_save_and_open_restore_single_terrain_identity_chunk_and_entities_once() {
        let dir = TempDir::new("roundtrip");
        let mut app = create(dir.path(), config()).expect("创建世界");
        let (terrain, stable) = only_terrain(app.world_mut());
        let body = BodyKey::new(stable);
        install_edit(app.world_mut(), terrain, body, EDIT_KEY, MATERIAL);
        let (_player, player_stable) = app
            .world_mut()
            .spawn_stable((LocalPlayer, Transform::from_xyz(3.0, 4.0, 5.0)));
        let entities_before = {
            let world = app.world_mut();
            let mut query = world.query_filtered::<Entity, With<StableEntityId>>();
            query.iter(world).count()
        };

        save_through_unload(&mut app, body);
        let store = SnapshotSlotStore::open_existing(dir.path())
            .expect("检查新槽位")
            .expect("槽位应存在");
        assert_eq!(
            store
                .info()
                .expect("读清单")
                .expect("应已保存清单")
                .generation,
            2,
            "create 首存为第 1 代，卸载保存推进到第 2 代"
        );
        // 保存成功后同 tick 把编辑转存到卸载索引；磁盘快照已含活区块。
        assert!(
            app.world()
                .resource::<UnloadedVoxelEdits>()
                .get(body, EDIT_KEY)
                .is_some(),
            "卸载保存后编辑字节必须进入内存卸载索引"
        );
        drop(app);

        let mut reopened = open(dir.path(), config()).expect("打开新槽位应成功");
        let world = reopened.world_mut();
        let (restored_terrain, restored_stable) = only_terrain(world);
        assert_eq!(restored_stable, stable, "恢复必须复用原稳定地形 ID");
        let entities_after = {
            let mut query = world.query_filtered::<Entity, With<StableEntityId>>();
            query.iter(world).count()
        };
        assert_eq!(
            entities_after, entities_before,
            "恢复不能重复出生地形或玩家实体"
        );
        let players: Vec<Entity> = {
            let mut query = world.query_filtered::<Entity, With<LocalPlayer>>();
            query.iter(world).collect()
        };
        assert_eq!(players.len(), 1, "已恢复玩家只能出生一次");
        assert_eq!(
            world.get::<StableEntityId>(players[0]),
            Some(&player_stable)
        );
        assert_eq!(
            world.get::<Transform>(players[0]).map(|t| t.translation),
            Some(Vec3::new(3.0, 4.0, 5.0))
        );
        assert_eq!(
            material_at(world, restored_terrain, EDIT_KEY),
            Some(MATERIAL),
            "已加载编辑区块必须原样恢复"
        );
        assert!(world
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(body), &EDIT_KEY));
        assert_eq!(world.resource::<IslandRegistry>().len(), 1);
        let island = world
            .resource::<IslandRegistry>()
            .get(IslandId(restored_stable.0))
            .expect("恢复地形必须重新关联岛屿身份");
        assert!(island.anchored);
        assert_eq!(island.drift, Vec3F::ZERO);
        assert_eq!(island.biome, config().biome);
        {
            let index = world.resource::<StableEntityIndex>();
            assert_eq!(index.entity(restored_stable), Some(restored_terrain));
            assert_eq!(index.id(restored_terrain), Some(restored_stable));
            assert_eq!(index.entity(player_stable), Some(players[0]));
            assert_eq!(index.id(players[0]), Some(player_stable));
        }
        assert!(world.contains_resource::<CompiledStreamSlot>());
        // 打开后末步系统不应重复保存或清空已恢复的编辑。
        let tree_before = save_tree(dir.path());
        reopened.world_mut().run_schedule(Last);
        assert_eq!(save_tree(dir.path()), tree_before);
    }

    #[test]
    fn create_immediately_reopens_empty_world_and_advances_slot_generation() {
        let dir = TempDir::new("initial_save");
        let disk_generation = |root: &Path| -> u64 {
            SnapshotSlotStore::open_existing(root)
                .expect("检查槽位")
                .expect("槽位应存在")
                .info()
                .expect("读清单")
                .expect("清单应存在")
                .generation
        };

        let mut created = create(dir.path(), config()).expect("创建世界");
        let created_stable = {
            let world = created.world_mut();
            let (entity, stable) = only_terrain(world);
            assert_eq!(
                world
                    .get::<VoxVolume>(entity)
                    .expect("VoxVolume")
                    .chunk_count(),
                0
            );
            stable
        };
        assert_eq!(disk_generation(dir.path()), 1, "create 必须已经写入首代");
        drop(created);

        let mut reopened = open(dir.path(), config()).expect("创建立即重开应成功");
        {
            let world = reopened.world_mut();
            let (entity, stable) = only_terrain(world);
            assert_eq!(stable, created_stable, "空档重开仍恢复同一稳定地形体");
            assert_eq!(
                world
                    .get::<VoxVolume>(entity)
                    .expect("VoxVolume")
                    .chunk_count(),
                0,
                "从未卸载的新建世界重开后仍是空地形"
            );
            assert_eq!(world.resource::<IslandRegistry>().len(), 1);
            let index = world.resource::<StableEntityIndex>();
            assert_eq!(index.entity(stable), Some(entity));
            assert_eq!(index.id(entity), Some(stable));
        }
        assert_eq!(
            crate::voxel::stream::save_compiled_stream(reopened.world_mut())
                .expect("重开后显式保存应推进代次"),
            2
        );
        assert_eq!(disk_generation(dir.path()), 2);
        drop(reopened);

        let mut reopened_again = open(dir.path(), config()).expect("第 2 代重开应成功");
        let (_, stable) = only_terrain(reopened_again.world_mut());
        assert_eq!(stable, created_stable);
        assert_eq!(
            crate::voxel::stream::save_compiled_stream(reopened_again.world_mut())
                .expect("再次显式保存应推进到第 3 代"),
            3
        );
        assert_eq!(disk_generation(dir.path()), 3);
    }

    #[test]
    fn compiled_resident_chunks_lock_live_anchors_and_release_on_move() {
        let dir = TempDir::new("compiled_resident_lock");
        let mut app = create(dir.path(), config()).expect("创建编译流式 App");
        assert!(app.world().contains_resource::<CompiledStreamSlot>());
        let (_, terrain_stable) = only_terrain(app.world_mut());
        let body = BodyKey::new(terrain_stable);
        let chunk_a = ChunkKey::new(2, 0, -1);
        let chunk_b = ChunkKey::new(-3, 1, 2);
        let chunk_transient = ChunkKey::new(9, 0, 0);
        let (subject, _) = app
            .world_mut()
            .spawn_stable((ChunkAnchor::new(body, chunk_a),));
        let _discard = app.world_mut().spawn_stable((
            ChunkAnchor::new(body, chunk_transient),
            SurvivalSaveOwnership::transient(),
        ));
        let _invalid = app
            .world_mut()
            .spawn_stable((ChunkAnchor::new(BodyKey::INVALID, chunk_b),));

        let pinned = crate::world::streaming::resident_chunks(app.world_mut());
        assert_eq!(
            pinned,
            BTreeSet::from([(body, chunk_a)]),
            "活主体锚点必须锁定区块；显式 Transient 与无效锚点不得锁定"
        );

        app.world_mut()
            .entity_mut(subject)
            .get_mut::<ChunkAnchor>()
            .expect("主体锚点")
            .chunk = chunk_b;
        let pinned = crate::world::streaming::resident_chunks(app.world_mut());
        assert!(!pinned.contains(&(body, chunk_a)), "移走必须解除旧区块锁定");
        assert_eq!(pinned, BTreeSet::from([(body, chunk_b)]));

        app.world_mut().entity_mut(subject).remove::<ChunkAnchor>();
        let pinned = crate::world::streaming::resident_chunks(app.world_mut());
        assert!(
            pinned.is_empty(),
            "主体移除锚点后不得继续锁定旧区块；Transient 仍被排除"
        );
    }

    #[test]
    fn create_open_with_plugins_run_before_finish_and_fail_without_touching_slot() {
        let dir = TempDir::new("host_plugins");
        let created = create_with_plugins(dir.path(), config(), install_host_timing_plugin)
            .expect("带宿主插件创建应成功");
        assert!(created.is_plugin_added::<HostTimingPlugin>());
        {
            let phase = created.world().resource::<HostPluginPhase>();
            assert!(phase.built, "回调插件必须已构建");
            assert!(
                phase.finished && phase.cleaned,
                "回调插件必须在 create 的 finish/cleanup 前安装"
            );
        }
        drop(created);
        let files_before = save_tree(dir.path());

        let opened = open_with_plugins(dir.path(), config(), install_host_timing_plugin)
            .expect("带宿主插件重开应成功");
        assert!(opened.is_plugin_added::<HostTimingPlugin>());
        {
            let phase = opened.world().resource::<HostPluginPhase>();
            assert!(phase.built);
            assert!(
                phase.finished && phase.cleaned,
                "回调插件必须在 open 恢复候选 finish/cleanup 前安装"
            );
        }
        drop(opened);
        assert_eq!(
            save_tree(dir.path()),
            files_before,
            "带插件打开不得改写槽位"
        );

        let failed_create_root = dir.path().join("failed_create");
        let error = create_with_plugins(&failed_create_root, config(), |_| {
            Err("host plugin failed".to_string())
        })
        .expect_err("宿主插件失败必须透传");
        assert_eq!(error.code(), "compiled_streaming.plugins");
        assert!(error.to_string().contains("host plugin failed"));
        assert!(
            !failed_create_root.exists(),
            "回调失败不得创建槽位目录或标记"
        );

        let error = open_with_plugins(dir.path(), config(), |_| {
            Err("host plugin failed".to_string())
        })
        .expect_err("打开时宿主插件失败必须透传");
        assert_eq!(error.code(), "compiled_streaming.plugins");
        assert!(error.to_string().contains("host plugin failed"));
        assert_eq!(
            save_tree(dir.path()),
            files_before,
            "回调失败不得修改已有槽位"
        );
    }

    #[test]
    fn open_rejects_missing_old_archive_and_identity_mismatch_without_fallback() {
        let dir = TempDir::new("reject");
        let missing = dir.path().join("missing");
        let error = open(&missing, config()).expect_err("缺失槽位必须拒绝");
        assert!(matches!(
            error,
            CompiledStreamingError::Slot(SurvivalSlotError::SlotMissing)
        ));
        assert!(!missing.exists(), "open 缺失目录不得自动建档");

        let old = TempDir::new("old_archive");
        fs::write(old.path().join("world.meta"), b"legacy world meta").expect("写旧档");
        let old_before = save_tree(old.path());
        let error = open(old.path(), config()).expect_err("旧档必须拒绝");
        assert_eq!(error.code(), "compiled_streaming.legacy_archive");
        assert_eq!(save_tree(old.path()), old_before, "旧档必须保持原样");
        let error = create(old.path(), config()).expect_err("旧档目录不得被当作新槽");
        assert_eq!(error.code(), "compiled_streaming.legacy_archive");
        assert_eq!(save_tree(old.path()), old_before, "旧档必须保持原样");

        let slot_dir = TempDir::new("identity");
        let mut app = create(slot_dir.path(), config()).expect("创建槽");
        let (terrain, stable) = only_terrain(app.world_mut());
        let body = BodyKey::new(stable);
        install_edit(app.world_mut(), terrain, body, EDIT_KEY, MATERIAL);
        save_through_unload(&mut app, body);
        drop(app);
        let files_before = save_tree(slot_dir.path());

        for wrong in [
            CompiledStreamingConfig::new(SEED + 1, GENERATOR_VERSION),
            CompiledStreamingConfig::new(SEED, GENERATOR_VERSION + 1),
        ] {
            let error = open(slot_dir.path(), wrong).expect_err("生成身份不符必须拒绝");
            let identity_mismatch = matches!(
                &error,
                CompiledStreamingError::Slot(SurvivalSlotError::Checkpoint(
                    crate::simulation_rules::checkpoint::CheckpointError::VoxelIdentityMismatch { .. }
                ))
            );
            assert!(identity_mismatch, "应返回体素生成身份不符：{error}");
            assert_eq!(
                save_tree(slot_dir.path()),
                files_before,
                "身份不符不得修改槽位文件"
            );
        }

        let biome_wrong = CompiledStreamingConfig::new(SEED, GENERATOR_VERSION)
            .with_biome(BiomeId(config().biome.0.wrapping_add(1)));
        let error = open(slot_dir.path(), biome_wrong)
            .expect_err("相同 seed/version 但 biome 不同必须拒绝");
        assert!(
            matches!(
                &error,
                CompiledStreamingError::Slot(SurvivalSlotError::Checkpoint(
                    crate::simulation_rules::checkpoint::CheckpointError::VoxelIdentityMismatch { .. }
                ))
            ),
            "不同 biome 必须通过体素身份检查拒绝：{error}"
        );
        assert_eq!(
            save_tree(slot_dir.path()),
            files_before,
            "biome 不符不得修改槽位文件"
        );

        // 没有清单的空新槽位也不能被 open 当成新世界自动建档。
        let empty = TempDir::new("empty_slot");
        let _store = SnapshotSlotStore::open(empty.path()).expect("安装槽标记");
        let files_before = save_tree(empty.path());
        let error = open(empty.path(), config()).expect_err("空槽无存档必须拒绝");
        assert!(matches!(
            error,
            CompiledStreamingError::Slot(SurvivalSlotError::NoSave)
        ));
        assert_eq!(save_tree(empty.path()), files_before);
    }
}
