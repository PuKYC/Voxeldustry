use super::*;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::prelude::{Component, Entity, FixedUpdate, With};
use serde::{Deserialize, Serialize};

use game_engine::identity::{StableEntityId, StableEntityIndex};
use game_engine::input::{ActionMap, ResolvedActions};
use game_engine::modding::{
    AppliedModSet, ModManifest, ModRef, ParamScope, ParamSpec, ParamTable, ParamType,
};
use game_engine::residency::ChunkAnchor;
use game_engine::save::{
    write_world_meta, ActionRecord, ModRecord, Persist, PersistComponent, StableTypeId,
};
use game_engine::voxel::{chunk_content_hash, MaxDepth, VoxOpsBulkWrite, VoxTree, CHUNK_DEPTH};

use crate::voxel::body::spawn_island_entity;
use crate::world::{capture_world, write_capture};

#[derive(Component, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestMarker {
    value: u32,
    label: String,
}

impl PersistComponent for TestMarker {
    const STABLE_TYPE_ID: StableTypeId = StableTypeId::new(7);
}

/// 读档需要的全部资源：插件在真实 App 里注册它们，测试里手工插入。
fn test_world(seed: u64) -> World {
    let mut world = World::new();
    world.insert_resource(WorldSeed(seed));
    world.insert_resource(IslandRegistry::new());
    world.insert_resource(StableIdAllocator::default());
    world.insert_resource(StableEntityIndex::default());
    world.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
    world.insert_resource(PersistRegistry::new());
    world.insert_resource(OpaqueComponents::default());
    world
}

fn insert_filled_chunk(world: &mut World, volume: &mut VoxVolume, key: ChunkKey, value: u8) {
    let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
    {
        let mut interner = world.resource_mut::<VoxelInterner>();
        tree.fill(interner.inner_mut(), value);
    }
    volume.insert_chunk(key, tree);
}

/// std::env::temp_dir 下的唯一子目录；Drop 时整棵删掉。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟早于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ecs_game_world_load_{tag}_{}_{nanos}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn v1_requires_readonly_even_when_decoded_identity_matches_empty_v2() {
    let dir = TempDir::new("legacy-version");
    let paths = SavePaths::new(dir.path());
    let main = paths.world_meta();
    let recovered = paths.recovered(&main);
    let v1 = empty_v1_meta();
    let meta = game_engine::save::decode_world_meta(&v1).unwrap();
    let v2 = game_engine::save::encode_world_meta(&meta).unwrap();
    for (primary, recovery) in [(&v2, &v1), (&v1, &v2)] {
        fs::write(&main, primary).unwrap();
        fs::write(&recovered, recovery).unwrap();
        let mut world = test_world(0);
        let result = load_world(&mut world, &paths, 1);
        if recovery == &v1 {
            let error = result.unwrap_err();
            assert!(error.kind().is_world_rejection());
            assert_eq!(error.path(), META_VERSION_PATH);
            assert!(world.contains_resource::<crate::world::save::SaveBlocked>());
            assert_eq!(world.resource::<WorldSeed>().0, 0);
        } else {
            assert_eq!(result.unwrap().unwrap().world_tick, 17);
            assert_eq!(world.resource::<WorldSeed>().0, 42);
        }
        assert_eq!(fs::read(&main).unwrap(), *primary);
        assert_eq!(fs::read(&recovered).unwrap(), *recovery);
    }
    // 恢复文件损坏，store 回退到主档 v1。
    fs::write(&recovered, b"broken").unwrap();
    let error = load_world(&mut test_world(0), &paths, 1).unwrap_err();
    assert_eq!(error.path(), META_VERSION_PATH);
}

