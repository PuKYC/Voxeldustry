//! 本地流式世界的地形、相机和检查点装配；不持有路径。
use bevy::prelude::*;
use game_engine::backend::ModuleBuildFailure;
use game_engine::dynamic::DynamicWorld;
use game_engine::save_modules::SaveModules;

use super::packet::Packet;
use crate::gameplay::{spawn_camera_rig, BlockEditPlugin, CameraFlag};
use crate::presentation::voxel_mesh::VoxelMeshRefreshPlugin;
use crate::static_data::voxel::DEFAULT_VOXEL_SIZE;
use crate::voxel::{terrain::generation::WorldGenerator, VoxVolume};
use crate::world::streaming::compiled::{self, CompiledStreamingConfig};
use crate::world::WorldSeed;

const CONFIG: CompiledStreamingConfig = CompiledStreamingConfig::new(0x00C0_FFEE, 1);

pub(super) fn install(app: &mut App) -> Result<(), ModuleBuildFailure> {
    compiled::install_terrain_stream(app, CONFIG);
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

pub(super) fn create(world: &mut World) -> Result<Vec3, ModuleBuildFailure> {
    compiled::spawn_terrain_body(world, CONFIG).map_err(|error| ModuleBuildFailure {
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
    let surface = WorldGenerator::new(WorldSeed(CONFIG.seed), CONFIG.biome)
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
    Packet { snapshot, chunks }.encode()
}

pub(super) fn restore(app: &mut App, mut packet: Packet) -> Result<DynamicWorld, String> {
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
    compiled::reattach_terrain_body(world, CONFIG).map_err(|e| e.to_string())?;
    pending.restore(world)?;
    Ok(dynamic)
}
