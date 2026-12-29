//! 游戏世界语义（极简）。
//!
//! 分层：本模块属于 game-core，依赖 game-engine。体素机制（Body / 地形 / LOD）
//! 已迁到 crate::voxel；本模块只保留「一个世界必须有的确定性状态」：
//! IslandRegistry / WorldSeed / WorldRng。
//!
//! 数值表在 crate::static_data::voxel（WorldTables）；体素插件在 crate::voxel。

pub mod actor;
pub mod chunk;
pub mod island;
pub mod load;
pub(crate) mod modules;
pub mod profile;
pub mod rng;
pub mod save;
pub mod save_plugin;
pub mod seed;
pub mod streaming;

pub use crate::rules::{ModuleDiff, RuleChangeKind, RuleFieldDiff};
pub use chunk::{
    region_of, region_origin, RegionIndex, RegionKey, WorldChunkConfig, WorldChunkLoaded,
    WorldChunkPlugin, WorldChunkSet, WorldChunkUnloading,
};
pub use game_engine::modules::ModuleRole;
pub use island::{Biome, Island, IslandId, IslandRegistry};
pub use load::{
    compute_load_diff, load_world, load_world_with_mode, ActionDiff, LoadMode, LoadStats,
    LoadedWorld, ModDiff, ParamDiff, PluginDiff, RuleDiff, WorldLoadDiff, WorldLoadRejection,
    WorldLoadRejectionHandle,
};
pub use profile::{
    default_plugin_selection, intern_plugin_selection, readonly_excluded_plugins,
    readonly_plugin_selection, resolve_plugins, resolve_plugins_for_role, ActivePlugins,
    PluginEntry, ProfileError, PLUGIN_REGISTRY,
};
pub use rng::WorldRng;
pub use save::{capture_world, current_saved_with, write_capture, SaveBlocked, WorldCapture};
pub use save_plugin::{
    OrphanPolicy, SaveNow, SaveRoot, WorldSaveConfig, WorldSavePaths, WorldSavePlugin,
    WorldSaveStatus,
};
pub use seed::WorldSeed;
pub use streaming::StreamingWorldPlugin;
// BiomeId 定义在 static_data（游戏数值），这里重导出以满足 world 语义入口。
pub use crate::static_data::voxel::BiomeId;
// 只读会话资源定义在 game-engine（InputPlugin 所在层），world 侧入口重导出，
// Godot / 上层不需要知道它在 input 模块。
pub use crate::input::ReadOnlySession;

use bevy::prelude::*;
#[cfg(test)]
use game_engine::modules::ModulePlanError;

#[cfg(test)]
use crate::world::modules::plan_host_modules;
use crate::world::modules::{
    install_host_modules, role_available_selection, HostModule, ALL_HOST_ROLES, NO_DEPENDENCIES,
};

const WORLD_STATE_MODULE: &str = "world_state";
const ACTOR_ADMISSION_MODULE: &str = "actor_admission";
const ACTOR_ADMISSION_SPAWN_MODULE: &str = "actor_admission_spawn";
const ACTOR_ADMISSION_PHYSICS_MODULE: &str = "actor_admission_physics";
const ACTOR_ADMISSION_SPAWN_REQUIRES: &[&str] = &[ACTOR_ADMISSION_MODULE];
const ACTOR_ADMISSION_PHYSICS_REQUIRES: &[&str] = &[ACTOR_ADMISSION_MODULE];
const ACTOR_ADMISSION_MODULE_IDS: &[&str] = &[
    ACTOR_ADMISSION_MODULE,
    ACTOR_ADMISSION_SPAWN_MODULE,
    ACTOR_ADMISSION_PHYSICS_MODULE,
];
const AUTHORITY_ONLY: &[ModuleRole] = &[ModuleRole::Authority];

