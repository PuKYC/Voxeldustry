use crate::{
    app::{CoreGameBuilder, GameDefinition},
    gameplay::{DeathPlugin, GameplayPlugin},
    privacy::ExactHealth,
    rules::{
        source::rules_checksum_v2, Hunger, PreparedRules, RuleCheckpoint, RuleFault, RuleTick,
        SimulationRole,
    },
};
use bevy::prelude::*;
use game_engine::identity::StableEntityId;
use std::time::Duration;

fn simulation(rules: PreparedRules, step: Duration) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(SimulationRole::OfflineAuthority)
        .insert_resource(Time::<Fixed>::from_duration(step))
        .insert_resource(rules)
        .add_plugins((GameplayPlugin, DeathPlugin));
    app
}

fn advance_step(app: &mut App) {
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<RuleFault>().0, None);
}

#[test]
fn in_memory_restore_validates_full_identity_and_fixed_step() {
    let rules = PreparedRules::builtin(true).unwrap();
    let step = Duration::from_millis(20);
    let mut live = simulation(rules.clone(), step);
    live.world_mut().spawn((
        StableEntityId(42),
        ExactHealth::full(2),
        Hunger::new(1, 10).unwrap(),
    ));
    advance_step(&mut live);
    let expected = rules_checksum_v2(live.world_mut());

    let mut matching = simulation(rules.clone(), step);
    RuleCheckpoint::capture(live.world_mut())
        .unwrap()
        .restore(matching.world_mut())
        .unwrap();
    assert_eq!(rules_checksum_v2(matching.world_mut()), expected);

    let mut wrong_rules = simulation(PreparedRules::builtin(false).unwrap(), step);
    let error = RuleCheckpoint::capture(live.world_mut())
        .unwrap()
        .restore(wrong_rules.world_mut())
        .unwrap_err();
    assert_eq!(error, "simulation definition mismatch");
    assert_eq!(wrong_rules.world().resource::<RuleTick>(), &RuleTick(0));

    let mut wrong_step = simulation(rules, Duration::from_millis(25));
    let error = RuleCheckpoint::capture(live.world_mut())
        .unwrap()
        .restore(wrong_step.world_mut())
        .unwrap_err();
    assert_eq!(error, "simulation definition mismatch");
    assert_eq!(wrong_step.world().resource::<RuleTick>(), &RuleTick(0));
}

#[test]
fn in_memory_restore_validates_core_definition_beyond_rules_fingerprint() {
    let step = Duration::from_millis(20);
    let build = |profile: &[&str]| {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(Time::<Fixed>::from_duration(step));
        CoreGameBuilder::default()
            .profile(profile)
            .offline_rules(true)
            .prepare()
            .unwrap()
            .install(&mut app);
        app
    };
    let mut base = build(&["death"]);
    let mut other = build(&["death", "camera"]);
    assert_eq!(
        base.world().resource::<PreparedRules>().fingerprint(),
        other.world().resource::<PreparedRules>().fingerprint(),
        "测试必须只改变宿主定义身份，保持规则指纹一致"
    );
    assert_ne!(
        base.world().resource::<GameDefinition>().fingerprint(),
        other.world().resource::<GameDefinition>().fingerprint()
    );
    let error = RuleCheckpoint::capture(base.world_mut())
        .unwrap()
        .restore(other.world_mut())
        .unwrap_err();
    assert_eq!(error, "simulation definition mismatch");
    assert_eq!(other.world().resource::<RuleTick>(), &RuleTick(0));
}
