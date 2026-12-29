//! §8.3 回归：真实 RuleFault 后，所有权威固定子阶段都必须冻结，
//! 但故障诊断、存档拒写与无故障/恢复路径保持可用。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    actor::ActorArchetype,
    app::CoreGameBuilder,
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
    simulation_rules::{compile_survival_simulation, CompiledSurvivalHost},
    voxel::stream::VoxelStreamConfig,
    world::streaming::compiled::{create as create_compiled_streaming, CompiledStreamingConfig},
};
use bevy::prelude::*;
use game_engine::{
    actor::{spawn_actor, ActorEffects, ActorRuntime},
    body_key::BodyKey,
    identity::{StableEntityId, StableEntityIndex},
    input::{InputSet, SimulationTick},
    residency::{GameTickSet, PinRequests, Residency, ResidencyConfig, ResidencyTable},
    simulation::{self, state as sim_state, Budget, SimulationState},
    voxel::{ChunkKey, VoxVolume},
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

fn new_host_app(budget: Option<Budget>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Time::<Fixed>::from_hz(60.0));
    let host = match budget {
        Some(budget) => CompiledSurvivalHost::new(compile_survival_simulation().unwrap(), budget),
        None => CompiledSurvivalHost::builtin().unwrap(),
    };
    app.insert_resource(host);
    CoreGameBuilder::default()
        .profile(&["input", "gameplay", "movement", "death", "stable_id"])
        .prepare()
        .unwrap()
        .install(&mut app);
    app.init_resource::<StableEntityIndex>();
    app
}

#[derive(Resource, Default)]
struct PauseArmed(bool);

fn pause_when_armed(world: &mut World) {
    let armed = world
        .get_resource::<PauseArmed>()
        .is_some_and(|armed| armed.0);
    if armed {
        world.resource_mut::<PauseArmed>().0 = false;
        assert!(simulation::pause(world));
    }
}

fn spawn_mover(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            StableEntityId(7),
            Transform::from_xyz(0.0, 0.0, 0.0),
            Velocity { linear: Vec3::X },
        ))
        .id()
}

fn assert_mover_and_clocks_match(
    actual: &App,
    actual_mover: Entity,
    baseline: &App,
    baseline_mover: Entity,
) {
    assert_eq!(
        actual.world().get::<Transform>(actual_mover).unwrap(),
        baseline.world().get::<Transform>(baseline_mover).unwrap()
    );
    assert_eq!(
        actual.world().get::<Velocity>(actual_mover).unwrap().linear,
        baseline
            .world()
            .get::<Velocity>(baseline_mover)
            .unwrap()
            .linear
    );
    assert_eq!(
        actual.world().resource::<SimulationTick>().0,
        baseline.world().resource::<SimulationTick>().0
    );
    let actual_state = sim_state(actual.world()).unwrap();
    let baseline_state = sim_state(baseline.world()).unwrap();
    assert_eq!(actual_state.tick(), baseline_state.tick());
    assert_eq!(actual_state.fault(), baseline_state.fault());
    assert_eq!(
        actual.world().resource::<ActorEffects>().tick(),
        baseline.world().resource::<ActorEffects>().tick()
    );
}

