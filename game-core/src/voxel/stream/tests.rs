use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use game_engine::identity::{StableEntityId, StableIdPlugin, StableIdWorldExt};
use game_engine::math::FixedPoint;
use game_engine::presentation::voxel::raw_halo_has_solid_interior;
use game_engine::residency::ChunkAnchor;
use game_engine::save::{
    export_chunk, read_region, write_world_meta, AttachTag, BodyKind as SaveBodyKind, BodyRecord,
    EntityRecord, OpaqueComponents, Persist, PersistComponent, PersistRegistry, SaveConfig,
    SavePaths, SavePlugin, SaveStore, StableTypeId, WorldMeta,
};
use game_engine::streaming::{ChunkRecord, ChunkStore, StoreLookup};
use game_engine::voxel::{
    body_voxel, chunk_content_hash, chunk_key, chunk_voxels_per_axis, set_voxel_for, MaxDepth,
    VoxOpsBulkWrite, VoxOpsRead, CHUNK_DEPTH,
};
use serde::{Deserialize, Serialize};

use super::*;
use crate::bevy_backend::WorldSlotMode;
use crate::static_data::voxel::{
    AIR_BLOCK, DEFAULT_VOXEL_SIZE, DIRT_BLOCK, GRASS_BLOCK, STONE_BLOCK,
};
use crate::voxel::terrain::{TerrainMode, TerrainPlugin};
use crate::voxel::{ChunkSink, ProposalSpec, WorldFeature};
use crate::world::streaming::WorldLoadReport;
use crate::world::{IslandRegistry, SaveRoot, StreamingWorldPlugin, WorldPlugin, WorldSaveConfig};

/// 测试世界种子：与 `WorldSeed` 资源、`generated_bytes` 保持一致。
const SEED: u64 = 0x00C0_FFEE;

/// 假存档的一条回答脚本。
#[derive(Clone, Debug)]
enum Answer {
    Miss,
    Pending,
    Hit(Option<Vec<u8>>),
    /// 完整记录（可带实体），用于验证恢复消息。
    Record(ChunkRecord),
    /// 显式读取失败。
    Failed(String),
}

/// 按调用顺序回答的假存档；脚本用尽后重复最后一条。
struct ScriptedStore {
    state: Mutex<ScriptedState>,
}

struct ScriptedState {
    cursor: usize,
    answers: Vec<Answer>,
}

impl ScriptedStore {
    fn new(answers: Vec<Answer>) -> Self {
        Self {
            state: Mutex::new(ScriptedState { cursor: 0, answers }),
        }
    }
}

impl ChunkStore for ScriptedStore {
    fn lookup(&self, _body: BodyKey, _key: ChunkKey) -> StoreLookup {
        let mut state = self.state.lock().expect("scripted store 被毒化");
        if state.answers.is_empty() {
            return StoreLookup::Miss;
        }
        let index = state.cursor.min(state.answers.len() - 1);
        state.cursor += 1;
        match &state.answers[index] {
            Answer::Miss => StoreLookup::Miss,
            Answer::Pending => StoreLookup::Pending,
            Answer::Hit(content) => StoreLookup::Hit(ChunkRecord {
                generator_version: 1,
                content: content.clone(),
                proposals: Vec::new(),
                entities: Vec::new(),
            }),
            Answer::Record(record) => StoreLookup::Hit(record.clone()),
            Answer::Failed(reason) => StoreLookup::Failed {
                path: PathBuf::from("scripted-region"),
                reason: reason.clone(),
            },
        }
    }
}

/// 最小流式世界：一个带 `VoxVolume` 的稳定实体 + 假存档。
struct Harness {
    app: App,
    entity: Entity,
    body: BodyKey,
}

fn harness(answers: Vec<Answer>) -> Harness {
    harness_with_setup(answers, |_| {})
}

fn harness_with_setup(answers: Vec<Answer>, setup: impl FnOnce(&mut App)) -> Harness {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(StableIdPlugin);
    app.insert_resource(WorldSeed(SEED));
    // 生产装配由 ResidencyPlugin 注册这两条消息；本插件刻意只注册自己的
    // ChunkWillUnload，所以测试里显式补齐。
    app.add_message::<ResidencyChanged>();
    app.add_message::<ChunkReached>();
    app.add_plugins(crate::voxel::GameVoxelPlugin);
    app.add_plugins(VoxelStreamPlugin);
    app.insert_resource(ChunkPersistence(Box::new(ScriptedStore::new(answers))));
    setup(&mut app);
    // 只用 run_schedule 的测试也要 finish：Avian 在 Plugin::finish 注册诊断资源。
    app.finish();
    let (entity, id) = app
        .world_mut()
        .spawn_stable(VoxVolume::with_capacity(DEFAULT_VOXEL_SIZE, 4));
    Harness {
        app,
        entity,
        body: BodyKey::new(id),
    }
}

/// 独立生成一份「存档内容」：同样的种子/生物群系 + 导出字节 + 内容哈希。
fn generated_bytes(key: ChunkKey) -> (Vec<u8>, u64) {
    let mut interner = VoxelInterner::new(4 * 1024 * 1024);
    let mut volume = VoxVolume::with_capacity(DEFAULT_VOXEL_SIZE, 1);
    let tree = WorldGenerator::new(WorldSeed(SEED), DEFAULT_BIOME)
        .generate_chunk(interner.inner_mut(), key);
    volume.insert_chunk(key, tree);
    let bytes = export_chunk(&volume, key, interner.inner()).expect("生成的块必须能导出");
    let hash = chunk_content_hash(
        interner.inner(),
        volume.get_chunk(&key).expect("块在容器里"),
    );
    (bytes, hash)
}

/// 一份「只含实心块」的存档内容：value 不同内容就不同，与地形生成器的
/// 产出也一定不同——用来一眼区分「装进来的是注入内容」还是「走了生成器」。
///
/// 用独立 interner 构造并导出，拿到的是自包含字节；解出来装进 harness 的
/// interner 后，内容哈希与这里算的一致（哈希只看体素，不看块坐标）。
fn solid_bytes(value: u8) -> (Vec<u8>, u64) {
    let key = chunk_key(0, 0, 0);
    let mut interner = VoxelInterner::new(4 * 1024 * 1024);
    let mut volume = VoxVolume::with_capacity(DEFAULT_VOXEL_SIZE, 1);
    let mut tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
    tree.fill(interner.inner_mut(), value);
    volume.insert_chunk(key, tree);
    let bytes = export_chunk(&volume, key, interner.inner()).expect("实心块必须能导出");
    let hash = chunk_content_hash(
        interner.inner(),
        volume.get_chunk(&key).expect("块在容器里"),
    );
    (bytes, hash)
}

impl Harness {
    fn tick(&mut self) {
        self.app.world_mut().run_schedule(FixedUpdate);
    }

    /// 跑两个 tick：第一个只推进（提案 + 暂存），第二个才裁决落体。
    fn settle_all(&mut self) {
        self.tick();
        self.tick();
    }

    fn upgrade(&mut self, key: ChunkKey) {
        self.app.world_mut().write_message(ResidencyChanged {
            body: self.body,
            key,
            from: Residency::None,
            to: Residency::Data,
        });
    }

    fn demote(&mut self, key: ChunkKey) {
        self.app.world_mut().write_message(ResidencyChanged {
            body: self.body,
            key,
            from: Residency::Data,
            to: Residency::None,
        });
    }

    /// 模拟玩家/系统真的写过该块：生产路径由 `set_voxel_for` 标记。
    /// 没标过的块在卸载/存档时只有墓碑语义，内容交给生成器重算。
    fn mark_edited(&mut self, key: ChunkKey) {
        self.app
            .world_mut()
            .resource_mut::<VoxelDirtySet>()
            .mark_edited_for(Some(self.body), key, VoxelBox::FULL);
    }

    fn reached(&mut self) -> Vec<ChunkReached> {
        self.app
            .world_mut()
            .resource_mut::<Messages<ChunkReached>>()
            .drain()
            .collect()
    }

    fn will_unload(&mut self) -> Vec<ChunkWillUnload> {
        self.app
            .world_mut()
            .resource_mut::<Messages<ChunkWillUnload>>()
            .drain()
            .collect()
    }

    fn chunk_entities(&mut self) -> Vec<ChunkEntities> {
        self.app
            .world_mut()
            .resource_mut::<Messages<ChunkEntities>>()
            .drain()
            .collect()
    }

    fn stats(&self) -> &StreamStats {
        self.app.world().resource::<StreamStats>()
    }

    fn volume(&self) -> &VoxVolume {
        self.app
            .world()
            .entity(self.entity)
            .get::<VoxVolume>()
            .expect("body 实体必须带 VoxVolume")
    }

    fn alive_nodes(&self) -> usize {
        self.app
            .world()
            .resource::<VoxelInterner>()
            .inner()
            .alive_nodes()
    }

    fn content_hash(&self, key: &ChunkKey) -> u64 {
        chunk_content_hash(
            self.app.world().resource::<VoxelInterner>().inner(),
            self.volume().get_chunk(key).expect("块必须已装进容器"),
        )
    }

    /// 一条任意 `from -> to` 的驻留变化（Render 档测试用）。
    fn request(&mut self, key: ChunkKey, from: Residency, to: Residency) {
        self.app.world_mut().write_message(ResidencyChanged {
            body: self.body,
            key,
            from,
            to,
        });
    }

    fn upgrade_to_render(&mut self, key: ChunkKey) {
        self.request(key, Residency::None, Residency::Render);
    }

    fn render_groups(&self) -> &RenderGroups {
        self.app.world().resource::<RenderGroups>()
    }

    /// 世界里的分组实体（按实体 id 升序，断言与迭代顺序无关）。
    fn group_entities(&mut self) -> Vec<Entity> {
        let mut query = self
            .app
            .world_mut()
            .query_filtered::<Entity, With<VoxChunkGroupRaw>>();
        let world = self.app.world();
        let mut out: Vec<Entity> = query.iter(world).collect();
        out.sort();
        out
    }

    fn group_payload(&self, entity: Entity) -> VoxChunkGroupRaw {
        self.app
            .world()
            .entity(entity)
            .get::<VoxChunkGroupRaw>()
            .expect("分组实体必须带 VoxChunkGroupRaw")
            .clone()
    }

    fn render_messages(&mut self) -> Vec<ChunkReached> {
        self.reached()
            .into_iter()
            .filter(|message| message.level == Residency::Render)
            .collect()
    }
}

/// 测试用临时目录：仓库没有 tempfile 依赖，用进程 id + 纳秒 + 序号拼唯一
/// 目录名；TempDir 的 Drop 里整目录清理（测试 panic 也会走到）。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟早于 UNIX_EPOCH")
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "game-core-stream-{}-{nanos}-{seq}-{label}",
            std::process::id()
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

/// 测试用可存档组件：注册后它的负载会进 EntityRecord。
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestMarker(u32);

impl PersistComponent for TestMarker {
    const STABLE_TYPE_ID: StableTypeId = StableTypeId::new(11);
}

/// 给 harness 装一套真实存档：临时目录 root + 注册了 TestMarker 的注册表。
///
/// 不装 SaveStore 的测试覆盖 headless 路径（跳过写盘、照常释放）。
fn attach_save_store(harness: &mut Harness, root: &Path) {
    let mut registry = PersistRegistry::new();
    registry.register::<TestMarker>().expect("注册测试组件");
    let world = harness.app.world_mut();
    world.insert_resource(registry);
    world.insert_resource(OpaqueComponents::default());
    world.insert_resource(SaveStore::new(SaveConfig {
        root: root.to_path_buf(),
        write_budget_per_tick: 4,
        ..SaveConfig::default()
    }));
}

