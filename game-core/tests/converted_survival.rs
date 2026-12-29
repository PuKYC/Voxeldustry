//! 旧生存规则转换为可信 API4 生存宿主后的独立验收（RFC §7.4 / M4）。

use bevy::prelude::*;
use game_core::{
    app::CoreGameBuilder,
    privacy::ExactHealth,
    rules::{
        source::{self, Options},
        Action, DamageEvent, Deaths, EventDeath, Hunger, PreparedRules, Program, Rule, RuleTick,
        Trigger,
    },
    simulation_rules::{
        CompiledSurvivalHost, DEATH_RULE_ID, GAMEPLAY_DAMAGE_OP, GAMEPLAY_DEATH_OP,
        HOST_REQUEST_VERSION, STARVATION_RULE_ID,
    },
};
use game_engine::{
    actor::{spawn_actor, ActorRuntime},
    definition::rules::HostRequestArgument,
    definition::{ActionPlan, ConditionPlan, ConstValue, RulePhase, TriggerPlan, ValueExpr},
    identity::StableEntityId,
    simulation::{self, state as sim_state, Budget, SimulationState},
};

fn app_with_host(host: CompiledSurvivalHost) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.insert_resource(host);
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app
}

fn spawn_target(app: &mut App, stable_id: u64, health: i32, hunger: i32) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(entity).insert((
        StableEntityId(stable_id),
        ExactHealth::full(health),
        Hunger::new(hunger, 10).unwrap(),
    ));
    entity
}

#[test]
fn builtin_conversion_matches_builtin_identity_and_rule_plans() {
    let builtin = CompiledSurvivalHost::builtin().unwrap();
    let prepared = PreparedRules::builtin(true).unwrap();
    let converted = CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).unwrap();

    assert_eq!(converted.budget(), Budget::default());
    assert_eq!(
        converted.simulation().simulation_identity_bytes(),
        builtin.simulation().simulation_identity_bytes(),
        "内置规则与旧 PreparedRules 转换结果应冻结为同一规范身份"
    );
    assert_eq!(
        converted.simulation().definition(),
        builtin.simulation().definition()
    );
    assert_eq!(
        converted.simulation().rules().rules().collect::<Vec<_>>(),
        builtin.simulation().rules().rules().collect::<Vec<_>>()
    );
    assert!(converted
        .simulation()
        .rules()
        .rule(STARVATION_RULE_ID)
        .is_some());
    assert!(converted.simulation().rules().rule(DEATH_RULE_ID).is_some());
}

#[test]
fn conversion_preserves_thresholds_actions_priority_and_death_authorization() {
    let mut rules = PreparedRules::builtin(true)
        .unwrap()
        .program()
        .rules()
        .to_vec();
    let starvation = rules
        .iter_mut()
        .find(|rule| rule.id == STARVATION_RULE_ID)
        .unwrap();
    starvation.when.lte = -7;
    starvation.trigger = Trigger::Interval { ticks: 3 };
    starvation.actions = vec![Action::Damage { amount: 4 }];
    starvation.priority = 12;
    let death = rules
        .iter_mut()
        .find(|rule| rule.id == DEATH_RULE_ID)
        .unwrap();
    death.when.lte = -2;
    death.priority = -5;

    let prepared = PreparedRules::new(Program::compile(rules).unwrap(), true);
    let host = CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).unwrap();
    let compiled = host.simulation().rules();

    let starvation = compiled.rule(STARVATION_RULE_ID).unwrap();
    assert_eq!(starvation.phase, RulePhase::EngineSimulate);
    assert_eq!(starvation.priority, 12);
    assert_eq!(starvation.trigger, TriggerPlan::Interval { ticks: 3 });
    match &starvation.when[..] {
        [ConditionPlan::Lte {
            left: ValueExpr::Field(field),
            right: ValueExpr::Const(ConstValue::I32(-7)),
        }] => {
            assert_eq!(field.component, "core:hunger");
            assert_eq!(field.field, "current");
        }
        other => panic!("unexpected starvation condition: {other:?}"),
    }
    assert_eq!(
        starvation.actions,
        vec![ActionPlan::HostRequest {
            op: GAMEPLAY_DAMAGE_OP.into(),
            version: HOST_REQUEST_VERSION,
            rule_id: STARVATION_RULE_ID.into(),
            phase: RulePhase::EngineSimulate,
            argument: HostRequestArgument::PositiveI32(4),
        }]
    );

    let death = compiled.rule(DEATH_RULE_ID).unwrap();
    assert_eq!(death.phase, RulePhase::EngineReaction);
    assert_eq!(death.priority, -5);
    assert_eq!(death.trigger, TriggerPlan::OnEnter);
    match &death.when[..] {
        [ConditionPlan::Lte {
            left: ValueExpr::Field(field),
            right: ValueExpr::Const(ConstValue::I32(-2)),
        }] => {
            assert_eq!(field.component, "core:health");
            assert_eq!(field.field, "current");
        }
        other => panic!("unexpected death condition: {other:?}"),
    }
    assert_eq!(
        death.actions,
        vec![ActionPlan::HostRequest {
            op: GAMEPLAY_DEATH_OP.into(),
            version: HOST_REQUEST_VERSION,
            rule_id: DEATH_RULE_ID.into(),
            phase: RulePhase::EngineReaction,
            argument: HostRequestArgument::None,
        }]
    );
}

