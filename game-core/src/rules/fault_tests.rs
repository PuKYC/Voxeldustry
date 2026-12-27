//! §8.3 回归：真实 RuleFault 后，所有权威固定子阶段都必须冻结，
//! 但故障诊断、存档拒写与无故障/恢复路径保持可用。

use crate::{
    actor::ActorArchetype,
    gameplay::{death::DamageEvent, DeathPlugin, GameplayPlugin, MovementPlugin, Velocity},
    input::{
        control::{ControlledBy, ControlsEntity, InputSource, InputSourceId},
        raw::RawInputFrame,
        snapshot::{InputBuffer, PlayerInput},
        staging::InputStaging,
        CoreActions, GameInputPlugin,
    },
    privacy::ExactHealth,
    rules::{
        Action, Attribute, Condition, Hunger, Phase, PreparedRules, Program, Rule, RuleCheckpoint,
        RuleFault, RuleTick, SimulationRole, Trigger,
    },
};
use bevy::prelude::*;
use game_engine::{
    actor::{spawn_actor, ActorEffects, ActorRuntime},
    identity::{StableEntityId, StableEntityIndex},
    input::SimulationTick,
};

fn burn_rules() -> PreparedRules {
    let rule = |name: &str| Rule {
        id: format!("probe:{name}"),
        enabled: true,
        phase: Phase::PreCombat,
        priority: 0,
        when: Condition {
            attribute: Attribute::Hunger,
            lte: 10,
        },
        trigger: Trigger::OnEnter,
        actions: vec![Action::Damage { amount: 1 }],
    };
    let mut rules = PreparedRules::builtin(false)
        .unwrap()
        .program()
        .rules()
        .to_vec();
    rules.extend([rule("burn_a"), rule("burn_b")]);
    let program = Program::compile(rules).unwrap();
    PreparedRules::new(program, false)
}

fn app(prepared: PreparedRules, budget: Option<usize>, with_input: bool) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Time::<Fixed>::from_hz(60.0))
        .insert_resource(SimulationRole::OfflineAuthority)
        .insert_resource(prepared);
    if let Some(budget) = budget {
        app.insert_resource(super::super::runtime::RuleCommandBudget(budget));
    }
    app.add_plugins((GameplayPlugin, MovementPlugin, DeathPlugin));
    if with_input {
        app.add_plugins(GameInputPlugin)
            .init_resource::<StableEntityIndex>();
    }
    app
}

fn spawn_actor_like(app: &mut App, hunger: i32) -> (Entity, Entity) {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id(ActorArchetype::Player.name())
        .unwrap();
    let actor = spawn_actor(app.world_mut(), archetype).unwrap();
    app.world_mut().entity_mut(actor).insert((
        StableEntityId(42),
        ExactHealth::full(2),
        Hunger::new(hunger, 10).unwrap(),
    ));
    if app.world().contains_resource::<StableEntityIndex>() {
        app.world_mut()
            .resource_mut::<StableEntityIndex>()
            .insert(StableEntityId(42), actor);
    }
    let source = app
        .world_mut()
        .spawn((
            InputSource {
                id: InputSourceId(1),
            },
            ControlsEntity {
                target: StableEntityId(42),
            },
        ))
        .id();
    app.world_mut().entity_mut(actor).insert((
        ControlledBy {
            source: InputSourceId(1),
        },
        PlayerInput::NONE,
        InputBuffer::default(),
    ));
    (actor, source)
}

fn submit_input(app: &App, names: &[&str]) {
    let (frame, unknown) = RawInputFrame::from_names::<CoreActions>(
        names.iter().copied(),
        [],
        [],
        (1.0, 0.0),
        (0.0, 0.0),
        1,
        0,
    );
    assert!(unknown.is_empty(), "unknown actions: {unknown:?}");
    app.world()
        .resource::<InputStaging>()
        .submit(InputSourceId(1), frame);
}