#[test]
fn new_host_fixed_update_only_pause_chain_and_resume_have_no_drift() {
    let mut app = new_host_app(None);
    let mover = spawn_mover(&mut app);
    app.init_resource::<PauseArmed>().add_systems(
        FixedUpdate,
        pause_when_armed.in_set(crate::gameplay::GameplaySet::Input),
    );
    let mut baseline = new_host_app(None);
    let baseline_mover = spawn_mover(&mut baseline);

    app.world_mut().run_schedule(FixedUpdate);
    baseline.world_mut().run_schedule(FixedUpdate);
    assert_eq!(sim_state(app.world()).unwrap().tick(), 1);
    assert_ne!(
        app.world().get::<Transform>(mover).unwrap().translation,
        Vec3::ZERO
    );

    // 仅运行 FixedUpdate 时，步中暂停让本步完成；上一帧 carry_to_post
    // 不能在下一次暂停的 FixedUpdate 中误放行。
    app.world_mut().insert_resource(PauseArmed(true));
    app.world_mut().run_schedule(FixedUpdate);
    baseline.world_mut().run_schedule(FixedUpdate);
    assert_eq!(sim_state(app.world()).unwrap().tick(), 2);
    assert!(sim_state(app.world()).unwrap().paused());
    let transform_paused = *app.world().get::<Transform>(mover).unwrap();
    let velocity_paused = app.world().get::<Velocity>(mover).unwrap().linear;

    let state_paused = sim_state(app.world()).unwrap().clone();
    for _ in 0..3 {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(sim_state(app.world()).unwrap(), &state_paused);
        assert_eq!(
            *app.world().get::<Transform>(mover).unwrap(),
            transform_paused
        );
        assert_eq!(
            app.world().get::<Velocity>(mover).unwrap().linear,
            velocity_paused
        );
    }

    assert!(simulation::resume(app.world_mut()));
    app.world_mut().run_schedule(FixedUpdate);
    baseline.world_mut().run_schedule(FixedUpdate);
    assert_eq!(sim_state(app.world()).unwrap().tick(), 3);
    assert!(sim_state(app.world()).unwrap().fault().is_none());
    assert_mover_and_clocks_match(&app, mover, &baseline, baseline_mover);
}

#[test]
fn new_host_mid_step_pause_before_observe_completes_and_resumes_without_drift() {
    let mut app = new_host_app(None);
    let (actor, _source) = spawn_actor_like(&mut app, 5);
    let mover = spawn_mover(&mut app);
    app.init_resource::<PauseArmed>()
        .add_systems(FixedPreUpdate, pause_when_armed.after(InputSet::Events));
    let mut baseline = new_host_app(None);
    let (_baseline_actor, _baseline_source) = spawn_actor_like(&mut baseline, 5);
    let baseline_mover = spawn_mover(&mut baseline);

    let step = |app: &mut App, baseline: &mut App, pause_mid_step: bool| {
        submit_input(app, &["move_forward"]);
        submit_input(baseline, &["move_forward"]);
        if pause_mid_step {
            app.world_mut().insert_resource(PauseArmed(true));
        }
        app.world_mut().run_schedule(FixedPreUpdate);
        baseline.world_mut().run_schedule(FixedPreUpdate);
        app.world_mut().run_schedule(FixedUpdate);
        baseline.world_mut().run_schedule(FixedUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);
        baseline.world_mut().run_schedule(FixedPostUpdate);
    };

    step(&mut app, &mut baseline, true);
    assert_eq!(app.world().resource::<SimulationTick>().0, 1);
    assert_ne!(
        *app.world().get::<PlayerInput>(actor).unwrap(),
        PlayerInput::NONE
    );

    // 暂停在 simulate_observe 之前发生，但本步已由输入前门控批准，必须完整推进。
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), 1);
    assert!(state.fault().is_none());
    assert!(state.paused());
    let transform_paused = *app.world().get::<Transform>(mover).unwrap();
    let velocity_paused = app.world().get::<Velocity>(mover).unwrap().linear;
    let input_paused = *app.world().get::<PlayerInput>(actor).unwrap();
    let actor_tick_paused = app.world().resource::<ActorEffects>().tick();
    assert_ne!(transform_paused.translation, Vec3::ZERO);
    assert!(actor_tick_paused > 0);

    // 连续暂停步：输入时钟、规则时钟、移动与 Actor begin_tick 全部冻结。
    for _ in 0..2 {
        app.world_mut().run_schedule(FixedPreUpdate);
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().run_schedule(FixedPostUpdate);
        assert_eq!(sim_state(app.world()).unwrap().tick(), 1);
        assert_eq!(app.world().resource::<SimulationTick>().0, 1);
        assert_eq!(
            *app.world().get::<Transform>(mover).unwrap(),
            transform_paused
        );
        assert_eq!(
            app.world().get::<Velocity>(mover).unwrap().linear,
            velocity_paused
        );
        assert_eq!(
            *app.world().get::<PlayerInput>(actor).unwrap(),
            input_paused
        );
        assert_eq!(
            app.world().resource::<ActorEffects>().tick(),
            actor_tick_paused
        );
    }

    assert!(simulation::resume(app.world_mut()));
    step(&mut app, &mut baseline, false);
    let state = sim_state(app.world()).unwrap();
    assert_eq!(state.tick(), 2);
    assert_eq!(app.world().resource::<SimulationTick>().0, 2);
    assert!(state.fault().is_none());
    assert!(app.world().resource::<ActorEffects>().tick() > actor_tick_paused);
    assert_mover_and_clocks_match(&app, mover, &baseline, baseline_mover);
}