#[test]
fn load_rejects_new_simulation_host_before_reading_or_modifying_world_or_slot() {
    use crate::simulation_rules::CompiledSurvivalHost;
    use game_engine::simulation::SimulationState;

    let mut source = test_world(0x5EED);
    spawn_island_with_chunks(
        &mut source,
        Vec3F::ZERO,
        true,
        BiomeId(1),
        &[ChunkKey::ZERO],
    );
    let capture = capture_world(&mut source, 5, 1).expect("采集成功");
    let dir = TempDir::new("new_host_reject");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");
    let files_before = sorted_file_list(dir.path());

    for (kind, mode) in [
        ("simulation", LoadMode::Normal),
        ("simulation", LoadMode::ReadOnly),
        ("host", LoadMode::Normal),
        ("host", LoadMode::ReadOnly),
    ] {
        let mut world = test_world(0x1234);
        world.spawn(StableEntityId(99));
        world.resource_mut::<StableIdAllocator>().restore(120);
        if kind == "simulation" {
            world.insert_resource(SimulationState::default());
        } else {
            world.insert_resource(CompiledSurvivalHost::builtin().expect("内置生存宿主应编译成功"));
        }
        let before_ids = stable_ids(&world);
        // 拒绝时新增的 SaveBlocked 资源在 Bevy 中也有实体。
        let subjects = |world: &World| {
            world
                .iter_entities()
                .filter(|e| !e.contains::<bevy::ecs::resource::IsResource>())
                .map(|e| e.id())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before_entities = subjects(&world);

        let error = load_world_with_mode(&mut world, &paths, 1, mode)
            .expect_err("新版宿主安装后旧读档路径必须 fail closed");
        assert_eq!(error.kind().code(), "save.unsupported", "{kind} {mode:?}");
        assert!(error.kind().is_world_rejection());
        assert_eq!(error.path(), "world.legacy_save");
        assert!(world.contains_resource::<crate::world::save::SaveBlocked>());
        assert_eq!(
            world.resource::<WorldSeed>().0,
            0x1234,
            "{kind} {mode:?}: 不得应用存档 seed"
        );
        assert_eq!(
            world.resource::<StableIdAllocator>().next_id(),
            120,
            "{kind} {mode:?}: 不得恢复存档发号器"
        );
        assert_eq!(stable_ids(&world), before_ids);
        assert_eq!(subjects(&world), before_entities);
        assert!(if kind == "simulation" {
            world.contains_resource::<SimulationState>()
        } else {
            world.contains_resource::<CompiledSurvivalHost>()
        });
        assert_eq!(
            sorted_file_list(dir.path()),
            files_before,
            "{kind} {mode:?}: 拒绝不得改写或新增存档文件"
        );
    }
}

#[test]
fn load_with_new_host_does_not_quarantine_corrupt_legacy_slot() {
    use crate::simulation_rules::CompiledSurvivalHost;

    let dir = TempDir::new("new_host_corrupt");
    let paths = SavePaths::new(dir.path());
    let meta = paths.world_meta();
    std::fs::write(&meta, b"not a world").expect("写坏档");
    let files_before = sorted_file_list(dir.path());
    let mut world = test_world(0);
    world.insert_resource(CompiledSurvivalHost::builtin().expect("内置生存宿主应编译成功"));

    let error = load_world(&mut world, &paths, 1).unwrap_err();
    assert_eq!(error.kind().code(), "save.unsupported");
    assert_eq!(sorted_file_list(dir.path()), files_before);
    assert!(!paths.corrupt(&meta).exists(), "旧路径不得生成 .corrupt");
    assert!(
        !paths.recovered(&meta).exists(),
        "旧路径不得生成 .recovered"
    );
}

/// 只挂一个带若干实心块的岛 body（岛走唯一生成入口）。
fn spawn_island_with_chunks(
    world: &mut World,
    drift: Vec3F,
    anchored: bool,
    biome: BiomeId,
    chunks: &[ChunkKey],
) -> (Entity, BodyKey) {
    let (entity, island_id) = spawn_island_entity(world, drift, anchored, biome);
    let mut volume = VoxVolume::new(FixedPoint::from_num(1));
    for (index, chunk) in chunks.iter().enumerate() {
        insert_filled_chunk(
            world,
            &mut volume,
            *chunk,
            u8::try_from(index + 1).unwrap_or(1),
        );
    }
    world.entity_mut(entity).insert(volume);
    (entity, BodyKey::from(island_id))
}

fn chunk_hashes(world: &World) -> BTreeMap<(u64, ChunkKey), u64> {
    let interner = world.resource::<VoxelInterner>();
    let mut hashes = BTreeMap::new();
    for entity in world.iter_entities() {
        let Some(id) = entity.get::<StableEntityId>() else {
            continue;
        };
        let Some(volume) = entity.get::<VoxVolume>() else {
            continue;
        };
        for (key, tree) in volume.iter() {
            hashes.insert((id.0, *key), chunk_content_hash(interner.inner(), tree));
        }
    }
    hashes
}

fn body_ids(world: &World) -> BTreeSet<u64> {
    world
        .iter_entities()
        .filter_map(|entity| {
            let id = entity.get::<StableEntityId>()?;
            entity.get::<VoxVolume>()?;
            Some(id.0)
        })
        .collect()
}

fn stable_ids(world: &World) -> BTreeSet<u64> {
    world
        .iter_entities()
        .filter_map(|entity| entity.get::<StableEntityId>().map(|id| id.0))
        .collect()
}

/// 造一份包含规则冻结态、持久组件与主体展示组件的 v3 存档。
fn build_v3_slot(
    tag: &str,
    survival: bool,
    fixed_hz: f64,
) -> (
    TempDir,
    SavePaths,
    WorldMeta,
    game_engine::save::FrozenWorld,
) {
    use crate::gameplay::{DeathPlugin, GameplayPlugin};
    use crate::privacy::ExactHealth;
    use crate::rules::{Hunger, PreparedRules, RuleSaveSession};
    use game_engine::save::read_world_meta_with_frozen;

    let dir = TempDir::new(tag);
    let paths = SavePaths::new(dir.path());
    let mut app = bevy::prelude::App::new();
    app.add_plugins(bevy::prelude::MinimalPlugins);
    app.insert_resource(bevy::prelude::Time::<bevy::prelude::Fixed>::from_hz(
        fixed_hz,
    ));
    app.insert_resource(PreparedRules::builtin(survival).unwrap());
    app.insert_resource(RuleSaveSession(None));
    app.add_plugins((GameplayPlugin, DeathPlugin));
    let world = app.world_mut();
    world.insert_resource(WorldSeed(0x5EED));
    world.insert_resource(IslandRegistry::new());
    world.insert_resource(StableIdAllocator::default());
    world.insert_resource(StableEntityIndex::default());
    world.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
    let mut registry = PersistRegistry::new();
    registry.register::<TestMarker>().unwrap();
    world.insert_resource(registry);
    world.insert_resource(OpaqueComponents::default());
    world.resource_mut::<StableIdAllocator>().restore(100);
    let (_, body_key) = spawn_island_with_chunks(
        world,
        Vec3F::ZERO,
        true,
        BiomeId(1),
        &[ChunkKey::new(0, 0, 0)],
    );
    world.spawn((
        StableEntityId(42),
        TestMarker {
            value: 77,
            label: "readonly".to_string(),
        },
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(body_key, ChunkKey::new(0, 0, 0)),
        ExactHealth::full(10),
        Hunger::new(0, 10).unwrap(),
        bevy::prelude::Transform::from_xyz(1.0, 2.0, 3.0),
    ));
    world.run_schedule(FixedUpdate);
    let capture = capture_world(world, 1, 1).expect("v3 采集成功");
    write_capture(&paths, &capture).expect("v3 落盘成功");
    let (meta, frozen) = read_world_meta_with_frozen(&paths)
        .expect("读 v3 meta")
        .expect("world.meta 存在");
    (dir, paths, meta, frozen.expect("必须包含冻结模拟"))
}

fn readonly_test_world(seed: u64) -> World {
    let mut world = test_world(seed);
    world
        .resource_mut::<PersistRegistry>()
        .register::<TestMarker>()
        .unwrap();
    world.insert_resource(crate::input::ReadOnlySession);
    world
}

#[test]
fn load_world_round_trips_capture() {
    const TICK: u64 = 4321;
    const GENERATOR_VERSION: u32 = 3;

    let mut source = test_world(0x5EED);
    source
        .resource_mut::<PersistRegistry>()
        .register::<TestMarker>()
        .expect("注册测试组件");
    source.resource_mut::<StableIdAllocator>().restore(100);

    let drift = Vec3F::new(
        FixedPoint::from_num(3),
        FixedPoint::from_num(-4),
        FixedPoint::from_num(5),
    );
    let (body_entity, island_id) = spawn_island_entity(&mut source, drift, true, BiomeId(3));
    let body_key = BodyKey::from(island_id);

    let chunk_a = ChunkKey::new(0, 0, 0);
    let chunk_b = ChunkKey::new(1, 0, 0);
    let mut volume = VoxVolume::new(FixedPoint::from_num(2));
    insert_filled_chunk(&mut source, &mut volume, chunk_a, 1);
    insert_filled_chunk(&mut source, &mut volume, chunk_b, 2);
    source.entity_mut(body_entity).insert(volume);

    let marker = TestMarker {
        value: 77,
        label: "roundtrip".to_string(),
    };
    let entity_id = source.resource_mut::<StableIdAllocator>().allocate();
    source.spawn((
        entity_id,
        marker.clone(),
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(body_key, chunk_a),
    ));

    let capture = capture_world(&mut source, TICK, GENERATOR_VERSION).expect("采集成功");
    let dir = TempDir::new("round_trip");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let hashes_before = chunk_hashes(&source);

    let mut loaded = test_world(1);
    loaded
        .resource_mut::<PersistRegistry>()
        .register::<TestMarker>()
        .expect("注册测试组件");
    let result = load_world(&mut loaded, &paths, GENERATOR_VERSION)
        .expect("读档成功")
        .expect("world.meta 存在");

    assert_eq!(result.world_tick, TICK);
    assert_eq!(
        result.stats,
        LoadStats {
            bodies: 1,
            chunks: 2,
            stale_chunks: 0,
            entities: 1,
            orphan_regions: 0,
        }
    );
    assert_eq!(
        read_world_meta(&paths).expect("读 meta"),
        Some(capture.meta.clone()),
        "meta 往返必须逐字段相等"
    );
    assert_eq!(loaded.resource::<WorldSeed>().0, capture.meta.seed);
    assert_eq!(
        loaded.resource::<StableIdAllocator>().next_id(),
        capture.meta.next_stable_entity_id
    );

    let source_island = source
        .resource::<IslandRegistry>()
        .get(IslandId(body_key.as_u64()))
        .copied();
    let loaded_island = loaded
        .resource::<IslandRegistry>()
        .get(IslandId(body_key.as_u64()))
        .copied();
    assert_eq!(loaded_island, source_island, "IslandRegistry 条目必须相等");
    assert_eq!(loaded.resource::<IslandRegistry>().len(), 1);

    let loaded_body = loaded
        .resource::<StableEntityIndex>()
        .entity(body_key.stable_id())
        .expect("body 实体必须存在");
    assert_eq!(
        loaded.get::<Body>(loaded_body),
        Some(&Body::island(true, BiomeId(3)))
    );
    assert!(loaded.get::<IslandTag>(loaded_body).is_some());
    assert_eq!(
        loaded
            .get::<VoxVolume>(loaded_body)
            .expect("body 必须有 VoxVolume")
            .voxel_size
            .to_bits(),
        capture.meta.bodies[&body_key].voxel_size
    );

    assert_eq!(chunk_hashes(&loaded), hashes_before, "每块内容哈希必须相等");

    let entity = loaded
        .resource::<StableEntityIndex>()
        .entity(entity_id)
        .expect("持久实体必须存在");
    assert_eq!(loaded.get::<TestMarker>(entity), Some(&marker));
}

#[test]
fn load_without_meta_returns_none_and_leaves_world_alone() {
    let dir = TempDir::new("no_meta");
    let paths = SavePaths::new(dir.path());

    let mut world = test_world(1);
    world.spawn(StableEntityId(9));
    let before = world.iter_entities().count();

    let loaded = load_world(&mut world, &paths, 1).expect("没有 meta 不是错误");

    assert!(loaded.is_none());
    assert_eq!(world.iter_entities().count(), before, "世界实体数不变");
    assert_eq!(world.resource::<StableIdAllocator>().next_id(), 1);
}

#[test]
fn loaded_content_is_marked_edited() {
    const VERSION: u32 = 1;
    let mut source = test_world(0xED17);
    let drift = Vec3F::new(
        FixedPoint::from_num(0),
        FixedPoint::from_num(0),
        FixedPoint::from_num(0),
    );
    let chunk_a = ChunkKey::new(0, 0, 0);
    let chunk_b = ChunkKey::new(1, 0, 0);
    let (_, body_key) =
        spawn_island_with_chunks(&mut source, drift, false, BiomeId(0), &[chunk_a, chunk_b]);

    let dir = TempDir::new("loaded_edited");
    let paths = SavePaths::new(dir.path());
    let capture = capture_world(&mut source, 1, VERSION).expect("采集成功");
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(0xED17);
    loaded.insert_resource(VoxelDirtySet::default());
    let result = load_world(&mut loaded, &paths, VERSION)
        .expect("读档成功")
        .expect("world.meta 存在");
    assert_eq!(result.stats.chunks, 2);

    let dirty = loaded.resource::<VoxelDirtySet>();
    assert!(
        dirty.is_edited_for(Some(body_key), &chunk_a),
        "装回的块必须标成已编辑"
    );
    assert!(
        dirty.is_edited_for(Some(body_key), &chunk_b),
        "装回的块必须标成已编辑"
    );
    assert_eq!(dirty.edited_len(), 2, "只标记真正装回内容的块");
    assert_eq!(
        dirty.edited_keys(),
        vec![(Some(body_key), chunk_a), (Some(body_key), chunk_b)],
        "edited 集合必须按 BTreeSet 升序（确定性）"
    );
    assert!(
        !dirty.is_edited_for(Some(body_key), &ChunkKey::new(2, 0, 0)),
        "没有记录的块不得被标"
    );
}

#[test]
fn content_none_chunks_are_not_installed() {
    let mut source = test_world(2);
    source
        .resource_mut::<PersistRegistry>()
        .register::<TestMarker>()
        .expect("注册测试组件");

    let (body_entity, island_id) = spawn_island_entity(&mut source, Vec3F::ZERO, true, BiomeId(1));
    let body_key = BodyKey::from(island_id);
    let chunk_a = ChunkKey::new(0, 0, 0);
    let chunk_b = ChunkKey::new(1, 0, 0);

    let mut volume = VoxVolume::new(FixedPoint::from_num(1));
    insert_filled_chunk(&mut source, &mut volume, chunk_a, 1);
    source.entity_mut(body_entity).insert(volume);

    let entity_id = source.resource_mut::<StableIdAllocator>().allocate();
    source.spawn((
        entity_id,
        TestMarker {
            value: 5,
            label: "contentless".to_string(),
        },
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(body_key, chunk_b),
    ));

    let capture = capture_world(&mut source, 6, 1).expect("采集成功");
    let dir = TempDir::new("content_none");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(1);
    loaded
        .resource_mut::<PersistRegistry>()
        .register::<TestMarker>()
        .expect("注册测试组件");
    let result = load_world(&mut loaded, &paths, 1)
        .expect("读档成功")
        .expect("world.meta 存在");

    assert_eq!(result.stats.chunks, 2, "content = None 的记录也要计数");
    assert_eq!(result.stats.entities, 1);

    let loaded_body = loaded
        .resource::<StableEntityIndex>()
        .entity(body_key.stable_id())
        .expect("body 实体必须存在");
    let volume = loaded.get::<VoxVolume>(loaded_body).expect("VoxVolume");
    assert!(volume.get_chunk(&chunk_a).is_some(), "有内容的块必须装载");
    assert!(
        volume.get_chunk(&chunk_b).is_none(),
        "content = None 的块留给生成器，不能凭空产生"
    );
    assert_eq!(volume.chunks.len(), 1);

    let entity = loaded
        .resource::<StableEntityIndex>()
        .entity(entity_id)
        .expect("只有实体的块也要恢复实体");
    assert!(loaded.get::<TestMarker>(entity).is_some());
    assert_eq!(
        loaded.get::<ChunkAnchor>(entity),
        Some(&ChunkAnchor::new(body_key, chunk_b)),
        "读档必须按分组键补回 ChunkAnchor，否则实体再存不回去"
    );
}

#[test]
fn load_rejects_world_when_generator_version_differs() {
    // 存档是版本 1 的生成器写的；用版本 2 读必须整份拒绝：
    // 旧地形不能被装进卷，也不能被静默重新生成后覆盖原档。
    let mut source = test_world(7);
    let (_, body_key) = spawn_island_with_chunks(
        &mut source,
        Vec3F::ZERO,
        true,
        BiomeId(2),
        &[ChunkKey::new(0, 0, 0)],
    );
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("stale_version");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let chunk = ChunkKey::new(0, 0, 0);
    let meta_before = std::fs::read(paths.world_meta()).expect("读 world.meta");
    let region_path = paths.region(body_key, chunk);
    let region_before = std::fs::read(&region_path).expect("读 region");
    let files_before = sorted_file_list(dir.path());

    let mut loaded = test_world(1);
    let error =
        load_world(&mut loaded, &paths, 2).expect_err("版本不匹配必须拒绝整份存档，不能静默重生成");
    assert_eq!(
        error.kind().code(),
        "save.generator_version_mismatch",
        "错误码要能被启动流程识别成「保留原档」"
    );
    assert!(error.kind().is_world_rejection());
    match error.kind() {
        SaveErrorKind::GeneratorVersionMismatch { saved, current } => {
            assert_eq!((*saved, *current), (1, 2));
        }
        other => panic!("期望 GeneratorVersionMismatch，得到 {other:?}"),
    }

    // 阶段一拒绝：世界没有被改动（没有 body、没有块）。
    let mut query = loaded.query_filtered::<Entity, With<VoxVolume>>();
    assert_eq!(query.iter(&loaded).count(), 0, "拒绝后世界必须保持空壳");
    drop(query);

    // 原档一个字节都不许改：不写新 region、不写 .recovered、不备份 .corrupt。
    assert_eq!(
        std::fs::read(paths.world_meta()).expect("读 world.meta"),
        meta_before,
        "拒绝读档不能改写 world.meta"
    );
    assert_eq!(
        std::fs::read(&region_path).expect("读 region"),
        region_before,
        "拒绝读档不能改写原 region"
    );
    assert_eq!(
        sorted_file_list(dir.path()),
        files_before,
        "拒绝读档不能新增任何文件"
    );
    assert!(
        !paths.recovered(&region_path).exists() && !paths.corrupt(&region_path).exists(),
        "版本不符不是损坏，不应产生 .recovered / .corrupt"
    );

    // 只读入口同样拒绝：只读查看也不能用重新生成的地形冒充原档。
    let mut read_only_world = test_world(1);
    let read_only = SavePaths::read_only(dir.path());
    let error = load_world_with_mode(&mut read_only_world, &read_only, 2, LoadMode::ReadOnly)
        .expect_err("只读模式也必须拒绝版本不符的已保存地形");
    assert_eq!(error.kind().code(), "save.generator_version_mismatch");
    assert_eq!(
        sorted_file_list(dir.path()),
        files_before,
        "只读拒绝不能写任何文件"
    );
}

/// 存档目录下的全部普通文件（相对路径升序 + 字节），用于断言「原档未被改写」。
fn sorted_file_list(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).expect("读存档目录") {
            let entry = entry.expect("读目录项");
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .expect("路径必须位于存档根目录下")
                    .to_path_buf();
                out.push((relative, std::fs::read(&path).expect("读文件")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn load_keeps_content_when_generator_version_matches() {
    let mut source = test_world(8);
    let (_, body_key) = spawn_island_with_chunks(
        &mut source,
        Vec3F::ZERO,
        true,
        BiomeId(2),
        &[ChunkKey::new(0, 0, 0)],
    );
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("fresh_version");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(1);
    let result = load_world(&mut loaded, &paths, 1)
        .expect("读档成功")
        .expect("world.meta 存在");

    assert_eq!(result.stats.stale_chunks, 0);
    let loaded_body = loaded
        .resource::<StableEntityIndex>()
        .entity(body_key.stable_id())
        .expect("body 实体必须存在");
    assert_eq!(
        loaded
            .get::<VoxVolume>(loaded_body)
            .expect("body 必须有 VoxVolume")
            .chunk_count(),
        1
    );
}

#[test]
fn load_restores_allocator_and_never_reuses_loaded_ids() {
    let mut source = test_world(3);
    let (_, body_key) = spawn_island_with_chunks(
        &mut source,
        Vec3F::ZERO,
        true,
        BiomeId(2),
        &[ChunkKey::new(0, 0, 0)],
    );

    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("allocator");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(1);
    load_world(&mut loaded, &paths, 1)
        .expect("读档成功")
        .expect("world.meta 存在");

    let next = loaded.resource::<StableIdAllocator>().next_id();
    assert_eq!(next, capture.meta.next_stable_entity_id);
    assert!(next > body_key.as_u64());

    let before = stable_ids(&loaded);
    let allocated = loaded.resource_mut::<StableIdAllocator>().allocate();
    assert_eq!(allocated.0, next, "恢复后第一次分配必须正好是 next");
    assert!(!before.contains(&allocated.0), "新 ID 不能与已加载 ID 冲突");
    assert!(!loaded
        .resource::<StableEntityIndex>()
        .contains_id(allocated));
}

#[test]
fn truncated_region_is_an_error_before_world_is_touched() {
    let mut source = test_world(4);
    let (_, body_key) = spawn_island_with_chunks(
        &mut source,
        Vec3F::ZERO,
        true,
        BiomeId(0),
        &[ChunkKey::new(0, 0, 0)],
    );

    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("truncated");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let region_path = paths.region(body_key, ChunkKey::new(0, 0, 0));
    assert!(region_path.exists(), "region 文件必须存在");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&region_path)
        .expect("打开 region");
    file.set_len(8).expect("截断 region");
    drop(file);

    let mut world = test_world(9);
    spawn_island_entity(&mut world, Vec3F::ZERO, true, BiomeId(0));
    let entities_before = world.iter_entities().count();
    let islands_before = world.resource::<IslandRegistry>().len();
    let next_before = world.resource::<StableIdAllocator>().next_id();

    let err = load_world(&mut world, &paths, 1).expect_err("截断的 region 必须报错");
    assert!(!err.path().is_empty());

    assert_eq!(
        world.iter_entities().count(),
        entities_before,
        "阶段一失败不能新建实体"
    );
    assert_eq!(
        world.resource::<IslandRegistry>().len(),
        islands_before,
        "阶段一失败不能改注册表"
    );
    assert_eq!(
        world.resource::<StableIdAllocator>().next_id(),
        next_before,
        "阶段一失败不能改发号器"
    );
    assert_eq!(world.resource::<StableEntityIndex>().len(), 1);
}

#[test]
fn same_save_loads_identically() {
    let mut source = test_world(5);
    source
        .resource_mut::<PersistRegistry>()
        .register::<TestMarker>()
        .expect("注册测试组件");
    let (_, body_key) = spawn_island_with_chunks(
        &mut source,
        Vec3F::new(
            FixedPoint::from_num(-1),
            FixedPoint::from_num(2),
            FixedPoint::from_num(0),
        ),
        false,
        BiomeId(4),
        &[ChunkKey::new(0, 0, 0), ChunkKey::new(4, 0, 0)],
    );
    let entity_id = source.resource_mut::<StableIdAllocator>().allocate();
    source.spawn((
        entity_id,
        TestMarker {
            value: 11,
            label: "deterministic".to_string(),
        },
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(body_key, ChunkKey::new(4, 0, 0)),
    ));

    let capture = capture_world(&mut source, 8, 2).expect("采集成功");
    let dir = TempDir::new("deterministic");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut first = test_world(1);
    let mut second = test_world(2);
    let first_result = load_world(&mut first, &paths, 2)
        .expect("第一次读档")
        .expect("world.meta 存在");
    let second_result = load_world(&mut second, &paths, 2)
        .expect("第二次读档")
        .expect("world.meta 存在");

    assert_eq!(first_result, second_result);
    assert_eq!(body_ids(&first), body_ids(&second), "body 键集合必须相等");
    assert_eq!(
        chunk_hashes(&first),
        chunk_hashes(&second),
        "块内容哈希必须相等"
    );
    assert_eq!(
        stable_ids(&first),
        stable_ids(&second),
        "实体 ID 集合必须相等"
    );
    assert_eq!(
        first.resource::<IslandRegistry>().len(),
        second.resource::<IslandRegistry>().len()
    );
}

#[test]
fn orphan_regions_are_counted_not_deleted_or_rejected() {
    let mut source = test_world(6);
    let (_, body_key) = spawn_island_with_chunks(
        &mut source,
        Vec3F::ZERO,
        true,
        BiomeId(1),
        &[ChunkKey::new(0, 0, 0)],
    );
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("orphan");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let orphan = BodyKey::new(StableEntityId(999));
    let orphan_dir = paths.body_dir(orphan);
    std::fs::create_dir_all(&orphan_dir).expect("创建孤儿 body 目录");
    let source_region = paths.region(body_key, ChunkKey::new(0, 0, 0));
    let orphan_region = paths.region(orphan, ChunkKey::new(0, 0, 0));
    std::fs::copy(&source_region, &orphan_region).expect("复制孤儿 region");
    let recovered = PathBuf::from(format!("{}.recovered", orphan_region.display()));
    std::fs::copy(&source_region, &recovered).expect("复制 recovered");
    let tmp = PathBuf::from(format!("{}.tmp", orphan_region.display()));
    std::fs::write(&tmp, b"garbage").expect("写 tmp");

    let mut loaded = test_world(1);
    let result = load_world(&mut loaded, &paths, 1)
        .expect("孤儿 region 不是错误")
        .expect("world.meta 存在");

    assert_eq!(
        result.stats.orphan_regions, 1,
        "主文件与 recovered 只算一个"
    );
    assert_eq!(result.stats.bodies, 1);
    assert_eq!(result.stats.chunks, 1);
    assert!(orphan_region.exists(), "孤儿 region 不能被删");
    assert!(recovered.exists(), "孤儿 recovered 不能被删");
}

const TEST_PARAM_SPECS: &[ParamSpec] = &[
    ParamSpec {
        key: "flag",
        ty: ParamType::Bool,
        default: 0,
        scope: ParamScope::World,
        group: "test",
        visible_if: None,
    },
    ParamSpec {
        key: "ratio",
        ty: ParamType::Fixed {
            scale: 1000,
            min: 0,
            max: 10_000,
            step: 10,
        },
        default: 1000,
        scope: ParamScope::World,
        group: "test",
        visible_if: None,
    },
];

static TEST_MANIFEST: ModManifest = ModManifest {
    id: "test",
    version: 7,
    engine_api: 1,
    load_after: &[],
    load_after_optional: &[],
    conflicts: &[],
    exclusive_groups: &[],
    params: TEST_PARAM_SPECS,
    actions: &[],
    presentation: &[],
};

#[test]
fn load_applies_saved_world_params_and_mod_records() {
    let overrides = BTreeMap::from([
        ("test.flag".to_string(), 1),
        ("test.ratio".to_string(), 2500),
    ]);
    let mut source = test_world(0xABCD);
    source.insert_resource(ParamTable::resolve(&[&TEST_MANIFEST], &overrides).expect("解析参数表"));

    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    assert_eq!(
        capture.meta.mods,
        vec![ModRecord {
            id: "test".to_string(),
            version: 7,
        }]
    );
    assert_eq!(capture.meta.params.len(), 2);

    let dir = TempDir::new("params");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(1);
    loaded.insert_resource(
        ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析默认参数表"),
    );
    loaded.insert_resource(applied_mod_set(&[("test", 7)]));
    load_world(&mut loaded, &paths, 1)
        .expect("读档成功")
        .expect("world.meta 存在");

    let table = loaded.resource::<ParamTable>();
    assert_eq!(table.get("test.flag").map(|entry| entry.value), Some(1));
    assert_eq!(
        table.get("test.ratio").map(|entry| entry.value),
        Some(2500),
        "存档里的世界参数必须覆盖默认值"
    );
    assert_eq!(
        table.mods().collect::<Vec<_>>(),
        vec![("test", 7)],
        "mod 清单必须随存档往返"
    );
}

#[test]
fn load_rejects_unknown_saved_param_key() {
    let overrides = BTreeMap::from([("test.flag".to_string(), 1)]);
    let mut source = test_world(1);
    source.insert_resource(ParamTable::resolve(&[&TEST_MANIFEST], &overrides).expect("解析参数表"));
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("params_unknown");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut meta = capture.meta.clone();
    meta.params[1].key = "test.zzz".to_string();
    write_world_meta(&paths, &meta).expect("写 meta");

    let mut loaded = test_world(1);
    loaded.insert_resource(
        ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析默认参数表"),
    );
    loaded.insert_resource(applied_mod_set(&[("test", 7)]));
    let error = load_world(&mut loaded, &paths, 1).expect_err("未知参数 key 必须拒绝整档");
    assert!(
        error.to_string().contains("未知参数"),
        "错误应指出未知 key，实际：{error}"
    );
}

/// 未发布前不做旧档兼容：meta 缺动作表段（动作表写进 meta 之前的 v2）必须拒绝，
/// 否则 mod 动作位无法还原、读档结果会静默漂移。
#[test]
fn meta_without_action_table_is_rejected() {
    let mut source = test_world(1);
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    assert!(
        capture.meta.actions.is_empty(),
        "没有 ResolvedActions 时采集到空表"
    );
    let dir = TempDir::new("broken_actions");
    let paths = SavePaths::new(dir.path());
    write_world_meta(&paths, &capture.meta).expect("写 meta");

    let mut loaded = test_world(1);
    loaded.insert_resource(
        ResolvedActions::resolve(CoreActions::table(), &[]).expect("核心动作表解析"),
    );
    let error = load_world(&mut loaded, &paths, 1).expect_err("缺动作表必须拒绝");
    assert!(
        error.to_string().contains("动作"),
        "错误应指向动作表，实际：{error}"
    );
}

/// 计划的输出顺序是确定性契约：body 按 BodyKey 升序、每个 body 的 region
/// 按 region 键升序，与插入顺序 / 磁盘枚举顺序无关。
#[test]
fn build_plan_orders_bodies_and_regions() {
    let mut source = test_world(7);
    let mut expected: Vec<BodyKey> = Vec::new();
    for index in 0..3u8 {
        let drift = Vec3F::new(
            FixedPoint::from_num(i64::from(index)),
            FixedPoint::ZERO,
            FixedPoint::ZERO,
        );
        let (_, body_key) = spawn_island_with_chunks(
            &mut source,
            drift,
            index % 2 == 0,
            BiomeId(index),
            &[ChunkKey::new(0, 0, 0), ChunkKey::new(4, 0, 0)],
        );
        expected.push(body_key);
    }

    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("plan_order");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let meta = read_world_meta(&paths)
        .expect("读 meta")
        .expect("world.meta 存在");
    let reader = test_world(1);
    let plan = build_plan(&reader, &paths, meta, 1, LoadMode::Normal).expect("建计划成功");

    expected.sort_unstable();
    let keys: Vec<BodyKey> = plan.bodies.iter().map(|body| body.key).collect();
    assert_eq!(keys, expected, "body 必须按 BodyKey 升序");
    assert_eq!(plan.chunk_count, expected.len() * 2, "每个 body 两块");

    for body in &plan.bodies {
        let regions: Vec<ChunkKey> = body
            .regions
            .iter()
            .map(|file| region_of(*file.chunks.keys().next().expect("region 非空")))
            .collect();
        let mut sorted = regions.clone();
        sorted.sort_unstable();
        assert_eq!(regions, sorted, "region 必须按 region 键升序");
        assert_eq!(regions.len(), 2, "每个 body 两个 region");
    }
}

// ---- mod 集合、动作表与插件序列的读档硬校验 ----

use crate::input::CoreActions;
use crate::world::ActivePlugins;

/// 读档只读校验的指纹：种子、稳定 ID、body 集合、区块内容哈希。
#[derive(Debug, PartialEq, Eq)]
struct WorldFingerprint {
    seed: u64,
    stable_ids: BTreeSet<u64>,
    bodies: BTreeSet<u64>,
    chunks: BTreeMap<(u64, ChunkKey), u64>,
}

fn fingerprint(world: &World) -> WorldFingerprint {
    WorldFingerprint {
        seed: world.resource::<WorldSeed>().0,
        stable_ids: stable_ids(world),
        bodies: body_ids(world),
        chunks: chunk_hashes(world),
    }
}

/// 世界里先放一个实体，用来验证校验失败时它不会被改动。
fn spawn_marker(world: &mut World, id: u64) {
    world
        .spawn(TestMarker {
            value: 1,
            label: "keep".to_string(),
        })
        .insert(StableEntityId(id));
}

fn applied_mod_set(mods: &[(&str, u32)]) -> AppliedModSet {
    AppliedModSet {
        mod_set_hash: 0x5EED,
        mods: mods
            .iter()
            .map(|(id, version)| ModRef {
                id: (*id).to_string(),
                version: *version,
            })
            .collect(),
    }
}

fn resolved_actions(mods: &'static [(&'static str, &'static [&'static str])]) -> ResolvedActions {
    ResolvedActions::resolve(CoreActions::table(), mods).expect("测试动作表应能解析")
}

