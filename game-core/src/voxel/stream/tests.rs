use std::path::PathBuf;
use std::sync::Mutex;

use bevy::tasks::{ComputeTaskPool, TaskPoolBuilder};
use game_engine::identity::{StableIdPlugin, StableIdWorldExt};
use game_engine::presentation::voxel::raw_halo_has_solid_interior;
use game_engine::residency::ChunkAnchor;
use game_engine::save::{export_chunk, EntityRecord, Persist, PersistComponent, StableTypeId};
use game_engine::streaming::voxel::{ChunkPersistence, ChunkRecord};
use game_engine::streaming::{LoadResult, StreamProvider};
use game_engine::voxel::{
    chunk_content_hash, chunk_key, MaxDepth, VoxOpsBulkWrite, VoxOpsRead, CHUNK_DEPTH,
};
use serde::{Deserialize, Serialize};

use super::*;
use crate::static_data::voxel::DEFAULT_VOXEL_SIZE;
use crate::voxel::{ChunkSink, ProposalSpec, WorldFeature};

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
    /// 损坏内容（同样不得回退生成）。
    Corrupt(String),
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

impl StreamProvider<(BodyKey, ChunkKey)> for ScriptedStore {
    type Output = ChunkRecord;

    fn load(&self, _key: (BodyKey, ChunkKey)) -> LoadResult<ChunkRecord> {
        let mut state = self.state.lock().expect("scripted store 被毒化");
        if state.answers.is_empty() {
            return LoadResult::Miss;
        }
        let index = state.cursor.min(state.answers.len() - 1);
        state.cursor += 1;
        match &state.answers[index] {
            Answer::Miss => LoadResult::Miss,
            Answer::Pending => LoadResult::Pending,
            Answer::Hit(content) => LoadResult::Hit(ChunkRecord {
                generator_version: 1,
                content: content.clone(),
                proposals: Vec::new(),
                entities: Vec::new(),
            }),
            Answer::Record(record) => LoadResult::Hit(record.clone()),
            Answer::Failed(reason) => LoadResult::Failed {
                path: PathBuf::from("scripted-region"),
                reason: reason.clone(),
            },
            Answer::Corrupt(reason) => LoadResult::Corrupt {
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
            generation: RequestGeneration::NONE,
        });
    }

    fn demote(&mut self, key: ChunkKey) {
        self.app.world_mut().write_message(ResidencyChanged {
            body: self.body,
            key,
            from: Residency::Data,
            to: Residency::None,
            generation: RequestGeneration::NONE,
        });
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
            generation: RequestGeneration::NONE,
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

/// 测试用可存档组件：注册后它的负载会进 EntityRecord。
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestMarker(u32);

impl PersistComponent for TestMarker {
    const STABLE_TYPE_ID: StableTypeId = StableTypeId::new(11);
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
            generation: RequestGeneration::NONE,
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
fn store_hit_still_settles_without_propose() {
    let key = chunk_key(21, 0, 21);
    let (bytes, expected_hash) = generated_bytes(key);
    let record = ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: Vec::new(),
    };
    let mut harness = harness(vec![Answer::Record(record)]);

    harness.upgrade(key);
    harness.tick();

    assert!(
        harness.volume().contains_chunk(&key),
        "命中存档必须一 tick 装块"
    );
    assert_eq!(harness.content_hash(&key), expected_hash);
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().proposed, 0, "命中存档不得走提案路径");
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.stats().staged, 0);
    assert_eq!(
        harness
            .app
            .world()
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .content_state((harness.body, key)),
        GenState::Determined
    );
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
        .resource_mut::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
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
fn staged_cap_bounds_backlog_and_resumes_after_release() {
    let keys: Vec<_> = (0..6).map(|i| chunk_key(20 + i, 0, 0)).collect();
    let mut harness = harness(vec![Answer::Miss]);
    {
        let mut config = harness.app.world_mut().resource_mut::<VoxelStreamConfig>();
        config.max_resolve_per_tick = 4;
        config.max_staged_chunks = 2;
    }
    for &key in &keys {
        harness.upgrade(key);
    }

    harness.tick();
    assert_eq!(harness.stats().staged, 2, "达到上限后不得继续暂存");
    assert_eq!(harness.stats().proposed, 2);
    assert_eq!(
        harness.stats().queued,
        keys.len(),
        "被上限延后的请求必须保留在队列里"
    );
    assert!(harness.reached().is_empty(), "新暂存块要到下一 tick 才结算");

    let mut reached = Vec::new();
    for _ in 0..12 {
        harness.tick();
        assert!(
            harness.stats().staged <= 2,
            "任何 tick 都不得超过 max_staged_chunks"
        );
        reached.extend(harness.reached());
        if harness.stats().queued == 0 && harness.stats().staged == 0 {
            break;
        }
    }

    assert_eq!(harness.stats().staged, 0);
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().generated, keys.len() as u64);
    assert_eq!(harness.stats().proposed, keys.len() as u64);
    assert_eq!(reached.len(), keys.len(), "每个请求最终都必须推进");
    for &key in &keys {
        assert!(
            reached.iter().any(|message| message.key == key),
            "请求不得丢失：{key:?}"
        );
        assert!(harness.volume().contains_chunk(&key));
    }
}