struct StreamingTempDir(PathBuf);

impl StreamingTempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟早于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "voxeldustry-gate-streaming-{tag}-{}-{nanos}",
            std::process::id(),
        ));
        std::fs::create_dir_all(&path).expect("创建流式测试目录");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for StreamingTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Resource, Default, Debug, PartialEq, Eq)]
struct StreamingProbe {
    residency: u32,
    streaming: u32,
    world_chunk: u32,
}

fn probe_residency(mut probe: ResMut<StreamingProbe>) {
    probe.residency += 1;
}

fn probe_streaming(mut probe: ResMut<StreamingProbe>) {
    probe.streaming += 1;
}

fn probe_world_chunk(mut probe: ResMut<StreamingProbe>) {
    probe.world_chunk += 1;
}

fn streaming_regression_app(tag: &str) -> (StreamingTempDir, App, BodyKey) {
    let dir = StreamingTempDir::new(tag);
    let mut app = create_compiled_streaming(
        dir.path(),
        CompiledStreamingConfig::new(0x51EE_D700_7007, 7),
    )
    .expect("编译流式世界应创建成功");
    app.world_mut()
        .resource_mut::<VoxelStreamConfig>()
        .max_resolve_per_tick = 0;
    app.init_resource::<StreamingProbe>().add_systems(
        FixedUpdate,
        (
            probe_residency.in_set(GameTickSet::Residency),
            probe_streaming.in_set(GameTickSet::Streaming),
            probe_world_chunk.in_set(GameTickSet::WorldChunk),
        ),
    );
    let body = {
        let world = app.world_mut();
        let mut query = world.query_filtered::<&StableEntityId, With<VoxVolume>>();
        BodyKey::new(*query.single(world).expect("编译流式世界应有一个地形体"))
    };
    (dir, app, body)
}

