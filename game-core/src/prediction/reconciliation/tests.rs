use super::super::{MOTION_TRANSLATION_FIELD, MOTION_VELOCITY_FIELD, SERVER_ONLY_REPLAY_CONTRACT};
use super::*;
use crate::input::snapshot::PlayerInput;
use game_engine::math::FixedPoint;

fn snapshot(x: f32) -> Snapshot {
    Snapshot {
        translation: Vec3::new(x, 1.0, 2.0),
        velocity: Vec3::Z,
        yaw: 0.5,
    }
}
fn turn_and_move() -> PlayerInput {
    PlayerInput {
        move_y: FixedPoint::from_num(1),
        look_yaw: FixedPoint::from_num(0.04),
        ..PlayerInput::NONE
    }
}

fn motion_decisions(ticks: impl IntoIterator<Item = u32>) -> MotionHistory {
    let mut history = MotionHistory::default();
    for tick in ticks {
        history.0.insert(
            tick,
            MotionFrame {
                axis: Vec2::Y,
                speed: super::super::MAX_SPEED,
                look: crate::actor::LookDelta {
                    yaw: FixedPoint::from_num(0.04),
                    pitch: FixedPoint::from_num(0),
                },
            },
        );
    }
    history
}

#[test]
fn owner_uses_client_ack_and_rewrites_each_endpoint_once() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(NetPredictionPlugin);
    app.insert_resource(SimulationTick(103));
    let dt = app
        .world()
        .resource::<Time<Fixed>>()
        .timestep()
        .as_secs_f32();
    let authority = snapshot(12.0);
    let mut inputs = InputBuffer::new(8);
    for tick in 101..=104 {
        inputs.push(tick, turn_and_move());
    }
    let mut render = RenderHistory::<Snapshot>::predicted(8);
    for tick in 100..=103 {
        render.history.insert(tick, snapshot(-1.0));
    }
    let e = app
        .world_mut()
        .spawn((
            LocalPlayer,
            Transform::default(),
            Velocity { linear: Vec3::ZERO },
            Facing {
                yaw: 0.0,
                pitch: 0.75,
            },
            inputs,
            motion_decisions(101..=104),
            render,
            AuthoritativeSnapshot {
                tick: 5000,
                input_tick: Some(101),
                motion: AvatarMotion::Planar,
                state: authority,
            },
        ))
        .id();
    app.world_mut().run_schedule(PreUpdate);
    let owner = app.world().entity(e);
    let h = &owner.get::<RenderHistory<Snapshot>>().unwrap().history;
    let mid = authority.step(&turn_and_move(), dt);
    let end = mid.step(&turn_and_move(), dt);
    assert_eq!(h.get(100), Some(&snapshot(-1.0)));
    assert_eq!(h.get(101), Some(&authority));
    assert_eq!(h.get(102), Some(&mid));
    assert_eq!(h.get(103), Some(&end));
    assert_eq!(h.latest_tick(), Some(103));
    assert_eq!(
        owner.get::<Transform>().unwrap().translation,
        end.translation
    );
    assert_eq!(owner.get::<Velocity>().unwrap().linear, end.velocity);
    assert_eq!(
        owner.get::<Facing>().unwrap(),
        &Facing {
            yaw: end.yaw,
            pitch: 0.75
        }
    );
    // Old server packet, duplicate, regressed ack, and future ack must not overwrite.
    for (tick, ack) in [(4999, 103), (5000, 102), (5001, 100), (5002, 105)] {
        app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
            tick,
            input_tick: Some(ack),
            motion: AvatarMotion::Planar,
            state: snapshot(31.0),
        });
        app.world_mut().run_schedule(PreUpdate);
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            end.translation
        );
    }
    // A newer server tick can legitimately update the state at the *same* input ack.
    app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
        tick: 5003,
        input_tick: Some(101),
        motion: AvatarMotion::Planar,
        state: snapshot(15.0),
    });
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(
        app.world()
            .get::<RenderHistory<Snapshot>>(e)
            .unwrap()
            .history
            .get(101),
        Some(&snapshot(15.0))
    );
    // Independent component deliveries: neither an old nor a not-yet-arrived pose
    // can be used as the baseline for this confirmation.
    for pose_tick in [5002, 5004, 5003] {
        app.world_mut().entity_mut(e).insert(OwnerInputAck {
            pose_tick,
            input_tick: 103,
        });
        app.world_mut().run_schedule(PreUpdate);
        let expected = if pose_tick == 5003 {
            snapshot(15.0)
        } else {
            snapshot(15.0)
                .step(&turn_and_move(), dt)
                .step(&turn_and_move(), dt)
        };
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            expected.translation
        );
    }
    // A newer pose can arrive before removal of the old ack-only component.
    app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
        tick: 5004,
        input_tick: Some(103),
        motion: AvatarMotion::Planar,
        state: snapshot(16.0),
    });
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(
        app.world().get::<Transform>(e).unwrap().translation,
        snapshot(16.0).translation
    );
}

