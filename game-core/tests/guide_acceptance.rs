//! Implementation-guide v1.1 acceptance assertions over public APIs:
//! D02 profile matrix, B02 build diagnostics/rollback, P06 frozen-rule disk identity
//! and B05 per-session action/input isolation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bevy::prelude::*;
use bevy::time::TimeUpdateStrategy;
use game_core::{
    app::{CoreGameBuilder, GameDefinition},
    gameplay::{Deaths, Hunger},
    input::{
        control::{ControlledBy, ControlsEntity, InputSource, InputSourceId},
        raw::RawInputFrame,
        snapshot::PlayerInput,
        staging::InputStaging,
    },
    mods::CoreMods,
    privacy::ExactHealth,
    simulation_rules::{
        packages::SurvivalPackagesError, slot::SurvivalSlot, CompiledSurvivalHost,
        STARVATION_RULE_ID,
    },
    spec::{ClientBridge, CoreSpec},
    world::{readonly_excluded_plugins, resolve_plugins, ActivePlugins, ReadOnlySession},
};
use game_engine::{
    actor::{spawn_actor, ActorRuntime},
    identity::{StableEntityId, StableEntityIndex, StableIdAllocator},
    input::{events::InputActionPressed, ResolvedActions},
    modding::{Mod, ModManifest, PackageSourceError},
    simulation::{state as sim_state, Budget, SimulationState},
};

fn base_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(Time::<Fixed>::from_hz(60.0));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        20,
    )));
    app
}

fn run_frames(mut app: App, frames: usize) {
    app.finish();
    app.cleanup();
    for _ in 0..frames {
        app.update();
    }
    assert!(app.should_exit().is_none());
}

fn install_profile(profile: &[&str]) -> App {
    let mut app = base_app();
    CoreGameBuilder::default()
        .profile(profile)
        .prepare()
        .unwrap()
        .install(&mut app);
    app
}

/// D02: world-only、最小 death、完整默认 profile 与只读 profile 都能独立启动并
/// 运行若干固定/更新帧，裁掉的模块不会要求额外资源。
#[test]
fn d02_profile_matrix_starts_and_ticks_with_only_selected_modules() {
    // world-only：不装玩法、死亡、规则、Actor 或输入链。
    let app = install_profile(&["world"]);
    assert_eq!(app.world().resource::<ActivePlugins>().ids(), &["world"]);
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert!(app.world().get_resource::<SimulationState>().is_none());
    assert!(app.world().get_resource::<ActorRuntime>().is_none());
    assert!(app
        .world()
        .contains_resource::<game_engine::voxel::VoxelSolidity>());
    run_frames(app, 3);

    // 最小 death profile：自动补齐 gameplay，死亡路径直接安装正式 API4 宿主。
    let app = install_profile(&["death"]);
    let active = app.world().resource::<ActivePlugins>().ids();
    assert!(active.contains(&"death"));
    assert!(active.contains(&"gameplay"));
    assert!(
        !active.contains(&"terrain"),
        "最小 death 不应拉入未选择的完整世界模块"
    );
    let host = app
        .world()
        .get_resource::<CompiledSurvivalHost>()
        .expect("death 路径必须走正式 API4 宿主");
    assert!(host.simulation().rules().rule(STARVATION_RULE_ID).is_some());
    assert!(app.world().get_resource::<SimulationState>().is_some());
    assert!(app.world().get_resource::<ActorRuntime>().is_some());
    run_frames(app, 3);

    // 完整默认 profile。
    let mut app = base_app();
    CoreGameBuilder::default()
        .prepare()
        .unwrap()
        .install(&mut app);
    let expected: Vec<&str> = resolve_plugins(&game_core::world::default_plugin_selection())
        .unwrap()
        .iter()
        .map(|entry| entry.id)
        .collect();
    assert_eq!(app.world().resource::<ActivePlugins>().ids(), &expected[..]);
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_some());
    assert!(app.world().get_resource::<SimulationState>().is_some());
    run_frames(app, 3);

    // 只读 profile：无档也可装配 Startup/更新/固定帧，但不装推进模拟的模块。
    let mut app = base_app();
    CoreGameBuilder::default()
        .read_only(true)
        .prepare()
        .unwrap()
        .install(&mut app);
    assert!(app.world().contains_resource::<ReadOnlySession>());
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_none());
    assert!(app.world().get_resource::<SimulationState>().is_none());
    assert!(app.world().get_resource::<ActorRuntime>().is_none());
    assert!(app.world().get_resource::<Deaths>().is_none());
    let active = app.world().resource::<ActivePlugins>().ids();
    for excluded in readonly_excluded_plugins() {
        assert!(
            !active.contains(excluded),
            "只读 profile 不得装配 {excluded}"
        );
    }
    assert!(active.contains(&"world"));
    assert!(active.contains(&"streaming"));
    run_frames(app, 3);
}

