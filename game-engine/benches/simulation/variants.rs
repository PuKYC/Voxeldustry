//! M8 联合优化候选基准：动态布局（`FieldIdOrder` / `AlignedCompact`）× 求值融合
//! （规则独立 / 兼容规则二元组）。
//!
//! 仅用于参考测量，不启用任何默认优化，不修改运行时、预算或放行阈值：
//! - 布局由 [`DynamicWorld::enable_compact_layout`] 在首次绑定前显式选择；
//! - 融合由 [`install_with_fusion_policy`] 在安装期显式选择，默认仍为
//!   [`FusionPolicy::REFERENCE`]。
//!
//! 复用 `incubator` 夹具的 engine/lab 声明与视图，并以同一夹具组件在内存中编译
//! 两条同阶段（`engine:simulate`）的兼容规则：
//! - `lab:heat_up`：`enabled && current_mc < target_mc`；
//! - `lab:heat_down`：`enabled && target_mc < current_mc`。
//!
//! 二者查询、读取字段集合、周期（5 固定步）与动作相同，条件互斥，同一到期步
//! 最多一条规则写入 `current_mc`，满足融合候选的兼容条件且不会产生重复写冲突。
//! 基准把偶数下标主体的 `target_mc` 保持夹具默认高温（`lab:heat_up` 触发），奇数
//! 下标主体设为更低的 `target_mc`（`lab:heat_down` 触发），使两条兼容规则都真实
//! 写入且互斥。`lab:heater` 的 bool `enabled`（ID 1）与 i32 `step_mc`（ID 2）交错
//! 相邻，`FieldIdOrder` 与 `AlignedCompact` 会为二者产生不同的物理偏移，而逻辑值
//! 不变。
//!
//! 计时前对每个规模执行真实 `FixedUpdate` 逐步对照：四个组合（2 布局 × 2 融合）
//! 都必须与 `FieldIdOrder + 独立` 参考等价。1,000 主体逐步比较完整 [`capture`]
//! 逻辑快照（不超过 `MAX_ENTITIES` / `MAX_RULE_TIMERS`）；10,000 主体超过有界快照
//! 上限，不触发 `capture`，改为按稳定 ID 逐主体核对全部夹具字段、权威固定步时钟、
//! 固定步长、稳定 ID 发号器与真实规则到期计时状态。同时对两个观察者（所有者 /
//! 非所有者订阅者）刷新授权目录与投影，逐项比较可见字段、私有字段隐藏
//! （`target_mc` / `setpoint_c`）、投影帧内容与增量语义，确认布局与融合不改变
//! 可见性。10,000 主体投影使用覆盖冷热主体和首尾的确定性样本，样本更新数、
//! 分片数与目录/组件/字段计数均不超过公开线协议上限，不提高任何上限。
//!
//! # 指标与规模
//!
//! 覆盖 1,000 / 10,000 个稳定主体。每次迭代在计时区外把主体 `current_mc` 重置为
//! 夹具默认值，计时区内运行 5 个真实 `FixedUpdate` 固定步（一个完整 interval
//! 窗口），因此指标是“单个 5 步结算窗口的墙钟耗时”（Criterion time/iter）；
//! 除以 5 得到窗口平均步耗时，除以 5N 得到每主体步成本。每窗口固定完成
//! 2 条规则 × N 主体 × 5 步求值，并在到期步写入 N 条命令（`lab:heat_up` /
//! `lab:heat_down` 各处理一半主体）。默认测试预算即可容纳 10,000 主体
//! （命令 10,000 ≤ 65,536），不放宽预算。
//! Criterion 组限制采样与时长以保持 CI 可运行；输出仅为参考，不构成优化放行。

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use bevy::prelude::*;
use bevy::time::Fixed;
use criterion::Criterion;

use game_engine::definition::{
    CompiledSimulation, DeclarationFile, FieldId, FieldValue, HostAuthorization, RuleCapabilities,
    StableTypeId,
};
use game_engine::dynamic::{DynamicValue, DynamicWorld};
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::projection::{
    FrameKind, ObserverFrame, ObserverId, ProjectedEntityUpdate, ProjectedValue, Projection,
    PublicFieldCatalog, MAX_WIRE_CATALOG_FIELDS, MAX_WIRE_CHUNKED_FIELDS, MAX_WIRE_CHUNKED_UPDATES,
    MAX_WIRE_CHUNKS, MAX_WIRE_COMPONENTS, MAX_WIRE_FIELDS_PER_COMPONENT, MAX_WIRE_UPDATES,
};
use game_engine::sim::DEFAULT_FIXED_HZ;
use game_engine::simulation::runtime::{capture, install_with_fusion_policy, FusionPolicy};
use game_engine::simulation::{state, Budget};
use game_engine::snapshot::{MAX_ENTITIES, MAX_RULE_TIMERS};

