//! 无空间最小测试宿主：只启用 `MinimalPlugins` 与引擎调度，
//! 由真实 Bevy 固定步驱动无坐标实体，不依赖 game-core / 体素 / 网络 / 物理。
//!
//! 运行：
//!   cargo test --locked -p game-engine --no-default-features --test spatial_free_host

use bevy::prelude::*;
use bevy::time::{Fixed, TimeUpdateStrategy};
use game_engine::identity::StableEntityId;
use game_engine::sim::{EngineSet, EngineSetPlugin, DEFAULT_FIXED_HZ};
use game_engine::spatial::{Size, SpatialIndex};

#[derive(Component, Debug, PartialEq, Eq)]
struct Sensor {
    value: i32,
    ticks: u32,
}

#[derive(Resource, Default)]
struct TickTrace(Vec<&'static str>);

fn decision(mut sensors: Query<&mut Sensor>, mut trace: ResMut<TickTrace>) {
    for mut sensor in &mut sensors {
        sensor.value += 1;
        sensor.ticks += 1;
    }
    trace.0.push("decision");
}

fn reaction(mut sensors: Query<&mut Sensor>, mut trace: ResMut<TickTrace>) {
    for mut sensor in &mut sensors {
        sensor.value *= 2;
    }
    trace.0.push("reaction");
}

fn build_host() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Time::<Fixed>::from_hz(f64::from(DEFAULT_FIXED_HZ)))
        .insert_resource(TimeUpdateStrategy::FixedTimesteps(1))
        .init_resource::<TickTrace>()
        .add_plugins(EngineSetPlugin)
        .add_systems(FixedUpdate, decision.in_set(EngineSet::Decision))
        .add_systems(FixedUpdate, reaction.in_set(EngineSet::Reaction));
    app.finish();
    app
}

#[test]
fn coordinate_free_entity_runs_on_real_fixed_tick_with_engine_schedule() {
    let mut app = build_host();
    let timestep = app.world().resource::<Time<Fixed>>().timestep();
    app.update();
    assert!(
        app.world().resource::<TickTrace>().0.is_empty(),
        "首次 update 只初始化时钟，不应运行固定步系统"
    );
    let entity = app
        .world_mut()
        .spawn((StableEntityId(1), Sensor { value: 0, ticks: 0 }))
        .id();

    for _ in 0..3 {
        app.update();
    }

    let world = app.world();
    let sensor = world
        .get::<Sensor>(entity)
        .expect("无坐标实体必须留在 ECS 中");
    assert_eq!(sensor.ticks, 3, "每次 App::update 必须真实运行一个固定步");
    assert_eq!(sensor.value, 14, "EngineSet 顺序应为 Decision 后 Reaction");
    assert_eq!(world.resource::<Time<Fixed>>().elapsed(), timestep * 3);
    assert_eq!(
        world.resource::<TickTrace>().0,
        ["decision", "reaction", "decision", "reaction", "decision", "reaction"]
    );

    assert!(world.get::<Transform>(entity).is_none(), "实体不应携带坐标");
    assert!(
        world.get::<GlobalTransform>(entity).is_none(),
        "实体不应携带世界坐标"
    );
    assert!(world.get::<Size>(entity).is_none(), "实体不应携带空间尺寸");
    assert!(
        world.get_resource::<SpatialIndex>().is_none(),
        "宿主不应装配空间索引"
    );
}