/// B02: API4 包中的规则引用不存在的字段时，包编译在安装前失败且诊断带包名、
/// 文件名与字段路径；失败不写入新 App，已有会话保持原样。
#[test]
fn b02_last_package_unknown_attribute_reports_location_and_installs_nothing() {
    let package = TempDir::new("b02");
    let package_path = package.path().to_path_buf();
    package.write(
        "mod.json",
        r#"{"id":"lastpkg","version":1,"engine_api":4,"load_after":["core"],"rules":["rules/bad.jsonc"]}"#,
    );
    package.write(
        "rules/bad.jsonc",
        r#"{
            "schema": 2,
            "definitions": [{
                "id": "lastpkg:bad",
                "phase": "engine:simulate",
                "priority": 0,
                "query": { "all": ["core:health"] },
                "when": { "all": [{
                    "op": "core:lte",
                    "left": { "field": "core:health.missing" },
                    "right": 0
                }] },
                "trigger": { "kind": "interval", "ticks": 1 },
                "actions": [{ "op": "core:step_toward_i32", "write": "core:health.current", "target": 0, "step": 1 }]
            }],
            "overrides": []
        }"#,
    );

    let error =
        CompiledSurvivalHost::from_packages(std::slice::from_ref(&package_path), Budget::default())
            .expect_err("不存在的字段必须使 API4 包编译失败");
    let diagnostic = match error {
        SurvivalPackagesError::Source(PackageSourceError::Compile(diagnostic)) => diagnostic,
        other => panic!("应返回 API4 编译诊断，实际为 {other:?}"),
    };
    assert_eq!(diagnostic.package, "lastpkg");
    assert_eq!(diagnostic.file, "rules/bad.jsonc");
    assert_eq!(diagnostic.field, "definitions[0].when.all[0].left.field");
    assert!(diagnostic.message.contains("missing"), "{diagnostic}");
    assert!(diagnostic.message.contains("没有字段"), "{diagnostic}");
    assert!(!diagnostic.to_string().contains("/home/"));

    // 已有会话不受失败安装影响：冲突在任何写入前拒绝。
    let mut existing = base_app();
    CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .prepare()
        .unwrap()
        .install_compiled_survival(&mut existing)
        .expect("已有正式编译生存会话应可建立");
    existing.finish();
    existing.cleanup();
    let active_before = existing.world().resource::<ActivePlugins>().ids().to_vec();
    let rules_before = existing
        .world()
        .resource::<CompiledSurvivalHost>()
        .simulation()
        .simulation_identity_bytes();
    let definition_before = existing.world().resource::<GameDefinition>().fingerprint();
    let objects_before = existing
        .world()
        .resource::<GameDefinition>()
        .objects()
        .generation();
    let entities_before = existing.world().entities().len();
    let prepared = CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .prepare()
        .unwrap();
    let error = prepared
        .install_compiled_survival_with_packages(
            &mut existing,
            std::slice::from_ref(&package_path),
            Budget::default(),
        )
        .expect_err("已有编译生存会话必须拒绝重复安装");
    assert_eq!(error.code(), "compiled_survival.conflict");
    assert_eq!(
        existing.world().resource::<ActivePlugins>().ids(),
        active_before
    );
    assert_eq!(
        existing
            .world()
            .resource::<CompiledSurvivalHost>()
            .simulation()
            .simulation_identity_bytes(),
        rules_before
    );
    assert_eq!(
        existing.world().resource::<GameDefinition>().fingerprint(),
        definition_before
    );
    assert_eq!(
        existing
            .world()
            .resource::<GameDefinition>()
            .objects()
            .generation(),
        objects_before
    );
    assert_eq!(existing.world().entities().len(), entities_before);

    // 新 App 的编译失败不发布任何资源或插件。
    let mut fresh = base_app();
    let prepared = CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .prepare()
        .unwrap();
    let error = prepared
        .install_compiled_survival_with_packages(
            &mut fresh,
            std::slice::from_ref(&package_path),
            Budget::default(),
        )
        .expect_err("失败构建不得发布新会话");
    assert_eq!(error.code(), "compiled_survival.packages");
    assert!(fresh.world().get_resource::<ActivePlugins>().is_none());
    assert!(fresh.world().get_resource::<ActorRuntime>().is_none());
    assert!(fresh.world().get_resource::<ResolvedActions>().is_none());
    assert!(fresh.world().get_resource::<GameDefinition>().is_none());
    assert!(fresh
        .world()
        .get_resource::<CompiledSurvivalHost>()
        .is_none());
    assert!(fresh.world().get_resource::<SimulationState>().is_none());
    assert!(!fresh.is_plugin_added::<game_engine::sim::EngineSetPlugin>());
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-guide-{tag}-{}-{nanos}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(path, text).expect("write test file");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn slot_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1000);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "voxeldustry-guide-slot-{tag}-{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn compiled_survival_app() -> App {
    let mut app = base_app();
    CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .prepare()
        .unwrap()
        .install_compiled_survival(&mut app)
        .expect("正式编译生存装配应成功");
    app.finish();
    app.cleanup();
    app.world_mut().init_resource::<StableIdAllocator>();
    app.world_mut()
        .resource_mut::<StableIdAllocator>()
        .restore(43);
    app
}