/// 把内存缓冲里的记录交给后台线程并轮询到落盘完成。
fn flush_store(harness: &Harness) {
    let store = harness.app.world().resource::<SaveStore>();
    store.flush();
    for _ in 0..1000 {
        store.poll();
        let stats = store.stats();
        if stats.in_flight_writes == 0 && stats.dirty == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("SaveStore 在 1000 次轮询内没有写完");
}

/// 真实 SaveStore 的首次查询必然先返回 Pending：空 store 也要先发一次
/// 后台读才知道是 Miss。生产里 SavePlugin 的 Poll 系统每 tick 收结果；
/// 测试没有装那个插件，所以这里手动 poll，并把 tick 推进到块真的进容器。
///
/// 旧测试假设「请求后一 tick 就生成」，接上 SaveStore 后不再成立（异步读
/// 至少多一 tick），这里统一处理，避免每个测试各写一遍轮询。
fn resolve_with_store(harness: &mut Harness, key: ChunkKey) {
    for _ in 0..1000 {
        harness.tick();
        if harness.volume().contains_chunk(&key) {
            return;
        }
        let store = harness.app.world().resource::<SaveStore>();
        store.poll();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("块 {key:?} 在 1000 次 tick 内没有装进容器");
}

/// 从磁盘读回该 body 的 region，再取出目标块的记录。
fn read_back(harness: &Harness, root: &Path, key: ChunkKey) -> Option<ChunkRecord> {
    let paths = SavePaths::new(root);
    let region = read_region(&paths, harness.body, key).expect("读回 region 失败");
    region.and_then(|region| region.chunks.get(&key).cloned())
}

/// 走真实的新建/开档 Startup，但用固定 tick 和手动 flush 隔离观察者与自动存档。
fn start_saved_streaming_world(root: &Path, mode: WorldSlotMode) -> Harness {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        StableIdPlugin,
        WorldPlugin,
        crate::voxel::GameVoxelPlugin,
    ));
    app.insert_resource(TerrainConfig {
        seed: SEED,
        radius_blocks: 0,
        max_lod: 0,
        ..TerrainConfig::default()
    });
    app.insert_resource(TerrainMode::Streaming)
        .insert_resource(mode)
        .insert_resource(SaveRoot(root.to_path_buf()))
        .insert_resource(WorldSaveConfig::default())
        .add_plugins((
            TerrainPlugin,
            SavePlugin {
                config: SaveConfig {
                    root: root.to_path_buf(),
                    // 只使用测试轮询的等待上限，不受模拟 tick 的读超时影响。
                    read_timeout_ticks: u64::MAX,
                    flush_interval_ticks: u64::MAX,
                    ..SaveConfig::default()
                },
            },
            StreamingWorldPlugin,
        ));
    app.finish();
    app.cleanup();
    let (entity, id) = {
        let world = app.world_mut();
        world.run_schedule(Startup);
        let mut query = world.query_filtered::<Entity, With<VoxVolume>>();
        let mut bodies = query.iter(world);
        let entity = bodies.next().expect("启动后必须有地形 body");
        assert!(bodies.next().is_none(), "只应有一个地形 body");
        let id = *world
            .get::<StableEntityId>(entity)
            .expect("body 必须有稳定 ID");
        (entity, id)
    };
    Harness {
        app,
        entity,
        body: BodyKey::new(id),
    }
}

fn voxel_at(harness: &Harness, key: ChunkKey, [x, y, z]: [i32; 3]) -> u8 {
    let interner = harness.app.world().resource::<VoxelInterner>();
    harness
        .volume()
        .get_chunk(&key)
        .expect("读体素时区块必须已驻留")
        .get(interner.inner(), IVec3::new(x, y, z))
        .unwrap_or(AIR_BLOCK)
}

fn edit_voxel(harness: &mut Harness, voxel: [i32; 3], value: u8) {
    let (entity, body) = (harness.entity, harness.body);
    let changed =
        harness
            .app
            .world_mut()
            .resource_scope::<VoxelInterner, _>(|world, mut interner| {
                world.resource_scope::<VoxelDirtySet, _>(|world, mut dirty| {
                    let mut volume = world
                        .get_mut::<VoxVolume>(entity)
                        .expect("body 必须带体素容器");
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
    assert_eq!(
        changed,
        Ok(true),
        "编辑 {body:?} 的 {voxel:?} 必须实际改变一格",
    );
}

fn persist_and_unload_edited_chunks(harness: &mut Harness, root: &Path, keys: &[ChunkKey]) {
    let snapshots: Vec<_> = keys
        .iter()
        .map(|&key| {
            let interner = harness.app.world().resource::<VoxelInterner>();
            let expected = export_chunk(harness.volume(), key, interner.inner())
                .expect("待卸载的编辑块必须能导出");
            (key, expected, read_back(harness, root, key))
        })
        .collect();
    for &key in keys {
        harness.demote(key);
    }
    harness.tick();
    assert!(harness.will_unload().is_empty(), "确认落盘前不能发卸载消息");
    assert_eq!(harness.stats().pending_unloads, keys.len());

    let world = harness.app.world();
    let pending = world.resource::<PendingUnloads>();
    let store = world.resource::<SaveStore>();
    let versions: Vec<_> = snapshots
        .iter()
        .map(|(key, _, previous)| {
            assert!(
                harness.volume().contains_chunk(key),
                "确认前不能释放 {key:?}"
            );
            let version = pending.0[&(harness.body, *key)]
                .version
                .expect("卸载须向真实 SaveStore 提交写入");
            assert!(!store.is_committed(harness.body, *key, version));
            assert_eq!(
                &read_back(harness, root, *key),
                previous,
                "确认前磁盘内容不变"
            );
            version
        })
        .collect();
    flush_store(harness);
    for ((key, expected, _), version) in snapshots.into_iter().zip(versions) {
        assert!(
            store.is_committed(harness.body, key, version),
            "必须收到 {key:?} 写盘确认"
        );
        let record = read_back(harness, root, key).expect("写盘确认后 region 必须有这块");
        assert_eq!(
            record.content.as_deref(),
            Some(expected.as_slice()),
            "{key:?}"
        );
    }

    harness.tick();
    let unloaded = harness.will_unload();
    assert_eq!(unloaded.len(), keys.len());
    for &key in keys {
        assert!(
            !harness.volume().contains_chunk(&key),
            "确认后必须释放 {key:?}"
        );
        assert!(unloaded.contains(&ChunkWillUnload {
            body: harness.body,
            key,
            from: Residency::Data,
            to: Residency::None,
        }));
    }
}

#[test]
fn hit_with_content_installs_chunk_and_reports_reached() {
    let key = chunk_key(1, 0, 2);
    let (bytes, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Hit(Some(bytes))]);

    harness.upgrade(key);
    harness.tick();

    let reached = harness.reached();
    assert_eq!(
        reached,
        vec![ChunkReached {
            body: harness.body,
            key,
            level: Residency::Data,
        }]
    );
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.content_hash(&key), expected);
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().pending, 0);
}

#[test]
fn miss_generates_chunk_and_reports_reached() {
    let key = chunk_key(0, 0, 1);
    let (_, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade(key);
    harness.settle_all();

    let reached = harness.reached();
    assert_eq!(reached.len(), 1, "两段流水线只允许一条到达消息");
    assert_eq!(reached[0].key, key);
    assert_eq!(reached[0].level, Residency::Data);
    // 与直接调用生成器的哈希逐位一致：走的是同一条确定性生成路径。
    assert_eq!(harness.content_hash(&key), expected);
    assert_eq!(harness.stats().generated, 1);
    assert_eq!(harness.stats().loaded_from_store, 0);
    assert_eq!(harness.stats().queued, 0);
}

#[test]
fn pending_keeps_request_then_hit() {
    let key = chunk_key(2, 0, 0);
    let (bytes, expected) = generated_bytes(key);
    let mut harness = harness(vec![
        Answer::Pending,
        Answer::Pending,
        Answer::Hit(Some(bytes)),
    ]);

    harness.upgrade(key);
    for _ in 0..2 {
        harness.tick();
        assert!(harness.reached().is_empty());
        assert!(!harness.volume().contains_chunk(&key));
        assert_eq!(harness.stats().queued, 1);
        assert_eq!(harness.stats().pending, 1);
    }

    harness.tick();
    assert_eq!(harness.reached().len(), 1);
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.content_hash(&key), expected);
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().pending, 0);

    // 队列已空：后续 tick 不再查存档、不再发消息、不再重装。
    harness.tick();
    assert!(harness.reached().is_empty());
    assert_eq!(harness.stats().loaded_from_store, 1);
}

#[test]
fn existing_chunk_is_not_regenerated() {
    let key = chunk_key(3, 0, 3);
    let (_, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);

    // 模拟「地形 Startup 已经把这块生成进容器」：树直接进 VoxVolume，
    // 内容态是 Undetermined（有数据、未定论）。
    let tree = {
        let world = harness.app.world_mut();
        let mut interner = world.resource_mut::<VoxelInterner>();
        WorldGenerator::new(WorldSeed(SEED), DEFAULT_BIOME)
            .generate_chunk(interner.inner_mut(), key)
    };
    harness
        .app
        .world_mut()
        .entity_mut(harness.entity)
        .get_mut::<VoxVolume>()
        .expect("body 实体必须带 VoxVolume")
        .insert_chunk(key, tree);
    harness
        .app
        .world_mut()
        .resource_mut::<GenTable>()
        .advance((harness.body, key), GenState::Undetermined)
        .expect("Unloaded -> Undetermined 是合法推进");

    harness.upgrade(key);
    harness.tick();

    let reached = harness.reached();
    assert_eq!(reached.len(), 1);
    assert_eq!(reached[0].level, Residency::Data);
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.stats().loaded_from_store, 0);
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.content_hash(&key), expected);
}

#[test]
fn unload_emits_will_unload_and_frees_nodes() {
    let key = chunk_key(4, 0, 4);
    let (bytes, _) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Hit(Some(bytes))]);
    let baseline = harness.alive_nodes();

    harness.upgrade(key);
    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    assert!(harness.alive_nodes() > baseline);

    harness.demote(key);
    harness.tick();

    let unloads = harness.will_unload();
    assert_eq!(
        unloads,
        vec![ChunkWillUnload {
            body: harness.body,
            key,
            from: Residency::Data,
            to: Residency::None,
        }]
    );
    assert!(!harness.volume().contains_chunk(&key));
    assert_eq!(harness.alive_nodes(), baseline);
    assert_eq!(harness.stats().unloaded, 1);

    // 重复的降档消息：不二次释放、不二次计数、不再发 ChunkWillUnload。
    harness.demote(key);
    harness.tick();
    assert!(harness.will_unload().is_empty());
    assert_eq!(harness.alive_nodes(), baseline);
    assert_eq!(harness.stats().unloaded, 1);
}

#[test]
fn streaming_reports_memory_pressure() {
    let key = chunk_key(7, 0, 7);
    let (bytes, _) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Hit(Some(bytes))]);

    // 每 tick 覆盖写一份快照：容量来自 interner，必须 > 0。
    harness.tick();
    let empty = *harness.app.world().resource::<MemoryPressure>();
    assert!(empty.capacity_nodes > 0, "容量必须来自 interner：{empty:?}");
    assert_eq!(empty.capacity_nodes as usize, {
        harness.app.world().resource::<VoxelInterner>().capacity()
    });

    harness.upgrade(key);
    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    // 报告系统排在装载之前，所以装载结果要下一 tick 才写进压力快照。
    harness.tick();

    let loaded = *harness.app.world().resource::<MemoryPressure>();
    assert_eq!(loaded.capacity_nodes, empty.capacity_nodes);
    assert!(loaded.used_nodes > 0, "装载后已用节点必须 > 0：{loaded:?}");
    assert!(
        loaded.used_nodes <= loaded.capacity_nodes,
        "已用不应超过容量：{loaded:?}"
    );
    assert!(loaded.fill_percent() <= 100, "填充率是百分比：{loaded:?}");
}

