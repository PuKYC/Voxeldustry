//! 动态/原生生存存储接线对照：独立真实 App 的第 60/61/62 步、出生值、
//! 外部伤害与死亡清理无重复。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::prelude::*;
use game_core::{
    app::CoreGameBuilder,
    gameplay::{DamageEvent, Deaths, EventDeath, Hunger},
    privacy::ExactHealth,
    simulation_rules::{
        slot::{SurvivalSlot, SurvivalSlotError},
        storage::DynamicSurvivalStorage,
        CompiledSurvivalHost,
    },
};
use game_engine::{
    actor::{spawn_actor, ActorEvent, ActorMessage, ActorRuntime},
    identity::{StableEntityId, StableIdAllocator},
    simulation::{self, state as sim_state, RuntimeFault},
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempSlot(PathBuf);

impl Drop for TempSlot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_root(tag: &str) -> TempSlot {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    TempSlot(std::env::temp_dir().join(format!(
        "voxeldustry-survival-parity-{tag}-{}-{nanos}-{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    )))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Native,
    Dynamic,
}

fn app_for(mode: Mode) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    let host = match mode {
        Mode::Native => CompiledSurvivalHost::builtin().unwrap(),
        Mode::Dynamic => CompiledSurvivalHost::dynamic_builtin().unwrap(),
    };
    app.insert_resource(host);
    CoreGameBuilder::default()
        .profile(&["death"])
        .prepare()
        .unwrap()
        .install(&mut app);
    match mode {
        Mode::Native => {
            assert!(app
                .world()
                .get_resource::<DynamicSurvivalStorage>()
                .is_none());
        }
        Mode::Dynamic => {
            assert!(app
                .world()
                .get_resource::<DynamicSurvivalStorage>()
                .is_some());
        }
    }
    app
}

fn spawn_target(app: &mut App, mode: Mode, stable_id: u64, health: i32, hunger: i32) -> Entity {
    let archetype = app
        .world()
        .resource::<ActorRuntime>()
        .archetype_id("player")
        .unwrap();
    let entity = spawn_actor(app.world_mut(), archetype).unwrap();
    let health = ExactHealth::full(health);
    let hunger = Hunger::new(hunger, 10).unwrap();
    app.world_mut()
        .entity_mut(entity)
        .insert(StableEntityId(stable_id));
    app.world_mut().init_resource::<StableIdAllocator>();
    let mut allocator = app.world_mut().resource_mut::<StableIdAllocator>();
    if allocator.next_id() <= stable_id {
        allocator.restore(stable_id + 1);
    }
    match mode {
        Mode::Native => {
            app.world_mut().entity_mut(entity).insert((health, hunger));
        }
        Mode::Dynamic => {
            let storage = app
                .world()
                .get_resource::<DynamicSurvivalStorage>()
                .unwrap()
                .clone();
            storage
                .initialize(app.world_mut(), entity, health, hunger)
                .unwrap();
            assert!(app.world().get::<ExactHealth>(entity).is_none());
            assert!(app.world().get::<Hunger>(entity).is_none());
            assert_eq!(
                storage.read_survival(app.world(), entity).unwrap(),
                Some((health, hunger))
            );
        }
    }
    entity
}

fn health_of(app: &App, mode: Mode, entity: Entity) -> Option<i32> {
    if app.world().get_entity(entity).is_err() {
        return None;
    }
    match mode {
        Mode::Native => app
            .world()
            .get::<ExactHealth>(entity)
            .map(|health| health.current),
        Mode::Dynamic => app
            .world()
            .get_resource::<DynamicSurvivalStorage>()
            .unwrap()
            .read_health(app.world(), entity)
            .unwrap()
            .map(|health| health.current),
    }
}

fn step_checked(app: &mut App, expected_tick: u64) {
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).expect("new simulation state");
    assert_eq!(state.tick(), expected_tick);
    assert!(
        state.fault().is_none(),
        "tick {expected_tick}: {:?}",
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

fn run_until(
    app: &mut App,
    mode: Mode,
    entity: &mut Option<Entity>,
    until: u64,
    external_damage: &[(u64, i32)],
) -> (Trace, u32) {
    let mut trace = Trace::default();
    for tick in 1..=until {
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
            if let Some(health) = health_of(app, mode, target) {
                trace.health.push((tick, health));
            }
            if app.world().get_entity(target).is_err() {
                trace.removed.push(tick);
                *entity = None;
            }
        }
    }
    let deaths = app.world().resource::<Deaths>().count;
    (trace, deaths)
}

#[test]
fn dynamic_and_native_match_steps_60_61_62_with_same_spawn_values() {
    let mut native_app = app_for(Mode::Native);
    let mut dynamic_app = app_for(Mode::Dynamic);
    let mut native_entity = Some(spawn_target(&mut native_app, Mode::Native, 42, 1, 0));
    let mut dynamic_entity = Some(spawn_target(&mut dynamic_app, Mode::Dynamic, 42, 1, 0));

    for tick in 1..=60 {
        step_checked(&mut native_app, tick);
        step_checked(&mut dynamic_app, tick);
        let mut native_tick = Trace::default();
        let mut dynamic_tick = Trace::default();
        drain_tick(&mut native_app, native_entity, tick, &mut native_tick);
        drain_tick(&mut dynamic_app, dynamic_entity, tick, &mut dynamic_tick);
        assert_eq!(native_tick, dynamic_tick, "tick {tick}");
        assert_eq!(
            health_of(&native_app, Mode::Native, native_entity.unwrap()),
            health_of(&dynamic_app, Mode::Dynamic, dynamic_entity.unwrap()),
            "tick {tick}"
        );
        assert_eq!(
            health_of(&dynamic_app, Mode::Dynamic, dynamic_entity.unwrap()),
            Some(1)
        );
    }
    assert_eq!(
        app_state_health(&dynamic_app, dynamic_entity.unwrap()),
        Some(1)
    );
    assert_eq!(dynamic_app.world().resource::<Deaths>().count, 0);

    let (native_trace, native_deaths) = run_until_from(
        &mut native_app,
        Mode::Native,
        &mut native_entity,
        61,
        62,
        &[],
    );
    let (dynamic_trace, dynamic_deaths) = run_until_from(
        &mut dynamic_app,
        Mode::Dynamic,
        &mut dynamic_entity,
        61,
        62,
        &[],
    );
    assert_eq!(native_trace, dynamic_trace, "第 61/62 步必须一致");
    assert_eq!(native_deaths, dynamic_deaths);
    assert_eq!(dynamic_deaths, 1);
    assert_eq!(
        dynamic_trace.damage,
        vec![(61, 1)],
        "第 61 步只产生一次伤害"
    );
    assert_eq!(dynamic_trace.death, vec![61], "第 61 步受理死亡一次");
    assert_eq!(
        dynamic_trace.actor_die,
        vec![62],
        "第 62 步请求 actor.die 一次"
    );
    assert_eq!(dynamic_trace.removed, vec![62], "第 62 步清理一次");
    assert_eq!(
        dynamic_trace.health.iter().find(|&&(tick, _)| tick == 61),
        Some(&(61, 0)),
        "第 61 步动态生命落到 0"
    );
    assert_eq!(dynamic_app.world().resource::<Deaths>().count, 1);
    assert!(dynamic_app
        .world()
        .get_resource::<DynamicSurvivalStorage>()
        .is_some());
}

fn app_state_health(app: &App, entity: Entity) -> Option<i32> {
    app.world()
        .get_resource::<DynamicSurvivalStorage>()
        .map(|storage| {
            storage
                .read_health(app.world(), entity)
                .unwrap()
                .map(|health| health.current)
        })
        .unwrap_or_else(|| {
            app.world()
                .get::<ExactHealth>(entity)
                .map(|health| health.current)
        })
}

fn run_until_from(
    app: &mut App,
    mode: Mode,
    entity: &mut Option<Entity>,
    from: u64,
    until: u64,
    external_damage: &[(u64, i32)],
) -> (Trace, u32) {
    let mut trace = Trace::default();
    for tick in from..=until {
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
            if let Some(health) = health_of(app, mode, target) {
                trace.health.push((tick, health));
            }
            if app.world().get_entity(target).is_err() {
                trace.removed.push(tick);
                *entity = None;
            }
        }
    }
    let deaths = app.world().resource::<Deaths>().count;
    (trace, deaths)
}

#[test]
fn external_damage_and_pending_despawn_match_without_duplicate_death_or_cleanup() {
    let mut native_app = app_for(Mode::Native);
    let mut dynamic_app = app_for(Mode::Dynamic);
    let mut native_entity = Some(spawn_target(&mut native_app, Mode::Native, 9, 2, 10));
    let mut dynamic_entity = Some(spawn_target(&mut dynamic_app, Mode::Dynamic, 9, 2, 10));
    // tick 11 的额外伤害落在 PendingDespawn 上，必须被忽略且不产生重复死亡/清理。
    let external = [(5, 1), (10, 1), (11, 5)];

    let (native_trace, native_deaths) = run_until(
        &mut native_app,
        Mode::Native,
        &mut native_entity,
        12,
        &external,
    );
    let (dynamic_trace, dynamic_deaths) = run_until(
        &mut dynamic_app,
        Mode::Dynamic,
        &mut dynamic_entity,
        12,
        &external,
    );

    assert_eq!(native_trace, dynamic_trace);
    assert_eq!(native_deaths, dynamic_deaths);
    assert_eq!(dynamic_deaths, 1);
    assert_eq!(
        dynamic_trace.health.iter().find(|&&(tick, _)| tick == 5),
        Some(&(5, 1))
    );
    assert_eq!(
        dynamic_trace.health.iter().find(|&&(tick, _)| tick == 10),
        Some(&(10, 0))
    );
    assert_eq!(dynamic_trace.death, vec![10]);
    assert_eq!(dynamic_trace.actor_die, vec![11]);
    assert_eq!(dynamic_trace.removed, vec![11]);
    assert_eq!(dynamic_app.world().resource::<Deaths>().count, 1);
}

#[test]
fn dynamic_empty_damage_batch_skips_scan_and_settlement_error_faults() {
    let mut app = app_for(Mode::Dynamic);
    let entity = spawn_target(&mut app, Mode::Dynamic, 42, 5, 10);
    // 制造原生/动态双权威冲突：空批不得触发结算扫描，非空批必须报告宿主故障。
    let conflict = app.world_mut().spawn(ExactHealth::full(1)).id();

    step_checked(&mut app, 1);
    let state = sim_state(app.world()).unwrap();
    assert!(!state.paused(), "空批不应扫描或冻结");
    assert!(state.fault().is_none());

    app.world_mut()
        .write_message(DamageEvent { entity, amount: 1 });
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), 1, "宿主故障不得推进固定步");
    let fault = state
        .fault()
        .cloned()
        .expect("动态伤害结算出错应触发宿主故障");
    let RuntimeFault::Host(message) = &fault else {
        panic!("expected RuntimeFault::Host, got {fault:?}");
    };
    assert!(
        message.contains("dynamic survival damage settlement failed"),
        "{message}"
    );
    assert!(
        simulation::requests(app.world())
            .unwrap()
            .reaction()
            .is_empty(),
        "触发故障后不得进入 Reaction 产出死亡请求"
    );
    assert!(!simulation::resume(app.world_mut()), "故障后不可恢复");
    assert_eq!(
        sim_state(app.world()).unwrap().fault(),
        Some(&fault),
        "恢复失败不得清除故障"
    );

    for _ in 0..3 {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(
            sim_state(app.world()).unwrap().tick(),
            1,
            "故障后不得继续推进"
        );
    }
    app.world_mut().despawn(conflict);
    let storage = app
        .world()
        .get_resource::<DynamicSurvivalStorage>()
        .unwrap()
        .clone();
    assert_eq!(
        storage
            .read_health(app.world(), entity)
            .unwrap()
            .unwrap()
            .current,
        5,
        "结算失败不得产生部分写入"
    );
    assert!(sim_state(app.world()).unwrap().fault().is_some());
    assert_eq!(app.world().resource::<Deaths>().count, 0);
}