/// 世界层与玩家准入的二级模块计划。
///
/// - `world_state`：旧 `WorldPlugin` 的确定性世界资源，直接构造 `WorldPlugin`
///   仍只装这一项；
/// - `actor_admission`：准入队列、配置、扫掠闸门与固定步事实采集（资源 +
///   `pin_actor_chunks`），所有角色保留；
/// - `actor_admission_spawn`：超时推进、`spawn_ready_actors` 与延迟提交，显式
///   依赖事实采集模块，仅权威角色允许；
/// - `actor_admission_physics`：仅 `physics` cfg 可用，显式依赖准入核心模块，
///   负责物理步内位置回退。
///
/// 安装函数自带判重，重复规划同一模块不会重复注册系统；模块 id 不写入
/// `ActivePlugins`。生产装配由 `ReadOnlySession` / `SimulationRole` 推导实际
/// 角色后传给规划器，只读与副本不会安装生成模块。
pub(crate) static WORLD_MODULES: &[HostModule] = &[
    HostModule::new(
        WORLD_STATE_MODULE,
        NO_DEPENDENCIES,
        true,
        ALL_HOST_ROLES,
        install_world_state,
    ),
    HostModule::new(
        ACTOR_ADMISSION_MODULE,
        NO_DEPENDENCIES,
        true,
        ALL_HOST_ROLES,
        actor::install_admission_core,
    ),
    HostModule::new(
        ACTOR_ADMISSION_SPAWN_MODULE,
        ACTOR_ADMISSION_SPAWN_REQUIRES,
        true,
        AUTHORITY_ONLY,
        actor::install_admission_spawn,
    ),
    HostModule::new(
        ACTOR_ADMISSION_PHYSICS_MODULE,
        ACTOR_ADMISSION_PHYSICS_REQUIRES,
        cfg!(feature = "physics"),
        ALL_HOST_ROLES,
        actor::install_admission_physics,
    ),
];

fn install_world_state(app: &mut App) {
    app.init_resource::<IslandRegistry>()
        .init_resource::<WorldSeed>()
        .init_resource::<WorldRng>();
}

#[cfg(test)]
pub(crate) fn plan_world_modules(
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'static HostModule>, ModulePlanError> {
    plan_host_modules(WORLD_MODULES, selection, role)
}

pub(crate) fn actor_admission_module_selection(role: ModuleRole) -> Vec<&'static str> {
    role_available_selection(WORLD_MODULES, ACTOR_ADMISSION_MODULE_IDS, role)
}

/// 经二级模块计划安装玩家准入（含当前 cfg 可用的物理步守卫）。
///
/// 角色由运行时 `ReadOnlySession` / `SimulationRole` 推导：只读和副本只保留
/// 资源与事实采集，不安装生成/超时推进模块。流式宿主与直接构造旧
/// `ActorAdmissionPlugin` 都走这里；模块安装函数自带判重，因此两条入口同时
/// 出现也只安装一次。
pub(crate) fn install_actor_admission(app: &mut App) {
    let role = crate::world::modules::module_role_from_app(app);
    let selection = actor_admission_module_selection(role);
    install_host_modules(app, WORLD_MODULES, &selection, Some(role))
        .expect("内置 ActorAdmission 二级模块计划必须可解析");
}

/// 世界层插件（极简）：只注册 IslandRegistry / WorldSeed / WorldRng。
///
/// 体素机制与地形分别由 crate::voxel::GameVoxelPlugin / terrain::TerrainPlugin 装配。
pub struct WorldPlugin;

impl Plugin for WorldPlugin {
    fn build(&self, app: &mut App) {
        let role = crate::world::modules::module_role_from_app(app);
        install_host_modules(app, WORLD_MODULES, &[WORLD_STATE_MODULE], Some(role))
            .expect("内置 World 二级模块计划必须可解析");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_plugin_registers_resources() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(WorldPlugin);

        assert!(app.world().get_resource::<IslandRegistry>().is_some());
        assert!(app.world().get_resource::<WorldSeed>().is_some());
        assert!(app.world().get_resource::<WorldRng>().is_some());
        assert_eq!(app.world().resource::<WorldSeed>().0, 0);
    }