#[test]
fn ready_budget_preserves_observation_and_order() {
    let body = harness(vec![]).body;
    for mask in 0u8..16 {
        for budget in 0usize..=5 {
            let mut staged = StagedChunks::default();
            for x in (0..4i32).rev() {
                staged.0.insert(
                    (body, chunk_key(x, 0, 0)),
                    StagedChunk {
                        tree: VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH)),
                        proposals: Vec::new(),
                        observed: mask & (1u8 << x) != 0,
                    },
                );
            }
            let mut expected: Vec<_> = staged
                .0
                .iter()
                .filter(|(_, c)| c.observed)
                .map(|(k, _)| *k)
                .collect();
            expected.truncate(budget);
            let first = collect_ready(&mut staged, budget);
            assert_eq!(first, expected, "mask={mask}, budget={budget}");
            assert!(staged.0.values().all(|c| c.observed));
            let second = collect_ready(&mut staged, budget);
            let all_ready: Vec<_> = staged.0.keys().take(budget).copied().collect();
            assert_eq!(second, all_ready, "mask={mask}, budget={budget}");
        }
    }
}

#[test]
fn budget_limits_resolves_per_tick() {
    let first = chunk_key(5, 0, 5);
    let second = chunk_key(6, 0, 5);
    let third = chunk_key(7, 0, 5);
    let mut harness = harness(vec![Answer::Miss]);
    harness
        .app
        .world_mut()
        .resource_mut::<VoxelStreamConfig>()
        .max_resolve_per_tick = 1;

    harness.upgrade(first);
    harness.upgrade(second);
    harness.upgrade(third);

    // 预算同时管推进与结算：第一个 tick 只能暂存一个块，结算从下一 tick 开始。
    harness.tick();
    assert!(harness.reached().is_empty(), "第一 tick 只提议案，不落体");
    assert_eq!(harness.stats().proposed, 1, "推进预算按块计");
    assert_eq!(harness.stats().staged, 1);

    for expected in [first, second, third] {
        harness.tick();
        let reached = harness.reached();
        assert_eq!(reached.len(), 1, "每 tick 恰好结算一个块");
        assert_eq!(reached[0].key, expected, "按队列键序结算");
    }

    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().generated, 3);
    assert_eq!(harness.stats().proposed, 3);
    assert_eq!(harness.stats().staged, 0);
    assert!(harness.volume().contains_chunk(&first));
    assert!(harness.volume().contains_chunk(&second));
    assert!(harness.volume().contains_chunk(&third));
}

#[test]
fn upgrade_after_unload_regenerates_identically() {
    let key = chunk_key(8, 0, 8);
    let (_, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade(key);
    harness.settle_all();
    let first_hash = harness.content_hash(&key);
    assert_eq!(first_hash, expected);

    harness.demote(key);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&key));

    harness.upgrade(key);
    harness.settle_all();
    assert_eq!(harness.content_hash(&key), first_hash);
    assert_eq!(harness.stats().generated, 2);
    assert_eq!(harness.stats().unloaded, 1);
}

// ---- Render 档：分组实体的产出 / 幂等 / 降档 / 重载 ----

#[test]
fn render_request_creates_group_entity_and_reports_render() {
    let key = chunk_key(10, 0, 1);
    let (bytes, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Hit(Some(bytes))]);

    harness.upgrade_to_render(key);
    harness.tick();

    assert_eq!(
        harness.reached(),
        vec![
            ChunkReached {
                body: harness.body,
                key,
                level: Residency::Data,
            },
            ChunkReached {
                body: harness.body,
                key,
                level: Residency::Render,
            },
        ],
        "同一块必须先发 Data、再发 Render"
    );
    assert_eq!(
        harness.content_hash(&key),
        expected,
        "Data 档必须真的装上存档内容"
    );

    let entities = harness.group_entities();
    assert_eq!(entities.len(), 1, "必须恰好产出一个分组实体");
    let raw = harness.group_payload(entities[0]);
    assert_eq!(raw.lod, 0);
    assert_eq!(raw.chunks.len(), 1, "单块单组：分组里只能有该块");
    let (payload, mask) = raw.chunks.get(&key).expect("分组必须恰含该 key");
    assert_eq!(payload.len(), RAW_VOXELS);
    assert!(
        raw_halo_has_solid_interior(payload),
        "生成的块本来就该是实心地形"
    );
    assert_eq!(*mask, 0, "自封边、无跨 LOD 裙边，掩码为 0");
    assert_eq!(harness.stats().render_groups, 1);
}

/// 全空气块到达 Render 档时也要有分组实体：载荷是一份全空气 34³
/// （渲染 0 个矩形），并挂 [RenderGroupBody] 标出所属 body。这样在空块里
/// 放第一块方块时可以直接就地刷新，不必等块重新加载。
#[test]
fn air_chunk_still_gets_a_group_entity() {
    let key = chunk_key(15, 0, 1);
    let mut harness = harness(vec![Answer::Miss]);

    // 模拟地形已经把一块空树生成进容器（内容态 Undetermined）。
    let tree = VoxTree::<u8>::new(MaxDepth::new(CHUNK_DEPTH));
    harness
        .app
        .world_mut()
        .entity_mut(harness.entity)
        .get_mut::<VoxVolume>()
        .expect("body 实体必须带 VoxVolume")
        .insert_chunk(key, tree);
    harness
        .app
        .world_mut()
        .resource_mut::<GenTable>()
        .advance((harness.body, key), GenState::Undetermined)
        .expect("Unloaded -> Undetermined 是合法推进");

    harness.upgrade_to_render(key);
    harness.tick();

    assert_eq!(harness.stats().render_groups, 1, "空块也算一个分组");
    let entities = harness.group_entities();
    assert_eq!(entities.len(), 1, "全空气块也必须有一个分组实体");
    let entity = entities[0];

    let owner = harness
        .app
        .world()
        .entity(entity)
        .get::<RenderGroupBody>()
        .copied()
        .expect("流式分组必须带 RenderGroupBody");
    assert_eq!(owner, RenderGroupBody(harness.body), "owner 必须是该 body");

    let raw = harness.group_payload(entity);
    assert_eq!(raw.lod, 0);
    assert_eq!(raw.chunks.len(), 1, "全空气块也有一份 34³ 载荷");
    let (payload, mask) = raw.chunks.get(&key).expect("分组必须恰含该 key");
    assert_eq!(payload.len(), RAW_VOXELS);
    assert!(
        !raw_halo_has_solid_interior(payload),
        "全空气载荷不得被当成实心"
    );
    assert_eq!(*mask, 0);
    assert!(
        harness.app.world().get_entity(entity).is_ok(),
        "分组实体必须真的存在"
    );
}

#[test]
fn data_only_request_creates_no_render_entity() {
    let key = chunk_key(11, 0, 1);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade(key);
    harness.settle_all();

    assert_eq!(
        harness.reached(),
        vec![ChunkReached {
            body: harness.body,
            key,
            level: Residency::Data,
        }]
    );
    assert!(
        harness.group_entities().is_empty(),
        "Data 档不得 spawn 分组实体"
    );
    assert!(harness.render_groups().0.is_empty());
    assert_eq!(harness.stats().render_groups, 0);
}

#[test]
fn render_is_idempotent() {
    let key = chunk_key(12, 0, 1);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade_to_render(key);
    harness.settle_all();
    assert_eq!(harness.group_entities().len(), 1);
    assert_eq!(harness.render_messages().len(), 1);

    // 第二条相同的 Render 消息：既不 spawn 第二个实体，也不重发 Render。
    harness.upgrade_to_render(key);
    harness.tick();
    assert_eq!(
        harness.group_entities().len(),
        1,
        "同一块只能有一个分组实体"
    );
    assert!(
        harness.render_messages().is_empty(),
        "重复消息不得重复发 Render"
    );
    assert_eq!(harness.stats().render_groups, 1);
    assert_eq!(harness.stats().generated, 1, "幂等请求不得触发第二次生成");
}

#[test]
fn render_to_data_keeps_voxels_and_drops_entity() {
    let key = chunk_key(13, 0, 1);
    let (_, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade_to_render(key);
    harness.settle_all();
    let entities = harness.group_entities();
    assert_eq!(entities.len(), 1);
    let _ = harness.reached();

    harness.request(key, Residency::Render, Residency::Data);
    harness.tick();

    assert!(harness.group_entities().is_empty(), "分组实体必须销毁");
    assert!(harness.render_groups().0.is_empty(), "表现层记录必须清掉");
    assert!(
        harness.app.world().get_entity(entities[0]).is_err(),
        "实体必须真的 despawn"
    );
    assert!(harness.volume().contains_chunk(&key), "体素内容必须保留");
    assert_eq!(harness.content_hash(&key), expected);
    assert!(harness.will_unload().is_empty(), "降渲染档不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().render_groups, 0);
    assert_eq!(harness.stats().generated, 1, "降渲染档不得重生成");
}

#[test]
fn render_to_none_despawns_and_frees() {
    let key = chunk_key(14, 0, 1);
    let mut harness = harness(vec![Answer::Miss]);
    let baseline = harness.alive_nodes();

    harness.upgrade_to_render(key);
    harness.settle_all();
    assert!(
        harness.alive_nodes() > baseline,
        "Render 档必须真的装进体素树"
    );
    let entities = harness.group_entities();
    assert_eq!(entities.len(), 1);
    let _ = harness.reached();

    harness.request(key, Residency::Render, Residency::None);
    harness.tick();

    assert!(harness.group_entities().is_empty());
    assert!(harness.app.world().get_entity(entities[0]).is_err());
    assert!(!harness.volume().contains_chunk(&key), "块必须被卸载");
    assert_eq!(harness.alive_nodes(), baseline, "节点引用必须回基线");
    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().render_groups, 0);
    let unloads = harness.will_unload();
    assert_eq!(unloads.len(), 1);
    assert_eq!(unloads[0].from, Residency::Render);
    assert_eq!(unloads[0].to, Residency::None);
}

#[test]
fn render_then_reload_recreates_entity() {
    let key = chunk_key(15, 0, 1);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade_to_render(key);
    harness.settle_all();
    let first_entity = harness.group_entities()[0];
    let first = harness
        .group_payload(first_entity)
        .chunks
        .get(&key)
        .cloned()
        .expect("分组必须恰含该 key");
    let _ = harness.reached();

    harness.request(key, Residency::Render, Residency::None);
    harness.tick();
    assert!(harness.group_entities().is_empty());

    harness.upgrade_to_render(key);
    harness.settle_all();
    let entities = harness.group_entities();
    assert_eq!(entities.len(), 1, "重新到达 Render 必须重建分组实体");
    let second = harness
        .group_payload(entities[0])
        .chunks
        .get(&key)
        .cloned()
        .expect("分组必须恰含该 key");
    assert_eq!(first, second, "重载后的载荷必须逐字节相同");
    assert_eq!(harness.stats().render_groups, 1);
    assert_eq!(harness.stats().generated, 2);
    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.render_messages().len(), 1);
}

#[test]
fn render_payload_matches_direct_extraction() {
    let key = chunk_key(16, 0, 1);
    let (bytes, _) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Hit(Some(bytes))]);

    harness.upgrade_to_render(key);
    harness.tick();

    let entity = harness.group_entities()[0];
    let payload = harness
        .group_payload(entity)
        .chunks
        .get(&key)
        .expect("分组必须恰含该 key")
        .0
        .clone();

    // 独立路径：同一份体素内容 + 同样的 Neighbourhood::none()。
    let mut interner = VoxelInterner::new(4 * 1024 * 1024);
    let tree = WorldGenerator::new(WorldSeed(SEED), DEFAULT_BIOME)
        .generate_chunk(interner.inner_mut(), key);
    let expected = extract_raw_halo(
        &tree,
        interner.inner(),
        MeshBlock::new(key, Lod::new(0)),
        Neighbourhood::none(),
    );

    assert_eq!(payload.len(), RAW_VOXELS);
    assert_eq!(payload, expected, "分组载荷必须与独立提取逐字节相等");
}