#[test]
fn host_fault_from_dynamic_damage_rejects_save_and_reaction() {
    let temp = temp_root("host-fault");
    let root = temp.0.clone();
    let mut app = app_for(Mode::Dynamic);
    let entity = spawn_target(&mut app, Mode::Dynamic, 42, 2, 10);
    step_checked(&mut app, 1);

    let mut slot = SurvivalSlot::create(&root, app.world_mut()).unwrap();
    assert_eq!(slot.save(app.world_mut()).unwrap().generation, 1);

    let conflict = app.world_mut().spawn(ExactHealth::full(1)).id();
    app.world_mut()
        .write_message(DamageEvent { entity, amount: 1 });
    app.world_mut().run_schedule(FixedUpdate);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), 1, "宿主故障不得提交本步");
    let fault = state.fault().cloned().expect("应触发宿主故障");
    let RuntimeFault::Host(_) = &fault else {
        panic!("expected RuntimeFault::Host, got {fault:?}");
    };
    assert!(
        simulation::requests(app.world())
            .unwrap()
            .reaction()
            .is_empty(),
        "故障后不再 Reaction"
    );
    assert!(!simulation::resume(app.world_mut()));

    let error = slot.save(app.world_mut()).unwrap_err();
    assert!(matches!(error, SurvivalSlotError::FaultedWorld));
    assert_eq!(slot.expected_generation(), 1, "拒存不得推进槽位代次");
    app.world_mut().despawn(conflict);
    let storage = app
        .world()
        .get_resource::<DynamicSurvivalStorage>()
        .unwrap()
        .clone();
    assert_eq!(
        storage
            .read_health(app.world(), entity)
            .unwrap()
            .unwrap()
            .current,
        2,
        "失败批次不得写入动态生命"
    );
    assert_eq!(app.world().resource::<Deaths>().count, 0);
}
