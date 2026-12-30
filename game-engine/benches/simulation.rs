//! M8 规则结算与逻辑快照基准（Criterion 墙钟参考基线，不预设加速比）。
//!
//! 运行：
//!   cargo bench -p game-engine --bench simulation
//!
//! # 规则结算
//!
//! 真实加载 `tests/fixtures/incubator` 的 API4 夹具并调用
//! [`game_engine::simulation::install`] 安装 `FixedUpdate` 规则，而不是在 bench 内
//! 重写一份通用求值器。夹具中的 `lab:heat` 规则在 `engine:simulate` 阶段运行：
//! - 查询带 `lab:thermal` 与 `lab:heater` 的全部稳定主体；
//! - 条件为 `heater.enabled == true && thermal.current_mc < thermal.target_mc`；
//! - `interval` 触发周期为 5 个固定步，到期时执行一次 `step_toward_i32`，
//!   将 `current_mc` 向 `target_mc` 推进 `step_mc`。
//!
//! 测试规模为 1,000 / 10,000 / 100,000 个稳定主体（每个主体都有 `StableEntityId`
//! 和两个动态组件）。两种触发情形：
//! - `low_1pct`：按主体下标 `index % 100 == 0` 均匀选取约 1% 的主体把
//!   `heater.enabled` 保持为 `true`，其余 99% 为 `false`。所有主体仍参与每 tick
//!   的观察 / 查询 / 求值，只有 1% 在到期步真正写入。
//! - `full_100pct`：全部主体 `enabled = true`，到期步全部写入。
//!
//! 每个基准迭代固定运行 5 个固定步（一个完整 interval 窗口）：预热 5 步把首次到期
//! 安排在 tick 6，此后每个包含 5 步的窗口恰好有一次到期写入。为避免连续推进后
//! `current_mc` 到达目标、条件永久为假导致在“状态耗尽后的空跑”上测出偏小耗时，
//! 每个迭代开始时在计时区外把可触发主体的 `current_mc` 重置回夹具默认 20000。
//! 这样每个窗口都有相同的有效工作量（到期步写 `N/100` 或 `N` 个主体，其余固定步
//! 仍完整扫描全部主体）。初始世界构造、实体生成、预热、每迭代重置、结果自检都在
//! `iter_custom` 的计时区外完成，不计入采样时间。
//!
//! 对照组 `runtime_generic` 通过显式 `EvalPolicy::REFERENCE` 走真实安装的通用
//! 规则运行时；`runtime_precompiled` 通过显式
//! `EvalPolicy::PRECOMPILED_STEP_TOWARD` 安装预编译固定字段槽位与通用
//! `step_toward_i32` 模板候选（默认关闭，策略在安装时冻结）；`runtime_jit` 仅在
//! 支持平台且启用 `jit` feature 时通过显式 `EvalPolicy::AUTO` 安装，并断言
//! `jit_rule_count > 0`；`handwritten_native` 是独立的 Bevy 原生组件系统，使用
//! 同样的条件、5 tick 周期、`step_toward_i32` 夹紧语义与相同的主体规模，代表同一
//! 算子的手写路径。各路径在每个场景开始前先做一次全量逐主体等价性检查（同 tick、
//! 同温度、同下次到期）；每次计时窗口后还会检查运行时未故障、未暂停、tick 恰好
//! 推进 5 步且样本字段确实从 20000 变为 20250。
//!
//! # 预算与暂停
//!
//! 正式默认预算不被修改：`DEFAULT_MAX_COMMANDS = 65_536` 会阻止 10 万主体同时
//! 触发，因此吞吐量基准单独使用记录在案的统一测试预算：
//! `Budget::new(DEFAULT_MAX_SUBJECTS, DEFAULT_MAX_EVALUATIONS, BENCH_MAX_COMMANDS)`，
//! 其中 `BENCH_MAX_COMMANDS = 131_072` 仅用于 bench 内 10 万全量写回的吞吐量测量。
//! 基准从不调用 `pause`；每次窗口后断言无 `RuntimeFault` 且 `!paused()`，避免
//! 预算故障或暂停冻结让后续窗口变成空跑而伪造收益。
//!
//! # 快照采集与编码
//!
//! 另以 1 / 64 / 512 / 4096 个 incubator 主体分别计时：
//! - `capture`：从已安装运行时捕获完整 `GlobalSnapshot`（主体、持久动态组件、
//!   稳定 ID 发号器、规则计时与定义身份）；
//! - `encode`：对预热捕获出的同一快照做有界小端编码。
//!
//! 4096 是 [`MAX_ENTITIES`] 上限；先运行 1 个固定步，使每个主体各带一条
//! `lab:heat` 计时（4096 也正好触及 `MAX_RULE_TIMERS` 上限）。正式默认预算足够
//! 这一步。每个规模在计时前校验编码字节数不超过 [`MAX_ENCODED_BYTES`]（1 MiB）
//! 并做一次解码往返检查；实际字节数只在运行时打印，不在注释中写死测量值。

