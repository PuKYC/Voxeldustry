//! 新版编译生存模拟的独立 World 逐步轨迹、暂停/故障/角色门控与恢复验收。

use bevy::prelude::*;
use game_core::{
    app::CoreGameBuilder,
    gameplay::{DamageEvent, Deaths, EventDeath, Hunger},
    privacy::ExactHealth,
    simulation_rules::{
        compile_survival_simulation, CompiledSurvivalHost, SimulationRole, DEATH_RULE_ID,
        STARVATION_RULE_ID,
    },
};
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorMessage, ActorRuntime},
    identity::StableEntityId,
    simulation::{self, state as sim_state, Budget, SimulationState},
};

fn app_for(budget: Option<Budget>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    let host = match budget {
        Some(budget) => CompiledSurvivalHost::new(compile_survival_simulation().unwrap(), budget),
        None => CompiledSurvivalHost::builtin().unwrap(),
    };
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

fn tick_of(app: &App) -> u64 {
    sim_state(app.world()).expect("new simulation state").tick()
}

fn step_checked(app: &mut App, expected_tick: u64) {
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(tick_of(app), expected_tick);
    let state = sim_state(app.world()).unwrap();
    assert!(
        state.fault().is_none(),
        "simulation faulted: {:?}",
        state.fault()
    );
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Trace {
    damage: Vec<(u64, i32)>,
    death: Vec<u64>,
    actor_die: Vec<u64>,
    removed: Vec<u64>,
    health: Vec<(u64, i32)>,
}

fn drain_tick(app: &mut App, entity: Option<Entity>, tick: u64, trace: &mut Trace) {
    let world = app.world_mut();
    let damage: Vec<DamageEvent> = world
        .resource_mut::<Messages<DamageEvent>>()
        .drain()
        .collect();
    for event in damage {
        if Some(event.entity) == entity {
            trace.damage.push((tick, event.amount));
        }
    }
    let deaths: Vec<EventDeath> = world
        .resource_mut::<Messages<EventDeath>>()
        .drain()
        .collect();
    for event in deaths {
        if Some(event.entity) == entity {
            trace.death.push(tick);
        }
    }
    let actor_messages: Vec<ActorMessage> = world
        .resource_mut::<Messages<ActorMessage>>()
        .drain()
        .collect();
    for message in actor_messages {
        if matches!(message.event, ActorEvent::Die) && Some(message.target) == entity {
            trace.actor_die.push(tick);
        }
    }
}

fn step_and_trace(app: &mut App, entity: &mut Option<Entity>, tick: u64, trace: &mut Trace) {
    step_checked(app, tick);
    drain_tick(app, *entity, tick, trace);
    if let Some(target) = *entity {
        if app.world().get_entity(target).is_err() {
            trace.removed.push(tick);
            *entity = None;
        }
    }
    if let Some(target) = *entity {
        if let Some(health) = app.world().get::<ExactHealth>(target) {
            trace.health.push((tick, health.current));
        }
    }
}

fn run_until(
    app: &mut App,
    entity: &mut Option<Entity>,
    until: u64,
    hunger_changes: &[(u64, i32)],
    external_damage: &[(u64, i32)],
) -> (Trace, u32) {
    let mut trace = Trace::default();
    let mut removed_pending = false;
    for tick in 1..=until {
        for &(change_tick, hunger) in hunger_changes {
            if change_tick == tick {
                let target = entity.expect("hunger change requires live target");
                app.world_mut()
                    .get_mut::<Hunger>(target)
                    .unwrap()
                    .set_current(hunger);
            }
        }
        for &(damage_tick, amount) in external_damage {
            if damage_tick == tick {
                let target = entity.expect("damage requires live target");
                app.world_mut().write_message(DamageEvent {
                    entity: target,
                    amount,
                });
            }
        }
        step_checked(app, tick);
        drain_tick(app, *entity, tick, &mut trace);
        if let Some(target) = *entity {
            if let Some(health) = app.world().get::<ExactHealth>(target) {
                trace.health.push((tick, health.current));
            }
        }
        if !removed_pending {
            if let Some(target) = *entity {
                if app.world().get_entity(target).is_err() {
                    trace.removed.push(tick);
                    *entity = None;
                    removed_pending = true;
                }
            }
        }
    }
    let deaths = app.world().resource::<Deaths>().count;
    (trace, deaths)
}

#[test]
fn new_host_is_selected_and_installs_formal_runtime() {
    let app = app_for(None);
    assert!(app.world().get_resource::<CompiledSurvivalHost>().is_some());
    assert!(app.world().get_resource::<SimulationState>().is_some());
    let compiled = compile_survival_simulation().unwrap();
    assert!(compiled.rules().rule(STARVATION_RULE_ID).is_some());
    assert!(compiled.rules().rule(DEATH_RULE_ID).is_some());
}

#[test]
fn fixed_step_timeline_damages_at_61_deaths_at_61_and_cleans_up_at_62() {
    let mut app = app_for(None);
    let mut entity = Some(spawn_target(&mut app, 42, 1, 0));
    let (trace, deaths) = run_until(&mut app, &mut entity, 65, &[], &[]);

    assert_eq!(deaths, 1);
    assert_eq!(trace.damage, vec![(61, 1)], "第 61 步只应产生一次伤害请求");
    assert_eq!(trace.death, vec![61], "第 61 步进入死亡一次");
    assert_eq!(trace.actor_die, vec![62], "第 62 步 Actor 才收到 actor.die");
    assert_eq!(trace.removed, vec![62], "第 62 步清理移除实体");
    assert_eq!(
        trace.health.iter().find(|&&(tick, _)| tick == 61),
        Some(&(61, 0))
    );
    assert_eq!(app.world().resource::<Deaths>().count, 1);
    assert!(app.world().get_resource::<SimulationState>().is_some());
}

#[test]
fn restoring_and_restarting_hunger_keeps_timeline() {
    let mut app = app_for(None);
    let mut entity = Some(spawn_target(&mut app, 7, 1, 0));
    let changes = [(5, 5), (10, 0)];
    let (trace, deaths) = run_until(&mut app, &mut entity, 75, &changes, &[]);

    assert_eq!(deaths, 1);
    assert_eq!(trace.damage, vec![(70, 1)]);
    assert_eq!(trace.death, vec![70]);
    assert_eq!(trace.actor_die, vec![71]);
    assert_eq!(trace.removed, vec![71]);
    assert!(!trace.damage.iter().any(|&(tick, _)| tick == 61));
}

#[test]
fn external_damage_uses_same_damage_death_and_actor_pipeline() {
    let mut app = app_for(None);
    let mut entity = Some(spawn_target(&mut app, 9, 2, 5));
    let external = [(5, 1), (10, 1)];
    let (trace, deaths) = run_until(&mut app, &mut entity, 15, &[], &external);

    assert_eq!(deaths, 1);
    assert_eq!(trace.damage, vec![(5, 1), (10, 1)]);
    assert_eq!(trace.death, vec![10]);
    assert_eq!(trace.actor_die, vec![11]);
    assert_eq!(trace.removed, vec![11]);
    assert_eq!(
        trace
            .health
            .iter()
            .find(|&&(tick, _)| tick == 5)
            .map(|&(_, hp)| hp),
        Some(1)
    );
    assert_eq!(
        trace
            .health
            .iter()
            .find(|&&(tick, _)| tick == 10)
            .map(|&(_, hp)| hp),
        Some(0)
    );
}

#[test]
fn pause_freezes_new_host_and_resume_continues_without_double_settlement() {
    let mut app = app_for(None);
    let entity = spawn_target(&mut app, 11, 1, 0);
    for tick in 1..=60 {
        step_checked(&mut app, tick);
        let mut ignored = Trace::default();
        drain_tick(&mut app, Some(entity), tick, &mut ignored);
    }
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);
    assert!(simulation::pause(app.world_mut()));

    for _ in 0..5 {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(tick_of(&app), 60);
    }
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    let mut paused_trace = Trace::default();
    drain_tick(&mut app, Some(entity), 61, &mut paused_trace);
    assert!(paused_trace.damage.is_empty());
    assert!(paused_trace.death.is_empty());
    assert!(paused_trace.actor_die.is_empty());

    assert!(simulation::resume(app.world_mut()));
    step_checked(&mut app, 61);
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 0);
    let death_messages: Vec<EventDeath> = app
        .world_mut()
        .resource_mut::<Messages<EventDeath>>()
        .drain()
        .collect();
    assert_eq!(death_messages.len(), 1);
    assert_eq!(death_messages[0].entity, entity);

    step_checked(&mut app, 62);
    assert!(app.world().get_entity(entity).is_err());
    assert_eq!(app.world().resource::<Deaths>().count, 1);
}

