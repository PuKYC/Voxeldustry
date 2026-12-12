//! Server-side sampling. Only a fresh sample advances the client input watermark.
use std::sync::LazyLock;

use game_engine::math::FixedPoint;

use super::{Inbox, InputAvailability, PlayerInput, ServerInputStats, INPUT_HOLD_TICKS};
use crate::input::actions::{mask_of_name, mask_of_names};

// Core action names have fixed protocol bits. Resolve them once, never cache a player's grants.
struct Channels {
    left: u64,
    right: u64,
    back: u64,
    forward: u64,
    continuous: u64,
}

static CHANNELS: LazyLock<Channels> = LazyLock::new(|| {
    let bit = |name| mask_of_name(name).unwrap_or(0);
    let left = bit("move_left");
    let right = bit("move_right");
    let back = bit("move_back");
    let forward = bit("move_forward");
    Channels {
        left,
        right,
        back,
        forward,
        continuous: left | right | back | forward | mask_of_names(["sprint", "glide", "crouch"]),
    }
});

fn permitted_axis(value: FixedPoint, mask: u64, negative: u64, positive: u64) -> FixedPoint {
    let required = if value < 0 { negative } else { positive };
    if mask & required == 0 {
        return FixedPoint::ZERO;
    }
    let one = FixedPoint::from_num(1);
    value.clamp(-one, one)
}

fn permitted(input: PlayerInput, caps: &InputAvailability) -> PlayerInput {
    let mut result = input.filtered(caps.mask);
    if !caps.look {
        result = result.without_look();
    }
    let channels = &*CHANNELS;
    result.move_x = permitted_axis(input.move_x, caps.mask, channels.left, channels.right);
    result.move_y = permitted_axis(input.move_y, caps.mask, channels.back, channels.forward);
    result
}

impl Inbox {
    pub(super) fn sample(
        &mut self,
        caps: &InputAvailability,
        stats: &mut ServerInputStats,
    ) -> PlayerInput {
        let fresh = self.queue.pop_front();
        let input = if let Some(msg) = fresh {
            self.ack = Some(msg.tick);
            self.hold_left = INPUT_HOLD_TICKS;
            msg.input
        } else if self.hold_left != 0 {
            self.hold_left -= 1;
            self.continuous
        } else {
            return PlayerInput::NONE;
        };
        let result = permitted(input, caps);
        // Rebuild from the filtered sample. Restoring a permission must not revive a revoked hold.
        self.continuous = PlayerInput {
            move_x: result.move_x,
            move_y: result.move_y,
            held: result.held & CHANNELS.continuous,
            ..PlayerInput::NONE
        };
        if fresh.is_none() && result != PlayerInput::NONE {
            stats.held_ticks = stats.held_ticks.saturating_add(1);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{
        consume_inputs, receive_inputs, ClientInput, Incoming, NetworkPlayer, RawResolved,
    };
    use bevy::prelude::*;
    use bevy_replicon::prelude::*;

    #[test]
    fn duplicate_binding_between_receive_and_step_discards_the_sample() {
        let mut app = App::new();
        app.init_resource::<Incoming>()
            .init_resource::<ServerInputStats>()
            .add_message::<FromClient<ClientInput>>()
            .add_systems(PreUpdate, receive_inputs)
            .add_systems(FixedPreUpdate, consume_inputs);
        let world = app.world_mut();
        let client = world.spawn(AuthorizedClient).id();
        let caps = InputAvailability {
            mask: u64::MAX,
            ..default()
        };
        let avatar = world
            .spawn((NetworkPlayer { client }, caps, RawResolved::default()))
            .id();
        let input = PlayerInput {
            move_x: FixedPoint::from_num(1),
            ..PlayerInput::NONE
        };
        world.write_message(FromClient {
            client_id: ClientId::Client(client),
            message: ClientInput { tick: 7, input },
        });
        world.run_schedule(PreUpdate);
        assert_eq!(world.resource::<Incoming>().0[&client].queue.len(), 1);
        let duplicate = world.spawn(NetworkPlayer { client }).id();
        world.run_schedule(FixedPreUpdate);
        assert!(world.resource::<Incoming>().0.is_empty());
        assert_eq!(
            world.get::<RawResolved>(avatar).unwrap().0,
            PlayerInput::NONE
        );
        world.despawn(duplicate);
        world.run_schedule(FixedPreUpdate);
        assert_eq!(
            world.get::<RawResolved>(avatar).unwrap().0,
            PlayerInput::NONE
        );
    }

    #[test]
    fn each_direction_requires_its_own_grant_and_clamps_magnitude() {
        for (x, y, grant, expected_x, expected_y) in [
            (-4, 3, "move_left", -1, 0),
            (4, -3, "move_right", 1, 0),
            (-4, 3, "move_forward", 0, 1),
            (4, -3, "move_back", 0, -1),
            (-4, 3, "move_right", 0, 0),
            (4, -3, "move_forward", 0, 0),
        ] {
            let input = PlayerInput {
                move_x: FixedPoint::from_num(x),
                move_y: FixedPoint::from_num(y),
                look_yaw: FixedPoint::from_num(1),
                ..PlayerInput::NONE
            };
            let caps = InputAvailability {
                mask: mask_of_name(grant).unwrap(),
                look: false,
                ..default()
            };
            assert_eq!(
                permitted(input, &caps),
                PlayerInput {
                    move_x: FixedPoint::from_num(expected_x),
                    move_y: FixedPoint::from_num(expected_y),
                    ..PlayerInput::NONE
                },
                "{grant} ({x}, {y})"
            );
        }
    }
}
