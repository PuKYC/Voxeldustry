//! RFC §14.1 可扩展性验收：只交付一个非温控的生产进度 API4 数据包。
//!
//! 本文件只依赖 `game-engine` 现有公开基础设施与 `tests/fixtures/production` 下的
//! 独立夹具，不修改任何生产代码。验证路径：
//! 1. `PackageSet` 从真实目录加载普通 `factory` 包及宿主可信 `engine` 包并冻结；
//! 2. 真实 Bevy `FixedUpdate` 固定步产出进度；
//! 3. 第 4 步落盘、重新打开槽位、恢复候选世界，并与不中断路径逐步比较完整快照；
//! 4. 授权 `wire` 复制只发送观察者可见字段；
//! 5. 从授权公共目录构造 `FieldSampler`，验证线性进度插值与阶跃配额展示。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::prelude::{App, Entity, FixedUpdate, MinimalPlugins, World};
use game_engine::{
    definition::{
        ActionPlan, CompiledSimulation, ConditionPlan, FieldId, HostAuthorization,
        RuleCapabilities, RulePhase, StableTypeId, TriggerPlan, ValueExpr,
    },
    dynamic::{DynamicValue, DynamicWorld},
    identity::StableEntityId,
    modding::{PackageSet, TrustedPackage},
    presentation::{
        FieldCatalog, FieldSampler, FieldShortId, SampleBatch, SampleResolution, SampledField,
    },
    projection::{
        FrameKind, ObserverId, ProjectedComponent, ProjectedEntity, ProjectedPresentationField,
        ProjectedReplicationField, ProjectedValue, Projection, WireReceive, WireReceiver,
        MAX_WIRE_BYTES,
    },
    simulation::{
        install,
        runtime::{capture, restore},
        state, Budget, SimulationState,
    },
    snapshot::{GlobalSnapshot, RuleTimer, SnapshotSlotStore},
};

const ENGINE_MANIFEST: &str = include_str!("fixtures/production/engine/mod.json");
const ENGINE_IDENTITY: &str = include_str!("fixtures/production/engine/data/identity.jsonc");

const PRODUCTION: StableTypeId = StableTypeId::new(8101);
const MACHINE: StableTypeId = StableTypeId::new(8102);
const PROGRESS: FieldId = FieldId::new(1);
const QUOTA: FieldId = FieldId::new(2);
const RULE: &str = "factory:produce";

fn factory_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/production/factory")
}

fn trusted_engine() -> TrustedPackage {
    TrustedPackage::engine("production-fixture/engine/mod.json", ENGINE_MANIFEST)
        .with_file("data/identity.jsonc", ENGINE_IDENTITY)
}

fn load_production_package_set() -> PackageSet {
    let directory = factory_fixture();
    let set = PackageSet::load(std::slice::from_ref(&directory), &[trusted_engine()])
        .expect("PackageSet 必须从真实目录加载生产进度夹具");
    assert_eq!(set.preflight().order(), ["engine", "factory"]);
    assert!(set.preflight().trusted_engine_present());
    assert!(!set.preflight().trusted_core_present());
    let factory = set.preflight().manifest("factory").expect("factory 清单");
    assert!(!factory.trusted_engine);
    assert!(!factory.trusted_core);
    assert_eq!(
        factory.declarations,
        ["data/components.jsonc", "data/prototypes.jsonc"]
    );
    assert_eq!(factory.rules, ["rules/production.jsonc"]);
    assert_eq!(factory.views, ["views/production.jsonc"]);
    let expected_source = format!("{}/mod.json", directory.display());
    assert_eq!(set.source_of("factory"), Some(expected_source.as_str()));
    assert_eq!(set.declarations().len(), 3);
    assert_eq!(set.rules().len(), 1);
    assert_eq!(set.views().len(), 1);
    set
}

fn load_production() -> CompiledSimulation {
    load_production_package_set()
        .compile(
            &HostAuthorization::with_stable_entity_id(),
            &RuleCapabilities::with_core_ops(),
        )
        .expect("生产进度数据包必须通过现有装配入口冻结")
}