#[test]
fn staged_cap_released_by_demote_advances_remaining_requests() {
    let first = chunk_key(3, 1, 3);
    let second = chunk_key(4, 1, 3);
    let mut harness = harness(vec![Answer::Miss]);
    harness
        .app
        .world_mut()
        .resource_mut::<VoxelStreamConfig>()
        .max_staged_chunks = 1;
    harness.upgrade(first);
    harness.upgrade(second);

    harness.tick();
    assert_eq!(harness.stats().staged, 1);
    assert_eq!(harness.stats().proposed, 1);
    assert_eq!(harness.stats().queued, 2);
    assert!(harness.reached().is_empty());

    harness.demote(first);
    harness.tick();
    assert_eq!(harness.stats().staged, 1, "降档释放名额后应暂存下一块");
    assert_eq!(harness.stats().proposed, 2);
    assert_eq!(harness.stats().queued, 1, "第二块留在队列直到结算");
    assert!(harness.reached().is_empty());

    harness.tick();
    let reached = harness.reached();
    assert_eq!(reached.len(), 1);
    assert_eq!(reached[0].key, second);
    assert!(!harness.volume().contains_chunk(&first));
    assert!(harness.volume().contains_chunk(&second));
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().staged, 0);
}

#[test]
fn staged_cap_does_not_block_loaded_or_error_paths() {
    let first = chunk_key(1, 2, 0);
    let second = chunk_key(2, 2, 0);
    let third = chunk_key(3, 2, 0);
    let (second_bytes, second_hash) = generated_bytes(second);
    let (third_bytes, third_hash) = generated_bytes(third);
    let mut harness = harness(vec![
        Answer::Miss,
        Answer::Hit(Some(second_bytes)),
        Answer::Failed("disk".to_string()),
        Answer::Hit(Some(third_bytes)),
    ]);
    harness
        .app
        .world_mut()
        .resource_mut::<VoxelStreamConfig>()
        .max_staged_chunks = 1;
    harness.upgrade(first);
    harness.upgrade(second);
    harness.upgrade(third);

    harness.tick();
    let reached = harness.reached();
    assert_eq!(reached.len(), 1);
    assert_eq!(reached[0].key, second, "暂存满额时已加载路径仍应完成");
    assert!(harness.volume().contains_chunk(&second));
    assert_eq!(harness.content_hash(&second), second_hash);
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().staged, 1);
    assert_eq!(harness.stats().queued, 2, "失败请求保留待重试，首块待结算");
    assert!(harness
        .app
        .world()
        .resource::<ReadFailures>()
        .0
        .contains_key(&(harness.body, third)));
    assert!(!harness.volume().contains_chunk(&third), "读失败不得生成");

    assert!(retry_chunk_read(
        harness.app.world_mut(),
        harness.body,
        third
    ));
    harness.tick();
    let reached = harness.reached();
    assert_eq!(reached.len(), 2);
    assert!(reached.iter().any(|message| message.key == first));
    assert!(reached.iter().any(|message| message.key == third));
    assert!(harness.volume().contains_chunk(&third));
    assert_eq!(harness.content_hash(&third), third_hash);
    assert_eq!(harness.stats().loaded_from_store, 2);
    assert_eq!(harness.stats().generated, 1);
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().staged, 0);
}

