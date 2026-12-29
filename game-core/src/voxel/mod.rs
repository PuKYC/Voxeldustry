//! 体素世界层（游戏内容）：Body / 停靠 / LOD / 地形。
//!
//! 世界层机制在 game_engine::voxel，网格机制是在 game_engine::presentation::voxel
//! 的纯函数库（不注册插件）；本模块提供 GameVoxelPlugin（注册 LodPolicy + 引擎体素
//! 插件）并重导出引擎类型给 FFI（godot-client-ext 经 game_core::voxel::* 取用）。
//! 地形生成是独立插件 terrain::TerrainPlugin，依赖 GameVoxelPlugin。
//!
//! LOD 分两部分：[VoxelLodConfig] 是运行期可调阈值（Godot 经 FFI 写），
//! [lod_for_distance] / [LodPolicy] 是只读的默认映射；terrain 的运行期流式系统
//! 按观察者位置用前者重划分 mesh 块（表现唯一通道仍是 RawVoxels 载荷）。

pub mod body;
pub mod dock;
mod feature;
pub mod features;
pub mod lod;
pub mod pick;
pub mod stream;
pub mod terrain;

pub use body::{AutomatonTag, Body, BodyKind, IslandTag, ShipTag, StructureTag};
pub use dock::DockRecord;
pub use feature::{
    arbitrate, realize_chunk, tie_break, ChunkSink, FeatureError, FeaturePlugin, ProposalSpec,
    WorldFeature, WorldFeatureAppExt, WorldFeatureRegistry,
};
pub use features::TreeFeature;
pub use lod::{lod_for_distance, LodPolicy, VoxelLodConfig, MAX_LOD};
pub use pick::{pick_nearest, raycast_volume, VolumeHit, VoxelPickHit, VoxelRay};
pub use stream::{
    retry_chunk_read, ChunkWillUnload, PendingUnload, PendingUnloads, ProposalCache, ReadFailure,
    ReadFailures, RenderGroups, StagedChunk, StagedChunks, StreamStats, StreamWanted,
    VoxelStreamConfig, VoxelStreamPlugin,
};

// 面向 FFI 的引擎体素类型重导出。godot-client-ext 只依赖 game-core，
// 需要经 game_core::voxel::* 取到这些机制类型。
pub use game_engine::voxel::{Attachment, VoxVolume, VoxelChangeBuffer, VoxelEdit, VoxelPlugin};

use bevy::prelude::*;
#[cfg(test)]
use game_engine::modules::{ModulePlanError, ModuleRole};

#[cfg(test)]
use crate::world::modules::plan_host_modules;
use crate::world::modules::{
    available_module_ids, install_host_modules, HostModule, ALL_HOST_ROLES, NO_DEPENDENCIES,
};

const VOXEL_CORE_MODULE: &str = "voxel_core";
const VOXEL_COLLISION_MODULE: &str = "voxel_collision";
const VOXEL_COLLISION_REQUIRES: &[&str] = &[VOXEL_CORE_MODULE];

/// `GameVoxelPlugin` 内部的二级模块计划。
///
/// 核心模块保持旧行为：注册 `LodPolicy` 与引擎 `VoxelPlugin`；碰撞模块只在
/// `physics` cfg 下可用，并显式依赖核心模块（先有 `VoxelSet` 阶段与体素
/// 资源，再挂碰撞系统）。两者都允许只读角色：只读流式仍依赖碰撞确认事实。
/// 模块 id 不进入公开 profile 或 `ActivePlugins`。
pub(crate) static VOXEL_MODULES: &[HostModule] = &[
    HostModule::new(
        VOXEL_CORE_MODULE,
        NO_DEPENDENCIES,
        true,
        ALL_HOST_ROLES,
        install_voxel_core,
    ),
    HostModule::new(
        VOXEL_COLLISION_MODULE,
        VOXEL_COLLISION_REQUIRES,
        cfg!(feature = "physics"),
        ALL_HOST_ROLES,
        install_voxel_collision,
    ),
];

pub(crate) fn voxel_module_selection() -> Vec<&'static str> {
    available_module_ids(VOXEL_MODULES)
}

#[cfg(test)]
pub(crate) fn plan_voxel_modules(
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'static HostModule>, ModulePlanError> {
    plan_host_modules(VOXEL_MODULES, selection, role)
}

pub(crate) fn install_voxel_plan(app: &mut App, selection: &[&str]) {
    let role = crate::world::modules::module_role_from_app(app);
    install_host_modules(app, VOXEL_MODULES, selection, Some(role))
        .expect("内置 Voxel 二级模块计划必须可解析");
}

fn install_voxel_core(app: &mut App) {
    app.init_resource::<LodPolicy>();
    if !app.is_plugin_added::<VoxelPlugin>() {
        app.add_plugins(VoxelPlugin::default());
    }
}