#[test]
fn new_host_streaming_pause_resume_and_fault_freeze_residency_timers_and_sets() {
    let (_dir, mut app, body) = streaming_regression_app("residency");
    app.world_mut()
        .resource_mut::<ResidencyConfig>()
        .demote_grace_ticks = 3;
    let key = ChunkKey::new(0, 0, 0);
    let source = (91, 1);

    app.world_mut().resource_mut::<PinRequests>().pin(
        source.0,
        source.1,
        body,
        key,
        Residency::Data,
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 1);
    assert_eq!(
        app.world().resource::<ResidencyTable>().target(body, key),
        Residency::Data
    );
    assert_eq!(
        app.world().resource::<StreamingProbe>(),
        &StreamingProbe {
            residency: 1,
            streaming: 1,
            world_chunk: 1,
        }
    );

    app.world_mut()
        .resource_mut::<PinRequests>()
        .unpin_all(source.0, source.1);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 2);
    assert_eq!(
        app.world().resource::<ResidencyTable>().target(body, key),
        Residency::Data
    );

    assert!(simulation::pause(app.world_mut()));
    let paused_probe = app.world().resource::<StreamingProbe>();
    let paused_probe = StreamingProbe {
        residency: paused_probe.residency,
        streaming: paused_probe.streaming,
        world_chunk: paused_probe.world_chunk,
    };
    let paused_state = sim_state(app.world()).unwrap().clone();
    for _ in 0..4 {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(app.world().resource::<ResidencyTable>().tick(), 2);
        assert_eq!(
            app.world().resource::<ResidencyTable>().target(body, key),
            Residency::Data
        );
        assert_eq!(app.world().resource::<StreamingProbe>(), &paused_probe);
        assert_eq!(sim_state(app.world()).unwrap(), &paused_state);
    }

    assert!(simulation::resume(app.world_mut()));
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 3);
    assert_eq!(
        app.world().resource::<ResidencyTable>().target(body, key),
        Residency::Data
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 4);
    assert_eq!(
        app.world().resource::<ResidencyTable>().target(body, key),
        Residency::None,
        "恢复后只按有效固定步累计防抖，不补齐暂停期间的 tick"
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 5);
    assert_eq!(
        app.world().resource::<ResidencyTable>().target(body, key),
        Residency::None
    );

    let fault_key = ChunkKey::new(1, 0, 0);
    app.world_mut().resource_mut::<PinRequests>().pin(
        source.0,
        source.1,
        body,
        fault_key,
        Residency::Data,
    );
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 6);
    assert_eq!(
        app.world()
            .resource::<ResidencyTable>()
            .target(body, fault_key),
        Residency::Data
    );
    app.world_mut()
        .resource_mut::<PinRequests>()
        .unpin_all(source.0, source.1);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ResidencyTable>().tick(), 7);
    let fault_probe = StreamingProbe {
        residency: app.world().resource::<StreamingProbe>().residency,
        streaming: app.world().resource::<StreamingProbe>().streaming,
        world_chunk: app.world().resource::<StreamingProbe>().world_chunk,
    };
    let fault_state_tick = sim_state(app.world()).unwrap().tick();
    app.world_mut()
        .resource_mut::<SimulationState>()
        .fail_host("streaming gate fault regression");
    assert!(sim_state(app.world()).unwrap().fault().is_some());
    for _ in 0..4 {
        app.world_mut().run_schedule(FixedUpdate);
        assert_eq!(app.world().resource::<ResidencyTable>().tick(), 7);
        assert_eq!(
            app.world()
                .resource::<ResidencyTable>()
                .target(body, fault_key),
            Residency::Data,
            "故障后驻留防抖不得继续推进"
        );
        assert_eq!(app.world().resource::<StreamingProbe>(), &fault_probe);
        assert_eq!(sim_state(app.world()).unwrap().tick(), fault_state_tick);
    }
}

#[cfg(all(feature = "net", feature = "physics"))]
#[test]
fn new_host_streaming_actor_timeout_freezes_on_pause_and_fault() {
    use crate::world::actor::{ActorFootprint, ActorSpawnQueue, ActorSpawnRequest};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (_dir, mut app, body) = streaming_regression_app("timeout");
    let footprint = ActorFootprint::new(Vec3::splat(-0.2), Vec3::splat(0.2));
    let calls = Arc::new(AtomicUsize::new(0));
    let make_request = |calls: Arc<AtomicUsize>| {
        ActorSpawnRequest::new(body, footprint, Vec3::splat(4.0), move |world, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            world.spawn_empty().id()
        })
    };
    let client = app.world_mut().spawn_empty().id();
    let ticket = app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .begin_player(client, Some(5))
        .expect("玩家准入票据");
    app.world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .attach(ticket, make_request(calls.clone()));

    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ActorSpawnQueue>().pending_len(), 1);
    assert!(simulation::pause(app.world_mut()));
    for _ in 0..5 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(
        app.world().resource::<ActorSpawnQueue>().pending_len(),
        1,
        "暂停不得推进准入超时计时"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    assert!(simulation::resume(app.world_mut()));
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ActorSpawnQueue>().pending_len(), 1);
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(
        app.world().resource::<ActorSpawnQueue>().pending_len(),
        0,
        "恢复后按剩余有效固定步触发超时"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let second_client = app.world_mut().spawn_empty().id();
    let ticket = app
        .world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .begin_player(second_client, Some(5))
        .expect("第二个玩家准入票据");
    app.world_mut()
        .resource_mut::<ActorSpawnQueue>()
        .attach(ticket, make_request(calls.clone()));
    app.world_mut().run_schedule(FixedUpdate);
    assert_eq!(app.world().resource::<ActorSpawnQueue>().pending_len(), 1);
    app.world_mut()
        .resource_mut::<SimulationState>()
        .fail_host("actor timeout fault regression");
    for _ in 0..6 {
        app.world_mut().run_schedule(FixedUpdate);
    }
    assert_eq!(
        app.world().resource::<ActorSpawnQueue>().pending_len(),
        1,
        "故障后准入超时计时不得继续推进"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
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