#[test]
fn staged_cap_defers_entity_only_record_without_premature_restore() {
    let first = chunk_key(5, 2, 0);
    let second = chunk_key(6, 2, 0);
    let entity = EntityRecord {
        stable_entity_id: 9,
        stable_type_id: 12,
        payload: vec![4, 5, 6],
    };
    let record = ChunkRecord {
        generator_version: 1,
        content: None,
        proposals: Vec::new(),
        entities: vec![entity.clone()],
    };
    let mut harness = harness(vec![Answer::Miss, Answer::Record(record)]);
    harness
        .app
        .world_mut()
        .resource_mut::<VoxelStreamConfig>()
        .max_staged_chunks = 1;
    harness.upgrade(first);
    harness.upgrade(second);

    harness.tick();
    assert!(
        harness.chunk_entities().is_empty(),
        "暂存满额时仅实体记录不得先提交或恢复实体"
    );
    harness.tick();
    assert!(
        harness.chunk_entities().is_empty(),
        "下一 tick 结算释放名额但尚未生成时仍不得恢复实体"
    );
    assert_eq!(harness.stats().staged, 0, "首块已结算释放暂存名额");
    assert_eq!(harness.stats().queued, 1);

    harness.tick();
    let entities = harness.chunk_entities();
    assert_eq!(entities.len(), 1);
    assert_eq!(entities[0].key, second);
    assert_eq!(entities[0].entities, vec![entity]);

    harness.tick();
    assert!(harness.chunk_entities().is_empty(), "实体不得重复恢复");
    assert!(harness.volume().contains_chunk(&second));
    assert_eq!(harness.stats().generated, 2);
    assert_eq!(harness.stats().queued, 0);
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
                generation: RequestGeneration::NONE,
            },
            ChunkReached {
                body: harness.body,
                key,
                level: Residency::Render,
                generation: RequestGeneration::NONE,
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
        .resource_mut::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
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
            generation: RequestGeneration::NONE,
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
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .is_empty(),
        "释放后 pending 必须清空"
    );
}