#[test]
fn load_rejects_changed_mod_set() {
    let mut source = test_world(0x51);
    source.insert_resource(
        ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析默认参数表"),
    );
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    assert_eq!(
        capture.meta.mods,
        vec![ModRecord {
            id: "test".to_string(),
            version: 7,
        }]
    );

    let dir = TempDir::new("mod_drift");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    // 1) 存档加载过 mod，当前装配里没有。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(applied_mod_set(&[]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("缺少 mod 必须拒绝整档");
    assert!(
        error.to_string().contains("当前装配里没有"),
        "错误应指出缺失的 mod，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 2) 同名 mod 版本不一致。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(applied_mod_set(&[("test", 8)]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("版本不一致必须拒绝整档");
    assert!(
        error.to_string().contains("版本不一致"),
        "错误应指出版本不一致，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 3) 当前装配多出存档没记录过的 mod。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(applied_mod_set(&[("test", 7), ("ghost", 1)]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("多出 mod 必须拒绝整档");
    assert!(
        error.to_string().contains("存档没有记录"),
        "错误应指出多出的 mod，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");
}

#[test]
fn load_accepts_matching_mod_set_and_action_table() {
    const MODS: &[(&str, &[&str])] = &[("test", &["mod.build"])];
    let mut source = test_world(0x52);
    source.insert_resource(
        ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析默认参数表"),
    );
    source.insert_resource(resolved_actions(MODS));
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    assert_eq!(capture.meta.mods.len(), 1);
    assert_eq!(
        capture.meta.actions.len(),
        CoreActions::table().len() + 1,
        "core 动作 + 1 个 mod 动作都要进 meta"
    );
    assert!(
        capture
            .meta
            .actions
            .windows(2)
            .all(|pair| pair[0].name < pair[1].name),
        "meta.actions 必须按 name 严格升序"
    );

    let dir = TempDir::new("mod_match");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(1);
    loaded.insert_resource(
        ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析默认参数表"),
    );
    loaded.insert_resource(applied_mod_set(&[("test", 7)]));
    loaded.insert_resource(resolved_actions(MODS));
    load_world(&mut loaded, &paths, 1)
        .expect("一致的 mod 集合与动作表必须放行")
        .expect("world.meta 存在");
}

#[test]
fn load_rejects_action_table_drift() {
    const MODS: &[(&str, &[&str])] = &[("test", &["mod.build"])];
    let mut source = test_world(0x53);
    source.insert_resource(resolved_actions(MODS));
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    assert!(!capture.meta.actions.is_empty());

    let dir = TempDir::new("action_drift");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    // 1) 条数不一致（当前表没有 mod 动作）。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(resolved_actions(&[]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("动作表条数不一致必须拒绝");
    assert!(
        error.to_string().contains("动作表条数不一致"),
        "错误应指出条数不一致，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 2) 条数相同但名字不同。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(resolved_actions(&[("test", &["mod.other"])]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("动作表内容不一致必须拒绝");
    assert!(
        error.to_string().contains("动作表记录与存档不一致"),
        "错误应指出具体动作，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 3) 存档带动作表但世界没有运行期动作表。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("缺少动作表资源必须拒绝");
    assert!(
        error.to_string().contains("ResolvedActions"),
        "错误应指出缺失的资源，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");
}

// ---- 插件装配序列的读档硬校验 ----

#[test]
fn load_rejects_plugin_drift() {
    let mut source = test_world(0x54);
    source.insert_resource(resolved_actions(&[]));
    source.insert_resource(ActivePlugins::new(vec!["core.world", "core.terrain"]));
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    assert_eq!(
        capture.meta.plugins,
        vec!["core.world".to_string(), "core.terrain".to_string()],
        "装配顺序必须原样进 meta"
    );

    let dir = TempDir::new("plugin_drift");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    // 1) 集合相同但顺序不同。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(resolved_actions(&[]));
    loaded.insert_resource(ActivePlugins::new(vec!["core.terrain", "core.world"]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("顺序不一致必须拒绝整档");
    assert!(
        error.to_string().contains("装配顺序"),
        "错误应指出装配顺序，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 2) 当前装配少了存档记录的插件。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(resolved_actions(&[]));
    loaded.insert_resource(ActivePlugins::new(vec!["core.world"]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("缺少插件必须拒绝整档");
    assert!(
        error.to_string().contains("当前注册表里没有"),
        "错误应指出缺失的插件，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 3) 当前装配多出存档没记录过的插件。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(resolved_actions(&[]));
    loaded.insert_resource(ActivePlugins::new(vec![
        "core.world",
        "core.terrain",
        "core.extra",
    ]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("多出插件必须拒绝整档");
    assert!(
        error.to_string().contains("存档没有记录"),
        "错误应指出多出的插件，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");

    // 4) 世界根本没跑注册表，无法核对装配序列。
    let mut loaded = test_world(1);
    spawn_marker(&mut loaded, 42);
    loaded.insert_resource(resolved_actions(&[]));
    let before = fingerprint(&loaded);
    let error = load_world(&mut loaded, &paths, 1).expect_err("缺少 ActivePlugins 必须拒绝");
    assert!(
        error.to_string().contains("ActivePlugins"),
        "错误应指出缺失的资源，实际：{error}"
    );
    assert_eq!(fingerprint(&loaded), before, "校验失败时 world 不得改动");
}

#[test]
fn readonly_load_accepts_identity_drift() {
    let mut source = test_world(0x56);
    source.insert_resource(resolved_actions(&[]));
    source.insert_resource(ActivePlugins::new(vec!["core.world", "core.terrain"]));
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");
    let dir = TempDir::new("readonly_drift");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    // 正常读档：装配顺序不同，必须拒绝。
    let mut normal = test_world(1);
    normal.insert_resource(resolved_actions(&[]));
    normal.insert_resource(ActivePlugins::new(vec!["core.terrain", "core.world"]));
    let error = load_world(&mut normal, &paths, 1).expect_err("正常读档必须校验装配");
    assert!(
        error.to_string().contains("装配顺序"),
        "错误应指出装配顺序，实际：{error}"
    );

    // 只读读档：跳过身份校验，但仍能恢复出存档内容。
    let mut readonly = test_world(1);
    readonly.insert_resource(crate::input::ReadOnlySession);
    let loaded = load_world_with_mode(&mut readonly, &paths, 1, LoadMode::ReadOnly)
        .expect("只读读档不做身份校验")
        .expect("world.meta 存在");
    assert_eq!(
        loaded.stats.bodies,
        capture.meta.bodies.len(),
        "只读读档也要把 body 全部恢复出来"
    );

    // 差异必须留下来：当前既没有 ActivePlugins 也没有动作表。
    let diff = readonly
        .get_resource::<WorldLoadDiff>()
        .expect("只读读档成功后必须写入差异资源");
    assert_eq!(
        diff.plugins.missing,
        vec!["core.terrain".to_string(), "core.world".to_string()],
        "当前装配为空，存档里的插件都应报缺失（缺失集合按字典序）"
    );
    assert!(diff.plugins.extra.is_empty());
    assert!(!diff.plugins.order_changed);
    assert_eq!(
        diff.actions.len(),
        capture.meta.actions.len(),
        "当前动作表为空，存档里的每条动作都应报缺失"
    );
    assert!(
        diff.actions
            .iter()
            .all(|entry| matches!(entry, ActionDiff::Missing { .. })),
        "只读世界没有动作表，不应出现多余或变化项"
    );
}

#[test]
fn compute_load_diff_reports_mod_plugin_action_and_param_drift() {
    let mut world = test_world(0x5A);
    let resolved = resolved_actions(&[("test", &["fish"])]);
    let mut saved_actions: Vec<ActionRecord> = resolved
        .table()
        .iter()
        .map(|def| ActionRecord {
            name: def.name.to_string(),
            action: def.action.0,
            channel_bit: def.channel_bit,
        })
        .collect();
    saved_actions.retain(|record| record.name != "interact");
    if let Some(record) = saved_actions
        .iter_mut()
        .find(|record| record.name == "jump")
    {
        record.action = 105;
    }
    saved_actions.push(ActionRecord {
        name: "legacy".to_string(),
        action: 900,
        channel_bit: 40,
    });

    let table = ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析参数表");
    let mut saved_params = table.world_values();
    for record in &mut saved_params {
        if record.key == "test.flag" {
            record.value = 1;
        }
    }

    let meta = WorldMeta {
        mods: vec![ModRecord {
            id: "test".to_string(),
            version: 7,
        }],
        actions: saved_actions,
        plugins: vec!["core.extra".to_string(), "core.world".to_string()],
        params: saved_params,
        ..Default::default()
    };

    world.insert_resource(resolved);
    world.insert_resource(table);
    world.insert_resource(ActivePlugins::new(vec!["core.world", "core.extra"]));
    // 当前装配里没有 test mod。
    world.insert_resource(applied_mod_set(&[]));

    let diff = compute_load_diff(&world, &meta);
    assert_eq!(
        diff.mods,
        vec![ModDiff::Missing {
            id: "test".to_string(),
            saved_version: 7,
        }]
    );
    assert!(diff.plugins.missing.is_empty());
    assert!(diff.plugins.extra.is_empty());
    assert!(
        diff.plugins.order_changed,
        "集合相同、顺序不同必须报顺序变化"
    );
    assert_eq!(
        diff.plugins.saved,
        vec!["core.extra".to_string(), "core.world".to_string()]
    );
    assert_eq!(
        diff.plugins.current,
        vec!["core.world".to_string(), "core.extra".to_string()]
    );

    assert!(
        diff.actions.iter().any(|entry| matches!(
            entry,
            ActionDiff::Extra { name, .. } if name == "interact"
        )),
        "当前有、存档没有的动作应报多余：{:?}",
        diff.actions
    );
    assert!(
        diff.actions.iter().any(|entry| matches!(
            entry,
            ActionDiff::Missing { name, .. } if name == "legacy"
        )),
        "存档有、当前没有的动作应报缺失：{:?}",
        diff.actions
    );
    assert!(
        diff.actions.iter().any(|entry| matches!(
            entry,
            ActionDiff::Changed {
                name,
                saved_action,
                current_action,
                ..
            } if name == "jump" && *saved_action == 105 && *current_action == 5
        )),
        "同名动作 ID 变化应报 changed：{:?}",
        diff.actions
    );

    assert!(
        diff.params.iter().any(|entry| matches!(
            entry,
            ParamDiff::Changed { saved, current }
                if saved.key == "test.flag" && saved.value == 1 && current.value == 0
        )),
        "世界参数值变化应报 changed：{:?}",
        diff.params
    );
    assert!(!diff.is_empty());
}

#[test]
fn compute_load_diff_reports_extra_entries_and_version_mismatch() {
    let mut world = test_world(0x5C);
    let resolved = resolved_actions(&[]);
    let table = ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析参数表");
    let mut saved_params = table.world_values();
    saved_params.retain(|record| record.key != "test.flag");
    saved_params.push(ParamRecord {
        key: "test.gone".to_string(),
        ty: 0,
        scale: 0,
        value: 0,
    });

    let meta = WorldMeta {
        mods: vec![ModRecord {
            id: "test".to_string(),
            version: 7,
        }],
        actions: resolved
            .table()
            .iter()
            .map(|def| ActionRecord {
                name: def.name.to_string(),
                action: def.action.0,
                channel_bit: def.channel_bit,
            })
            .collect(),
        plugins: vec!["core.world".to_string()],
        params: saved_params,
        ..Default::default()
    };

    world.insert_resource(resolved);
    world.insert_resource(table);
    world.insert_resource(ActivePlugins::new(vec!["core.world", "core.extra"]));
    world.insert_resource(applied_mod_set(&[("test", 9)]));

    let diff = compute_load_diff(&world, &meta);
    assert_eq!(
        diff.mods,
        vec![ModDiff::VersionMismatch {
            id: "test".to_string(),
            saved: 7,
            current: 9,
        }]
    );
    assert_eq!(diff.plugins.extra, vec!["core.extra".to_string()]);
    assert!(diff.plugins.missing.is_empty());
    assert!(
        diff.params.iter().any(|entry| matches!(
            entry,
            ParamDiff::Extra { record } if record.key == "test.flag"
        )),
        "当前有、存档没有的参数应报多余：{:?}",
        diff.params
    );
    assert!(
        diff.params.iter().any(|entry| matches!(
            entry,
            ParamDiff::Missing { record } if record.key == "test.gone"
        )),
        "存档有、当前没有的参数应报缺失：{:?}",
        diff.params
    );
    assert!(diff.actions.is_empty(), "动作表一致不应有动作差异");
    assert!(!diff.is_empty());
}

#[test]
fn compute_load_diff_ignores_plugins_omitted_by_readonly_profile() {
    let mut world = test_world(0x5D);
    let resolved = resolved_actions(&[]);
    let table = ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析参数表");
    let mods = applied_mod_set(&[("test", 7)]);

    let meta = WorldMeta {
        mods: mods
            .mods
            .iter()
            .map(|entry| ModRecord {
                id: entry.id.clone(),
                version: entry.version,
            })
            .collect(),
        actions: resolved
            .table()
            .iter()
            .map(|def| ActionRecord {
                name: def.name.to_string(),
                action: def.action.0,
                channel_bit: def.channel_bit,
            })
            .collect(),
        // 存档来自普通会话，含只读 profile 主动剔除的 gameplay。
        plugins: vec!["core.world".to_string(), "gameplay".to_string()],
        params: table.world_values(),
        ..Default::default()
    };

    world.insert_resource(resolved);
    world.insert_resource(table);
    world.insert_resource(mods);
    world.insert_resource(ActivePlugins::new(vec!["core.world"]));

    let diff = compute_load_diff(&world, &meta);
    assert!(
        diff.plugins.missing.is_empty(),
        "只读主动剔除的插件不应报缺失：{:?}",
        diff.plugins.missing
    );
    assert!(!diff.plugins.order_changed);
    assert!(
        diff.is_empty(),
        "除只读裁剪外身份一致时不应有差异：{diff:?}"
    );
}

#[test]
fn compute_load_diff_is_empty_when_identity_matches() {
    let mut world = test_world(0x5B);
    let resolved = resolved_actions(&[]);
    let table = ParamTable::resolve(&[&TEST_MANIFEST], &BTreeMap::new()).expect("解析参数表");
    let mods = applied_mod_set(&[("test", 7)]);

    let meta = WorldMeta {
        mods: mods
            .mods
            .iter()
            .map(|entry| ModRecord {
                id: entry.id.clone(),
                version: entry.version,
            })
            .collect(),
        actions: resolved
            .table()
            .iter()
            .map(|def| ActionRecord {
                name: def.name.to_string(),
                action: def.action.0,
                channel_bit: def.channel_bit,
            })
            .collect(),
        plugins: vec!["core.world".to_string(), "core.terrain".to_string()],
        params: table.world_values(),
        ..Default::default()
    };

    world.insert_resource(resolved);
    world.insert_resource(table);
    world.insert_resource(mods);
    world.insert_resource(ActivePlugins::new(vec!["core.world", "core.terrain"]));

    let diff = compute_load_diff(&world, &meta);
    assert!(diff.is_empty(), "身份完全一致时不应有差异：{diff:?}");
}

#[test]
fn load_accepts_matching_plugins() {
    let mut source = test_world(0x55);
    source.insert_resource(resolved_actions(&[]));
    source.insert_resource(ActivePlugins::new(vec!["core.world", "core.terrain"]));
    let capture = capture_world(&mut source, 1, 1).expect("采集成功");

    let dir = TempDir::new("plugin_match");
    let paths = SavePaths::new(dir.path());
    write_capture(&paths, &capture).expect("落盘成功");

    let mut loaded = test_world(1);
    loaded.insert_resource(resolved_actions(&[]));
    loaded.insert_resource(ActivePlugins::new(vec!["core.world", "core.terrain"]));
    load_world(&mut loaded, &paths, 1)
        .expect("一致的插件序列必须放行")
        .expect("world.meta 存在");
}

#[test]
fn readonly_v3_restores_display_and_persistent_components_with_rule_drift() {
    use crate::privacy::ExactHealth;
    use crate::rules::{Hunger, PreparedRules, RuleTick};
    use game_engine::save::read_world_meta_with_frozen;

    let (dir, _paths, meta, frozen) = build_v3_slot("readonly_v3_drift", true, 60.0);
    let files_before = sorted_file_list(dir.path());
    let mut world = readonly_test_world(1);
    world.insert_resource(PreparedRules::builtin(false).unwrap());
    world.insert_resource(bevy::prelude::Time::<bevy::prelude::Fixed>::from_hz(50.0));
    let ro_paths = SavePaths::read_only(dir.path());
    let loaded = load_world_with_mode(&mut world, &ro_paths, 1, LoadMode::ReadOnly)
        .expect("只读打开允许规则身份漂移")
        .expect("world.meta 存在");
    assert_eq!(loaded.world_tick, meta.world_tick);
    let entity = world
        .resource::<StableEntityIndex>()
        .entity(StableEntityId(42))
        .expect("冻结主体必须恢复");
    assert_eq!(world.get::<ExactHealth>(entity).unwrap().current, 10);
    assert_eq!(world.get::<Hunger>(entity).unwrap().current(), 0);
    assert_eq!(world.get::<TestMarker>(entity).unwrap().value, 77);
    assert_eq!(
        world
            .get::<bevy::prelude::Transform>(entity)
            .unwrap()
            .translation,
        bevy::prelude::Vec3::new(1.0, 2.0, 3.0)
    );
    assert!(
        !world.contains_resource::<RuleTick>(),
        "只读不得安装规则运行时"
    );
    assert!(
        world
            .query::<&game_engine::actor::ActorInstance>()
            .iter(&world)
            .next()
            .is_none(),
        "只读不得安装 Actor 实例"
    );
    let diff = world.resource::<WorldLoadDiff>();
    assert_eq!(diff.rules.saved_survival, Some(true));
    assert_eq!(diff.rules.current_survival, Some(false));
    assert!(diff.rules.saved_step_nanos.is_some());
    assert!(diff.rules.current_step_nanos.is_some());
    assert_ne!(diff.rules.saved_step_nanos, diff.rules.current_step_nanos);
    assert_ne!(diff.rules.saved_rules, diff.rules.current_rules);
    assert_ne!(diff.rules.saved_identity, diff.rules.current_identity);
    assert!(diff.rules.identity_changed);
    assert!(diff.rules.rules_changed);
    assert!(diff.rules.step_changed);
    assert!(diff.rules.survival_changed);
    assert!(!diff.is_empty());
    assert_eq!(diff.mods, Vec::<ModDiff>::new());
    assert_eq!(diff.plugins, PluginDiff::default());
    assert_eq!(diff.actions, Vec::<ActionDiff>::new());
    assert_eq!(diff.params, Vec::<ParamDiff>::new());
    assert_eq!(sorted_file_list(dir.path()), files_before, "只读绝不能写盘");
    // 存档中的冻结字节保持可读且未变。
    assert_eq!(
        read_world_meta_with_frozen(&SavePaths::read_only(dir.path()))
            .unwrap()
            .unwrap()
            .1,
        Some(frozen)
    );
}

#[test]
fn readonly_v3_rejects_corrupt_structures_and_states_without_writing() {
    use game_engine::save::write_world_meta_with_frozen;

    type Mutation = fn(&mut WorldMeta, &mut FrozenWorld);
    fn section<'a>(frozen: &'a mut FrozenWorld, id: &str) -> &'a mut Vec<u8> {
        &mut frozen
            .sections
            .iter_mut()
            .find(|section| section.id == id)
            .unwrap()
            .payload
    }
    let mutations: &[(&str, Mutation)] = &[
        ("missing-program", |_, frozen| {
            frozen.sections.retain(|s| s.id != "core:program");
        }),
        ("missing-config", |_, frozen| {
            frozen.sections.retain(|s| s.id != "core:config");
        }),
        ("truncated-program", |_, frozen| {
            section(frozen, "core:program").pop();
        }),
        ("truncated-schedule", |_, frozen| {
            section(frozen, "core:schedule").pop();
        }),
        ("dynamic-fingerprint", |_, frozen| {
            section(frozen, "core:rules")[2] ^= 1;
        }),
        ("dynamic-tick", |_, frozen| {
            section(frozen, "core:rules")[34] ^= 1;
        }),
        ("config-tick", |_, frozen| {
            let mut config: serde_json::Value =
                serde_json::from_slice(section(frozen, "core:config")).unwrap();
            config["tick"] = serde_json::json!(config["tick"].as_u64().unwrap() + 7);
            *section(frozen, "core:config") = serde_json::to_vec(&config).unwrap();
        }),
        ("bad-subject-id", |_, frozen| {
            let mut subjects: serde_json::Value =
                serde_json::from_slice(section(frozen, "core:subjects")).unwrap();
            subjects[0][0] = serde_json::json!(0);
            *section(frozen, "core:subjects") = serde_json::to_vec(&subjects).unwrap();
        }),
        ("bad-subject-health", |_, frozen| {
            let mut subjects: serde_json::Value =
                serde_json::from_slice(section(frozen, "core:subjects")).unwrap();
            for subject in subjects.as_array_mut().unwrap() {
                if subject[1].is_object() {
                    subject[1]["max"] = serde_json::json!(0);
                    break;
                }
            }
            *section(frozen, "core:subjects") = serde_json::to_vec(&subjects).unwrap();
        }),
        ("bad-actors", |_, frozen| {
            *section(frozen, "core:actors") = b"not-json".to_vec();
        }),
        ("bad-deaths", |_, frozen| {
            section(frozen, "core:deaths").pop();
        }),
    ];
    let (_dir, paths, meta, frozen) = build_v3_slot("readonly_v3_bad", true, 60.0);
    let writable = SavePaths::new(paths.root());
    for (name, mutate) in mutations {
        let mut changed_meta = meta.clone();
        let mut changed_frozen = frozen.clone();
        mutate(&mut changed_meta, &mut changed_frozen);
        write_world_meta_with_frozen(&writable, &changed_meta, Some(&changed_frozen)).unwrap();
        let before = sorted_file_list(paths.root());
        let mut world = readonly_test_world(1);
        let error = load_world_with_mode(
            &mut world,
            &SavePaths::read_only(paths.root()),
            1,
            LoadMode::ReadOnly,
        )
        .expect_err(name);
        assert!(
            error.path().starts_with("world.rules") || error.path().starts_with("load."),
            "{name}: 应走结构化拒绝，实际 {error}"
        );
        assert!(world.contains_resource::<crate::world::save::SaveBlocked>());
        assert_eq!(
            stable_ids(&world),
            BTreeSet::new(),
            "{name}: 阶段一拒绝不得改世界"
        );
        assert_eq!(
            sorted_file_list(paths.root()),
            before,
            "{name}: 只读拒绝不得写盘"
        );
    }
}

#[test]
fn normal_v3_still_rejects_identity_and_step_drift() {
    use crate::rules::{PreparedRules, RuleSaveSession};

    let (_dir, paths, _meta, frozen) = build_v3_slot("normal_v3_drift", true, 60.0);
    let files_before = sorted_file_list(paths.root());
    for (prepared, hz) in [
        (PreparedRules::builtin(false).unwrap(), 60.0),
        (PreparedRules::builtin(true).unwrap(), 50.0),
    ] {
        let mut world = test_world(1);
        world
            .resource_mut::<PersistRegistry>()
            .register::<TestMarker>()
            .unwrap();
        world.insert_resource(prepared);
        world.insert_resource(bevy::prelude::Time::<bevy::prelude::Fixed>::from_hz(hz));
        world.insert_resource(RuleSaveSession(Some(frozen.clone())));
        let error = load_world_with_mode(
            &mut world,
            &SavePaths::read_only(paths.root()),
            1,
            LoadMode::Normal,
        )
        .expect_err("正常模式必须拒绝规则/步长漂移");
        assert_eq!(error.path(), "world.rules");
        assert_eq!(sorted_file_list(paths.root()), files_before);
    }
}

#[test]
fn readonly_v3_with_identity_reports_module_and_readable_rule_diffs() {
    use crate::rules::source::{with_options, Options};
    use crate::rules::RuleChangeKind;

    let (dir, _paths, _meta, frozen) = build_v3_slot("readonly_v3_identity_diff", true, 60.0);
    assert!(
        frozen
            .sections
            .iter()
            .any(|section| section.id == crate::rules::identity::IDENTITY_SECTION_ID),
        "新 v3 存档必须带分模块身份段"
    );
    let files_before = sorted_file_list(dir.path());
    let prepared = with_options(
        &[],
        Options {
            survival: Some(true),
            interval_ticks: Some(30),
            damage_amount: None,
        },
    )
    .unwrap()
    .into_prepared();
    let mut world = readonly_test_world(1);
    world.insert_resource(prepared);
    world.insert_resource(bevy::prelude::Time::<bevy::prelude::Fixed>::from_hz(60.0));
    let loaded = load_world_with_mode(
        &mut world,
        &SavePaths::read_only(dir.path()),
        1,
        LoadMode::ReadOnly,
    )
    .expect("带 core:identity 的 v3 只读打开成功")
    .expect("world.meta 存在");
    assert_eq!(loaded.world_tick, _meta.world_tick);

    let diff = world.resource::<WorldLoadDiff>();
    assert!(diff.rules.identity_changed);
    assert!(diff.rules.rules_changed);
    assert!(diff.rules.modules_available);
    assert!(diff.rules.rule_changes_available);
    assert!(diff.rules.modules_fallback.is_none());
    assert!(diff.rules.rule_changes_fallback.is_none());
    let program = diff
        .rules
        .modules
        .iter()
        .find(|module| module.id == "core:program")
        .expect("规则程序子指纹应发生变化");
    assert!(program.changed);
    assert_ne!(program.saved_fingerprint, program.current_fingerprint);
    assert!(diff
        .rules
        .modules
        .iter()
        .all(|module| module.id != "core:schedule" && module.id != "core:simulation"));
    let interval = diff
        .rules
        .rule_changes
        .iter()
        .find(|change| change.rule == "core:starvation" && change.field == "interval_ticks")
        .expect("应报告周期字段差异");
    assert_eq!(interval.kind, RuleChangeKind::Modified);
    assert_eq!(interval.saved.as_deref(), Some("60"));
    assert_eq!(interval.current.as_deref(), Some("30"));
    assert!(!diff.is_empty());
    assert_eq!(
        sorted_file_list(dir.path()),
        files_before,
        "只读差异报告不得写盘"
    );
}

#[test]
fn readonly_legacy_v3_without_identity_reports_explicit_fallback() {
    use crate::rules::source::{with_options, Options};
    use game_engine::save::write_world_meta_with_frozen;

    let (dir, paths, meta, frozen) = build_v3_slot("readonly_v3_legacy_identity", true, 60.0);
    let mut legacy = frozen.clone();
    legacy.sections.retain(|section| {
        section.id != crate::rules::identity::IDENTITY_SECTION_ID
            && section.id != "core:diagnostics"
    });
    assert_eq!(legacy.sections.len(), 7);
    write_world_meta_with_frozen(&paths, &meta, Some(&legacy)).unwrap();
    let files_before = sorted_file_list(dir.path());

    let prepared = with_options(
        &[],
        Options {
            survival: Some(true),
            interval_ticks: Some(30),
            damage_amount: None,
        },
    )
    .unwrap()
    .into_prepared();
    let mut world = readonly_test_world(1);
    world.insert_resource(prepared);
    world.insert_resource(bevy::prelude::Time::<bevy::prelude::Fixed>::from_hz(60.0));
    load_world_with_mode(
        &mut world,
        &SavePaths::read_only(dir.path()),
        1,
        LoadMode::ReadOnly,
    )
    .expect("旧 v3 无 core:identity 仍可只读读取")
    .expect("world.meta 存在");

    let diff = world.resource::<WorldLoadDiff>();
    assert!(diff.rules.identity_changed);
    assert!(diff.rules.rules_changed);
    assert!(diff.rules.saved_identity.is_some());
    assert!(diff.rules.current_identity.is_some());
    assert!(!diff.rules.modules_available);
    assert!(diff.rules.rule_changes_available);
    assert!(diff.rules.modules.is_empty());
    assert!(diff.rules.rule_changes.iter().any(|change| {
        change.rule == "core:starvation"
            && change.field == "interval_ticks"
            && change.saved.as_deref() == Some("60")
            && change.current.as_deref() == Some("30")
    }));
    assert!(diff
        .rules
        .modules_fallback
        .as_deref()
        .is_some_and(|reason| reason.contains("core:identity")));
    assert!(diff.rules.rule_changes_fallback.is_none());
    assert!(!diff.is_empty());
    assert_eq!(sorted_file_list(dir.path()), files_before);
}