#[test]
fn replay_rewrites_wrapped_endpoints_and_omits_future_input() {
    let dt = 1.0 / 30.0;
    let mut inputs = InputBuffer::new(8);
    let mut history = StateHistory::new(4);
    for tick in [u32::MAX - 1, u32::MAX, 0, 1, 2] {
        inputs.push(tick, turn_and_move());
        history.insert(tick, snapshot(-1.0));
    }
    let baseline = snapshot(4.0);
    let (end, correction) = rewrite(&mut history, &inputs, u32::MAX - 1, 1, baseline, dt, None);
    assert_eq!(correction, Correction::Replayed);
    let mut expected = baseline;
    for tick in [u32::MAX, 0, 1] {
        expected = expected.step(&turn_and_move(), dt);
        assert_eq!(history.get(tick), Some(&expected));
    }
    assert_eq!(end, expected);
    assert_eq!(history.latest_tick(), Some(1));
    assert!(history.get(2).is_none());
}

#[test]
fn lost_input_snaps_instead_of_integrating_a_discontinuous_suffix() {
    let dt = 1.0 / 60.0;
    for ticks in [vec![13, 14], vec![11, 13, 14], vec![11, 12]] {
        let mut inputs = InputBuffer::new(8);
        for tick in ticks {
            inputs.push(tick, turn_and_move());
        }
        let mut h = StateHistory::new(4);
        h.insert(13, snapshot(123.0));
        assert_eq!(
            rewrite(&mut h, &inputs, 10, 14, snapshot(5.0), dt, None),
            (snapshot(5.0), Correction::Snapped)
        );
        assert_eq!(h.len(), 1);
        assert_eq!(h.latest_tick(), Some(14));
        assert_eq!(h.capacity(), 4);
    }
}

fn check_initial_baseline(ticks: &[u32], capacity: usize, now: u32, steps: usize) {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(NetPredictionPlugin);
    app.insert_resource(SimulationTick(now));
    let dt = app
        .world()
        .resource::<Time<Fixed>>()
        .timestep()
        .as_secs_f32();
    let mut inputs = InputBuffer::new(capacity);
    for tick in ticks {
        inputs.push(*tick, turn_and_move());
    }
    let e = app
        .world_mut()
        .spawn((
            LocalPlayer,
            Transform::default(),
            Velocity { linear: Vec3::ZERO },
            Facing::default(),
            inputs,
            motion_decisions(ticks.iter().copied()),
            RenderHistory::<Snapshot>::predicted(4),
            AuthoritativeSnapshot {
                tick: 1,
                input_tick: None,
                motion: AvatarMotion::Planar,
                state: snapshot(7.0),
            },
        ))
        .id();
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(
        app.world().get::<Transform>(e).unwrap().translation,
        (0..steps)
            .fold(snapshot(7.0), |s, _| s.step(&turn_and_move(), dt))
            .translation
    );
}

#[test]
fn no_ack_replays_from_possession_not_start_of_server_session() {
    check_initial_baseline(&[700], 3, 700, 1);
    check_initial_baseline(&[0, 1], 3, 1, 2);
}

#[test]
fn first_ackless_authority_after_eviction_snaps() {
    check_initial_baseline(&[u32::MAX, 0, 1], 2, 1, 0);
}