#[path = "simulation/observers.rs"]
mod observers;
#[path = "simulation/variants.rs"]
mod variants;

use std::time::{Duration, Instant};

use bevy::prelude::*;
use bevy::time::Fixed;
use criterion::{black_box, criterion_group, criterion_main, Criterion};

use game_engine::definition::{
    CompiledSimulation, DeclarationFile, FieldId, FieldValue, HostAuthorization, RuleCapabilities,
    StableTypeId,
};
use game_engine::dynamic::{DynamicValue, DynamicWorld};
use game_engine::identity::{StableEntityId, StableIdAllocator};
use game_engine::modding::{preflight_api4, ManifestInput};
use game_engine::simulation::runtime::capture;
use game_engine::simulation::{
    install, install_with_eval_policy, state, Budget, EvalPolicy, DEFAULT_MAX_COMMANDS,
    DEFAULT_MAX_EVALUATIONS, DEFAULT_MAX_SUBJECTS,
};
use game_engine::snapshot::{GlobalSnapshot, MAX_ENCODED_BYTES, MAX_ENTITIES};

const ENGINE_MANIFEST: &str = include_str!("../tests/fixtures/incubator/engine/mod.json");
const ENGINE_IDENTITY: &str =
    include_str!("../tests/fixtures/incubator/engine/data/identity.jsonc");
const LAB_MANIFEST: &str = include_str!("../tests/fixtures/incubator/lab/mod.json");
const LAB_COMPONENTS: &str = include_str!("../tests/fixtures/incubator/lab/data/components.jsonc");
const LAB_PROTOTYPES: &str = include_str!("../tests/fixtures/incubator/lab/data/prototypes.jsonc");
const LAB_RULES: &str = include_str!("../tests/fixtures/incubator/lab/rules/heat.jsonc");
const LAB_VIEWS: &str = include_str!("../tests/fixtures/incubator/lab/views/thermal.jsonc");

const THERMAL: StableTypeId = StableTypeId::new(7001);
const HEATER: StableTypeId = StableTypeId::new(7002);
const THERMAL_CURRENT: FieldId = FieldId::new(1);
const HEATER_ENABLED: FieldId = FieldId::new(1);
const HEAT_RULE: &str = "lab:heat";

/// `lab:heat` 的 interval 周期（固定步数）。
const INTERVAL_TICKS: u64 = 5;
/// 一个测量窗口包含的固定步数：正好覆盖一次到期写入。
const WINDOW_TICKS: usize = INTERVAL_TICKS as usize;
/// 预热步数：从 tick 0 经过 5 步后，规则计时器到期步为 6。
const WARMUP_TICKS: usize = INTERVAL_TICKS as usize;

/// 夹具 `lab:thermal.current_mc` 默认值。
const INITIAL_CURRENT: i32 = 20_000;
/// 夹具 `lab:thermal.target_mc` 默认值。
const TARGET_MC: i32 = 20_500;
/// 夹具 `lab:heater.step_mc` 默认值。
const STEP_MC: i32 = 250;
/// 一次到期写入后 `current_mc` 的期望值（20000 + 250，未到目标）。
const EXPECTED_AFTER_DUE: i32 = INITIAL_CURRENT + STEP_MC;

/// 吞吐量测试的统一显式命令预算。
///
/// 高于正式 `DEFAULT_MAX_COMMANDS = 65_536`，否则 10 万主体全量触发会被预算拒绝；
/// 正式默认预算和默认执行路径均不修改。
const BENCH_MAX_COMMANDS: usize = 131_072;

fn bench_budget() -> Budget {
    const { assert!(BENCH_MAX_COMMANDS > DEFAULT_MAX_COMMANDS) };
    Budget::new(
        DEFAULT_MAX_SUBJECTS,
        DEFAULT_MAX_EVALUATIONS,
        BENCH_MAX_COMMANDS,
    )
}