#[test]
fn unload_persists_chunk_content_to_store() {
    let dir = TempDir::new("unload-content");
    let key = chunk_key(20, 0, 20);
    let (expected, _) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    assert!(harness.volume().contains_chunk(&key));
    harness.mark_edited(key);

    harness.demote(key);
    harness.tick();

    // 未确认落盘：树还在、无消息、不计数；记录只在内存缓冲里。
    assert!(harness.volume().contains_chunk(&key), "未确认前不得释放");
    assert!(harness.will_unload().is_empty(), "未确认前不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);
    assert_eq!(
        harness.app.world().resource::<SaveStore>().stats().buffered,
        1,
        "卸载必须把记录写进内存缓冲"
    );
    assert_eq!(
        read_back(&harness, dir.path(), key),
        None,
        "还在缓冲，未落盘"
    );

    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key), "确认落盘后才释放");
    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);

    let record = read_back(&harness, dir.path(), key).expect("卸载后存档里必须留下该块");
    assert_eq!(
        record.content.as_deref(),
        Some(expected.as_slice()),
        "content 必须与导出字节逐字节相等"
    );
    assert_eq!(record.generator_version, 1);
    assert!(record.entities.is_empty());
    assert!(record.proposals.is_empty());
    assert_eq!(
        harness.app.world().resource::<SaveStore>().stats().buffered,
        0
    );
}

#[test]
fn boundary_voxel_edits_survive_unload_reload_and_world_reopen() {
    let dir = TempDir::new("boundary-voxel-edits");
    let root = dir.path().join("world");
    let mut harness = start_saved_streaming_world(&root, WorldSlotMode::Create);
    assert!(SavePaths::new(root.as_path()).world_meta().is_file());
    let body = harness.body;

    // 默认地形在 y < 0 的这两块是深层石头。共享面横跨 body 坐标 x=-1 与 x=0。
    let left = chunk_key(-1, -1, 0);
    let right = chunk_key(0, -1, 0);
    let keys = [left, right];
    let edge = chunk_voxels_per_axis() - 1;
    let left_cell = [edge, 7, 11];
    let right_cell = [0, 7, 11];
    let left_edit = body_voxel(left, left_cell);
    let right_edit = body_voxel(right, right_cell);
    let values = |harness: &Harness| {
        [
            voxel_at(harness, left, left_cell),
            voxel_at(harness, right, right_cell),
            voxel_at(harness, left, [edge, 7, 12]),
            voxel_at(harness, right, [0, 7, 12]),
        ]
    };
    let hashes = |harness: &Harness| [harness.content_hash(&left), harness.content_hash(&right)];
    let assert_restored = |harness: &Harness| {
        let world = harness.app.world();
        let report = world.resource::<WorldLoadReport>();
        assert!(
            report.loaded_from_save,
            "新会话必须从原目录开档，不能重新生成"
        );
        assert_eq!(
            (report.bodies, report.chunks, report.stale_chunks),
            (1, 2, 0)
        );
        assert_eq!(harness.body, body);
        assert_eq!(world.resource::<WorldSeed>().0, SEED);
        assert_eq!(harness.volume().chunk_count(), keys.len());
    };

    for key in keys {
        harness.upgrade(key);
        resolve_with_store(&mut harness, key);
    }
    assert_eq!(values(&harness), [STONE_BLOCK; 4]);
    let baseline = hashes(&harness);
    let generated = harness.stats().generated;
    assert_eq!(harness.stats().loaded_from_store, 0);

    // 先腾空左格再放置泥土，破坏紧邻的右格；两边各有一格未编辑对照。
    edit_voxel(&mut harness, left_edit, AIR_BLOCK);
    assert_eq!(voxel_at(&harness, left, left_cell), AIR_BLOCK);
    edit_voxel(&mut harness, left_edit, DIRT_BLOCK);
    edit_voxel(&mut harness, right_edit, AIR_BLOCK);
    let edited_values = [DIRT_BLOCK, AIR_BLOCK, STONE_BLOCK, STONE_BLOCK];
    assert_eq!(values(&harness), edited_values);
    let edited_hashes = hashes(&harness);
    assert_ne!(edited_hashes[0], baseline[0]);
    assert_ne!(edited_hashes[1], baseline[1]);
    persist_and_unload_edited_chunks(&mut harness, &root, &keys);

    for key in keys {
        harness.upgrade(key);
        resolve_with_store(&mut harness, key);
    }
    assert_eq!(harness.stats().loaded_from_store, 2);
    assert_eq!(harness.stats().generated, generated);
    assert_eq!(values(&harness), edited_values, "同会话回读");
    assert_eq!(hashes(&harness), edited_hashes, "同会话回读");
    drop(harness);

    // 不加载旧缓存、不重放编辑、不主动请求块：只用原目录走新 App 的 Startup。
    let mut reopened = start_saved_streaming_world(&root, WorldSlotMode::Open);
    assert_restored(&reopened);
    assert_eq!(values(&reopened), edited_values, "新会话开档");
    assert_eq!(hashes(&reopened), edited_hashes, "新会话开档");

    // 再编辑之前被挖掉的右格；只卸载右块，左块的编辑也必须留在原档。
    edit_voxel(&mut reopened, right_edit, GRASS_BLOCK);
    let second_values = [DIRT_BLOCK, GRASS_BLOCK, STONE_BLOCK, STONE_BLOCK];
    assert_eq!(values(&reopened), second_values);
    let second_hashes = hashes(&reopened);
    assert_eq!(second_hashes[0], edited_hashes[0]);
    assert_ne!(second_hashes[1], edited_hashes[1]);
    persist_and_unload_edited_chunks(&mut reopened, &root, &[right]);
    drop(reopened);

    let reopened_again = start_saved_streaming_world(&root, WorldSlotMode::Open);
    assert_restored(&reopened_again);
    assert_eq!(values(&reopened_again), second_values, "再编辑后重新开档");
    assert_eq!(hashes(&reopened_again), second_hashes, "再编辑后重新开档");
}

#[test]
fn v3_actor_without_real_or_persist_keeps_its_chunk_without_a_store() {
    let mut h = harness_with_setup(vec![Answer::Miss], |app| {
        app.add_plugins(crate::actor::CoreActorPlugin);
    });
    let key = chunk_key(3, 0, 0);
    h.upgrade(key);
    h.settle_all();
    let world = h.app.world_mut();
    let archetype =
        crate::actor::archetype_for_player(world.resource::<game_engine::actor::ActorRuntime>());
    world.insert_resource(crate::rules::RuleSaveSession(None));
    let (actor, _) = world.spawn_stable(ChunkAnchor::new(h.body, key));
    crate::actor::attach_actor(world, actor, archetype).unwrap();
    h.demote(key);
    h.tick();
    assert!(h.volume().contains_chunk(&key));
    assert!(h.will_unload().is_empty());
    h.app
        .world_mut()
        .entity_mut(actor)
        .insert(ChunkAnchor::new(h.body, ChunkKey::ZERO));
    h.tick();
    assert_eq!(h.will_unload().len(), 1);
}

#[test]
fn v3_pending_death_blocks_both_unload_write_and_release_until_cleanup() {
    let dir = TempDir::new("resident");
    let mut h = harness(vec![]);
    attach_save_store(&mut h, dir.path());
    let key = chunk_key(3, 0, 0);
    h.upgrade(key);
    resolve_with_store(&mut h, key);
    h.mark_edited(key);
    let world = h.app.world_mut();
    world.insert_resource(crate::rules::RuleSaveSession(None));
    let (subject, _) = world.spawn_stable((
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(h.body, key),
        crate::gameplay::death::PendingDespawn,
    ));
    h.demote(key);
    h.tick();
    assert_eq!(h.app.world().resource::<SaveStore>().dirty_count(), 0);
    assert!(h.volume().contains_chunk(&key));
    assert!(h.will_unload().is_empty());
    assert_eq!(h.stats().pending_unloads, 1);

    h.app.world_mut().despawn(subject);
    h.tick();
    flush_store(&h);
    h.tick();
    assert_eq!(h.will_unload().len(), 1);
    let record = read_back(&h, dir.path(), key).unwrap();
    assert!(record.content.is_some() && record.entities.is_empty());
}

#[test]
fn v3_pending_death_alone_pins_only_its_own_chunk_in_a_mixed_batch() {
    let dir = TempDir::new("resident-mixed");
    let mut h = harness(vec![]);
    attach_save_store(&mut h, dir.path());
    let pinned = chunk_key(1, 0, 0);
    let other = chunk_key(2, 0, 0);
    for key in [pinned, other] {
        h.upgrade(key);
        resolve_with_store(&mut h, key);
        h.mark_edited(key);
    }
    h.app.insert_resource(crate::rules::RuleSaveSession(None));
    h.app.world_mut().spawn_stable((
        ChunkAnchor::new(h.body, pinned),
        crate::gameplay::death::PendingDespawn,
    ));
    h.demote(pinned);
    h.demote(other);
    h.tick();
    let pending = &h.app.world().resource::<PendingUnloads>().0;
    assert_eq!(pending[&(h.body, pinned)].version, None);
    assert!(pending[&(h.body, other)].version.is_some());
    flush_store(&h);
    h.tick();
    let released = h.will_unload();
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].key, other);
    assert!(h.volume().contains_chunk(&pinned));
    assert!(!h.volume().contains_chunk(&other));
}

#[test]
fn v3_control_acquired_during_commit_invalidates_release_and_allows_revival() {
    use crate::input::control::{ControlledBy, InputSourceId};
    let dir = TempDir::new("resident-in-flight");
    let mut h = harness(vec![]);
    attach_save_store(&mut h, dir.path());
    let key = chunk_key(2, 0, 1);
    h.app
        .world_mut()
        .insert_resource(crate::rules::RuleSaveSession(None));
    h.upgrade(key);
    resolve_with_store(&mut h, key);
    h.mark_edited(key);
    h.demote(key);
    h.tick();
    let version =
        |h: &Harness| h.app.world().resource::<PendingUnloads>().0[&(h.body, key)].version;
    assert!(version(&h).is_some());
    h.app.world_mut().spawn_stable((
        ControlledBy {
            source: InputSourceId(5),
        },
        ChunkAnchor::new(h.body, key),
    ));
    flush_store(&h);
    h.tick();
    assert_eq!(version(&h), None);
    assert!(h.will_unload().is_empty());
    h.upgrade(key);
    h.tick();
    assert!(h.volume().contains_chunk(&key));
    assert_eq!(h.stats().pending_unloads, 0);
}

#[test]
fn unload_persists_anchored_entities_in_same_record() {
    let dir = TempDir::new("unload-entities");
    let key = chunk_key(21, 0, 21);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    let body = harness.body;
    let (_, entity_id) = harness.app.world_mut().spawn_stable((
        TestMarker(3),
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(body, key),
    ));

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    harness.mark_edited(key);
    harness.demote(key);
    harness.tick();

    assert!(harness.volume().contains_chunk(&key), "未确认前不得释放");
    assert!(harness.will_unload().is_empty(), "未确认前不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);

    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key), "确认落盘后才释放");
    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);

    let record = read_back(&harness, dir.path(), key).expect("卸载后存档里必须留下该块");
    assert!(record.content.is_some(), "内容与实体必须落在同一条记录");
    assert_eq!(record.entities.len(), 1, "该块只应有一条实体记录");
    assert_eq!(record.entities[0].stable_entity_id, entity_id.0);
    assert_eq!(record.entities[0].stable_type_id, 7);
}

