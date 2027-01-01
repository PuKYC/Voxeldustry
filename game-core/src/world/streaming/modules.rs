//! `StreamingWorldPlugin` 内部的二级模块计划（开发无盘流式）。
//!
//! 外部 `streaming` profile 条目与 `ActivePlugins` 不变；这里只把无盘流式宿主
//! 真正安装的能力单元拆开，并让 [`HostModule`] 的依赖、可用性与角色描述实际
//! 装配约束：
//!
//! - `streaming_residency`：驻留表与配置；
//! - `streaming_stream`：体素流式加载与生成管线；
//! - `streaming_chunk`：世界区块计数与实体生命周期（依赖前面两者的消息）；
//! - `streaming_generation`：世界物体注册表与默认树；
//! - `streaming_lifecycle`：全局 tick 顺序与无盘 Startup 空地形引导；
//! - `streaming_actor_admission`：准入模块计划；
//! - `streaming_view`：本地玩家观察者与视图目标同步；
//! - `streaming_view_physics`：权威角色的观察者瞬移。
//!
//! 全部模块都允许 `Authority` / `Replica` / `ReadOnly`：只读流式仍跑完整管线。
//! 旧 `streaming_persist` / `streaming_save` 传统存档与旧规则存档绑定已删除；
//! 正式持久化由 `streaming::compiled` / `SurvivalSlot` 显式装配。

use bevy::prelude::*;
use game_engine::modules::ModuleRole;
use game_engine::residency::{GameTickSet, ResidencyPlugin, ResidencySet};

use crate::input::ReadOnlySession;
use crate::voxel::stream::VoxelStreamPlugin;
use crate::voxel::terrain::attach_terrain_body;
use crate::voxel::{
    FeaturePlugin, TreeFeature, WorldFeature, WorldFeatureAppExt, WorldFeatureRegistry,
};
use crate::world::actor::ActorAdmissionSet;
use crate::world::chunk::WorldChunkPlugin;
#[cfg(test)]
use crate::world::modules::plan_host_modules;
use crate::world::modules::{
    install_host_modules, role_available_selection, HostModule, ALL_HOST_ROLES, NO_DEPENDENCIES,
};
use crate::world::streaming::{
    bootstrap_streaming_world, configure_tick_sets, StreamingPlayerConfig, StreamingViewTarget,
};
use crate::world::streaming::{follow_observer_streaming_player, ObserverDrivenStreamingPlayer};
#[cfg(test)]
use game_engine::modules::ModulePlanError;

const STREAMING_RESIDENCY_MODULE: &str = "streaming_residency";
const STREAMING_STREAM_MODULE: &str = "streaming_stream";
const STREAMING_CHUNK_MODULE: &str = "streaming_chunk";
const STREAMING_GENERATION_MODULE: &str = "streaming_generation";
const STREAMING_LIFECYCLE_MODULE: &str = "streaming_lifecycle";
const STREAMING_ACTOR_ADMISSION_MODULE: &str = "streaming_actor_admission";
const STREAMING_VIEW_MODULE: &str = "streaming_view";
const STREAMING_VIEW_PHYSICS_MODULE: &str = "streaming_view_physics";

const STREAMING_STREAM_REQUIRES: &[&str] = &[STREAMING_RESIDENCY_MODULE];
const STREAMING_CHUNK_REQUIRES: &[&str] = &[STREAMING_RESIDENCY_MODULE, STREAMING_STREAM_MODULE];
const STREAMING_GENERATION_REQUIRES: &[&str] = &[STREAMING_STREAM_MODULE];
const STREAMING_LIFECYCLE_REQUIRES: &[&str] =
    &[STREAMING_CHUNK_MODULE, STREAMING_GENERATION_MODULE];
const STREAMING_ACTOR_ADMISSION_REQUIRES: &[&str] = &[STREAMING_RESIDENCY_MODULE];
const STREAMING_VIEW_REQUIRES: &[&str] =
    &[STREAMING_RESIDENCY_MODULE, STREAMING_ACTOR_ADMISSION_MODULE];
const STREAMING_VIEW_PHYSICS_REQUIRES: &[&str] = &[STREAMING_VIEW_MODULE];
const AUTHORITY_ONLY: &[ModuleRole] = &[ModuleRole::Authority];