use super::{
    runtime_current, ENGINE_IDENTITY, ENGINE_MANIFEST, EXPECTED_AFTER_DUE, HEATER, HEATER_ENABLED,
    INITIAL_CURRENT, INTERVAL_TICKS, LAB_COMPONENTS, LAB_PROTOTYPES, LAB_VIEWS, STEP_MC, TARGET_MC,
    THERMAL, THERMAL_CURRENT, WARMUP_TICKS, WINDOW_TICKS,
};

const HEAT_UP: &str = "lab:heat_up";
const HEAT_DOWN: &str = "lab:heat_down";
const THERMAL_TARGET: FieldId = FieldId::new(2);
const HEATER_STEP: FieldId = FieldId::new(2);
const TRACKED_FIELDS: [(StableTypeId, FieldId); 4] = [
    (THERMAL, THERMAL_CURRENT),
    (THERMAL, THERMAL_TARGET),
    (HEATER, HEATER_ENABLED),
    (HEATER, HEATER_STEP),
];
const SUBJECT_COUNTS: [usize; 2] = [1_000, 10_000];
/// 奇数下标主体的低温目标，确保 `lab:heat_down` 在到期步写入后仍保持触发条件。
const COOL_TARGET_MC: i32 = INITIAL_CURRENT - 2 * STEP_MC;
/// `lab:heat_down` 首次到期写入后的 `current_mc`（20000 - 250）。
const EXPECTED_COOLED: i32 = INITIAL_CURRENT - STEP_MC;

/// 复用 incubator 声明与视图，只把规则入口换成内存中的两条兼容规则。
const VARIANTS_MANIFEST: &str = r#"{
  "id": "lab",
  "version": 1,
  "engine_api": 4,
  "declarations": ["data/components.jsonc", "data/prototypes.jsonc"],
  "rules": ["rules/variants.jsonc"],
  "views": ["views/thermal.jsonc"]
}"#;

const VARIANTS_RULES: &str = r#"{
  "schema": 2,
  "definitions": [
    {
      "id": "lab:heat_up",
      "phase": "engine:simulate",
      "priority": 0,
      "query": { "all": ["lab:thermal", "lab:heater"] },
      "when": {
        "all": [
          { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
          {
            "op": "core:lt",
            "left": { "field": "lab:thermal.current_mc" },
            "right": { "field": "lab:thermal.target_mc" }
          }
        ]
      },
      "trigger": { "kind": "interval", "ticks": 5 },
      "actions": [
        {
          "op": "core:step_toward_i32",
          "write": "lab:thermal.current_mc",
          "target": { "field": "lab:thermal.target_mc" },
          "step": { "field": "lab:heater.step_mc" }
        }
      ]
    },
    {
      "id": "lab:heat_down",
      "phase": "engine:simulate",
      "priority": 0,
      "query": { "all": ["lab:thermal", "lab:heater"] },
      "when": {
        "all": [
          { "op": "core:eq", "left": { "field": "lab:heater.enabled" }, "right": true },
          {
            "op": "core:lt",
            "left": { "field": "lab:thermal.target_mc" },
            "right": { "field": "lab:thermal.current_mc" }
          }
        ]
      },
      "trigger": { "kind": "interval", "ticks": 5 },
      "actions": [
        {
          "op": "core:step_toward_i32",
          "write": "lab:thermal.current_mc",
          "target": { "field": "lab:thermal.target_mc" },
          "step": { "field": "lab:heater.step_mc" }
        }
      ]
    }
  ],
  "overrides": []
}"#;