#[test]
fn unedited_chunk_unload_writes_no_content() {
    let dir = TempDir::new("unload-unedited");
    let key = chunk_key(32, 0, 32);
    let (_, expected_hash) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    assert!(harness.volume().contains_chunk(&key));
    assert!(
        !harness
            .app
            .world()
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(harness.body), &key),
        "生成器装进来的块默认不算已编辑"
    );

    // 不标编辑：卸载时没有可写的 content，空实体 → 墓碑。
    harness.demote(key);
    harness.tick();
    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key), "确认落盘后才释放");
    assert_eq!(harness.stats().unloaded, 1);
    let paths = SavePaths::new(dir.path());
    assert!(
        !paths.region(harness.body, key).exists(),
        "未编辑且无实体的块不得留下 region 文件"
    );
    assert_eq!(
        read_region(&paths, harness.body, key).expect("读回 region 失败"),
        None,
        "墓碑删除后 region 里不该有该块"
    );
    assert_eq!(read_back(&harness, dir.path(), key), None);

    // 再请求：内容交给生成器逐字节重算，与第一次一致。
    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    assert_eq!(harness.content_hash(&key), expected_hash);
    assert_eq!(harness.stats().generated, 2);
    assert_eq!(harness.stats().loaded_from_store, 0);
}

#[test]
fn edited_chunk_unload_keeps_content() {
    let dir = TempDir::new("unload-edited");
    let key = chunk_key(33, 0, 33);
    let (expected, expected_hash) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    harness.mark_edited(key);

    harness.demote(key);
    harness.tick();
    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key));
    let record = read_back(&harness, dir.path(), key).expect("已编辑块必须落盘");
    assert_eq!(record.content.as_deref(), Some(expected.as_slice()));
    assert!(record.entities.is_empty());

    // 重新请求：从存档装回同一份字节，不再走生成器。
    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.content_hash(&key), expected_hash);
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 1);
}

#[test]
fn store_hit_marks_edited_so_content_survives_next_unload() {
    let dir = TempDir::new("unload-hit-edited");
    let key = chunk_key(34, 0, 34);
    let (bytes, expected_hash) = solid_bytes(201);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness
        .app
        .world()
        .resource::<SaveStore>()
        .write(
            harness.body,
            key,
            ChunkRecord {
                generator_version: 1,
                content: Some(bytes.clone()),
                proposals: Vec::new(),
                entities: Vec::new(),
            },
        )
        .expect("预写存档记录");
    flush_store(&harness);

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    assert_eq!(
        harness.content_hash(&key),
        expected_hash,
        "必须装的是磁盘内容"
    );
    assert!(
        harness
            .app
            .world()
            .resource::<VoxelDirtySet>()
            .is_edited_for(Some(harness.body), &key),
        "存档命中的块必须标成已编辑"
    );

    harness.demote(key);
    harness.tick();
    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key));
    let record = read_back(&harness, dir.path(), key).expect("记录必须仍在");
    assert_eq!(
        record.content.as_deref(),
        Some(bytes.as_slice()),
        "下一次卸载不得把存档内容当未编辑删成墓碑"
    );
    assert_eq!(
        harness
            .app
            .world()
            .resource::<SaveStore>()
            .stats()
            .tombstones,
        0,
        "不得走墓碑删除"
    );
}

#[test]
fn entity_only_record_survives_unedited_unload() {
    let dir = TempDir::new("unload-entity-only");
    let key = chunk_key(35, 0, 35);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    let body = harness.body;
    let (_, entity_id) = harness.app.world_mut().spawn_stable((
        TestMarker(5),
        Persist {
            prototype_type_id: 7,
        },
        ChunkAnchor::new(body, key),
    ));

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    // 不标编辑：内容可以丢，实体必须留。
    harness.demote(key);
    harness.tick();
    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key));
    let record = read_back(&harness, dir.path(), key).expect("实体记录必须留在存档里");
    assert_eq!(record.content, None, "未编辑块不得写 content");
    assert_eq!(record.entities.len(), 1);
    assert_eq!(record.entities[0].stable_entity_id, entity_id.0);
    assert_eq!(record.entities[0].stable_type_id, 7);

    // 造一份最小 meta，再用读档路径证明实体确实被恢复。
    let mut meta = WorldMeta {
        seed: SEED,
        world_tick: 0,
        next_stable_entity_id: body.as_u64().max(entity_id.0) + 1,
        bodies: BTreeMap::new(),
        mods: Vec::new(),
        params: Vec::new(),
        actions: Vec::new(),
        plugins: Vec::new(),
        saved_with: Default::default(),
    };
    meta.bodies.insert(
        body,
        BodyRecord {
            id: body,
            kind: SaveBodyKind::Island,
            attach: AttachTag::Free,
            biome: 0,
            anchored: 0,
            voxel_size: FixedPoint::from_num(1).to_bits(),
            drift: [0; 3],
            attach_to: BodyKey::INVALID,
        },
    );
    let paths = SavePaths::new(dir.path());
    write_world_meta(&paths, &meta).expect("写 meta");

    let mut loaded = World::new();
    loaded.insert_resource(WorldSeed(SEED));
    loaded.insert_resource(IslandRegistry::new());
    loaded.insert_resource(StableIdAllocator::default());
    loaded.insert_resource(StableEntityIndex::default());
    loaded.insert_resource(VoxelInterner::new(4 * 1024 * 1024));
    loaded.insert_resource(VoxelDirtySet::default());
    let mut registry = PersistRegistry::new();
    registry.register::<TestMarker>().expect("注册测试组件");
    loaded.insert_resource(registry);
    loaded.insert_resource(OpaqueComponents::default());

    let result = crate::world::load::load_world(&mut loaded, &paths, 1)
        .expect("读档必须成功")
        .expect("meta 存在时必须返回 LoadedWorld");
    assert_eq!(result.stats.entities, 1, "实体记录必须被恢复");

    let mut query = loaded.query::<(&StableEntityId, &TestMarker)>();
    let restored: Vec<(StableEntityId, TestMarker)> = query
        .iter(&loaded)
        .map(|(id, marker)| (*id, *marker))
        .collect();
    assert_eq!(
        restored,
        vec![(entity_id, TestMarker(5))],
        "恢复的实体必须保留稳定 ID 与组件负载"
    );
}

#[test]
fn unload_without_save_store_still_releases() {
    let key = chunk_key(22, 0, 22);
    let mut harness = harness(vec![Answer::Miss]);
    let baseline = harness.alive_nodes();

    harness.upgrade(key);
    harness.settle_all();
    assert!(harness.alive_nodes() > baseline, "请求必须先真的装进体素树");

    harness.demote(key);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key), "块必须被卸载");
    assert_eq!(harness.alive_nodes(), baseline, "节点引用必须回基线");
    assert_eq!(harness.stats().unloaded, 1);
    assert!(
        harness
            .app
            .world()
            .resource::<PendingUnloads>()
            .0
            .is_empty(),
        "释放后 pending 必须清空"
    );
}

#[test]
fn runtime_role_switch_blocks_legacy_unload_write_and_reclaims_memory() {
    for (role, tag) in [
        (crate::rules::SimulationRole::ClientReplica, "role-replica"),
        (crate::rules::SimulationRole::ReadOnly, "role-readonly"),
    ] {
        let dir = TempDir::new(tag);
        let key = chunk_key(37, 0, 37);
        let mut harness = harness(vec![Answer::Miss]);
        attach_save_store(&mut harness, dir.path());
        harness
            .app
            .world_mut()
            .insert_resource(crate::rules::SimulationRole::OfflineAuthority);

        harness.upgrade(key);
        resolve_with_store(&mut harness, key);
        harness.mark_edited(key);
        let _ = harness.will_unload();

        // 运行中从权威切到副本/只读：旧 SaveStore 写句柄仍然存在。
        harness.app.world_mut().insert_resource(role);
        harness.demote(key);
        harness.tick();

        let store = harness.app.world().resource::<SaveStore>();
        assert_eq!(
            store.dirty_count(),
            0,
            "角色切换后不得向旧 SaveStore 提交卸载写入"
        );
        assert_eq!(store.stats().buffered, 0, "不得进入内存写缓冲");
        assert_eq!(store.stats().tombstones, 0, "不得提交卸载墓碑删除");
        assert!(
            !SavePaths::new(dir.path())
                .region(harness.body, key)
                .exists(),
            "不得产生 region 文件"
        );
        assert_eq!(
            harness.will_unload(),
            vec![ChunkWillUnload {
                body: harness.body,
                key,
                from: Residency::Data,
                to: Residency::None,
            }],
            "不写盘但应保持只读/副本内存回收行为"
        );
        assert!(!harness.volume().contains_chunk(&key));
        assert!(harness
            .app
            .world()
            .resource::<PendingUnloads>()
            .0
            .is_empty());
        assert_eq!(harness.stats().unloaded, 1);
        assert_eq!(harness.stats().pending_unloads, 0);
        harness
            .app
            .world_mut()
            .resource_mut::<SaveStore>()
            .shutdown_worker();
    }
}

#[test]
fn new_simulation_host_release_without_save_store_keeps_pending_and_blocks_unload() {
    for use_compiled_host in [false, true] {
        let key = chunk_key(35, 0, 35);
        let mut harness = harness(vec![Answer::Miss]);
        harness.upgrade(key);
        harness.settle_all();
        let body = harness.body;
        let (entity, _) = harness.app.world_mut().spawn_stable((
            TestMarker(4),
            Persist {
                prototype_type_id: 7,
            },
            ChunkAnchor::new(body, key),
        ));
        if use_compiled_host {
            harness.app.world_mut().insert_resource(
                crate::simulation_rules::CompiledSurvivalHost::builtin()
                    .expect("内置生存宿主应编译成功"),
            );
        } else {
            harness
                .app
                .world_mut()
                .insert_resource(game_engine::simulation::SimulationState::default());
        }
        let loaded_nodes = harness.alive_nodes();
        let _ = harness.will_unload();

        harness.demote(key);
        harness.tick();

        assert!(
            harness.volume().contains_chunk(&key),
            "新版宿主下旧释放路径不得销毁区块"
        );
        assert_eq!(harness.alive_nodes(), loaded_nodes, "体素树节点不得被释放");
        assert!(
            harness.will_unload().is_empty(),
            "不得发送 ChunkWillUnload 触发旧实体销毁"
        );
        assert!(
            harness.app.world().get_entity(entity).is_ok(),
            "旧卸载路径不得删除 Persist 实体"
        );
        let pending = &harness.app.world().resource::<PendingUnloads>().0;
        assert!(
            pending.contains_key(&(body, key)),
            "无 SaveStore 时 pending 也必须保留"
        );
        assert_eq!(pending[&(body, key)].version, None);
        assert_eq!(harness.stats().unloaded, 0);
        assert_eq!(
            harness.stats().pending_unloads,
            1,
            "统计必须保持当前 pending 数"
        );
        assert!(harness.app.world().contains_resource::<SaveBlocked>());
    }
}