const STREAMING_MODULE_IDS: &[&str] = &[
    STREAMING_RESIDENCY_MODULE,
    STREAMING_STREAM_MODULE,
    STREAMING_CHUNK_MODULE,
    STREAMING_GENERATION_MODULE,
    STREAMING_LIFECYCLE_MODULE,
    STREAMING_ACTOR_ADMISSION_MODULE,
    STREAMING_VIEW_MODULE,
    STREAMING_VIEW_PHYSICS_MODULE,
];

/// 无盘流式宿主的内部二级模块注册表，顺序即同层安装顺序。
pub(crate) static STREAMING_MODULES: &[HostModule] = &[
    HostModule::new(
        STREAMING_RESIDENCY_MODULE,
        NO_DEPENDENCIES,
        true,
        ALL_HOST_ROLES,
        install_streaming_residency,
    ),
    HostModule::new(
        STREAMING_STREAM_MODULE,
        STREAMING_STREAM_REQUIRES,
        true,
        ALL_HOST_ROLES,
        install_streaming_stream,
    ),
    HostModule::new(
        STREAMING_CHUNK_MODULE,
        STREAMING_CHUNK_REQUIRES,
        true,
        ALL_HOST_ROLES,
        install_streaming_chunk,
    ),
    HostModule::new(
        STREAMING_GENERATION_MODULE,
        STREAMING_GENERATION_REQUIRES,
        true,
        ALL_HOST_ROLES,
        install_streaming_generation,
    ),
    HostModule::new(
        STREAMING_LIFECYCLE_MODULE,
        STREAMING_LIFECYCLE_REQUIRES,
        true,
        ALL_HOST_ROLES,
        install_streaming_lifecycle,
    ),
    HostModule::new(
        STREAMING_ACTOR_ADMISSION_MODULE,
        STREAMING_ACTOR_ADMISSION_REQUIRES,
        true,
        ALL_HOST_ROLES,
        install_streaming_actor_admission,
    ),
    HostModule::new(
        STREAMING_VIEW_MODULE,
        STREAMING_VIEW_REQUIRES,
        true,
        ALL_HOST_ROLES,
        install_streaming_view,
    ),
    HostModule::new(
        STREAMING_VIEW_PHYSICS_MODULE,
        STREAMING_VIEW_PHYSICS_REQUIRES,
        true,
        AUTHORITY_ONLY,
        install_streaming_view_physics,
    ),
];

pub(crate) fn streaming_module_selection(role: ModuleRole) -> Vec<&'static str> {
    role_available_selection(STREAMING_MODULES, STREAMING_MODULE_IDS, role)
}

const COMPILED_STREAMING_MODULE_IDS: &[&str] = &[
    STREAMING_RESIDENCY_MODULE,
    STREAMING_STREAM_MODULE,
    STREAMING_CHUNK_MODULE,
    STREAMING_GENERATION_MODULE,
    STREAMING_ACTOR_ADMISSION_MODULE,
    STREAMING_VIEW_MODULE,
    STREAMING_VIEW_PHYSICS_MODULE,
];

/// 编译生存流式宿主使用的独立模块计划：不拉入带无盘 Startup 空地形引导的
/// `streaming_lifecycle`，也不安装旧持久化模块。
///
/// 依赖关系只覆盖本计划内需要的模块；调用方显式创建/恢复地形体并绑定新槽位。
pub(crate) static COMPILED_STREAMING_MODULES: &[HostModule] = &[
    HostModule::new(
        STREAMING_RESIDENCY_MODULE,
        NO_DEPENDENCIES,
        true,
        ALL_HOST_ROLES,
        install_streaming_residency,
    ),
    HostModule::new(
        STREAMING_STREAM_MODULE,
        &[STREAMING_RESIDENCY_MODULE],
        true,
        ALL_HOST_ROLES,
        install_streaming_stream,
    ),
    HostModule::new(
        STREAMING_CHUNK_MODULE,
        &[STREAMING_RESIDENCY_MODULE, STREAMING_STREAM_MODULE],
        true,
        ALL_HOST_ROLES,
        install_streaming_chunk,
    ),
    HostModule::new(
        STREAMING_GENERATION_MODULE,
        &[STREAMING_STREAM_MODULE],
        true,
        ALL_HOST_ROLES,
        install_streaming_generation,
    ),
    HostModule::new(
        STREAMING_ACTOR_ADMISSION_MODULE,
        &[STREAMING_RESIDENCY_MODULE],
        true,
        ALL_HOST_ROLES,
        install_streaming_actor_admission,
    ),
    HostModule::new(
        STREAMING_VIEW_MODULE,
        &[STREAMING_RESIDENCY_MODULE, STREAMING_ACTOR_ADMISSION_MODULE],
        true,
        ALL_HOST_ROLES,
        install_streaming_view,
    ),
    HostModule::new(
        STREAMING_VIEW_PHYSICS_MODULE,
        &[STREAMING_VIEW_MODULE],
        true,
        AUTHORITY_ONLY,
        install_streaming_view_physics,
    ),
];