struct ProductionHost {
    app: App,
    dynamic: DynamicWorld,
    compiled: CompiledSimulation,
    entity: Entity,
    stable: StableEntityId,
}

impl ProductionHost {
    fn new(compiled: CompiledSimulation) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        let dynamic = install(&mut app, compiled.clone(), Budget::default())
            .expect("安装真实 Bevy 规则运行时");
        app.finish();
        app.cleanup();
        let (entity, stable) = dynamic
            .spawn_from_prototype(app.world_mut(), "factory:line")
            .expect("生成无坐标生产线实体");
        Self {
            app,
            dynamic,
            compiled,
            entity,
            stable,
        }
    }

    fn step(&mut self) {
        self.app.world_mut().run_schedule(FixedUpdate);
    }

    fn steps(&mut self, count: usize) {
        for _ in 0..count {
            self.step();
        }
    }

    fn status(&self) -> &SimulationState {
        state(self.app.world()).expect("已安装模拟状态")
    }

    fn tick(&self) -> u64 {
        self.status().tick()
    }

    fn due(&self, rule: &str) -> Option<u64> {
        self.status().due(self.stable.0, rule)
    }

    fn progress(&self) -> i32 {
        read_i32(
            &self.dynamic,
            self.app.world(),
            self.entity,
            PRODUCTION,
            PROGRESS,
        )
    }

    fn quota(&self) -> i32 {
        read_i32(
            &self.dynamic,
            self.app.world(),
            self.entity,
            PRODUCTION,
            QUOTA,
        )
    }

    fn snapshot(&self) -> GlobalSnapshot {
        capture(self.app.world()).expect("捕获生产进度逻辑快照")
    }

    fn from_snapshot(
        snapshot: &GlobalSnapshot,
        compiled: CompiledSimulation,
        stable: StableEntityId,
    ) -> Self {
        let (app, dynamic) = restore(snapshot, compiled.clone(), Budget::default())
            .expect("在全新候选世界恢复生产进度快照");
        let entity = find_subject(app.world(), stable);
        Self {
            app,
            dynamic,
            compiled,
            entity,
            stable,
        }
    }
}

fn read_i32(
    dynamic: &DynamicWorld,
    world: &World,
    entity: Entity,
    component: StableTypeId,
    field: FieldId,
) -> i32 {
    match dynamic
        .read_field(world, entity, component, field)
        .expect("读取动态字段")
    {
        DynamicValue::I32(value) => value,
        other => panic!("字段 {component:?}.{field:?} 应为 i32，实际为 {other:?}"),
    }
}

fn find_subject(world: &World, stable: StableEntityId) -> Entity {
    world
        .iter_entities()
        .find_map(|entity_ref| {
            (entity_ref.get::<StableEntityId>() == Some(&stable)).then_some(entity_ref.id())
        })
        .expect("按 StableEntityId 查找恢复后的主体")
}

fn timer_for<'a>(
    snapshot: &'a GlobalSnapshot,
    stable: StableEntityId,
    rule: &str,
) -> Option<&'a RuleTimer> {
    snapshot
        .rule_timers
        .iter()
        .find(|timer| timer.entity == stable && timer.rule == rule)
}

static TEMP_SLOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TempSlotDir {
    path: PathBuf,
}

impl TempSlotDir {
    fn new() -> Self {
        let sequence = TEMP_SLOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-production-extension-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        Self { path }
    }

    fn open_store(&self) -> SnapshotSlotStore {
        SnapshotSlotStore::open(self.path.clone()).expect("打开临时生产进度快照槽位")
    }
}

