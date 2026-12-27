//! C03：可下调步预算、整批拒绝、故障可定位与故障步不可保存。
use super::{Active, RuleCommandBudget, RuleFault, State, MAX_COMMANDS};
use crate::gameplay::{
    death::{DamageEvent, DeathPlugin, Deaths},
    GameplayPlugin,
};
use crate::package::{LoadedPackage, PackageData, PackageManifest};
use crate::privacy::ExactHealth;
use crate::rules::{
    source, Hunger, PreparedRules, RuleCheckpoint, RuleMetrics, RuleSaveSession, SimulationRole,
};
use bevy::prelude::*;
use game_engine::identity::StableEntityId;

fn package(id: &str, path: &str, text: &str) -> LoadedPackage {
    LoadedPackage {
        source: id.into(),
        manifest: PackageManifest {
            id: id.into(),
            version: 1,
            engine_api: 2,
            load_after: vec![],
            load_after_optional: vec![],
            conflicts: vec![],
            exclusive_groups: vec![],
            actions: vec![],
            input_bindings: vec![],
            params: vec![],
            presentation: vec![],
            data: vec![],
            rules: vec![path.to_owned()],
            scripts: vec![],
        },
        data: vec![],
        rules: vec![PackageData {
            path: path.to_owned(),
            text: text.to_owned(),
        }],
        scripts: vec![],
    }
}

fn burn_rules() -> PreparedRules {
    let text = r#"{
        "schema": 1,
        "definitions": [
            {
                "id": "modpack:burn_a",
                "enabled": true,
                "phase": "pre_combat",
                "priority": 0,
                "when": { "attribute": "core:hunger", "lte": 10 },
                "trigger": { "type": "on_enter" },
                "actions": [{ "type": "core:damage", "amount": 1 }]
            },
            {
                "id": "modpack:burn_b",
                "enabled": true,
                "phase": "pre_combat",
                "priority": 0,
                "when": { "attribute": "core:hunger", "lte": 10 },
                "trigger": { "type": "on_enter" },
                "actions": [{ "type": "core:damage", "amount": 1 }]
            }
        ],
        "overrides": []
    }"#;
    let packages = [package("modpack", "rules/probe.jsonc", text)];
    source::with_options(&packages, source::Options::survival(false))
        .unwrap()
        .into_prepared()
}

fn app(prepared: PreparedRules, budget: Option<usize>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(SimulationRole::OfflineAuthority)
        .insert_resource(prepared);
    if let Some(budget) = budget {
        app.insert_resource(RuleCommandBudget(budget));
    }
    app.add_plugins((GameplayPlugin, DeathPlugin));
    app
}

fn spawn_subject(app: &mut App, id: u64, hunger: i32) -> Entity {
    app.world_mut()
        .spawn((
            StableEntityId(id),
            ExactHealth::full(10),
            Hunger::new(hunger, 10).unwrap(),
        ))
        .id()
}

#[test]
fn lowered_budget_rejects_whole_batch_and_locates_rule_origin() {
    let mut app = app(burn_rules(), Some(1));
    let target = spawn_subject(&mut app, 1, 10);
    app.world_mut().run_schedule(FixedUpdate);

    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("over-budget phase must fault");
    assert!(
        fault.contains("rule commands exceed budget: 0 + 2 > 1"),
        "{fault}"
    );
    assert!(fault.contains("modpack:burn_b"), "{fault}");
    assert!(fault.contains("package=modpack"), "{fault}");
    assert!(fault.contains("file=rules/probe.jsonc"), "{fault}");
    assert!(
        fault.contains("location=modpack/rules/probe.jsonc"),
        "{fault}"
    );
    assert!(fault.contains("index 3"), "{fault}");
    assert!(fault.contains("phase PreCombat"), "{fault}");
    assert!(fault.contains("batch 0"), "{fault}");

    let world = app.world();
    assert_eq!(world.get::<ExactHealth>(target).unwrap().current, 10);
    assert!(world.resource::<Messages<DamageEvent>>().is_empty());
    assert!(world.resource::<State>().active.is_empty());
    let metrics = world.resource::<RuleMetrics>();
    assert_eq!((metrics.commands, metrics.committed), (2, 0));

    let error = RuleCheckpoint::freeze(app.world_mut()).unwrap_err();
    assert!(error.contains("faulted rules"), "{error}");
    assert!(RuleCheckpoint::capture(app.world_mut()).is_err());
}