fn load_incubator() -> CompiledSimulation {
    preflight_api4(&[
        ManifestInput::trusted_engine("engine/mod.json", ENGINE_MANIFEST),
        ManifestInput::new("lab/mod.json", LAB_MANIFEST),
    ])
    .expect("incubator 清单预检必须成功")
    .compile_simulation(
        &[
            DeclarationFile::new("engine", "data/identity.jsonc", ENGINE_IDENTITY),
            DeclarationFile::new("lab", "data/components.jsonc", LAB_COMPONENTS),
            DeclarationFile::new("lab", "data/prototypes.jsonc", LAB_PROTOTYPES),
        ],
        &[DeclarationFile::new("lab", "rules/heat.jsonc", LAB_RULES)],
        &[DeclarationFile::new(
            "lab",
            "views/thermal.jsonc",
            LAB_VIEWS,
        )],
        &HostAuthorization::with_stable_entity_id(),
        &RuleCapabilities::with_core_ops(),
    )
    .expect("incubator 夹具必须通过唯一装配入口")
}

#[derive(Clone, Copy, Debug)]
enum TriggerCase {
    Low1Pct,
    Full100Pct,
}

impl TriggerCase {
    fn label(self) -> &'static str {
        match self {
            Self::Low1Pct => "low_1pct",
            Self::Full100Pct => "full_100pct",
        }
    }

    /// 确定性选择可触发主体；下标 0 在两种情形下都可触发。
    fn eligible(self, index: usize) -> bool {
        match self {
            Self::Low1Pct => index.is_multiple_of(100),
            Self::Full100Pct => true,
        }
    }
}

fn runtime_current(dynamic: &DynamicWorld, world: &World, entity: Entity) -> i32 {
    match dynamic
        .read_field(world, entity, THERMAL, THERMAL_CURRENT)
        .expect("读取动态 thermal.current_mc")
    {
        DynamicValue::I32(value) => value,
        other => panic!("thermal.current_mc 应为 i32，实际为 {other:?}"),
    }
}

struct RuntimeHarness {
    app: App,
    dynamic: DynamicWorld,
    all_entities: Vec<Entity>,
    eligible_entities: Vec<Entity>,
    enabled_sample: Entity,
    disabled_sample: Option<Entity>,
}

impl RuntimeHarness {
    fn new(n: usize, case: TriggerCase, budget: Budget) -> Self {
        Self::new_with_policy(n, case, budget, None)
    }