impl Drop for TempSlotDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_and_reopen(
    directory: &TempSlotDir,
    snapshot: &GlobalSnapshot,
    expected_generation: u64,
) -> GlobalSnapshot {
    let store = directory.open_store();
    let info = store
        .write(expected_generation, snapshot)
        .expect("生产进度快照落盘");
    assert_eq!(info.generation, expected_generation + 1);
    drop(store);

    let reopened = directory.open_store();
    let loaded = reopened
        .read_current()
        .expect("重新打开槽位")
        .expect("槽位应存在当前快照");
    assert_eq!(loaded.generation, info.generation);
    assert_eq!(&loaded.snapshot, snapshot);
    loaded.snapshot
}

/// CI 先构建两个示例，在同一 Cargo profile 下用真实固定步生成两代源槽。
#[test]
#[ignore = "需要先构建 snapshot_backup 和 snapshot_comparison 示例"]
fn snapshot_cli_release_drill() {
    let exe = std::env::current_exe().unwrap();
    let examples = exe.parent().unwrap().parent().unwrap().join("examples");
    let tool = |name: &str| {
        std::process::Command::new(examples.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
    };
    let source = TempSlotDir::new();
    let backup = TempSlotDir::new();
    let rollback = TempSlotDir::new();
    let mut host = ProductionHost::new(load_production());
    host.steps(4);
    let previous = write_and_reopen(&source, &host.snapshot(), 0);
    host.steps(3);
    let current = write_and_reopen(&source, &host.snapshot(), 1);
    assert_ne!(previous.entities, current.entities);

    assert!(tool("snapshot_backup")
        .arg("drill")
        .args([&source.path, &backup.path, &rollback.path])
        .status()
        .unwrap()
        .success());
    let reopen = |dir: &TempSlotDir| {
        SnapshotSlotStore::open_existing(&dir.path)
            .unwrap()
            .expect("演练槽位必须已存在")
    };
    let original = reopen(&source);
    assert_eq!(original.read_current().unwrap().unwrap().snapshot, current);
    assert_eq!(
        original.read_previous().unwrap().unwrap().snapshot,
        previous
    );
    for (target, expected, verdict) in [
        (&backup, &current, "快照比较: 一致"),
        (&rollback, &previous, "快照比较: 不一致"),
    ] {
        let store = reopen(target);
        let loaded = store.read_current().unwrap().unwrap();
        assert_eq!(loaded.generation, 1);
        assert_eq!(&loaded.snapshot, expected);
        let output = tool("snapshot_comparison")
            .args([&source.path, &target.path])
            .arg(factory_fixture())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = String::from_utf8(output.stdout).unwrap();
        println!("{report}");
        assert!(report.contains(verdict));
    }
    let restored = reopen(&rollback).read_current().unwrap().unwrap();
    let mut recovered =
        ProductionHost::from_snapshot(&restored.snapshot, load_production(), host.stable);
    recovered.steps(3);
    assert_eq!(recovered.snapshot(), current);
}

#[test]
fn package_loaded_production_fixture_runs_fixed_steps_and_disk_restore_matches_uninterrupted() {
    let compiled = load_production();

    // 仅通过数据包冻结出的定义/规则/视图，无需任何生产 Rust。
    let definition = compiled.definition();
    let production = definition
        .component("factory:production")
        .expect("factory:production 已声明");
    assert_eq!(production.type_id, PRODUCTION);
    assert_eq!(production.field("progress").unwrap().id, PROGRESS);
    assert_eq!(production.field("quota").unwrap().id, QUOTA);
    let machine = definition
        .component("factory:machine")
        .expect("factory:machine 已声明");
    assert_eq!(machine.type_id, MACHINE);
    assert_eq!(machine.field("enabled").unwrap().id, FieldId::new(1));
    assert_eq!(machine.field("rate").unwrap().id, FieldId::new(2));
    assert!(definition.prototype("factory:line").is_some());

    let rule = compiled.rules().rule(RULE).expect("factory:produce 规则");
    assert_eq!(rule.phase, RulePhase::EngineSimulate);
    assert_eq!(rule.trigger, TriggerPlan::Interval { ticks: 3 });
    assert_eq!(rule.query.all.len(), 2);
    assert_eq!(rule.query.all[0].id, "factory:production");
    assert_eq!(rule.query.all[1].id, "factory:machine");
    assert!(matches!(
        &rule.when[0],
        ConditionPlan::Eq {
            left: ValueExpr::Field(enabled),
            ..
        } if enabled.component == "factory:machine" && enabled.field == "enabled"
    ));
    assert!(matches!(
        &rule.when[1],
        ConditionPlan::Lt {
            left: ValueExpr::Field(progress),
            right: ValueExpr::Field(quota),
        } if progress.component == "factory:production"
            && progress.field == "progress"
            && quota.component == "factory:production"
            && quota.field == "quota"
    ));
    assert!(matches!(
        &rule.actions[0],
        ActionPlan::StepTowardI32 { write, .. }
            if write.component == "factory:production" && write.field == "progress"
    ));

    let mut reference = ProductionHost::new(compiled.clone());
    assert_eq!(reference.tick(), 0);
    assert_eq!(reference.progress(), 0);
    assert_eq!(reference.quota(), 1000);
    assert_eq!(reference.due(RULE), None);

    reference.steps(4);
    assert_eq!(
        (reference.tick(), reference.progress(), reference.due(RULE)),
        (4, 100, Some(7)),
        "真实固定步在 tick 4 完成第一次生产周期"
    );
    let saved = reference.snapshot();
    assert_eq!(saved.tick, 4);
    assert_eq!(saved.definition, compiled.simulation_identity_bytes());
    assert_eq!(saved.rule_timers.len(), 1);
    let timer = timer_for(&saved, reference.stable, RULE).expect("第 4 步保存生产计时");
    assert_eq!(timer.remaining_ticks, 3);

    let temp = TempSlotDir::new();
    let on_disk = write_and_reopen(&temp, &saved, 0);
    assert_eq!(on_disk, saved);

    let mut restored = ProductionHost::from_snapshot(&on_disk, load_production(), reference.stable);
    assert_eq!(
        (restored.tick(), restored.progress(), restored.due(RULE)),
        (4, 100, Some(7))
    );
    assert_eq!(restored.snapshot(), saved);

    // 不中断参考路径与落盘恢复路径逐步比较完整逻辑快照。
    for step in 5..=12 {
        reference.step();
        restored.step();
        assert_eq!(restored.tick(), step);
        assert_eq!(
            restored.progress(),
            reference.progress(),
            "第 {step} 步生产进度"
        );
        assert_eq!(
            restored.due(RULE),
            reference.due(RULE),
            "第 {step} 步生产计时"
        );
        assert_eq!(
            restored.snapshot(),
            reference.snapshot(),
            "第 {step} 步完整逻辑快照"
        );
    }
    assert_eq!(
        (
            reference.tick(),
            reference.progress(),
            reference.quota(),
            reference.due(RULE)
        ),
        (12, 300, 1000, Some(13))
    );
}

fn production_component(entity: &ProjectedEntity) -> Option<&ProjectedComponent> {
    entity
        .components
        .iter()
        .find(|component| component.component == "factory:production")
}

fn replication<'a>(
    component: &'a ProjectedComponent,
    name: &str,
) -> Option<&'a ProjectedReplicationField> {
    component
        .replication
        .iter()
        .find(|field| field.name == name)
}