#[test]
fn default_budget_and_missing_resource_allow_small_batch() {
    let mut default_app = app(burn_rules(), None);
    assert_eq!(
        default_app.world().resource::<RuleCommandBudget>().0,
        MAX_COMMANDS
    );
    let target = spawn_subject(&mut default_app, 1, 10);
    default_app.world_mut().run_schedule(FixedUpdate);
    assert!(default_app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(
        default_app
            .world()
            .get::<ExactHealth>(target)
            .unwrap()
            .current,
        8
    );

    let mut missing_app = app(burn_rules(), None);
    missing_app
        .world_mut()
        .remove_resource::<RuleCommandBudget>();
    let target = spawn_subject(&mut missing_app, 1, 10);
    missing_app.world_mut().run_schedule(FixedUpdate);
    assert!(missing_app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(
        missing_app
            .world()
            .get::<ExactHealth>(target)
            .unwrap()
            .current,
        8
    );
}

#[test]
fn single_rule_100k_due_still_faults_at_default_budget() {
    let prepared = PreparedRules::builtin(true).unwrap();
    let starvation = prepared
        .program
        .rules()
        .iter()
        .position(|rule| rule.id == "core:starvation")
        .unwrap();
    let mut app = app(prepared, None);
    let mut sample = None;
    {
        let world = app.world_mut();
        for i in 0..100_000u64 {
            let entity = world
                .spawn((
                    StableEntityId(i + 1),
                    ExactHealth::full(2),
                    Hunger::new(0, 10).unwrap(),
                ))
                .id();
            sample.get_or_insert(entity);
        }
        for _ in 0..60 {
            world.run_schedule(FixedUpdate);
            assert!(world.resource::<RuleFault>().0.is_none());
        }
        world.run_schedule(FixedUpdate);
    }
    let sample = sample.unwrap();
    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("100k due commands must exceed default budget");
    assert!(
        fault.contains("rule commands exceed budget: 0 + 100000 > 65536"),
        "{fault}"
    );
    assert!(fault.contains("core:starvation"), "{fault}");
    assert!(fault.contains("package=core"), "{fault}");
    assert!(fault.contains("file=rules/starvation.jsonc"), "{fault}");
    assert!(fault.contains("phase PreCombat"), "{fault}");
    assert!(fault.contains("batch 0"), "{fault}");
    assert_eq!(app.world().get::<ExactHealth>(sample).unwrap().current, 2);
    assert!(app.world().resource::<Messages<DamageEvent>>().is_empty());
    {
        let state = app.world().resource::<State>();
        assert_eq!(state.active.len(), 100_000);
        assert!(state
            .active
            .values()
            .all(|entries| entries.get(&starvation) == Some(&Active::Due(61))));
    }
    let error = RuleCheckpoint::freeze(app.world_mut()).unwrap_err();
    assert!(error.contains("faulted rules"), "{error}");
}

fn spawn_local_subject(app: &mut App, hunger: i32) -> Entity {
    app.world_mut()
        .spawn((ExactHealth::full(10), Hunger::new(hunger, 10).unwrap()))
        .id()
}

#[test]
fn offline_save_session_requires_stable_ids_before_settlement() {
    let mut app = app(burn_rules(), None);
    app.insert_resource(RuleSaveSession(None));
    let target = spawn_local_subject(&mut app, 10);
    app.world_mut().run_schedule(FixedUpdate);

    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("offline save session must reject missing stable ID");
    assert!(fault.contains("missing stable ID"), "{fault}");
    assert_eq!(app.world().get::<ExactHealth>(target).unwrap().current, 10);
    assert!(app.world().resource::<Messages<DamageEvent>>().is_empty());
    assert!(app.world().resource::<State>().active.is_empty());
    assert!(RuleCheckpoint::freeze(app.world_mut()).is_err());
}

#[test]
fn server_authority_rejects_missing_stable_id_before_settlement() {
    let mut app = app(burn_rules(), None);
    *app.world_mut().resource_mut::<SimulationRole>() = SimulationRole::ServerAuthority;
    let target = spawn_local_subject(&mut app, 10);
    app.world_mut().run_schedule(FixedUpdate);

    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("server authority must reject missing stable ID");
    assert!(fault.contains("missing stable ID"), "{fault}");
    assert_eq!(app.world().get::<ExactHealth>(target).unwrap().current, 10);
    assert!(app.world().resource::<Messages<DamageEvent>>().is_empty());
    assert!(app.world().resource::<State>().active.is_empty());
}

#[test]
fn offline_save_session_rejects_duplicate_and_rebound_stable_ids() {
    let mut duplicate = app(burn_rules(), None);
    duplicate.insert_resource(RuleSaveSession(None));
    let first = duplicate
        .world_mut()
        .spawn((
            StableEntityId(1),
            ExactHealth::full(10),
            Hunger::new(10, 10).unwrap(),
        ))
        .id();
    let second = duplicate
        .world_mut()
        .spawn((
            StableEntityId(1),
            ExactHealth::full(10),
            Hunger::new(10, 10).unwrap(),
        ))
        .id();
    duplicate.world_mut().run_schedule(FixedUpdate);
    let fault = duplicate
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("duplicate stable ID must fault");
    assert!(
        fault.contains("duplicate or rebound stable ID 1"),
        "{fault}"
    );
    assert_eq!(
        duplicate.world().get::<ExactHealth>(first).unwrap().current,
        10
    );
    assert_eq!(
        duplicate
            .world()
            .get::<ExactHealth>(second)
            .unwrap()
            .current,
        10
    );
    assert!(duplicate
        .world()
        .resource::<Messages<DamageEvent>>()
        .is_empty());

    let mut rebound = app(burn_rules(), None);
    rebound.insert_resource(RuleSaveSession(None));
    let target = rebound
        .world_mut()
        .spawn((
            StableEntityId(1),
            ExactHealth::full(10),
            Hunger::new(10, 10).unwrap(),
        ))
        .id();
    rebound.world_mut().run_schedule(FixedUpdate);
    assert!(rebound.world().resource::<RuleFault>().0.is_none());
    assert_eq!(
        rebound.world().get::<ExactHealth>(target).unwrap().current,
        8
    );
    rebound
        .world_mut()
        .entity_mut(target)
        .insert(StableEntityId(2));
    rebound.world_mut().run_schedule(FixedUpdate);
    let fault = rebound
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("rebound stable ID must fault");
    assert!(
        fault.contains("duplicate or rebound stable ID 2"),
        "{fault}"
    );
    assert_eq!(
        rebound.world().get::<ExactHealth>(target).unwrap().current,
        8
    );
}

#[test]
fn strict_session_activation_rejects_preexisting_local_subject() {
    let mut app = app(burn_rules(), None);
    let target = spawn_local_subject(&mut app, 10);
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(app.world().get::<ExactHealth>(target).unwrap().current, 8);

    app.insert_resource(RuleSaveSession(None));
    app.world_mut().run_schedule(FixedUpdate);
    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("strict activation must scan existing subjects");
    assert!(fault.contains("missing stable ID"), "{fault}");
    assert_eq!(app.world().get::<ExactHealth>(target).unwrap().current, 8);
}

#[test]
fn strict_session_rejects_reused_stable_id_after_despawn() {
    let mut app = app(burn_rules(), None);
    app.insert_resource(RuleSaveSession(None));
    let first = app
        .world_mut()
        .spawn((
            StableEntityId(7),
            ExactHealth::full(10),
            Hunger::new(10, 10).unwrap(),
        ))
        .id();
    app.world_mut().run_schedule(FixedUpdate);
    assert!(app.world().resource::<RuleFault>().0.is_none());
    assert_eq!(app.world().get::<ExactHealth>(first).unwrap().current, 8);

    // 手动运行 FixedUpdate 不轮换消息。只检查第二步是否发出了新伤害。
    let mut damage = app
        .world()
        .resource::<Messages<DamageEvent>>()
        .get_cursor_current();
    app.world_mut().despawn(first);
    let second = app
        .world_mut()
        .spawn((
            StableEntityId(7),
            ExactHealth::full(10),
            Hunger::new(10, 10).unwrap(),
        ))
        .id();
    app.world_mut().run_schedule(FixedUpdate);
    let fault = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("reused stable ID must fault in strict session");
    assert!(
        fault.contains("duplicate or rebound stable ID 7"),
        "{fault}"
    );
    assert_eq!(app.world().get::<ExactHealth>(second).unwrap().current, 10);
    assert!(damage
        .read(app.world().resource::<Messages<DamageEvent>>())
        .next()
        .is_none());
}

#[test]
fn local_compatibility_still_settles_without_stable_ids_or_save_session() {
    let mut local = app(burn_rules(), None);
    let target = spawn_local_subject(&mut local, 10);
    local.world_mut().run_schedule(FixedUpdate);
    assert!(local.world().resource::<RuleFault>().0.is_none());
    assert_eq!(local.world().get::<ExactHealth>(target).unwrap().current, 8);

    let mut death = app(PreparedRules::builtin(false).unwrap(), None);
    let dying = death
        .world_mut()
        .spawn(ExactHealth { current: 0, max: 1 })
        .id();
    death.world_mut().run_schedule(FixedUpdate);
    death.world_mut().run_schedule(FixedUpdate);
    assert!(death.world().resource::<RuleFault>().0.is_none());
    assert_eq!(death.world().resource::<Deaths>().count, 1);
    assert!(death.world().get_entity(dying).is_err());
}