    fn new_with_policy(
        n: usize,
        case: TriggerCase,
        budget: Budget,
        policy: Option<EvalPolicy>,
    ) -> Self {
        assert!(n > 0, "基准主体数必须大于 0");
        let simulation = load_incubator();
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = match policy {
            Some(policy) => install_with_eval_policy(&mut app, simulation, budget, policy)
                .expect("安装指定策略模拟运行时"),
            None => install(&mut app, simulation, budget).expect("安装真实模拟运行时"),
        };
        app.finish();
        app.cleanup();

        let world = app.world_mut();
        world.init_resource::<StableIdAllocator>();
        world
            .resource_mut::<StableIdAllocator>()
            .restore(n as u64 + 1);

        let mut all_entities = Vec::with_capacity(n);
        let mut eligible_entities = Vec::with_capacity(n);
        let mut enabled_sample = None;
        let mut disabled_sample = None;
        for index in 0..n {
            let entity = world.spawn(StableEntityId(index as u64 + 1)).id();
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
            if case.eligible(index) {
                enabled_sample.get_or_insert(entity);
                eligible_entities.push(entity);
            } else {
                dynamic
                    .write_field(
                        world,
                        entity,
                        HEATER,
                        HEATER_ENABLED,
                        FieldValue::Bool(false),
                    )
                    .expect("关闭低比例情形下不可触发主体的 heater");
                disabled_sample.get_or_insert(entity);
            }
            all_entities.push(entity);
        }

        Self {
            app,
            dynamic,
            all_entities,
            eligible_entities,
            enabled_sample: enabled_sample.expect("至少有一个可触发主体"),
            disabled_sample,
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

    fn due_of(&self, entity: Entity) -> Option<u64> {
        let stable = self
            .app
            .world()
            .get_entity(entity)
            .expect("样本实体存在")
            .get::<StableEntityId>()
            .copied()
            .expect("样本带 StableEntityId");
        state(self.app.world())
            .expect("已安装 SimulationState")
            .due(stable.0, HEAT_RULE)
    }

    fn current_of(&self, entity: Entity) -> i32 {
        runtime_current(&self.dynamic, self.app.world(), entity)
    }

    /// 计时区外的重置：恢复当前温度，使下一个到期步仍有真实写入。
    fn reset_current(&mut self) {
        let dynamic = self.dynamic.clone();
        let world = self.app.world_mut();
        for &entity in &self.eligible_entities {
            dynamic
                .write_field(
                    world,
                    entity,
                    THERMAL,
                    THERMAL_CURRENT,
                    FieldValue::I32(INITIAL_CURRENT),
                )
                .expect("重置可触发主体 current_mc");
        }
    }

    fn assert_healthy_state(&self) {
        let current = state(self.app.world()).expect("已安装 SimulationState");
        assert!(
            current.fault().is_none(),
            "运行时不得故障（故障会冻结后续步并伪造收益）：{:?}",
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
        assert_eq!(
            self.due_of(self.enabled_sample),
            Some(WARMUP_TICKS as u64 + 1)
        );
        if let Some(entity) = self.disabled_sample {
            assert_eq!(self.due_of(entity), None);
        }
        assert_eq!(self.current_of(self.enabled_sample), INITIAL_CURRENT);
        if let Some(entity) = self.disabled_sample {
            assert_eq!(self.current_of(entity), INITIAL_CURRENT);
        }
    }

    /// 计时区外的窗口后自检：确认发生了到期写入且没有用故障/暂停跳过工作。
    fn assert_window_completed(&self, expected_enabled: i32) {
        self.assert_healthy_state();
        assert_eq!(self.current_of(self.enabled_sample), expected_enabled);
        if let Some(entity) = self.disabled_sample {
            assert_eq!(self.current_of(entity), INITIAL_CURRENT);
        }
    }
}

#[derive(Component)]
struct HandwrittenThermal {
    current_mc: i32,
    target_mc: i32,
}

#[derive(Component)]
struct HandwrittenHeater {
    enabled: bool,
    step_mc: i32,
}

#[derive(Component)]
struct HandwrittenHeatTimer {
    due: Option<u64>,
}

#[derive(Resource, Default)]
struct HandwrittenTick(u64);

fn step_toward_i32(current: i32, target: i32, step: i32) -> i32 {
    let current = i64::from(current);
    let target = i64::from(target);
    let step = i64::from(step);
    let next = if current < target {
        (current + step).min(target)
    } else if current > target {
        (current - step).max(target)
    } else {
        current
    };
    i32::try_from(next).expect("夹具数值保持在 i32 范围内")
}

fn handwritten_heat_system(
    mut tick: ResMut<HandwrittenTick>,
    mut subjects: Query<(
        &mut HandwrittenThermal,
        &HandwrittenHeater,
        &mut HandwrittenHeatTimer,
    )>,
) {
    tick.0 = tick.0.checked_add(1).expect("基准 tick 不得溢出");
    let now = tick.0;
    for (mut thermal, heater, mut timer) in &mut subjects {
        let matches = heater.enabled && thermal.current_mc < thermal.target_mc;
        if !matches {
            timer.due = None;
            continue;
        }
        match timer.due {
            None => timer.due = Some(now + INTERVAL_TICKS),
            Some(due) if due > now => {}
            Some(due) if due == now => {
                thermal.current_mc =
                    step_toward_i32(thermal.current_mc, thermal.target_mc, heater.step_mc);
                timer.due = Some(now + INTERVAL_TICKS);
            }
            Some(due) => panic!("手写计时器 due={due} 已早于当前 tick={now}"),
        }
    }
}

struct HandwrittenHarness {
    app: App,
    all_entities: Vec<Entity>,
    eligible_entities: Vec<Entity>,
    enabled_sample: Entity,
    disabled_sample: Option<Entity>,
}

impl HandwrittenHarness {
    fn new(n: usize, case: TriggerCase) -> Self {
        assert!(n > 0, "基准主体数必须大于 0");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(Time::<Fixed>::from_hz(60.0));
        app.init_resource::<HandwrittenTick>();
        app.add_systems(FixedUpdate, handwritten_heat_system);
        app.finish();
        app.cleanup();

        let world = app.world_mut();
        let mut all_entities = Vec::with_capacity(n);
        let mut eligible_entities = Vec::with_capacity(n);
        let mut enabled_sample = None;
        let mut disabled_sample = None;
        for index in 0..n {
            let enabled = case.eligible(index);
            let entity = world
                .spawn((
                    StableEntityId(index as u64 + 1),
                    HandwrittenThermal {
                        current_mc: INITIAL_CURRENT,
                        target_mc: TARGET_MC,
                    },
                    HandwrittenHeater {
                        enabled,
                        step_mc: STEP_MC,
                    },
                    HandwrittenHeatTimer { due: None },
                ))
                .id();
            if enabled {
                enabled_sample.get_or_insert(entity);
                eligible_entities.push(entity);
            } else {
                disabled_sample.get_or_insert(entity);
            }
            all_entities.push(entity);
        }

        Self {
            app,
            all_entities,
            eligible_entities,
            enabled_sample: enabled_sample.expect("至少有一个可触发主体"),
            disabled_sample,
        }
    }

    fn run_ticks(&mut self, ticks: usize) {
        for _ in 0..ticks {
            self.app.world_mut().run_schedule(FixedUpdate);
        }
    }

    fn tick(&self) -> u64 {
        self.app.world().resource::<HandwrittenTick>().0
    }

    fn current_of(&self, entity: Entity) -> i32 {
        self.app
            .world()
            .get_entity(entity)
            .expect("样本实体存在")
            .get::<HandwrittenThermal>()
            .expect("样本带 HandwrittenThermal")
            .current_mc
    }

    fn due_of(&self, entity: Entity) -> Option<u64> {
        self.app
            .world()
            .get_entity(entity)
            .expect("样本实体存在")
            .get::<HandwrittenHeatTimer>()
            .expect("样本带 HandwrittenHeatTimer")
            .due
    }

    fn reset_current(&mut self) {
        let world = self.app.world_mut();
        for &entity in &self.eligible_entities {
            world
                .entity_mut(entity)
                .get_mut::<HandwrittenThermal>()
                .expect("重置样本带 HandwrittenThermal")
                .current_mc = INITIAL_CURRENT;
        }
    }

    fn assert_warmed(&self) {
        assert_eq!(self.tick(), WARMUP_TICKS as u64);
        assert_eq!(
            self.due_of(self.enabled_sample),
            Some(WARMUP_TICKS as u64 + 1)
        );
        if let Some(entity) = self.disabled_sample {
            assert_eq!(self.due_of(entity), None);
        }
    }

    fn assert_window_completed(&self, expected_enabled: i32) {
        assert_eq!(self.current_of(self.enabled_sample), expected_enabled);
        if let Some(entity) = self.disabled_sample {
            assert_eq!(self.current_of(entity), INITIAL_CURRENT);
        }
    }
}

/// 先在计时区外跑一个完整窗口并逐主体比对，确保两条路径工作量等价。
fn verify_equivalent(
    runtime: &mut RuntimeHarness,
    handwritten: &mut HandwrittenHarness,
    n: usize,
    case: TriggerCase,
) {
    runtime.reset_current();
    handwritten.reset_current();
    let runtime_tick_before = runtime.tick();
    let handwritten_tick_before = handwritten.tick();

    runtime.run_ticks(WINDOW_TICKS);
    handwritten.run_ticks(WINDOW_TICKS);

    assert_eq!(runtime.tick() - runtime_tick_before, INTERVAL_TICKS);
    assert_eq!(handwritten.tick() - handwritten_tick_before, INTERVAL_TICKS);
    runtime.assert_window_completed(EXPECTED_AFTER_DUE);
    handwritten.assert_window_completed(EXPECTED_AFTER_DUE);
    assert_eq!(
        runtime.due_of(runtime.enabled_sample),
        Some(runtime.tick() + 1)
    );
    assert_eq!(
        handwritten.due_of(handwritten.enabled_sample),
        Some(handwritten.tick() + 1)
    );

    for index in 0..n {
        let expected = if case.eligible(index) {
            EXPECTED_AFTER_DUE
        } else {
            INITIAL_CURRENT
        };
        assert_eq!(
            runtime.current_of(runtime.all_entities[index]),
            expected,
            "runtime 主体 {index} 值不等价"
        );
        assert_eq!(
            handwritten.current_of(handwritten.all_entities[index]),
            expected,
            "handwritten 主体 {index} 值不等价"
        );
    }

    runtime.reset_current();
    handwritten.reset_current();
}

fn bench_rule_settlement(c: &mut Criterion) {
    const SUBJECT_COUNTS: [usize; 3] = [1_000, 10_000, 100_000];
    const CASES: [TriggerCase; 2] = [TriggerCase::Low1Pct, TriggerCase::Full100Pct];

    for n in SUBJECT_COUNTS {
        for case in CASES {
            let mut runtime = RuntimeHarness::new_with_policy(
                n,
                case,
                bench_budget(),
                Some(EvalPolicy::REFERENCE),
            );
            runtime.run_ticks(WARMUP_TICKS);
            runtime.assert_warmed();

            let mut precompiled = RuntimeHarness::new_with_policy(
                n,
                case,
                bench_budget(),
                Some(EvalPolicy::PRECOMPILED_STEP_TOWARD),
            );
            precompiled.run_ticks(WARMUP_TICKS);
            precompiled.assert_warmed();

            #[cfg(all(
                feature = "jit",
                any(target_arch = "x86_64", target_arch = "aarch64"),
                any(target_os = "linux", target_os = "windows", target_os = "macos")
            ))]
            let mut jit = {
                let mut harness = RuntimeHarness::new_with_policy(
                    n,
                    case,
                    bench_budget(),
                    Some(EvalPolicy::AUTO),
                );
                assert!(
                    game_engine::simulation::jit_rule_count(harness.app.world()) > 0,
                    "runtime_jit 必须至少编译一条 JIT 规则"
                );
                harness.run_ticks(WARMUP_TICKS);
                assert_eq!(
                    game_engine::simulation::column_commits(harness.app.world()),
                    WARMUP_TICKS
                );
                harness.assert_warmed();
                harness
            };

            let mut handwritten = HandwrittenHarness::new(n, case);
            handwritten.run_ticks(WARMUP_TICKS);
            handwritten.assert_warmed();

            verify_equivalent(&mut runtime, &mut handwritten, n, case);
            verify_equivalent(&mut precompiled, &mut handwritten, n, case);
            #[cfg(all(
                feature = "jit",
                any(target_arch = "x86_64", target_arch = "aarch64"),
                any(target_os = "linux", target_os = "windows", target_os = "macos")
            ))]
            verify_equivalent(&mut jit, &mut handwritten, n, case);

            let group_name = format!("rule_settlement/n{}/{}", n, case.label());
            let mut group = c.benchmark_group(group_name);

            group.bench_function("runtime_generic", |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        runtime.reset_current();
                        let tick_before = runtime.tick();
                        let start = Instant::now();
                        runtime.run_ticks(WINDOW_TICKS);
                        let elapsed = start.elapsed();
                        assert_eq!(runtime.tick() - tick_before, INTERVAL_TICKS);
                        runtime.assert_window_completed(EXPECTED_AFTER_DUE);
                        total += elapsed;
                    }
                    total
                });
            });

            group.bench_function("runtime_precompiled", |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        precompiled.reset_current();
                        let tick_before = precompiled.tick();
                        let start = Instant::now();
                        precompiled.run_ticks(WINDOW_TICKS);
                        let elapsed = start.elapsed();
                        assert_eq!(precompiled.tick() - tick_before, INTERVAL_TICKS);
                        precompiled.assert_window_completed(EXPECTED_AFTER_DUE);
                        total += elapsed;
                    }
                    total
                });
            });

            #[cfg(all(
                feature = "jit",
                any(target_arch = "x86_64", target_arch = "aarch64"),
                any(target_os = "linux", target_os = "windows", target_os = "macos")
            ))]
            group.bench_function("runtime_jit", |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        jit.reset_current();
                        let tick_before = jit.tick();
                        let writes = game_engine::simulation::column_writes(jit.app.world());
                        let batches = game_engine::simulation::column_commits(jit.app.world());
                        let start = Instant::now();
                        jit.run_ticks(WINDOW_TICKS);
                        let elapsed = start.elapsed();
                        assert_eq!(
                            game_engine::simulation::column_commits(jit.app.world())
                                .wrapping_sub(batches),
                            WINDOW_TICKS
                        );
                        assert_eq!(
                            game_engine::simulation::column_writes(jit.app.world())
                                .wrapping_sub(writes),
                            match case {
                                TriggerCase::Low1Pct => n.div_ceil(100),
                                TriggerCase::Full100Pct => n,
                            }
                        );
                        assert_eq!(jit.tick() - tick_before, INTERVAL_TICKS);
                        jit.assert_window_completed(EXPECTED_AFTER_DUE);
                        total += elapsed;
                    }
                    total
                });
            });

            group.bench_function("handwritten_native", |b| {
                b.iter_custom(|iters| {
                    let mut total = Duration::ZERO;
                    for _ in 0..iters {
                        handwritten.reset_current();
                        let tick_before = handwritten.tick();
                        let start = Instant::now();
                        handwritten.run_ticks(WINDOW_TICKS);
                        let elapsed = start.elapsed();
                        assert_eq!(handwritten.tick() - tick_before, INTERVAL_TICKS);
                        handwritten.assert_window_completed(EXPECTED_AFTER_DUE);
                        total += elapsed;
                    }
                    total
                });
            });

            group.finish();
        }
    }
}