    #[test]
    fn world_rng_is_deterministic() {
        let mut a = WorldRng::from_seed(42);
        let mut b = WorldRng::from_seed(42);
        for _ in 0..64 {
            assert_eq!(a.next_u64(), b.next_u64());
        }

        let mut c = WorldRng::from_seed(1);
        let mut d = WorldRng::from_seed(2);
        assert_ne!(c.next_u64(), d.next_u64());

        let mut e = WorldRng::from_seed(7);
        let fixed = e.next_fixed();
        assert!(fixed >= game_engine::math::FixedPoint::from_num(0));
        assert!(fixed < game_engine::math::FixedPoint::from_num(1));
    }

    #[test]
    fn island_registry_resource_tracks_entries() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(WorldPlugin);

        app.world_mut()
            .resource_mut::<IslandRegistry>()
            .insert(IslandId(1), Island::default());

        assert_eq!(app.world().resource::<IslandRegistry>().len(), 1);
    }

    #[test]
    fn world_plugin_direct_keeps_world_only_behavior() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(WorldPlugin);

        assert!(app.world().contains_resource::<IslandRegistry>());
        assert!(app.world().contains_resource::<WorldSeed>());
        assert!(app.world().contains_resource::<WorldRng>());
        assert!(
            !app.world().contains_resource::<actor::ActorSpawnQueue>(),
            "直接构造 WorldPlugin 不得偷偷装上流式宿主准入"
        );
    }

    #[test]
    fn world_module_plan_resolves_actor_admission_and_cfg_physics() {
        let authority = actor_admission_module_selection(ModuleRole::Authority);
        assert!(authority.contains(&ACTOR_ADMISSION_MODULE));
        assert!(authority.contains(&ACTOR_ADMISSION_SPAWN_MODULE));
        for role in [ModuleRole::Replica, ModuleRole::ReadOnly] {
            let restricted = actor_admission_module_selection(role);
            assert!(restricted.contains(&ACTOR_ADMISSION_MODULE));
            assert!(
                !restricted.contains(&ACTOR_ADMISSION_SPAWN_MODULE),
                "只读/副本装配不得包含生成模块"
            );
        }
        for role in [ModuleRole::Replica, ModuleRole::ReadOnly] {
            assert_eq!(
                plan_world_modules(&[ACTOR_ADMISSION_SPAWN_MODULE], Some(role)).unwrap_err(),
                ModulePlanError::RoleDenied {
                    module: ACTOR_ADMISSION_SPAWN_MODULE.to_string(),
                    role,
                }
            );
        }
        #[cfg(feature = "physics")]
        {
            assert!(authority.contains(&ACTOR_ADMISSION_PHYSICS_MODULE));
            let plan = plan_world_modules(
                &[ACTOR_ADMISSION_PHYSICS_MODULE],
                Some(ModuleRole::ReadOnly),
            )
            .expect("物理开启时准入物理模块应可规划，且只读允许");
            assert_eq!(
                plan.iter().map(|module| module.id).collect::<Vec<_>>(),
                [ACTOR_ADMISSION_MODULE, ACTOR_ADMISSION_PHYSICS_MODULE]
            );
        }
        #[cfg(not(feature = "physics"))]
        {
            assert!(!authority.contains(&ACTOR_ADMISSION_PHYSICS_MODULE));
            assert_eq!(
                plan_world_modules(&[ACTOR_ADMISSION_PHYSICS_MODULE], None).unwrap_err(),
                ModulePlanError::Unavailable {
                    module: ACTOR_ADMISSION_PHYSICS_MODULE.to_string(),
                }
            );
        }
    }

    #[test]
    fn actor_admission_module_install_is_idempotent() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        install_actor_admission(&mut app);
        assert!(app.world().contains_resource::<actor::ActorSpawnQueue>());
        assert!(app
            .world()
            .contains_resource::<actor::ActorAdmissionConfig>());
        // 直接构造旧插件与二级模块路径同时出现时，不得因重复注册而 panic。
        app.add_plugins(actor::ActorAdmissionPlugin);
        install_actor_admission(&mut app);
        assert!(app.world().contains_resource::<actor::ActorSpawnQueue>());
        assert!(app
            .world()
            .contains_resource::<actor::ActorAdmissionConfig>());
    }
}
