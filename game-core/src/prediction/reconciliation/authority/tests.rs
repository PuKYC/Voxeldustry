use super::*;
use crate::net::AvatarMotion;
use bevy::prelude::Vec3;

fn pose(tick: u32, input_tick: Option<u32>) -> AuthoritativeSnapshot {
    AuthoritativeSnapshot {
        tick,
        input_tick,
        motion: AvatarMotion::ServerOnly,
        state: Snapshot {
            translation: Vec3::X,
            velocity: Vec3::Z,
            yaw: 0.5,
        },
    }
}

#[test]
fn separate_ack_can_advance_only_its_own_pose() {
    let inputs = InputBuffer::new(8);
    let last = accept_authority(&pose(5000, Some(101)), None, None, &inputs, 101).unwrap();
    // Server pose, embedded client tick, independent (pose, client) ACK, accepted client tick.
    for (tick, embedded, side, expected) in [
        (4999, Some(103), Some((4999, 104)), None),
        (5000, Some(101), None, None),
        (5000, Some(102), None, None),
        (5000, Some(101), Some((5000, 103)), Some(103)),
        (5000, Some(101), Some((4999, 102)), None),
        (5000, Some(101), Some((5000, 105)), None),
        (5000, Some(100), Some((5000, 101)), None),
        (5001, Some(101), None, Some(101)),
        (5001, None, None, None),
        (5001, None, Some((5001, 103)), Some(103)),
        (5001, Some(100), None, None),
        (5001, Some(102), Some((5000, 103)), Some(102)),
        (5001, Some(102), Some((5001, 105)), Some(102)),
        (5001, Some(103), Some((5001, 102)), Some(103)),
        (5001, Some(105), None, None),
    ] {
        let ack = side.map(|(pose_tick, input_tick)| OwnerInputAck {
            pose_tick,
            input_tick,
        });
        let result = accept_authority(
            &pose(tick, embedded),
            ack.as_ref(),
            Some(&last),
            &inputs,
            104,
        );
        assert_eq!(
            result.map(|a| (a.input_tick, a.initial_base)),
            expected.map(|t| (Some(t), 101)),
            "pose={tick} embedded={embedded:?} side={side:?}"
        );
    }
}

#[test]
fn both_clocks_wrap_and_first_ack_can_follow_an_ackless_pose() {
    let inputs = InputBuffer::new(8);
    let initial = pose(u32::MAX, None);
    let last = accept_authority(&initial, None, None, &inputs, u32::MAX).unwrap();
    assert!(accept_authority(&initial, None, Some(&last), &inputs, 0).is_none());
    let ack = OwnerInputAck {
        pose_tick: u32::MAX,
        input_tick: u32::MAX,
    };
    let advanced = accept_authority(&initial, Some(&ack), Some(&last), &inputs, 0).unwrap();
    let next =
        accept_authority(&pose(0, Some(0)), Some(&ack), Some(&advanced), &inputs, 0).unwrap();
    assert_eq!(
        (next.server_tick, next.input_tick, next.initial_base),
        (0, Some(0), u32::MAX)
    );
    assert!(accept_authority(&pose(1, Some(u32::MAX)), None, Some(&next), &inputs, 1).is_none());
    assert!(accept_authority(&pose(u32::MAX, Some(1)), None, Some(&next), &inputs, 1).is_none());
}

#[test]
fn invalid_pose_is_rejected_before_replay() {
    let inputs = InputBuffer::new(8);
    for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut packets = [pose(1, Some(0)); 3];
        packets[0].state.translation.z = invalid;
        packets[1].state.velocity.y = invalid;
        packets[2].state.yaw = invalid;
        for packet in packets {
            assert!(accept_authority(&packet, None, None, &inputs, 0).is_none());
        }
    }
}