#[cfg(feature = "physics")]
fn install_voxel_collision(app: &mut App) {
    if !app.is_plugin_added::<game_engine::voxel::VoxelCollisionPlugin>() {
        app.add_plugins(game_engine::voxel::VoxelCollisionPlugin::default());
    }
}

#[cfg(not(feature = "physics"))]
fn install_voxel_collision(_app: &mut App) {}

/// 本游戏的体素装配插件：由二级模块计划安装 LOD 策略与引擎体素机制。
pub struct GameVoxelPlugin;

impl Plugin for GameVoxelPlugin {
    fn build(&self, app: &mut App) {
        let selection = voxel_module_selection();
        install_voxel_plan(app, &selection);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::static_data::voxel::DEFAULT_BIOME;
    use game_engine::identity::{StableEntityId, StableIdPlugin, StableIdWorldExt};
    use game_engine::math::FixedPoint;

    #[test]
    fn game_voxel_plugin_spawns_bodies_and_applies_lod_policy() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(GameVoxelPlugin);
        // 只用 app.update() 的测试必须显式 finish，Avian 在 Plugin::finish 注册诊断资源。
        app.finish();

        app.world_mut()
            .spawn_stable((Body::island(true, DEFAULT_BIOME), IslandTag));
        app.world_mut().spawn_stable((Body::ship(), ShipTag));
        app.world_mut()
            .spawn_stable((Body::structure(Attachment::World), StructureTag));
        app.world_mut()
            .spawn_stable((Body::automaton(), AutomatonTag));

        let mut bodies = app.world_mut().query::<&Body>();
        assert_eq!(bodies.iter(app.world()).count(), 4);

        // 所有 body 都必须带 StableEntityId（spawn 点统一走 spawn_stable）。
        let mut bodies_with_id = app.world_mut().query::<(&Body, &StableEntityId)>();
        assert_eq!(bodies_with_id.iter(app.world()).count(), 4);

        let mut islands = app.world_mut().query::<(&Body, &IslandTag)>();
        assert_eq!(islands.iter(app.world()).count(), 1);
        let mut ships = app.world_mut().query::<(&Body, &ShipTag)>();
        assert_eq!(ships.iter(app.world()).count(), 1);
        let mut structures = app.world_mut().query::<(&Body, &StructureTag)>();
        assert_eq!(structures.iter(app.world()).count(), 1);
        let mut automata = app.world_mut().query::<(&Body, &AutomatonTag)>();
        assert_eq!(automata.iter(app.world()).count(), 1);

        let policy = *app.world().resource::<LodPolicy>();
        assert_eq!(policy.lod_for_distance(FixedPoint::from_bits(0)).lod(), 0);
        assert_eq!(
            policy.lod_for_distance(FixedPoint::from_num(10_000)).lod(),
            MAX_LOD
        );
    }

    #[test]
    fn voxel_plan_resolves_dependencies_and_cfg_availability() {
        let selection = voxel_module_selection();
        assert!(selection.contains(&VOXEL_CORE_MODULE));
        #[cfg(feature = "physics")]
        {
            let plan = plan_voxel_modules(&[VOXEL_COLLISION_MODULE], Some(ModuleRole::ReadOnly))
                .expect("物理开启时碰撞模块应可规划，且只读允许");
            assert_eq!(
                plan.iter().map(|module| module.id).collect::<Vec<_>>(),
                [VOXEL_CORE_MODULE, VOXEL_COLLISION_MODULE]
            );
            assert!(selection.contains(&VOXEL_COLLISION_MODULE));
        }
        #[cfg(not(feature = "physics"))]
        {
            assert_eq!(
                plan_voxel_modules(&[VOXEL_COLLISION_MODULE], None).unwrap_err(),
                ModulePlanError::Unavailable {
                    module: VOXEL_COLLISION_MODULE.to_string(),
                }
            );
            assert!(!selection.contains(&VOXEL_COLLISION_MODULE));
        }
    }

    #[test]
    fn game_voxel_plugin_installs_planned_plugins() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(GameVoxelPlugin);

        assert!(app.world().contains_resource::<LodPolicy>());
        assert!(app.is_plugin_added::<VoxelPlugin>());
        #[cfg(feature = "physics")]
        assert!(app.is_plugin_added::<game_engine::voxel::VoxelCollisionPlugin>());
    }

    #[cfg(feature = "physics")]
    #[test]
    fn game_voxel_plugin_does_not_duplicate_existing_plugins() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(VoxelPlugin::default());
        app.add_plugins(game_engine::voxel::VoxelCollisionPlugin::default());
        app.add_plugins(GameVoxelPlugin);

        assert!(app.is_plugin_added::<VoxelPlugin>());
        assert!(app.is_plugin_added::<game_engine::voxel::VoxelCollisionPlugin>());
        assert!(app.world().contains_resource::<LodPolicy>());
    }
}