#[test]
fn new_simulation_host_release_keeps_confirmed_pending_and_blocks_unload() {
    for use_compiled_host in [false, true] {
        let tag = if use_compiled_host {
            "new-host-confirmed-compiled"
        } else {
            "new-host-confirmed-sim"
        };
        let dir = TempDir::new(tag);
        let key = chunk_key(36, 0, 36);
        let mut harness = harness(vec![Answer::Miss]);
        attach_save_store(&mut harness, dir.path());
        let body = harness.body;
        let (entity, _) = harness.app.world_mut().spawn_stable((
            TestMarker(4),
            Persist {
                prototype_type_id: 7,
            },
            ChunkAnchor::new(body, key),
        ));
        harness.upgrade(key);
        resolve_with_store(&mut harness, key);
        harness.mark_edited(key);
        harness.demote(key);
        harness.tick();
        let version = harness
            .app
            .world()
            .resource::<PendingUnloads>()
            .0
            .get(&(body, key))
            .and_then(|entry| entry.version)
            .expect("卸载提交后应有版本号");
        flush_store(&harness);
        assert!(
            harness
                .app
                .world()
                .resource::<SaveStore>()
                .is_committed(body, key, version),
            "旧版本必须已经确认落盘"
        );
        let loaded_nodes = harness.alive_nodes();
        let _ = harness.will_unload();
        if use_compiled_host {
            harness.app.world_mut().insert_resource(
                crate::simulation_rules::CompiledSurvivalHost::builtin()
                    .expect("内置生存宿主应编译成功"),
            );
        } else {
            harness
                .app
                .world_mut()
                .insert_resource(game_engine::simulation::SimulationState::default());
        }

        harness.tick();

        assert!(
            harness.volume().contains_chunk(&key),
            "旧已确认版本也不得在新版宿主下触发释放"
        );
        assert_eq!(harness.alive_nodes(), loaded_nodes);
        assert!(
            harness.will_unload().is_empty(),
            "不得发送 ChunkWillUnload 删除新版逻辑实体"
        );
        assert!(harness.app.world().get_entity(entity).is_ok());
        let pending = &harness.app.world().resource::<PendingUnloads>().0;
        assert_eq!(
            pending.get(&(body, key)).and_then(|entry| entry.version),
            Some(version),
            "已确认的 pending 与版本必须保留"
        );
        assert_eq!(harness.stats().unloaded, 0);
        assert_eq!(harness.stats().pending_unloads, 1);
        assert!(harness.app.world().contains_resource::<SaveBlocked>());
        harness
            .app
            .world_mut()
            .resource_mut::<SaveStore>()
            .shutdown_worker();
    }
}

#[test]
fn duplicate_demote_writes_once_and_emits_once() {
    let dir = TempDir::new("unload-dedupe");
    let key = chunk_key(23, 0, 23);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    harness.mark_edited(key);
    let _ = harness.reached();

    harness.demote(key);
    harness.demote(key);
    harness.tick();

    // 未确认：只登记一次、只提交一次，不发消息也不释放。
    assert!(
        harness.will_unload().is_empty(),
        "未确认落盘前不得发卸载消息"
    );
    assert_eq!(harness.stats().unloaded, 0, "未确认前不得释放");
    assert_eq!(harness.stats().pending_unloads, 1, "重复降档只许登记一次");
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(
        harness.app.world().resource::<SaveStore>().stats().buffered,
        1,
        "重复降档只许写一条记录"
    );

    // 再跑一 tick：version 已是 Some，不得重写。
    harness.tick();
    assert_eq!(
        harness.app.world().resource::<SaveStore>().stats().buffered,
        1,
        "已提交的块不得每 tick 重写"
    );

    flush_store(&harness);
    harness.tick();

    assert_eq!(
        harness.will_unload().len(),
        1,
        "确认后只许发一条 ChunkWillUnload"
    );
    assert_eq!(harness.stats().unloaded, 1, "重复降档只许释放一次");
    assert!(!harness.volume().contains_chunk(&key));

    let paths = SavePaths::new(dir.path());
    let region = read_region(&paths, harness.body, key)
        .expect("读回 region 失败")
        .expect("region 文件必须存在");
    assert_eq!(region.chunk_count(), 1, "同一块不得写出两条记录");
    assert!(region.chunks.contains_key(&key));
}

#[test]
fn empty_chunk_writes_no_record() {
    let dir = TempDir::new("unload-empty");
    let key = chunk_key(24, 0, 24);
    let mut harness = harness(vec![Answer::Pending]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&key), "Pending 不得装块");
    assert_eq!(harness.stats().pending, 1);

    harness.demote(key);
    harness.tick();

    // 空块走 delete：墓碑也要等确认落盘才释放。
    assert!(harness.will_unload().is_empty(), "未确认前不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);
    assert_eq!(
        harness.app.world().resource::<SaveStore>().stats().buffered,
        0,
        "无内容无实体的块不得写记录"
    );
    assert_eq!(
        harness
            .app
            .world()
            .resource::<SaveStore>()
            .stats()
            .tombstones,
        1,
        "空块必须标删除"
    );

    flush_store(&harness);
    harness.tick();

    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);
    assert_eq!(
        read_back(&harness, dir.path(), key),
        None,
        "空块不得在存档里留下记录"
    );
}

#[test]
fn unload_air_chunk_deletes_existing_record() {
    let dir = TempDir::new("unload-air-delete");
    let key = chunk_key(25, 0, 25);
    // 读档走 ScriptedStore：Pending 保证卸载时块里没有树（= 空内容）。
    let mut harness = harness(vec![Answer::Pending]);
    attach_save_store(&mut harness, dir.path());

    // 预置一条磁盘旧记录，模拟上一次卸载/编辑留下的内容。
    {
        let store = harness.app.world().resource::<SaveStore>();
        store
            .write(
                harness.body,
                key,
                ChunkRecord {
                    generator_version: 1,
                    content: Some(vec![7; 4]),
                    proposals: Vec::new(),
                    entities: Vec::new(),
                },
            )
            .expect("预写旧记录");
    }
    flush_store(&harness);
    let paths = SavePaths::new(dir.path());
    assert!(
        paths.region(harness.body, key).is_file(),
        "旧记录必须先在磁盘上"
    );

    harness.upgrade(key);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&key), "Pending 不得装块");

    harness.demote(key);
    harness.tick();

    // 删除只是墓碑：确认落盘前不释放、不发消息。
    assert!(harness.will_unload().is_empty(), "未确认前不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);
    {
        let store = harness.app.world().resource::<SaveStore>();
        assert_eq!(store.stats().buffered, 0, "空块不得写记录");
        assert_eq!(store.stats().tombstones, 1, "空块必须标删除");
        assert_eq!(store.lookup(harness.body, key), StoreLookup::Miss);
    }

    flush_store(&harness);
    harness.tick();

    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);
    assert!(
        read_back(&harness, dir.path(), key).is_none(),
        "卸载空块必须删掉磁盘上的旧记录"
    );
    assert!(
        !paths.region(harness.body, key).exists(),
        "region 变空后文件必须删除"
    );
}

#[test]
fn unload_waits_for_commit_before_releasing() {
    let dir = TempDir::new("unload-wait-commit");
    let key = chunk_key(26, 0, 26);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    assert!(harness.volume().contains_chunk(&key));
    harness.mark_edited(key);

    harness.demote(key);
    harness.tick();

    assert!(
        harness.volume().contains_chunk(&key),
        "未确认落盘前树必须留在容器里"
    );
    assert!(harness.will_unload().is_empty(), "未确认前不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);
    assert_eq!(
        harness.app.world().resource::<SaveStore>().stats().buffered,
        1,
        "demote 后必须已经提交给存档（进内存缓冲）"
    );
    assert_eq!(
        read_back(&harness, dir.path(), key),
        None,
        "还在缓冲，未落盘"
    );

    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key), "确认落盘后必须释放");
    assert_eq!(
        harness.will_unload(),
        vec![ChunkWillUnload {
            body: harness.body,
            key,
            from: Residency::Data,
            to: Residency::None,
        }]
    );
    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert!(
        read_back(&harness, dir.path(), key).is_some(),
        "落盘后必须能读回内容"
    );
}

#[test]
fn upgrade_before_commit_keeps_chunk_and_cancels_unload() {
    let dir = TempDir::new("unload-revive-before-commit");
    let key = chunk_key(27, 0, 27);
    let (_, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);
    let generated_after_load = harness.stats().generated;

    harness.demote(key);
    harness.tick();
    assert_eq!(harness.stats().pending_unloads, 1);
    assert!(harness.volume().contains_chunk(&key));
    let _ = harness.will_unload();

    harness.upgrade(key);
    harness.tick();

    assert!(harness.volume().contains_chunk(&key), "复活后树必须还在");
    assert!(harness.will_unload().is_empty(), "复活不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(
        harness.stats().generated,
        generated_after_load,
        "复活走快路径，不得重生成"
    );
    assert_eq!(harness.content_hash(&key), expected, "内容必须保持原样");

    // 存档里那条未确认的写仍可落盘，但不得反过来触发释放。
    flush_store(&harness);
    harness.tick();
    assert!(harness.volume().contains_chunk(&key), "落盘后树仍必须保留");
    assert!(harness.will_unload().is_empty());
    assert_eq!(harness.stats().pending_unloads, 0);
}

#[test]
fn upgrade_after_commit_still_keeps_chunk() {
    let dir = TempDir::new("unload-revive-after-commit");
    let key = chunk_key(28, 0, 28);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);

    harness.demote(key);
    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.stats().pending_unloads, 1);

    // 已 committed，但还没到 release 阶段就被升档撤回。
    flush_store(&harness);
    let _ = harness.will_unload();

    harness.upgrade(key);
    harness.tick();

    assert!(
        harness.volume().contains_chunk(&key),
        "已 committed 但还没释放时升档必须保留块"
    );
    assert!(harness.will_unload().is_empty(), "复活不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 0);

    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    assert!(harness.will_unload().is_empty());
    assert_eq!(harness.stats().unloaded, 0);
}

#[test]
fn failed_write_does_not_release() {
    let dir = TempDir::new("unload-failed-write");
    let key = chunk_key(29, 0, 29);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    resolve_with_store(&mut harness, key);

    // 用目录占住 region 文件路径：后台写必然失败。
    let region = SavePaths::new(dir.path()).region(harness.body, key);
    std::fs::create_dir_all(&region).expect("创建占位目录");

    harness.demote(key);
    harness.tick();

    {
        let store = harness.app.world().resource::<SaveStore>();
        store.flush();
        for _ in 0..1000 {
            store.poll();
            if store.stats().in_flight_writes == 0 && store.stats().dirty > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(store.stats().in_flight_writes, 0, "写盘请求必须已回收");
        assert!(store.stats().dirty > 0, "失败的写必须重新标脏");
        let entry = harness
            .app
            .world()
            .resource::<PendingUnloads>()
            .0
            .get(&(harness.body, key))
            .expect("条目必须保留");
        let version = entry.version.expect("失败前必须已经提交过版本");
        assert!(
            !store.is_committed(harness.body, key, version),
            "写盘失败不得算 committed"
        );
    }

    assert!(
        harness.volume().contains_chunk(&key),
        "写盘失败时树必须保留"
    );
    assert!(harness.will_unload().is_empty(), "写盘失败不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);

    // 清掉占位目录后重试，落盘成功才释放。
    std::fs::remove_dir_all(&region).expect("删除占位目录");
    flush_store(&harness);
    harness.tick();

    assert!(!harness.volume().contains_chunk(&key), "确认落盘后才释放");
    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);
}

#[test]
fn air_chunk_delete_waits_for_commit_before_releasing() {
    let dir = TempDir::new("unload-air-wait-commit");
    let key = chunk_key(30, 0, 30);
    let mut harness = harness(vec![Answer::Pending]);
    attach_save_store(&mut harness, dir.path());

    // 预置一条磁盘旧记录并落盘。
    harness
        .app
        .world()
        .resource::<SaveStore>()
        .write(
            harness.body,
            key,
            ChunkRecord {
                generator_version: 1,
                content: Some(vec![7; 4]),
                proposals: Vec::new(),
                entities: Vec::new(),
            },
        )
        .expect("预写旧记录");
    flush_store(&harness);
    let paths = SavePaths::new(dir.path());
    assert!(
        paths.region(harness.body, key).is_file(),
        "旧记录必须先在磁盘上"
    );

    harness.upgrade(key);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&key), "Pending 不得装块");

    harness.demote(key);
    harness.tick();

    // 删除只是墓碑：确认落盘前不释放、不发消息。
    assert!(harness.will_unload().is_empty(), "未确认前不得发卸载消息");
    assert_eq!(harness.stats().unloaded, 0);
    assert_eq!(harness.stats().pending_unloads, 1);
    assert_eq!(
        harness
            .app
            .world()
            .resource::<SaveStore>()
            .stats()
            .tombstones,
        1,
        "空块必须标删除"
    );

    flush_store(&harness);
    harness.tick();

    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);
    assert!(
        read_back(&harness, dir.path(), key).is_none(),
        "卸载空块必须删掉磁盘上的旧记录"
    );
    assert!(
        !paths.region(harness.body, key).exists(),
        "region 变空后文件必须删除"
    );
}