fn load_variants_simulation() -> CompiledSimulation {
    let simulation = preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", VARIANTS_MANIFEST),
    ])
    .expect("variants 清单预检必须成功")
    .compile_simulation(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
            DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        ],
        &[DeclarationFile::new(
            "lab",
            "rules/variants.jsonc",
            VARIANTS_RULES,
        )],
        &[DeclarationFile::new(
            "lab",
            "views/thermal.jsonc",
            LAB_VIEWS,
        )],
        &HostAuthorization::with_stable_entity_id(),
        &RuleCapabilities::with_core_ops(),
    )
    .expect("variants 夹具必须通过唯一装配入口");

    let up = simulation.rules().rule(HEAT_UP).expect("编译 lab:heat_up");
    let down = simulation
        .rules()
        .rule(HEAT_DOWN)
        .expect("编译 lab:heat_down");
    assert_eq!(simulation.rules().len(), 2, "必须恰好编译两条兼容规则");
    assert_eq!(up.phase, down.phase, "两条规则必须处于同一阶段");
    assert_eq!(up.trigger, down.trigger, "两条规则必须使用同一触发计划");
    assert_eq!(up.query, down.query, "两条规则必须使用同一查询域");
    assert_eq!(up.priority, down.priority, "两条规则必须同优先级");
    assert_ne!(up.when, down.when, "两条兼容规则的条件必须真正不同");
    simulation
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutCase {
    FieldIdOrder,
    AlignedCompact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FusionCase {
    Independent,
    Fused,
}

impl FusionCase {
    fn policy(self) -> FusionPolicy {
        match self {
            Self::Independent => FusionPolicy::REFERENCE,
            Self::Fused => FusionPolicy::FUSED,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Variant {
    layout: LayoutCase,
    fusion: FusionCase,
}

impl Variant {
    const ALL: [Self; 4] = [
        Self {
            layout: LayoutCase::FieldIdOrder,
            fusion: FusionCase::Independent,
        },
        Self {
            layout: LayoutCase::FieldIdOrder,
            fusion: FusionCase::Fused,
        },
        Self {
            layout: LayoutCase::AlignedCompact,
            fusion: FusionCase::Independent,
        },
        Self {
            layout: LayoutCase::AlignedCompact,
            fusion: FusionCase::Fused,
        },
    ];

    fn label(self) -> &'static str {
        match (self.layout, self.fusion) {
            (LayoutCase::FieldIdOrder, FusionCase::Independent) => "field_id_order_independent",
            (LayoutCase::FieldIdOrder, FusionCase::Fused) => "field_id_order_fused",
            (LayoutCase::AlignedCompact, FusionCase::Independent) => "aligned_compact_independent",
            (LayoutCase::AlignedCompact, FusionCase::Fused) => "aligned_compact_fused",
        }
    }
}

struct VariantHarness {
    app: App,
    dynamic: DynamicWorld,
    all_entities: Vec<Entity>,
    stable_ids: Vec<StableEntityId>,
}

impl VariantHarness {
    fn new(n: usize, variant: Variant, simulation: CompiledSimulation) -> Self {
        assert!(n > 0, "基准主体数必须大于 0");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        if variant.layout == LayoutCase::AlignedCompact {
            DynamicWorld::enable_compact_layout(app.world_mut()).expect("显式启用紧凑动态布局");
        }
        let dynamic = install_with_fusion_policy(
            &mut app,
            simulation,
            Budget::default(),
            variant.fusion.policy(),
        )
        .expect("安装 variants 模拟运行时");
        app.finish();
        app.cleanup();

        let world = app.world_mut();
        world.init_resource::<StableIdAllocator>();
        world
            .resource_mut::<StableIdAllocator>()
            .restore(n as u64 + 1);
        let mut all_entities = Vec::with_capacity(n);
        let mut stable_ids = Vec::with_capacity(n);
        for index in 0..n {
            let stable = StableEntityId(index as u64 + 1);
            let entity = world.spawn(stable).id();
            assert!(
                dynamic
                    .add_component(world, entity, THERMAL)
                    .expect("添加动态 thermal 组件"),
                "新实体必须成功添加 thermal 组件"
            );
            assert!(
                dynamic
                    .add_component(world, entity, HEATER)
                    .expect("添加动态 heater 组件"),
                "新实体必须成功添加 heater 组件"
            );
            if index % 2 == 1 {
                dynamic
                    .write_field(
                        world,
                        entity,
                        THERMAL,
                        THERMAL_TARGET,
                        FieldValue::I32(COOL_TARGET_MC),
                    )
                    .expect("设置降温主体 target_mc");
            }
            all_entities.push(entity);
            stable_ids.push(stable);
        }

        Self {
            app,
            dynamic,
            all_entities,
            stable_ids,
        }
    }

    fn run_ticks(&mut self, ticks: usize) {
        for _ in 0..ticks {
            self.app.world_mut().run_schedule(FixedUpdate);
        }
    }

    fn tick(&self) -> u64 {
        state(self.app.world())
            .expect("已安装 SimulationState")
            .tick()
    }

    fn reset_current(&mut self) {
        let dynamic = self.dynamic.clone();
        let world = self.app.world_mut();
        for &entity in &self.all_entities {
            dynamic
                .write_field(
                    world,
                    entity,
                    THERMAL,
                    THERMAL_CURRENT,
                    FieldValue::I32(INITIAL_CURRENT),
                )
                .expect("重置主体 current_mc");
        }
    }

    fn current_of(&self, entity: Entity) -> i32 {
        runtime_current(&self.dynamic, self.app.world(), entity)
    }

    fn assert_healthy_state(&self) {
        let current = state(self.app.world()).expect("已安装 SimulationState");
        assert!(
            current.fault().is_none(),
            "运行时不得故障：{:?}",
            current.fault()
        );
        assert!(
            !current.paused(),
            "基准不得暂停运行时（暂停会冻结后续步并伪造收益）"
        );
    }

    fn assert_warmed(&self) {
        self.assert_healthy_state();
        assert_eq!(self.tick(), WARMUP_TICKS as u64);
        let hot = self.stable_ids[0].0;
        let cool = self.stable_ids[1].0;
        let due = WARMUP_TICKS as u64 + 1;
        let current = state(self.app.world()).expect("已安装 SimulationState");
        assert_eq!(
            current.dues().count(),
            self.stable_ids.len(),
            "每个主体应恰好有一条活动 interval 计时"
        );
        assert_eq!(
            current.due(hot, HEAT_UP),
            Some(due),
            "高温主体应由 lab:heat_up 安排首次到期"
        );
        assert_eq!(current.due(hot, HEAT_DOWN), None);
        assert_eq!(current.due(cool, HEAT_DOWN), Some(due));
        assert_eq!(current.due(cool, HEAT_UP), None);
        assert_eq!(self.current_of(self.all_entities[0]), INITIAL_CURRENT);
        assert_eq!(self.current_of(self.all_entities[1]), INITIAL_CURRENT);
    }

    fn assert_initial_window_due(&self) {
        self.assert_healthy_state();
        let tick = self.tick();
        assert_eq!(
            tick,
            WARMUP_TICKS as u64 + 1,
            "窗口首步必须正好是首次到期步"
        );
        let first = self.all_entities[0];
        let last = *self.all_entities.last().expect("至少存在一个主体");
        assert_eq!(self.current_of(first), EXPECTED_AFTER_DUE);
        assert_eq!(self.current_of(last), EXPECTED_COOLED);
        let next_due = tick + INTERVAL_TICKS;
        let hot = self.stable_ids[0].0;
        let cool = self.stable_ids[1].0;
        let current = state(self.app.world()).expect("已安装 SimulationState");
        assert_eq!(current.due(hot, HEAT_UP), Some(next_due));
        assert_eq!(current.due(hot, HEAT_DOWN), None);
        assert_eq!(current.due(cool, HEAT_DOWN), Some(next_due));
        assert_eq!(current.due(cool, HEAT_UP), None);
    }

    fn assert_window_completed(&self, tick_before: u64) {
        self.assert_healthy_state();
        assert_eq!(self.tick() - tick_before, INTERVAL_TICKS);
        let first = self.all_entities[0];
        let last = *self.all_entities.last().expect("至少存在一个主体");
        assert_eq!(self.current_of(first), EXPECTED_AFTER_DUE);
        assert_eq!(self.current_of(last), EXPECTED_COOLED);
        let tick = self.tick();
        let hot = self.stable_ids[0].0;
        let cool = self.stable_ids[1].0;
        let current = state(self.app.world()).expect("已安装 SimulationState");
        assert_eq!(current.due(hot, HEAT_UP), Some(tick + 1));
        assert_eq!(current.due(hot, HEAT_DOWN), None);
        assert_eq!(current.due(cool, HEAT_DOWN), Some(tick + 1));
        assert_eq!(current.due(cool, HEAT_UP), None);
    }
}

#[derive(Debug, PartialEq)]
struct VisibilitySnapshot {
    owner_catalog: PublicFieldCatalog,
    subscriber_catalog: PublicFieldCatalog,
    owner_frame: ObserverFrame,
    subscriber_frame: ObserverFrame,
}

struct VisibilityProbe {
    projection: Projection,
    owner: ObserverId,
    subscriber: ObserverId,
}

impl VisibilityProbe {
    fn new(
        world: &mut World,
        compiled: &CompiledSimulation,
        dynamic: &DynamicWorld,
        stable_ids: &[StableEntityId],
    ) -> Self {
        assert!(!stable_ids.is_empty(), "投影样本不能为空");
        assert!(
            stable_ids.len() <= MAX_WIRE_CHUNKED_UPDATES,
            "投影样本更新数 {} 超过分片上限 {}，不得提高上限",
            stable_ids.len(),
            MAX_WIRE_CHUNKED_UPDATES
        );
        assert!(
            stable_ids.len().div_ceil(MAX_WIRE_UPDATES) <= MAX_WIRE_CHUNKS,
            "投影样本分片数超限"
        );
        let mut projection = Projection::from_compiled(world, compiled, dynamic)
            .expect("从 variants 夹具创建真实投影器");
        let owner = ObserverId::new(1);
        let subscriber = ObserverId::new(2);
        projection.connect(owner).expect("连接所有者观察者");
        projection.connect(subscriber).expect("连接非所有者观察者");
        for &stable in stable_ids {
            assert!(projection.subscribe(owner, stable), "所有者订阅主体失败");
            assert!(
                projection.subscribe(subscriber, stable),
                "非所有者订阅主体失败"
            );
            assert!(
                projection.set_owner(stable, Some(owner)),
                "设置主体所有者失败"
            );
        }
        Self {
            projection,
            owner,
            subscriber,
        }
    }

    fn capture(&mut self, world: &World) -> VisibilitySnapshot {
        let owner_catalog = self
            .projection
            .refresh_public_catalog(self.owner)
            .expect("刷新所有者公共目录");
        let subscriber_catalog = self
            .projection
            .refresh_public_catalog(self.subscriber)
            .expect("刷新非所有者公共目录");
        let owner_frame = self
            .projection
            .refresh_observer(world, self.owner)
            .expect("刷新所有者投影帧");
        let subscriber_frame = self
            .projection
            .refresh_observer(world, self.subscriber)
            .expect("刷新非所有者投影帧");
        VisibilitySnapshot {
            owner_catalog,
            subscriber_catalog,
            owner_frame,
            subscriber_frame,
        }
    }
}

fn projection_sample(stable_ids: &[StableEntityId]) -> Vec<StableEntityId> {
    let sample = if stable_ids.len() <= MAX_WIRE_CHUNKED_UPDATES {
        stable_ids.to_vec()
    } else {
        // 10k 不能整批刷新为单个协议帧（2048 更新上限）；取覆盖首尾与冷热主体的
        // 确定性样本，仍保持在分片更新上限内，不提高任何上限。
        let target = (MAX_WIRE_UPDATES * 2).min(MAX_WIRE_CHUNKED_UPDATES);
        let last = stable_ids.len() - 1;
        let mut indices = BTreeSet::new();
        indices.insert(0);
        indices.insert(1);
        indices.insert(last);
        for slot in 0..target {
            indices.insert(slot * last / (target - 1));
        }
        indices.into_iter().map(|index| stable_ids[index]).collect()
    };
    assert!(!sample.is_empty(), "投影样本不能为空");
    assert!(
        sample.len() <= MAX_WIRE_CHUNKED_UPDATES,
        "投影样本更新数 {} 超过分片上限 {}",
        sample.len(),
        MAX_WIRE_CHUNKED_UPDATES
    );
    assert!(
        sample.len().div_ceil(MAX_WIRE_UPDATES) <= MAX_WIRE_CHUNKS,
        "投影样本分片数超过上限"
    );
    sample
}

fn expected_current_value(step: usize, hot: bool) -> i32 {
    if step == 0 {
        INITIAL_CURRENT
    } else if hot {
        EXPECTED_AFTER_DUE
    } else {
        EXPECTED_COOLED
    }
}

fn expected_field_value(
    type_id: StableTypeId,
    field_id: FieldId,
    stable: StableEntityId,
    step: usize,
) -> DynamicValue {
    let hot = stable.0 % 2 == 1;
    if type_id == THERMAL && field_id == THERMAL_CURRENT {
        DynamicValue::I32(expected_current_value(step, hot))
    } else if type_id == THERMAL && field_id == THERMAL_TARGET {
        DynamicValue::I32(if hot { TARGET_MC } else { COOL_TARGET_MC })
    } else if type_id == HEATER && field_id == HEATER_ENABLED {
        DynamicValue::Bool(true)
    } else if type_id == HEATER && field_id == HEATER_STEP {
        DynamicValue::I32(STEP_MC)
    } else {
        panic!("未跟踪字段 ({type_id:?}, {field_id:?})")
    }
}

fn assert_visibility_semantics(snapshot: &VisibilitySnapshot, projected_n: usize, step: usize) {
    let owner_has_target = snapshot
        .owner_catalog
        .fields
        .iter()
        .any(|field| field.component == "lab:thermal" && field.field_id == THERMAL_TARGET);
    let subscriber_has_target = snapshot
        .subscriber_catalog
        .fields
        .iter()
        .any(|field| field.component == "lab:thermal" && field.field_id == THERMAL_TARGET);
    assert!(owner_has_target, "所有者目录必须包含私有 target_mc");
    assert!(!subscriber_has_target, "非所有者目录不得包含私有 target_mc");
    assert!(
        snapshot.owner_catalog.fields.iter().any(|field| {
            field.component == "lab:thermal"
                && field.field_id == THERMAL_TARGET
                && field
                    .presentation
                    .as_ref()
                    .is_some_and(|presentation| presentation.alias == "setpoint_c")
        }),
        "所有者目录必须包含 setpoint_c"
    );
    assert!(
        snapshot.subscriber_catalog.fields.iter().all(|field| {
            field
                .presentation
                .as_ref()
                .is_none_or(|presentation| presentation.alias != "setpoint_c")
        }),
        "非所有者目录不得包含 setpoint_c"
    );
    assert!(
        snapshot.owner_catalog.fields.len() <= MAX_WIRE_CATALOG_FIELDS,
        "所有者公共目录字段数不得超过协议上限"
    );
    assert!(
        snapshot.subscriber_catalog.fields.len() <= MAX_WIRE_CATALOG_FIELDS,
        "非所有者公共目录字段数不得超过协议上限"
    );

    let expected_sequence = step as u64 + 1;
    assert_eq!(
        snapshot.owner_frame.kind,
        FrameKind::Incremental,
        "普通刷新必须使用增量帧语义"
    );
    assert_eq!(
        snapshot.subscriber_frame.kind,
        FrameKind::Incremental,
        "普通刷新必须使用增量帧语义"
    );
    assert_eq!(snapshot.owner_frame.sequence.get(), expected_sequence);
    assert_eq!(snapshot.subscriber_frame.sequence.get(), expected_sequence);

    // step 0：初始基线；step 1：窗口首个到期步所有主体 current_mc 变化；
    // step 2..5：没有公开字段变化，增量帧必须为空。
    let expected_updates = if step <= 1 { projected_n } else { 0 };
    assert_eq!(
        snapshot.owner_frame.updates.len(),
        expected_updates,
        "Projection 增量语义与窗口首次到期更新数不符"
    );
    assert_eq!(
        snapshot.subscriber_frame.updates.len(),
        expected_updates,
        "Projection 增量语义与窗口首次到期更新数不符"
    );
    assert!(snapshot.owner_frame.updates.len() <= MAX_WIRE_CHUNKED_UPDATES);
    assert!(snapshot.subscriber_frame.updates.len() <= MAX_WIRE_CHUNKED_UPDATES);
    let frame_fields = |frame: &ObserverFrame| {
        frame
            .updates
            .iter()
            .map(|update| match update {
                ProjectedEntityUpdate::Full(entity) => entity
                    .components
                    .iter()
                    .map(|component| component.replication.len() + component.presentation.len())
                    .sum::<usize>(),
                ProjectedEntityUpdate::Removed(_) => 0,
            })
            .sum::<usize>()
    };
    assert!(
        frame_fields(&snapshot.owner_frame) <= MAX_WIRE_CHUNKED_FIELDS,
        "所有者投影帧字段总数不得超过协议上限"
    );
    assert!(
        frame_fields(&snapshot.subscriber_frame) <= MAX_WIRE_CHUNKED_FIELDS,
        "非所有者投影帧字段总数不得超过协议上限"
    );

    for update in &snapshot.owner_frame.updates {
        let ProjectedEntityUpdate::Full(entity) = update else {
            panic!("预检期间不应出现实体移除更新");
        };
        assert!(entity.components.len() <= MAX_WIRE_COMPONENTS);
        assert_eq!(entity.components.len(), 1, "不得下发未授权组件");
        let component = &entity.components[0];
        assert_eq!(component.component, "lab:thermal");
        assert!(component.replication.len() <= MAX_WIRE_FIELDS_PER_COMPONENT);
        assert!(component.presentation.len() <= MAX_WIRE_FIELDS_PER_COMPONENT);
        assert_eq!(component.replication.len(), 2);
        assert_eq!(component.presentation.len(), 2);
        let hot = entity.id.0 % 2 == 1;
        let current = component
            .replication
            .iter()
            .find(|field| field.name == "current_mc")
            .expect("所有者必须看到 current_mc");
        assert_eq!(
            current.value,
            ProjectedValue::I32(expected_current_value(step, hot))
        );
        let target = component
            .replication
            .iter()
            .find(|field| field.name == "target_mc")
            .expect("所有者必须看到 target_mc");
        assert_eq!(
            target.value,
            ProjectedValue::I32(if hot { TARGET_MC } else { COOL_TARGET_MC })
        );
        assert!(component
            .presentation
            .iter()
            .any(|field| field.alias == "temperature_c"));
        assert!(component
            .presentation
            .iter()
            .any(|field| field.alias == "setpoint_c"));
    }
    for update in &snapshot.subscriber_frame.updates {
        let ProjectedEntityUpdate::Full(entity) = update else {
            panic!("预检期间不应出现实体移除更新");
        };
        assert!(entity.components.len() <= MAX_WIRE_COMPONENTS);
        assert_eq!(entity.components.len(), 1, "不得下发未授权组件");
        let component = &entity.components[0];
        assert_eq!(component.component, "lab:thermal");
        assert!(component.replication.len() <= MAX_WIRE_FIELDS_PER_COMPONENT);
        assert!(component.presentation.len() <= MAX_WIRE_FIELDS_PER_COMPONENT);
        assert_eq!(component.replication.len(), 1);
        assert_eq!(component.presentation.len(), 1);
        let hot = entity.id.0 % 2 == 1;
        let current = component
            .replication
            .iter()
            .find(|field| field.name == "current_mc")
            .expect("非所有者必须看到 current_mc");
        assert_eq!(
            current.value,
            ProjectedValue::I32(expected_current_value(step, hot))
        );
        assert!(component
            .replication
            .iter()
            .all(|field| field.name != "target_mc"));
        assert!(component
            .presentation
            .iter()
            .all(|field| field.alias == "temperature_c"));
    }
}

fn assert_logical_equivalence(harnesses: &[VariantHarness; 4], n: usize, step: usize) {
    let reference_world = harnesses[0].app.world();
    let reference_state = state(reference_world).expect("已安装 SimulationState");
    let reference_tick = reference_state.tick();
    assert_eq!(
        reference_tick,
        WARMUP_TICKS as u64 + step as u64,
        "权威时钟步数不符"
    );
    let reference_timestep = reference_world.resource::<Time<Fixed>>().timestep();
    assert_eq!(
        reference_timestep,
        Time::<Fixed>::from_hz(f64::from(DEFAULT_FIXED_HZ)).timestep(),
        "固定步时钟必须保持默认频率"
    );
    let reference_next_id = reference_world.resource::<StableIdAllocator>().next_id();
    assert_eq!(
        reference_next_id,
        n as u64 + 1,
        "稳定 ID 发号器必须与预置主体数一致"
    );
    let reference_dues: Vec<(u64, String, u64)> = reference_state
        .dues()
        .map(|(stable, rule, due)| (stable, rule.to_string(), due))
        .collect();
    let expected_due = if step == 0 {
        WARMUP_TICKS as u64 + 1
    } else {
        WARMUP_TICKS as u64 + 1 + INTERVAL_TICKS
    };
    let expected_dues: Vec<(u64, String, u64)> = (1..=n as u64)
        .map(|stable| {
            let rule = if stable % 2 == 1 { HEAT_UP } else { HEAT_DOWN };
            (stable, rule.to_string(), expected_due)
        })
        .collect();
    assert_eq!(
        reference_dues, expected_dues,
        "10k 预检应逐主体核对真实计时状态"
    );

    for index in 1..harnesses.len() {
        let candidate = &harnesses[index];
        let world = candidate.app.world();
        let candidate_state = state(world).expect("已安装 SimulationState");
        assert_eq!(
            candidate_state.tick(),
            reference_tick,
            "第 {step} 步 {} 权威时钟与参考不同",
            Variant::ALL[index].label()
        );
        assert_eq!(
            world.resource::<Time<Fixed>>().timestep(),
            reference_timestep,
            "第 {step} 步 {} 固定步长与参考不同",
            Variant::ALL[index].label()
        );
        assert_eq!(
            world.resource::<StableIdAllocator>().next_id(),
            reference_next_id,
            "第 {step} 步 {} 稳定 ID 发号器与参考不同",
            Variant::ALL[index].label()
        );
        let candidate_dues: Vec<(u64, String, u64)> = candidate_state
            .dues()
            .map(|(stable, rule, due)| (stable, rule.to_string(), due))
            .collect();
        assert_eq!(
            candidate_dues,
            reference_dues,
            "第 {step} 步 {} 规则计时状态与参考不同",
            Variant::ALL[index].label()
        );

        for (slot, &stable) in harnesses[0].stable_ids.iter().enumerate() {
            assert_eq!(
                candidate.stable_ids[slot], stable,
                "候选稳定 ID 顺序必须与参考一致"
            );
            let reference_entity = harnesses[0].all_entities[slot];
            let candidate_entity = candidate.all_entities[slot];
            for &(type_id, field_id) in &TRACKED_FIELDS {
                let reference_value = harnesses[0]
                    .dynamic
                    .read_field(reference_world, reference_entity, type_id, field_id)
                    .expect("读取参考主体字段");
                let candidate_value = candidate
                    .dynamic
                    .read_field(world, candidate_entity, type_id, field_id)
                    .expect("读取候选主体字段");
                assert_eq!(
                    candidate_value,
                    reference_value,
                    "第 {step} 步 {} 稳定主体 {} 字段 ({type_id:?}, {field_id:?}) 与参考不同",
                    Variant::ALL[index].label(),
                    stable.0
                );
                assert_eq!(
                    reference_value,
                    expected_field_value(type_id, field_id, stable, step),
                    "第 {step} 步稳定主体 {} 字段 ({type_id:?}, {field_id:?}) 期望值不符",
                    stable.0
                );
            }
        }
    }
}

fn compare_step(
    harnesses: &mut [VariantHarness; 4],
    probes: &mut [VisibilityProbe],
    n: usize,
    projected_n: usize,
    step: usize,
    use_full_snapshot: bool,
) {
    if use_full_snapshot {
        let reference_snapshot = capture(harnesses[0].app.world()).expect("捕获参考逻辑快照");
        for (index, harness) in harnesses.iter().enumerate().skip(1) {
            let snapshot = capture(harness.app.world()).expect("捕获候选逻辑快照");
            assert_eq!(
                snapshot,
                reference_snapshot,
                "第 {step} 步 {} 逻辑快照必须与参考相同",
                Variant::ALL[index].label()
            );
        }
    } else {
        // 超过 MAX_ENTITIES / MAX_RULE_TIMERS 的规模不调用有界 capture。
        assert_logical_equivalence(&*harnesses, n, step);
    }

    let reference_visibility = probes[0].capture(harnesses[0].app.world());
    assert_visibility_semantics(&reference_visibility, projected_n, step);
    for index in 1..harnesses.len() {
        let visibility = probes[index].capture(harnesses[index].app.world());
        assert_visibility_semantics(&visibility, projected_n, step);
        assert_eq!(
            visibility,
            reference_visibility,
            "第 {step} 步 {} 可见性必须与参考相同",
            Variant::ALL[index].label()
        );
    }
}

fn verify_equivalence(
    harnesses: &mut [VariantHarness; 4],
    compiled: &CompiledSimulation,
    n: usize,
) {
    let use_full_snapshot = n <= MAX_ENTITIES.min(MAX_RULE_TIMERS);
    assert!(
        (n == 1_000) == use_full_snapshot,
        "1k 必须走逐步完整快照，10k 不得调用有界 capture"
    );
    let projection_ids = projection_sample(&harnesses[0].stable_ids);
    println!(
        "variants_precheck/n{n}: full_snapshot={use_full_snapshot} projection_sample={} wire_chunked_update_limit={MAX_WIRE_CHUNKED_UPDATES}",
        projection_ids.len(),
    );
    let mut probes = Vec::with_capacity(harnesses.len());
    for harness in harnesses.iter_mut() {
        let VariantHarness { app, dynamic, .. } = harness;
        probes.push(VisibilityProbe::new(
            app.world_mut(),
            compiled,
            &*dynamic,
            projection_ids.as_slice(),
        ));
    }

    // 预热完成后的状态，以及随后的一个完整 5 步窗口（含首次到期写入）。
    compare_step(
        harnesses,
        &mut probes,
        n,
        projection_ids.len(),
        0,
        use_full_snapshot,
    );
    for step in 1..=WINDOW_TICKS {
        for harness in harnesses.iter_mut() {
            harness.run_ticks(1);
        }
        if step == 1 {
            for harness in harnesses.iter() {
                harness.assert_initial_window_due();
            }
        }
        compare_step(
            harnesses,
            &mut probes,
            n,
            projection_ids.len(),
            step,
            use_full_snapshot,
        );
    }
    for harness in harnesses.iter() {
        harness.assert_window_completed(WARMUP_TICKS as u64);
    }
}

pub(crate) fn bench_variants(c: &mut Criterion) {
    let simulation = load_variants_simulation();
    for n in SUBJECT_COUNTS {
        let mut harnesses =
            Variant::ALL.map(|variant| VariantHarness::new(n, variant, simulation.clone()));
        for harness in harnesses.iter_mut() {
            harness.run_ticks(WARMUP_TICKS);
            harness.assert_warmed();
        }

        // 计时区外先完成逐步逻辑快照与可见性等价预检。
        verify_equivalence(&mut harnesses, &simulation, n);
        println!(
            "variants_metadata/n{n}: subjects={n} window_ticks={WINDOW_TICKS} rules=2 rule_subject_evaluations={} due_writes={n} (heat_up={} heat_down={})",
            n * 2 * WINDOW_TICKS,
            n / 2,
            n / 2,
        );

        let mut group = c.benchmark_group(format!("variants/n{n}"));
        group
            .sample_size(20)
            .warm_up_time(Duration::from_millis(500))
            .measurement_time(Duration::from_secs(2));

        for (index, variant) in Variant::ALL.iter().enumerate() {
            let harness = &mut harnesses[index];
            group.bench_function(variant.label(), |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        harness.reset_current();
                        harness.assert_healthy_state();
                        let tick_before = harness.tick();
                        let start = Instant::now();
                        harness.run_ticks(WINDOW_TICKS);
                        let elapsed = start.elapsed();
                        total += elapsed;
                        harness.assert_window_completed(tick_before);
                    }
                    total
                });
            });
        }
        group.finish();
    }
}