fn bench_snapshot_capture_encode(c: &mut Criterion) {
    const ENTITY_COUNTS: [usize; 4] = [1, 64, 512, 4096];

    for n in ENTITY_COUNTS {
        assert!(
            n <= MAX_ENTITIES,
            "快照主体数 {n} 超过 MAX_ENTITIES={MAX_ENTITIES}"
        );

        // 快照在默认预算下测量：这一步不产生写入命令，仅建立规则计时。
        let mut runtime = RuntimeHarness::new(n, TriggerCase::Full100Pct, Budget::default());
        runtime.run_ticks(1);
        runtime.assert_healthy_state();
        assert_eq!(runtime.tick(), 1);

        let snapshot = capture(runtime.app.world()).expect("捕获 incubator 逻辑快照");
        assert_eq!(snapshot.entities.len(), n);
        assert_eq!(snapshot.rule_timers.len(), n);
        let encoded = snapshot.encode().expect("编码 incubator 逻辑快照");
        assert!(
            encoded.len() <= MAX_ENCODED_BYTES,
            "编码字节 {} 超过 1 MiB 快照预算 {}",
            encoded.len(),
            MAX_ENCODED_BYTES
        );
        let decoded = GlobalSnapshot::decode(&encoded).expect("快照编码必须可解码");
        assert_eq!(decoded, snapshot, "快照编码往返必须保持完整状态");

        // 计时区外先逐条验证两条实体采集路径在相同输入下完全一致。
        let reference_capture = runtime
            .dynamic
            .capture_entities(runtime.app.world())
            .expect("参考路径捕获 incubator 实体快照");
        let cached_capture = runtime
            .dynamic
            .capture_entities_archetype_cached(runtime.app.world())
            .expect("Archetype 缓存路径捕获 incubator 实体快照");
        assert_eq!(
            reference_capture.len(),
            cached_capture.len(),
            "两条实体采集路径的条数必须相同"
        );
        for (index, (reference, cached)) in
            reference_capture.iter().zip(&cached_capture).enumerate()
        {
            assert_eq!(reference, cached, "第 {index} 条实体快照必须完全相同");
        }
        assert_eq!(
            reference_capture, snapshot.entities,
            "直接实体采集输入必须与快照采集使用相同输入"
        );

        println!(
            "snapshot_metadata/entities={n}: encoded_bytes={} bytes_per_entity={:.2} max_encoded_bytes={MAX_ENCODED_BYTES}",
            encoded.len(),
            encoded.len() as f64 / n as f64,
        );

        let mut group = c.benchmark_group(format!("snapshot/n{n}"));
        group.bench_function("capture", |b| {
            b.iter(|| black_box(capture(runtime.app.world()).expect("捕获逻辑快照")));
        });
        group.bench_function("capture_entities", |b| {
            b.iter(|| {
                black_box(
                    runtime
                        .dynamic
                        .capture_entities(runtime.app.world())
                        .expect("捕获逻辑实体快照"),
                )
            });
        });
        group.bench_function("capture_entities_archetype_cached", |b| {
            b.iter(|| {
                black_box(
                    runtime
                        .dynamic
                        .capture_entities_archetype_cached(runtime.app.world())
                        .expect("捕获逻辑实体快照（Archetype 缓存）"),
                )
            });
        });
        group.bench_function("encode", |b| {
            b.iter(|| black_box(snapshot.encode().expect("编码逻辑快照")));
        });
        group.finish();
    }
}

criterion_group!(
    benches,
    bench_rule_settlement,
    bench_snapshot_capture_encode,
    observers::bench_observers,
    variants::bench_variants
);
criterion_main!(benches);