fn damage_trace(prepared: &PreparedRules, health: i32, until: u64) -> (Vec<(u64, i32)>, i32) {
    let host = CompiledSurvivalHost::from_prepared(prepared, Budget::default()).unwrap();
    let mut app = app_with_host(host);
    assert!(app.world().get_resource::<RuleTick>().is_none());
    assert!(app.world().get_resource::<SimulationState>().is_some());
    let entity = spawn_target(&mut app, 41, health, 0);
    let mut damage = Vec::new();
    for tick in 1..=until {
        app.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(app.world()).unwrap();
        assert_eq!(state.tick(), tick);
        assert!(state.fault().is_none(), "tick {tick}: {:?}", state.fault());
        let events: Vec<DamageEvent> = app
            .world_mut()
            .resource_mut::<Messages<DamageEvent>>()
            .drain()
            .collect();
        for event in events {
            if event.entity == entity {
                damage.push((tick, event.amount));
            }
        }
    }
    let remaining = app.world().get::<ExactHealth>(entity).unwrap().current;
    (damage, remaining)
}

#[test]
fn patched_old_definitions_change_real_bevy_trajectory() {
    let builtin = PreparedRules::builtin(true).unwrap();
    let patched = source::with_options(
        &[],
        Options {
            interval_ticks: Some(3),
            damage_amount: Some(2),
            ..Options::survival(true)
        },
    )
    .unwrap()
    .into_prepared();

    let (builtin_damage, builtin_health) = damage_trace(&builtin, 5, 8);
    let (patched_damage, patched_health) = damage_trace(&patched, 5, 8);

    assert!(builtin_damage.is_empty());
    assert_eq!(builtin_health, 5);
    assert_eq!(patched_damage, vec![(4, 2), (7, 2)]);
    assert_eq!(patched_health, 1);
}

#[test]
fn disabling_starvation_omits_rule_and_never_damages_real_world() {
    let prepared = PreparedRules::builtin(false).unwrap();
    let host = CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).unwrap();
    assert!(host.simulation().rules().rule(STARVATION_RULE_ID).is_none());
    assert!(host.simulation().rules().rule(DEATH_RULE_ID).is_some());

    let mut app = app_with_host(host);
    let entity = spawn_target(&mut app, 51, 1, 0);
    for tick in 1..=65 {
        app.world_mut().run_schedule(FixedUpdate);
        let state = sim_state(app.world()).unwrap();
        assert_eq!(state.tick(), tick);
        assert!(state.fault().is_none());
        let damage: Vec<DamageEvent> = app
            .world_mut()
            .resource_mut::<Messages<DamageEvent>>()
            .drain()
            .collect();
        assert!(damage.is_empty(), "tick {tick} 不应产生饥饿伤害");
        let deaths: Vec<EventDeath> = app
            .world_mut()
            .resource_mut::<Messages<EventDeath>>()
            .drain()
            .collect();
        assert!(deaths.is_empty(), "tick {tick} 不应产生死亡");
    }
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    assert!(simulation::state(app.world()).is_some());
}

#[test]
fn extra_or_malformed_rules_are_explicitly_rejected() {
    let extra: Rule = serde_json::from_str(
        r#"{
          "id": "mod:burn",
          "enabled": true,
          "phase": "pre_combat",
          "priority": 0,
          "when": { "attribute": "core:health", "lte": 0 },
          "trigger": { "type": "interval", "ticks": 1 },
          "actions": [{ "type": "core:damage", "amount": 1 }]
        }"#,
    )
    .unwrap();

    for enabled in [true, false] {
        let mut extra = extra.clone();
        extra.enabled = enabled;
        let mut rules = PreparedRules::builtin(true)
            .unwrap()
            .program()
            .rules()
            .to_vec();
        rules.push(extra);
        let prepared = PreparedRules::new(Program::compile(rules).unwrap(), true);
        let error = CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("mod:burn"), "{message}");
        assert!(message.contains("无法可靠转换"), "{message}");
        assert!(message.contains("拒绝"), "{message}");
    }

    let deathless: Vec<Rule> = PreparedRules::builtin(true)
        .unwrap()
        .program()
        .rules()
        .iter()
        .filter(|rule| rule.id != DEATH_RULE_ID)
        .cloned()
        .collect();
    let prepared = PreparedRules::new(Program::compile(deathless).unwrap(), true);
    let error = CompiledSurvivalHost::from_prepared(&prepared, Budget::default()).unwrap_err();
    assert!(error.to_string().contains("core:death"), "{error}");

    let mut rogue_death = PreparedRules::builtin(true)
        .unwrap()
        .program()
        .rules()
        .iter()
        .find(|rule| rule.id == DEATH_RULE_ID)
        .cloned()
        .unwrap();
    rogue_death.id = "mod:kill".into();
    assert!(
        Program::compile(vec![rogue_death]).is_err(),
        "死亡专属请求不能让外部规则通过旧程序编译"
    );
}