#[test]
fn real_rule_fault_freezes_all_following_authoritative_fixed_schedules() {
    let mut app = app(burn_rules(), Some(1), true);
    let (actor, _source) = spawn_actor_like(&mut app, 0);
    let mover = app
        .world_mut()
        .spawn((
            StableEntityId(7),
            Transform::from_xyz(0.0, 0.0, 0.0),
            Velocity { linear: Vec3::X },
        ))
        .id();

    // 故障前的输入链真实推进一次，证明门控不是无条件暂停。
    submit_input(&app, &["move_forward"]);
    app.world_mut().run_schedule(FixedPreUpdate);
    let input_tick_before = app.world().resource::<SimulationTick>().0;
    let input_before = *app.world().get::<PlayerInput>(actor).unwrap();
    assert_eq!(input_tick_before, 1);
    assert_ne!(input_before, PlayerInput::NONE);

    // 第一个固定步在 PreCombat 因两条规则合计 2 条命令超过测试预算 1 而故障。
    app.world_mut().run_schedule(FixedUpdate);
    let fault_before = app
        .world()
        .resource::<RuleFault>()
        .0
        .clone()
        .expect("over-budget rules must fault");
    assert!(fault_before.contains("rule commands exceed budget: 0 + 2 > 1"));
    assert_eq!(app.world().resource::<RuleTick>().0, 1);
    assert_eq!(app.world().get::<ExactHealth>(actor).unwrap().current, 2);
    assert!(app
        .world()
        .get::<crate::input::ActorInputCaps>(actor)
        .is_none());

    // 记录故障时已写入的状态；后续固定步不得再改动其中任何一项。
    let transform_before = app.world().get::<Transform>(mover).unwrap().translation;
    let velocity_before = app.world().get::<Velocity>(mover).unwrap().linear;
    assert!(transform_before.x > 0.0, "故障前 Motion 应已真实推进");
    let actor_tick_before = app.world().resource::<ActorEffects>().tick();
    assert!(actor_tick_before > 0);

    submit_input(&app, &["jump"]);
    app.world_mut().write_message(DamageEvent {
        entity: actor,
        amount: 1,
    });
    app.world_mut().run_schedule(FixedPreUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedPostUpdate);

    assert_eq!(
        app.world().resource::<RuleFault>().0.as_deref(),
        Some(fault_before.as_str()),
        "故障诊断必须原样保留"
    );
    assert_eq!(app.world().resource::<RuleTick>().0, 1);
    assert_eq!(
        app.world().resource::<SimulationTick>().0,
        input_tick_before
    );
    assert_eq!(
        *app.world().get::<PlayerInput>(actor).unwrap(),
        input_before,
        "输入折叠/控制关系不得继续改写 PlayerInput"
    );
    assert_eq!(
        app.world().get::<Transform>(mover).unwrap().translation,
        transform_before,
        "移动系统不得继续积分"
    );
    assert_eq!(
        app.world().get::<Velocity>(mover).unwrap().linear,
        velocity_before,
        "阻尼系统不得继续改写速度"
    );
    assert_eq!(
        app.world().get::<ExactHealth>(actor).unwrap().current,
        2,
        "伤害系统不得消费故障后的 DamageEvent"
    );
    assert_eq!(
        app.world().resource::<ActorEffects>().tick(),
        actor_tick_before,
        "Actor begin_tick/状态机不得继续推进"
    );
    assert!(
        app.world()
            .get::<crate::input::ActorInputCaps>(actor)
            .is_none(),
        "FixedPostUpdate 的 Actor 收尾系统也不得运行"
    );

    let freeze_error = RuleCheckpoint::freeze(app.world_mut()).unwrap_err();
    assert!(freeze_error.contains("faulted rules"), "{freeze_error}");
    assert!(RuleCheckpoint::capture(app.world_mut()).is_err());
}

#[test]
fn fault_free_and_restored_worlds_keep_advancing() {
    let rules = burn_rules();
    let mut live = app(rules.clone(), None, false);
    let (actor, _source) = spawn_actor_like(&mut live, 0);
    live.world_mut().run_schedule(FixedUpdate);
    assert!(live.world().resource::<RuleFault>().0.is_none());
    assert_eq!(live.world().resource::<RuleTick>().0, 1);
    assert_eq!(live.world().get::<ExactHealth>(actor).unwrap().current, 0);

    let archive = RuleCheckpoint::freeze(live.world_mut()).unwrap();
    let mut restored = app(rules, None, false);
    RuleCheckpoint::restore_frozen(&archive, restored.world_mut()).unwrap();
    assert!(restored.world().resource::<RuleFault>().0.is_none());
    assert_eq!(restored.world().resource::<RuleTick>().0, 1);

    restored.world_mut().run_schedule(FixedUpdate);
    assert!(restored.world().resource::<RuleFault>().0.is_none());
    assert_eq!(restored.world().resource::<RuleTick>().0, 2);
}

#[cfg(feature = "physics")]
#[test]
fn fault_gates_physics_system_sets_in_fixed_post_update() {
    #[derive(Resource, Default)]
    struct PhysicsProbe(u32);

    fn probe(mut counter: ResMut<PhysicsProbe>) {
        counter.0 += 1;
    }

    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(SimulationRole::OfflineAuthority)
        .insert_resource(PreparedRules::builtin(false).unwrap())
        .init_resource::<PhysicsProbe>()
        .add_plugins((
            crate::gameplay::EngineSetPlugin,
            DeathPlugin,
            game_engine::voxel::VoxelCollisionPlugin::default(),
        ))
        .add_systems(
            FixedPostUpdate,
            probe.in_set(game_engine::voxel::PhysicsSystems::StepSimulation),
        );
    app.finish();
    app.cleanup();

    app.world_mut().run_schedule(FixedPostUpdate);
    assert_eq!(app.world().resource::<PhysicsProbe>().0, 1);
    app.insert_resource(RuleFault(Some("failed step".into())));
    app.world_mut().run_schedule(FixedPostUpdate);
    assert_eq!(
        app.world().resource::<PhysicsProbe>().0,
        1,
        "物理 StepSimulation 在故障后不得再运行"
    );
}
