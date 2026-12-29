use super::*;
use crate::{
    gameplay::{Facing, Velocity},
    input::{snapshot::InputBuffer, SimulationTick},
    net::AuthoritativeSnapshot,
    prediction::{record_local_history, NetPredictionPlugin},
};
use game_engine::rollback::{sample_render_states, RenderClock, RenderHistory};

fn packet(tick: u32, ack: u32, x: f32) -> AuthoritativeSnapshot {
    AuthoritativeSnapshot {
        tick,
        input_tick: Some(ack),
        motion: crate::net::AvatarMotion::Planar,
        state: Snapshot {
            translation: Vec3::X * x,
            velocity: Vec3::ZERO,
            yaw: -3.10,
        },
    }
}

fn setup(first: AuthoritativeSnapshot) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(NetPredictionPlugin)
        .insert_resource(Time::<Fixed>::from_seconds(HALF_LIFE_SECONDS as f64))
        .insert_resource(SimulationTick(10))
        .init_resource::<RenderClock>()
        .add_systems(FixedUpdate, record_local_history)
        .add_systems(
            FixedPostUpdate,
            sample_render_states::<Snapshot>.in_set(RenderSampleSystems),
        );
    let origin = RenderTransform::default().with_yaw(3.10);
    let mut presented = PresentedTransform::default();
    presented.set_sampled(origin, origin);
    let id = app
        .world_mut()
        .spawn((
            LocalPlayer,
            first,
            Transform::default(),
            Velocity { linear: Vec3::ZERO },
            Facing {
                yaw: 3.10,
                pitch: 0.0,
            },
            presented,
            InputBuffer::default(),
            crate::prediction::MotionHistory::default(),
            RenderHistory::<Snapshot>::predicted(8),
        ))
        .id();
    app.world_mut().run_schedule(PreUpdate);
    (app, id)
}
fn step(app: &mut App) {
    app.world_mut().resource_mut::<SimulationTick>().0 += 1;
    app.world_mut().run_schedule(FixedUpdate);
    app.world_mut().run_schedule(FixedPostUpdate);
}
fn displayed(pose: RenderTransform) -> f32 {
    pose.position[0] + pose.correction[0]
}
fn hard(app: &App) -> u64 {
    app.world()
        .resource::<OwnerCorrectionStats>()
        .hard_corrections
}

#[test]
fn two_packets_before_sampling_compose_then_decay_independently_of_logic() {
    let (mut app, id) = setup(packet(100, 10, 1.0));
    app.world_mut().entity_mut(id).insert(packet(101, 10, 2.0));
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(hard(&app), 0);
    assert_eq!(app.world().get::<Transform>(id).unwrap().translation.x, 2.0);
    assert_eq!(app.world().get::<Facing>(id).unwrap().yaw, -3.10);
    for (prev, curr) in [(0.0, 1.0), (1.0, 1.5)] {
        step(&mut app);
        let p = app.world().get::<PresentedTransform>(id).unwrap();
        assert!((displayed(p.prev) - prev).abs() < 1e-5);
        assert!((displayed(p.curr) - curr).abs() < 1e-5);
        assert!(
            (short_arc(p.curr.yaw + 3.10)).abs() < 0.05,
            "yaw takes the short arc"
        );
        let h = &app
            .world()
            .get::<RenderHistory<Snapshot>>(id)
            .unwrap()
            .history;
        assert_eq!(h.get(h.latest_tick().unwrap()).unwrap().translation.x, 2.0);
    }
    for _ in 0..20 {
        step(&mut app);
    }
    assert!(app.world().get::<VisualOffset>(id).is_none());
    assert_eq!(
        app.world()
            .get::<PresentedTransform>(id)
            .unwrap()
            .curr
            .correction,
        [0.; 3]
    );
}

#[test]
fn gap_counts_once_but_smooths_small_error_and_teleport_drops_both_endpoints() {
    let (mut app, id) = setup(packet(100, 8, 1.0));
    assert_eq!(hard(&app), 1);
    app.world_mut().run_schedule(PreUpdate); // same packet is not another correction
    assert_eq!(hard(&app), 1);
    step(&mut app);
    assert!(
        (displayed(app.world().get::<PresentedTransform>(id).unwrap().curr) - 0.5).abs() < 1e-5
    );
    app.world_mut().entity_mut(id).insert(packet(101, 11, 10.0));
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(hard(&app), 2);
    assert!(app.world().get::<VisualOffset>(id).is_none());
    let p = app.world().get::<PresentedTransform>(id).unwrap();
    assert_eq!(p.prev, p.curr);
    assert_eq!(displayed(p.curr), 10.0);
    assert_eq!(p.curr.correction, [0.; 3]);
}

#[test]
fn losing_or_replacing_possession_drops_residual() {
    for remove in [false, true] {
        let (mut app, id) = setup(packet(100, 10, 1.0));
        assert!(app.world().get::<VisualOffset>(id).is_some());
        if remove {
            app.world_mut().entity_mut(id).remove::<LocalPlayer>();
        } else {
            app.world_mut().entity_mut(id).insert(LocalPlayer);
        }
        app.world_mut().flush();
        assert!(app.world().get::<VisualOffset>(id).is_none());
    }
}