pub(crate) fn compiled_streaming_module_selection(role: ModuleRole) -> Vec<&'static str> {
    role_available_selection(
        COMPILED_STREAMING_MODULES,
        COMPILED_STREAMING_MODULE_IDS,
        role,
    )
}

/// 安装编译流式权威的模块子集并固定 `GameTickSet` 链顺序。
///
/// 无盘 Startup 引导与旧存档/持久化模块不在本计划内；调用方负责显式创建/
/// 恢复地形体并绑定新一代槽位。
pub(crate) fn install_compiled_streaming_plan(app: &mut App) {
    let role = crate::world::modules::module_role_from_app(app);
    let selection = compiled_streaming_module_selection(role);
    install_host_modules(app, COMPILED_STREAMING_MODULES, &selection, Some(role))
        .expect("内置编译流式模块计划必须可解析");
    super::configure_tick_sets(app);
}

#[cfg(test)]
pub(crate) fn plan_streaming_modules(
    selection: &[&str],
    role: Option<ModuleRole>,
) -> Result<Vec<&'static HostModule>, ModulePlanError> {
    plan_host_modules(STREAMING_MODULES, selection, role)
}

pub(crate) fn install_streaming_plan(app: &mut App, selection: &[&str]) {
    let role = crate::world::modules::module_role_from_app(app);
    install_host_modules(app, STREAMING_MODULES, selection, Some(role))
        .expect("内置 Streaming 二级模块计划必须可解析");
}

fn install_streaming_residency(app: &mut App) {
    app.init_resource::<StreamingPlayerConfig>();
    app.add_plugins(ResidencyPlugin::default());
}

fn install_streaming_stream(app: &mut App) {
    app.add_plugins(VoxelStreamPlugin);
}

fn install_streaming_chunk(app: &mut App) {
    // 顺序不能反：WorldChunkPlugin 在 build 里断言 ChunkReached / ChunkWillUnload /
    // ChunkEntities 三条消息已存在，而它们分别由 ResidencyPlugin / VoxelStreamPlugin 注册。
    app.add_plugins(WorldChunkPlugin);
}

fn install_streaming_generation(app: &mut App) {
    // 世界物体：先补插件（判重，重复添加只是再 init 一次资源也无害），
    // 再按 TYPE_ID 判重后注册默认的树。上层若已注册同 ID 的自定义物体，
    // 这里不会撞 panic。
    if !app.is_plugin_added::<FeaturePlugin>() {
        app.add_plugins(FeaturePlugin);
    }
    if !app
        .world()
        .resource::<WorldFeatureRegistry>()
        .contains(TreeFeature::TYPE_ID)
    {
        app.register_world_feature::<TreeFeature>();
    }
}

fn install_streaming_lifecycle(app: &mut App) {
    configure_tick_sets(app);
    // Streaming 的地形体创建：无盘 Startup 建空容器，再由 attach_terrain_body
    // 挂 body 身份。chain 保证顺序，与插件添加顺序无关（CoreGame 先加 TerrainPlugin）。
    app.add_systems(
        Startup,
        (bootstrap_streaming_world, attach_terrain_body).chain(),
    );
}

fn install_streaming_actor_admission(app: &mut App) {
    crate::world::install_actor_admission(app);
}

fn install_streaming_view(app: &mut App) {
    app.init_resource::<StreamingViewTarget>().add_systems(
        FixedUpdate,
        (
            crate::world::streaming::sample_streaming_view_target,
            crate::world::streaming::attach_local_player_streaming,
            crate::world::streaming::sync_streaming_view_anchors,
        )
            .chain()
            .in_set(GameTickSet::Residency)
            .before(ResidencySet::Anchor),
    );
}