#[test]
fn replay_snaps_beyond_actual_or_contract_window() {
    let dt = 1.0 / 60.0;
    let baseline = snapshot(5.0);

    let mut inputs = InputBuffer::new(8);
    for tick in 1..=2u32 {
        inputs.push(tick, turn_and_move());
    }
    let mut history = StateHistory::new(2);
    let expected = baseline
        .step(&turn_and_move(), dt)
        .step(&turn_and_move(), dt);
    assert_eq!(
        rewrite(&mut history, &inputs, 0, 2, baseline, dt, None),
        (expected, Correction::Replayed)
    );

    let mut inputs = InputBuffer::new(8);
    for tick in 1..=3u32 {
        inputs.push(tick, turn_and_move());
    }
    let mut history = StateHistory::new(2);
    assert_eq!(
        rewrite(&mut history, &inputs, 0, 3, baseline, dt, None),
        (baseline, Correction::Snapped)
    );
    assert_eq!(history.capacity(), 2);
    assert_eq!(history.len(), 1);
    assert_eq!(history.latest_tick(), Some(3));

    let mut history = StateHistory::new(super::super::HISTORY_CAPACITY + 1);
    let mut inputs = InputBuffer::new(4);
    inputs.push(1, turn_and_move());
    assert_eq!(
        rewrite(&mut history, &inputs, 0, 1, baseline, dt, None),
        (baseline, Correction::Snapped)
    );

    let max_steps = super::super::HISTORY_CAPACITY as u32;
    let mut inputs = InputBuffer::new(super::super::HISTORY_CAPACITY + 2);
    for tick in 1..=max_steps + 1 {
        inputs.push(tick, turn_and_move());
    }
    let mut history = StateHistory::new(super::super::HISTORY_CAPACITY);
    assert_eq!(
        rewrite(&mut history, &inputs, 0, max_steps + 1, baseline, dt, None),
        (baseline, Correction::Snapped)
    );
    assert_eq!(history.len(), 1);
    assert_eq!(history.latest_tick(), Some(max_steps + 1));
}

#[test]
fn replay_respects_actor_denials_and_modifiers_and_snaps_on_missing_decisions() {
    let mut inputs = InputBuffer::new(8);
    let mut history = StateHistory::new(8);
    let mut decisions = MotionHistory::default();
    let start = snapshot(1.0);
    let dt = 1.0 / 60.0;
    inputs.push(1, turn_and_move());
    inputs.push(2, turn_and_move());
    decisions.0.insert(
        1,
        MotionFrame {
            axis: Vec2::ZERO,
            speed: 14.,
            look: default(),
        },
    );
    assert_eq!(
        rewrite(&mut history, &inputs, 0, 2, start, dt, Some(&decisions)),
        (start, Correction::Snapped)
    );
    decisions.0.insert(
        2,
        MotionFrame {
            axis: Vec2::Y,
            speed: 7.,
            look: default(),
        },
    );
    let expected = start.step(&PlayerInput::NONE, dt).advance(
        &turn_and_move().without_look(),
        7.,
        super::super::ACCEL,
        dt,
    );
    assert_eq!(
        rewrite(&mut history, &inputs, 0, 2, start, dt, Some(&decisions)),
        (expected, Correction::Replayed)
    );
}

fn snapshot_app(now: u32) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(NetPredictionPlugin);
    app.insert_resource(SimulationTick(now));
    app
}

fn spawn_owner(
    app: &mut App,
    motion: AvatarMotion,
    state: Snapshot,
    input_tick: Option<u32>,
    decisions: Option<MotionHistory>,
) -> Entity {
    let mut inputs = InputBuffer::new(8);
    for tick in 1..=4u32 {
        inputs.push(tick, turn_and_move());
    }
    let mut entity = app.world_mut().spawn((
        LocalPlayer,
        Transform::default(),
        Velocity { linear: Vec3::ZERO },
        Facing {
            yaw: state.yaw,
            pitch: 0.25,
        },
        inputs,
        RenderHistory::<Snapshot>::predicted(8),
        AuthoritativeSnapshot {
            tick: 50,
            input_tick,
            motion,
            state,
        },
    ));
    if let Some(decisions) = decisions {
        entity.insert(decisions);
    }
    entity.id()
}

#[test]
fn missing_motion_dependency_snaps_and_rebuilds_history() {
    for motion in [AvatarMotion::Planar, AvatarMotion::ServerOnly] {
        let mut app = snapshot_app(3);
        let baseline = snapshot(10.0);
        let e = spawn_owner(&mut app, motion, baseline, Some(1), None);
        app.world_mut().run_schedule(PreUpdate);
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            baseline.translation
        );
        let history = &app
            .world()
            .get::<RenderHistory<Snapshot>>(e)
            .unwrap()
            .history;
        assert_eq!(history.len(), 1);
        assert_eq!(history.latest_tick(), Some(3));
        assert_eq!(history.latest(), Some(&baseline));
    }
}