#[test]
fn fault_freezes_new_host_without_emitting_damage_or_death() {
    let budget = Budget::new(usize::MAX, usize::MAX, 0);
    let mut app = app_for(Some(budget));
    let entity = spawn_target(&mut app, 12, 1, 0);
    for tick in 1..=60 {
        step_checked(&mut app, tick);
        let mut ignored = Trace::default();
        drain_tick(&mut app, Some(entity), tick, &mut ignored);
    }
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), 60);
    assert!(state.fault().is_some());
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);

    let mut trace = Trace::default();
    drain_tick(&mut app, Some(entity), 61, &mut trace);
    assert!(trace.damage.is_empty());
    assert!(trace.death.is_empty());
    for _ in 0..3 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(sim_state(app.world()).unwrap().tick(), 60);
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);
    assert_eq!(app.world().resource::<Deaths>().count, 0);
}

#[test]
fn non_authority_role_does_not_settle_new_host_requests() {
    let mut app = app_for(None);
    app.insert_resource(SimulationRole::ClientReplica);
    let entity = spawn_target(&mut app, 13, 1, 0);
    let mut trace = Trace::default();
    for tick in 1..=61 {
        app.world_mut().run_schedule(FixedUpdate);
        drain_tick(&mut app, Some(entity), tick, &mut trace);
    }
    assert!(trace.damage.is_empty());
    assert!(trace.death.is_empty());
    assert!(trace.actor_die.is_empty());
    assert_eq!(app.world().get::<ExactHealth>(entity).unwrap().current, 1);
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    assert_eq!(sim_state(app.world()).unwrap().tick(), 0);
    assert_eq!(sim_state(app.world()).unwrap().dues().count(), 0);
}