fn spawn_survivor(app: &mut App) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .expect("玩家原型");
    let entity = spawn_actor(app.world_mut(), archetype).expect("生成玩家 Actor");
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(42),
        ExactHealth::full(5),
        Hunger::new(0, 10).unwrap(),
    ));
    entity
}

/// P06: 相同定义保持稳定身份，改变定义会改变身份；正式 API4 生存槽位按冻结
/// 定义恢复并拒绝不兼容候选，且不改写原磁盘字节。
#[test]
fn p06_api4_definition_identity_and_disk_restore_preserve_frozen_definition() {
    let builder = || CoreGameBuilder::default().profile(&["gameplay", "death", "stable_id"]);
    let first_definition = builder().prepare().unwrap().definition().fingerprint();
    let second_definition = builder().prepare().unwrap().definition().fingerprint();
    assert_eq!(first_definition, second_definition);
    let changed_definition = CoreGameBuilder::default()
        .profile(&["gameplay", "death", "camera", "stable_id"])
        .prepare()
        .unwrap()
        .definition()
        .fingerprint();
    assert_ne!(first_definition, changed_definition);

    let host = CompiledSurvivalHost::builtin().unwrap();
    let host_again = CompiledSurvivalHost::builtin().unwrap();
    assert_eq!(
        host.simulation().simulation_identity_bytes(),
        host_again.simulation().simulation_identity_bytes()
    );
    let lab = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../game-engine/tests/fixtures/incubator/lab");
    let host_with_lab =
        CompiledSurvivalHost::from_packages(std::slice::from_ref(&lab), Budget::default())
            .expect("普通 API4 包应与可信 core 共同编译");
    assert_ne!(
        host.simulation().simulation_identity_bytes(),
        host_with_lab.simulation().simulation_identity_bytes()
    );

    let root = slot_dir("p06");
    let mut live = compiled_survival_app();
    let entity = spawn_survivor(&mut live);
    for tick in 1..=61 {
        live.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(live.world()).expect("新版模拟状态");
        assert_eq!(state.tick(), tick);
        assert!(state.fault().is_none());
    }
    assert_eq!(live.world().get::<ExactHealth>(entity).unwrap().current, 4);
    let mut slot = SurvivalSlot::create(&root, live.world_mut()).unwrap();
    assert_eq!(slot.save(live.world_mut()).unwrap().generation, 1);
    let manifest_before = std::fs::read(root.join("manifest.bin")).unwrap();
    drop(live);
    drop(slot);

    let candidate = compiled_survival_app();
    let (mut restored, _dynamic, _slot) =
        SurvivalSlot::open(&root, candidate).expect("冻结定义一致的正式候选必须恢复槽位");
    let restored_entity = restored
        .world_mut()
        .query::<(Entity, &StableEntityId)>()
        .iter(restored.world())
        .find_map(|(entity, id)| (id.0 == 42).then_some(entity))
        .expect("稳定主体 42 恢复");
    assert_eq!(
        restored
            .world()
            .get::<ExactHealth>(restored_entity)
            .unwrap()
            .current,
        4
    );
    assert_eq!(sim_state(restored.world()).unwrap().tick(), 61);
    for _ in 0..60 {
        restored.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(
        restored
            .world()
            .get::<ExactHealth>(restored_entity)
            .unwrap()
            .current,
        3,
        "恢复后继续按同一冻结定义每 60 tick 扣 1"
    );
    assert_eq!(
        std::fs::read(root.join("manifest.bin")).unwrap(),
        manifest_before,
        "打开槽位不得改写原清单字节"
    );

    let prepared = CoreGameBuilder::default()
        .profile(&["gameplay", "death", "stable_id"])
        .prepare()
        .unwrap();
    let mut candidate = base_app();
    prepared
        .install_compiled_survival_with_packages(
            &mut candidate,
            std::slice::from_ref(&lab),
            Budget::default(),
        )
        .expect("不同定义的候选应可安装");
    let error = match SurvivalSlot::open(&root, candidate) {
        Ok(_) => panic!("不同冻结定义必须拒绝打开旧槽位"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("identity")
            || error.to_string().contains("定义")
            || error.to_string().contains("mismatch"),
        "错误应指出定义/身份不匹配：{error}"
    );
    assert_eq!(
        std::fs::read(root.join("manifest.bin")).unwrap(),
        manifest_before
    );
    let _ = std::fs::remove_dir_all(root);
}

static ALPHA_MANIFEST: ModManifest = ModManifest {
    id: "alpha",
    version: 1,
    engine_api: 1,
    load_after: &[],
    load_after_optional: &[],
    conflicts: &[],
    exclusive_groups: &[],
    params: &[],
    actions: &["alpha_one", "alpha_two"],
    presentation: &[],
};

static BETA_MANIFEST: ModManifest = ModManifest {
    id: "beta",
    version: 1,
    engine_api: 1,
    load_after: &[],
    load_after_optional: &[],
    conflicts: &[],
    exclusive_groups: &[],
    params: &[],
    actions: &["beta_only"],
    presentation: &[],
};

struct AlphaMod;
struct BetaMod;

impl Mod<CoreSpec> for AlphaMod {
    fn manifest(&self) -> &'static ModManifest {
        &ALPHA_MANIFEST
    }
}

impl Mod<CoreSpec> for BetaMod {
    fn manifest(&self) -> &'static ModManifest {
        &BETA_MANIFEST
    }
}

