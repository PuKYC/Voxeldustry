//! 本地流式世界的地形、相机和检查点装配；不持有路径。
use bevy::prelude::*;
use game_engine::backend::ModuleBuildFailure;
use game_engine::dynamic::DynamicWorld;
use game_engine::save_modules::SaveModules;
use game_engine::snapshot::ModuleSnapshot;

use super::packet::Packet;
use crate::gameplay::{spawn_camera_rig, BlockEditPlugin, CameraFlag};
use crate::presentation::voxel_mesh::VoxelMeshRefreshPlugin;
use crate::simulation_rules::frozen::{
    self, CompiledWorldParams, FROZEN_DEFINITION_MODULE_ID, FROZEN_DEFINITION_MODULE_VERSION,
};
use crate::simulation_rules::CompiledSurvivalHost;
use crate::static_data::voxel::DEFAULT_VOXEL_SIZE;
use crate::voxel::terrain::generation::WorldGenerator;
use crate::voxel::VoxVolume;
use crate::world::streaming::compiled::{self, CompiledStreamingConfig};
use crate::world::WorldSeed;

#[derive(Resource, Clone, Copy)]
struct ActiveWorldConfig(CompiledStreamingConfig);

pub(super) fn install(
    app: &mut App,
    config: CompiledStreamingConfig,
) -> Result<(), ModuleBuildFailure> {
    compiled::install_terrain_stream(app, config);
    app.insert_resource(ActiveWorldConfig(config));
    crate::voxel::stream::install_memory_stream(app);
    app.add_plugins((BlockEditPlugin, VoxelMeshRefreshPlugin))
        .init_resource::<SaveModules>();
    app.world_mut()
        .resource_mut::<SaveModules>()
        .register::<CameraFlag>()
        .map_err(|message| ModuleBuildFailure {
            code: "compiled_survival.save_module".into(),
            message,
        })
}

pub(super) fn create(
    world: &mut World,
    config: CompiledStreamingConfig,
) -> Result<Vec3, ModuleBuildFailure> {
    compiled::spawn_terrain_body(world, config).map_err(|error| ModuleBuildFailure {
        code: error.code().into(),
        message: error.to_string(),
    })?;
    let terrain = world
        .query_filtered::<Entity, With<VoxVolume>>()
        .single(world)
        .map_err(|e| ModuleBuildFailure {
            code: "compiled_streaming.terrain".into(),
            message: e.to_string(),
        })?;
    world.entity_mut(terrain).insert(Transform::IDENTITY);
    spawn_camera_rig(world);
    let surface = WorldGenerator::new(WorldSeed(config.seed), config.biome)
        .with_tables(world.get_resource())
        .column_surface(0, 0);
    let scale = DEFAULT_VOXEL_SIZE.to_num::<f32>();
    Ok(Vec3::new(0.5, surface as f32, 0.5) * scale)
}

pub(super) fn capture(world: &mut World) -> Result<Vec<u8>, String> {
    let (mut snapshot, chunks) = crate::simulation_rules::checkpoint::capture_partitioned(world)
        .map_err(|error| error.to_string())?;
    snapshot
        .modules
        .extend(world.resource::<SaveModules>().capture(world)?);
    let host = world
        .get_resource::<CompiledSurvivalHost>()
        .ok_or_else(|| "保存编译生存世界缺少 CompiledSurvivalHost".to_string())?;
    let frozen_packages = host
        .frozen_packages()
        .ok_or_else(|| "保存编译生存世界缺少冻结模拟定义".to_string())?;
    let config = world.resource::<ActiveWorldConfig>().0;
    let payload = frozen::encode(
        frozen_packages,
        CompiledWorldParams::from_streaming_config(config),
    )?;
    snapshot.modules.push(ModuleSnapshot {
        id: FROZEN_DEFINITION_MODULE_ID.to_string(),
        version: FROZEN_DEFINITION_MODULE_VERSION,
        payload,
    });
    Packet { snapshot, chunks }.encode()
}

pub(super) fn restore(
    app: &mut App,
    mut packet: Packet,
    config: CompiledStreamingConfig,
) -> Result<DynamicWorld, String> {
    let pending = app
        .world()
        .resource::<SaveModules>()
        .prepare(&mut packet.snapshot.modules)?;
    let dynamic = crate::simulation_rules::checkpoint::restore_partitioned(
        &packet.snapshot,
        &packet.chunks,
        app,
    )
    .map_err(|e| e.to_string())?;
    let world = app.world_mut();
    compiled::reattach_terrain_body(world, config).map_err(|e| e.to_string())?;
    pending.restore(world)?;
    Ok(dynamic)
}