/// 已定稿区块卸载提交后必须删除空闲槽；同键重载拿新票，旧结果继续被拒绝。
#[test]
fn unload_retires_determined_slot_and_reload_rejects_old_ticket() {
    let key = chunk_key(23, 0, 4);
    let (bytes, expected_hash) = generated_bytes(key);
    let record = ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: Vec::new(),
    };
    let mut harness = harness(vec![Answer::Record(record.clone()), Answer::Record(record)]);
    let pair = (harness.body, key);

    harness.upgrade(key);
    harness.tick();
    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.content_hash(&key), expected_hash);
    let old_epoch = {
        let table = harness
            .app
            .world()
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
        assert_eq!(table.content_state(pair), GenState::Determined);
        assert_eq!(table.len(), 1);
        let epoch = table.epoch(pair);
        assert!(!table.is_stale(pair, epoch));
        epoch
    };

    harness.demote(key);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&key));
    {
        let table = harness
            .app
            .world()
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
        assert!(table.is_empty(), "安全卸载后不得保留已定稿槽");
        assert_eq!(table.slot(pair), None);
        assert_eq!(table.content_state(pair), GenState::Unloaded);
        assert!(
            table.is_stale(pair, old_epoch),
            "生命周期结束后旧票必须过期"
        );
    }

    harness.upgrade(key);
    harness.tick();
    assert!(harness.volume().contains_chunk(&key), "同键必须能重新加载");
    assert_eq!(harness.content_hash(&key), expected_hash);
    let table = harness
        .app
        .world()
        .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>();
    assert_eq!(table.content_state(pair), GenState::Determined);
    assert_eq!(table.len(), 1, "重载后仍只保留一个槽");
    let rebuilt = table.epoch(pair);
    assert!(rebuilt > old_epoch, "同键重建必须取更高票号");
    assert!(!table.is_stale(pair, rebuilt));
    assert!(table.is_stale(pair, old_epoch), "旧结果必须继续被拒绝");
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
        let pending = harness
            .app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>();
        let entry = pending
            .get(&(body, key))
            .expect("新版宿主下 pending 必须保留");
        assert_eq!(entry.from, Residency::Data);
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
fn new_simulation_host_release_keeps_existing_pending_and_blocks_unload() {
    for use_compiled_host in [false, true] {
        let key = chunk_key(36, 0, 36);
        let mut harness = harness(vec![Answer::Miss]);
        harness.upgrade(key);
        harness.settle_all();
        let body = harness.body;
        harness
            .app
            .world_mut()
            .resource_mut::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>()
            .register(
                (body, key),
                PendingUnload {
                    from: Residency::Data,
                    generation: RequestGeneration::NONE,
                },
            );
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

        harness.tick();

        assert!(
            harness.volume().contains_chunk(&key),
            "既有 pending 也不得在新版宿主下触发释放"
        );
        assert_eq!(harness.alive_nodes(), loaded_nodes);
        assert!(
            harness.will_unload().is_empty(),
            "不得发送 ChunkWillUnload 删除新版逻辑实体"
        );
        let pending = harness
            .app
            .world()
            .resource::<PendingUnloads<(BodyKey, ChunkKey), PendingUnload>>();
        assert_eq!(
            pending.get(&(body, key)).map(|entry| entry.from),
            Some(Residency::Data),
            "既有 pending 的驻留档位必须保留"
        );
        assert_eq!(harness.stats().unloaded, 0);
        assert_eq!(harness.stats().pending_unloads, 1);
        assert!(harness.app.world().contains_resource::<SaveBlocked>());
    }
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

#[test]
fn corrupt_load_blocks_generation_until_explicit_retry() {
    let key = chunk_key(5, 3, 5);
    let (bytes, expected_hash) = solid_bytes(181);
    let record = ChunkRecord {
        generator_version: 1,
        content: Some(bytes),
        proposals: Vec::new(),
        entities: Vec::new(),
    };
    let mut harness = harness(vec![
        Answer::Corrupt("bad digest".to_string()),
        Answer::Record(record),
    ]);

    harness.upgrade(key);
    harness.settle_all();
    assert_eq!(harness.stats().generated, 0, "损坏不得回退生成");
    assert!(!harness.volume().contains_chunk(&key));
    assert!(harness.reached().is_empty());
    let failure = harness
        .app
        .world()
        .resource::<ReadFailures>()
        .0
        .get(&(harness.body, key))
        .cloned()
        .expect("损坏必须记录显式失败诊断");
    assert_eq!(failure.reason, "bad digest");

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
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .content_state((harness.body, key)),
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
            .resource::<KeyedStateTable<(BodyKey, ChunkKey), GenState>>()
            .content_state((harness.body, key)),
        GenState::Determined
    );
    assert_eq!(
        harness.reached(),
        vec![ChunkReached {
            body: harness.body,
            key,
            level: Residency::Data,
            generation: RequestGeneration::NONE,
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

/// 预取项硬上限与缓存字节预算同时触发时：结果、请求与顺序不变，
/// 超额邻块在 gather 按原邻键序现算，缓存只保留预算内前缀，诊断可见。
#[test]
fn bounded_prefetch_defers_excess_without_changing_authoritative_result() {
    let key = chunk_key(14, 0, 4);

    let mut baseline_registry = WorldFeatureRegistry::default();
    baseline_registry
        .register::<TreeFeature>()
        .expect("注册测试物体");
    let mut baseline = harness_with_registry(vec![Answer::Miss], baseline_registry);
    baseline.upgrade(key);
    baseline.settle_all();
    let baseline_hash = baseline.content_hash(&key);

    let record_bytes = std::mem::size_of::<ProposalRecord>();
    let budget_bytes = record_bytes * 6; // 自身 + 前 5 个邻块
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_setup(vec![Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_neighbour_prefetch_items = 4;
        config.max_proposal_cache_bytes = budget_bytes;
        app.insert_resource(config);
    });
    harness.app.insert_resource(registry);
    harness.upgrade(key);
    harness.settle_all();

    assert!(harness.volume().contains_chunk(&key), "请求不得丢失");
    assert_eq!(
        harness.reached().len(),
        1,
        "预算只约束预取/缓存，结算仍一次完成"
    );
    assert_eq!(
        harness.content_hash(&key),
        baseline_hash,
        "权威结果必须与未限预算时完全一致"
    );

    let body = harness.body;
    let world = harness.app.world();
    let cache = world.resource::<ProposalCache>();
    assert_eq!(cache.0.len(), 6, "只保留预算内的自身 + 5 个邻块");
    assert!(cache.0.contains_key(&(body, key)));
    for offset in NEIGHBOUR_OFFSETS.iter().take(5) {
        let neighbour = chunk_key(key.x + offset.x, key.y + offset.y, key.z + offset.z);
        assert!(
            cache.0.contains_key(&(body, neighbour)),
            "预算内按原邻键序保留前缀：{neighbour:?}"
        );
    }
    let retained_bytes: usize = cache.0.values().map(|v| v.len() * record_bytes).sum();
    assert!(retained_bytes <= budget_bytes);
    assert_eq!(harness.stats().proposal_cache_bytes, retained_bytes);

    let diagnostics = harness.stats().prefetch;
    assert_eq!(diagnostics.admitted_items, 4, "批内唯一预取项受硬上限");
    assert_eq!(
        diagnostics.deferred_items, 22,
        "其余 22 项延后到 gather 现算"
    );
    assert!(diagnostics.byte_limit_hits > 0, "缓存字节预算触发背压");
    assert!(diagnostics.deferred_results > 0);
    assert!(harness.stats().prefetch_backpressure_total > 0);
}

/// 零预取预算也必须按需算完所有邻块，不丢请求、不改变权威结果。
#[test]
fn zero_prefetch_budget_falls_back_to_on_demand() {
    let key = chunk_key(15, 0, 4);

    let mut baseline_registry = WorldFeatureRegistry::default();
    baseline_registry
        .register::<TreeFeature>()
        .expect("注册测试物体");
    let mut baseline = harness_with_registry(vec![Answer::Miss], baseline_registry);
    baseline.upgrade(key);
    baseline.settle_all();
    let baseline_hash = baseline.content_hash(&key);

    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_setup(vec![Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_neighbour_prefetch_items = 0;
        config.max_proposal_cache_bytes = 0;
        app.insert_resource(config);
    });
    harness.app.insert_resource(registry);
    harness.upgrade(key);
    harness.settle_all();

    assert!(harness.volume().contains_chunk(&key));
    assert_eq!(harness.reached().len(), 1);
    assert_eq!(harness.content_hash(&key), baseline_hash);
    assert!(
        harness.app.world().resource::<ProposalCache>().0.is_empty(),
        "零字节预算下不保留缓存"
    );
    let diagnostics = harness.stats().prefetch;
    assert_eq!(diagnostics.admitted_items, 0);
    assert_eq!(diagnostics.deferred_items, 26);
    assert_eq!(harness.stats().proposal_cache_bytes, 0);
}

/// 零提案空条目同样占用缓存条目名额：达到硬上限后停止接纳，
/// 其余邻块仍在 gather 当步按需算完，结算结果不变。
#[test]
fn empty_proposal_entries_respect_proposal_cache_entry_limit() {
    let key = chunk_key(16, 0, 4);
    let mut harness = harness_with_setup(vec![Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_proposal_cache_entries = 3;
        app.insert_resource(config);
    });

    harness.upgrade(key);
    harness.settle_all();

    assert!(harness.volume().contains_chunk(&key), "请求不得丢失");
    assert_eq!(harness.reached().len(), 1, "条目上限只影响缓存，不阻断结算");

    let body = harness.body;
    let world = harness.app.world();
    let cache = world.resource::<ProposalCache>();
    assert_eq!(cache.0.len(), 3, "空提案条目也必须受条目硬上限约束");
    assert!(cache.0.values().all(|records| records.is_empty()));
    assert!(cache.0.contains_key(&(body, key)), "自身条目优先接纳");
    for offset in NEIGHBOUR_OFFSETS.iter().take(2) {
        let neighbour = chunk_key(key.x + offset.x, key.y + offset.y, key.z + offset.z);
        assert!(
            cache.0.contains_key(&(body, neighbour)),
            "剩余名额按稳定邻键序接纳：{neighbour:?}"
        );
    }
    assert!(cache.0.len() <= 3, "缓存条目总数不得超过硬上限");
    assert_eq!(harness.stats().proposal_cache_bytes, 0);
    assert!(
        harness.stats().prefetch_backpressure_total > 0,
        "条目上限背压应计入统计"
    );
}

/// 卸载清除缓存条目后应释放名额与字节额度；重新加载仍按稳定顺序接纳并保持核算准确。
#[test]
fn unload_and_reload_keeps_proposal_cache_entry_and_byte_accounting() {
    let key = chunk_key(16, 2, 4);
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_setup(vec![Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_proposal_cache_entries = 2;
        app.insert_resource(config);
    });
    harness.app.insert_resource(registry);

    harness.upgrade(key);
    harness.settle_all();
    let first_hash = harness.content_hash(&key);
    let body = harness.body;
    let record_bytes = std::mem::size_of::<ProposalRecord>();
    let retained_bytes = |harness: &Harness| -> usize {
        harness
            .app
            .world()
            .resource::<ProposalCache>()
            .0
            .values()
            .map(|records| records.len() * record_bytes)
            .sum()
    };
    assert_eq!(
        harness.app.world().resource::<ProposalCache>().0.len(),
        2,
        "满额后其余邻块按需计算但不写入缓存"
    );
    assert!(harness
        .app
        .world()
        .resource::<ProposalCache>()
        .0
        .contains_key(&(body, key)));
    assert_eq!(
        harness.stats().proposal_cache_bytes,
        retained_bytes(&harness),
        "写入后的字节计数必须准确"
    );
    assert!(retained_bytes(&harness) > 0, "测试物体应产出非空提案");

    harness.demote(key);
    harness.tick();
    assert!(
        !harness
            .app
            .world()
            .resource::<ProposalCache>()
            .0
            .contains_key(&(body, key)),
        "卸载必须清除该块的缓存条目"
    );
    assert_eq!(
        harness.app.world().resource::<ProposalCache>().0.len(),
        1,
        "清掉的条目释放一个名额"
    );
    assert_eq!(
        harness.stats().proposal_cache_bytes,
        retained_bytes(&harness),
        "清除后的字节计数必须同步扣减"
    );

    harness.upgrade(key);
    harness.settle_all();
    assert_eq!(harness.content_hash(&key), first_hash, "卸载重载结果一致");
    let cache = harness.app.world().resource::<ProposalCache>();
    assert_eq!(cache.0.len(), 2, "重载后仍受条目硬上限约束");
    assert!(
        cache.0.contains_key(&(body, key)),
        "卸载释放名额后自身条目可重新接纳"
    );
    assert_eq!(
        harness.stats().proposal_cache_bytes,
        retained_bytes(&harness),
        "重新接纳后的字节计数必须准确"
    );
    assert_eq!(harness.stats().generated, 2);
    assert_eq!(harness.stats().unloaded, 1);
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

/// 低额驻留字节预算只接纳少量生成；被延后的请求保留在队列，暂存结算释放
/// 确定性提案载荷后恢复推进，已接纳任务仍能完成两次结算。
#[test]
fn low_residency_budget_defers_generation_and_resumes_after_release() {
    let keys = [chunk_key(30, 0, 0), chunk_key(31, 0, 0)];
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_setup(vec![Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_resolve_per_tick = 4;
        config.max_residency_bytes = 1;
        app.insert_resource(config);
    });
    harness.app.insert_resource(registry);
    for &key in &keys {
        harness.upgrade(key);
    }

    harness.tick();
    assert_eq!(harness.stats().proposed, 1, "低额预算只接纳一个生成");
    assert_eq!(harness.stats().generated, 1);
    assert_eq!(harness.stats().staged, 1);
    assert_eq!(
        harness.stats().queued,
        keys.len(),
        "被预算延后的请求必须保留在队列里"
    );
    assert!(harness.reached().is_empty(), "新暂存块要到下一 tick 才结算");
    let diagnostics = harness.stats().residency;
    assert_eq!(diagnostics.max_bytes, 1);
    assert!(diagnostics.used_bytes > 0, "暂存提案载荷计入权威字节");
    assert!(diagnostics.estimate_bytes > 0, "interner 估算只作诊断");
    assert!(diagnostics.deferred > 0);
    assert!(diagnostics.limit_hits > 0);

    let mut reached = Vec::new();
    for _ in 0..12 {
        harness.tick();
        reached.extend(harness.reached());
        if harness.stats().queued == 0 && harness.stats().staged == 0 {
            break;
        }
    }
    assert_eq!(harness.stats().staged, 0);
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(harness.stats().generated, 2);
    assert_eq!(harness.stats().proposed, 2);
    assert_eq!(reached.len(), 2, "预算恢复后剩余请求必须推进");
    for &key in &keys {
        assert!(reached.iter().any(|message| message.key == key));
        assert!(harness.volume().contains_chunk(&key));
    }
}

/// 零预算只抑制可延后生成：已加载内容仍完成且不变，卸载在预算受限时仍推进；
/// 提高预算后队列里的生成请求继续完成。
#[test]
fn residency_budget_zero_defers_generation_but_loaded_and_unload_progress() {
    let loaded_key = chunk_key(32, 0, 0);
    let deferred_key = chunk_key(33, 0, 0);
    let (bytes, expected_hash) = generated_bytes(loaded_key);
    let mut harness = harness_with_setup(vec![Answer::Hit(Some(bytes)), Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_resolve_per_tick = 4;
        config.max_residency_bytes = 0;
        app.insert_resource(config);
    });
    harness.upgrade(loaded_key);
    harness.upgrade(deferred_key);

    harness.tick();
    let reached = harness.reached();
    assert_eq!(reached.len(), 1);
    assert_eq!(
        reached[0].key, loaded_key,
        "零预算只抑制生成，不阻断已加载路径"
    );
    assert!(harness.volume().contains_chunk(&loaded_key));
    assert_eq!(
        harness.content_hash(&loaded_key),
        expected_hash,
        "已加载内容不得改变"
    );
    assert!(!harness.volume().contains_chunk(&deferred_key));
    assert_eq!(harness.stats().loaded_from_store, 1);
    assert_eq!(harness.stats().generated, 0);
    assert_eq!(harness.stats().queued, 1, "延后的生成请求不得丢失");
    assert!(harness.stats().residency.limit_hits > 0);

    harness.demote(loaded_key);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&loaded_key));
    assert_eq!(harness.stats().unloaded, 1, "预算受限时卸载仍能推进");
    assert_eq!(harness.stats().queued, 1);

    harness
        .app
        .world_mut()
        .resource_mut::<VoxelStreamConfig>()
        .max_residency_bytes = usize::MAX;
    let mut deferred_reached = false;
    for _ in 0..4 {
        harness.tick();
        if harness
            .reached()
            .iter()
            .any(|message| message.key == deferred_key)
        {
            deferred_reached = true;
            break;
        }
    }
    assert!(deferred_reached, "预算恢复后延后请求必须推进");
    assert!(harness.volume().contains_chunk(&deferred_key));
    assert_eq!(harness.stats().queued, 0);
}

/// 低额预算抑制可延后预取与缓存保留，但结算仍按需现算邻提案，权威结果不变。
#[test]
fn low_residency_budget_suppresses_prefetch_without_changing_settled_content() {
    let key = chunk_key(34, 0, 0);
    let mut baseline_registry = WorldFeatureRegistry::default();
    baseline_registry
        .register::<TreeFeature>()
        .expect("注册测试物体");
    let mut baseline = harness_with_registry(vec![Answer::Miss], baseline_registry);
    baseline.upgrade(key);
    baseline.settle_all();
    let baseline_hash = baseline.content_hash(&key);

    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    let mut harness = harness_with_setup(vec![Answer::Miss], |app| {
        let mut config = app.world().resource::<VoxelStreamConfig>().clone();
        config.max_residency_bytes = 1;
        app.insert_resource(config);
    });
    harness.app.insert_resource(registry);
    harness.upgrade(key);
    harness.settle_all();

    assert!(harness.volume().contains_chunk(&key), "请求不得丢失");
    assert_eq!(harness.reached().len(), 1, "预取被抑制仍按需结算");
    assert_eq!(
        harness.content_hash(&key),
        baseline_hash,
        "权威结果必须与未限预算时一致"
    );
    assert!(
        harness.app.world().resource::<ProposalCache>().0.is_empty(),
        "低额预算不保留新提案缓存"
    );
    assert_eq!(
        harness.stats().prefetch.admitted_items,
        0,
        "超出预算时不得接纳预取项"
    );
    assert!(harness.stats().residency.limit_hits > 0);
    assert!(harness.stats().residency.deferred > 0);
}

#[test]
fn queue_pressure_mirrors_real_demand_queue_len() {
    let mut harness = harness(vec![Answer::Pending]);
    assert_eq!(
        harness.app.world().resource::<QueuePressure>().queued,
        0,
        "空队列初始压力为零"
    );

    let key = chunk_key(0, 0, 0);
    harness.upgrade(key);
    harness.tick();
    assert_eq!(harness.stats().queued, 1);
    assert_eq!(
        harness.app.world().resource::<QueuePressure>().queued,
        1,
        "驻留层读到的是真实 DemandQueue 长度"
    );

    harness.demote(key);
    harness.tick();
    assert_eq!(harness.stats().queued, 0);
    assert_eq!(
        harness.app.world().resource::<QueuePressure>().queued,
        0,
        "取消后压力随真实队列回落"
    );
}

fn replay_step(harness: &mut Harness, keys: &[ChunkKey]) -> String {
    use std::fmt::Write as _;
    let reached: Vec<_> = harness
        .reached()
        .into_iter()
        .map(|message| (message.key, message.level))
        .collect();
    let unloaded: Vec<_> = harness
        .will_unload()
        .into_iter()
        .map(|message| (message.key, message.from, message.to))
        .collect();
    let mut line = format!("reached={reached:?} unloaded={unloaded:?}");
    for key in keys {
        if harness.volume().contains_chunk(key) {
            write!(line, " hash[{key:?}]={}", harness.content_hash(key)).unwrap();
        } else {
            write!(line, " absent[{key:?}]").unwrap();
        }
    }
    line
}

fn stream_replay_trace() -> Vec<String> {
    let keys = [chunk_key(0, 0, 0), chunk_key(1, 0, 0)];
    let mut registry = WorldFeatureRegistry::default();
    registry.register::<TreeFeature>().expect("注册测试物体");
    registry.register::<CrossFeature>().expect("注册跨块物体");
    let mut harness = harness_with_registry(vec![Answer::Miss], registry);

    let mut trace = Vec::new();
    for key in keys {
        harness.upgrade(key);
    }
    harness.tick();
    trace.push(replay_step(&mut harness, &keys));

    harness.tick();
    let prefetch = harness.stats().prefetch;
    assert!(
        prefetch.admitted_items > 4,
        "需超过 4 个缺失邻块才能触发多任务预取：{prefetch:?}"
    );
    trace.push(replay_step(&mut harness, &keys));

    assert!(keys.iter().all(|key| harness.volume().contains_chunk(key)));
    harness.demote(keys[0]);
    harness.tick();
    assert!(!harness.volume().contains_chunk(&keys[0]));
    trace.push(replay_step(&mut harness, &keys));

    harness.upgrade(keys[0]);
    harness.tick();
    trace.push(replay_step(&mut harness, &keys));

    harness.tick();
    trace.push(replay_step(&mut harness, &keys));
    assert!(harness.volume().contains_chunk(&keys[0]));
    trace
}

#[test]
fn streaming_proposal_replay_is_deterministic_across_thread_counts() {
    const DIR: &str = "VOXELDUSTRY_STREAM_REPLAY_DIR";
    const THREADS: &str = "VOXELDUSTRY_STREAM_REPLAY_THREADS";
    if let Some(dir) = std::env::var_os(DIR) {
        let dir = std::path::PathBuf::from(dir);
        let threads: usize = std::env::var(THREADS).unwrap().parse().unwrap();
        let pool =
            ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(threads).build());
        assert_eq!(pool.thread_num(), threads, "子进程必须独立初始化指定线程数");
        let trace = stream_replay_trace();
        let expected = std::fs::read_to_string(dir.join("expected")).unwrap();
        let expected: Vec<&str> = expected.lines().collect();
        assert_eq!(trace.len(), expected.len(), "threads={threads}");
        for (step, (actual, expected)) in trace.iter().zip(expected).enumerate() {
            assert_eq!(actual, expected, "threads={threads} step={step}");
        }
        std::fs::write(
            dir.join(format!("passed-{threads}")),
            format!("threads={threads} steps={}", trace.len()),
        )
        .unwrap();
        return;
    }

    let dir =
        std::env::temp_dir().join(format!("voxeldustry-stream-replay-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("expected"), stream_replay_trace().join("\n")).unwrap();
    for threads in ["1", "4"] {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "voxel::stream::tests::streaming_proposal_replay_is_deterministic_across_thread_counts",
            ])
            .env(DIR, &dir)
            .env(THREADS, threads)
            .status()
            .unwrap();
        assert!(status.success(), "threads={threads}");
        let marker = std::fs::read_to_string(dir.join(format!("passed-{threads}")));
        assert!(
            marker.is_ok_and(|marker| marker.starts_with(&format!("threads={threads} "))),
            "子进程必须实际执行指定测试：threads={threads}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}
