//! RFC §14.2 观察者投影、逐连接字节协议与表现采样基准。
//!
//! 复用 `incubator` 温控夹具与已安装的 [`RuntimeHarness`]，为 1 / 8 / 32 个观察者
//! 建立真实 [`Projection`] 会话。所有观察者订阅全部主体，主体初始归第一个观察者所有；
//! 对比三种场景：
//! - `sparse`：约 1% 主体同时改变公开字段 `current_mc` 与所有者字段 `target_mc`；
//! - `full`：全部主体同时改变这两个字段；
//! - `transfer`：只转移全部主体的所有权（单观察者时在“拥有/无主”间交替），验证撤权
//!   优先、目录刷新与代次变化。
//!
//! 每次迭代在计时区外准备世界变化，计时区内逐连接执行与真实网络适配一致的路径：
//! 刷新授权公共目录、必要时握手、刷新投影、真实 [`Projection`] 分片编码、
//! [`WireReceiver`] 接收应用、逐连接确认，以及 [`FieldSampler`] 固定步采集与渲染时刻采样。
//! 每帧都立即确认并丢弃字节，接收端不保留未重组分片，避免计时区外积压无界增长。
//!
//! 正式计时前先做等价预检：从权威动态世界与所有权推导每个观察者应看到的复制/展示
//! 字段、采样值、目录与代次授权，确认非所有者既收不到 `target_mc`/`setpoint_c`，
//! 其表现目录也没有私有字段；同时打印每连接的握手/帧编码字节数。预检输出只含字节
//! 与计数，不打印私有字段值。

use std::time::{Duration, Instant};

use bevy::ecs::world::World;
use criterion::{black_box, Criterion};
use game_engine::definition::views::SampleMethod;
use game_engine::definition::{FieldId, FieldValue};
use game_engine::identity::StableEntityId;
use game_engine::presentation::{FieldCatalog, FieldSampler};
use game_engine::projection::{
    ObserverId, ProjectedValue, Projection, PublicFieldCatalog, SessionId, WireChunkReceive,
    WireReceiver, MAX_WIRE_BYTES,
};
use game_engine::simulation::Budget;

use super::{
    load_incubator, RuntimeHarness, TriggerCase, INITIAL_CURRENT, STEP_MC, TARGET_MC, THERMAL,
    THERMAL_CURRENT,
};

const OBSERVER_COUNTS: [usize; 3] = [1, 8, 32];
/// 主体数取线协议单帧更新上限；全量场景恰好达到该边界，超过时由分片路径处理。
const ENTITY_COUNT: usize = 128;
const THERMAL_TARGET: FieldId = FieldId::new(2);
const SPARSE_MODULUS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Sparse,
    Full,
    Transfer,
}

impl Scenario {
    const ALL: [Self; 3] = [Self::Sparse, Self::Full, Self::Transfer];

    fn label(self) -> &'static str {
        match self {
            Self::Sparse => "sparse",
            Self::Full => "full",
            Self::Transfer => "transfer",
        }
    }

    fn eligible(self, index: usize) -> bool {
        match self {
            Self::Sparse => index.is_multiple_of(SPARSE_MODULUS),
            Self::Full => true,
            Self::Transfer => false,
        }
    }
}

struct ObserverConnection {
    observer: ObserverId,
    session: SessionId,
    receiver: WireReceiver,
    sampler: FieldSampler,
    last_sent_catalog: Option<PublicFieldCatalog>,
    last_frame_bytes: usize,
    last_handshake_bytes: usize,
    last_frame_updates: usize,
    last_sample_count: usize,
    last_expired_count: usize,
}

struct ObserverHarness {
    runtime: RuntimeHarness,
    projection: Projection,
    stable_ids: Vec<StableEntityId>,
    connections: Vec<ObserverConnection>,
    scenario: Scenario,
    owner: Option<usize>,
    iteration: u64,
    tick: u64,
}