fn presentation<'a>(
    component: &'a ProjectedComponent,
    alias: &str,
) -> Option<&'a ProjectedPresentationField> {
    component
        .presentation
        .iter()
        .find(|field| field.alias == alias)
}

fn sampled_field(
    batch: &SampleBatch,
    entity: StableEntityId,
    field: FieldShortId,
) -> Option<&SampledField> {
    batch
        .samples
        .iter()
        .find(|sample| sample.entity == entity && sample.field == field)
}

fn assert_close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 1e-5,
        "显示值 {actual} 应接近 {expected}"
    );
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[test]
fn authorized_wire_copy_and_field_sampler_present_production_progress() {
    let mut host = ProductionHost::new(load_production());
    host.steps(12);
    assert_eq!(
        (host.tick(), host.progress(), host.quota()),
        (12, 300, 1000)
    );
    let stable = host.stable;

    let mut projection =
        Projection::from_compiled(host.app.world_mut(), &host.compiled, &host.dynamic)
            .expect("生产进度视图必须通过现有投影器校验");
    let owner = ObserverId::new(201);
    let watcher = ObserverId::new(202);
    let owner_session = projection.connect(owner).expect("建立所有者会话");
    let watcher_session = projection.connect(watcher).expect("建立观察者会话");
    assert!(projection.subscribe(owner, stable));
    assert!(projection.subscribe(watcher, stable));
    assert!(projection.set_owner(stable, Some(owner)));

    let owner_handshake = projection
        .encode_handshake(owner, MAX_WIRE_BYTES)
        .expect("编码所有者目录握手");
    let watcher_handshake = projection
        .encode_handshake(watcher, MAX_WIRE_BYTES)
        .expect("编码观察者目录握手");
    let mut owner_rx = WireReceiver::new(owner, MAX_WIRE_BYTES);
    let mut watcher_rx = WireReceiver::new(watcher, MAX_WIRE_BYTES);
    assert!(matches!(
        owner_rx.receive(&owner_handshake).unwrap(),
        WireReceive::Handshake {
            session,
            catalog_version,
        } if session == owner_session && catalog_version.get() == 1
    ));
    assert!(matches!(
        watcher_rx.receive(&watcher_handshake).unwrap(),
        WireReceive::Handshake {
            session,
            catalog_version,
        } if session == watcher_session && catalog_version.get() == 1
    ));

    let owner_catalog = owner_rx.catalog().expect("所有者已握手目录");
    assert_eq!(owner_catalog.fields.len(), 2);
    let owner_quota_descriptor = owner_catalog
        .fields
        .iter()
        .find(|field| field.field_id == QUOTA)
        .expect("所有者目录包含配额字段");
    assert_eq!(owner_quota_descriptor.replication.as_deref(), Some("quota"));
    assert_eq!(
        owner_quota_descriptor
            .presentation
            .as_ref()
            .map(|presentation| presentation.alias.as_str()),
        Some("quota_ratio")
    );
    let watcher_catalog = watcher_rx.catalog().expect("观察者已握手目录");
    assert_eq!(watcher_catalog.fields.len(), 1);
    assert_eq!(watcher_catalog.fields[0].field_id, PROGRESS);
    assert!(watcher_catalog
        .fields
        .iter()
        .all(|field| field.field_id != QUOTA));

    let owner_frame = projection
        .refresh_observer(host.app.world(), owner)
        .expect("刷新所有者投影");
    let watcher_frame = projection
        .refresh_observer(host.app.world(), watcher)
        .expect("刷新观察者投影");
    assert_eq!(owner_frame.kind, FrameKind::Incremental);
    assert_eq!(watcher_frame.kind, FrameKind::Incremental);
    let owner_bytes = projection
        .encode_frame_bytes(owner, &owner_frame, MAX_WIRE_BYTES)
        .expect("编码所有者数据帧");
    let watcher_bytes = projection
        .encode_frame_bytes(watcher, &watcher_frame, MAX_WIRE_BYTES)
        .expect("编码观察者数据帧");

    // 实际出站字节：未授权配额值、字段名和展示别名不得出现在观察者字节中；
    // 数据帧不携带展示 float。
    let hidden_quota_value = postcard::to_allocvec(&1000i32).expect("编码隐藏配额值");
    assert!(contains_bytes(&owner_bytes, &hidden_quota_value));
    assert!(!contains_bytes(&watcher_bytes, &hidden_quota_value));
    assert!(!contains_bytes(&watcher_handshake, &hidden_quota_value));
    for forbidden in ["quota", "quota_ratio"] {
        assert!(!contains_bytes(&watcher_handshake, forbidden.as_bytes()));
        assert!(!contains_bytes(&watcher_bytes, forbidden.as_bytes()));
    }
    for alias in ["progress_ratio", "quota_ratio", "quota"] {
        assert!(!contains_bytes(&owner_bytes, alias.as_bytes()));
        assert!(!contains_bytes(&watcher_bytes, alias.as_bytes()));
    }
    let progress_display_bytes = 0.3f32.to_le_bytes();
    assert!(!contains_bytes(&owner_bytes, &progress_display_bytes));
    assert!(!contains_bytes(&watcher_bytes, &progress_display_bytes));

    assert!(matches!(
        owner_rx.receive(&owner_bytes).unwrap(),
        WireReceive::Frame {
            session,
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        } if session == owner_session
    ));
    assert!(matches!(
        watcher_rx.receive(&watcher_bytes).unwrap(),
        WireReceive::Frame {
            session,
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        } if session == watcher_session
    ));

    let owner_entity = owner_rx.state().entity(stable).expect("所有者收到实体");
    let owner_production = production_component(owner_entity).expect("所有者生产组件");
    assert_eq!(
        replication(owner_production, "progress").unwrap().value,
        ProjectedValue::I32(300)
    );
    assert_eq!(
        replication(owner_production, "quota").unwrap().value,
        ProjectedValue::I32(1000)
    );
    assert_close(
        presentation(owner_production, "progress_ratio")
            .unwrap()
            .value,
        0.3,
    );
    assert_close(
        presentation(owner_production, "quota_ratio").unwrap().value,
        1.0,
    );

    let watcher_entity = watcher_rx.state().entity(stable).expect("观察者收到实体");
    let watcher_production = production_component(watcher_entity).expect("观察者生产组件");
    assert_eq!(
        replication(watcher_production, "progress").unwrap().value,
        ProjectedValue::I32(300)
    );
    assert!(replication(watcher_production, "quota").is_none());
    assert_close(
        presentation(watcher_production, "progress_ratio")
            .unwrap()
            .value,
        0.3,
    );
    assert!(presentation(watcher_production, "quota_ratio").is_none());
    assert!(watcher_entity
        .components
        .iter()
        .all(|component| component.component != "factory:machine"));

    // 从逐连接授权公共目录构造 FieldSampler，验证展示换算、线性插值与阶跃采样。
    let owner_field_catalog =
        FieldCatalog::from_public_catalog(owner_rx.catalog().expect("所有者目录"))
            .expect("授权目录构造表现目录");
    let watcher_field_catalog =
        FieldCatalog::from_public_catalog(watcher_rx.catalog().expect("观察者目录"))
            .expect("观察者授权目录构造表现目录");
    let progress_short = owner_field_catalog
        .short_id("factory:production", PROGRESS, "progress_ratio")
        .expect("progress_ratio 短 ID");
    let quota_short = owner_field_catalog
        .short_id("factory:production", QUOTA, "quota_ratio")
        .expect("quota_ratio 短 ID");
    assert_eq!(watcher_field_catalog.entries().len(), 1);
    assert!(watcher_field_catalog
        .short_id("factory:production", QUOTA, "quota_ratio")
        .is_none());
    let watcher_progress_short = watcher_field_catalog
        .short_id("factory:production", PROGRESS, "progress_ratio")
        .expect("观察者 progress_ratio 短 ID");

    let mut owner_sampler = FieldSampler::new(owner_field_catalog);
    let mut watcher_sampler = FieldSampler::new(watcher_field_catalog);
    owner_sampler
        .sample_tick(owner_rx.state(), 12)
        .expect("所有者第 12 步采样");
    watcher_sampler
        .sample_tick(watcher_rx.state(), 12)
        .expect("观察者第 12 步采样");

    let owner_twelve = owner_sampler.sample_at(12.0).unwrap();
    let owner_progress_twelve = sampled_field(&owner_twelve, stable, progress_short).unwrap();
    assert_close(owner_progress_twelve.value, 0.3);
    assert_eq!(owner_progress_twelve.resolution, SampleResolution::Exact);
    let owner_quota_twelve = sampled_field(&owner_twelve, stable, quota_short).unwrap();
    assert_close(owner_quota_twelve.value, 1.0);
    assert_eq!(owner_quota_twelve.resolution, SampleResolution::Exact);

    let watcher_twelve = watcher_sampler.sample_at(12.0).unwrap();
    assert_eq!(watcher_twelve.samples.len(), 1);
    let watcher_progress_twelve =
        sampled_field(&watcher_twelve, stable, watcher_progress_short).unwrap();
    assert_close(watcher_progress_twelve.value, 0.3);

    // 再推进一个真实固定步：tick 13 触发下一次生产周期，进度 300 -> 400。
    host.step();
    assert_eq!(
        (host.tick(), host.progress(), host.quota(), host.due(RULE)),
        (13, 400, 1000, Some(16))
    );
    let owner_frame_next = projection
        .refresh_observer(host.app.world(), owner)
        .expect("刷新所有者增量投影");
    let watcher_frame_next = projection
        .refresh_observer(host.app.world(), watcher)
        .expect("刷新观察者增量投影");
    let owner_bytes_next = projection
        .encode_frame_bytes(owner, &owner_frame_next, MAX_WIRE_BYTES)
        .expect("编码所有者增量帧");
    let watcher_bytes_next = projection
        .encode_frame_bytes(watcher, &watcher_frame_next, MAX_WIRE_BYTES)
        .expect("编码观察者增量帧");
    assert!(matches!(
        owner_rx.receive(&owner_bytes_next).unwrap(),
        WireReceive::Frame {
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        }
    ));
    assert!(matches!(
        watcher_rx.receive(&watcher_bytes_next).unwrap(),
        WireReceive::Frame {
            kind: FrameKind::Incremental,
            updates: 1,
            ..
        }
    ));

    let owner_entity = owner_rx.state().entity(stable).expect("所有者更新后实体");
    let owner_production = production_component(owner_entity).expect("所有者更新后生产组件");
    assert_eq!(
        replication(owner_production, "progress").unwrap().value,
        ProjectedValue::I32(400)
    );
    assert_eq!(
        replication(owner_production, "quota").unwrap().value,
        ProjectedValue::I32(1000)
    );
    assert_close(
        presentation(owner_production, "progress_ratio")
            .unwrap()
            .value,
        0.4,
    );
    let watcher_entity = watcher_rx.state().entity(stable).expect("观察者更新后实体");
    let watcher_production = production_component(watcher_entity).expect("观察者更新后生产组件");
    assert_eq!(
        replication(watcher_production, "progress").unwrap().value,
        ProjectedValue::I32(400)
    );
    assert!(replication(watcher_production, "quota").is_none());
    assert_close(
        presentation(watcher_production, "progress_ratio")
            .unwrap()
            .value,
        0.4,
    );

    owner_sampler
        .sample_tick(owner_rx.state(), 13)
        .expect("所有者第 13 步采样");
    watcher_sampler
        .sample_tick(watcher_rx.state(), 13)
        .expect("观察者第 13 步采样");

    let owner_mid = owner_sampler.sample_at(12.5).unwrap();
    let owner_progress_mid = sampled_field(&owner_mid, stable, progress_short).unwrap();
    assert_close(owner_progress_mid.value, 0.35);
    assert_eq!(
        owner_progress_mid.resolution,
        SampleResolution::Interpolated
    );
    let owner_quota_mid = sampled_field(&owner_mid, stable, quota_short).unwrap();
    assert_close(owner_quota_mid.value, 1.0);
    assert_eq!(owner_quota_mid.resolution, SampleResolution::Stepped);

    let watcher_mid = watcher_sampler.sample_at(12.5).unwrap();
    assert_eq!(watcher_mid.samples.len(), 1);
    let watcher_progress_mid = sampled_field(&watcher_mid, stable, watcher_progress_short).unwrap();
    assert_close(watcher_progress_mid.value, 0.35);
    assert_eq!(
        watcher_progress_mid.resolution,
        SampleResolution::Interpolated
    );
}