#[test]
fn exhausted_or_non_finite_decisions_snap_without_poisoning_history() {
    for invalid in [true, false] {
        let mut app = snapshot_app(3);
        let baseline = snapshot(10.0);
        let mut decisions = motion_decisions(1..=3);
        if invalid {
            decisions.0.insert(
                2,
                MotionFrame {
                    axis: Vec2::new(f32::NAN, 1.0),
                    speed: super::super::MAX_SPEED,
                    look: default(),
                },
            );
        } else {
            decisions.0 = StateHistory::new(1);
            decisions.0.insert(
                3,
                MotionFrame {
                    axis: Vec2::Y,
                    speed: super::super::MAX_SPEED,
                    look: default(),
                },
            );
        }
        let e = spawn_owner(
            &mut app,
            AvatarMotion::Planar,
            baseline,
            Some(1),
            Some(decisions),
        );
        app.world_mut().run_schedule(PreUpdate);
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            baseline.translation
        );
        let history = &app
            .world()
            .get::<RenderHistory<Snapshot>>(e)
            .unwrap()
            .history;
        assert_eq!(history.len(), 1);
        assert_eq!(history.latest_tick(), Some(3));
        assert!(history.latest().unwrap().is_finite());
    }
}

#[test]
fn stale_duplicate_and_future_confirmations_do_not_rewrite_or_count_again() {
    let mut app = snapshot_app(3);
    let baseline = snapshot(10.0);
    let e = spawn_owner(
        &mut app,
        AvatarMotion::Planar,
        baseline,
        Some(1),
        Some(motion_decisions(1..=3)),
    );
    app.world_mut().run_schedule(PreUpdate);
    let accepted = app.world().get::<Transform>(e).unwrap().translation;
    let accepted_history = app
        .world()
        .get::<RenderHistory<Snapshot>>(e)
        .unwrap()
        .history
        .clone();
    let hard = app
        .world()
        .resource::<crate::presentation::owner_visual::OwnerCorrectionStats>()
        .hard_corrections;
    for (tick, input_tick) in [(49, Some(1)), (50, Some(1)), (51, Some(4))] {
        app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
            tick,
            input_tick,
            motion: AvatarMotion::Planar,
            state: snapshot(99.0),
        });
        app.world_mut().run_schedule(PreUpdate);
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            accepted
        );
        assert_eq!(
            app.world()
                .get::<RenderHistory<Snapshot>>(e)
                .unwrap()
                .history
                .latest(),
            accepted_history.latest()
        );
        assert_eq!(
            app.world()
                .resource::<crate::presentation::owner_visual::OwnerCorrectionStats>()
                .hard_corrections,
            hard
        );
    }
}

#[test]
fn server_only_contract_never_predicts_position_or_velocity() {
    let mut app = snapshot_app(3);
    let baseline = snapshot(10.0);
    let e = spawn_owner(
        &mut app,
        AvatarMotion::ServerOnly,
        baseline,
        Some(1),
        Some(motion_decisions(1..=3)),
    );
    app.world_mut().run_schedule(PreUpdate);
    let owner = app.world().entity(e);
    assert_eq!(
        owner.get::<Transform>().unwrap().translation,
        baseline.translation
    );
    assert_eq!(owner.get::<Velocity>().unwrap().linear, baseline.velocity);
    assert_ne!(owner.get::<Facing>().unwrap().yaw, baseline.yaw);
    assert!(owner.get::<Facing>().unwrap().yaw.is_finite());
    assert!(!SERVER_ONLY_REPLAY_CONTRACT.allows_field(MOTION_TRANSLATION_FIELD));
    assert!(!SERVER_ONLY_REPLAY_CONTRACT.allows_field(MOTION_VELOCITY_FIELD));
}

#[test]
fn rebind_clears_authority_cursor_for_reconnect() {
    let mut app = snapshot_app(3);
    let baseline = snapshot(10.0);
    let e = spawn_owner(
        &mut app,
        AvatarMotion::Planar,
        baseline,
        Some(1),
        Some(motion_decisions(1..=3)),
    );
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(
        app.world().get::<AppliedAuthority>(e).unwrap().server_tick,
        50
    );
    app.world_mut().entity_mut(e).remove::<LocalPlayer>();
    app.world_mut().flush();
    assert!(app.world().get::<AppliedAuthority>(e).is_none());
    app.world_mut().entity_mut(e).insert(LocalPlayer);
    let fresh = snapshot(20.0);
    app.world_mut().entity_mut(e).insert(AuthoritativeSnapshot {
        tick: 5,
        input_tick: Some(1),
        motion: AvatarMotion::Planar,
        state: fresh,
    });
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(
        app.world().get::<AppliedAuthority>(e).unwrap().server_tick,
        5
    );
    assert_ne!(
        app.world().get::<Transform>(e).unwrap().translation,
        baseline.translation
    );
}