impl ObserverHarness {
    fn new(observer_count: usize, scenario: Scenario) -> Self {
        assert!(OBSERVER_COUNTS.contains(&observer_count));
        let compiled = load_incubator();
        let mut runtime =
            RuntimeHarness::new(ENTITY_COUNT, TriggerCase::Full100Pct, Budget::default());
        let stable_ids = {
            let world = runtime.app.world();
            runtime
                .all_entities
                .iter()
                .map(|&entity| {
                    *world
                        .get_entity(entity)
                        .expect("温控主体存在")
                        .get::<StableEntityId>()
                        .expect("温控主体带稳定 ID")
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(stable_ids.len(), ENTITY_COUNT);

        let dynamic = runtime.dynamic.clone();
        let mut projection =
            Projection::from_compiled(runtime.app.world_mut(), &compiled, &dynamic)
                .expect("从温控夹具创建真实投影器");
        let observers: Vec<ObserverId> = (0..observer_count)
            .map(|index| ObserverId::new(index as u64 + 1))
            .collect();
        let mut connections = Vec::with_capacity(observer_count);
        for &observer in &observers {
            let session = projection.connect(observer).expect("建立观察者会话");
            for &stable in &stable_ids {
                assert!(
                    projection.subscribe(observer, stable),
                    "观察者必须成功订阅温控主体"
                );
            }
            connections.push(ObserverConnection {
                observer,
                session,
                receiver: WireReceiver::new(observer, MAX_WIRE_BYTES),
                sampler: FieldSampler::new(FieldCatalog::empty()),
                last_sent_catalog: None,
                last_frame_bytes: 0,
                last_handshake_bytes: 0,
                last_frame_updates: 0,
                last_sample_count: 0,
                last_expired_count: 0,
            });
        }
        for &stable in &stable_ids {
            assert!(
                projection.set_owner(stable, Some(observers[0])),
                "初始所有者授权必须成功"
            );
        }

        let mut harness = Self {
            runtime,
            projection,
            stable_ids,
            connections,
            scenario,
            owner: Some(0),
            iteration: 0,
            tick: 0,
        };
        harness.publish_cycle();
        harness.assert_initialized();
        harness
    }

    /// 计时区外准备下一轮真实变化或所有权转移。
    fn prepare_iteration(&mut self) {
        self.iteration += 1;
        match self.scenario {
            Scenario::Sparse | Scenario::Full => {
                let alternating = self.iteration % 2 == 1;
                let current = if alternating {
                    INITIAL_CURRENT + STEP_MC
                } else {
                    INITIAL_CURRENT
                };
                let target = if alternating {
                    TARGET_MC + STEP_MC
                } else {
                    TARGET_MC
                };
                let dynamic = self.runtime.dynamic.clone();
                let world = self.runtime.app.world_mut();
                for (index, &entity) in self.runtime.all_entities.iter().enumerate() {
                    if !self.scenario.eligible(index) {
                        continue;
                    }
                    dynamic
                        .write_field(
                            world,
                            entity,
                            THERMAL,
                            THERMAL_CURRENT,
                            FieldValue::I32(current),
                        )
                        .expect("写入温控 current_mc");
                    dynamic
                        .write_field(
                            world,
                            entity,
                            THERMAL,
                            THERMAL_TARGET,
                            FieldValue::I32(target),
                        )
                        .expect("写入温控 target_mc");
                }
            }
            Scenario::Transfer => {
                let next_owner = if self.connections.len() == 1 {
                    if self.owner.is_some() {
                        None
                    } else {
                        Some(0)
                    }
                } else {
                    Some(match self.owner {
                        Some(index) => (index + 1) % self.connections.len(),
                        None => 0,
                    })
                };
                self.owner = next_owner;
                for &stable in &self.stable_ids {
                    let observer = next_owner.map(|index| self.connections[index].observer);
                    assert!(
                        self.projection.set_owner(stable, observer),
                        "所有权转移必须成功"
                    );
                }
            }
        }
    }

    fn expected_values(&self, index: usize) -> (i32, i32) {
        if self.scenario == Scenario::Transfer || !self.scenario.eligible(index) {
            return (INITIAL_CURRENT, TARGET_MC);
        }
        if self.iteration % 2 == 1 {
            (INITIAL_CURRENT + STEP_MC, TARGET_MC + STEP_MC)
        } else {
            (INITIAL_CURRENT, TARGET_MC)
        }
    }

    fn publish_cycle(&mut self) {
        self.tick += 1;
        let tick = self.tick;
        let Self {
            runtime,
            projection,
            connections,
            ..
        } = self;
        let world = runtime.app.world();
        for conn in connections.iter_mut() {
            publish_connection(projection, world, conn, tick);
        }
    }

    fn assert_initialized(&self) {
        for (index, conn) in self.connections.iter().enumerate() {
            assert_eq!(
                conn.receiver.state().entities().count(),
                self.stable_ids.len(),
                "初始同步后所有已订阅主体必须可见"
            );
            assert!(conn.receiver.catalog().is_some(), "初始同步必须建立目录");
            let expected_samples = if self.owner == Some(index) {
                self.stable_ids.len() * 2
            } else {
                self.stable_ids.len()
            };
            assert_eq!(conn.last_sample_count, expected_samples);
            assert_eq!(conn.last_expired_count, 0);
        }
        self.assert_cycle_completed();
    }

    /// 计时区外自检：本轮确有真实更新，且没有遗留未确认帧或未重组分片。
    fn assert_cycle_completed(&self) {
        assert!(
            self.connections
                .iter()
                .any(|conn| conn.last_frame_updates > 0),
            "迭代必须产生真实投影更新，禁止空跑"
        );
        for conn in &self.connections {
            assert_eq!(conn.receiver.pending_chunk_count(), 0, "不得遗留未重组分片");
            let status = self
                .projection
                .delivery_status(conn.observer)
                .expect("观察者已连接");
            assert_eq!(status.unacknowledged_frames, 0, "不得遗留未确认帧积压");
        }
    }

    /// 计时区外的完整等价/隐私预检，并保留本轮每连接编码字节供打印。
    fn verify_equivalence(&mut self) {
        let expected: Vec<(i32, i32)> = (0..self.stable_ids.len())
            .map(|index| self.expected_values(index))
            .collect();
        let current_owner = self.owner;
        let tick = self.tick;
        let Self {
            projection,
            connections,
            stable_ids,
            ..
        } = self;

        for (conn_index, conn) in connections.iter_mut().enumerate() {
            let is_owner = current_owner == Some(conn_index);
            let status = projection
                .delivery_status(conn.observer)
                .expect("验证观察者已连接");
            assert_eq!(status.unacknowledged_frames, 0);
            assert_eq!(conn.receiver.pending_chunk_count(), 0);
            assert_eq!(conn.receiver.state().session(), Some(conn.session));

            let catalog = conn.receiver.catalog().expect("接收端必须已握手目录");
            assert!(
                catalog
                    .fields
                    .iter()
                    .all(|field| field.component == "lab:thermal"),
                "目录只能包含授权视图组件"
            );
            assert_eq!(
                catalog
                    .fields
                    .iter()
                    .any(|field| field.field_id == THERMAL_TARGET),
                is_owner,
                "仅所有者目录可包含私有字段 target_mc"
            );
            assert!(
                catalog.fields.iter().all(|field| {
                    field.presentation.as_ref().is_none_or(|presentation| {
                        presentation.alias == "temperature_c"
                            || (is_owner && presentation.alias == "setpoint_c")
                    })
                }),
                "目录不得出现未授权展示字段"
            );

            let expected_per_entity = if is_owner { 2 } else { 1 };
            let expected_samples = stable_ids.len() * expected_per_entity;
            assert_eq!(conn.last_sample_count, expected_samples);
            assert_eq!(conn.last_expired_count, 0);

            for (index, &stable) in stable_ids.iter().enumerate() {
                let (current, target) = expected[index];
                let projected = conn
                    .receiver
                    .state()
                    .entity(stable)
                    .expect("已订阅实体必须在接收状态中");
                assert_eq!(projected.id, stable);
                assert_eq!(
                    projected.components.len(),
                    1,
                    "不得下发未授权 lab:heater 组件"
                );
                let component = &projected.components[0];
                assert_eq!(component.component, "lab:thermal");

                assert_eq!(component.replication.len(), expected_per_entity);
                let current_field = component
                    .replication
                    .iter()
                    .find(|field| field.name == "current_mc")
                    .expect("必须收到 current_mc");
                assert_eq!(current_field.field_id, THERMAL_CURRENT);
                assert_eq!(current_field.value, ProjectedValue::I32(current));
                let target_field = component
                    .replication
                    .iter()
                    .find(|field| field.name == "target_mc");
                if is_owner {
                    let target_field = target_field.expect("所有者必须收到 target_mc");
                    assert_eq!(target_field.field_id, THERMAL_TARGET);
                    assert_eq!(target_field.value, ProjectedValue::I32(target));
                } else {
                    assert!(target_field.is_none(), "非所有者不得收到私有 target_mc");
                }

                assert_eq!(component.presentation.len(), expected_per_entity);
                let temperature = component
                    .presentation
                    .iter()
                    .find(|field| field.alias == "temperature_c")
                    .expect("必须收到 temperature_c");
                assert_eq!(temperature.source_field_id, THERMAL_CURRENT);
                assert_eq!(temperature.sample, SampleMethod::Linear);
                assert_close(temperature.value, current as f32 * 0.001);
                let setpoint = component
                    .presentation
                    .iter()
                    .find(|field| field.alias == "setpoint_c");
                if is_owner {
                    let setpoint = setpoint.expect("所有者必须收到 setpoint_c");
                    assert_eq!(setpoint.source_field_id, THERMAL_TARGET);
                    assert_eq!(setpoint.sample, SampleMethod::Step);
                    assert_close(setpoint.value, target as f32 * 0.001);
                } else {
                    assert!(setpoint.is_none(), "非所有者不得收到私有 setpoint_c");
                }
            }

            let batch = conn
                .sampler
                .sample_at_state(conn.receiver.state(), tick as f64)
                .expect("验证授权表现采样");
            assert_eq!(batch.samples.len(), expected_samples);
            assert!(batch.expired.is_empty(), "预检周期不应出现过期样本");
            let setpoint_short =
                conn.sampler
                    .catalog()
                    .short_id("lab:thermal", THERMAL_TARGET, "setpoint_c");
            assert_eq!(setpoint_short.is_some(), is_owner);
            for sample in &batch.samples {
                let entry = conn
                    .sampler
                    .catalog()
                    .entry(sample.field)
                    .expect("采样字段必须在授权目录内");
                assert_eq!(entry.component, "lab:thermal");
                assert!(
                    entry.alias == "temperature_c" || (is_owner && entry.alias == "setpoint_c"),
                    "非所有者不得采样私有字段 {}",
                    entry.alias
                );
                let index = stable_ids
                    .iter()
                    .position(|id| *id == sample.entity)
                    .expect("采样实体必须在基准集合内");
                let (current, target) = expected[index];
                match entry.alias.as_str() {
                    "temperature_c" => assert_close(sample.value, current as f32 * 0.001),
                    "setpoint_c" => assert_close(sample.value, target as f32 * 0.001),
                    other => panic!("未知展示字段 {other}"),
                }
            }
        }
    }
}

fn publish_connection(
    projection: &mut Projection,
    world: &World,
    conn: &mut ObserverConnection,
    tick: u64,
) {
    let catalog = projection
        .refresh_public_catalog(conn.observer)
        .expect("刷新授权公共目录");
    conn.last_handshake_bytes = 0;
    if conn.last_sent_catalog.as_ref() != Some(&catalog) {
        let bytes = projection
            .encode_handshake(conn.observer, MAX_WIRE_BYTES)
            .expect("编码授权目录握手");
        conn.last_handshake_bytes = bytes.len();
        let received = conn
            .receiver
            .receive_chunked(&bytes)
            .expect("接收授权目录握手");
        assert!(matches!(received, WireChunkReceive::Handshake { .. }));
        let receiver_catalog = conn.receiver.catalog().expect("握手后必须存在公共目录");
        conn.sampler
            .apply_public_catalog(receiver_catalog)
            .expect("应用授权表现目录");
        conn.last_sent_catalog = Some(catalog);
    }

    let frame = projection
        .refresh_observer(world, conn.observer)
        .expect("刷新观察者投影");
    let chunks = projection
        .encode_frame_chunks(conn.observer, &frame, MAX_WIRE_BYTES)
        .expect("编码观察者投影帧");
    conn.last_frame_bytes = chunks.iter().map(Vec::len).sum();
    let mut applied = None;
    for bytes in &chunks {
        match conn
            .receiver
            .receive_chunked(bytes)
            .expect("接收观察者投影字节")
        {
            WireChunkReceive::ChunkPending { .. } => {}
            WireChunkReceive::Frame {
                session,
                sequence,
                updates,
                ..
            } => applied = Some((session, sequence, updates)),
            WireChunkReceive::Handshake { .. } => panic!("数据帧分片不得返回握手结果"),
        }
    }
    let (session, sequence, updates) = applied.expect("完整帧必须重组并应用");
    projection
        .acknowledge(conn.observer, session, sequence)
        .expect("确认已应用投影帧");
    conn.last_frame_updates = updates;

    conn.sampler
        .sample_tick(conn.receiver.state(), tick)
        .expect("采集固定步授权表现样本");
    let batch = conn
        .sampler
        .sample_at_state(conn.receiver.state(), tick as f64 + 0.5)
        .expect("按渲染时刻采样授权投影");
    conn.last_sample_count = batch.samples.len();
    conn.last_expired_count = batch.expired.len();
    black_box(batch.samples.len());
}

fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-4,
        "展示值 {actual} 应接近 {expected}"
    );
}

pub(crate) fn bench_observers(c: &mut Criterion) {
    for observer_count in OBSERVER_COUNTS {
        for scenario in Scenario::ALL {
            let mut harness = ObserverHarness::new(observer_count, scenario);

            // 计时区外预检一次真实变化/转权周期，不把验证成本计入采样。
            harness.prepare_iteration();
            harness.publish_cycle();
            harness.assert_cycle_completed();
            harness.verify_equivalence();

            let mut total_bytes = 0usize;
            for (index, conn) in harness.connections.iter().enumerate() {
                let encoded_bytes = conn.last_handshake_bytes + conn.last_frame_bytes;
                total_bytes += encoded_bytes;
                println!(
                    "observer_projection/observers{}/{}: connection={index} encoded_bytes={encoded_bytes} handshake_bytes={} frame_bytes={} updates={} samples={}",
                    observer_count,
                    scenario.label(),
                    conn.last_handshake_bytes,
                    conn.last_frame_bytes,
                    conn.last_frame_updates,
                    conn.last_sample_count,
                );
            }
            println!(
                "observer_projection/observers{}/{}: total_encoded_bytes={total_bytes}",
                observer_count,
                scenario.label(),
            );

            let mut group = c.benchmark_group(format!(
                "observer_projection/observers{}/{}",
                observer_count,
                scenario.label()
            ));
            group.bench_function("publish_frame", |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        harness.prepare_iteration();
                        let start = Instant::now();
                        harness.publish_cycle();
                        let elapsed = start.elapsed();
                        total += elapsed;
                        harness.assert_cycle_completed();
                    }
                    total
                });
            });
            group.finish();
        }
    }
}