fn input_session_app<M: Mod<CoreSpec>>(module: M) -> App {
    let mut app = base_app();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    CoreGameBuilder::new(CoreMods::new().push(module), &BTreeMap::new())
        .profile(&["input", "stable_id"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app.finish();
    app.cleanup();
    app
}

fn submit_action(app: &mut App, action: &str, seq: u64) {
    let table = app.world().resource::<ResolvedActions>().table().to_vec();
    let (frame, unknown) = RawInputFrame::from_names_with_table(
        &table,
        [] as [&str; 0],
        [action],
        [] as [&str; 0],
        (0.0, 0.0),
        (0.0, 0.0),
        seq,
        0,
    );
    assert!(unknown.is_empty(), "本会话应认识动作 {action}");
    app.world()
        .resource::<InputStaging>()
        .submit(InputSourceId(1), frame);
    let dt = app.world().resource::<Time<Fixed>>().timestep();
    app.world_mut()
        .resource_mut::<Time<Fixed>>()
        .accumulate_overstep(dt);
    app.update();
}

fn pressed_events(app: &App) -> Vec<InputActionPressed> {
    let messages = app.world().resource::<Messages<InputActionPressed>>();
    messages.get_cursor().read(messages).copied().collect()
}

/// B05: 两个并存 App 各自使用不同动作表；行帧/派生事件不串会话，会话重置后
/// 不保留旧按键边沿或按住状态。
#[test]
fn b05_two_action_tables_do_not_cross_sessions_and_reset_clears_input() {
    let mut alpha_app = input_session_app(AlphaMod);
    let mut beta_app = input_session_app(BetaMod);

    {
        let world = alpha_app.world();
        let actions = world.resource::<ResolvedActions>();
        assert!(actions.lookup("alpha_one").is_some());
        assert!(actions.lookup("alpha_two").is_some());
        assert!(actions.lookup("beta_only").is_none());
        let world = beta_app.world();
        let actions = world.resource::<ResolvedActions>();
        assert!(actions.lookup("beta_only").is_some());
        assert!(actions.lookup("alpha_one").is_none());
        assert!(actions.lookup("alpha_two").is_none());
        assert_eq!(
            world
                .resource::<GameDefinition>()
                .tables()
                .actions()
                .lookup("beta_only"),
            actions.lookup("beta_only")
        );
    }

    let source = InputSourceId(1);
    for app in [&mut alpha_app, &mut beta_app] {
        let world = app.world_mut();
        let target = world
            .spawn((
                StableEntityId(7),
                PlayerInput::NONE,
                ControlledBy { source },
            ))
            .id();
        world
            .resource_mut::<StableEntityIndex>()
            .insert(StableEntityId(7), target);
        world.spawn((
            InputSource { id: source },
            ControlsEntity {
                target: StableEntityId(7),
            },
        ));
    }

    submit_action(&mut alpha_app, "alpha_two", 1);
    submit_action(&mut beta_app, "beta_only", 1);

    let alpha_expected = alpha_app
        .world()
        .resource::<ResolvedActions>()
        .lookup("alpha_two")
        .unwrap()
        .action;
    let beta_expected = beta_app
        .world()
        .resource::<ResolvedActions>()
        .lookup("beta_only")
        .unwrap()
        .action;
    assert_ne!(
        alpha_expected, beta_expected,
        "测试需用不同动作 ID 才能识别串表"
    );

    let alpha_events = pressed_events(&alpha_app);
    let beta_events = pressed_events(&beta_app);
    assert_eq!(alpha_events.len(), 1);
    assert_eq!(alpha_events[0].entity, StableEntityId(7));
    assert_eq!(alpha_events[0].action, alpha_expected);
    assert_eq!(beta_events.len(), 1);
    assert_eq!(beta_events[0].entity, StableEntityId(7));
    assert_eq!(beta_events[0].action, beta_expected);

    let alpha_target = {
        let world = alpha_app.world_mut();
        world
            .query_filtered::<Entity, With<ControlledBy>>()
            .single(world)
            .unwrap()
    };
    let alpha_input = alpha_app.world().resource::<ResolvedActions>();
    let alpha_mask = alpha_input.mask_of_name("alpha_two").unwrap();
    let beta_mask = beta_app
        .world()
        .resource::<ResolvedActions>()
        .mask_of_name("beta_only")
        .unwrap();
    assert_eq!(
        alpha_app
            .world()
            .get::<PlayerInput>(alpha_target)
            .unwrap()
            .pressed,
        alpha_mask.0
    );
    assert_eq!(beta_mask.0, 1u64 << 15);

    // Godot 侧桥接：会话重置清空暂存与旧边沿，不把旧会话最后按键带入新世界。
    let table = alpha_app
        .world()
        .resource::<ResolvedActions>()
        .table()
        .to_vec();
    let bridge = ClientBridge::new(1);
    let (frame, unknown) = RawInputFrame::from_names_with_table(
        &table,
        ["alpha_two"],
        ["alpha_two"],
        [] as [&str; 0],
        (0.0, 0.0),
        (0.0, 0.0),
        9,
        123,
    );
    assert!(unknown.is_empty());
    bridge.submit_input_frame(source, frame, 0);
    assert_eq!(bridge.submitted_frames(), 1);
    assert_eq!(bridge.input.source_count(), 1);

    let restarted = bridge.reset(2);
    assert_eq!(restarted.session(), 2);
    assert_eq!(restarted.submitted_frames(), 0);
    assert_eq!(restarted.unknown_actions(), 0);
    assert_eq!(restarted.input.source_count(), 0);
    assert!(
        restarted.input.take_for_tick(source).is_none(),
        "重启后的会话不得残留旧按键边沿或按住状态"
    );
}