#[test]
fn non_authority_roles_freeze_new_host_tick_timers_activation_and_writes() {
    for role in [SimulationRole::ClientReplica, SimulationRole::ReadOnly] {
        let mut app = app_for(None);
        let entity = spawn_target(&mut app, 21, 1, 0);
        let mut priming = Trace::default();
        let mut priming_entity = Some(entity);
        step_and_trace(&mut app, &mut priming_entity, 1, &mut priming);
        assert!(priming.damage.is_empty());
        let state_before = sim_state(app.world()).unwrap().clone();
        assert_eq!(state_before.tick(), 1);
        let dues: Vec<_> = state_before
            .dues()
            .map(|(id, rule, due)| (id, rule.to_string(), due))
            .collect();
        assert_eq!(
            dues,
            vec![(21, STARVATION_RULE_ID.to_string(), 61)],
            "role={role:?}"
        );

        app.insert_resource(role);
        for _ in 1..=65 {
            app.world_mut().run_schedule(FixedUpdate);
            assert_eq!(
                sim_state(app.world()).unwrap(),
                &state_before,
                "非权威步不得推进内部 tick、计时或激活: role={role:?}"
            );
        }
        let mut trace = Trace::default();
        drain_tick(&mut app, Some(entity), 61, &mut trace);
        assert!(trace.damage.is_empty(), "role={role:?}");
        assert!(trace.death.is_empty(), "role={role:?}");
        assert!(trace.actor_die.is_empty(), "role={role:?}");
        assert_eq!(
            app.world().get::<ExactHealth>(entity).unwrap().current,
            1,
            "角色={role:?} 时动态写入不得推进"
        );
        assert_eq!(app.world().resource::<Deaths>().count, 0);
        assert!(app.world().get_entity(entity).is_ok());
    }
}