#[test]
fn pending_unloads_release_only_once() {
    let dir = TempDir::new("unload-once");
    let key = chunk_key(31, 0, 31);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    harness.upgrade(key);
    harness.tick();
    harness.demote(key);
    harness.tick();
    flush_store(&harness);
    harness.tick();

    assert_eq!(harness.stats().unloaded, 1);
    assert_eq!(harness.stats().pending_unloads, 0);
    assert_eq!(harness.will_unload().len(), 1);

    // 再 tick 两次：不得重复释放、不得重复发消息。
    harness.tick();
    harness.tick();
    assert_eq!(harness.stats().unloaded, 1, "同一块只许释放一次");
    assert_eq!(harness.stats().pending_unloads, 0);
    assert!(harness.will_unload().is_empty(), "不得重复发卸载消息");
}

#[test]
fn hit_with_entities_emits_chunk_entities() {
    let key = chunk_key(3, 0, 3);
    let (bytes, _) = generated_bytes(key);
    let entities = vec![
        EntityRecord {
            stable_entity_id: 7,
            stable_type_id: 11,
            payload: vec![1, 2, 3],
        },
        EntityRecord {
            stable_entity_id: 9,
            stable_type_id: 11,
            payload: vec![4],
        },
    ];
    let record = ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: entities.clone(),
    };
    let mut harness = harness(vec![Answer::Record(record)]);

    harness.upgrade(key);
    harness.tick();

    let emitted = harness.chunk_entities();
    assert_eq!(emitted.len(), 1, "命中带实体只发一条 ChunkEntities");
    assert_eq!(emitted[0].body, harness.body);
    assert_eq!(emitted[0].key, key);
    assert_eq!(emitted[0].entities, entities);
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
}

#[test]
fn v3_store_hit_loads_terrain_without_replaying_old_subjects() {
    let key = chunk_key(3, 0, 3);
    let (bytes, _) = solid_bytes(STONE_BLOCK);
    let mut h = harness(vec![Answer::Record(ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: vec![EntityRecord {
            stable_entity_id: 7,
            stable_type_id: 11,
            payload: vec![1],
        }],
    })]);
    h.app.insert_resource(crate::rules::RuleSaveSession(None));
    h.upgrade(key);
    h.tick();
    assert_eq!(h.stats().loaded_from_store, 1);
    assert!(h.volume().contains_chunk(&key));
    assert!(h.chunk_entities().is_empty());
}

#[test]
fn generated_chunk_emits_no_chunk_entities() {
    let key = chunk_key(4, 0, 4);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade(key);
    harness.settle_all();

    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.stats().generated, 1);
    assert!(
        harness.chunk_entities().is_empty(),
        "生成路径不得发 ChunkEntities"
    );
}

/// 有内容的旧版本记录必须阻止生成与覆盖，保留诊断，显式重试后才重新读取。
#[test]
fn stale_record_blocks_generation_until_explicit_retry() {
    let key = chunk_key(5, 0, 5);
    let (injected, injected_hash) = solid_bytes(200);
    let entities = vec![EntityRecord {
        stable_entity_id: 7,
        stable_type_id: 11,
        payload: vec![1, 2, 3],
    }];
    let stale = ChunkRecord {
        // 当前 VoxelStreamConfig::generator_version 是 1，这里给 2。
        generator_version: 2,
        content: Some(injected),
        proposals: Vec::new(),
        entities: entities.clone(),
    };
    let current = ChunkRecord {
        generator_version: 1,
        content: Some(generated_bytes(key).0),
        proposals: Vec::new(),
        entities,
    };
    let mut harness = harness(vec![Answer::Record(stale), Answer::Record(current)]);

    harness.upgrade(key);
    harness.settle_all();
    assert_eq!(harness.stats().loaded_from_store, 0, "不得计入存档命中");
    assert_eq!(harness.stats().generated, 0, "版本不匹配不得重生成覆盖");
    assert!(!harness.volume().contains_chunk(&key), "不得装块也不得生成");
    assert!(harness.reached().is_empty(), "被阻止的块不能完成");
    assert_eq!(harness.stats().queued, 1, "请求必须留在队列等待显式重试");
    assert!(
        harness.chunk_entities().is_empty(),
        "被阻止分支不得恢复实体"
    );
    let failures = harness.app.world().resource::<ReadFailures>();
    let failure = failures
        .0
        .get(&(harness.body, key))
        .expect("版本不匹配必须记录显式失败诊断");
    assert!(
        failure.reason.contains("version mismatch"),
        "{}",
        failure.reason
    );
    let failure_count = failures.0.len();
    assert_eq!(failure_count, 1, "只应记录一条失败诊断");

    // 没有显式重试时后续 tick 不再读档、不会偷偷生成。
    harness.tick();
    assert_eq!(harness.stats().generated, 0);
    assert!(!harness.volume().contains_chunk(&key));
    assert_eq!(harness.stats().queued, 1);

    // 显式重试后重新读取，版本现在匹配 → 正常装入。
    assert!(retry_chunk_read(harness.app.world_mut(), harness.body, key));
    assert!(harness.app.world().resource::<ReadFailures>().0.is_empty());
    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
    assert_ne!(harness.content_hash(&key), injected_hash);
}

/// 读取失败（生产读失败/超时/损坏最终都映射到 Failed）必须阻止生成，可显式重试。
#[test]
fn read_failure_blocks_generation_and_can_retry() {
    let key = chunk_key(5, 1, 5);
    let (bytes, expected_hash) = solid_bytes(180);
    let record = ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: Vec::new(),
    };
    let mut harness = harness(vec![
        Answer::Failed("corrupt region".to_string()),
        Answer::Record(record),
    ]);

    harness.upgrade(key);
    harness.settle_all();
    assert_eq!(harness.stats().generated, 0, "读失败不得生成");
    assert!(!harness.volume().contains_chunk(&key));
    assert!(harness.reached().is_empty());
    assert_eq!(harness.stats().queued, 1);
    let failure = harness
        .app
        .world()
        .resource::<ReadFailures>()
        .0
        .get(&(harness.body, key))
        .cloned()
        .expect("必须记录读失败诊断");
    assert_eq!(failure.path, PathBuf::from("scripted-region"));
    assert_eq!(failure.reason, "corrupt region");

    // 阻止期间不重复查存档（脚本游标仍停在失败条）。
    harness.tick();
    harness.tick();
    assert_eq!(harness.stats().generated, 0);
    assert!(!harness.volume().contains_chunk(&key));

    assert!(retry_chunk_read(harness.app.world_mut(), harness.body, key));
    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.content_hash(&key), expected_hash);
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
}

/// 仅实体记录（content = None）不能丢实体恢复；版本号也不阻止它生成地形。
#[test]
fn entity_only_record_restores_entities_and_generates() {
    let key = chunk_key(5, 2, 5);
    let entities = vec![EntityRecord {
        stable_entity_id: 7,
        stable_type_id: 11,
        payload: vec![1, 2, 3],
    }];
    let record = ChunkRecord {
        // 仅实体记录没有可覆盖的旧地形内容：版本不同也不应阻止恢复/生成。
        generator_version: 2,
        content: None,
        proposals: Vec::new(),
        entities: entities.clone(),
    };
    let mut harness = harness(vec![Answer::Record(record)]);
    let (_, expected_generated) = generated_bytes(key);

    harness.upgrade(key);
    harness.settle_all();

    assert!(
        harness.volume().contains_chunk(&key),
        "仅实体记录仍应生成地形"
    );
    assert_eq!(harness.content_hash(&key), expected_generated);
    assert_eq!(harness.stats().generated, 1);
    assert_eq!(harness.stats().loaded_from_store, 0);
    let emitted = harness.chunk_entities();
    assert_eq!(emitted.len(), 1, "仅实体记录必须发一条 ChunkEntities");
    assert_eq!(emitted[0].body, harness.body);
    assert_eq!(emitted[0].key, key);
    assert_eq!(emitted[0].entities, entities);
    assert!(harness.app.world().resource::<ReadFailures>().0.is_empty());
}

/// 版本一致的记录行为不变：装块、计数、发实体。
#[test]
fn matching_record_is_installed() {
    let key = chunk_key(6, 0, 6);
    let (bytes, injected_hash) = solid_bytes(200);
    let entities = vec![EntityRecord {
        stable_entity_id: 7,
        stable_type_id: 11,
        payload: vec![1, 2, 3],
    }];
    let record = ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: entities.clone(),
    };
    let mut harness = harness(vec![Answer::Record(record)]);

    harness.upgrade(key);
    harness.tick();

    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.content_hash(&key), injected_hash, "应装存档内容");
    let emitted = harness.chunk_entities();
    assert_eq!(emitted.len(), 1, "版本一致时照旧发一条 ChunkEntities");
    assert_eq!(emitted[0].body, harness.body);
    assert_eq!(emitted[0].key, key);
    assert_eq!(emitted[0].entities, entities);
}