fn follow_observer_authority(
    read_only: Option<Res<ReadOnlySession>>,
    simulation: Option<Res<crate::simulation_rules::SimulationRole>>,
) -> bool {
    crate::world::modules::module_role(read_only.is_some(), simulation.as_deref().copied())
        == ModuleRole::Authority
}

fn install_streaming_view_physics(app: &mut App) {
    app.add_systems(
        FixedUpdate,
        follow_observer_streaming_player
            .in_set(ActorAdmissionSet)
            .run_if(resource_exists::<ObserverDrivenStreamingPlayer>)
            .run_if(follow_observer_authority),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use game_engine::identity::StableIdPlugin;
    use game_engine::modules::ModuleRole;
    use game_engine::residency::{ChunkReached, ResidencyTable};
    use game_engine::streaming::voxel::{ChunkPersistence, GenState};
    use game_engine::streaming::{KeyedStateTable, LoadResult, PendingUnloads, StreamProvider};
    use game_engine::voxel::ChunkKey;

    use crate::voxel::stream::{ChunkEntities, ChunkWillUnload, PendingUnload};
    use crate::voxel::GameVoxelPlugin;
    use crate::world::chunk::RegionIndex;

    #[test]
    fn compiled_streaming_selection_is_independent_from_diskless_lifecycle() {
        let selection = compiled_streaming_module_selection(ModuleRole::Authority);
        assert!(
            !selection.contains(&STREAMING_LIFECYCLE_MODULE),
            "编译流式选择不得包含无盘启动引导模块"
        );
        for required in [
            STREAMING_RESIDENCY_MODULE,
            STREAMING_STREAM_MODULE,
            STREAMING_CHUNK_MODULE,
            STREAMING_GENERATION_MODULE,
            STREAMING_ACTOR_ADMISSION_MODULE,
            STREAMING_VIEW_MODULE,
        ] {
            assert!(
                selection.contains(&required),
                "编译流式选择缺少模块 {required}"
            );
        }
        assert!(selection.contains(&STREAMING_VIEW_PHYSICS_MODULE));
        let plan = plan_host_modules(
            COMPILED_STREAMING_MODULES,
            &selection,
            Some(ModuleRole::Authority),
        )
        .expect("编译流式独立计划必须可解析");
        let ids: Vec<&str> = plan.iter().map(|module| module.id).collect();
        assert!(
            !ids.contains(&STREAMING_LIFECYCLE_MODULE),
            "依赖闭包不得带回无盘启动引导模块"
        );
        assert!(ids.contains(&STREAMING_STREAM_MODULE));
    }

    #[test]
    fn streaming_module_plan_resolves_dependency_order_and_roles() {
        let ids: HashSet<&str> = STREAMING_MODULES.iter().map(|module| module.id).collect();
        assert_eq!(ids.len(), STREAMING_MODULES.len(), "模块 id 不能重复");
        for module in STREAMING_MODULES {
            assert!(
                !module.requires.contains(&module.id),
                "模块 {} 不能依赖自己",
                module.id
            );
            for dependency in module.requires {
                assert!(
                    ids.contains(dependency),
                    "模块 {} 的依赖 {dependency} 不在注册表里",
                    module.id
                );
            }
            assert!(!module.conflicts.contains(&module.id));
        }

        let expected_for = |role: ModuleRole| -> Vec<&'static str> {
            let mut expected = vec![
                STREAMING_RESIDENCY_MODULE,
                STREAMING_STREAM_MODULE,
                STREAMING_CHUNK_MODULE,
                STREAMING_GENERATION_MODULE,
                STREAMING_LIFECYCLE_MODULE,
                STREAMING_ACTOR_ADMISSION_MODULE,
                STREAMING_VIEW_MODULE,
            ];
            if role == ModuleRole::Authority {
                expected.push(STREAMING_VIEW_PHYSICS_MODULE);
            }
            expected
        };

        for role in ALL_HOST_ROLES {
            let selection = streaming_module_selection(*role);
            let expected = expected_for(*role);
            assert_eq!(
                selection,
                expected,
                "角色 {} 的可用选择必须按注册表顺序覆盖实际装配",
                role.as_str()
            );
            let plan = plan_streaming_modules(&selection, Some(*role))
                .expect("流式模块计划必须能按实际角色解析");
            assert_eq!(
                plan.iter().map(|module| module.id).collect::<Vec<_>>(),
                expected,
                "角色 {} 下的安装顺序必须与旧装配一致",
                role.as_str()
            );
            if *role != ModuleRole::Authority {
                assert!(
                    !selection.contains(&STREAMING_VIEW_PHYSICS_MODULE),
                    "只读/副本不得启用会移动测试玩家的视图物理模块"
                );
            }
        }

        let chunk_only =
            plan_streaming_modules(&[STREAMING_CHUNK_MODULE], Some(ModuleRole::ReadOnly)).unwrap();
        assert_eq!(
            chunk_only
                .iter()
                .map(|module| module.id)
                .collect::<Vec<_>>(),
            [
                STREAMING_RESIDENCY_MODULE,
                STREAMING_STREAM_MODULE,
                STREAMING_CHUNK_MODULE,
            ],
            "区块模块必须先补齐流式与驻留依赖"
        );

        let generation_only = plan_streaming_modules(&[STREAMING_GENERATION_MODULE], None).unwrap();
        assert_eq!(
            generation_only
                .iter()
                .map(|module| module.id)
                .collect::<Vec<_>>(),
            [
                STREAMING_RESIDENCY_MODULE,
                STREAMING_STREAM_MODULE,
                STREAMING_GENERATION_MODULE,
            ]
        );

        let view_only = plan_streaming_modules(
            &[STREAMING_VIEW_PHYSICS_MODULE],
            Some(ModuleRole::Authority),
        )
        .expect("权威角色应可规划视图物理模块");
        assert_eq!(
            view_only.iter().map(|module| module.id).collect::<Vec<_>>(),
            [
                STREAMING_RESIDENCY_MODULE,
                STREAMING_ACTOR_ADMISSION_MODULE,
                STREAMING_VIEW_MODULE,
                STREAMING_VIEW_PHYSICS_MODULE,
            ]
        );
        for role in [ModuleRole::Replica, ModuleRole::ReadOnly] {
            assert_eq!(
                plan_streaming_modules(&[STREAMING_VIEW_PHYSICS_MODULE], Some(role)).unwrap_err(),
                ModulePlanError::RoleDenied {
                    module: STREAMING_VIEW_PHYSICS_MODULE.to_string(),
                    role,
                }
            );
        }
    }

    #[test]
    fn streaming_module_ids_stay_out_of_external_profile() {
        let profile_ids: HashSet<&str> = crate::world::profile::PLUGIN_REGISTRY
            .iter()
            .map(|entry| entry.id)
            .collect();
        for module in STREAMING_MODULES {
            assert!(
                !profile_ids.contains(module.id),
                "内部模块 {} 不得进入外部 profile",
                module.id
            );
        }
        let resolved =
            crate::world::profile::resolve_plugins_for_role(&["streaming"], ModuleRole::ReadOnly)
                .expect("外部 streaming profile 必须仍可按只读角色解析");
        let resolved_ids: Vec<&str> = resolved.iter().map(|entry| entry.id).collect();
        assert!(resolved_ids.contains(&"streaming"));
        assert!(resolved_ids
            .iter()
            .all(|id| !STREAMING_MODULES.iter().any(|module| module.id == *id)));
    }

    #[test]
    fn streaming_plan_installs_diskless_pipeline_without_save_layer() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(StableIdPlugin);
        app.add_plugins(GameVoxelPlugin);

        let selection = streaming_module_selection(ModuleRole::Authority);
        install_streaming_plan(&mut app, &selection);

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
        assert!(world.contains_resource::<StreamingPlayerConfig>());
        assert!(world.contains_resource::<StreamingViewTarget>());
        assert!(world.contains_resource::<crate::world::actor::ActorSpawnQueue>());
        assert!(world
            .resource::<WorldFeatureRegistry>()
            .contains(TreeFeature::TYPE_ID));
        let lookup = world.resource::<ChunkPersistence>().load((
            game_engine::body_key::BodyKey::new(game_engine::identity::StableEntityId(1)),
            ChunkKey { x: 0, y: 0, z: 0 },
        ));
        assert_eq!(lookup, LoadResult::Miss);
        assert!(
            !world.contains_resource::<game_engine::save::SaveStore>(),
            "无盘模块计划不得安装旧存档层"
        );
        assert!(!app.is_plugin_added::<game_engine::save::PersistPlugin>());
    }

    #[test]
    fn streaming_plan_installs_observation_pipeline_for_read_only_and_replica() {
        for (role, read_only, simulation) in [
            (ModuleRole::ReadOnly, true, None),
            (
                ModuleRole::ReadOnly,
                true,
                Some(crate::simulation_rules::SimulationRole::ClientReplica),
            ),
            (
                ModuleRole::Replica,
                false,
                Some(crate::simulation_rules::SimulationRole::ClientReplica),
            ),
        ] {
            let mut app = App::new();
            app.add_plugins(MinimalPlugins);
            app.add_plugins(StableIdPlugin);
            app.add_plugins(crate::world::WorldPlugin);
            app.add_plugins(GameVoxelPlugin);
            if read_only {
                app.insert_resource(ReadOnlySession);
            }
            if let Some(simulation) = simulation {
                app.insert_resource(simulation);
            }

            let selection = streaming_module_selection(role);
            assert!(!selection.contains(&STREAMING_VIEW_PHYSICS_MODULE));
            install_streaming_plan(&mut app, &selection);

            let world = app.world();
            assert!(world.contains_resource::<Messages<ChunkReached>>());
            assert!(world.contains_resource::<ResidencyTable>());
            assert!(world.contains_resource::<KeyedStateTable<
                (game_engine::body_key::BodyKey, game_engine::voxel::ChunkKey),
                GenState,
            >>());
            assert!(world.contains_resource::<RegionIndex>());
            assert!(world.contains_resource::<StreamingPlayerConfig>());
            assert!(world.contains_resource::<StreamingViewTarget>());
            assert!(world
                .resource::<WorldFeatureRegistry>()
                .contains(TreeFeature::TYPE_ID));
            assert!(!world.contains_resource::<game_engine::save::SaveStore>());
        }
    }

    #[test]
    fn follow_observer_respects_runtime_role_switch() {
        use game_engine::body_key::BodyKey;
        use game_engine::identity::StableEntityId;
        use game_engine::residency::BodyRef;

        use crate::gameplay::Velocity;
        use crate::input::control::LocalPlayer;
        use crate::simulation_rules::SimulationRole;
        use crate::world::actor::{ActorAdmissionSet, ActorFootprint};

        let target = Vec3::new(10.0, 0.0, 0.0);
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.configure_sets(FixedUpdate, ActorAdmissionSet);
        app.insert_resource(StreamingViewTarget(Some(target)));
        app.insert_resource(ObserverDrivenStreamingPlayer);
        app.insert_resource(SimulationRole::OfflineAuthority);
        install_streaming_view_physics(&mut app);

        let entity = app
            .world_mut()
            .spawn((
                LocalPlayer,
                Transform::from_xyz(0.0, 0.0, 0.0),
                ActorFootprint::new(Vec3::new(-0.3, 0.0, -0.3), Vec3::new(0.3, 1.8, 0.3)),
                BodyRef(BodyKey::new(StableEntityId(1))),
                Velocity {
                    linear: Vec3::new(1.0, 0.0, 0.0),
                },
            ))
            .id();

        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().translation,
            target,
            "权威开发入口应把玩家瞬移到已就绪落点"
        );
        assert_eq!(
            app.world().get::<Velocity>(entity).unwrap().linear,
            Vec3::ZERO
        );

        let reset = |app: &mut App| {
            app.world_mut()
                .get_mut::<Transform>(entity)
                .unwrap()
                .translation = Vec3::ZERO;
            app.world_mut().get_mut::<Velocity>(entity).unwrap().linear = Vec3::new(1.0, 0.0, 0.0);
        };

        reset(&mut app);
        app.world_mut()
            .insert_resource(SimulationRole::ClientReplica);
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().translation,
            Vec3::ZERO,
            "运行期切副本后不得再移动测试玩家"
        );
        assert_eq!(
            app.world().get::<Velocity>(entity).unwrap().linear,
            Vec3::new(1.0, 0.0, 0.0)
        );

        app.world_mut()
            .insert_resource(SimulationRole::OfflineAuthority);
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().translation,
            target
        );

        reset(&mut app);
        app.world_mut().insert_resource(ReadOnlySession);
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().translation,
            Vec3::ZERO,
            "只读会话优先于权威角色，运行期切只读也必须禁用瞬移"
        );
        assert_eq!(
            app.world().get::<Velocity>(entity).unwrap().linear,
            Vec3::new(1.0, 0.0, 0.0)
        );
    }
}
