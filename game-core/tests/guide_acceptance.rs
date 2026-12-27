//! Implementation-guide v1.1 acceptance assertions over public APIs:
//! D02 profile matrix, B02 build diagnostics/rollback, P06 package/disk identity
//! and B05 per-session action/input isolation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bevy::prelude::*;
use bevy::time::TimeUpdateStrategy;
use game_core::{
    app::{CoreGame, CoreGameBuilder, GameDefinition},
    input::{
        control::{ControlledBy, ControlsEntity, InputSource, InputSourceId},
        raw::RawInputFrame,
        snapshot::PlayerInput,
        staging::InputStaging,
    },
    mods::CoreMods,
    package::{load_package, LoadedPackage, PackageData, PackageManifest},
    privacy::ExactHealth,
    rules::{
        source::{self, world_identity},
        Deaths, Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleTick,
    },
    spec::{ClientBridge, CoreSpec},
    world::{readonly_excluded_plugins, resolve_plugins, ActivePlugins, ReadOnlySession},
};
use game_engine::{
    actor::ActorRuntime,
    identity::{StableEntityId, StableEntityIndex},
    input::{events::InputActionPressed, ResolvedActions},
    modding::{Mod, ModManifest},
    save::{read_world_meta_with_frozen, write_world_meta_with_frozen, SavePaths, WorldMeta},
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

fn install_profile(profile: &[&str], offline_rules: Option<bool>) -> App {
    let mut app = base_app();
    let mut builder = CoreGameBuilder::default().profile(profile);
    if let Some(survival) = offline_rules {
        builder = builder.offline_rules(survival);
    }
    builder.prepare().unwrap().install(&mut app);
    app
}

/// D02: world-only、最小 death、完整默认 profile 与只读 profile 都能独立启动并
/// 运行若干固定/更新帧，裁掉的模块不会要求额外资源。
#[test]
fn d02_profile_matrix_starts_and_ticks_with_only_selected_modules() {
    // world-only：不装玩法、死亡、规则、Actor 或输入链。
    let app = install_profile(&["world"], None);
    assert_eq!(app.world().resource::<ActivePlugins>().ids(), &["world"]);
    assert!(app.world().get_resource::<PreparedRules>().is_none());
    assert!(app.world().get_resource::<ActorRuntime>().is_none());
    assert!(app.world().get_resource::<RuleTick>().is_none());
    #[cfg(feature = "physics")]
    assert!(app
        .world()
        .contains_resource::<game_engine::voxel::VoxelSolidity>());
    run_frames(app, 3);

    // 最小 death profile：自动补齐 gameplay，带规则与 Actor 运行时不缺资源。
    let app = install_profile(&["death"], Some(true));
    let active = app.world().resource::<ActivePlugins>().ids();
    assert!(active.contains(&"death"));
    assert!(active.contains(&"gameplay"));
    assert!(
        !active.contains(&"terrain"),
        "最小 death 不应拉入未选择的完整世界模块"
    );
    assert!(app.world().resource::<PreparedRules>().survival());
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
    // 未显式建档的旧入口沿用内置死亡规则，不安装冻结 PreparedRules。
    assert!(app.world().get_resource::<PreparedRules>().is_none());
    assert!(app.world().get_resource::<RuleTick>().is_some());
    run_frames(app, 3);

    // 只读 profile：无档也可装配 Startup/更新/固定帧，但不装推进模拟的模块。
    let mut app = base_app();
    CoreGameBuilder::default()
        .read_only(true)
        .prepare()
        .unwrap()
        .install(&mut app);
    assert!(app.world().contains_resource::<ReadOnlySession>());
    assert!(app.world().get_resource::<PreparedRules>().is_none());
    assert!(app.world().get_resource::<ActorRuntime>().is_none());
    assert!(app.world().get_resource::<RuleTick>().is_none());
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

/// D02 的关闭物理分支：无 `physics` feature 的构建仍能启动各 profile 并跑帧。
#[cfg(not(feature = "physics"))]
#[test]
fn d02_profiles_start_and_tick_without_physics_feature() {
    for app in [
        install_profile(&["world"], None),
        install_profile(&["death"], Some(true)),
        {
            let mut app = base_app();
            CoreGameBuilder::default()
                .prepare()
                .unwrap()
                .install(&mut app);
            app
        },
        {
            let mut app = base_app();
            CoreGameBuilder::default()
                .read_only(true)
                .prepare()
                .unwrap()
                .install(&mut app);
            app
        },
    ] {
        assert!(app
            .world()
            .get_resource::<RuleFault>()
            .is_none_or(|fault| fault.0.is_none()));
        run_frames(app, 3);
    }
}

fn rule_package(id: &str, version: u32, file: &str, text: &str) -> LoadedPackage {
    LoadedPackage {
        source: PathBuf::from(format!("/tmp/{id}")),
        manifest: PackageManifest {
            id: id.to_string(),
            version,
            engine_api: 2,
            load_after: Vec::new(),
            load_after_optional: Vec::new(),
            conflicts: Vec::new(),
            exclusive_groups: Vec::new(),
            actions: Vec::new(),
            input_bindings: Vec::new(),
            params: Vec::new(),
            presentation: Vec::new(),
            data: Vec::new(),
            rules: vec![file.to_string()],
            scripts: Vec::new(),
        },
        data: Vec::new(),
        rules: vec![PackageData {
            path: file.to_string(),
            text: text.to_string(),
        }],
        scripts: Vec::new(),
    }
}

/// B02: 最后一个包引用不存在的规则属性时，构建在预检阶段失败且错误带包名、
/// 文件名与字段路径；旧 App 原样保留，新 App 没有任何已安装系统/资源。
#[test]
fn b02_last_package_unknown_attribute_reports_location_and_installs_nothing() {
    let first = rule_package(
        "firstpkg",
        1,
        "rules/ok.jsonc",
        r#"{"schema":1,"definitions":[],"overrides":[]}"#,
    );
    let last = rule_package(
        "lastpkg",
        1,
        "rules/bad.jsonc",
        r#"{
            "schema": 1,
            "definitions": [{
                "id": "lastpkg:bad",
                "enabled": true,
                "phase": "pre_combat",
                "priority": 0,
                "when": { "attribute": "core:missing", "lte": 0 },
                "trigger": { "type": "on_enter" },
                "actions": [{ "type": "core:damage", "amount": 1 }]
            }],
            "overrides": []
        }"#,
    );
    let bad_mods = || {
        CoreMods::new()
            .push(first.to_mod::<CoreSpec>())
            .push(last.to_mod::<CoreSpec>())
    };
    let check_message = |message: &str| {
        assert!(message.contains("lastpkg"), "{message}");
        assert!(message.contains("rules/bad.jsonc"), "{message}");
        assert!(
            message.contains("when.attribute") || message.contains("attribute"),
            "{message}"
        );
    };

    let error = CoreGameBuilder::new(bad_mods(), &BTreeMap::new())
        .profile(&["death"])
        .offline_rules(true)
        .prepare()
        .err()
        .expect("不存在的属性必须使构建失败");
    check_message(&error.to_string());

    let detailed = CoreGameBuilder::new(bad_mods(), &BTreeMap::new())
        .profile(&["death"])
        .offline_rules(true)
        .try_prepare()
        .err()
        .expect("完整诊断入口也必须失败");
    assert_eq!(detailed.code(), "R001_UNKNOWN_FACT");
    let diagnostic = detailed
        .diagnostics()
        .iter()
        .find(|diagnostic| diagnostic.code.as_str() == "R001_UNKNOWN_FACT")
        .expect("应保留 R001 结构化诊断");
    let location = diagnostic.location.as_ref().expect("应带来源定位");
    assert_eq!(location.package, "lastpkg");
    assert_eq!(location.file, "rules/bad.jsonc");
    assert_eq!(location.pointer, "/definitions/0/when/attribute");
    assert!(location.line.is_some());
    assert_eq!(diagnostic.candidates, ["core:health", "core:hunger"]);
    assert_eq!(diagnostic.actual.as_deref(), Some("core:missing"));

    // 已有会话不受影响：准备失败不触碰目标 App 的资源或系统。
    let mut existing = install_profile(&["death"], Some(true));
    existing.finish();
    existing.cleanup();
    let active_before = existing.world().resource::<ActivePlugins>().ids().to_vec();
    let rules_before = existing.world().resource::<PreparedRules>().fingerprint();
    let definition_before = existing.world().resource::<GameDefinition>().fingerprint();
    let objects_before = existing
        .world()
        .resource::<GameDefinition>()
        .objects()
        .generation();
    assert!(CoreGameBuilder::new(bad_mods(), &BTreeMap::new())
        .profile(&["death"])
        .offline_rules(true)
        .prepare()
        .is_err());
    assert_eq!(
        existing.world().resource::<ActivePlugins>().ids(),
        active_before
    );
    assert_eq!(
        existing.world().resource::<PreparedRules>().fingerprint(),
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
    assert!(existing.world().get_resource::<ActorRuntime>().is_some());

    // 兼容入口 build_with_mods 的失败路径：最后一个包的动作名冲突在 prepare 阶段
    // 拒绝；旧 App 不变，新 App 没有装规则/Actor/动作表/对象层/插件记录。
    let mut first_conflict = first.clone();
    first_conflict.manifest.actions = vec!["first_action".to_string()];
    let mut last_conflict = last.clone();
    last_conflict.manifest.actions = vec!["jump".to_string()];
    let conflict_mods = || {
        CoreMods::new()
            .push(first_conflict.to_mod::<CoreSpec>())
            .push(last_conflict.to_mod::<CoreSpec>())
    };
    let error = CoreGame
        .build_with_mods(&mut existing, conflict_mods(), &BTreeMap::new())
        .expect_err("失败构建不得写入旧会话");
    assert!(error.to_string().contains("lastpkg"), "{error}");
    assert_eq!(
        existing.world().resource::<ActivePlugins>().ids(),
        active_before
    );
    assert_eq!(
        existing.world().resource::<PreparedRules>().fingerprint(),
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

    let mut fresh = App::new();
    fresh.add_plugins(MinimalPlugins);
    let error = CoreGame
        .build_with_mods(&mut fresh, conflict_mods(), &BTreeMap::new())
        .expect_err("失败构建不得发布新会话");
    assert!(error.to_string().contains("lastpkg"), "{error}");
    assert!(fresh.world().get_resource::<ActivePlugins>().is_none());
    assert!(fresh.world().get_resource::<PreparedRules>().is_none());
    assert!(fresh.world().get_resource::<ActorRuntime>().is_none());
    assert!(fresh.world().get_resource::<ResolvedActions>().is_none());
    assert!(fresh.world().get_resource::<GameDefinition>().is_none());
    assert!(fresh
        .world()
        .get_resource::<game_engine::modding::ObjectLayers>()
        .is_none());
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn write_rule_package_source(root: &Path, damage: i32, comment: &str) {
    std::fs::create_dir_all(root.join("rules")).unwrap();
    std::fs::write(
        root.join("mod.json"),
        r#"{"id":"hardmode","version":1,"engine_api":2,"rules":["rules/starve.jsonc"]}"#,
    )
    .unwrap();
    let text = format!(
        "{comment}{{\"schema\":1,\"definitions\":[],\"overrides\":[{{\"target\":\"core:starvation\",\"set\":{{\"damage_amount\":{damage}}}}}]}}\n"
    );
    std::fs::write(root.join("rules/starve.jsonc"), text).unwrap();
}

fn rules_fingerprint(package: &LoadedPackage) -> [u8; 32] {
    let program = source::from_packages(std::slice::from_ref(package), true).unwrap();
    PreparedRules::new(program, true).fingerprint()
}

fn rules_world(package: &LoadedPackage) -> (App, [u8; 32]) {
    let mods = CoreMods::new().push(package.to_mod::<CoreSpec>());
    let prepared = CoreGameBuilder::new(mods, &BTreeMap::new())
        .profile(&["death"])
        .offline_rules(true)
        .prepare()
        .unwrap();
    let definition = prepared.definition().fingerprint();
    let mut app = base_app();
    prepared.install(&mut app);
    app.finish();
    app.cleanup();
    (app, definition)
}

fn tick(app: &mut App, count: usize) {
    for _ in 0..count {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(app.world().resource::<RuleFault>().0, None);
    }
}

/// P06: 规则源文件改注释不改变定义/规则指纹；改伤害数值后新世界身份改变。
/// 旧 v3 档保留旧冻结程序与旧伤害值，包版本不兼容时正常恢复被拒绝。
#[test]
fn p06_package_identity_and_disk_restore_preserve_frozen_rules() {
    let dir = TempDir::new("p06");
    let package_dir = dir.path().join("pkg");
    write_rule_package_source(&package_dir, 1, "");
    let old_package = load_package(&package_dir).unwrap();

    write_rule_package_source(&package_dir, 1, "// cache-only comment\n");
    let commented_package = load_package(&package_dir).unwrap();
    assert_ne!(
        game_core::verify_mod::package_hash(&old_package),
        game_core::verify_mod::package_hash(&commented_package),
        "注释只应影响包内容缓存哈希"
    );
    let old_rules = rules_fingerprint(&old_package);
    assert_eq!(
        old_rules,
        rules_fingerprint(&commented_package),
        "注释不能改变规则/定义指纹"
    );
    assert_eq!(
        world_identity(old_rules, 0x5EED, 1),
        world_identity(rules_fingerprint(&commented_package), 0x5EED, 1)
    );

    write_rule_package_source(&package_dir, 2, "// value change\n");
    let new_package = load_package(&package_dir).unwrap();
    let new_rules = rules_fingerprint(&new_package);
    assert_ne!(old_rules, new_rules, "扣血量改变必须改变规则指纹");
    assert_ne!(
        world_identity(old_rules, 0x5EED, 1),
        world_identity(new_rules, 0x5EED, 1),
        "扣血量改变后新世界身份必须改变"
    );

    let (mut old_world, old_definition) = rules_world(&old_package);
    let entity = old_world
        .world_mut()
        .spawn((
            StableEntityId(42),
            ExactHealth::full(5),
            Hunger::new(0, 10).unwrap(),
        ))
        .id();
    tick(&mut old_world, 61); // tick 61 第一次饥饿扣血
    assert_eq!(old_world.world().resource::<RuleTick>().0, 61);
    assert_eq!(
        old_world
            .world()
            .get::<ExactHealth>(entity)
            .unwrap()
            .current,
        4,
        "旧世界每次扣 1"
    );
    let frozen = RuleCheckpoint::freeze(old_world.world_mut()).unwrap();

    let save_dir = dir.path().join("save");
    std::fs::create_dir_all(&save_dir).unwrap();
    let paths = SavePaths::new(&save_dir);
    let meta = WorldMeta {
        world_tick: 61,
        next_stable_entity_id: 43,
        ..default()
    };
    write_world_meta_with_frozen(&paths, &meta, Some(&frozen)).unwrap();
    let archive_bytes = std::fs::read(paths.world_meta()).unwrap();
    let (_, stored) = read_world_meta_with_frozen(&SavePaths::new(&save_dir))
        .unwrap()
        .unwrap();
    let stored = stored.expect("v3 archive must contain frozen simulation");
    assert_eq!(stored, frozen);

    // 用新包源码运行恢复：必须复用旧档冻结程序（扣血仍为 1）。
    let mods_new = CoreMods::new().push(new_package.to_mod::<CoreSpec>());
    let mut restored = CoreGameBuilder::new(mods_new, &BTreeMap::new())
        .profile(&["death"])
        .restore_simulation(&stored)
        .expect("同一包版本即使规则源变更，旧档也应恢复旧冻结程序");
    restored.finish();
    restored.cleanup();
    assert_eq!(
        restored.world().resource::<GameDefinition>().fingerprint(),
        old_definition,
        "旧档定义身份保留旧冻结程序"
    );
    let restored_entity = {
        let world = restored.world_mut();
        world
            .query::<(Entity, &StableEntityId)>()
            .iter(world)
            .find(|(_, id)| id.0 == 42)
            .map(|(entity, _)| entity)
            .expect("稳定主体 42 恢复")
    };
    tick(&mut restored, 60); // tick 121：下一个饥饿到期步
    assert_eq!(restored.world().resource::<RuleTick>().0, 121);
    assert_eq!(
        restored
            .world()
            .get::<ExactHealth>(restored_entity)
            .unwrap()
            .current,
        3,
        "旧档继续按旧冻结程序的 1 点伤害扣血"
    );
    assert_eq!(
        std::fs::read(paths.world_meta()).unwrap(),
        archive_bytes,
        "打开/恢复旧档不得改写原档字节"
    );

    // 新世界采用新包定义：身份变化且每次扣 2。
    let (mut new_world, new_definition) = rules_world(&new_package);
    assert_ne!(new_definition, old_definition);
    assert_ne!(
        world_identity(new_definition, 0x5EED, 1),
        world_identity(old_definition, 0x5EED, 1)
    );
    let new_entity = new_world
        .world_mut()
        .spawn((
            StableEntityId(42),
            ExactHealth::full(5),
            Hunger::new(0, 10).unwrap(),
        ))
        .id();
    tick(&mut new_world, 61);
    assert_eq!(new_world.world().resource::<RuleTick>().0, 61);
    assert_eq!(
        new_world
            .world()
            .get::<ExactHealth>(new_entity)
            .unwrap()
            .current,
        3,
        "新世界按新源码每次扣 2"
    );

    // 包版本不兼容：正常可写打开/恢复必须拒绝，且原档字节不变。
    let mut incompatible = new_package.clone();
    incompatible.manifest.version = 2;
    let mods_bad = CoreMods::new().push(incompatible.to_mod::<CoreSpec>());
    let error = match CoreGameBuilder::new(mods_bad, &BTreeMap::new())
        .profile(&["death"])
        .restore_simulation(&stored)
    {
        Ok(_) => panic!("包版本不兼容必须拒绝正常恢复"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("指纹"),
        "错误应指出定义/指纹不匹配：{error}"
    );
    assert_eq!(std::fs::read(paths.world_meta()).unwrap(), archive_bytes);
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