/// 两者同时存在时，读路径以真实 SaveStore 为准，测试替身不许挡路。
///
/// 走完整链路：写入真 store → flush 确认落盘（buffer 被清掉）→ 第一次
/// resolve 只能拿到 Pending 并发起后台读 → poll 等到 ready → 下一次
/// resolve 装磁盘内容。这样才真正验证「优先读 SaveStore」，而不是只验证
/// 内存缓冲。
#[test]
fn resolve_prefers_save_store_over_scripted_store() {
    let root = TempDir::new("prefer-save-store");
    let key = chunk_key(7, 0, 7);
    let (scripted, scripted_hash) = solid_bytes(9);
    let (real, real_hash) = solid_bytes(200);
    assert_ne!(scripted_hash, real_hash, "两份内容必须不同才有判别力");

    // 假存档给一个「明显不同」的答案；若读路径错误地用了它，哈希会对上。
    let mut harness = harness(vec![Answer::Hit(Some(scripted))]);
    attach_save_store(&mut harness, root.path());

    // 写入真 store 并确认落盘。落盘后 apply_write 会清掉内存缓冲，之后
    // 的 lookup 必须走后台读，正好覆盖生产里的「卸载后再请求」。
    {
        let store = harness.app.world().resource::<SaveStore>();
        store
            .write(
                harness.body,
                key,
                ChunkRecord {
                    generator_version: 1,
                    content: Some(real),
                    proposals: Vec::new(),
                    entities: Vec::new(),
                },
            )
            .expect("写入 SaveStore 缓冲");
        store.flush();
    }
    flush_store(&harness);
    {
        let store = harness.app.world().resource::<SaveStore>();
        assert!(
            store.is_committed(harness.body, key, 1),
            "前置条件：记录必须已确认落盘"
        );
        assert_eq!(store.stats().buffered, 0, "落盘后内存缓冲应已清空");
    }

    // 第一次 resolve：磁盘命中要等后台读，先 Pending。
    harness.upgrade(key);
    harness.tick();
    assert_eq!(harness.stats().pending, 1, "首次查询应等后台读");
    assert_eq!(harness.stats().loaded_from_store, 0);

    // 轮询后台结果直到记录进入 ready（没有 SavePlugin 的 Poll 系统，手动推进）。
    let ready = {
        let store = harness.app.world().resource::<SaveStore>();
        let mut ready = false;
        for _ in 0..1000 {
            store.poll();
            if store.stats().ready_hits > 0 {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        ready
    };
    assert!(ready, "SaveStore 没有把磁盘记录读回 ready 队列");

    // 第二次 resolve：从 ready 交付，装的是磁盘内容。
    harness.tick();
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.content_hash(&key), real_hash, "应装真 store 的内容");
    assert_ne!(
        harness.content_hash(&key),
        scripted_hash,
        "假存档的答案不得被用"
    );

    let mut store = harness.app.world_mut().resource_mut::<SaveStore>();
    store.shutdown_worker();
}

// ---- 两段流水线：提案 → 邻门 → 裁决 → realise ----

/// 区块的体素原点（测试只覆盖小坐标，不会溢出）。
fn chunk_origin(key: ChunkKey) -> [i32; 3] {
    let extent = game_engine::voxel::chunk_voxels_per_axis();
    [key.x * extent, key.y * extent, key.z * extent]
}

/// 在标准 harness 上装一个世界物体注册表。
fn harness_with_registry(answers: Vec<Answer>, registry: WorldFeatureRegistry) -> Harness {
    let mut harness = harness(answers);
    harness.app.insert_resource(registry);
    harness
}

const TREE_BLOCK: u8 = 7;
const CROSS_BLOCK: u8 = 9;

/// 测试物体：每个区块原点附近长一根 1×3×1 的柱子。
#[derive(Default)]
struct TreeFeature;

impl WorldFeature for TreeFeature {
    const TYPE_ID: u16 = 7;

    fn propose(&self, _seed: u64, owner: ChunkKey) -> Vec<ProposalSpec> {
        let base = chunk_origin(owner);
        vec![ProposalSpec {
            origin: [base[0] + 8, base[1] + 8, base[2] + 8],
            bounds_min: [base[0] + 8, base[1] + 8, base[2] + 8],
            bounds_max: [base[0] + 9, base[1] + 11, base[2] + 9],
            priority: 0,
        }]
    }

    fn realize(&self, _seed: u64, proposal: &ProposalRecord, sink: &mut ChunkSink<'_>) {
        for y in proposal.bounds_min[1]..proposal.bounds_max[1] {
            sink.set_world([proposal.origin[0], y, proposal.origin[2]], TREE_BLOCK);
        }
    }
}

/// 测试物体：只在 (0,0,0) 里提出一条跨到 +x 邻块的提案。
#[derive(Default)]
struct CrossFeature;

impl WorldFeature for CrossFeature {
    const TYPE_ID: u16 = 8;

    fn propose(&self, _seed: u64, owner: ChunkKey) -> Vec<ProposalSpec> {
        if owner != chunk_key(0, 0, 0) {
            return Vec::new();
        }
        vec![ProposalSpec {
            origin: [30, 0, 0],
            bounds_min: [30, 0, 0],
            bounds_max: [34, 3, 1],
            priority: 0,
        }]
    }

    fn realize(&self, _seed: u64, proposal: &ProposalRecord, sink: &mut ChunkSink<'_>) {
        for x in proposal.bounds_min[0]..proposal.bounds_max[0] {
            for y in proposal.bounds_min[1]..proposal.bounds_max[1] {
                for z in proposal.bounds_min[2]..proposal.bounds_max[2] {
                    sink.set_world([x, y, z], CROSS_BLOCK);
                }
            }
        }
    }
}

#[test]
fn miss_stages_then_settles_in_two_ticks() {
    let key = chunk_key(9, 0, 2);
    let mut harness = harness(vec![Answer::Miss]);

    harness.upgrade(key);
    harness.tick();

    assert_eq!(harness.stats().proposed, 1, "第一 tick 只提案");
    assert_eq!(harness.stats().staged, 1);
    assert!(!harness.volume().contains_chunk(&key), "暂存块不得进容器");
    assert!(harness.reached().is_empty(), "暂存块不得发到达消息");
    assert_eq!(
        harness
            .app
            .world()
            .resource::<GenTable>()
            .gen_state((harness.body, key)),
        GenState::Undetermined
    );
    assert!(harness
        .app
        .world()
        .resource::<StagedChunks>()
        .0
        .contains_key(&(harness.body, key)));

    harness.tick();

    assert_eq!(harness.stats().staged, 0);
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(
        harness
            .app
            .world()
            .resource::<GenTable>()
            .gen_state((harness.body, key)),
        GenState::Determined
    );
    assert_eq!(
        harness.reached(),
        vec![ChunkReached {
            body: harness.body,
            key,
            level: Residency::Data,
        }]
    );
}

#[test]
fn feature_is_realized_into_settled_chunk() {
    let key = chunk_key(11, 0, 3);
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_registry(vec![Answer::Miss], registry);

    harness.upgrade(key);
    harness.settle_all();

    let world = harness.app.world();
    let interner = world.resource::<VoxelInterner>();
    let volume = world
        .entity(harness.entity)
        .get::<VoxVolume>()
        .expect("body 必须带容器");
    let tree = volume.get_chunk(&key).expect("块必须已装进容器");
    for y in 8..11 {
        assert_eq!(
            tree.get(interner.inner(), IVec3::new(8, y, 8)),
            Some(TREE_BLOCK),
            "裁决后的 realise 必须把 feature 的体素写进树"
        );
    }
}

#[test]
fn cross_chunk_feature_writes_both_sides() {
    let left = chunk_key(0, 0, 0);
    let right = chunk_key(1, 0, 0);
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<CrossFeature>().expect("注册跨块物体");
    let mut harness = harness_with_registry(vec![Answer::Miss], registry);

    harness.upgrade(left);
    harness.upgrade(right);
    harness.settle_all();

    assert!(harness.volume().contains_chunk(&left));
    assert!(harness.volume().contains_chunk(&right));

    let world = harness.app.world();
    let interner = world.resource::<VoxelInterner>();
    let volume = world
        .entity(harness.entity)
        .get::<VoxVolume>()
        .expect("body 必须带容器");
    let left_tree = volume.get_chunk(&left).expect("左块必须在容器里");
    let right_tree = volume.get_chunk(&right).expect("右块必须在容器里");

    for (x, y, z) in [(30, 0, 0), (30, 1, 0), (31, 2, 0)] {
        assert_eq!(
            left_tree.get(interner.inner(), IVec3::new(x, y, z)),
            Some(CROSS_BLOCK),
            "左块必须写上自己那一段"
        );
    }
    for (x, y, z) in [(0, 0, 0), (0, 1, 0), (1, 2, 0)] {
        assert_eq!(
            right_tree.get(interner.inner(), IVec3::new(x, y, z)),
            Some(CROSS_BLOCK),
            "右块必须写上自己那一段（世界坐标减去本块原点）"
        );
    }
    assert_ne!(
        left_tree.get(interner.inner(), IVec3::new(0, 0, 0)),
        Some(CROSS_BLOCK),
        "左块不该出现邻块那段"
    );
    assert_ne!(
        right_tree.get(interner.inner(), IVec3::new(30, 0, 0)),
        Some(CROSS_BLOCK),
        "右块不该出现左块那段"
    );
}

#[test]
fn neighbour_proposals_are_computed_on_demand() {
    let key = chunk_key(12, 0, 3);
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_registry(vec![Answer::Miss], registry);

    harness.upgrade(key);
    harness.settle_all();

    let mut neighbours = Vec::new();
    for dx in -1..=1 {
        for dy in -1..=1 {
            for dz in -1..=1 {
                if dx == 0 && dy == 0 && dz == 0 {
                    continue;
                }
                neighbours.push(chunk_key(key.x + dx, key.y + dy, key.z + dz));
            }
        }
    }

    let body = harness.body;
    let world = harness.app.world();
    let registry = world.resource::<WorldFeatureRegistry>();
    let cache = world.resource::<ProposalCache>();
    for neighbour in &neighbours {
        let expected = registry
            .propose_chunk(SEED, *neighbour)
            .expect("邻块提案必须可算");
        assert_eq!(
            cache.0.get(&(body, *neighbour)),
            Some(&expected),
            "邻块 {neighbour:?} 的提案必须按需补齐"
        );
    }
    assert_eq!(cache.0.len(), 27, "自身 + 26 邻");
}

/// 1.1 的等价性证明：常量数组必须与旧的「三轴生成 + sort」逐项一致。
#[test]
fn neighbour_offsets_match_the_sorted_vec() {
    let key = chunk_key(-3, 5, -1);

    // 旧实现：三轴 -1..=1、跳过原点、按邻键排序。
    let mut expected: Vec<ChunkKey> = Vec::with_capacity(26);
    for dx in -1..=1 {
        for dy in -1..=1 {
            for dz in -1..=1 {
                if dx == 0 && dy == 0 && dz == 0 {
                    continue;
                }
                expected.push(chunk_key(key.x + dx, key.y + dy, key.z + dz));
            }
        }
    }
    expected.sort();

    // 新实现：直接遍历常量数组。
    let actual: Vec<ChunkKey> = NEIGHBOUR_OFFSETS
        .iter()
        .map(|offset| chunk_key(key.x + offset.x, key.y + offset.y, key.z + offset.z))
        .collect();

    assert_eq!(actual, expected, "常量数组的顺序必须与旧的 sort 结果一致");
    assert_eq!(actual.len(), 26, "邻域恰好 26 项");
    assert!(
        actual.windows(2).all(|pair| pair[0] < pair[1]),
        "邻键必须严格升序（无重复、也不含自身）"
    );
}

#[test]
fn unload_before_settle_releases_staged_tree() {
    let key = chunk_key(13, 0, 3);
    let mut harness = harness(vec![Answer::Miss]);
    let baseline = harness.alive_nodes();

    harness.upgrade(key);
    harness.tick();
    assert_eq!(harness.stats().staged, 1);
    assert!(harness.alive_nodes() > baseline, "暂存树必须先真的生成出来");

    harness.demote(key);
    harness.tick();

    let pair = (harness.body, key);
    assert!(
        harness.app.world().resource::<StagedChunks>().0.is_empty(),
        "降档必须丢弃暂存块"
    );
    assert!(!harness
        .app
        .world()
        .resource::<ProposalCache>()
        .0
        .contains_key(&pair));
    assert_eq!(
        harness.alive_nodes(),
        baseline,
        "暂存树必须被释放，不能泄漏节点"
    );
    assert!(
        harness.will_unload().is_empty(),
        "未定稿的块不走落盘/卸载消息"
    );
    assert!(!harness.volume().contains_chunk(&key));
}

#[test]
fn store_hit_still_settles_without_propose() {
    let dir = TempDir::new("store-hit-settles");
    let key = chunk_key(21, 0, 21);
    let (bytes, expected) = generated_bytes(key);
    let mut harness = harness(vec![Answer::Miss]);
    attach_save_store(&mut harness, dir.path());

    // 预写一条 content=Some 的记录并留在写缓冲里：lookup 会同步命中它。
    {
        let store = harness.app.world().resource::<SaveStore>();
        store
            .write(
                harness.body,
                key,
                ChunkRecord {
                    generator_version: 1,
                    content: Some(bytes),
                    proposals: Vec::new(),
                    entities: Vec::new(),
                },
            )
            .expect("写入 SaveStore 写缓冲");
    }

    harness.upgrade(key);
    harness.tick();

    assert!(
        harness.volume().contains_chunk(&key),
        "命中存档必须一 tick 装块"
    );
    assert_eq!(harness.content_hash(&key), expected);
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().proposed, 0, "命中存档不得走提案路径");
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.stats().staged, 0);
    assert_eq!(
        harness
            .app
            .world()
            .resource::<GenTable>()
            .gen_state((harness.body, key)),
        GenState::Determined
    );
}