#[test]
fn authority_transfer_freezes_timers_and_matches_uninterrupted_without_duplicates() {
    let mut baseline = app_for(None);
    let mut baseline_entity = Some(spawn_target(&mut baseline, 42, 1, 0));
    let (baseline_trace, baseline_deaths) =
        run_until(&mut baseline, &mut baseline_entity, 65, &[], &[]);

    let mut app = app_for(None);
    let mut entity = Some(spawn_target(&mut app, 42, 1, 0));
    let mut trace = Trace::default();
    for tick in 1..=60 {
        step_and_trace(&mut app, &mut entity, tick, &mut trace);
    }
    let state_before = sim_state(app.world()).unwrap().clone();
    app.insert_resource(SimulationRole::ClientReplica);
    for _ in 0..5 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(tick_of(&app), 60);
    assert_eq!(sim_state(app.world()).unwrap(), &state_before);
    assert_eq!(
        app.world()
            .get::<ExactHealth>(entity.unwrap())
            .unwrap()
            .current,
        1
    );
    let mut paused = Trace::default();
    drain_tick(&mut app, entity, 60, &mut paused);
    assert!(paused.damage.is_empty());
    assert!(paused.death.is_empty());
    assert!(paused.actor_die.is_empty());

    app.insert_resource(SimulationRole::ServerAuthority);
    for tick in 61..=65 {
        step_and_trace(&mut app, &mut entity, tick, &mut trace);
    }
    assert_eq!(trace, baseline_trace, "转权前后应逐步一致");
    assert_eq!(app.world().resource::<Deaths>().count, baseline_deaths);
    assert_eq!(baseline_deaths, 1);
    assert_eq!(trace.damage, vec![(61, 1)]);
    assert_eq!(trace.death, vec![61]);
    assert_eq!(trace.actor_die, vec![62]);
    assert_eq!(trace.removed, vec![62]);
}

#[test]
fn authority_transfer_does_not_replay_old_host_requests() {
    let mut app = app_for(None);
    let target = spawn_target(&mut app, 42, 1, 0);
    let mut entity = Some(target);
    let mut trace = Trace::default();
    for tick in 1..=61 {
        step_and_trace(&mut app, &mut entity, tick, &mut trace);
    }
    assert_eq!(entity, Some(target));
    assert_eq!(trace.damage, vec![(61, 1)]);
    assert_eq!(trace.death, vec![61]);
    assert!(trace.actor_die.is_empty());
    assert!(trace.removed.is_empty());
    assert_eq!(app.world().get::<ExactHealth>(target).unwrap().current, 0);
    assert_eq!(app.world().resource::<Deaths>().count, 0);
    let stale = simulation::requests(app.world()).unwrap();
    assert_eq!(stale.simulate().len(), 1);
    assert_eq!(stale.reaction().len(), 1);

    app.insert_resource(SimulationRole::ClientReplica);
    for _ in 0..3 {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(sim_state(app.world()).unwrap().tick(), 61);
        let mut ignored = Trace::default();
        drain_tick(&mut app, Some(target), 61, &mut ignored);
        assert!(ignored.damage.is_empty());
        assert!(ignored.death.is_empty());
        assert!(ignored.actor_die.is_empty());
        assert!(app.world().get_entity(target).is_ok());
        assert_eq!(app.world().resource::<Deaths>().count, 0);
    }

    app.insert_resource(SimulationRole::ServerAuthority);
    step_and_trace(&mut app, &mut entity, 62, &mut trace);
    assert_eq!(entity, None);
    assert!(app.world().get_entity(target).is_err());
    assert_eq!(trace.damage, vec![(61, 1)], "旧伤害请求不得重放");
    assert_eq!(trace.death, vec![61], "旧死亡请求不得重放");
    assert_eq!(trace.actor_die, vec![62]);
    assert_eq!(trace.removed, vec![62]);
    assert_eq!(app.world().resource::<Deaths>().count, 1);
    let current = simulation::requests(app.world()).unwrap();
    assert!(current.simulate().is_empty());
    assert!(current.reaction().is_empty());
}
